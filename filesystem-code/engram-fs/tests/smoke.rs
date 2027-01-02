/// Smoke tests — Sprint 7/8a/8b exit gates.
///
/// Each test exercises a full workflow end-to-end and verifies fsck CLEAN.
/// These are integration tests that use the public API.

use tempfile::TempDir;

use engram_core::allocator::Allocator;
use engram_core::block::BlockDevice;
use engram_core::checkpoint::FIRST_DATA_BLOCK;
use engram_core::fsck;
use engram_core::inode::{InodeType, ROOT_INODE};
use engram_core::omap::{ObjectMap, OID_FIRST};
use engram_core::snapshot::{ChangeType, SnapshotCatalog, snapshot_create, snapshot_delete, snapshot_diff};
use engram_core::superblock::Superblock;
use engram_core::volume::Volume;

/// Build a Superblock from current state (for fsck / snapshot).
fn build_sb(
    blocks: u64, alloc: &Allocator, vol: &Volume, omap: &ObjectMap,
    catalog: &SnapshotCatalog,
) -> Superblock {
    build_sb_with_container_omap(blocks, alloc, vol, omap, catalog, None)
}

/// Build a Superblock from current state, optionally including container omap.
fn build_sb_with_container_omap(
    blocks: u64, alloc: &Allocator, vol: &Volume, omap: &ObjectMap,
    catalog: &SnapshotCatalog, container_omap: Option<&ObjectMap>,
) -> Superblock {
    let mut sb = Superblock::new(blocks, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    // fsck symmetry: without this the checksum B-tree nodes look like orphans.
    sb.checksum_tree_root = alloc.checksum_tree_root();
    sb.snapshot_catalog_root = catalog.root();
    if let Some(co) = container_omap {
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
    }
    sb
}

// ── Smoke A: mkfs → populate → chmod/chown → snapshot → fsck ─────

#[test]
fn smoke_a_chmod_chown_snapshot_fsck() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_a.img");
    let blocks = 1000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_a", 0, 0).unwrap();

    // Create a file with data.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"smoke test data A").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "testfile.txt", file.id, InodeType::File).unwrap();

    // chmod: change mode to 0o755.
    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    inode.mode = 0o755;
    inode.uid = 1000;
    inode.gid = 1000;
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &inode).unwrap();

    // Verify mode persists.
    let check = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    assert_eq!(check.mode, 0o755);
    assert_eq!(check.uid, 1000);
    assert_eq!(check.gid, 1000);

    // Snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();
    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap_a", 1).unwrap();

    // fsck.
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let sb = build_sb_with_container_omap(blocks, &alloc, &vol, &omap, &catalog, Some(&container_omap));
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "SMOKE A: fsck must be CLEAN after chmod/chown + snapshot:\n{}", report);
}

// ── Smoke B: symlink create → readlink → snapshot → fsck ─────────

#[test]
fn smoke_b_symlink_snapshot_fsck() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_b.img");
    let blocks = 1000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_b", 0, 0).unwrap();

    // Create a symlink.
    let sym = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Symlink).unwrap();
    assert!(sym.is_symlink());
    assert_eq!(sym.mode, 0o777);

    let target = b"/usr/local/bin/tool";
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, sym.id, 0, target).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "link_to_tool", sym.id, InodeType::Symlink).unwrap();

    // readlink: read back target.
    let readback = vol.read_at_with_omap(&mut dev, &alloc, &omap, sym.id, 0, sym.size + target.len() as u64).unwrap();
    assert_eq!(&readback, target);

    // Snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();
    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap_b", 1).unwrap();

    // fsck.
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let sb = build_sb_with_container_omap(blocks, &alloc, &vol, &omap, &catalog, Some(&container_omap));
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "SMOKE B: fsck must be CLEAN after symlink + snapshot:\n{}", report);
}

// ── Smoke C: hardlink → unlink original → read via link → fsck ───

#[test]
fn smoke_c_hardlink_unlink_read_fsck() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_c.img");
    let blocks = 1000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_c", 0, 0).unwrap();

    // Create a file.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"hardlink smoke data").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "original", file.id, InodeType::File).unwrap();

    // Hard link: increment link_count + add second dir entry.
    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    inode.link_count = 2;
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &inode).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "hardlink", file.id, InodeType::File).unwrap();

    // Unlink "original": remove dir entry, decrement link_count.
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "original").unwrap();
    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    inode.link_count -= 1;
    assert_eq!(inode.link_count, 1);
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &inode).unwrap();

    // Read via remaining link — data intact.
    let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, file.id, 0, 19).unwrap();
    assert_eq!(&data, b"hardlink smoke data");

    // Verify "original" is gone.
    let gone = vol.lookup_dir_entry_with_omap(&mut dev, &omap, ROOT_INODE, "original").unwrap();
    assert!(gone.is_none());

    // "hardlink" still there.
    let entry = vol.lookup_dir_entry_with_omap(&mut dev, &omap, ROOT_INODE, "hardlink")
        .unwrap().unwrap();
    assert_eq!(entry.inode_id, file.id);

    // fsck.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let catalog = SnapshotCatalog::new();
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "SMOKE C: fsck must be CLEAN after hardlink + unlink:\n{}", report);
}

// ── Smoke D: xattr set/get/list → snapshot → fsck ──────────────────

#[test]
fn smoke_d_xattr_snapshot_fsck() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_d.img");
    let blocks = 1000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_d", 0, 0).unwrap();

    // Create a file with data.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"xattr smoke data").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "testfile.txt", file.id, InodeType::File).unwrap();

    // Set xattrs on the file.
    vol.set_xattr_with_omap(&mut dev, &mut alloc, &mut omap, file.id,
        "user.author", b"engram", 0).unwrap();
    vol.set_xattr_with_omap(&mut dev, &mut alloc, &mut omap, file.id,
        "user.version", b"1.0", 0).unwrap();

    // Set xattr on root directory too.
    vol.set_xattr_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "user.label", b"root-dir", 0).unwrap();

    // Verify xattrs are readable.
    let val = vol.get_xattr_with_omap(&mut dev, &omap, file.id, "user.author").unwrap();
    assert_eq!(val, Some(b"engram".to_vec()));

    let names = vol.list_xattrs_with_omap(&mut dev, &omap, file.id).unwrap();
    assert_eq!(names.len(), 2);

    let dir_val = vol.get_xattr_with_omap(&mut dev, &omap, ROOT_INODE, "user.label").unwrap();
    assert_eq!(dir_val, Some(b"root-dir".to_vec()));

    // Snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();
    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap_d", 1).unwrap();

    // Modify xattr after snapshot (CoW divergence).
    vol.set_xattr_with_omap(&mut dev, &mut alloc, &mut omap, file.id,
        "user.author", b"engram-v2", 0).unwrap();

    // Remove one xattr.
    vol.remove_xattr_with_omap(&mut dev, &mut alloc, &mut omap, file.id, "user.version").unwrap();

    // Verify post-modification state.
    let val2 = vol.get_xattr_with_omap(&mut dev, &omap, file.id, "user.author").unwrap();
    assert_eq!(val2, Some(b"engram-v2".to_vec()));
    let gone = vol.get_xattr_with_omap(&mut dev, &omap, file.id, "user.version").unwrap();
    assert_eq!(gone, None);

    // fsck.
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let sb = build_sb_with_container_omap(blocks, &alloc, &vol, &omap, &catalog, Some(&container_omap));
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "SMOKE D: fsck must be CLEAN after xattr + snapshot:\n{}", report);
}

// ── Smoke F: chunk-based allocation → write files → snapshot → fsck ──

#[test]
fn smoke_f_chunk_allocation_fsck() {
    use engram_core::bitmap::bitmap_blocks_needed;
    use engram_core::allocator::refcount_blocks_needed;
    use engram_core::spaceherd::cib_blocks_needed;
    use engram_core::block::BLOCK_SIZE;
    use engram_core::checkpoint;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_f.img");
    let blocks = 1000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();

    // Full mkfs layout with CIB: [checkpoint:64][bitmap:N][CIB:M][data...]
    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(blocks);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(blocks);
    let refcount_start = cib_start + cib_blocks;
    let refcount_blocks = refcount_blocks_needed(blocks);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, blocks, cib_start);
    for _ in 0..metadata_blocks { alloc.alloc().unwrap(); }

    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_f", 0, 0).unwrap();

    // Create several files with data.
    for i in 0..5u8 {
        let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, f.id, 0, &vec![i; BLOCK_SIZE * 2]).unwrap();
        vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
            &format!("file_{}.bin", i), f.id, InodeType::File).unwrap();
    }

    // Flush and build superblock with CIB fields.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(blocks, bitmap_start, bitmap_blocks, refcount_start, refcount_blocks);
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;

    // Take a snapshot.
    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap_f", 1).unwrap();
    sb.snapshot_catalog_root = catalog.root();

    // Flush again after snapshot.
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // Commit checkpoint.
    checkpoint::checkpoint_format(&mut dev, &sb).unwrap();

    // fsck must be CLEAN — CIB verification included.
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.cib_errors, 0,
        "SMOKE F: CIB verification must pass:\n{}", report);
    assert_eq!(report.bitmap_errors, 0,
        "SMOKE F: no bitmap errors:\n{}", report);
    assert_eq!(report.refcount_mismatches, 0,
        "SMOKE F: no refcount mismatches:\n{}", report);
    assert!(report.is_clean(),
        "SMOKE F: fsck must be CLEAN with chunk-based allocation:\n{}", report);

    // Verify CIB blocks are in reachable set (not orphaned).
    assert_eq!(report.bitmap_errors, 0,
        "SMOKE F: CIB blocks should be reachable, no orphans:\n{}", report);
}

// ── Smoke E: integrity sampling → write → fsck + scrub ──────────────

#[test]
fn smoke_e_integrity_sampling_fsck() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_e.img");
    let blocks = 1000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_e", 0, 0).unwrap();

    // Enable CRC32C sampling (factor=1 = every block checksummed).
    // Note: CRC32C footer occupies last 4 bytes of sampled blocks,
    // so we use data sizes that don't fill the last 4 bytes of each block.
    vol.sampling_factor = 1;

    // Create a file with data smaller than BLOCK_SIZE so CRC32C footer doesn't
    // overwrite user data (footer is at [4092..4096]).
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let data_a = vec![0xABu8; 2000]; // well within one block
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, &data_a).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "sampled_file.bin", file.id, InodeType::File).unwrap();

    // Create a second file (single block).
    let file2 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file2.id, 0, b"short data").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "small.txt", file2.id, InodeType::File).unwrap();

    // Read back and verify data is correct (implicit CRC32C verification on read).
    let readback = vol.read_at_with_omap(&mut dev, &alloc, &omap, file.id, 0, 2000).unwrap();
    assert_eq!(readback.len(), 2000);
    assert!(readback.iter().all(|&b| b == 0xAB));

    let readback2 = vol.read_at_with_omap(&mut dev, &alloc, &omap, file2.id, 0, 10).unwrap();
    assert_eq!(&readback2, b"short data");

    // Snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();
    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap_e", 1).unwrap();

    // Flush everything.
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    // Build superblock with sampling_factor set.
    let mut sb = build_sb_with_container_omap(blocks, &alloc, &vol, &omap, &catalog, Some(&container_omap));
    sb.sampling_factor = 1;

    // fsck must be CLEAN.
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "SMOKE E: fsck must be CLEAN with integrity sampling:\n{}", report);
    assert_eq!(report.data_checksum_errors, 0);

    // Scrub must also be CLEAN.
    let scrub_report = fsck::scrub(&mut dev, &sb, false);
    assert!(scrub_report.is_clean(),
        "SMOKE E: scrub must be CLEAN:\n{}", scrub_report);
    assert!(scrub_report.blocks_verified > 0, "scrub should have verified some blocks");

    // Full scrub.
    let full_report = fsck::scrub(&mut dev, &sb, true);
    assert!(full_report.is_clean(),
        "SMOKE E: full scrub must be CLEAN:\n{}", full_report);
    assert!(full_report.blocks_verified >= scrub_report.blocks_verified,
        "full scrub should verify at least as many blocks as regular scrub");
}

// ── Smoke G: resumable scrub end-to-end ──────────────────────────────

#[test]
fn smoke_g_resumable_scrub() {
    use engram_core::fsck::{ScrubState, scrub_resumable};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_g.img");
    let sidecar = dir.path().join("smoke_g.img.scrub");
    let blocks = 1000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_g", 0, 0).unwrap();

    // Enable full CRC32C sampling.
    vol.sampling_factor = 1;

    // Create several files.
    let mut file_ids = Vec::new();
    for i in 0..5u8 {
        let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        // Use data <= 4092 bytes so CRC32C footer doesn't overwrite user data.
        vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, f.id, 0, &vec![i; 2000]).unwrap();
        vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
            &format!("file_{}.bin", i), f.id, InodeType::File).unwrap();
        file_ids.push(f.id);
    }

    // Flush.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = build_sb(blocks, &alloc, &vol, &omap, &SnapshotCatalog::new());
    sb.sampling_factor = 1;

    // Phase 1: Full fresh scrub with sidecar.
    let report1 = scrub_resumable(&mut dev, &sb, true, None, Some(&sidecar));
    assert!(report1.is_clean(), "SMOKE G: fresh scrub must be CLEAN:\n{}", report1);
    assert!(report1.blocks_verified >= 5, "should verify at least 5 data blocks");

    // Verify sidecar was saved and marked complete.
    let state1 = ScrubState::load(&sidecar).unwrap().unwrap();
    assert!(state1.complete, "sidecar should be marked complete");
    assert_eq!(state1.checksum_errors, 0);

    // Phase 2: Simulate partial scrub by creating a non-complete state.
    // Resume from after the 2nd inode.
    let partial_state = ScrubState {
        last_inode_id: file_ids[1],
        inodes_verified: 3, // root + 2 files
        blocks_scanned: 2,
        blocks_verified: 2,
        checksum_errors: 0,
        affected_inodes: 0,
        complete: false,
        started_ns: ScrubState::now_ns(),
        last_checkpoint_ns: 0,
        last_volume_id: 1,
    };
    partial_state.save(&sidecar).unwrap();

    // Resume — should verify remaining files.
    let report2 = scrub_resumable(&mut dev, &sb, true, Some(partial_state), Some(&sidecar));
    assert!(report2.is_clean(), "SMOKE G: resumed scrub must be CLEAN:\n{}", report2);
    // Should have accumulated: 2 (prior) + 3 (remaining) = 5 total scanned.
    assert_eq!(report2.blocks_scanned, 5, "resumed scrub should accumulate all blocks");
    assert_eq!(report2.blocks_verified, 5, "full scrub verifies all blocks");

    // Phase 3: Verify sidecar is now marked complete after resume.
    let state2 = ScrubState::load(&sidecar).unwrap().unwrap();
    assert!(state2.complete, "sidecar should be complete after resumed scrub");
}

// ── Smoke H: multi-volume create/write/list/fsck ────────────────────

#[test]
fn smoke_i_compression() {
    use engram_core::bitmap::bitmap_blocks_needed;
    use engram_core::allocator::refcount_blocks_needed;
    use engram_core::spaceherd::cib_blocks_needed;
    use engram_core::compress::{compress_file_offline, decompress_file_offline, DEFAULT_ZSTD_LEVEL};
    use engram_core::fsck::scrub_resumable;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_i.img");
    let blocks = 4000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();

    // Full mkfs layout with CIB
    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(blocks);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(blocks);
    let refcount_start = cib_start + cib_blocks;
    let refcount_blocks = refcount_blocks_needed(blocks);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, blocks, cib_start);
    for _ in 0..metadata_blocks { alloc.alloc().unwrap(); }

    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_i", 0, 0).unwrap();

    // --- Phase 1: Create files with compressible data ---
    // Note: sampling_factor=0 (default) during writes — CRC32C footers would
    // overwrite data at [4092..4096] in each block, corrupting multi-block data.
    // Scrub deep check verifies compressed chunks independently of block CRC32C.

    // Small file (< 64KB)
    let small = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let small_data = vec![0xAAu8; 8000];
    vol.write_at_with_omap(&dev, &mut alloc, &mut omap, small.id, 0, &small_data).unwrap();
    vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
        "small.txt", small.id, InodeType::File).unwrap();

    // Multi-chunk file (> 64KB)
    let multi = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let multi_data = vec![0xBBu8; 150_000];
    vol.write_at_with_omap(&dev, &mut alloc, &mut omap, multi.id, 0, &multi_data).unwrap();
    vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
        "multi.bin", multi.id, InodeType::File).unwrap();

    // Uncompressed file (stays uncompressed for mixed-type testing)
    let plain = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let plain_data = vec![0xCCu8; 4000];
    vol.write_at_with_omap(&dev, &mut alloc, &mut omap, plain.id, 0, &plain_data).unwrap();
    vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
        "plain.txt", plain.id, InodeType::File).unwrap();

    // --- Phase 2: Compress small and multi files offline ---
    let stats_small = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, small.id, DEFAULT_ZSTD_LEVEL).unwrap();
    assert!(stats_small.blocks_after < stats_small.blocks_before, "small file should compress");
    let inode_small = vol.get_inode_with_omap(&dev, &omap, small.id).unwrap();
    assert!(inode_small.is_compressed(), "small file should be flagged compressed");

    let stats_multi = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, multi.id, DEFAULT_ZSTD_LEVEL).unwrap();
    assert!(stats_multi.blocks_after < stats_multi.blocks_before, "multi-chunk file should compress");

    // --- Phase 3: Transparent read ---
    let readback_small = vol.read_at_with_omap(&dev, &alloc, &omap, small.id, 0, 8000).unwrap();
    assert_eq!(readback_small, small_data, "compressed read must return original data");

    let readback_multi = vol.read_at_with_omap(&dev, &alloc, &omap, multi.id, 0, 150_000).unwrap();
    assert_eq!(readback_multi, multi_data, "multi-chunk compressed read must match");

    // Cross-chunk read: read spanning chunk boundary
    let cross_read = vol.read_at_with_omap(&dev, &alloc, &omap, multi.id, 65500, 200).unwrap();
    assert_eq!(cross_read, &multi_data[65500..65700]);

    // --- Phase 4: Snapshot with compressed files ---
    omap.flush(&dev, &mut alloc).unwrap();
    let mut catalog = SnapshotCatalog::new();
    let mut sb = Superblock::new(blocks, bitmap_start, bitmap_blocks, refcount_start, refcount_blocks);
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap_compressed", 1).unwrap();
    sb.snapshot_catalog_root = catalog.root();

    // --- Phase 5: Write triggers decompress ---
    vol.write_at_with_omap(&dev, &mut alloc, &mut omap, small.id, 0, b"PATCHED").unwrap();
    let inode_small_after = vol.get_inode_with_omap(&dev, &omap, small.id).unwrap();
    assert!(!inode_small_after.is_compressed(), "write should decompress the file");
    assert_eq!(inode_small_after.size, 8000);
    let patched = vol.read_at_with_omap(&dev, &alloc, &omap, small.id, 0, 8000).unwrap();
    assert_eq!(&patched[..7], b"PATCHED");
    assert_eq!(&patched[7..], &small_data[7..]);

    // --- Phase 6: Decompress multi-chunk file offline ---
    decompress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, multi.id).unwrap();
    let inode_multi_after = vol.get_inode_with_omap(&dev, &omap, multi.id).unwrap();
    assert!(!inode_multi_after.is_compressed(), "should be decompressed");
    let readback_multi2 = vol.read_at_with_omap(&dev, &alloc, &omap, multi.id, 0, 150_000).unwrap();
    assert_eq!(readback_multi2, multi_data, "decompressed data must match original");

    // --- Phase 7: fsck must be CLEAN ---
    container_omap.flush(&dev, &mut alloc).unwrap();
    omap.flush(&dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.snapshot_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "SMOKE I: fsck must be CLEAN after compress/decompress/write cycle:\n{}", report);

    // --- Phase 8: Re-compress multi file and do full scrub (deep check) ---
    let stats2 = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, multi.id, DEFAULT_ZSTD_LEVEL).unwrap();
    assert!(stats2.blocks_after < stats2.blocks_before);

    omap.flush(&dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    // sampling_factor=0: uncompressed blocks don't have CRC32C footers.
    // Deep scrub Layer 2 still verifies compressed chunk CRC32C independently.
    sb.sampling_factor = 0;

    let scrub_report = scrub_resumable(&mut dev, &sb, true, None, None);
    // Layer 2 deep check must pass — compressed chunks verified without errors.
    assert_eq!(scrub_report.compressed_chunk_errors, 0,
        "SMOKE I: compressed chunks must have 0 errors:\n{}", scrub_report);
    assert!(scrub_report.compressed_chunks_verified > 0,
        "deep scrub should verify compressed chunks");
}

#[test]
fn smoke_h_multi_volume() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_h.img");
    let path_str = path.to_str().unwrap();

    // Step 1: mkfs creates image with "root" volume in catalog.
    engram_core::fuse_fs::mkfs(path_str, 5000).unwrap();

    // Step 2: Create "data" volume with quota=50.
    engram_core::fuse_fs::volume_create(path_str, "data", 50, 0, None).unwrap();

    // Step 3: Write files to "root" volume.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        let mut vol = Volume::open_versioned(record, 0);
        let file = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_at_with_omap(&dev, &mut alloc, &mut omap, file.id, 0, b"root volume data").unwrap();
        vol.add_dir_entry_with_omap(
            &dev, &mut alloc, &mut omap, ROOT_INODE,
            "root_file.txt", file.id, InodeType::File,
        ).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        // Sync legacy fields.
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.record.used_blocks;
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // Step 4: Write files to "data" volume.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "data", true).unwrap();
        let mut vol = Volume::open_versioned(record, 0);
        let file = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_at_with_omap(&dev, &mut alloc, &mut omap, file.id, 0, b"data volume content").unwrap();
        vol.add_dir_entry_with_omap(
            &dev, &mut alloc, &mut omap, ROOT_INODE,
            "data_file.txt", file.id, InodeType::File,
        ).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // Step 5: Verify volume list shows both volumes with correct data.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let catalog = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        let vols = catalog.list(&dev, &container_omap).unwrap();
        assert_eq!(vols.len(), 2, "should have 2 volumes");
        assert_eq!(vols[0].name, "root");
        assert_eq!(vols[1].name, "data");
        assert_eq!(vols[1].quota_blocks, 50);
        assert!(vols[0].used_blocks > 0, "root volume should have used blocks");
        assert!(vols[1].used_blocks > 0, "data volume should have used blocks");
    }

    // Step 6: fsck must be CLEAN.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "SMOKE H: fsck must be CLEAN:\n{}", report);
        assert_eq!(report.volume_count, 2, "fsck should find 2 volumes");
        assert_eq!(report.volumes_checked, 2, "fsck should check 2 volumes");
    }
}

