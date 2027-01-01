use super::*;
use crate::block::BlockDevice;
use crate::superblock::Superblock;
use tempfile::TempDir;

fn temp_device(blocks: u64) -> (TempDir, BlockDevice) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let dev = BlockDevice::create(&path, blocks).unwrap();
    (dir, dev)
}


/// Dummy allocator for pure checkpoint-ring tests (no block lifecycle involved).
fn test_alloc(blocks: u64) -> crate::allocator::Allocator {
    crate::allocator::Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0)
}

/// Create a superblock with layout: ring [0..64), bitmap at 64, refcount at 65.
fn make_superblock(block_count: u64) -> Superblock {
    Superblock::new(
        block_count,
        FIRST_DATA_BLOCK,      // bitmap_start = 64
        1,                      // bitmap_block_count
        FIRST_DATA_BLOCK + 1,  // refcount_start = 65
        1,                      // refcount_block_count
    )
}

// ── Format writes initial checkpoint ────────────────────────────────

#[test]
fn format_writes_slot_zero() {
    let (_dir, mut dev) = temp_device(200);
    let sb = make_superblock(200);
    // checkpoint_seq starts at 1 → slot_for_seq(1) = 1
    checkpoint_format(&mut dev, &sb).unwrap();

    let s1 = read_slot(&mut dev, 1).unwrap();
    assert!(s1.is_some());
    assert_eq!(s1.unwrap().checkpoint_seq, 1);

    // Slot 0 should be empty (format writes to slot_for_seq, not hardcoded 0).
    let s0 = read_slot(&mut dev, 0).unwrap();
    assert!(s0.is_none());
}

// ── Commit advances through ring ────────────────────────────────────

#[test]
fn commit_advances_ring_slots() {
    let (_dir, mut dev) = temp_device(200);
    let mut sb = make_superblock(200);
    let mut alloc = test_alloc(200);
    checkpoint_format(&mut dev, &sb).unwrap();
    // Format: seq=1 → slot 1 (1%64=1)... wait, format writes to slot 0.
    // sb.checkpoint_seq = 1 after format.

    // Commit 1: seq 1→2, writes to slot 2%64=2.
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    assert_eq!(sb.checkpoint_seq, 2);
    let s = read_slot(&mut dev, 2).unwrap().unwrap();
    assert_eq!(s.checkpoint_seq, 2);

    // Commit 2: seq 2→3, writes to slot 3%64=3.
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    assert_eq!(sb.checkpoint_seq, 3);
    let s = read_slot(&mut dev, 3).unwrap().unwrap();
    assert_eq!(s.checkpoint_seq, 3);

    // Slot 2 still has seq 2.
    let s2 = read_slot(&mut dev, 2).unwrap().unwrap();
    assert_eq!(s2.checkpoint_seq, 2);
}

// ── Recovery picks highest valid seq ────────────────────────────────

#[test]
fn recover_picks_highest_seq() {
    let (_dir, mut dev) = temp_device(200);
    let mut sb = make_superblock(200);
    let mut alloc = test_alloc(200);
    checkpoint_format(&mut dev, &sb).unwrap();

    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    assert_eq!(sb.checkpoint_seq, 4);

    let recovered = checkpoint_recover(&mut dev).unwrap();
    assert_eq!(recovered.checkpoint_seq, 4);
    assert_eq!(recovered.block_count, 200);
    assert_eq!(recovered.bitmap_start, FIRST_DATA_BLOCK);
}

// ── Recovery survives corrupt slot ──────────────────────────────────

#[test]
fn recover_survives_corrupt_latest() {
    let (_dir, mut dev) = temp_device(200);
    let mut sb = make_superblock(200);
    let mut alloc = test_alloc(200);
    checkpoint_format(&mut dev, &sb).unwrap();

    // Commit: seq 2 at slot 2.
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    // Corrupt the latest slot (2).
    let garbage = [0xFFu8; BLOCK_SIZE];
    dev.write_block(2, &garbage).unwrap();

    // Recovery falls back to slot 0 (seq 1 from format).
    let recovered = checkpoint_recover(&mut dev).unwrap();
    assert_eq!(recovered.checkpoint_seq, 1);
}

