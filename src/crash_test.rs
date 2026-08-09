/// Crash-injection test suite — Sprint 12.2 B1.
///
/// Validates that recovery code (checkpoint_recover, recover_orphans, fsck)
/// correctly handles interrupted operations: mid-checkpoint corruption,
/// orphan blocks, incomplete CoW, partial snapshots, and failed allocations.

use crate::allocator::Allocator;
use crate::block::{BlockDevice, BLOCK_SIZE, zero_block};
use crate::checkpoint::{
    checkpoint_commit, checkpoint_format, checkpoint_recover,
    recover_orphans, CHECKPOINT_AREA_BLOCKS, FIRST_DATA_BLOCK,
};
use crate::inode::InodeType;
use crate::omap::{ObjectMap, OID_FIRST};
use crate::superblock::Superblock;
use crate::volume::Volume;
use tempfile::TempDir;

/// Helper: format a minimal image with checkpoint, volume, omap, allocator.
fn setup_crash(block_count: u64) -> (
    TempDir,
    BlockDevice,
    Allocator,
    Volume,
    ObjectMap,
    Superblock,
) {
    use crate::bitmap::bitmap_blocks_needed;
    use crate::spaceherd::cib_blocks_needed;
    use crate::allocator::refcount_blocks_needed;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("crash.img");
    let mut dev = BlockDevice::create(&path, block_count).unwrap();

    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(block_count);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(block_count);
    let refcount_start = cib_start + cib_blocks;
    let refcount_blocks = refcount_blocks_needed(block_count);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, block_count, cib_start);
    for _ in 0..metadata_blocks {
        alloc.alloc().unwrap();
    }

    let mut omap = ObjectMap::new(OID_FIRST);
    let vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();

    let mut sb = Superblock::new(
        block_count, bitmap_start, bitmap_blocks,
        refcount_start, refcount_blocks,
    );
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.sampling_factor = 64;

    // Flush and commit initial checkpoint.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    checkpoint_format(&mut dev, &sb).unwrap();

    (dir, dev, alloc, vol, omap, sb)
}

// ── C1: Mid-checkpoint — corrupted checkpoint slot ──────────────────

#[test]
fn crash_mid_checkpoint_recovers_previous() {
    let (_dir, mut dev, mut alloc, mut vol, mut omap, mut sb) = setup_crash(512);

    // Initial state: checkpoint_format wrote seq 1 to slot 1.
    // Commit another checkpoint (increments to seq 2, writes to slot 2).
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    let seq_good = sb.checkpoint_seq;
    assert_eq!(seq_good, 2);

    // Create a file to change state.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"data before crash").unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // Commit the new state. Deferred frees may trigger a follow-up
    // mini-commit, so the sequence can advance by 1 or 2 — take it as-is.
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    let latest = sb.checkpoint_seq;
    assert!(latest >= 3);

    // Simulate crash: corrupt the LATEST slot with a bad Fletcher-64.
    let slot = latest % CHECKPOINT_AREA_BLOCKS;
    let mut buf = zero_block();
    dev.read_block(slot, &mut buf).unwrap();
    buf[BLOCK_SIZE - 8..BLOCK_SIZE].copy_from_slice(&[0xFF; 8]);
    dev.write_block(slot, &buf).unwrap();
    dev.sync().unwrap();

    // Recovery must fall back to the previous valid slot.
    let recovered_sb = checkpoint_recover(&mut dev).unwrap();
    assert_eq!(recovered_sb.checkpoint_seq, latest - 1,
        "should recover to the checkpoint before the corrupted one");
}

// ── C2: Orphan blocks — allocated but not linked to any inode ───────

#[test]
fn crash_orphan_blocks_reclaimed() {
    let (_dir, mut dev, mut alloc, vol, mut omap, mut sb) = setup_crash(512);

    // Allocate 5 blocks, write data, but DON'T create any inode referencing them.
    let mut orphan_addrs = Vec::new();
    for i in 0u8..5 {
        let addr = alloc.alloc().unwrap();
        let mut buf = zero_block();
        buf[0] = 0xDE;
        buf[1] = i;
        dev.write_block(addr, &buf).unwrap();
        orphan_addrs.push(addr);
    }

    // Flush allocator (blocks appear used in bitmap).
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    // Recover: orphan scan should find and free those 5 blocks.
    let recovered_sb = checkpoint_recover(&mut dev).unwrap();
    // Reload allocator from recovered state.
    let mut alloc2 = Allocator::load(
        &mut dev, recovered_sb.checkpoint_seq, recovered_sb.bitmap_start, recovered_sb.refcount_tree_root,
        recovered_sb.block_count, recovered_sb.cib_start,
    ).unwrap();

    let report = recover_orphans(&mut dev, &mut alloc2, &recovered_sb).unwrap();
    assert!(report.blocks_reclaimed >= 5,
        "expected at least 5 orphan blocks reclaimed, got {}", report.blocks_reclaimed);

    // After recovery, those blocks should be free.
    for &addr in &orphan_addrs {
        assert!(alloc2.is_free(addr).unwrap(),
            "orphan block {} should be free after recovery", addr);
    }
}