#[test]
fn smoke_j_multi_volume_full_lifecycle() {
    use engram_core::volume::{VolumeCatalog, move_file_cross_volume};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_j.img");
    let path_str = path.to_str().unwrap();

    // ── Step 1: mkfs + create "data" volume ──
    engram_core::fuse_fs::mkfs(path_str, 5000).unwrap();
    engram_core::fuse_fs::volume_create(path_str, "data", 100, 10, None).unwrap();

    // ── Step 2: Write files to both volumes ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();

        // Write to root.
        let (rec_root, mut omap_root) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        let mut vol_root = Volume::open_versioned(rec_root, 0);
        let f = vol_root.create_inode_with_omap(&dev, &mut alloc, &mut omap_root, InodeType::File).unwrap();
        vol_root.write_file_with_omap(&dev, &mut alloc, &mut omap_root, f.id, b"root file data").unwrap();
        vol_root.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap_root, ROOT_INODE, "moveme.txt", f.id, InodeType::File).unwrap();
        vol_root.sync_record();
        omap_root.flush(&dev, &mut alloc).unwrap();
        vol_root.record.omap_root = omap_root.root();
        vol_root.record.next_oid = omap_root.next_oid();

        // Write to data.
        let (rec_data, mut omap_data) = engram_core::fuse_fs::load_volume(&dev, &sb, "data", true).unwrap();
        let mut vol_data = Volume::open_versioned(rec_data, 0);
        let f2 = vol_data.create_inode_with_omap(&dev, &mut alloc, &mut omap_data, InodeType::File).unwrap();
        vol_data.write_file_with_omap(&dev, &mut alloc, &mut omap_data, f2.id, b"data vol content").unwrap();
        vol_data.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap_data, ROOT_INODE, "stay.txt", f2.id, InodeType::File).unwrap();
        vol_data.sync_record();
        omap_data.flush(&dev, &mut alloc).unwrap();
        vol_data.record.omap_root = omap_data.root();
        vol_data.record.next_oid = omap_data.next_oid();

        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol_root.record).unwrap();
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol_data.record).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_root = vol_root.inode_tree_root();
        sb.omap_root = omap_root.root();
        sb.next_oid = omap_root.next_oid();
        sb.next_inode_id = vol_root.record.next_inode_id;
        sb.used_blocks = vol_root.record.used_blocks;
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // ── Step 3: Per-volume snapshot on root ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let (rec, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut snap_catalog = if sb.snapshot_catalog_root != 0 {
            engram_core::snapshot::SnapshotCatalog::with_root(sb.snapshot_catalog_root)
        } else {
            engram_core::snapshot::SnapshotCatalog::new()
        };
        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let snap_rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut snap_catalog, &mut container_omap, "root_snap", rec.volume_id).unwrap();
        assert_eq!(snap_rec.volume_id, rec.volume_id);
        sb.snapshot_catalog_root = snap_catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // ── Step 4: fsck CLEAN after snapshot ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "SMOKE J step 4: fsck must be CLEAN after per-volume snapshot:\n{}", report);
    }

    // ── Step 5: Cross-volume move root:/moveme.txt → data:/moved.txt ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();

        let (rec_root, mut omap_root) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        let mut vol_root = Volume::open_versioned(rec_root, 0);
        let (rec_data, mut omap_data) = engram_core::fuse_fs::load_volume(&dev, &sb, "data", true).unwrap();
        let mut vol_data = Volume::open_versioned(rec_data, 0);

        let new_id = move_file_cross_volume(
            &dev, &mut alloc,
            &mut vol_root, &mut omap_root,
            &mut vol_data, &mut omap_data,
            ROOT_INODE, "moveme.txt",
            ROOT_INODE, "moved.txt",
        ).unwrap();
        assert!(new_id > 0);

        // Verify file is in data volume.
        let data = vol_data.read_at_with_omap(&dev, &alloc, &omap_data, new_id, 0, 14).unwrap();
        assert_eq!(&data, b"root file data");

        // Verify file is gone from root.
        let entries = vol_root.list_dir_entries_with_omap(&dev, &omap_root, ROOT_INODE).unwrap();
        assert!(!entries.iter().any(|e| e.name == "moveme.txt"));

        // Persist.
        omap_root.flush(&dev, &mut alloc).unwrap();
        omap_data.flush(&dev, &mut alloc).unwrap();
        vol_root.record.omap_root = omap_root.root();
        vol_root.record.next_oid = omap_root.next_oid();
        vol_data.record.omap_root = omap_data.root();
        vol_data.record.next_oid = omap_data.next_oid();
        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol_root.record).unwrap();
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol_data.record).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_root = vol_root.inode_tree_root();
        sb.omap_root = omap_root.root();
        sb.next_oid = omap_root.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // ── Step 6: Volume rename ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.rename(&dev, &mut alloc, &mut container_omap, "data", "archive").unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

        // Verify rename.
        let mut dev2 = BlockDevice::open(&path).unwrap();
        let sb2 = engram_core::checkpoint::checkpoint_recover(&mut dev2).unwrap();
        let container_omap2 = engram_core::fuse_fs::load_container_omap(&sb2);
        let cat2 = VolumeCatalog::with_root(sb2.volume_catalog_root);
        assert!(cat2.lookup_by_name(&dev2, &container_omap2, "data").is_err());
        let rec = cat2.lookup_by_name(&dev2, &container_omap2, "archive").unwrap();
        assert_eq!(rec.quota_blocks, 100);
    }

    // ── Step 7: Set quota on renamed volume ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.set_quota(&dev, &mut alloc, &mut container_omap, "archive", 200).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

        let mut dev2 = BlockDevice::open(&path).unwrap();
        let sb2 = engram_core::checkpoint::checkpoint_recover(&mut dev2).unwrap();
        let container_omap2 = engram_core::fuse_fs::load_container_omap(&sb2);
        let cat2 = VolumeCatalog::with_root(sb2.volume_catalog_root);
        let rec = cat2.lookup_by_name(&dev2, &container_omap2, "archive").unwrap();
        assert_eq!(rec.quota_blocks, 200);
    }

    // ── Step 8: Delete volume with snapshots must fail ──
    {
        // "archive" still has snapshot "root_snap" pointing at the old "root" volume,
        // but the volume itself has content. volume_delete checks if volume is empty.
        let result = engram_core::fuse_fs::volume_delete(path_str, "archive", None);
        // volume_delete should fail because the volume is not empty.
        assert!(result.is_err(), "deleting non-empty volume should fail");
    }

    // ── Step 9: Final fsck CLEAN ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "SMOKE J step 9: final fsck must be CLEAN:\n{}", report);
        assert_eq!(report.volume_count, 2, "should have 2 volumes");
        assert!(report.snapshot_count >= 1, "should have at least 1 snapshot");
    }
}

// ── Smoke K: encrypted mkfs → write → read → rekey → fsck ──────

#[test]
fn smoke_k_encryption() {

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_k.img");
    let path_str = path.to_str().unwrap();
    let passphrase = b"test-passphrase-42";

    // ── Step 1: mkfs --encrypt ──
    engram_core::fuse_fs::mkfs_encrypted(path_str, 5000, passphrase).unwrap();

    // ── Step 1b: fsck right after mkfs (no files added) ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();

        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "SMOKE K step 1b: fsck must be CLEAN right after mkfs:\n{}", report);
    }

    // ── Step 2: Open encrypted image, write files, checkpoint ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();

        // Unlock volume with correct passphrase.
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        assert!(record.encrypted, "volume must be encrypted");
        assert!(record.keybag_block > 0, "keybag_block must be set");
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let mut vol = Volume::open_versioned(record, 0);

        // Create files.
        let f1 = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f1.id, b"encrypted file data one").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "secret.txt", f1.id, InodeType::File).unwrap();

        let f2 = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f2.id, b"another encrypted file").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "private.dat", f2.id, InodeType::File).unwrap();

        // Flush and checkpoint.
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();

        // Update volume catalog.
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        // Flush encrypted volume data to disk before clearing VEK.
        dev.sync().unwrap();


        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();

        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

        // Restore VEK (not needed since we drop dev, but for correctness).
    }

    // ── Step 3: Reopen with correct passphrase → verify data intact ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();

        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let vol = Volume::open(record, 0);

        // List root directory to find actual inode IDs.
        let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).unwrap();
        let secret_entry = entries.iter().find(|e| e.name == "secret.txt").expect("secret.txt not found");
        let private_entry = entries.iter().find(|e| e.name == "private.dat").expect("private.dat not found");

        let data1 = vol.read_at_with_omap(&dev, &alloc, &omap, secret_entry.inode_id, 0, 23).unwrap();
        assert_eq!(&data1, b"encrypted file data one", "file 1 data mismatch");

        let data2 = vol.read_at_with_omap(&dev, &alloc, &omap, private_entry.inode_id, 0, 22).unwrap();
        assert_eq!(&data2, b"another encrypted file", "file 2 data mismatch");
    }

    // ── Step 4: Open WITHOUT passphrase → encrypted data blocks are ciphertext ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        // Do NOT unlock — no VEK installed.
        // Attempting to read volume data will get ciphertext (or fail gracefully).
        assert!(record.encrypted, "volume should still be marked encrypted");
        // We don't attempt to read file data here because without VEK,
        // the B-tree nodes in the encrypted range will be ciphertext and
        // the volume operations will fail or return garbage.
    }

    // ── Step 5: Wrong passphrase → unlock fails ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let result = engram_core::fuse_fs::unlock_volume(&dev, &record, b"wrong-passphrase");
        assert!(result.is_err(), "wrong passphrase must fail to unlock");
    }

    // ── Step 6: fsck with passphrase → CLEAN ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();

        // Unlock before fsck.
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "SMOKE K step 6: fsck must be CLEAN with passphrase:\n{}", report);
    }

    // ── Step 7: Rekey — change passphrase ──
    let new_passphrase = b"new-secret-passphrase-99";
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();

        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();

        // Read and rekey the keybag. mkfs --encrypt is on the v2 hierarchy:
        // refill the slot under the new passphrase and write BOTH copies —
        // writing only the primary would leave the mirror opening the volume
        // with the old passphrase.
        let mut vkb = engram_core::fuse_fs::read_volume_keybag(
            &dev, record.keybag_block, record.vkb_mirror).unwrap();
        let (slot_idx, vek) = vkb.unlock(passphrase).unwrap();
        vkb.set_generation(vkb.generation() + 1);
        let uuid = vkb.volume_uuid;
        vkb.slots_mut()[slot_idx]
            .fill(&uuid, &vek, new_passphrase,
                engram_core::crypto::SLOT_KIND_PASSPHRASE, b"", 0)
            .unwrap();

        // Write new keybag to both blocks.
        let new_kb_data = vkb.to_block();
        dev.write_block_plain(record.keybag_block, &new_kb_data).unwrap();
        dev.write_block_plain(record.vkb_mirror, &new_kb_data).unwrap();

        // Checkpoint.
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // ── Step 8: Old passphrase fails after rekey ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let result = engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase);
        assert!(result.is_err(), "old passphrase must fail after rekey");
    }

    // ── Step 9: New passphrase works, data intact ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, new_passphrase).unwrap();

        let vol = Volume::open(record, 0);
        // Find secret.txt inode and verify data.
        let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).unwrap();
        let secret_entry = entries.iter().find(|e| e.name == "secret.txt").expect("secret.txt must survive rekey");
        let data1 = vol.read_at_with_omap(&dev, &alloc, &omap, secret_entry.inode_id, 0, 23).unwrap();
        assert_eq!(&data1, b"encrypted file data one", "file 1 data must survive rekey");
    }

    // ── Step 10: Final fsck CLEAN with new passphrase ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, new_passphrase).unwrap();

        let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "SMOKE K step 10: final fsck must be CLEAN after rekey:\n{}", report);
    }
}

// ── Smoke L: TRIM + defrag end-to-end ────────────────────────────

#[test]
fn smoke_l_trim_defrag() {
    use engram_core::bitmap::bitmap_blocks_needed;
    use engram_core::allocator::refcount_blocks_needed;
    use engram_core::spaceherd::cib_blocks_needed;
    use engram_core::block::BLOCK_SIZE;
    use engram_core::inode::Extent;
    use engram_core::defrag::{analyze_fragmentation, defrag_volume, DEFAULT_THRESHOLD};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_l.img");
    let blocks = 4096u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();

    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(blocks);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(blocks);
    let refcount_start = cib_start + cib_blocks;
    let refcount_blocks = refcount_blocks_needed(blocks);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, blocks, cib_start);
    for _ in 0..metadata_blocks { alloc.alloc().unwrap(); }

    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_l", 0, 0).unwrap();

    // ── Step 1: Create 3 fragmented files (20 scattered single-block extents each) ──
    // MIN_BLOCKS_FOR_DEFRAG = 16, so files need >= 16 blocks to qualify.
    let mut frag_ids = Vec::new();
    for fi in 0..3u8 {
        let inode = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            &format!("frag_{}.dat", fi), inode.id, InodeType::File).unwrap();

        // Allocate interleaved: file block, gap block, file block, gap block...
        let mut file_addrs = Vec::new();
        let mut gap_addrs = Vec::new();
        for _ in 0..20 {
            let fb = alloc.alloc().unwrap();
            file_addrs.push(fb);
            let gb = alloc.alloc().unwrap();
            gap_addrs.push(gb);
        }
        // Free gap blocks to create holes.
        for addr in gap_addrs {
            alloc.unref_block(addr).unwrap();
        }

        // Write data to file blocks.
        for (i, &addr) in file_addrs.iter().enumerate() {
            let mut buf = [0u8; BLOCK_SIZE];
            buf[0] = 0xAA;
            buf[1] = fi;
            buf[2] = i as u8;
            dev.write_block(addr, &buf).unwrap();
        }

        // Set scattered extents on inode.
        let extents: Vec<Extent> = file_addrs.iter().map(|&a| Extent { start: a, count: 1 }).collect();
        let mut updated = inode;
        updated.extents = extents;
        updated.size = 20 * BLOCK_SIZE as u64;
        vol.update_inode_with_omap(&dev, &mut alloc, &mut omap, &updated).unwrap();

        frag_ids.push(updated.id);
    }

    // Also create 2 contiguous files (should NOT be defragged).
    for ci in 0..2u8 {
        let inode = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_at_with_omap(&dev, &mut alloc, &mut omap, inode.id, 0, &vec![ci + 0x10; BLOCK_SIZE * 3]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            &format!("clean_{}.dat", ci), inode.id, InodeType::File).unwrap();
    }

    // Flush and build superblock.
    omap.flush(&dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(blocks, bitmap_start, bitmap_blocks, refcount_start, refcount_blocks);
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.sampling_factor = 64;

    // ── Step 2: Analyze fragmentation ──
    let frag_report = analyze_fragmentation(&dev, vol.inode_tree_root(), &omap, DEFAULT_THRESHOLD).unwrap();
    assert_eq!(frag_report.total_files, 5, "3 fragmented + 2 contiguous");
    assert_eq!(frag_report.fragmented_files, 3, "3 files with 20 extents each");

    // ── Step 3: Defrag with threshold 3 ──
    let defrag_report = defrag_volume(&dev, &mut alloc, &mut vol, &mut omap,
        3, sb.sampling_factor, false).unwrap();
    assert_eq!(defrag_report.files_defragged, 3);
    assert!(defrag_report.total_blocks_moved > 0);

    // ── Step 4: Re-analyze — should be much less fragmented ──
    let post_report = analyze_fragmentation(&dev, vol.inode_tree_root(), &omap, DEFAULT_THRESHOLD).unwrap();
    assert!(post_report.fragmented_files < frag_report.fragmented_files,
        "defrag should reduce fragmented file count");

    // ── Step 5: Verify data integrity after defrag ──
    for (fi, &fid) in frag_ids.iter().enumerate() {
        let inode = vol.get_inode_with_omap(&dev, &omap, fid).unwrap();
        // Check first block data.
        let addrs: Vec<u64> = inode.all_block_addrs().collect();
        assert_eq!(addrs.len(), 20, "file {} should still have 20 blocks", fi);
        let mut buf = [0u8; BLOCK_SIZE];
        dev.read_block(addrs[0], &mut buf).unwrap();
        assert_eq!(buf[0], 0xAA, "file {} data integrity", fi);
        assert_eq!(buf[1], fi as u8, "file {} id tag", fi);
        assert_eq!(buf[2], 0, "file {} block 0", fi);
    }

    // ── Step 6: fsck → CLEAN (includes fragmentation info) ──
    omap.flush(&dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "SMOKE L step 6: fsck must be CLEAN after defrag:\n{}", report);

    // ── Step 7: Delete 2 files to create free space, then checkpoint ──
    for fi in 0..2u8 {
        let name = format!("frag_{}.dat", fi);
        let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).unwrap();
        let entry = entries.iter().find(|e| e.name == name).unwrap();
        let inode = vol.get_inode_with_omap(&dev, &omap, entry.inode_id).unwrap();
        // Free data blocks.
        for addr in inode.all_block_addrs() {
            alloc.unref_block(addr).unwrap();
        }
        vol.remove_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, &name).unwrap();
        vol.delete_inode_with_omap(&dev, &mut alloc, &mut omap, entry.inode_id).unwrap();
    }

    // ── Step 8: Offline trim → verify blocks trimmed ──
    omap.flush(&dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    // flush_trim was called by alloc.flush() which queues trims; now flush them.
    dev.flush_trim().unwrap();

    // Also do offline trim to verify the API. force=true: this exercises the
    // punch path itself, and the superblock here is mid-update (the test builds
    // the final one below), so the verify pass would have nothing coherent to
    // check. The refusal path has its own coverage in space_test.rs.
    let trim_report = engram_core::fuse_fs::trim_image(&mut dev, &alloc, &sb, false, true).unwrap();
    assert!(trim_report.blocks_trimmed > 0, "should have free blocks to trim");

    // ── Step 9: Final fsck → CLEAN ──
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let final_report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(final_report.is_clean(),
        "SMOKE L step 9: final fsck must be CLEAN:\n{}", final_report);
}

// ── Smoke M: TRIM + defrag with encryption ──────────────────────

#[test]
fn smoke_m_trim_defrag_encrypted() {
    use engram_core::block::{BLOCK_SIZE, zero_block};
    use engram_core::inode::Extent;
    use engram_core::defrag::{analyze_fragmentation, defrag_volume, DEFAULT_THRESHOLD};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_m.img");
    let path_str = path.to_str().unwrap();
    let passphrase = b"defrag-trim-test-42";

    // ── Step 1: mkfs --encrypt ──
    engram_core::fuse_fs::mkfs_encrypted(path_str, 5000, passphrase).unwrap();

    // ── Step 2: Open encrypted, create fragmented files, checkpoint ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();

        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut vol = Volume::open_versioned(record, 0);

        // Create 2 fragmented files with 20 scattered extents each (>= MIN_BLOCKS_FOR_DEFRAG=16).
        for fi in 0..2u8 {
            let inode = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
            vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
                &format!("enc_frag_{}.dat", fi), inode.id, InodeType::File).unwrap();

            let mut file_addrs = Vec::new();
            let mut gap_addrs = Vec::new();
            for _ in 0..20 {
                // Through the volume, so the block is charged against its
                // quota. Raw `alloc.alloc()` builds a file the volume does not
                // know it holds, and fsck is right to call that a drift.
                let fb = vol.alloc_block(&mut alloc).unwrap();
                file_addrs.push(fb);
                let gb = alloc.alloc().unwrap();
                gap_addrs.push(gb);
            }
            for addr in gap_addrs {
                alloc.unref_block(addr).unwrap();
            }

            for (i, &addr) in file_addrs.iter().enumerate() {
                let mut buf = zero_block();
                buf[0] = 0xBB;
                buf[1] = fi;
                buf[2] = i as u8;
                dev.write_block(addr, &buf).unwrap();
            }

            let extents: Vec<Extent> = file_addrs.iter().map(|&a| Extent { start: a, count: 1 }).collect();
            let mut updated = inode;
            updated.extents = extents;
            updated.size = 20 * BLOCK_SIZE as u64;
            vol.update_inode_with_omap(&dev, &mut alloc, &mut omap, &updated).unwrap();
        }

        // Also create 1 normal file.
        let nf = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, nf.id, b"normal encrypted data").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "normal.txt", nf.id, InodeType::File).unwrap();

        // Flush + checkpoint (with VEK take/restore pattern).
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();

        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        dev.sync().unwrap();

        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();

        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    }

    // ── Step 3: Reopen, analyze fragmentation ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let frag_report = analyze_fragmentation(&dev, record.inode_tree_root, &omap, DEFAULT_THRESHOLD).unwrap();
        assert_eq!(frag_report.fragmented_files, 2, "2 encrypted fragmented files");
    }

    // ── Step 4: Reopen, defrag ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();

        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut vol = Volume::open_versioned(record, 0);

        let defrag_report = defrag_volume(&dev, &mut alloc, &mut vol, &mut omap,
            DEFAULT_THRESHOLD, sb.sampling_factor, false).unwrap();
        assert_eq!(defrag_report.files_defragged, 2);

        // Verify data integrity.
        let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).unwrap();
        for entry in &entries {
            if entry.name.starts_with("enc_frag_") {
                let inode = vol.get_inode_with_omap(&dev, &omap, entry.inode_id).unwrap();
                let addrs: Vec<u64> = inode.all_block_addrs().collect();
                assert_eq!(addrs.len(), 20, "{} should have 20 blocks", entry.name);
                let mut buf = zero_block();
                dev.read_block(addrs[0], &mut buf).unwrap();
                assert_eq!(buf[0], 0xBB, "{} data integrity", entry.name);
            }
        }

        // Flush + checkpoint.
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;

        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        dev.sync().unwrap();

        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();

        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    }

    // ── Step 5: Offline trim on encrypted image ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();

        // Unlock before trim (needed to read bitmap).
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();

        let trim_report = engram_core::fuse_fs::trim_image(&mut dev, &alloc, &sb, false, true).unwrap();
        assert!(trim_report.blocks_trimmed > 0, "encrypted image should have free blocks to trim");
    }

    // ── Step 6: Final fsck → CLEAN ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();

        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
        ).unwrap();
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(),
            "SMOKE M: final fsck must be CLEAN after encrypted defrag + trim:\n{}", report);
    }
}

// ── Smoke N: partial copy_file_range (Sprint 12.2) ──────────────────