// ── All ring slots corrupt → error ──────────────────────────────────

#[test]
fn recover_all_corrupt_fails() {
    let (_dir, mut dev) = temp_device(200);
    let garbage = [0xFFu8; BLOCK_SIZE];
    for i in 0..CHECKPOINT_AREA_BLOCKS {
        dev.write_block(i, &garbage).unwrap();
    }
    let result = checkpoint_recover(&mut dev);
    assert!(result.is_err());
}

// ── Empty device → no valid checkpoint ──────────────────────────────

#[test]
fn recover_empty_device_fails() {
    let (_dir, mut dev) = temp_device(200);
    let result = checkpoint_recover(&mut dev);
    assert!(result.is_err());
}

// ── Checkpoint preserves all superblock fields ──────────────────────

#[test]
fn checkpoint_preserves_fields() {
    let (_dir, mut dev) = temp_device(300);
    let mut sb = make_superblock(300);
    let mut alloc = test_alloc(300);
    sb.volume_root = 42;
    checkpoint_format(&mut dev, &sb).unwrap();

    sb.volume_root = 99;
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    let recovered = checkpoint_recover(&mut dev).unwrap();
    assert_eq!(recovered.volume_root, 99);
    assert_eq!(recovered.block_count, 300);
    assert_eq!(recovered.bitmap_start, FIRST_DATA_BLOCK);
    assert_eq!(recovered.refcount_start, FIRST_DATA_BLOCK + 1);
}

// ── Ring wraparound ─────────────────────────────────────────────────

#[test]
fn ring_wraps_around_after_64_commits() {
    let (_dir, mut dev) = temp_device(200);
    let mut sb = make_superblock(200);
    let mut alloc = test_alloc(200);
    checkpoint_format(&mut dev, &sb).unwrap();

    // 70 commits → wraps past slot 63 back to low slots.
    for _ in 0..70 {
        checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }
    assert_eq!(sb.checkpoint_seq, 71);

    let recovered = checkpoint_recover(&mut dev).unwrap();
    assert_eq!(recovered.checkpoint_seq, 71);

    // Slot 71%64 = 7 should have seq 71.
    let s = read_slot(&mut dev, 7).unwrap().unwrap();
    assert_eq!(s.checkpoint_seq, 71);
}

// ── Checkpoint list ─────────────────────────────────────────────────