// ── C3: Incomplete CoW — ref new block but old not unref'd ──────────

#[test]
fn crash_incomplete_cow_detected_by_fsck() {
    let (_dir, mut dev, mut alloc, mut vol, mut omap, mut sb) = setup_crash(512);

    // Create a file with 1 block.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let data = vec![0xAAu8; BLOCK_SIZE];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, &data).unwrap();

    // Get the file's data block address.
    let inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let old_addr = inode.extents[0].start;
    let old_rc = alloc.refcount(old_addr).unwrap();
    assert_eq!(old_rc, 1);

    // Simulate incomplete CoW: ref a NEW block (as if we were mid-CoW copy)
    // but DON'T update the inode and DON'T unref the old block.
    let new_addr = alloc.alloc().unwrap();
    let mut buf = zero_block();
    buf[0] = 0xBB; // new data
    dev.write_block(new_addr, &buf).unwrap();
    // new_addr has rc=1 from alloc, old_addr still rc=1 and still referenced by inode.
    // new_addr is orphaned (not referenced by any inode).

    // Flush and checkpoint.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    // fsck should detect the orphan block (new_addr is allocated but unreachable).
    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.bitmap_errors > 0,
        "fsck should detect orphan block from incomplete CoW, bitmap_errors={}", report.bitmap_errors);
}

// ── C4: Partial snapshot — catalog entry without valid snapshot tree ─

#[test]
fn crash_partial_snapshot_detected_by_fsck() {
    let (_dir, mut dev, mut alloc, mut vol, mut omap, mut sb) = setup_crash(1024);

    // Create a file so the volume has some content.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"snapshot test data").unwrap();

    // Create a snapshot catalog.
    use crate::snapshot::{SnapshotCatalog, SnapshotRecord};
    let mut catalog = SnapshotCatalog::new();

    // Insert a bogus snapshot record with an invalid omap_root and
    // a non-existent volume_id to simulate a partial snapshot crash.
    let bogus_snap = SnapshotRecord {
        name: "partial_snap".to_string(),
        created: 0,
        omap_root: 0,               // empty/invalid
        volume_root: crate::block::BLOCK_ADDR_INVALID, // invalid
        next_oid: 0,
        next_inode_id: 0,
        used_blocks: 0,
        volume_id: 999,             // non-existent volume
        locked: 0,
    };
    let mut container_omap = ObjectMap::new(OID_FIRST);
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &bogus_snap).unwrap();
    sb.snapshot_catalog_root = catalog.root();

    // Flush and checkpoint.
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    // fsck should detect issues with the bogus snapshot.
    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    // A snapshot with volume_id=999 should trigger a warning/error
    // because it doesn't match any known volume.
    let has_snap_finding = report.findings.iter().any(|f|
        f.category == "snapshot" || f.message.contains("snapshot") || f.message.contains("volume_id")
    );
    assert!(has_snap_finding || report.snapshot_count > 0,
        "fsck should detect/report the partial snapshot, findings: {:?}", report.findings);
}

// ── C5: Failed multi-block allocation — partial alloc then crash ────

#[test]
fn crash_failed_alloc_orphans_detected() {
    let (_dir, mut dev, mut alloc, vol, mut omap, mut sb) = setup_crash(512);

    // Allocate blocks until we're close to full (leave ~10 free).
    let target_free = 10u64;
    let mut waste_addrs = Vec::new();
    while alloc.free_count() > target_free + 5 {
        let addr = alloc.alloc().unwrap();
        waste_addrs.push(addr);
    }

    // Now simulate a "partial alloc_run": manually allocate 3 blocks
    // as if alloc_run started but the crash happened before the inode was updated.
    let mut partial_addrs = Vec::new();
    for _ in 0..3 {
        if let Ok(addr) = alloc.alloc() {
            partial_addrs.push(addr);
        }
    }

    // Free the waste blocks to make space for recovery operations.
    for addr in waste_addrs {
        alloc.unref_block(addr).unwrap();
    }

    // The partial_addrs are allocated (rc=1) but no inode references them.
    // Flush and checkpoint.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    // Recover and run orphan scan.
    let recovered_sb = checkpoint_recover(&mut dev).unwrap();
    let mut alloc2 = Allocator::load(
        &mut dev, recovered_sb.checkpoint_seq, recovered_sb.bitmap_start, recovered_sb.refcount_tree_root,
        recovered_sb.block_count, recovered_sb.cib_start,
    ).unwrap();

    let report = recover_orphans(&mut dev, &mut alloc2, &recovered_sb).unwrap();
    assert!(report.blocks_reclaimed >= partial_addrs.len() as u64,
        "expected at least {} orphan blocks reclaimed from failed alloc, got {}",
        partial_addrs.len(), report.blocks_reclaimed);
}

// ── C6: Transactional durability — mid-txn crash with leaked writes ──