#[test]
fn smoke_n_partial_clone() {
    use engram_core::block::BLOCK_SIZE;
    use engram_core::clone::clone_range_with_omap;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_n.img");
    let blocks = 2000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_n", 0, 0).unwrap();
    let catalog = SnapshotCatalog::new();

    let bs = BLOCK_SIZE as u64;

    // ── Step 1: Create source file with 20 blocks of patterned data ──
    let source = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let mut src_data = Vec::new();
    for i in 0u8..20 {
        src_data.extend(vec![i + 0x30; BLOCK_SIZE]);
    }
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, source.id, &src_data).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "source.dat", source.id, InodeType::File).unwrap();

    // ── Step 2: Create empty dest file ──
    let dest = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "dest.dat", dest.id, InodeType::File).unwrap();

    // ── Step 3: Block-aligned partial clone — blocks 5..15 (10 blocks) ──
    let cloned = clone_range_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        source.id, dest.id, 5 * bs, 0, 10 * bs, 64,
    ).unwrap();
    assert_eq!(cloned, 10 * bs, "should clone exactly 10 blocks");

    // ── Step 4: Verify shared blocks have refcount 2 ──
    let src_inode = vol.get_inode_with_omap(&mut dev, &omap, source.id).unwrap();
    for logical in 5..15u64 {
        let addr = src_inode.resolve_block(logical).unwrap();
        let rc = alloc.refcount(addr).unwrap();
        assert_eq!(rc, 2, "SMOKE N: shared block at logical {} should have refcount 2, got {}", logical, rc);
    }

    // ── Step 5: Verify dest data matches source blocks 5..15 ──
    for block in 0..10usize {
        let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest.id, (block as u64) * bs, bs).unwrap();
        let expected = (block + 5) as u8 + 0x30;
        assert!(data.iter().all(|&b| b == expected),
            "SMOKE N: dest block {} should be 0x{:02x}, got 0x{:02x}", block, expected, data[0]);
    }

    // ── Step 6: Unaligned partial clone into a second dest ──
    let dest2 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "dest2.dat", dest2.id, InodeType::File).unwrap();

    // Clone with unaligned head and tail: offset 100, len = 3*BLOCK_SIZE + 500.
    let unaligned_len = 3 * bs + 500;
    let cloned2 = clone_range_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        source.id, dest2.id, 100, 0, unaligned_len, 64,
    ).unwrap();
    assert_eq!(cloned2, unaligned_len, "should clone exact byte count");

    // Verify first byte: source offset 100 is in block 0 (data = 0x30).
    let head = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest2.id, 0, 1).unwrap();
    assert_eq!(head[0], 0x30, "SMOKE N: unaligned head byte should be 0x30");

    // ── Step 7: Flush and fsck → CLEAN ──
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "SMOKE N: fsck must be CLEAN after partial clone:\n{}", report);
}

// ── Smoke O: CAB (CIB Address Block) verification ──────────────────

#[test]
fn smoke_o_cab_verification() {
    use engram_core::spaceherd::{SpaceHerd, cib_blocks_needed, cab_blocks_needed,
                                CHUNK_SIZE, CAB_THRESHOLD};
    use engram_core::checkpoint;

    let dir = TempDir::new().unwrap();

    // ── Part 1: Normal mkfs (small image) has no CAB ──
    let path1 = dir.path().join("smoke_o_no_cab.img");
    let path1_str = path1.to_str().unwrap();
    engram_core::fuse_fs::mkfs(path1_str, 5000).unwrap();

    let mut dev1 = BlockDevice::open(&path1).unwrap();
    let sb1 = checkpoint::checkpoint_recover(&mut dev1).unwrap();
    assert_eq!(sb1.cab_start, 0, "SMOKE O: small image should have no CAB");
    assert_eq!(sb1.cab_block_count, 0, "SMOKE O: small image should have cab_block_count=0");

    // fsck should be CLEAN.
    let alloc1 = Allocator::load(&mut dev1, sb1.checkpoint_seq, sb1.bitmap_start, sb1.refcount_tree_root,
                                  sb1.block_count, sb1.cib_start).unwrap();
    let report1 = fsck::fsck(&mut dev1, &alloc1, &sb1);
    assert!(report1.is_clean(),
        "SMOKE O: fsck on small image should be CLEAN:\n{}", report1);

    // ── Part 2: Manual CAB setup + flush + load + verify ──
    // Create a moderately sized image and manually attach CAB to SpaceHerd.
    let path2 = dir.path().join("smoke_o_cab.img");
    let total_blocks = CHUNK_SIZE * 4 + 500; // 4+ chunks, 1 CIB block
    let mut dev2 = BlockDevice::create(&path2, total_blocks + 200).unwrap();

    let cib_start = 64u64;
    let cib_blocks = cib_blocks_needed(total_blocks);
    assert!(cib_blocks <= CAB_THRESHOLD,
        "test setup: need <= {} CIB blocks, got {}", CAB_THRESHOLD, cib_blocks);

    // Even though this is below threshold, manually set up CAB for testing.
    let cab_start = cib_start + cib_blocks;
    let cab_blks = 1u64;

    let mut sm = SpaceHerd::new(total_blocks, cib_start);
    sm.update_free_count(0, -100);
    sm.update_free_count(2, -50);
    sm.setup_cab(cab_start, cab_blks);
    assert!(sm.has_cab(), "SMOKE O: SpaceHerd should have CAB after setup");

    // Verify CAB entries have expected structure.
    let entries = sm.cab_entries().unwrap();
    assert_eq!(entries.len(), cib_blocks as usize,
        "SMOKE O: CAB should have one entry per CIB block");
    for (i, entry) in entries.iter().enumerate() {
        assert_eq!(entry.cib_block_addr, cib_start + i as u64,
            "SMOKE O: CAB entry {} should point to CIB block {}", i, cib_start + i as u64);
    }

    // Flush and reload.
    sm.flush(&mut dev2).unwrap();

    let mut sm2 = SpaceHerd::load(&mut dev2, cib_start, total_blocks).unwrap();
    sm2.load_cab(&mut dev2, cab_start, cab_blks).unwrap();
    assert!(sm2.has_cab(), "SMOKE O: reloaded SpaceHerd should have CAB");

    // Verify roundtrip accuracy.
    let e1 = sm.cab_entries().unwrap();
    let e2 = sm2.cab_entries().unwrap();
    assert_eq!(e1.len(), e2.len());
    for (a, b) in e1.iter().zip(e2.iter()) {
        assert_eq!(a.cib_block_addr, b.cib_block_addr,
            "SMOKE O: cib_block_addr mismatch after roundtrip");
        assert_eq!(a.total_free, b.total_free,
            "SMOKE O: total_free mismatch after roundtrip");
    }

    // Allocation via CAB should still work.
    let best = sm2.best_chunk().unwrap();
    // chunk 1 or 3 should be best (full free_count), not 0 (-100) or 2 (-50).
    let best_free = sm2.chunks()[best].free_count;
    assert_eq!(best_free, CHUNK_SIZE as u32,
        "SMOKE O: best chunk should have full free_count");

    // ── Part 3: Verify cab_blocks_needed thresholds ──
    assert_eq!(cab_blocks_needed(CAB_THRESHOLD), 0,
        "SMOKE O: at threshold, no CAB needed");
    assert!(cab_blocks_needed(CAB_THRESHOLD + 1) > 0,
        "SMOKE O: above threshold, CAB needed");
}

// ── Smoke P: Snapshot-to-Live Restore ─────────────────────────────

/// Sprint 13.0 smoke test: create file → snapshot → modify → restore from snapshot
/// → verify data + refcounts + fsck CLEAN.
#[test]
fn smoke_p_snapshot_restore() {
    use engram_core::block::BLOCK_SIZE;
    use engram_core::clone::{restore_file_from_snapshot, restore_dir_from_snapshot};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_p.img");
    let blocks = 2000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_p", 0, 0).unwrap();

    // ── Part 1: Create file with patterned data ──
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let original_data: Vec<u8> = (0..BLOCK_SIZE * 4).map(|i| (i % 251) as u8).collect();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, &original_data).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "data.bin", file.id, InodeType::File,
    ).unwrap();

    // Create a directory with a file for dir restore test.
    let src_dir_inode = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Directory).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "mydir", src_dir_inode.id, InodeType::Directory,
    ).unwrap();
    let dir_file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, dir_file.id, b"dir file content").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, src_dir_inode.id, "inner.txt", dir_file.id, InodeType::File,
    ).unwrap();

    // Flush and snapshot "v1".
    omap.flush(&mut dev, &mut alloc).unwrap();
    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    let rec_v1 = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "v1", 1).unwrap();

    // Record data block addresses and refcounts after snapshot.
    let inode_at_snap = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let data_block0 = inode_at_snap.extents[0].start;
    let rc_after_snap = alloc.refcount(data_block0).unwrap();
    assert!(rc_after_snap >= 2, "SMOKE P: snapshot should bump refcount to >= 2");

    // ── Part 2: Modify file (overwrite first half) ──
    let modified_data: Vec<u8> = (0..BLOCK_SIZE * 2).map(|_| 0xFF).collect();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, &modified_data).unwrap();

    // Live file should now have different data in first 2 blocks.
    let live_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, file.id, 0, (BLOCK_SIZE * 2) as u64).unwrap();
    assert!(live_data.iter().all(|&b| b == 0xFF),
        "SMOKE P: live file should have modified data");

    // ── Part 3: Restore file from snapshot "v1" ──
    let restored = restore_file_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec_v1, "data.bin", ROOT_INODE, "restored.bin",
    ).unwrap();
    assert_ne!(restored.id, file.id, "SMOKE P: restored file should have a new inode ID");

    // ── Part 4: Verify restored file matches original data ──
    let restored_data = vol.read_at_with_omap(
        &mut dev, &alloc, &omap, restored.id, 0, (BLOCK_SIZE * 4) as u64,
    ).unwrap();
    assert_eq!(restored_data, original_data,
        "SMOKE P: restored file data must match original snapshot data");

    // ── Part 5: Verify refcounts — snapshot + restored share blocks ──
    // The data blocks from snapshot are now shared by: snapshot + restored file.
    // Original live file diverged (CoW), so it doesn't share those blocks anymore for block 0-1.
    // Block 2-3 are still shared (live file only modified blocks 0-1).
    let inode_restored = vol.get_inode_with_omap(&mut dev, &omap, restored.id).unwrap();
    let restored_block0 = inode_restored.extents[0].start;
    let rc_restored = alloc.refcount(restored_block0).unwrap();
    assert!(rc_restored >= 2,
        "SMOKE P: restored file's block 0 should have rc >= 2 (snapshot + restored), got {}",
        rc_restored);

    // ── Part 6: Restore directory from snapshot ──
    let restored_dir = restore_dir_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec_v1, "mydir", ROOT_INODE, "restored_mydir",
    ).unwrap();

    // Verify directory structure.
    let dir_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, restored_dir.id).unwrap();
    assert_eq!(dir_entries.len(), 1, "SMOKE P: restored dir should have 1 entry");
    assert_eq!(dir_entries[0].name, "inner.txt");
    let inner_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dir_entries[0].inode_id, 0, 16).unwrap();
    assert_eq!(&inner_data, b"dir file content",
        "SMOKE P: restored dir file should have original content");

    // ── Part 7: fsck → CLEAN ──
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let sb = build_sb_with_container_omap(blocks, &alloc, &vol, &omap, &catalog, Some(&container_omap));
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.bitmap_errors, 0,
        "SMOKE P: bitmap errors: {}", report.bitmap_errors);
    assert_eq!(report.refcount_mismatches, 0,
        "SMOKE P: refcount mismatches: {}", report.refcount_mismatches);
    assert!(report.is_clean(),
        "SMOKE P: fsck must be CLEAN after snapshot restore:\n{}", report);
}

// ── Smoke Q: snapshot diff engine ────────────────────────────────

#[test]
fn smoke_q_snapshot_diff() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_q.img");
    let blocks = 2000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "smoke_q", 0, 0).unwrap();

    // ── Part 1: Create initial state and snapshot "snap1" ──
    let file_a = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file_a.id, b"alpha content").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "alpha.txt", file_a.id, InodeType::File,
    ).unwrap();

    let file_b = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file_b.id, b"bravo content").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "bravo.txt", file_b.id, InodeType::File,
    ).unwrap();

    let file_c = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file_c.id, b"charlie content").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "charlie.txt", file_c.id, InodeType::File,
    ).unwrap();

    omap.flush(&mut dev, &mut alloc).unwrap();
    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let sb1 = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    let rec_snap1 = snapshot_create(&mut dev, &mut alloc, &omap, &sb1, &mut catalog, &mut container_omap, "snap1", 1).unwrap();

    // ── Part 2: Modify, add, and delete — then snapshot "snap2" ──

    // Modify alpha.txt (different content → different size + modified timestamp)
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file_a.id, b"alpha MODIFIED content longer").unwrap();

    // Delete bravo.txt (remove dir entry, unref data blocks, delete inode)
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "bravo.txt").unwrap();
    let deleted_inode = vol.delete_inode_with_omap(&mut dev, &mut alloc, &mut omap, file_b.id).unwrap();
    for ext in &deleted_inode.extents {
        for b in 0..ext.count {
            alloc.unref_block(ext.start + b as u64).unwrap();
        }
    }

    // Add delta.txt
    let file_d = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file_d.id, b"delta new file").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "delta.txt", file_d.id, InodeType::File,
    ).unwrap();

    // charlie.txt unchanged

    omap.flush(&mut dev, &mut alloc).unwrap();
    let sb2 = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    let rec_snap2 = snapshot_create(&mut dev, &mut alloc, &omap, &sb2, &mut catalog, &mut container_omap, "snap2", 1).unwrap();

    // ── Part 3: Diff snap1 → snap2 ──
    let entries = snapshot_diff(&dev, &rec_snap1, &rec_snap2).unwrap();

    // We expect 3 changes: alpha.txt Modified, bravo.txt Deleted, delta.txt Added
    // charlie.txt should NOT appear (unchanged)
    // Note: names are full paths from root (e.g. "/alpha.txt")
    assert_eq!(entries.len(), 3,
        "SMOKE Q: expected 3 changes (Modified+Deleted+Added), got {}:\n{:?}",
        entries.len(), entries);

    // Verify each change. Entries are sorted by inode_id so we search by name.
    let alpha_entry = entries.iter().find(|e| e.name.ends_with("alpha.txt"))
        .expect("SMOKE Q: alpha.txt should be in diff");
    assert_eq!(alpha_entry.change, ChangeType::Modified,
        "SMOKE Q: alpha.txt should be Modified");
    assert!(alpha_entry.old_size.is_some(), "SMOKE Q: alpha.txt old_size should be present");
    assert!(alpha_entry.new_size.is_some(), "SMOKE Q: alpha.txt new_size should be present");

    let bravo_entry = entries.iter().find(|e| e.name.ends_with("bravo.txt"))
        .expect("SMOKE Q: bravo.txt should be in diff");
    assert_eq!(bravo_entry.change, ChangeType::Deleted,
        "SMOKE Q: bravo.txt should be Deleted");
    assert!(bravo_entry.old_size.is_some(), "SMOKE Q: bravo.txt old_size should be present");
    assert!(bravo_entry.new_size.is_none(), "SMOKE Q: bravo.txt new_size should be None");

    let delta_entry = entries.iter().find(|e| e.name.ends_with("delta.txt"))
        .expect("SMOKE Q: delta.txt should be in diff");
    assert_eq!(delta_entry.change, ChangeType::Added,
        "SMOKE Q: delta.txt should be Added");
    assert!(delta_entry.old_size.is_none(), "SMOKE Q: delta.txt old_size should be None");
    assert!(delta_entry.new_size.is_some(), "SMOKE Q: delta.txt new_size should be present");

    // charlie.txt must NOT appear
    assert!(entries.iter().find(|e| e.name.ends_with("charlie.txt")).is_none(),
        "SMOKE Q: charlie.txt should NOT appear in diff (unchanged)");

    // ── Part 4: Diff snap1 → snap1 (identity — no changes) ──
    let no_changes = snapshot_diff(&dev, &rec_snap1, &rec_snap1).unwrap();
    assert!(no_changes.is_empty(),
        "SMOKE Q: diff of same snapshot should be empty, got {} entries", no_changes.len());

    // ── Part 5: Diff snap2 → snap1 (reverse — Added↔Deleted swap) ──
    let reverse = snapshot_diff(&dev, &rec_snap2, &rec_snap1).unwrap();
    assert_eq!(reverse.len(), 3,
        "SMOKE Q: reverse diff should also have 3 changes");

    let rev_alpha = reverse.iter().find(|e| e.name.ends_with("alpha.txt"))
        .expect("SMOKE Q: reverse: alpha.txt should be in diff");
    assert_eq!(rev_alpha.change, ChangeType::Modified);

    let rev_bravo = reverse.iter().find(|e| e.name.ends_with("bravo.txt"))
        .expect("SMOKE Q: reverse: bravo.txt should be in diff");
    assert_eq!(rev_bravo.change, ChangeType::Added,
        "SMOKE Q: reverse: bravo.txt should be Added (it was deleted going forward)");

    let rev_delta = reverse.iter().find(|e| e.name.ends_with("delta.txt"))
        .expect("SMOKE Q: reverse: delta.txt should be in diff");
    assert_eq!(rev_delta.change, ChangeType::Deleted,
        "SMOKE Q: reverse: delta.txt should be Deleted (it was added going forward)");

    // ── Part 6: Diff snap1 → live (snapshot vs live volume) ──
    // The live state = snap2 state (we just created snap2 from it), so snap1→live
    // should match snap1→snap2.
    use engram_core::snapshot::SnapshotRecord;
    let live_record = SnapshotRecord {
        name: "live".to_string(),
        created: 0,
        omap_root: omap.root(),
        volume_root: vol.inode_tree_root(),
        next_oid: omap.next_oid(),
        next_inode_id: vol.record.next_inode_id,
        used_blocks: vol.used_blocks(),
        volume_id: 1,
        locked: 0,
    };
    let live_entries = snapshot_diff(&dev, &rec_snap1, &live_record).unwrap();
    assert_eq!(live_entries.len(), 3,
        "SMOKE Q: snap1→live should have 3 changes (same as snap1→snap2), got {}",
        live_entries.len());

    // ── Part 7: fsck → CLEAN ──
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let sb = build_sb_with_container_omap(blocks, &alloc, &vol, &omap, &catalog, Some(&container_omap));
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.bitmap_errors, 0,
        "SMOKE Q: bitmap errors: {}", report.bitmap_errors);
    assert_eq!(report.refcount_mismatches, 0,
        "SMOKE Q: refcount mismatches: {}", report.refcount_mismatches);
    assert!(report.is_clean(),
        "SMOKE Q: fsck must be CLEAN after snapshot diff:\n{}", report);
}

// ── Smoke R: allocation locality — alloc_near + alloc_metadata ─────

#[test]
fn smoke_r_allocation_locality() {
    // Use a standard-size image (like other smoke tests) — locality
    // verification works within a single chunk (all blocks stay local).
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_r.img");
    let blocks = 1000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "smoke_r", 0, 0,
    ).unwrap();

    // ── Part 1: Write a file and verify data block contiguity ──
    // Create a file and write ~64 KB (16 blocks at 4KB each).
    let file = vol.create_inode_with_omap(
        &mut dev, &mut alloc, &mut omap, InodeType::File,
    ).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "locality.bin", file.id, InodeType::File,
    ).unwrap();

    let data = vec![0xABu8; 64 * 1024]; // 64 KB
    vol.write_at_with_omap(
        &mut dev, &mut alloc, &mut omap, file.id, 0, &data,
    ).unwrap();

    // Read inode and verify extent count (should be 1 or few — contiguous).
    let inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let total_data_blocks: u64 = inode.extents.iter().map(|e| e.count).sum();
    assert_eq!(total_data_blocks, 16, "SMOKE R: should have 16 blocks (64KB / 4KB)");
    // With locality-aware allocation, a fresh volume should give 1 extent.
    assert!(inode.extents.len() <= 2,
        "SMOKE R Part 1: expected ≤2 extents for contiguous write, got {}", inode.extents.len());

    // ── Part 2: Extend the file and verify new blocks stay contiguous ──
    let more_data = vec![0xCDu8; 32 * 1024]; // 32 KB more
    vol.write_at_with_omap(
        &mut dev, &mut alloc, &mut omap, file.id,
        64 * 1024, &more_data,
    ).unwrap();

    let inode2 = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let total_data_blocks2: u64 = inode2.extents.iter().map(|e| e.count).sum();
    assert_eq!(total_data_blocks2, 24, "SMOKE R: should have 24 blocks (96KB / 4KB)");
    // alloc_run_near should keep new blocks contiguous with existing ones.
    assert!(inode2.extents.len() <= 3,
        "SMOKE R Part 2: expected ≤3 extents after extend, got {}", inode2.extents.len());

    // Verify the last extent's end block is near (within reasonable range) the first.
    let first_block = inode2.extents[0].start;
    let last_ext = inode2.extents.last().unwrap();
    let last_block = last_ext.start + last_ext.count - 1;
    assert!(last_block - first_block < 50,
        "SMOKE R Part 2: data blocks should be clustered, spread is {}",
        last_block - first_block);

    // ── Part 3: Create a second file, verify it also gets contiguous data ──
    let file2 = vol.create_inode_with_omap(
        &mut dev, &mut alloc, &mut omap, InodeType::File,
    ).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "locality2.bin", file2.id, InodeType::File,
    ).unwrap();
    let data2 = vec![0xEFu8; 32 * 1024]; // 32 KB
    vol.write_at_with_omap(
        &mut dev, &mut alloc, &mut omap, file2.id, 0, &data2,
    ).unwrap();

    let inode3 = vol.get_inode_with_omap(&mut dev, &omap, file2.id).unwrap();
    let total_data_blocks3: u64 = inode3.extents.iter().map(|e| e.count).sum();
    assert_eq!(total_data_blocks3, 8, "SMOKE R: file2 should have 8 blocks (32KB / 4KB)");
    assert!(inode3.extents.len() <= 2,
        "SMOKE R Part 3: file2 expected ≤2 extents, got {}", inode3.extents.len());

    // ── Part 4: fsck → CLEAN ──
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let catalog = SnapshotCatalog::new();
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.bitmap_errors, 0,
        "SMOKE R: bitmap errors: {}", report.bitmap_errors);
    assert_eq!(report.refcount_mismatches, 0,
        "SMOKE R: refcount mismatches: {}", report.refcount_mismatches);
    assert!(report.is_clean(),
        "SMOKE R: fsck must be CLEAN after allocation locality test:\n{}", report);
}

// ── Smoke S: auto-snapshot markers + history + ObjectType enum + container omap ──