#[test]
fn checkpoint_list_returns_valid_slots() {
    let (_dir, mut dev) = temp_device(200);
    let mut sb = make_superblock(200);
    let mut alloc = test_alloc(200);
    checkpoint_format(&mut dev, &sb).unwrap();

    // 5 commits → seq 2..6 + initial seq 1
    for _ in 0..5 {
        checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    let list = checkpoint_list(&mut dev).unwrap();
    assert_eq!(list.len(), 6); // seq 1 (format) + 5 commits
    // Sorted ascending
    assert_eq!(list[0].1, 1);
    assert_eq!(list[5].1, 6);
}

// ── Checkpoint rollback ─────────────────────────────────────────────

#[test]
fn rollback_to_previous_checkpoint() {
    let (_dir, mut dev) = temp_device(200);
    let mut sb = make_superblock(200);
    let mut alloc = test_alloc(200);
    sb.volume_root = 100;
    checkpoint_format(&mut dev, &sb).unwrap();

    sb.volume_root = 200;
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    sb.volume_root = 300;
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();

    // Rollback to seq 2 (volume_root=200)
    let rolled = checkpoint_rollback(&mut dev, 2).unwrap();
    assert_eq!(rolled.volume_root, 200);
    assert_eq!(rolled.checkpoint_seq, 2);
}

#[test]
fn rollback_to_overwritten_slot_fails() {
    let (_dir, mut dev) = temp_device(200);
    let mut sb = make_superblock(200);
    let mut alloc = test_alloc(200);
    checkpoint_format(&mut dev, &sb).unwrap();

    // 70 commits: slot 0 (seq 1 from format) gets overwritten by seq 64
    for _ in 0..70 {
        checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // Seq 1 is gone — slot 0 now has seq 64
    let result = checkpoint_rollback(&mut dev, 1);
    assert!(result.is_err());
}

// ── Orphan recovery ─────────────────────────────────────────────────

/// Reserve fixed metadata blocks (checkpoint ring + bitmap + refcount).
fn reserve_metadata_blocks(alloc: &mut crate::allocator::Allocator) {
    for _ in 0..(FIRST_DATA_BLOCK + 2) {
        alloc.alloc().unwrap();
    }
}

#[test]
fn orphan_recovery_clean_filesystem() {
    let (_dir, mut dev) = temp_device(300);
    let mut alloc = crate::allocator::Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, 300, 0);
    reserve_metadata_blocks(&mut alloc);

    let vol = crate::volume::Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let mut sb = Superblock::new(
        300, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol.inode_tree_root();

    let report = recover_orphans(&mut dev, &mut alloc, &sb).unwrap();
    assert_eq!(report.blocks_reclaimed, 0, "clean FS should have zero orphans");
}

#[test]
fn orphan_recovery_reclaims_leaked_block() {
    let (_dir, mut dev) = temp_device(300);
    let mut alloc = crate::allocator::Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, 300, 0);
    reserve_metadata_blocks(&mut alloc);

    let vol = crate::volume::Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let orphan_addr = alloc.alloc().map_err(|e| e.to_string()).unwrap();
    let free_before = alloc.free_count();

    let mut sb = Superblock::new(
        300, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol.inode_tree_root();

    let report = recover_orphans(&mut dev, &mut alloc, &sb).unwrap();
    assert_eq!(report.blocks_reclaimed, 1, "should reclaim exactly 1 orphan");
    assert_eq!(report.bytes_freed, BLOCK_SIZE as u64);
    assert_eq!(alloc.free_count(), free_before + 1);
    assert!(!alloc.is_used(orphan_addr).unwrap());
}

#[test]
fn orphan_recovery_preserves_file_data() {
    use crate::inode::InodeType;
    use crate::volume::Volume;

    let (_dir, mut dev) = temp_device(400);
    let mut alloc = crate::allocator::Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, 400, 0);
    reserve_metadata_blocks(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let inode = vol.create_entry(
        &mut dev, &mut alloc, crate::inode::ROOT_INODE, "hello.txt", InodeType::File,
    ).unwrap();

    let data = vec![0x42u8; 4 * BLOCK_SIZE];
    vol.write_at(&mut dev, &mut alloc, inode.id, 0, &data).unwrap();

    let _orphan = alloc.alloc().map_err(|e| e.to_string()).unwrap();

    let mut sb = Superblock::new(
        400, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol.inode_tree_root();

    let report = recover_orphans(&mut dev, &mut alloc, &sb).unwrap();
    assert_eq!(report.blocks_reclaimed, 1);

    let read_back = vol.read_at(&mut dev, &alloc, inode.id, 0, (4 * BLOCK_SIZE) as u64).unwrap();
    assert_eq!(read_back, data, "file data must survive orphan recovery");
}

#[test]
fn recover_orphans_preserves_snapshot_blocks() {
    use crate::snapshot::{SnapshotCatalog, SnapshotRecord};
    use crate::volume::Volume;

    let (_dir, mut dev) = temp_device(500);
    let mut alloc = crate::allocator::Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, 500, 0);
    reserve_metadata_blocks(&mut alloc);

    // Create a non-omap volume with a file
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let inode = vol.create_entry(
        &mut dev, &mut alloc, crate::inode::ROOT_INODE,
        "data.txt", crate::inode::InodeType::File,
    ).unwrap();
    vol.write_at(&mut dev, &mut alloc, inode.id, 0, b"snapshot data!").unwrap();

    let mut sb = Superblock::new(
        500, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol.inode_tree_root();

    // Create a snapshot catalog with a record.
    // The snapshot's volume_root points to the same physical inode tree.
    // omap_root=0 means no omap indirection (recover_orphans skips omap walk).
    let mut catalog = SnapshotCatalog::new();
    let rec = SnapshotRecord {
        name: "v1".to_string(),
        created: 1_700_000_000_000_000_000,
        omap_root: 0,
        volume_root: vol.inode_tree_root(),
        next_oid: 0,
        next_inode_id: 2,
        used_blocks: 2,
        volume_id: 1,
        locked: 0,
    };
    let mut container_omap = ObjectMap::new(crate::omap::OID_FIRST);
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    sb.snapshot_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    // Add an orphan block (allocated but unreachable)
    let orphan_addr = alloc.alloc().map_err(|e| e.to_string()).unwrap();

    // Run orphan recovery — should reclaim orphan but preserve catalog + snapshot blocks
    let report = recover_orphans(&mut dev, &mut alloc, &sb).unwrap();
    assert_eq!(report.blocks_reclaimed, 1, "should reclaim exactly the orphan");
    assert!(!alloc.is_used(orphan_addr).unwrap(), "orphan should be freed");

    // Snapshot catalog block must still be allocated
    assert!(alloc.is_used(catalog.root()).unwrap(),
        "snapshot catalog root must survive orphan recovery");

    // Verify file data is still readable on live volume
    let data = vol.read_at(&mut dev, &alloc, inode.id, 0, 14).unwrap();
    assert_eq!(&data, b"snapshot data!", "file data must survive orphan recovery");
}

/// A sequence number belongs to exactly one slot. When a second slot claims
/// the same sequence — a stale generation whose Fletcher-64 still passes, or a
/// forged block — recovery has to pick the canonical one. Before the tiebreak
/// the lowest slot index won, so the impostor could decide which roots the
/// filesystem mounted.
#[test]
fn recover_prefers_canonical_slot_on_duplicate_seq() {
    let (_dir, mut dev) = temp_device(300);
    let mut alloc = test_alloc(300);

    let mut real = make_superblock(300);
    real.volume_root = 200;
    checkpoint_commit(&mut dev, &mut real, &mut alloc).unwrap();
    let seq = real.checkpoint_seq;
    let canonical = slot_for_seq(seq);

    // Same sequence, different roots, written to a slot it has no claim to.
    let mut impostor = real.clone();
    impostor.volume_root = 111;
    let wrong_slot = (canonical + 1) % CHECKPOINT_AREA_BLOCKS;
    write_slot(&mut dev, wrong_slot, &impostor).unwrap();
    dev.sync().unwrap();

    let recovered = checkpoint_recover(&mut dev).unwrap();
    assert_eq!(recovered.checkpoint_seq, seq);
    assert_eq!(recovered.volume_root, 200,
        "recovery must mount the canonical slot's roots, not the duplicate's");

    // Also true when the impostor sits at a LOWER slot index — the case the
    // old `>` comparison got wrong.
    let (_dir2, mut dev2) = temp_device(300);
    let mut alloc2 = test_alloc(300);
    let mut real2 = make_superblock(300);
    real2.volume_root = 200;
    // Burn slots so the canonical slot is not slot 0.
    for _ in 0..3 {
        checkpoint_commit(&mut dev2, &mut real2, &mut alloc2).unwrap();
    }
    let seq2 = real2.checkpoint_seq;
    let canonical2 = slot_for_seq(seq2);
    assert!(canonical2 > 0);
    let mut impostor2 = real2.clone();
    impostor2.volume_root = 111;
    write_slot(&mut dev2, canonical2 - 1, &impostor2).unwrap();
    dev2.sync().unwrap();
    assert_eq!(checkpoint_recover(&mut dev2).unwrap().volume_root, 200);
}