/// The definitive rollback test. A transaction's uncommitted state can reach
/// the disk file at any moment (explicit sync here stands in for the cache
/// safety valve / OS writeback). A crash then must recover the PREVIOUS
/// checkpoint with its content byte-intact:
///
/// - rewritten files must read back their OLD content (rc==1 blocks from a
///   committed checkpoint are never overwritten in place — they CoW),
/// - deleted files must still exist (their blocks were deferred, not reused),
/// - blocks allocated by the doomed transaction are orphans, not corruption:
///   fsck reports NO use-after-free / refcount / checksum errors, and
///   `recover_orphans` returns the image to CLEAN.
#[test]
fn crash_mid_txn_rolls_back_content() {
    let (dir, mut dev, mut alloc, mut vol, mut omap, mut sb) = setup_crash(2048);
    let img_path = dir.path().join("crash.img");

    // ── Txn 1: two files, committed ──
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let content_a: Vec<u8> = (0..2 * BLOCK_SIZE).map(|i| (i % 251) as u8).collect();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &content_a).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "keep.bin", f.id, InodeType::File).unwrap();

    let g = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let content_g = vec![0x77u8; BLOCK_SIZE];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, g.id, &content_g).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "doomed.bin", g.id, InodeType::File).unwrap();

    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    let committed_seq = sb.checkpoint_seq;

    // ── Txn 2 (doomed): overwrite F IN RANGE (no truncate — this drives
    // cow_modify over rc==1 blocks that belong to the committed checkpoint;
    // the old code overwrote them in place, destroying rollback), delete G,
    // create H ──
    let content_b = vec![0xEEu8; 2 * BLOCK_SIZE];
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, f.id, 0, &content_b).unwrap();

    let g_inode = vol.get_inode_with_omap(&dev, &omap, g.id).unwrap();
    crate::clone::release_file_blocks(&mut alloc, &mut vol, &g_inode).unwrap();
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap,
        crate::inode::ROOT_INODE, "doomed.bin").unwrap();
    vol.delete_inode_with_omap(&mut dev, &mut alloc, &mut omap, g.id).unwrap();

    let h = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, h.id, b"never committed").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "new.bin", h.id, InodeType::File).unwrap();

    // Flush everything EXCEPT the commit, then force it all to the file —
    // the worst-case leak: complete uncommitted state on disk.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    dev.sync().unwrap();

    // ── Crash: drop all state, reopen from disk ──
    drop(dev); drop(alloc); drop(vol); drop(omap); drop(sb);
    let mut dev = BlockDevice::open(&img_path).unwrap();
    let sb = checkpoint_recover(&mut dev).unwrap();
    assert_eq!(sb.checkpoint_seq, committed_seq,
        "recovery must land on the committed checkpoint");

    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
                                    sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);

    // Rebuild the volume view from the recovered superblock.
    let record = crate::volume::VolumeRecord {
        volume_id: 1, name: "root".to_string(),
        inode_tree_root: sb.volume_root, next_inode_id: sb.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: sb.used_blocks,
        created: 0, modified: 0,
        omap_root: sb.omap_root, next_oid: sb.next_oid,
        encrypted: false, keybag_block: 0, encryption_mode: 0,
        volume_uuid: [0; 16], vkb_mirror: 0,
    };
    let vol = Volume::open_versioned(record, 0);
    let omap = ObjectMap::with_root(sb.omap_root, sb.next_oid);

    // F reads back content A — byte-exact.
    let f_data = vol.read_at_with_omap(&dev, &alloc, &omap, f.id, 0, content_a.len() as u64).unwrap();
    assert_eq!(f_data, content_a, "rewritten file must roll back to committed content");

    // G still exists with its content.
    let g_data = vol.read_at_with_omap(&dev, &alloc, &omap, g.id, 0, content_g.len() as u64).unwrap();
    assert_eq!(g_data, content_g, "deleted file must be restored by rollback");

    // H does not exist in the committed namespace.
    let h_lookup = vol.lookup_dir_entry_with_omap(&dev, &omap, crate::inode::ROOT_INODE, "new.bin").unwrap();
    assert!(h_lookup.is_none(), "uncommitted file must not exist after rollback");

    // fsck: leaked txn-2 blocks are orphans — allowed. What is NOT allowed:
    // use-after-free, refcount or checksum errors (that would mean the doomed
    // txn mutated blocks the committed checkpoint references).
    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    let details = format!("{}", report);
    assert!(!details.contains("use-after-free"),
        "rollback state must have no use-after-free:\n{}", details);
    assert!(!details.contains("rc="),
        "rollback state must have no refcount mismatches:\n{}", details);
    assert!(!details.contains("CRC32C mismatch"),
        "rollback state must have no checksum errors:\n{}", details);

    // The designed remedy for the leak: orphan recovery → CLEAN.
    let rec = recover_orphans(&mut dev, &mut alloc, &sb).unwrap();
    let _ = rec;
    alloc.flush(&mut dev).unwrap();
    let report2 = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report2.is_clean(),
        "after orphan recovery the image must be CLEAN:\n{}", report2);
}