#[test]
fn smoke_s_auto_snapshot_history() {
    use engram_core::snapshot::snapshot_open;
    use engram_core::omap::ObjectType;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_s.img");
    let blocks = 2000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "smoke_s", 0, 0,
    ).unwrap();

    // ── Part 1: Write initial file ──
    let file1 = vol.create_inode_with_omap(
        &mut dev, &mut alloc, &mut omap, InodeType::File,
    ).unwrap();
    vol.write_at_with_omap(
        &mut dev, &mut alloc, &mut omap, file1.id, 0, b"version-one",
    ).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "data.txt", file1.id, InodeType::File,
    ).unwrap();

    // Flush omap + alloc for snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    // ── Part 2: Create snapshot "auto.mount.2025" ──
    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let sb1 = build_sb_with_container_omap(blocks, &alloc, &vol, &omap, &catalog, Some(&container_omap));
    let rec1 = snapshot_create(
        &dev, &mut alloc, &omap, &sb1, &mut catalog, &mut container_omap,
        "auto.mount.2025", 1,
    ).unwrap();
    assert!(!rec1.name.is_empty());

    // ── Part 3: Modify the file and create snapshot "auto.unmount.2025" ──
    vol.write_at_with_omap(
        &mut dev, &mut alloc, &mut omap, file1.id, 0, b"version-two-longer",
    ).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let sb2 = build_sb_with_container_omap(blocks, &alloc, &vol, &omap, &catalog, Some(&container_omap));
    let rec2 = snapshot_create(
        &dev, &mut alloc, &omap, &sb2, &mut catalog, &mut container_omap,
        "auto.unmount.2025", 1,
    ).unwrap();
    assert!(rec2.created >= rec1.created);

    // ── Part 4: Verify history — list snapshots, check names and ordering ──
    let snaps = catalog.list(&dev, &container_omap).unwrap();
    assert_eq!(snaps.len(), 2, "SMOKE S: should have 2 snapshots");

    // Sorted by name (B-tree order).
    let names: Vec<&str> = snaps.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"auto.mount.2025"));
    assert!(names.contains(&"auto.unmount.2025"));

    // ── Part 5: Verify file data in each snapshot ──
    let (snap_omap1, snap_vol1) = snapshot_open(&rec1, 0);
    let snap_inode1 = snap_vol1.resolve_path_with_omap(&dev, &snap_omap1, "/data.txt").unwrap();
    let data1 = snap_vol1.read_at_with_omap(&dev, &alloc, &snap_omap1, snap_inode1, 0, 64).unwrap();
    assert_eq!(&data1, b"version-one",
        "SMOKE S: snapshot 1 should see version-one");

    let (snap_omap2, snap_vol2) = snapshot_open(&rec2, 0);
    let snap_inode2 = snap_vol2.resolve_path_with_omap(&dev, &snap_omap2, "/data.txt").unwrap();
    let data2 = snap_vol2.read_at_with_omap(&dev, &alloc, &snap_omap2, snap_inode2, 0, 64).unwrap();
    assert_eq!(&data2, b"version-two-longer",
        "SMOKE S: snapshot 2 should see version-two-longer");

    // ── Part 6: ObjectType enum Display trait smoke ──
    assert_eq!(format!("{}", ObjectType::InodeTreeNode), "inode-tree");
    assert_eq!(format!("{}", ObjectType::DirectoryTreeNode), "dir-tree");
    assert_eq!(format!("{}", ObjectType::XattrTreeNode), "xattr-tree");
    assert_eq!(format!("{}", ObjectType::SnapshotCatalogNode), "snap-catalog");
    assert_eq!(format!("{}", ObjectType::VolumeCatalogNode), "vol-catalog");

    // ── Part 7: Container omap round-trip — flush + rebuild ──
    container_omap.flush(&dev, &mut alloc).unwrap();
    let co_root = container_omap.root();
    let co_next = container_omap.next_oid();
    assert!(co_root != 0, "SMOKE S: container omap root should be non-zero after flush");

    // Reload container omap from root and verify catalog still works.
    let reloaded_co = ObjectMap::with_root(co_root, co_next);
    let snaps2 = catalog.list(&dev, &reloaded_co).unwrap();
    assert_eq!(snaps2.len(), 2,
        "SMOKE S: reloaded container omap should still list 2 snapshots");

    // ── Part 8: fsck → CLEAN ──
    alloc.flush(&mut dev).unwrap();
    let sb_final = build_sb_with_container_omap(
        blocks, &alloc, &vol, &omap, &catalog, Some(&container_omap),
    );
    let report = fsck::fsck(&mut dev, &alloc, &sb_final);
    assert_eq!(report.bitmap_errors, 0,
        "SMOKE S: bitmap errors: {}", report.bitmap_errors);
    assert_eq!(report.refcount_mismatches, 0,
        "SMOKE S: refcount mismatches: {}", report.refcount_mismatches);
    assert!(report.is_clean(),
        "SMOKE S: fsck must be CLEAN after auto-snapshot + history test:\n{}", report);
}

// ── Smoke T: Online fsck lifecycle ──────────────────────────────────

#[test]
fn smoke_t_online_fsck() {
    use engram_core::block::BLOCK_SIZE;

    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("smoke_online_fsck.img");
    let blocks = 2000u64;
    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "fsck_test", 0, 0,
    ).unwrap();

    // ── Part 1: Create files ──
    for i in 0..10u8 {
        let name = format!("file_{}.txt", i);
        let inode = vol.create_inode_with_omap(
            &mut dev, &mut alloc, &mut omap, InodeType::File,
        ).unwrap();
        vol.write_at_with_omap(
            &mut dev, &mut alloc, &mut omap, inode.id, 0,
            &vec![i; BLOCK_SIZE * 3],
        ).unwrap();
        vol.add_dir_entry_with_omap(
            &mut dev, &mut alloc, &mut omap, ROOT_INODE,
            &name, inode.id, InodeType::File,
        ).unwrap();
    }

    // ── Part 2: Take fsck snapshot ──
    omap.flush(&mut dev, &mut alloc).unwrap();
    let mut container_omap = ObjectMap::new(OID_FIRST + 1000);
    let mut catalog = SnapshotCatalog::new();
    let mut sb = build_sb_with_container_omap(
        blocks, &alloc, &vol, &omap, &catalog, None,
    );

    let _snap = snapshot_create(
        &dev, &mut alloc, &omap, &sb,
        &mut catalog, &mut container_omap, "_fsck-smoke", 1,
    ).unwrap();
    sb.snapshot_catalog_root = catalog.root();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // ── Part 3: Run fsck on state with snapshot ──
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "SMOKE T: must be CLEAN with snapshot:\n{}", report);
    assert!(report.snapshot_count >= 1,
        "SMOKE T: should see the _fsck snapshot");
    assert!(report.inodes_checked >= 11,
        "SMOKE T: root + 10 files, got {}", report.inodes_checked);

    // ── Part 4: Delete fsck snapshot ──
    let _del = snapshot_delete(
        &dev, &mut alloc, &mut catalog,
        &mut container_omap, "_fsck-smoke",
    ).unwrap();
    sb.snapshot_catalog_root = catalog.root();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // ── Part 5: Verify still clean after snapshot deletion ──
    let post_report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(post_report.is_clean(),
        "SMOKE T: must be CLEAN after snapshot deletion:\n{}", post_report);
    assert_eq!(post_report.snapshot_count, 0,
        "SMOKE T: snapshot should be gone");

    // ── Part 6: Verify FsckReport::summary() ──
    assert_eq!(post_report.summary(), "CLEAN");
}

// ── Smoke U: Timestamps — parent dir mtime + explicit timestamp set ────

#[test]
fn smoke_u_timestamps() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_u.img");
    let blocks = 500u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "smoke_u", 0, 0,
    ).unwrap();

    // ── Part 1: Root dir timestamps are set at format time ──
    let root_initial = vol.get_inode_with_omap(&dev, &omap, ROOT_INODE).unwrap();
    assert!(root_initial.created > 0, "created must be set");
    assert!(root_initial.modified > 0, "modified must be set");
    assert!(root_initial.changed > 0, "changed must be set");
    assert!(root_initial.accessed > 0, "accessed must be set");
    assert_eq!(root_initial.created, root_initial.modified,
        "at format time, created == modified");

    // ── Part 2: Adding a child updates parent modified + changed ──
    std::thread::sleep(std::time::Duration::from_millis(2));
    let child = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "file1.txt", child.id, InodeType::File).unwrap();

    let root_after_add = vol.get_inode_with_omap(&dev, &omap, ROOT_INODE).unwrap();
    assert!(root_after_add.modified > root_initial.modified,
        "parent modified must advance after add_dir_entry");
    assert!(root_after_add.changed > root_initial.changed,
        "parent changed must advance after add_dir_entry");
    assert_eq!(root_after_add.modified, root_after_add.changed,
        "modified and changed should match (same now_ns)");

    // ── Part 3: Writing data updates file's modified + changed ──
    let modified_before_write = child.modified;
    std::thread::sleep(std::time::Duration::from_millis(2));
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, child.id, 0, &[42u8; 100]).unwrap();

    let child_after_write = vol.get_inode_with_omap(&dev, &omap, child.id).unwrap();
    assert!(child_after_write.modified > modified_before_write,
        "file modified must advance after write");
    assert!(child_after_write.changed >= child_after_write.modified,
        "changed must be >= modified after write");

    // ── Part 4: Removing an entry updates parent modified ──
    let root_before_rm = vol.get_inode_with_omap(&dev, &omap, ROOT_INODE).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));

    // Create and immediately remove a second file.
    let child2 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "temp.txt", child2.id, InodeType::File).unwrap();
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "temp.txt").unwrap();

    let root_after_rm = vol.get_inode_with_omap(&dev, &omap, ROOT_INODE).unwrap();
    assert!(root_after_rm.modified > root_before_rm.modified,
        "parent modified must advance after remove_dir_entry");

    // ── Part 5: mkdir updates parent modified ──
    let root_before_mkdir = vol.get_inode_with_omap(&dev, &omap, ROOT_INODE).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let subdir = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Directory).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "subdir", subdir.id, InodeType::Directory).unwrap();

    let root_after_mkdir = vol.get_inode_with_omap(&dev, &omap, ROOT_INODE).unwrap();
    assert!(root_after_mkdir.modified > root_before_mkdir.modified,
        "parent modified must advance after mkdir");

    // ── Part 6: Explicit timestamp changes ──
    // Simulate setattr(atime, mtime) by directly modifying the inode.
    let specific_ts: u64 = 1_500_000_000_000_000_000; // 2017-07-14
    let mut file_inode = vol.get_inode_with_omap(&dev, &omap, child.id).unwrap();
    file_inode.accessed = specific_ts;
    file_inode.modified = specific_ts;
    file_inode.changed = engram_core::inode::now_ns();
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &file_inode).unwrap();

    let after_touch = vol.get_inode_with_omap(&dev, &omap, child.id).unwrap();
    assert_eq!(after_touch.accessed, specific_ts, "accessed should be the specific timestamp");
    assert_eq!(after_touch.modified, specific_ts, "modified should be the specific timestamp");
    assert!(after_touch.changed > specific_ts, "changed should be current time, not specific");

    // ── Part 7: fsck clean ──
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let catalog = SnapshotCatalog::new();
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "SMOKE U: must be CLEAN:\n{}", report);
}

// ── Smoke V: Metadata checksums — per-inode CRC32C + overflow Fletcher-64 ──

#[test]
fn smoke_v_metadata_checksums() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_v.img");
    let blocks = 500u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "smoke_v", 0, 0,
    ).unwrap();

    // ── Part 1: Create files with data (exercises per-inode CRC32C) ──
    for i in 0..8 {
        let child = vol.create_inode_with_omap(
            &mut dev, &mut alloc, &mut omap, InodeType::File,
        ).unwrap();
        vol.add_dir_entry_with_omap(
            &mut dev, &mut alloc, &mut omap,
            ROOT_INODE, &format!("file{}.dat", i), child.id, InodeType::File,
        ).unwrap();
        // Write varied data sizes to exercise different extents
        let data = vec![i as u8 + 0x41; (i + 1) * 1000];
        vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, child.id, 0, &data).unwrap();
    }

    // ── Part 2: Create a subdirectory (exercises dir inode CRC32C) ──
    let subdir = vol.create_inode_with_omap(
        &mut dev, &mut alloc, &mut omap, InodeType::Directory,
    ).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap,
        ROOT_INODE, "subdir", subdir.id, InodeType::Directory,
    ).unwrap();

    // ── Part 3: Verify inode serialization uses v4 format ──
    let child_inode = vol.get_inode_with_omap(&dev, &omap, 65).unwrap(); // first user inode
    let bytes = child_inode.to_bytes();
    assert_eq!(bytes[10], 0xCC, "inode should use v4 format with checksum marker");

    // ── Part 4: fsck verifies per-inode checksums ──
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let catalog = SnapshotCatalog::new();
    let sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "SMOKE V: must be CLEAN:\n{}", report);
    assert!(report.inode_checksums_verified >= 10,
        "SMOKE V: root + 8 files + 1 subdir = 10+ inodes with CRC32C, got {}",
        report.inode_checksums_verified);
    assert_eq!(report.inode_checksums_missing, 0,
        "SMOKE V: all inodes should be v4 format");
}

/// Every image mkfs produces must be fsck-clean — including images big enough
/// to span several allocator chunks (>32768 blocks).
///
/// Regression: metadata blocks used to be reserved by calling `alloc()` N
/// times, which picks the emptiest chunk. Past one chunk that scattered the
/// reservation and left the real bitmap/CIB/refcount region marked FREE — later
/// handed out as file data — while the scattered blocks became orphans.
#[test]
fn smoke_w_mkfs_multichunk_layout() {
    let dir = TempDir::new().unwrap();

    // 40000 blocks = 2 chunks, 70000 = 3 chunks. Both must be clean.
    for blocks in [1000u64, 40000, 70000] {
        let path = dir.path().join(format!("mkfs_{}.img", blocks));
        let p = path.to_str().unwrap();
        engram_core::fuse_fs::mkfs(p, blocks).unwrap();

        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
                                    sb.block_count, sb.cib_start).unwrap();
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "mkfs {} blocks not clean: {:?}", blocks, report.summary());

        // The fixed-layout region must be marked used, block by block.
        for addr in 0..sb.bitmap_start + sb.bitmap_block_count {
            assert!(!alloc.is_free(addr).unwrap(),
                    "{} blocks: metadata block {} left free", blocks, addr);
        }
    }
}

/// A file made of full 4096-byte blocks must read back byte-for-byte.
///
/// Regression: sampled data blocks used to get a CRC32C footer stamped over
/// bytes [4092..4096] — the caller's data. Reading a 10 MB file returned
/// corrupted bytes in every 64th block, and no test caught it because the
/// existing ones only compared payloads of 4092 bytes or less.
#[test]
fn smoke_x_full_block_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_x.img");
    let blocks = 2000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "smoke_x", 0, 0,
    ).unwrap();

    // 64 full blocks of non-repeating data — every byte position matters.
    let payload: Vec<u8> = (0..64 * 4096).map(|i| (i % 251) as u8).collect();

    let f = vol.create_inode_with_omap(
        &mut dev, &mut alloc, &mut omap, InodeType::File,
    ).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "full.bin", f.id, InodeType::File,
    ).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, f.id, 0, &payload).unwrap();

    let read = vol.read_at_with_omap(&dev, &alloc, &omap, f.id, 0, payload.len() as u64).unwrap();
    assert_eq!(read.len(), payload.len());
    let first_diff = read.iter().zip(&payload).position(|(a, b)| a != b);
    assert!(first_diff.is_none(),
        "SMOKE X: data differs at byte {:?} (block {:?})",
        first_diff, first_diff.map(|o| o / 4096));

    // Overwrite in place (CoW path) and re-verify.
    let second: Vec<u8> = (0..64 * 4096).map(|i| ((i * 7) % 251) as u8).collect();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, f.id, 0, &second).unwrap();
    let read2 = vol.read_at_with_omap(&dev, &alloc, &omap, f.id, 0, second.len() as u64).unwrap();
    assert_eq!(read2, second, "SMOKE X: rewritten data must round-trip exactly");
}

/// Out-of-band data checksums: a bit flipped on disk must be caught by scrub,
/// and a clean image must stay clean. The checksum lives in a B-tree keyed by
/// block address, because a checksum inside the block would overwrite the data
/// it is meant to protect.
#[test]
fn smoke_y_data_checksum_detects_corruption() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_y.img");
    let blocks = 2000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "smoke_y", 0, 0,
    ).unwrap();
    vol.sampling_factor = 1; // checksum every block — deterministic test

    let f = vol.create_inode_with_omap(
        &mut dev, &mut alloc, &mut omap, InodeType::File,
    ).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "payload.bin", f.id, InodeType::File,
    ).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, f.id, 0, &vec![0x5A; 8192]).unwrap();

    let inode = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
    let data_addr = inode.extents[0].start;

    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = build_sb(blocks, &alloc, &vol, &omap, &SnapshotCatalog::new());
    sb.sampling_factor = 1;
    sb.checksum_tree_root = alloc.checksum_tree_root();
    assert_ne!(sb.checksum_tree_root, 0, "SMOKE Y: checksums must reach the tree");

    // Clean image scrubs clean.
    let report = fsck::scrub(&mut dev, &sb, true);
    assert_eq!(report.checksum_errors, 0, "SMOKE Y: clean image must scrub clean:\n{}", report);
    assert!(report.blocks_verified > 0);

    // Flip one bit behind the filesystem's back.
    let mut block = engram_core::block::zero_block();
    dev.read_block(data_addr, &mut block).unwrap();
    block[100] ^= 0x01;
    dev.write_block(data_addr, &block).unwrap();
    dev.sync().unwrap();

    let report = fsck::scrub(&mut dev, &sb, true);
    assert_eq!(report.checksum_errors, 1,
               "SMOKE Y: scrub must catch the flipped bit at block {}", data_addr);
}

// ── Smoke Z: offline writes record data checksums ───────────────────

/// `mkfs --checksum-all` sets `sampling_factor = 1`, but every offline
/// command opened its volume with the factor hardcoded to 0 — "checksum
/// nothing". Only the FUSE mount path passed the superblock's value. So an
/// image formatted for full coverage had no checksums for anything written by
/// `populate`, `receive`, `clone` or `restore`, and scrub compared nothing
/// while reporting success.
#[test]
fn smoke_z_offline_writes_are_checksummed() {
    use engram_core::checkpoint::checkpoint_commit;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_z.img");
    let blocks = 1000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "z", 0, 0).unwrap();
    // Full coverage, the way `mkfs --checksum-all` sets it.
    vol.sampling_factor = 1;

    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let payload: Vec<u8> = (0..8 * 4096).map(|i| (i % 251) as u8).collect();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &payload).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "data.bin", f.id, InodeType::File).unwrap();

    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    let catalog = SnapshotCatalog::new();
    let mut sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    sb.sampling_factor = 1;
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    let report = fsck::scrub(&mut dev, &sb, true);
    assert!(report.blocks_checksummed >= 8,
        "a full-coverage image must have a checksum for every data block, got {}",
        report.blocks_checksummed);
    assert_eq!(report.checksum_errors, 0, "clean image must scrub clean");

    // And the recorded checksums must actually catch tampering.
    let victim = {
        let inode = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
        inode.extents.iter().find(|e| !e.is_hole()).unwrap().start
    };
    let mut buf = [0u8; 4096];
    dev.read_block(victim, &mut buf).unwrap();
    buf[100] ^= 0xFF;
    dev.write_block(victim, &buf).unwrap();
    dev.sync().unwrap();

    let after = fsck::scrub(&mut dev, &sb, true);
    assert!(after.checksum_errors > 0, "a flipped bit in a data block went undetected");
}

// ── Smoke AA: a session's final commit releases what it deferred ────

/// Every commit retains two generations of freed blocks so a torn newest slot
/// costs one interval instead of the image. That retention lives in memory: at
/// process exit nothing releases it, so each mount session left a handful of
/// blocks allocated and unreachable. Three clean cycles went 0 → 3 → 7 errors,
/// and fsck reporting ERRORS DETECTED on a healthy filesystem is how operators
/// learn to ignore fsck.
#[test]
fn smoke_aa_repeated_sessions_leak_nothing() {
    use engram_core::checkpoint::{checkpoint_commit, checkpoint_commit_retaining, checkpoint_recover};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_aa.img");
    let blocks = 2000u64;

    let mut dev = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "aa", 0, 0).unwrap();
    let catalog = SnapshotCatalog::new();
    let mut sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    for cycle in 0..4u64 {
        // A session: some in-session commits that retain, then a final one
        // that releases — the shape of mount → writes → unmount.
        for step in 0..3 {
            let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap,
                InodeType::File).unwrap();
            vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id,
                &vec![(cycle as u8).wrapping_add(step); 3 * 4096]).unwrap();
            vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
                &format!("c{}s{}.bin", cycle, step), f.id, InodeType::File).unwrap();

            omap.flush(&mut dev, &mut alloc).unwrap();
            alloc.flush(&mut dev).unwrap();
            sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
            sb.checkpoint_seq = checkpoint_recover(&dev).unwrap().checkpoint_seq;
            checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap();
        }

        omap.flush(&mut dev, &mut alloc).unwrap();
        alloc.flush(&mut dev).unwrap();
        sb = build_sb(blocks, &alloc, &vol, &omap, &catalog);
        sb.checkpoint_seq = checkpoint_recover(&dev).unwrap().checkpoint_seq;
        checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

        let report = fsck::fsck(&mut dev, &mut alloc, &sb);
        assert!(report.is_clean(),
            "session {} left the image dirty:\n{}", cycle, report);
    }
}

// ── H22: the polarity census ────────────────────────────────────────
//
// A block above `encrypt_start` on an encrypted image is supposed to be
// ciphertext. Some are not, and which ones is the whole of H22. This walks
// every live block and asks the only question that settles it: do the RAW
// bytes parse as a B-tree node, or do the DECRYPTED bytes? Fletcher-64 makes
// the answer unambiguous — a wrong-polarity buffer fails it with probability
// 1 - 2^-64.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Polarity { Plaintext, Ciphertext, Neither }

fn polarity_census(
    dev: &BlockDevice,
    vek: &engram_core::crypto::Vek,
    first: u64,
    last: u64,
) -> Vec<(u64, Polarity)> {
    use engram_core::block::zero_block;
    use engram_core::btree::BTreeNode;

    let mut out = Vec::new();
    for addr in first..last {
        let mut raw = zero_block();
        // Raw, so the device's own key state cannot colour the answer.
        if dev.read_block_raw(addr, &mut raw).is_err() { continue }
        let plain_ok = BTreeNode::from_block(&raw, addr).is_ok();
        let mut dec = raw;
        engram_core::crypto::aes_xts_decrypt_block(vek, addr, &mut dec);
        let cipher_ok = BTreeNode::from_block(&dec, addr).is_ok();
        let p = match (plain_ok, cipher_ok) {
            (true, _) => Polarity::Plaintext,
            (false, true) => Polarity::Ciphertext,
            _ => Polarity::Neither,
        };
        if p != Polarity::Neither { out.push((addr, p)); }
    }
    out
}

/// The VEK a census needs, from whichever keybag generation the image
/// carries: v2 images (`encryption_mode` >= 3) parse the `VolumeKeybag` at
/// `record.keybag_block` with mirror fallback, v1 images parse the single
/// `Keybag` there. Either way the keybag lives below `encrypt_start` and is
/// plaintext by construction, so no key has to be installed to read it —
/// which is why the census takes its VEK here rather than from
/// `unlock_volume` (volume-wide mode installs the key on the device and
/// hands back None).
fn vek_for_census(
    dev: &BlockDevice,
    record: &engram_core::volume::VolumeRecord,
    passphrase: &[u8],
) -> engram_core::crypto::Vek {
    if record.encryption_mode >= 3 {
        engram_core::fuse_fs::read_volume_keybag(dev, record.keybag_block, record.vkb_mirror)
            .unwrap()
            .unlock(passphrase).unwrap().1
    } else {
        let mut kb = engram_core::block::zero_block();
        dev.read_block_plain(record.keybag_block, &mut kb).unwrap();
        engram_core::crypto::Keybag::from_block(&kb).unwrap().unlock(passphrase).unwrap()
    }
}

/// The census must not invent polarity where there is no encryption: on an
/// unencrypted image every node is plaintext by definition, so a census that
/// ever reports Ciphertext there is reporting its own noise.
#[test]
fn polarity_census_reports_plaintext_on_an_unencrypted_image() {
    use engram_core::crypto::Keybag;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("census.img");
    engram_core::fuse_fs::mkfs(path.to_str().unwrap(), 2000).unwrap();

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    // Any key at all: on an unencrypted image nothing was ever encrypted with
    // it, so every hit must land in the Plaintext column.
    let (_, vek) = Keybag::create(b"a key that encrypted nothing").unwrap();

    let census = polarity_census(&dev, &vek, FIRST_DATA_BLOCK, sb.block_count);
    assert!(!census.is_empty(), "a formatted image has B-tree nodes to find");
    assert!(census.iter().all(|(_, p)| *p == Polarity::Plaintext),
        "census reported ciphertext on an unencrypted image: {:?}",
        census.iter().filter(|(_, p)| *p != Polarity::Plaintext).collect::<Vec<_>>());
}
// ── Smoke AB: the refcount B-tree shares H22's polarity ─────────
//
// smoke_m leaves the refcount tree EMPTY (`refcount_tree_root ==
// BLOCK_ADDR_INVALID`), so only the checksum tree is exercised there and H22
// reads as a defect of one tree. A snapshot bumps every reachable block to
// rc >= 2, which is the only thing that materialises the refcount tree. This
// builds that fixture on an ENCRYPTED image, and both trees behave the same:
// their roots land above `encrypt_start` and are stored in the clear, because
// the mount loads the allocator before it has a passphrase to unlock with.
#[test]
fn smoke_ab_encrypted_refcount_tree_polarity() {
    use engram_core::block::{BLOCK_ADDR_INVALID, zero_block};
    use engram_core::btree::{BTREE_MAGIC, BTREE_MAGIC_V2};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ab.img");
    let path_str = path.to_str().unwrap();
    let passphrase = b"refcount-polarity-42";

    engram_core::fuse_fs::mkfs_encrypted(path_str, 5000, passphrase).unwrap();

    // ── Step 1: write files, then snapshot → refcount tree becomes non-empty ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start,
        ).unwrap();

        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let volume_id = record.volume_id;
        let mut vol = Volume::open_versioned(record, 0);

        let mut data_addrs = Vec::new();
        for i in 0..4u8 {
            let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
            let payload = vec![0xC0 | i; 9000];
            vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &payload).unwrap();
            vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
                &format!("enc_{}.dat", i), f.id, InodeType::File).unwrap();
            let ino = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
            data_addrs.extend(ino.all_block_addrs());
        }

        // Populate the checksum tree the way `cow::record_block_checksum`
        // does, so both physical trees are non-empty in one fixture.
        for (i, addr) in data_addrs.iter().enumerate() {
            alloc.record_checksum(*addr, 0xDEAD_0000u32 ^ (i as u32));
        }

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        // The snapshot walk reads the volume's omap and inode trees, which are
        // ciphertext — it must run with the key still installed.
        let mut snap_catalog = if sb.snapshot_catalog_root != 0 {
            SnapshotCatalog::with_root(sb.snapshot_catalog_root)
        } else {
            SnapshotCatalog::new()
        };
        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut snap_catalog,
            &mut container_omap, "snap_enc", volume_id).unwrap();
        sb.snapshot_catalog_root = snap_catalog.root();

        // Commit exactly as fuse_fs::checkpoint_inner does.
        dev.sync().unwrap();

        let mut catalog = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();

        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    }

    // ── Step 2: cold reopen — where did the refcount root land, and what
    //            polarity is it on disk? ──
    let refcount_root;
    let checksum_root;
    let encrypt_start;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();

        refcount_root = sb.refcount_tree_root;
        checksum_root = sb.checksum_tree_root;
        encrypt_start = record.keybag_block + 1;

        eprintln!("[AB] encrypt_start={} refcount_tree_root={} checksum_tree_root={}",
            encrypt_start, refcount_root, checksum_root);

        // Fixture guards: without a materialised tree above the boundary
        // there is nothing to measure and the test would pass vacuously.
        assert!(refcount_root != BLOCK_ADDR_INVALID && refcount_root != 0,
            "fixture failed: the refcount tree is still empty");
        assert!(checksum_root != BLOCK_ADDR_INVALID && checksum_root != 0,
            "fixture failed: the checksum tree is still empty");
        assert!(refcount_root >= encrypt_start && checksum_root >= encrypt_start,
            "fixture failed: a tree root ({} / {}) is below encrypt_start {}",
            refcount_root, checksum_root, encrypt_start);

        // The trees are container metadata: they must be READABLE WITHOUT the
        // passphrase, which is exactly why the mount path loads the allocator
        // before it unlocks. That is the property to preserve, whatever the
        // fix does about polarity.
        let mut raw = zero_block();
        dev.read_block_raw(refcount_root, &mut raw).unwrap();
        let magic = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        eprintln!("[AB] raw   @{}: magic={:#010x} head={:02x?}", refcount_root, magic, &raw[..8]);
    }

    // ── Step 3: fresh device, key installed FIRST — the same address must
    //            still resolve to a node, not to noise ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        // `load_volume` never touches the refcount tree, so these addresses
        // have no cache entry and the reads must reach the disk — no cache hit
        // can mask the result.
        //
        // Read through the class the owner declared. `read_block` is the
        // volume-class reader and would decrypt these, correctly: asking the
        // wrong question of the right block is not the bug. The bug is whether
        // the owner's own reader still works once a key exists.
        for (name, root) in [("refcount", refcount_root), ("checksum", checksum_root)] {
            let mut cooked = zero_block();
            dev.read_block_plain(root, &mut cooked).unwrap();
            let magic = u32::from_le_bytes([cooked[0], cooked[1], cooked[2], cooked[3]]);
            eprintln!("[AB] plain {} @{}: magic={:#010x} head={:02x?}",
                name, root, magic, &cooked[..8]);
            assert!(magic == BTREE_MAGIC || magic == BTREE_MAGIC_V2,
                "the {} tree root at {} (encrypt_start {}) does not read as a B-tree \
                 node once the volume key is installed: magic {:#010x}.",
                name, root, encrypt_start, magic);
        }
    }

    // ── Step 4: the consequence — Allocator::load after unlock ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        // The control: the same load with no key installed succeeds, which is
        // what makes this an ASYMMETRY rather than plain corruption.
        let loaded = Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start,
        );
        let mut alloc = match loaded {
            Ok(a) => a,
            Err(e) => panic!(
                "SMOKE AB: Allocator::load walks the refcount B-tree at {}; after \
                 unlock_volume it fails where the keyless load succeeds: {}",
                refcount_root, e
            ),
        };
        alloc.set_checksum_tree_root(sb.checksum_tree_root);

        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(),
            "SMOKE AB: fsck after unlock must be CLEAN:\n{}", report);
    }

    // ── Step 5: the keyless control — this ordering works today ──
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start,
        ).expect("the keyless load is the mount path's ordering and must keep working");
    }
}

// ── Smoke AC: the container omap and volume catalog are exposed too ──
//
// H22 was written up as a defect of the allocator's two trees. It is not.
// The volume catalog and the container omap land on disk in plaintext by the
// same route, and are simply MASKED: `load_volume` reads them with no key
// installed, warming a cache that is keyed by address alone and never
// invalidated when a key appears. Unlock first, on a device whose cache has
// never seen those addresses, and `load_volume` itself fails.
#[test]
fn smoke_ac_encrypted_cold_container_read() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ac.img");
    let passphrase = b"cold-container-read-42";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 3000, passphrase).unwrap();

    // Learn the layout, and the VEK, without disturbing anything.
    let (catalog_root, container_root, encrypt_start, vek) = {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        // `unlock_volume` installs the key on the device and hands back None
        // for volume-wide mode, so the census takes the VEK from the keybag.
        let vek = vek_for_census(&dev, &record, passphrase);
        assert!(!record.encrypted || record.encryption_mode != 2,
            "this fixture needs volume-wide encryption, not per-file");
        (sb.volume_catalog_root, sb.container_omap_root, record.keybag_block + 1, vek)
    };

    // The census names the exposure before any reader gets a chance to mask it.
    {
        let dev = BlockDevice::open(&path).unwrap();
        let census = polarity_census(&dev, &vek, encrypt_start, 3000);
        let plain: Vec<u64> = census.iter()
            .filter(|(_, p)| *p == Polarity::Plaintext).map(|(a, _)| *a).collect();
        eprintln!("[AC] encrypt_start={} catalog_root={} container_root={} plaintext above the line: {:?}",
            encrypt_start, catalog_root, container_root, plain);
    }

    // A device that has never read these addresses, with the key installed
    // before anything touches them. No cache entry can stand in for the disk.
    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    drop(dev);

    let mut cold = BlockDevice::open(&path).unwrap();
    let sb2 = engram_core::checkpoint::checkpoint_recover(&mut cold).unwrap();
    engram_core::fuse_fs::unlock_volume(&cold, &record, passphrase).unwrap();

    let container_omap = engram_core::fuse_fs::load_container_omap(&sb2);
    let catalog = engram_core::volume::VolumeCatalog::with_root(sb2.volume_catalog_root);
    let listed = catalog.list(&cold, &container_omap);
    assert!(listed.is_ok(),
        "the volume catalog must enumerate on a cold device with the key already \
         installed; it only appears to work because load_volume warms the cache \
         first: {:?}", listed.err());
    assert_eq!(listed.unwrap().len(), 1, "the root volume must be found");
}

// ── Smoke AD: no volume-class block may reach the platter in the clear ──
//
// This used to be kept true by a `dev.sync()` placed in front of the window
// where the key came off: a write barrier holding a confidentiality property,
// which nothing enforced and one edit could remove. Omitting that single call
// put a file written as 0xBB on the disk as 0xBB.
//
// The window is gone, so the hazard now takes a different shape and it is the
// one that survives: a tool that opens an encrypted image and never unlocks
// it, then writes. The flush refuses, the entry stays dirty, and the commit
// fails — rather than succeeding and leaking.
#[test]
fn smoke_ad_volume_data_never_lands_plaintext() {
    use engram_core::block::zero_block;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ad.img");
    let passphrase = b"confidentiality-invariant-42";
    const FILL: u8 = 0xBB;
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 3000, passphrase).unwrap();

    // Everything the image knows about itself is readable with no passphrase,
    // which is the whole reason the container structures are stored in the
    // clear — and the reason a tool can get this far without unlocking.
    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
    assert!(record.encrypted && record.encryption_mode != 2);

    // The tool notices the image is encrypted. It does not unlock it. Under
    // the old code this was the whole gap: writes proceeded, and every one of
    // them landed in the clear.
    dev.register_volume_locked(&record.name, record.keybag_block + 1);
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
        sb.block_count, sb.cib_start,
    ).unwrap();
    let mut vol = Volume::open_versioned(record, 0);

    // Three chances to stop it, and it must be stopped at one of them. In
    // practice the first is enough: the volume's own omap is ciphertext, so
    // without the key there is nothing readable to attach an inode to. The
    // flush refusal is the backstop for whatever path gets further.
    let created = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File);
    let wrote = match &created {
        Ok(f) => vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![FILL; 12000]).map(|_| ()),
        Err(_) => Ok(()),
    };
    let addrs: Vec<u64> = match (&created, &wrote) {
        (Ok(f), Ok(_)) => vol.get_inode_with_omap(&dev, &omap, f.id)
            .map(|i| i.all_block_addrs().collect()).unwrap_or_default(),
        _ => Vec::new(),
    };

    let synced = dev.sync();
    assert!(created.is_err() || wrote.is_err() || synced.is_err(),
        "an encrypted image accepted volume data with no key installed and \
         reported success");

    // And nothing got out. The refusal must leave the entry dirty, not write
    // it and then complain.
    for addr in &addrs {
        let mut raw = zero_block();
        dev.read_block_raw(*addr, &mut raw).unwrap();
        assert!(!raw.iter().all(|&b| b == FILL),
            "the write was refused but block {} is on the platter in the clear \
             anyway — the whole block is the fill byte {:#04x}", addr, FILL);
    }
}

// ── H22 compat gate: the class partition must not have moved ────────
//
// The claim the whole fix rests on is that declaring these structures plain
// reproduces exactly the partition the old keyless window produced by
// accident — same addresses, same side. If that holds, images written by
// either version read under both and no format version has changed.
//
// Bytes cannot be compared across runs: the keybag salt is random, so the
// same plaintext encrypts differently every time. Polarity can, and it is the
// property in question. Addresses are deterministic for a fixed workload
// because the allocator is.
//
// Run this on a pre-fix checkout and on this one; the two censuses must
// match. It is `--nocapture` output rather than an assertion because the
// baseline lives in another commit, not in this file.
#[test]
fn h22_compat_gate_prints_the_class_partition() {

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("gate.img");
    let path_str = path.to_str().unwrap();
    let passphrase = b"compat-gate-fixed-workload";
    engram_core::fuse_fs::mkfs_encrypted(path_str, 4000, passphrase).unwrap();

    // A fixed workload: files, a snapshot to materialise the refcount tree,
    // recorded checksums to materialise the checksum tree, one checkpoint.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start,
        ).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let volume_id = record.volume_id;
        let mut vol = Volume::open_versioned(record, 0);

        let mut addrs = Vec::new();
        for i in 0..3u8 {
            let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
            vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0xE0 | i; 7000]).unwrap();
            vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
                &format!("g{}.dat", i), f.id, InodeType::File).unwrap();
            addrs.extend(vol.get_inode_with_omap(&dev, &omap, f.id).unwrap().all_block_addrs());
        }
        for (i, a) in addrs.iter().enumerate() {
            alloc.record_checksum(*a, 0x600D_0000u32 ^ (i as u32));
        }

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        let mut snap_catalog = if sb.snapshot_catalog_root != 0 {
            SnapshotCatalog::with_root(sb.snapshot_catalog_root)
        } else { SnapshotCatalog::new() };
        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut snap_catalog,
            &mut container_omap, "gate", volume_id).unwrap();
        sb.snapshot_catalog_root = snap_catalog.root();

        dev.sync().unwrap();
        let mut catalog = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        sb.volume_catalog_root = catalog.root();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let vek = vek_for_census(&dev, &record, passphrase);
    let encrypt_start = record.keybag_block + 1;

    let census = polarity_census(&dev, &vek, encrypt_start, sb.block_count);
    let plain: Vec<u64> = census.iter().filter(|(_, p)| *p == Polarity::Plaintext).map(|(a, _)| *a).collect();
    let cipher: Vec<u64> = census.iter().filter(|(_, p)| *p == Polarity::Ciphertext).map(|(a, _)| *a).collect();
    eprintln!("[GATE] encrypt_start={}", encrypt_start);
    eprintln!("[GATE] roots: refcount={} checksum={} container_omap={} catalog={} snap_catalog={} volume_omap={}",
        sb.refcount_tree_root, sb.checksum_tree_root, sb.container_omap_root,
        sb.volume_catalog_root, sb.snapshot_catalog_root, sb.omap_root);
    eprintln!("[GATE] PLAINTEXT  {:?}", plain);
    eprintln!("[GATE] CIPHERTEXT {:?}", cipher);
}

// ── Smoke AE: an older image holds the snapshot catalog encrypted ────
//
// The one structure whose on-disk polarity depends on which tool created the
// image: a mount held the volume key while writing one, an offline command
// did not. Reading it is not optional — `recover_orphans` walks it to decide
// which blocks a live snapshot still holds, and it runs with no passphrase.
//
// So the catalog reads both polarities, declared class first, and writes only
// the declared one. This builds the legacy shape on purpose and checks both
// halves: it is readable, and it heals.
#[test]
fn smoke_ae_a_legacy_encrypted_snapshot_catalog_still_reads_and_then_heals() {
    use engram_core::block::zero_block;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ae.img");
    let passphrase = b"legacy-catalog-polarity-42";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 3000, passphrase).unwrap();

    // A normal image with a snapshot. Its catalog is written in the clear.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let vid = record.volume_id;
        let mut vol = Volume::open_versioned(record, 0);

        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, b"held by a snapshot").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "kept.txt", f.id, InodeType::File).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        let mut cat = SnapshotCatalog::new();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut co, "kept", vid).unwrap();
        sb.snapshot_catalog_root = cat.root();
        dev.sync().unwrap();
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // Turn it into what an older build would have left: the same node, in the
    // other polarity. Written through the plain path on a device holding no
    // key, so the ciphertext lands verbatim instead of being encrypted twice.
    let node_addr;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let vek = vek_for_census(&dev, &record, passphrase);

        let co = engram_core::fuse_fs::load_container_omap(&sb);
        node_addr = co.lookup(&dev, sb.snapshot_catalog_root).unwrap();

        let mut raw = zero_block();
        dev.read_block_raw(node_addr, &mut raw).unwrap();
        // v1 magic: the snapshot catalog carries no NodeType stamp, so its
        // nodes are written in the pre-trailer format. Either magic means the
        // block is a readable node, which is all this fixture needs.
        let m = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        assert!(m == engram_core::btree::BTREE_MAGIC || m == engram_core::btree::BTREE_MAGIC_V2,
            "fixture: the catalog node should start out in the clear, got {:#010x}", m);
        engram_core::crypto::aes_xts_encrypt_block(&vek, node_addr, &mut raw);
        dev.write_block_plain(node_addr, &raw).unwrap();
        dev.sync().unwrap();
    }

    // Readable anyway — and with no passphrase, which is what recover_orphans
    // and the offline tools actually have.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let co = engram_core::fuse_fs::load_container_omap(&sb);
        let cat = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
        let listed = cat.list(&dev, &co)
            .expect("a catalog written by an older build must still enumerate");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "kept");
    }

    // And it heals: the next mutation rewrites it in the declared class.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let vid = record.volume_id;

        let mut cat = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut co, "second", vid).unwrap();
        sb.snapshot_catalog_root = cat.root();
        dev.sync().unwrap();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let co = engram_core::fuse_fs::load_container_omap(&sb);
    let healed = co.lookup(&dev, sb.snapshot_catalog_root).unwrap();
    let mut raw = zero_block();
    dev.read_block_raw(healed, &mut raw).unwrap();
    let m = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    assert!(m == engram_core::btree::BTREE_MAGIC || m == engram_core::btree::BTREE_MAGIC_V2,
        "the catalog should be back in the clear after a mutation, at block {} (magic {:#010x})",
        healed, m);

    let cat = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    assert_eq!(cat.list(&dev, &co).unwrap().len(), 2);
}

// ── Smoke AF: an unreadable snapshot catalog may not become free space ──
//
// `recover_orphans` frees every block it did not reach. The catalog walk was
// discarded with `let _`, so a catalog it could not read reported no snapshot
// blocks at all — and every block a live snapshot held looked like an orphan.
#[test]
fn smoke_af_orphan_recovery_refuses_an_unreadable_snapshot_catalog() {
    use engram_core::block::zero_block;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_af.img");
    engram_core::fuse_fs::mkfs(path.to_str().unwrap(), 3000).unwrap();

    let data_addrs;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        let vid = record.volume_id;
        let mut vol = Volume::open_versioned(record, 0);

        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0x33u8; 16000]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "snapped.bin", f.id, InodeType::File).unwrap();
        let f = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
        data_addrs = f.all_block_addrs().collect::<Vec<_>>();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        let mut cat = SnapshotCatalog::new();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut co, "held", vid).unwrap();
        sb.snapshot_catalog_root = cat.root();

        // Remove it from the live volume, so those blocks are now reachable
        // ONLY through the snapshot. Without that the file keeps them alive on
        // its own and the walk has nothing to get wrong.
        vol.remove_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "snapped.bin").unwrap();
        let gone = vol.delete_inode_with_omap(&dev, &mut alloc, &mut omap, f.id).unwrap();
        engram_core::clone::release_file_blocks(&mut alloc, &mut vol, &gone).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        dev.sync().unwrap();
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // Damage the catalog node itself — media damage, not a polarity question,
    // so the legacy probe cannot rescue it and must not pretend to.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let co = engram_core::fuse_fs::load_container_omap(&sb);
        let node = co.lookup(&dev, sb.snapshot_catalog_root).unwrap();
        let mut buf = zero_block();
        dev.read_block_raw(node, &mut buf).unwrap();
        buf[100] ^= 0xFF;
        dev.write_block_plain(node, &buf).unwrap();
        dev.sync().unwrap();
    }

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();

    let rep = engram_core::checkpoint::recover_orphans(&mut dev, &mut alloc, &sb)
        .expect("the scan proceeds; the partition carries the failure");
    assert!(rep.unwalked.iter().any(|u| u.contains("snapshot catalog")),
        "the partition must name what it could not read: {:?}", rep.unwalked);
    assert_eq!(rep.blocks_reclaimed, 0,
        "nothing may be freed while any structure is unwalked");

    // And nothing was freed on the way to that error.
    for addr in &data_addrs {
        assert!(alloc.is_used(*addr).unwrap(),
            "block {} belongs to a live snapshot and was freed anyway", addr);
    }
}

// ── Smoke AG: orphan recovery on an encrypted image, with no key ─────
//
// `recover_orphans` runs at src/fuse_fs.rs:3608, on the crashed path, BEFORE
// the volume record is loaded and long before anyone supplies a passphrase, so
// on an encrypted image the volume's own trees are ciphertext to it and every
// walk of them fails.
//
// This one already refused before the walks below it stopped swallowing their
// failures — the inode-tree walk propagated where the omap and directory walks
// did not — so it is a regression pin, not a demonstration of loss. The
// demonstration is smoke_ah, which damages a directory and reaches the walk
// that was silent.
#[test]
fn smoke_ag_keyless_orphan_recovery_on_an_encrypted_image_frees_nothing() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ag.img");
    let passphrase = b"keyless-orphan-scan-42";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 3000, passphrase).unwrap();

    let data_addrs;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut vol = Volume::open_versioned(record, 0);

        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0x77u8; 20000]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "live.bin", f.id, InodeType::File).unwrap();
        data_addrs = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap()
            .all_block_addrs().collect::<Vec<_>>();

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        dev.sync().unwrap();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }
    assert!(!data_addrs.is_empty());

    // Exactly the mount's crashed path: no key has been installed.
    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    assert!(!dev.is_encrypted(), "the fixture must reach this with no key, like the mount does");

    let rep = engram_core::checkpoint::recover_orphans(&mut dev, &mut alloc, &sb)
        .expect("the scan proceeds keyless; the partition carries the failures");
    assert!(!rep.unwalked.is_empty(),
        "with no key installed the volume's trees are ciphertext and must be \
         reported unwalked");
    assert_eq!(rep.blocks_reclaimed, 0,
        "nothing may be freed while any structure is unwalked");

    for addr in &data_addrs {
        assert!(alloc.is_used(*addr).unwrap(),
            "block {} holds live file data and the keyless scan freed it", addr);
    }
}

// ── Smoke AH: a directory that will not read is not free space ──────
//
// `recover_orphans` force_frees every allocated block it did not reach, and it
// reached directory trees through `let _ = walk_r` — the one walk in that
// function with no error path.
//
// Honest scope: this pins the contract, it does not demonstrate loss. Reverting
// the fix leaves it passing, because the file data under that directory arrives
// through the inode-tree walk (which always propagated) and the directory's own
// nodes stay referenced by other means. Unlike the snapshot-catalog walk, where
// the same shape was measured at 7 blocks freed, I could not build a case where
// these two swallowed walks lose anything. The change is consistency with the
// walks beside them, not a closed hole.
#[test]
fn smoke_ah_orphan_recovery_refuses_an_unreadable_directory() {
    use engram_core::block::zero_block;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ah.img");
    engram_core::fuse_fs::mkfs(path.to_str().unwrap(), 3000).unwrap();

    let (dir_inode, data_addrs) = {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        let mut vol = Volume::open_versioned(record, 0);

        let d = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::Directory).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "sub", d.id, InodeType::Directory).unwrap();
        let mut addrs = Vec::new();
        for i in 0..3u8 {
            let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
            vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0x40 | i; 9000]).unwrap();
            vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, d.id,
                &format!("f{}.bin", i), f.id, InodeType::File).unwrap();
            addrs.extend(vol.get_inode_with_omap(&dev, &omap, f.id).unwrap().all_block_addrs());
        }

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        dev.sync().unwrap();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

        let ino = vol.get_inode_with_omap(&dev, &omap, d.id).unwrap();
        (ino, addrs)
    };
    assert_eq!(data_addrs.len(), 9);

    // Damage the subdirectory's own tree, leaving the inode tree intact — so
    // the walk that propagates succeeds and the walk that was silent fails.
    let dir_phys;
    {
        let dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut BlockDevice::open(&path).unwrap()).unwrap();
        let omap = engram_core::omap::ObjectMap::with_root(sb.omap_root, sb.next_oid);
        // A directory's tree root lives in its first extent, as an OID that
        // resolves through the volume omap — the same value recover_orphans
        // collects into `dir_roots`.
        let oid = dir_inode.extents[0].start;
        let phys = omap.lookup(&dev, oid).unwrap();
        dir_phys = phys;
        let mut buf = zero_block();
        dev.read_block_raw(phys, &mut buf).unwrap();
        buf[64] ^= 0xFF;
        dev.write_block(phys, &buf).unwrap();
        dev.sync().unwrap();
    }

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();

    let rep = engram_core::checkpoint::recover_orphans(&mut dev, &mut alloc, &sb)
        .expect("the scan proceeds; the partition carries the failure");
    assert!(!rep.unwalked.is_empty(),
        "a directory that will not read must be reported unwalked");
    assert_eq!(rep.blocks_reclaimed, 0,
        "nothing may be freed while any structure is unwalked");

    for addr in &data_addrs {
        assert!(alloc.is_used(*addr).unwrap(),
            "block {} holds a live file under that directory and was freed", addr);
    }
    // The blocks actually at stake here are the directory's OWN tree nodes:
    // file data arrives via the inode-tree walk, which always propagated. A
    // failed directory walk loses the nodes that walk was collecting.
    assert!(alloc.is_used(dir_phys).unwrap(),
        "the directory's tree root at {} was freed by a walk that could not \
         read it", dir_phys);
}

// ── Smoke AI: a locked volume is unverified by name, and repair keeps its hands off ──
//
// fsck on an image whose volume nobody unlocked reads that volume's trees as
// ciphertext. Every walk fails, its blocks never enter the reachable set, and
// under the old rules the bitmap phase called all of them orphans — which
// `--repair --yes` then freed: measured at 24 and 165 blocks in H23 before
// `volume create` was refused. The partition closes that: the volume is
// reported unverified BY NAME, orphan detection is suspended, and repair
// refuses.
#[test]
fn smoke_ai_a_locked_volume_is_named_and_repair_refuses() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ai.img");
    let passphrase = b"locked-volume-42";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 4000, passphrase).unwrap();

    // Give it real content, so there are blocks to wrongly free.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut vol = Volume::open_versioned(record, 0);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0x99u8; 40000]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "held.bin", f.id, InodeType::File).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        dev.sync().unwrap();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // fsck with the volume locked: no unlock, exactly what a keyless open sees.
    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);

    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.findings.iter().any(|f|
        f.category == "unverified" && f.message.contains("root")),
        "the locked volume must be reported unverified BY NAME:\n{}", report);
    assert!(!report.findings.iter().any(|f|
        f.category == "bitmap" && f.message.contains("unreachable (orphan)")),
        "orphan detection must be suspended while any volume is unverified:\n{}", report);

    // And repair refuses outright.
    let mut sb2 = sb.clone();
    let r = engram_core::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb2);
    assert!(r.is_err(), "repair ran against an image with an unverified volume");
    let msg = r.unwrap_err();
    assert!(msg.contains("refusing to repair"), "must refuse, not fail incidentally: {}", msg);
}

// ── Smoke AJ: pre-8k checksums are stale, not corrupt — and they upgrade ──
//
// Images written before 8k recorded the CRC of the PLAINTEXT of each sampled
// block, while the disk holds ciphertext. A scrub comparing stored bytes
// against those entries would report every intact block as rot. They are
// reported stale instead, and `--rebuild-checksums` verifies each entry
// against the decrypted block before rewriting it — translate after proof,
// never bless whatever the disk happens to hold.
#[test]
fn smoke_aj_pre8k_checksums_read_stale_and_rebuild_upgrades_them() {
    use engram_core::block::zero_block;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_aj.img");
    let passphrase = b"pre8k-upgrade-42";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 4000, passphrase).unwrap();

    let data_addr;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut vol = Volume::open_versioned(record, 0);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0xABu8; 12000]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "old.bin", f.id, InodeType::File).unwrap();
        data_addr = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap().extents[0].start;

        // Forge the pre-8k state: a PLAINTEXT checksum for a sampled block,
        // and the old sub-version.
        alloc.record_checksum(data_addr,
            engram_core::checksum::crc32c(&[0xABu8; engram_core::block::BLOCK_SIZE]));

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        dev.sync().unwrap();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.sub_version = 10; // pre-8k
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // The forged entry mismatches the stored ciphertext, by construction.
    {
        let dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(
            &mut BlockDevice::open(&path).unwrap()).unwrap();
        assert_eq!(sb.sub_version, 10);
        let mut raw = zero_block();
        dev.read_block_raw(data_addr, &mut raw).unwrap();
        assert_ne!(engram_core::checksum::crc32c(&raw),
            engram_core::checksum::crc32c(&[0xABu8; engram_core::block::BLOCK_SIZE]),
            "fixture: the stored bytes must be ciphertext");
    }

    // The keyless sweep on a stale image would report that as rot. The
    // upgrade translates it — after verifying the plaintext still matches.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        // The translation, as run_rebuild_checksums does it.
        let mut stored = zero_block();
        dev.read_block_raw(data_addr, &mut stored).unwrap();
        let mut plain = zero_block();
        dev.read_block(data_addr, &mut plain).unwrap();
        assert_eq!(engram_core::checksum::crc32c(&plain),
            engram_core::checksum::crc32c(&[0xABu8; engram_core::block::BLOCK_SIZE]),
            "the old entry must verify against the plaintext before translation");
        alloc.record_checksum(data_addr, engram_core::checksum::crc32c(&stored));
        alloc.flush(&mut dev).unwrap();
        sb.sub_version = engram_core::superblock::CURRENT_SUB_VERSION;
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // After the upgrade, the keyless sweep verifies clean.
    let dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(
        &mut BlockDevice::open(&path).unwrap()).unwrap();
    assert_eq!(sb.sub_version, engram_core::superblock::CURRENT_SUB_VERSION);
    let report = fsck::scrub_recorded_checksums(&dev, &sb);
    assert_eq!(report.checksum_errors, 0,
        "after the rebuild the recorded set covers stored bytes:\n{}", report);
    assert!(report.blocks_checksummed >= 1);
}

// ── Smoke AJ2: --rebuild-checksums keeps the legacy fallback while any
// block is unverified ──
//
// The sub-version is what turns the legacy plaintext-CRC fallback off. The
// rebuild verifies with the device's default key only, so an intact block
// it cannot verify (per-file FEK, a volume on its own key slot) must not be
// cut off from that fallback: the sub-version stays, and reads keep working
// (t-2153, Jim's review of PR #10). This runs the real binary.
#[test]
fn smoke_aj2_rebuild_with_an_unverified_block_keeps_the_sub_version() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_aj2.img");
    let img = path.to_str().unwrap();
    let passphrase = "pre8k-partial-42";
    engram_core::fuse_fs::mkfs_encrypted(img, 4000, passphrase.as_bytes()).unwrap();

    let (good, odd);
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase.as_bytes()).unwrap();
        let mut vol = Volume::open_versioned(record, 0);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0xABu8; 3 * 4096]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "old.bin", f.id, InodeType::File).unwrap();
        let blocks: Vec<u64> = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap().extents.iter()
            .filter(|e| !e.is_hole()).flat_map(|e| (0..e.count).map(move |i| e.start + i)).collect();
        assert!(blocks.len() >= 2);
        good = blocks[0];
        odd = blocks[1];
        // Pre-8k: a plaintext CRC. For `odd`, the CRC of a plaintext the
        // default key does not produce, as a per-file-FEK or other-slot block
        // has: the rebuild cannot verify it, the legacy reader accepts it.
        alloc.record_checksum(good, engram_core::checksum::crc32c(&[0xABu8; engram_core::block::BLOCK_SIZE]));
        let mut raw = engram_core::block::zero_block();
        dev.read_block(odd, &mut raw).unwrap();
        raw[0] ^= 1;
        alloc.record_checksum(odd, engram_core::checksum::crc32c(&raw));

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        dev.sync().unwrap();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.sub_version = 10; // pre-8k
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_engram-fs"))
        .args(["scrub", "--rebuild-checksums", img, "--passphrase", passphrase])
        .output().unwrap();
    assert!(!out.status.success(), "an unverified block must make the rebuild fail");

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    assert_eq!(sb.sub_version, 10,
        "the rebuild raised the sub-version with a block unverified; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr));
    // The verified entry was still translated.
    let mut stored = engram_core::block::zero_block();
    dev.read_block_raw(good, &mut stored).unwrap();
    assert_eq!(alloc.block_checksum(&dev, good),
        Some(engram_core::checksum::crc32c(&stored)), "the verified entry was not rewritten");
    let _ = odd;
}

// ── Smoke AK: the v2 hierarchy round-trips, and every write is declared ──
//
// mkfs now emits the v2 per-volume key hierarchy (mode 3): a VolumeKeybag
// pair located by the volume record, a ContainerKeybag pair located by the
// superblock, and a CKB entry that receipts the VKB. This is the contract
// test for that layout: the structures must agree with each other, data
// must survive a cold reopen, a wrong passphrase must be refused, and no
// write on the way may go out through a slot nobody declared
// (`undeclared_writes == 0` — the stage-4 gate).
#[test]
fn smoke_ak_v2_hierarchy_round_trips_with_a_zero_census() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ak.img");
    let passphrase = b"v2-hierarchy-round-trip-42";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 3000, passphrase).unwrap();

    // The mkfs layout contract: mode 3, a CKB locator in the superblock, a
    // volume UUID on the record — and the CKB entry must agree with the VKB
    // it points at, on every field either side records.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        assert_eq!(record.encryption_mode, 3, "mkfs must emit a v2 volume");
        assert_ne!(sb.ckb_block, 0, "the superblock must locate a container keybag");
        assert_ne!(record.volume_uuid, [0; 16], "a v2 volume must carry a volume UUID");

        let vkb = engram_core::fuse_fs::read_volume_keybag(
            &dev, record.keybag_block, record.vkb_mirror).unwrap();
        let ckb = engram_core::fuse_fs::read_container_keybag(&dev, &sb).unwrap();
        let (_, entry) = ckb.find(&record.volume_uuid)
            .expect("the CKB must carry an entry for the root volume");
        assert_eq!(entry.vkb_block, record.keybag_block);
        assert_eq!(entry.vkb_mirror, record.vkb_mirror);
        assert_eq!(entry.vek_id, vkb.vek_id);
        assert_eq!(entry.vkb_generation, vkb.generation());
    }

    // Write a file and commit, recording checksums for its data blocks so
    // the keyless sweep below has something to verify.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut vol = Volume::open_versioned(record, 0);

        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, b"v2 hierarchy round trip").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "roundtrip.txt", f.id, InodeType::File).unwrap();

        // Recorded checksums cover the STORED bytes (ciphertext here), which
        // is exactly what lets them verify with no key installed.
        let inode = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
        for addr in inode.all_block_addrs() {
            let mut stored = engram_core::block::zero_block();
            dev.read_block_stored(addr, &mut stored).unwrap();
            alloc.record_checksum(addr, engram_core::checksum::crc32c(&stored));
        }

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        dev.sync().unwrap();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

        // The zero census: with a real key slot registered, not one write
        // went out undeclared.
        assert_eq!(dev.undeclared_writes(), 0,
            "every write on an encrypted image must carry a declared owner");
    }

    // Cold reopen: unlock, read back byte-identical.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let vol = Volume::open(record, 0);
        let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).unwrap();
        let entry = entries.iter().find(|e| e.name == "roundtrip.txt")
            .expect("roundtrip.txt not found after cold reopen");
        let data = vol.read_at_with_omap(&dev, &alloc, &omap, entry.inode_id, 0, 23).unwrap();
        assert_eq!(&data, b"v2 hierarchy round trip", "file data must survive a cold reopen");
    }

    // Wrong passphrase refused.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let result = engram_core::fuse_fs::unlock_volume(&dev, &record, b"wrong-passphrase");
        assert!(result.is_err(), "wrong passphrase must fail to unlock");
    }

    // Keyless verification: the recorded-checksum sweep is what scrub can
    // prove about an image nobody unlocked (smoke_aj's convention — fsck and
    // the tree-walking scrub refuse a locked mode-3 volume by design).
    {
        let dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(
            &mut BlockDevice::open(&path).unwrap()).unwrap();
        let report = fsck::scrub_recorded_checksums(&dev, &sb);
        assert!(report.is_clean(), "the keyless sweep must be CLEAN:\n{}", report);
        assert!(report.blocks_checksummed >= 1,
            "the sweep must have verified the file's recorded blocks");
    }

    // fsck with the passphrase: CLEAN, CKB audit included (FINDING 5).
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "SMOKE AK: fsck must be CLEAN with passphrase:\n{}", report);
    }
}

// ── Smoke AL: a crash during migrate leaves a valid v1 image (FINDING 1) ──
//
// run_migrate's crash safety rests on one rule: the v1 keybag block is never
// overwritten and never freed before the commit — the v2 hierarchy is
// written to four FRESH blocks, and the single commit that flips the record
// and the superblock locator is the only point of no return. A crash after
// those writes but before that commit must leave a valid v1 image.
// run_migrate lives in the binary, so this forges a v1 image by hand (mkfs
// now emits v2 and cannot make one) and replicates migrate's write sequence
// up to — but not including — the commit.
#[test]
fn smoke_al_a_crash_during_migrate_leaves_a_valid_v1_image() {
    use engram_core::block::zero_block;
    use engram_core::crypto::{Keybag, VolumeKeybag, ContainerKeybag, CkbEntry,
                            SLOT_KIND_PASSPHRASE, vek_id};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_al.img");
    let passphrase = b"crash-during-migrate-42";
    let blocks = 3000u64;

    // ── Forge the v1 image: what pre-8l mkfs_encrypted wrote, step for
    // step — a v1 Keybag in one block, the volume record in the v1 shape,
    // and no CKB locator in the superblock.
    let keybag_block;
    {
        let mut dev = BlockDevice::create(&path, blocks).unwrap();
        let bitmap_start = FIRST_DATA_BLOCK;
        let bitmap_blocks = engram_core::bitmap::bitmap_blocks_needed(blocks);
        let cib_start = bitmap_start + bitmap_blocks;
        let cib_blocks = engram_core::spaceherd::cib_blocks_needed(blocks);
        let cab_blks = engram_core::spaceherd::cab_blocks_needed(cib_blocks);
        let cab_start_addr = if cab_blks > 0 { cib_start + cib_blocks } else { 0 };
        let refcount_start = cib_start + cib_blocks + cab_blks;
        let refcount_blocks = engram_core::allocator::refcount_blocks_needed(blocks);
        let metadata_blocks =
            FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + cab_blks + refcount_blocks;

        let mut alloc = Allocator::new(bitmap_start, refcount_start, blocks, cib_start);
        for addr in 0..metadata_blocks { alloc.reserve(addr).unwrap(); }
        if cab_blks > 0 { alloc.setup_cab(cab_start_addr, cab_blks); }

        // v1 keybag: one credential, one block, written before the VEK is
        // installed so it lands in the clear.
        let (keybag, vek) = Keybag::create(passphrase).unwrap();
        keybag_block = alloc.alloc().unwrap();
        dev.write_block_plain(keybag_block, &keybag.to_block()).unwrap();
        dev.set_encryption_key(vek, keybag_block + 1);

        let mut vol_omap = ObjectMap::new(OID_FIRST);
        let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut vol_omap,
            1, "root", 0, 0).unwrap();
        vol.sync_record();
        vol_omap.flush(&mut dev, &mut alloc).unwrap();
        vol.record.omap_root = vol_omap.root();
        vol.record.next_oid = vol_omap.next_oid();
        vol.record.encrypted = true;
        vol.record.keybag_block = keybag_block;
        // The v1 shape: volume-wide v1, no volume UUID, no keybag mirror.
        vol.record.encryption_mode = 1;
        vol.record.volume_uuid = [0; 16];
        vol.record.vkb_mirror = 0;

        dev.sync().unwrap();
        let mut container_omap = ObjectMap::new(OID_FIRST).plain();
        let mut catalog = engram_core::volume::VolumeCatalog::new();
        catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        container_omap.flush(&dev, &mut alloc).unwrap();

        let mut sb = Superblock::new(blocks, bitmap_start, bitmap_blocks,
            refcount_start, refcount_blocks);
        sb.volume_root = vol.inode_tree_root();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();
        sb.omap_root = vol_omap.root();
        sb.next_oid = vol_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.cib_start = cib_start;
        sb.cib_block_count = cib_blocks;
        sb.cab_start = cab_start_addr;
        sb.cab_block_count = cab_blks;
        // No ckb_*: a v1 superblock has no container keybag locator.

        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_format(&mut dev, &sb).unwrap();
        dev.sync().unwrap();
    }

    // Give the volume content, then snapshot the v1 keybag's bytes —
    // FINDING 1 is the claim that migrate never touches this block before
    // the commit.
    let v1_keybag_bytes;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        assert_eq!(record.encryption_mode, 1, "fixture: this must be a v1 volume");
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut vol = Volume::open_versioned(record, 0);

        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id,
            b"data written under the v1 keybag").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "migrate-me.txt", f.id, InodeType::File).unwrap();

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        dev.sync().unwrap();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

        let mut kb = zero_block();
        dev.read_block_raw(keybag_block, &mut kb).unwrap();
        v1_keybag_bytes = kb;
    }

    // ── The crash. run_migrate's write sequence, faithfully: prove the
    // passphrase against the v1 keybag FIRST, build the v2 hierarchy around
    // the SAME VEK, write it to four FRESH blocks, sync — and stop, before
    // the catalog update and checkpoint commit that would flip the image.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();

        let mut kb_block = zero_block();
        dev.read_block_plain(keybag_block, &mut kb_block).unwrap();
        let vek = Keybag::from_block(&kb_block).unwrap().unlock(passphrase).unwrap();

        // A fixed UUID: this hierarchy is abandoned at the crash, so a
        // random one buys the fixture nothing.
        let volume_uuid = [0x42u8; 16];
        let mut vkb = VolumeKeybag::new(volume_uuid);
        vkb.slots_mut()[0]
            .fill(&volume_uuid, &vek, passphrase, SLOT_KIND_PASSPHRASE, b"", 0).unwrap();
        vkb.vek_id = vek_id(&volume_uuid, &vek);
        vkb.set_generation(1);

        // Four FRESH blocks — the v1 keybag block is never reused.
        let vkb_block = alloc.alloc().unwrap();
        let vkb_mirror = alloc.alloc().unwrap();
        let ckb_block = alloc.alloc().unwrap();
        let ckb_mirror = alloc.alloc().unwrap();
        assert!([vkb_block, vkb_mirror, ckb_block, ckb_mirror].iter()
            .all(|&a| a != keybag_block));

        let vkb_data = vkb.to_block();
        dev.write_block_plain(vkb_block, &vkb_data).unwrap();
        dev.write_block_plain(vkb_mirror, &vkb_data).unwrap();

        let mut ckb = ContainerKeybag::new();
        ckb.set_generation(1);
        ckb.upsert(CkbEntry {
            volume_uuid,
            vkb_block,
            vkb_mirror,
            vkb_generation: vkb.generation(),
            vek_id: vkb.vek_id,
            flags: 0,
        });
        let ckb_data = ckb.to_block();
        dev.write_block_plain(ckb_block, &ckb_data).unwrap();
        dev.write_block_plain(ckb_mirror, &ckb_data).unwrap();
        dev.sync().unwrap();
        // CRASH HERE: no catalog.update, no checkpoint_commit.
    }

    // ── The crash state must be a valid v1 image.
    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    assert_eq!(sb.ckb_block, 0, "the committed superblock must still have no CKB");
    let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    assert_eq!(record.encryption_mode, 1, "the committed record must still be v1");
    assert_eq!(record.keybag_block, keybag_block);
    assert_eq!(record.volume_uuid, [0; 16]);
    assert_eq!(record.vkb_mirror, 0);

    // FINDING 1 proper: the v1 keybag block is byte-identical.
    let mut kb = zero_block();
    dev.read_block_raw(keybag_block, &mut kb).unwrap();
    assert!(kb == v1_keybag_bytes,
        "migrate must never touch the v1 keybag block before the commit");

    // It still unlocks with the original passphrase, and the data reads.
    engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
    let vol = Volume::open(record, 0);
    let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).unwrap();
    let entry = entries.iter().find(|e| e.name == "migrate-me.txt")
        .expect("migrate-me.txt must survive the crashed migrate");
    let data = vol.read_at_with_omap(&dev, &alloc, &omap, entry.inode_id, 0, 33).unwrap();
    assert_eq!(&data, b"data written under the v1 keybag");

    // fsck: CLEAN, or at worst reclaimable orphans — the four fresh blocks
    // were written but never committed, and allocated-but-unreachable is the
    // designed outcome of this crash. Anything worse (a complaint about the
    // v1 keybag, or about data) is a regression.
    let alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    if !report.is_clean() {
        for f in &report.findings {
            assert!(f.category == "bitmap" && f.message.contains("unreachable (orphan)"),
                "crash-before-commit may only leave reclaimable orphans, got:\n{}", report);
        }
    }
}

// ── Smoke AM: a torn VKB primary falls back to the mirror (FINDING 2) ────
//
// Every v2 consumer reads the keybag through `read_volume_keybag`, which
// tries the mirror when the primary does not parse — a torn write takes out
// one copy, not the volume. Wrecking the primary wholesale covers both
// in-block copies (offsets 0 and 2048) at once.
#[test]
fn smoke_am_a_torn_vkb_primary_falls_back_to_the_mirror() {
    use engram_core::block::zero_block;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_am.img");
    let passphrase = b"torn-vkb-primary-42";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 3000, passphrase).unwrap();

    // A file to read back through the mirror unlock.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut vol = Volume::open_versioned(record, 0);

        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id,
            b"readable through the mirror").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "mirror.txt", f.id, InodeType::File).unwrap();

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        dev.sync().unwrap();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // Wreck the primary: garbage over the whole block takes out both
    // in-block copies at once.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let garbage = [0xA5u8; engram_core::block::BLOCK_SIZE];
        dev.write_block_plain(record.keybag_block, &garbage).unwrap();
        dev.sync().unwrap();
    }

    // Cold reopen: the primary must not parse, the unlock must succeed
    // anyway — through the mirror — and the file must read byte-identical.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();

        let mut primary = zero_block();
        dev.read_block_raw(record.keybag_block, &mut primary).unwrap();
        assert!(engram_core::crypto::VolumeKeybag::from_block(&primary).is_err(),
            "fixture: the wrecked primary must not parse as a keybag");

        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase)
            .expect("unlock must fall back to the VKB mirror");

        let vol = Volume::open(record, 0);
        let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).unwrap();
        let entry = entries.iter().find(|e| e.name == "mirror.txt")
            .expect("mirror.txt not found");
        let data = vol.read_at_with_omap(&dev, &alloc, &omap, entry.inode_id, 0, 27).unwrap();
        assert_eq!(&data, b"readable through the mirror");
    }
}

// ── Smoke AN: rekey revokes the old passphrase on BOTH copies (FINDING 3) ─
//
// A v2 rekey refills the slot under the new passphrase and writes BOTH
// keybag blocks — writing only the primary would leave the stale mirror
// opening the volume with the revoked passphrase — and advances the CKB
// entry's vkb_generation watermark so a rolled-back older VKB is
// recognisable. The VEK itself never changes, so no data block moves.
// The rekey goes through the REAL ctl path (`key rekey` dispatch): the
// revocation guarantee lives in ctl::key::write_vkb_pair, and an inline
// re-implementation would keep passing even if that path regressed.
#[test]
fn smoke_an_rekey_revokes_the_old_passphrase_on_both_copies() {
    use engram_core::block::zero_block;
    use engram_core::crypto::VolumeKeybag;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_an.img");
    let old_passphrase = b"old-passphrase-42";
    let new_passphrase = b"new-passphrase-99";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 3000, old_passphrase).unwrap();

    // Rekey old → new through the real ctl command (both VKB copies, then
    // the CKB watermark, barrier, commit — ctl::key::write_vkb_pair).
    ctl_key_rekey(&dir, &path, old_passphrase, new_passphrase);

    // New passphrase unlocks.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, new_passphrase)
            .expect("new passphrase must unlock after rekey");
    }

    // Old passphrase fails: through the front door, and against each VKB
    // copy parsed separately — the mirror must not keep the old wrap.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        assert!(engram_core::fuse_fs::unlock_volume(&dev, &record, old_passphrase).is_err(),
            "old passphrase must fail after rekey");

        for which in [record.keybag_block, record.vkb_mirror] {
            let mut block = zero_block();
            dev.read_block_raw(which, &mut block).unwrap();
            let copy = VolumeKeybag::from_block(&block)
                .expect("both VKB copies must parse after rekey");
            assert!(copy.unlock(old_passphrase).is_err(),
                "old passphrase must fail against the VKB copy at block {}", which);
        }
    }

    // The CKB watermark advanced to the VKB's new generation.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let vkb = engram_core::fuse_fs::read_volume_keybag(
            &dev, record.keybag_block, record.vkb_mirror).unwrap();
        assert_eq!(vkb.generation(), 2, "rekey bumps the VKB generation");
        let ckb = engram_core::fuse_fs::read_container_keybag(&dev, &sb).unwrap();
        let entry = ckb.find(&record.volume_uuid).unwrap().1;
        assert_eq!(entry.vkb_generation, vkb.generation(),
            "the CKB watermark must track the VKB generation");
    }
}


// ── shared helper: drive the real `key rekey` ctl path ───────────────
//
// smoke_an/ao rekey through ctl::key::dispatch rather than an inline copy of
// the write sequence: the revocation and watermark guarantees live in
// ctl::key::write_vkb_pair, and an inline re-implementation would keep
// passing even if that path regressed.
fn ctl_key_rekey(dir: &TempDir, path: &std::path::Path, old: &[u8], new: &[u8]) {
    use engram_core::ctl::args::{Ctx, Flags, Format, Invocation};

    let old_file = dir.path().join("old.pass");
    let new_file = dir.path().join("new.pass");
    std::fs::write(&old_file, old).unwrap();
    std::fs::write(&new_file, new).unwrap();
    let mut ctx = Ctx::new("key rekey", Format::Json);
    ctx.yes = true;
    let inv = Invocation::new(
        "key", "rekey",
        vec![path.to_string_lossy().into_owned()],
        Flags::from_pairs(vec![
            ("old-passphrase-file".to_string(),
             Some(old_file.to_string_lossy().into_owned())),
            ("passphrase-file".to_string(),
             Some(new_file.to_string_lossy().into_owned())),
        ]),
    ).expect("key rekey is a registered command");
    engram_core::ctl::key::dispatch(&ctx, &inv).expect("rekey must succeed");
}

// ── Smoke AO: a rolled-back VKB is refused by the CKB watermark ──────
//
// The CKB entry's vkb_generation is a rollback watermark: a VKB older than
// it was rolled back (old backup restored, writes lost), and the passphrase
// it still honours is a revoked one. Roll the VKB blocks back to pre-rekey
// bytes after a rekey and NEITHER passphrase may open the volume — the old
// one is revoked, the new one's slot was rewrapped away with the rollback —
// and the refusal must be the watermark error, not a generic wrong-pass.
#[test]
fn smoke_ao_a_rolled_back_keybag_is_refused_by_the_watermark() {
    use engram_core::block::zero_block;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ao.img");
    let old_passphrase = b"old-passphrase-42";
    let new_passphrase = b"new-passphrase-99";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 3000, old_passphrase).unwrap();

    // Snapshot the pre-rekey VKB blocks, raw.
    let keybag_block;
    let vkb_mirror;
    let pre_rekey_primary;
    let pre_rekey_mirror;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        keybag_block = record.keybag_block;
        vkb_mirror = record.vkb_mirror;
        let mut primary = zero_block();
        let mut mirror = zero_block();
        dev.read_block_raw(keybag_block, &mut primary).unwrap();
        dev.read_block_raw(vkb_mirror, &mut mirror).unwrap();
        pre_rekey_primary = primary;
        pre_rekey_mirror = mirror;
    }

    // Rekey gen 1 → 2 through the real ctl path; the watermark advances.
    ctl_key_rekey(&dir, &path, old_passphrase, new_passphrase);

    // The rollback: write the pre-rekey bytes back over both VKB blocks.
    {
        let dev = BlockDevice::open(&path).unwrap();
        dev.write_block_plain(keybag_block, &pre_rekey_primary).unwrap();
        dev.write_block_plain(vkb_mirror, &pre_rekey_mirror).unwrap();
        dev.sync().unwrap();
    }

    // Both passphrases must now fail with the WATERMARK error: the keybag is
    // generation 1, the CKB records generation 2. The old passphrase would
    // unwrap this keybag fine — that is exactly what the watermark exists to
    // refuse — and the new passphrase's wrap went away with the rollback, so
    // the volume stays closed (fail-closed) until the newer keybag is
    // restored.
    for (which, pass) in [("old", old_passphrase), ("new", new_passphrase)] {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let err = engram_core::fuse_fs::unlock_volume(&dev, &record, pass)
            .expect_err("a rolled-back keybag must not unlock");
        assert!(err.contains("rolled back"),
            "{} passphrase must hit the watermark refusal, got: {}", which, err);
        assert!(!err.starts_with("unlock keybag"),
            "the watermark refusal must not masquerade as a wrong passphrase: {}", err);
    }
}

// ── Smoke AP: highest generation wins ACROSS keybag blocks ────────────
//
// A rekey crash can persist any subset of the keybag blocks, leaving primary
// and mirror a generation apart. `read_volume_keybag` must return the HIGHER
// generation when both parse — first-valid-wins would resurrect the older
// keybag whenever the primary survived. Craft exactly that state: primary at
// gen 1, mirror at gen 2, watermark at 2.
#[test]
fn smoke_ap_read_volume_keybag_picks_the_higher_generation_across_blocks() {
    use engram_core::crypto::{SLOT_KIND_PASSPHRASE, vek_id};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_ap.img");
    let old_passphrase = b"old-passphrase-42";
    let new_passphrase = b"new-passphrase-99";
    engram_core::fuse_fs::mkfs_encrypted(path.to_str().unwrap(), 3000, old_passphrase).unwrap();

    // The torn state: rekey to gen 2 but write the new keybag to the MIRROR
    // ONLY; the primary keeps gen 1. The CKB watermark advances to 2, as it
    // would have before the crash.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();

        let mut vkb = engram_core::fuse_fs::read_volume_keybag(
            &dev, record.keybag_block, record.vkb_mirror).unwrap();
        assert_eq!(vkb.generation(), 1, "mkfs emits generation 1");
        let (slot_idx, vek) = vkb.unlock(old_passphrase).unwrap();
        vkb.set_generation(2);
        let uuid = vkb.volume_uuid;
        vkb.slots_mut()[slot_idx]
            .fill(&uuid, &vek, new_passphrase, SLOT_KIND_PASSPHRASE, b"", 0).unwrap();
        let vkb_data = vkb.to_block();
        dev.write_block_plain(record.vkb_mirror, &vkb_data).unwrap();

        let mut ckb = engram_core::fuse_fs::read_container_keybag(&dev, &sb).unwrap();
        let mut entry = ckb.find(&record.volume_uuid)
            .expect("the CKB must carry the root volume's entry").1.clone();
        entry.vkb_generation = vkb.generation();
        entry.vek_id = vek_id(&record.volume_uuid, &vek);
        ckb.upsert(entry);
        ckb.set_generation(ckb.generation() + 1);
        let ckb_data = ckb.to_block();
        dev.write_block_plain(sb.ckb_block, &ckb_data).unwrap();
        dev.write_block_plain(sb.ckb_mirror, &ckb_data).unwrap();
        sb.ckb_generation = ckb.generation();
        sb.ckb_crc32c = engram_core::checksum::crc32c(&ckb_data);

        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // Both blocks parse. The reader must pick gen 2: the NEW passphrase
    // opens the volume, the OLD one — which would unwrap the surviving gen-1
    // primary fine — is never given the chance.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let vkb = engram_core::fuse_fs::read_volume_keybag(
            &dev, record.keybag_block, record.vkb_mirror).unwrap();
        assert_eq!(vkb.generation(), 2,
            "the gen-2 mirror must beat the gen-1 primary");

        engram_core::fuse_fs::unlock_volume(&dev, &record, new_passphrase)
            .expect("the newer keybag's passphrase must unlock");
        let err = engram_core::fuse_fs::unlock_volume(&dev, &record, old_passphrase)
            .expect_err("the older keybag's passphrase must not be resurrected");
        assert!(err.starts_with("unlock keybag"),
            "gen 2 simply does not wrap the old passphrase: {}", err);
    }
}

// ── Smoke AQ: a migrated v2 volume writes below its keybag block ──────
//
// run_migrate allocates the VKB from the free pool, so the v2 encryption
// boundary must come from the CONTAINER LAYOUT (`container_data_frontier`),
// not from `keybag_block + 1`: the old rule moved the boundary above blocks
// that already hold volume data, and debug builds tripped the
// fixed-plaintext-region cross-check on ordinary writes. This replicates a
// FULL migrate on a hand-forged v1 image (smoke_al's technique, but through
// catalog.update + checkpoint_commit, and freeing the old keybag block like
// run_migrate does), then unlocks and writes — ideally reusing the freed old
// keybag block, which sits below the migrated VKB — and reads back
// byte-identical. Under a debug build the cross-check fires on any
// mis-bounded write, so reaching fsck CLEAN is the assertion.
#[test]
fn smoke_aq_a_migrated_volume_writes_below_its_migrated_keybag() {
    use engram_core::block::zero_block;
    use engram_core::crypto::{Keybag, VolumeKeybag, ContainerKeybag, CkbEntry,
                            SLOT_KIND_PASSPHRASE, vek_id};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("smoke_aq.img");
    let passphrase = b"full-migrate-frontier-42";
    let blocks = 3000u64;

    // ── Forge the v1 image, exactly as smoke_al does.
    let keybag_block;
    let metadata_blocks;
    {
        let mut dev = BlockDevice::create(&path, blocks).unwrap();
        let bitmap_start = FIRST_DATA_BLOCK;
        let bitmap_blocks = engram_core::bitmap::bitmap_blocks_needed(blocks);
        let cib_start = bitmap_start + bitmap_blocks;
        let cib_blocks = engram_core::spaceherd::cib_blocks_needed(blocks);
        let cab_blks = engram_core::spaceherd::cab_blocks_needed(cib_blocks);
        let cab_start_addr = if cab_blks > 0 { cib_start + cib_blocks } else { 0 };
        let refcount_start = cib_start + cib_blocks + cab_blks;
        let refcount_blocks = engram_core::allocator::refcount_blocks_needed(blocks);
        metadata_blocks =
            FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + cab_blks + refcount_blocks;

        let mut alloc = Allocator::new(bitmap_start, refcount_start, blocks, cib_start);
        for addr in 0..metadata_blocks { alloc.reserve(addr).unwrap(); }
        if cab_blks > 0 { alloc.setup_cab(cab_start_addr, cab_blks); }

        let (keybag, vek) = Keybag::create(passphrase).unwrap();
        keybag_block = alloc.alloc().unwrap();
        dev.write_block_plain(keybag_block, &keybag.to_block()).unwrap();
        dev.set_encryption_key(vek, keybag_block + 1);

        let mut vol_omap = ObjectMap::new(OID_FIRST);
        let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut vol_omap,
            1, "root", 0, 0).unwrap();
        vol.sync_record();
        vol_omap.flush(&mut dev, &mut alloc).unwrap();
        vol.record.omap_root = vol_omap.root();
        vol.record.next_oid = vol_omap.next_oid();
        vol.record.encrypted = true;
        vol.record.keybag_block = keybag_block;
        vol.record.encryption_mode = 1;
        vol.record.volume_uuid = [0; 16];
        vol.record.vkb_mirror = 0;

        dev.sync().unwrap();
        let mut container_omap = ObjectMap::new(OID_FIRST).plain();
        let mut catalog = engram_core::volume::VolumeCatalog::new();
        catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        container_omap.flush(&dev, &mut alloc).unwrap();

        let mut sb = Superblock::new(blocks, bitmap_start, bitmap_blocks,
            refcount_start, refcount_blocks);
        sb.volume_root = vol.inode_tree_root();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();
        sb.omap_root = vol_omap.root();
        sb.next_oid = vol_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.cib_start = cib_start;
        sb.cib_block_count = cib_blocks;
        sb.cab_start = cab_start_addr;
        sb.cab_block_count = cab_blks;

        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_format(&mut dev, &sb).unwrap();
        dev.sync().unwrap();
    }

    // The frontier contract this test pins: the layout-derived frontier is
    // exactly the reserved metadata region, and no pool block sits below it.
    // The identity `keybag_block == metadata_blocks` is stronger and
    // LAYOUT-DEPENDENT: it holds because this fixture is single-chunk (3000
    // blocks ≤ 32768), so the v1 keybag is the first pool allocation and
    // lands exactly AT the frontier; on multi-chunk images `best_chunk` can
    // place it higher and only the "not below" invariant carries.
    assert_eq!(engram_core::fuse_fs::container_data_frontier(blocks), metadata_blocks,
        "the frontier is the end of the fixed container-metadata region");
    assert_eq!(keybag_block, metadata_blocks,
        "single-chunk fixture: the v1 keybag is the first pool block, AT the frontier");

    // ── The FULL migrate: run_migrate's sequence through the commit,
    // including the release of the old v1 keybag block.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();

        let mut kb_block = zero_block();
        dev.read_block_plain(keybag_block, &mut kb_block).unwrap();
        let vek = Keybag::from_block(&kb_block).unwrap().unlock(passphrase).unwrap();

        let volume_uuid = [0x42u8; 16];
        let mut vkb = VolumeKeybag::new(volume_uuid);
        vkb.slots_mut()[0]
            .fill(&volume_uuid, &vek, passphrase, SLOT_KIND_PASSPHRASE, b"", 0).unwrap();
        vkb.vek_id = vek_id(&volume_uuid, &vek);
        vkb.set_generation(1);

        let vkb_block = alloc.alloc().unwrap();
        let vkb_mirror = alloc.alloc().unwrap();
        let ckb_block = alloc.alloc().unwrap();
        let ckb_mirror = alloc.alloc().unwrap();
        assert!(vkb_block > keybag_block,
            "the migrated VKB lives ABOVE the freed v1 keybag block — \
             that gap is what the old boundary rule got wrong");

        let vkb_data = vkb.to_block();
        dev.write_block_plain(vkb_block, &vkb_data).unwrap();
        dev.write_block_plain(vkb_mirror, &vkb_data).unwrap();

        let mut ckb = ContainerKeybag::new();
        ckb.set_generation(1);
        ckb.upsert(CkbEntry {
            volume_uuid,
            vkb_block,
            vkb_mirror,
            vkb_generation: vkb.generation(),
            vek_id: vkb.vek_id,
            flags: 0,
        });
        let ckb_data = ckb.to_block();
        dev.write_block_plain(ckb_block, &ckb_data).unwrap();
        dev.write_block_plain(ckb_mirror, &ckb_data).unwrap();
        dev.sync().unwrap();

        // Point of no return: record flip + superblock locator, one commit.
        let mut updated = record.clone();
        updated.encryption_mode = 3;
        updated.volume_uuid = volume_uuid;
        updated.keybag_block = vkb_block;
        updated.vkb_mirror = vkb_mirror;

        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &updated).unwrap();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
        sb.ckb_block = ckb_block;
        sb.ckb_mirror = ckb_mirror;
        sb.ckb_generation = ckb.generation();
        sb.ckb_crc32c = engram_core::checksum::crc32c(&ckb_data);
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

        // Janitorial: release the old v1 keybag block into the data pool.
        alloc.unref_block(keybag_block).unwrap();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // ── Unlock the migrated volume and WRITE: a file large enough that the
    // allocator reuses low pool blocks — the freed old keybag block among
    // them. Every one of those blocks is below the migrated VKB; the old
    // `keybag_block + 1` boundary would have debug-asserted on the flush.
    let payload: Vec<u8> = (0..512 * engram_core::block::BLOCK_SIZE)
        .map(|i| (i % 251) as u8).collect();
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, mut omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        assert_eq!(record.encryption_mode, 3, "the migrate commit flipped the record");
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut vol = Volume::open_versioned(record, 0);

        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &payload).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "low-blocks.bin", f.id, InodeType::File).unwrap();

        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        dev.sync().unwrap();
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        sb.volume_catalog_root = vc.root();
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

        // The deterministic form of the same check: the freed old v1 keybag
        // block is pool-eligible now, so a volume-class write may land on it
        // at any time. Aim one there directly. It sits BELOW the migrated
        // VKB, so a boundary derived from `keybag_block + 1` debug-asserts
        // on this flush; the layout frontier does not (the block is AT it).
        let mut low = zero_block();
        low[..16].copy_from_slice(b"low pool block!!");
        dev.write_block(keybag_block, &low).unwrap();
        dev.sync().unwrap();

        assert_eq!(dev.undeclared_writes(), 0,
            "every write on an encrypted image must carry a declared owner");
    }

    // ── Cold reopen: unlock, read back byte-identical, fsck CLEAN.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();

        let vol = Volume::open(record, 0);
        let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).unwrap();
        let entry = entries.iter().find(|e| e.name == "low-blocks.bin")
            .expect("low-blocks.bin not found after cold reopen");
        let data = vol.read_at_with_omap(&dev, &alloc, &omap, entry.inode_id, 0,
            payload.len() as u64).unwrap();
        assert_eq!(data, payload, "file data must read back byte-identical");

        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "SMOKE AQ: fsck must be CLEAN after migrate + writes:\n{}",
            report);
    }
}

/// Two volumes in one container, created with the SAME passphrase, must not
/// share a key. That is the whole point of the VEK/KEK/keybag hierarchy: the
/// credential opens a keyslot, the keyslot unwraps a KEK, the KEK unwraps a
/// VEK, and each of those is generated per volume. A flat
/// `volume_id -> key` table would pass every other test in this file and
/// fail this one.
#[test]
fn two_volumes_sharing_a_passphrase_do_not_share_a_key() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("shared-pass.img");
    let path_str = path.to_str().unwrap();
    let passphrase = b"the-very-same-words";

    engram_core::fuse_fs::mkfs_encrypted(path_str, 5000, passphrase).unwrap();
    engram_core::fuse_fs::volume_create(path_str, "second", 0, 0, Some(passphrase)).unwrap();

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();

    let (root, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let (second, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "second", false).unwrap();

    assert!(second.encrypted, "`volume create --passphrase` produced a plaintext volume");
    assert_eq!(second.encryption_mode, 3, "second volume is not volume-wide v2");
    assert_ne!(root.volume_uuid, second.volume_uuid,
        "both volumes carry the same UUID — the keyslot salt is not per-volume");
    assert_ne!(root.keybag_block, second.keybag_block,
        "both volumes point at the same keybag block");

    // The receipts. `vek_id` is a keyed digest over (volume_uuid, VEK), so
    // equal receipts would mean equal keys; unequal receipts prove they are
    // distinct without either VEK ever leaving its keybag.
    let root_kb = engram_core::fuse_fs::read_volume_keybag(
        &dev, root.keybag_block, root.vkb_mirror).unwrap();
    let second_kb = engram_core::fuse_fs::read_volume_keybag(
        &dev, second.keybag_block, second.vkb_mirror).unwrap();
    assert_ne!(root_kb.vek_id, second_kb.vek_id,
        "the same passphrase produced the same VEK in two volumes — unlocking \
         one would unlock the other's data");

    // And each passphrase really does open its own volume.
    engram_core::fuse_fs::unlock_volume(&dev, &second, passphrase)
        .expect("the passphrase given to `volume create` does not open the volume");
}

/// A volume created with its own passphrase must actually be encrypted on the
/// platter. The failure this replaces was a second volume written in the
/// clear inside an encrypted container.
///
/// It deliberately does NOT run fsck. `open_image_with_passphrase` unlocks
/// the volume named "root" and installs one key, so fsck cannot yet walk a
/// container whose volumes hold different keys — that is the next piece of
/// work, and a test asserting it passes today would be asserting a fiction.
#[test]
fn a_created_encrypted_volume_is_ciphertext_on_disk() {
    use std::io::{Read, Seek, SeekFrom};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("created-enc.img");
    let path_str = path.to_str().unwrap();

    engram_core::fuse_fs::mkfs_encrypted(path_str, 5000, b"root-pass").unwrap();
    engram_core::fuse_fs::volume_create(path_str, "vault", 0, 0, Some(b"vault-pass")).unwrap();

    let (omap_root, keybag_block) = {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (rec, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "vault", false).unwrap();
        assert!(rec.omap_root != 0, "created volume has no omap root");
        (rec.omap_root, rec.keybag_block)
    };

    // Read the omap root straight off the file, bypassing every key. A B-tree
    // node written in the clear starts with a recognisable header; ciphertext
    // does not. This is the exact check that caught the plaintext-in-an-
    // encrypted-container bug.
    let mut f = std::fs::File::open(&path).unwrap();
    let mut raw = vec![0u8; 4096];
    f.seek(SeekFrom::Start(omap_root * 4096)).unwrap();
    f.read_exact(&mut raw).unwrap();
    assert!(raw.iter().any(|&b| b != 0), "omap root block is all zeroes");
    let zeros = raw.iter().filter(|&&b| b == 0).count();
    assert!(zeros < raw.len() / 4,
        "the created volume's omap root looks like plaintext ({} of {} bytes are \
         zero) — it was written without its key", zeros, raw.len());

    // The keybag, by contrast, MUST be readable with no key at all.
    f.seek(SeekFrom::Start(keybag_block * 4096)).unwrap();
    f.read_exact(&mut raw).unwrap();
    let mut blk = [0u8; 4096];
    blk.copy_from_slice(&raw);
    engram_core::crypto::VolumeKeybag::from_block(&blk)
        .expect("the volume keybag is not readable without a key");
}

/// Snapshot reads on an encrypted image must decrypt. The regression this
/// pins: `snapshot_open` synthesizes a VolumeRecord with `encrypted: false`
/// (meaning "this caller did not know"), and a key-slot derivation that read
/// that as "plaintext" sent every snapshot read to the container slot —
/// restore failed, history and path lookup silently reported "not found",
/// on data that was one slot away the whole time.
#[test]
fn a_snapshot_of_an_encrypted_volume_reads_back_decrypted() {
    use engram_core::volume::{Volume, VolumeCatalog};
    use engram_core::snapshot::snapshot_open;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("enc-snap.img");
    let path_str = path.to_str().unwrap();
    let passphrase = b"snapshot-pass";

    engram_core::fuse_fs::mkfs_encrypted(path_str, 5000, passphrase).unwrap();

    // Session 1: unlock, write a file, snapshot, commit.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let mut alloc = Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start).unwrap();
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
        }
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);

        let mut omap = omap;
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap,
            engram_core::inode::InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, b"frozen secret").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap,
            engram_core::inode::ROOT_INODE, "secret.txt", f.id,
            engram_core::inode::InodeType::File).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        // Persist the volume record and mirror it into the legacy sb fields,
        // which is what `snapshot_create` freezes from.
        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        sb.volume_root = vol.record.inode_tree_root;
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.record.used_blocks;
        sb.omap_root = vol.record.omap_root;
        sb.next_oid = vol.record.next_oid;

        let mut snap_catalog = if sb.snapshot_catalog_root != 0 {
            engram_core::snapshot::SnapshotCatalog::with_root(sb.snapshot_catalog_root)
        } else {
            engram_core::snapshot::SnapshotCatalog::new()
        };
        engram_core::snapshot::snapshot_create(
            &dev, &mut alloc, &omap, &sb, &mut snap_catalog,
            &mut container_omap, "s1", vol.record.volume_id).unwrap();

        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.snapshot_catalog_root = snap_catalog.root();
        sb.volume_catalog_root = catalog.root();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
        dev.sync().unwrap();
    }

    // Session 2: fresh device, unlock, open the SNAPSHOT and read through it.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, passphrase).unwrap();
        let alloc = Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start).unwrap();

        let snap_catalog = engram_core::snapshot::SnapshotCatalog::with_root(
            sb.snapshot_catalog_root);
        let container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let snap = snap_catalog.lookup(&dev, &container_omap, "s1").unwrap();

        let (snap_omap, snap_vol) = snapshot_open(&snap, sb.sampling_factor);
        let id = snap_vol.resolve_path_with_omap(&dev, &snap_omap, "/secret.txt")
            .expect("path lookup through the snapshot failed — the snapshot's \
                     trees are being read on the wrong key slot");
        let data = snap_vol.read_at_with_omap(&dev, &alloc, &snap_omap, id, 0, 13).unwrap();
        assert_eq!(&data, b"frozen secret",
            "snapshot read returned wrong bytes — ciphertext, if the slot \
             derivation regressed");
    }
}

/// A plaintext volume beside an encrypted sibling must be able to COMMIT.
/// The regression this pins: `load_volume` handed back the volume's omap on
/// the hardcoded default slot while the volume itself sat on the container
/// slot. `register_volume_locked` (fired by the encrypted sibling's mere
/// presence in the catalog) locked slot 1, the flush pre-scan refused the
/// whole batch, and a FUSE session accepted writes, served them back from
/// cache, and lost every one of them at unmount.
#[test]
fn a_plaintext_volume_beside_an_encrypted_sibling_commits_and_reads_back() {
    use engram_core::volume::{Volume, VolumeCatalog};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("mixed.img");
    let path_str = path.to_str().unwrap();

    // Plaintext container, then an encrypted sibling with its own key.
    engram_core::fuse_fs::mkfs(path_str, 5000).unwrap();
    engram_core::fuse_fs::volume_create(path_str, "vault", 0, 0, Some(b"vault-pass")).unwrap();

    // Session on the PLAINTEXT root: write, commit, close.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", true).unwrap();
        let mut alloc = Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start).unwrap();
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
        }
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);

        let mut omap = omap;
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap,
            engram_core::inode::InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, b"plaintext data").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap,
            engram_core::inode::ROOT_INODE, "a.txt", f.id,
            engram_core::inode::InodeType::File).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        let mut container_omap = engram_core::fuse_fs::load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_catalog_root = catalog.root();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
            .expect("the plaintext volume's commit was refused — its omap is \
                     on the locked slot again");
        dev.sync().expect("sync refused: a plaintext volume's block is being \
                           flushed through the encrypted sibling's slot");
    }

    // Fresh session: the write must have survived.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let alloc = Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start).unwrap();
        let vol = Volume::open(record, sb.sampling_factor);
        let id = vol.resolve_path_with_omap(&dev, &omap, "/a.txt")
            .expect("the committed file is gone");
        let data = vol.read_at_with_omap(&dev, &alloc, &omap, id, 0, 14).unwrap();
        assert_eq!(&data, b"plaintext data");
    }
}

/// Two encrypted siblings, one unlocked, are not corruption.
///
/// With one key slot an fsck session can install only ONE sibling's VEK. The
/// per-volume walk already skipped the other by receipt — but the RETAINED
/// generation's legacy mirror and any SNAPSHOT of the un-keyed sibling were
/// still read on the wrong slot (the retained legacy mirror names it),
/// and a healthy multi-vault image came back
/// ERRORS DETECTED, exit 1, with `--repair` refusing forever and no passphrase
/// able to clear it. A missing key is not damage: the verdict is CLEAN with
/// warnings, real corruption is still an Error, and repair refuses because the
/// reachable set is genuinely short — not because it found rot.
#[test]
fn an_unkeyed_encrypted_sibling_is_unverified_not_corrupt() {
    use engram_core::volume::{Volume, VolumeCatalog};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("two-vaults.img");
    let path_str = path.to_str().unwrap();

    // Plaintext container; two encrypted vaults, each its own key. Give vlt1 a
    // file and a snapshot, so the retained mirror and the snapshot catalog both
    // name an encrypted volume.
    engram_core::fuse_fs::mkfs(path_str, 6000).unwrap();
    engram_core::fuse_fs::volume_create(path_str, "vlt1", 0, 0, Some(b"pp1")).unwrap();
    engram_core::fuse_fs::volume_create(path_str, "vlt2", 0, 0, Some(b"pp2")).unwrap();

    // Session on vlt1: write, snapshot, commit (this leaves a retained gen).
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "vlt1", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, b"pp1").unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
        }
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);

        let mut omap = omap;
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0x5Au8; 20000]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "held.bin", f.id, InodeType::File).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut cat = VolumeCatalog::with_root(sb.volume_catalog_root);
        cat.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        co.flush(&dev, &mut alloc).unwrap();
        sb.volume_catalog_root = cat.root();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        // Legacy mirror names vlt1 (the last committer) — the retained trap.
        sb.omap_root = vol.record.omap_root;
        sb.volume_root = vol.record.inode_tree_root;
        sb.next_oid = vol.record.next_oid;
        sb.next_inode_id = vol.record.next_inode_id;
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
        dev.sync().unwrap();
    }

    // A second commit so the vlt1 generation above is the RETAINED one.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);
        alloc.flush(&mut dev).unwrap();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
        dev.sync().unwrap();
    }

    // fsck with ONLY vlt2 unlocked: vlt1 (volume + snapshot + retained mirror)
    // is un-keyed. Every finding about it must be a Warning, never an Error.
    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let (v2rec, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "vlt2", false).unwrap();
    engram_core::fuse_fs::unlock_volume(&dev, &v2rec, b"pp2").unwrap();
    let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);

    let report = fsck::fsck(&mut dev, &alloc, &sb);
    let errors = report.count(fsck::Severity::Error) + report.count(fsck::Severity::Critical);
    assert_eq!(errors, 0,
        "a healthy two-vault image with one key installed reported corruption:\n{}",
        report);
    assert!(report.reachable_incomplete,
        "the un-keyed sibling must leave the reachable set marked incomplete");
    assert!(report.findings.iter().any(|f| f.category == "unverified"),
        "the un-keyed sibling must be named unverified:\n{}", report);

    // Repair refuses: the set is short, even though nothing is corrupt.
    let mut sb2 = sb.clone();
    let r = engram_core::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb2);
    assert!(r.is_err() && r.unwrap_err().contains("refusing to repair"),
        "repair must refuse while a sibling is unverified");

    // Control: real corruption in the KEYED sibling is still an Error. Zero
    // vlt2's whole omap root block so the node is unparseable no matter how
    // XTS decrypts it — the downgrade must not have swallowed a keyed
    // volume's damage.
    let v2_omap_root = v2rec.omap_root;
    assert!(v2_omap_root != 0, "vlt2 has no omap root to corrupt");
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(v2_omap_root * 4096)).unwrap();
        f.write_all(&[0u8; 4096]).unwrap();
        f.sync_all().unwrap();
    }
    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let (v2rec, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "vlt2", false).unwrap();
    engram_core::fuse_fs::unlock_volume(&dev, &v2rec, b"pp2").unwrap();
    let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.count(fsck::Severity::Error) + report.count(fsck::Severity::Critical) > 0,
        "corrupting the KEYED sibling's inode root must still be an Error:\n{}", report);
}

/// Deleting a volume takes its snapshots with it.
///
/// Mounting auto-creates snapshots, so a volume that was ever mounted carries
/// history. `volume_delete` used to leave those records in the catalog naming a
/// volume that no longer existed — untidy for a plaintext volume (fsck warned),
/// a trap for an encrypted one (its key died with it, so the snapshot became
/// permanently unverifiable AND undeletable). The delete now sweeps them in the
/// same transaction, keyed with the volume's own slot.
#[test]
fn deleting_an_encrypted_volume_takes_its_snapshots() {
    use engram_core::volume::{Volume, VolumeCatalog};
    use engram_core::snapshot::SnapshotCatalog;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cascade.img");
    let path_str = path.to_str().unwrap();

    engram_core::fuse_fs::mkfs(path_str, 6000).unwrap();
    engram_core::fuse_fs::volume_create(path_str, "vault", 0, 0, Some(b"pw")).unwrap();
    let vault_id;

    // Session on vault: write a file, snapshot it (the snapshot now holds real
    // blocks), then remove the file so the volume is empty and deletable.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "vault", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, b"pw").unwrap();
        vault_id = record.volume_id;
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
        }
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);

        let mut omap = omap;
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0x33u8; 12000]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "held.bin", f.id, InodeType::File).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut cat = VolumeCatalog::with_root(sb.volume_catalog_root);
        cat.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        // snapshot_create freezes from the legacy sb mirror.
        sb.omap_root = vol.record.omap_root;
        sb.volume_root = vol.record.inode_tree_root;
        sb.next_oid = vol.record.next_oid;
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.record.used_blocks;
        let mut sc = if sb.snapshot_catalog_root != 0 {
            SnapshotCatalog::with_root(sb.snapshot_catalog_root)
        } else { SnapshotCatalog::new() };
        engram_core::snapshot::snapshot_create(&dev, &mut alloc, &omap, &sb,
            &mut sc, &mut co, "vsnap", vault_id).unwrap();

        // Now empty the volume: unlink the file and free its inode.
        vol.remove_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "held.bin").unwrap();
        vol.delete_inode_with_omap(&dev, &mut alloc, &mut omap, f.id).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        cat.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();

        co.flush(&dev, &mut alloc).unwrap();
        sb.snapshot_catalog_root = sc.root();
        sb.volume_catalog_root = cat.root();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        sb.omap_root = vol.record.omap_root;
        sb.volume_root = vol.record.inode_tree_root;
        sb.next_oid = vol.record.next_oid;
        sb.next_inode_id = vol.record.next_inode_id;
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
        dev.sync().unwrap();
    }

    // The snapshot exists and belongs to the vault.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let co = engram_core::fuse_fs::load_container_omap(&sb);
        let sc = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
        let all = sc.list(&dev, &co).unwrap();
        assert!(all.iter().any(|s| s.name == "vsnap" && s.volume_id == vault_id),
            "setup did not create the vault's snapshot");
    }

    // Delete the vault WITH its passphrase.
    engram_core::fuse_fs::volume_delete(path_str, "vault", Some(b"pw")).unwrap();

    // The snapshot is gone, the vault is gone, and fsck is CLEAN with no
    // "does not match any known volume" left behind.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let co = engram_core::fuse_fs::load_container_omap(&sb);
        let sc = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
        let all = sc.list(&dev, &co).unwrap();
        assert!(!all.iter().any(|s| s.volume_id == vault_id),
            "the deleted vault's snapshots were orphaned in the catalog");

        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
        }
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let report = fsck::fsck(&mut dev, &alloc, &sb);
        assert_eq!(report.count(fsck::Severity::Error) + report.count(fsck::Severity::Critical), 0,
            "fsck found errors after the cascade delete:\n{}", report);
        assert!(!report.findings.iter().any(|f| f.message.contains("does not match any known volume")),
            "an orphaned snapshot warning survived the cascade:\n{}", report);
    }
}

/// A locked snapshot blocks the whole delete — atomically, naming the snapshot.
#[test]
fn volume_delete_refuses_a_locked_snapshot() {
    use engram_core::volume::Volume;
    use engram_core::snapshot::{SnapshotCatalog, snapshot_set_lock};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("locked.img");
    let path_str = path.to_str().unwrap();

    engram_core::fuse_fs::mkfs(path_str, 6000).unwrap();
    engram_core::fuse_fs::volume_create(path_str, "vault", 0, 0, Some(b"pw")).unwrap();
    let vault_id;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "vault", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, b"pw").unwrap();
        vault_id = record.volume_id;
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
        }
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        sb.omap_root = record.omap_root;
        sb.volume_root = record.inode_tree_root;
        sb.next_oid = record.next_oid;
        sb.next_inode_id = record.next_inode_id;
        let _ = Volume::open_versioned(record, sb.sampling_factor);
        let mut sc = if sb.snapshot_catalog_root != 0 {
            SnapshotCatalog::with_root(sb.snapshot_catalog_root)
        } else { SnapshotCatalog::new() };
        engram_core::snapshot::snapshot_create(&dev, &mut alloc, &omap, &sb,
            &mut sc, &mut co, "keep", vault_id).unwrap();
        snapshot_set_lock(&dev, &mut alloc, &mut sc, &mut co, "keep", true).unwrap();
        co.flush(&dev, &mut alloc).unwrap();
        sb.snapshot_catalog_root = sc.root();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
        dev.sync().unwrap();
    }

    let err = engram_core::fuse_fs::volume_delete(path_str, "vault", Some(b"pw")).unwrap_err();
    assert!(err.contains("locked snapshot") && err.contains("keep"),
        "delete must refuse and name the locked snapshot, got: {}", err);

    // Atomic: the vault and its snapshot both survive, fsck CLEAN.
    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let co = engram_core::fuse_fs::load_container_omap(&sb);
    let vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
    assert!(vc.lookup_by_name(&dev, &co, "vault").is_ok(), "the vault was deleted despite the refusal");
    let sc = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    assert!(sc.list(&dev, &co).unwrap().iter().any(|s| s.name == "keep"),
        "the locked snapshot was removed despite the refusal");
}

/// A stale orphaned snapshot that recycled a live volume's id must not brick
/// that volume's deletion.
///
/// `volume_id` is reused (next = max_live + 1) and a snapshot record carries no
/// volume_uuid. An older `volume_delete` that did not cascade left snapshots
/// orphaned under a since-deleted volume's id and dead key. When a new volume
/// recycles that id, the cascade's by-id filter matches the stranger too;
/// walking it under the NEW key fails the btree checksum and — before the fix —
/// aborted the whole delete, leaving a healthy empty volume permanently
/// undeletable. The delete now confirms each candidate decrypts under the
/// volume's own key and leaves the stranger untouched.
#[test]
fn a_reused_id_orphan_snapshot_does_not_brick_the_delete() {
    use engram_core::volume::{Volume, VolumeCatalog};
    use engram_core::snapshot::SnapshotCatalog;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("reused.img");
    let path_str = path.to_str().unwrap();

    engram_core::fuse_fs::mkfs(path_str, 6000).unwrap();
    engram_core::fuse_fs::volume_create(path_str, "vaultA", 0, 0, Some(b"passA")).unwrap();
    let orphan_id;

    // Session: snapshot vaultA (frozen under VaultA's VEK), then remove vaultA
    // from the VOLUME catalog but LEAVE its snapshot — exactly the state an
    // older non-cascading delete left behind.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "vaultA", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, b"passA").unwrap();
        orphan_id = record.volume_id;
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
        }
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);
        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        sb.omap_root = record.omap_root;
        sb.volume_root = record.inode_tree_root;
        sb.next_oid = record.next_oid;
        sb.next_inode_id = record.next_inode_id;
        let _ = Volume::open_versioned(record.clone(), sb.sampling_factor);
        let mut sc = if sb.snapshot_catalog_root != 0 {
            SnapshotCatalog::with_root(sb.snapshot_catalog_root)
        } else { SnapshotCatalog::new() };
        engram_core::snapshot::snapshot_create(&dev, &mut alloc, &omap, &sb,
            &mut sc, &mut co, "orphan", orphan_id).unwrap();
        // Drop vaultA from the volume catalog, freeing its id. The snapshot
        // stays. (An old delete also freed the keybag; not needed here — vaultB
        // gets a fresh VEK regardless, which is what makes the orphan foreign.)
        let mut vc = VolumeCatalog::with_root(sb.volume_catalog_root);
        vc.delete(&dev, &mut alloc, &mut co, orphan_id).unwrap();
        co.flush(&dev, &mut alloc).unwrap();
        sb.snapshot_catalog_root = sc.root();
        sb.volume_catalog_root = vc.root();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
        dev.sync().unwrap();
    }

    // A new encrypted volume recycles the freed id.
    engram_core::fuse_fs::volume_create(path_str, "vaultB", 0, 0, Some(b"passB")).unwrap();
    let vault_b_id = {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let (r, _) = engram_core::fuse_fs::load_volume(&dev, &sb, "vaultB", false).unwrap();
        r.volume_id
    };
    assert_eq!(vault_b_id, orphan_id, "test needs vaultB to recycle vaultA's id");

    // The empty vaultB, with its correct passphrase, MUST delete — the stranger
    // must not block it.
    engram_core::fuse_fs::volume_delete(path_str, "vaultB", Some(b"passB"))
        .expect("a healthy empty volume was bricked by a stale same-id orphan");

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let co = engram_core::fuse_fs::load_container_omap(&sb);
    let vc = engram_core::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
    assert!(vc.lookup_by_name(&dev, &co, "vaultB").is_err(), "vaultB was not deleted");
    // The stranger is left exactly as it was — not swept under the wrong key.
    let sc = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    assert!(sc.list(&dev, &co).unwrap().iter().any(|s| s.name == "orphan"),
        "the stale orphan was wrongly swept under vaultB's key");

    let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.count(fsck::Severity::Error) + report.count(fsck::Severity::Critical), 0,
        "fsck errored after deleting vaultB past the orphan:\n{}", report);
}

/// Scrub detects rot in a volume whose key is NOT the one it walks.
///
/// The bug: `scrub_resumable` walked only the legacy single-volume superblock
/// mirror, so on a mixed container a passphrase for one volume made scrub scan
/// that volume and report CLEAN over another's rot — the integrity oracle
/// blind to exactly the data it exists to guard. The keyless checksum-tree
/// backbone now runs unconditionally: rot is detected across every volume with
/// no key at all, and a per-volume keyed walk only attributes it on top.
#[test]
fn scrub_detects_rot_in_an_unwalked_encrypted_volume() {
    use engram_core::volume::{Volume, VolumeCatalog};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scrub-mixed.img");
    let path_str = path.to_str().unwrap();

    engram_core::fuse_fs::mkfs(path_str, 6000).unwrap();
    engram_core::fuse_fs::volume_create(path_str, "vault", 0, 0, Some(b"vault-pass")).unwrap();

    // Write a checksummed file into the encrypted vault. sampling_factor = 1
    // records a checksum for every block; the checksum covers the STORED
    // (ciphertext) bytes, which is what lets a keyless scrub verify it.
    let data_addr;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        sb.sampling_factor = 1;
        let (record, omap) = engram_core::fuse_fs::load_volume(&dev, &sb, "vault", true).unwrap();
        engram_core::fuse_fs::unlock_volume(&dev, &record, b"vault-pass").unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
        }
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);

        let mut omap = omap;
        let mut vol = Volume::open_versioned(record, 1); // sampling_factor = 1
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0x6Cu8; 8192]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "secret.bin", f.id, InodeType::File).unwrap();
        data_addr = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap().extents[0].start;
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();

        let mut co = engram_core::fuse_fs::load_container_omap(&sb);
        let mut cat = VolumeCatalog::with_root(sb.volume_catalog_root);
        cat.update(&dev, &mut alloc, &mut co, &vol.record).unwrap();
        co.flush(&dev, &mut alloc).unwrap();
        sb.volume_catalog_root = cat.root();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        alloc.flush(&mut dev).unwrap();
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        assert_ne!(sb.checksum_tree_root, 0, "no checksums were recorded");
        engram_core::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
        dev.sync().unwrap();
    }

    // Control: a fresh open with NO key scrubs clean (the checksum covers the
    // ciphertext, so a keyless pass verifies it without decrypting).
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let report = fsck::scrub(&mut dev, &sb, true);
        assert_eq!(report.checksum_errors, 0,
            "clean mixed image must scrub clean without a key:\n{}", report);
        assert!(report.blocks_checksummed > 0, "the vault's checksums were not seen");
    }

    // Corrupt the vault's data block on disk (ciphertext; the recorded checksum
    // covers these very bytes).
    {
        use std::io::{Seek, SeekFrom, Write, Read};
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(data_addr * 4096)).unwrap();
        let mut b = [0u8; 4096];
        f.read_exact(&mut b).unwrap();
        b[123] ^= 0xFF;
        f.seek(SeekFrom::Start(data_addr * 4096)).unwrap();
        f.write_all(&b).unwrap();
        f.sync_all().unwrap();
    }

    // Scrub with NO key installed — the legacy mirror names the PLAINTEXT root,
    // so the old attributed-only walk never looked at the vault. The backbone
    // must catch the rot regardless.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = engram_core::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let report = fsck::scrub(&mut dev, &sb, true);
        assert!(report.checksum_errors >= 1,
            "scrub reported CLEAN over real rot in an unwalked encrypted volume:\n{}", report);
        assert!(!report.is_clean(), "verdict must be ERRORS DETECTED");
    }
}
