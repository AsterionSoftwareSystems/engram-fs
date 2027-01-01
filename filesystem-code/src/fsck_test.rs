use super::*;
use crate::allocator::Allocator;
use crate::block::{BlockDevice, BLOCK_SIZE};
use crate::checkpoint::FIRST_DATA_BLOCK;
use crate::compress::{
    ALGO_ZSTD, TABLE_INLINE, COMPRESSION_XATTR_NAME, COMPRESSION_CHUNK_SIZE,
    CompressionHeader, ChunkEntry, BlockTable,
    block_table_to_bytes, compress_chunk, blocks_needed, DEFAULT_ZSTD_LEVEL,
};
use crate::inode::{Extent, InodeType, ROOT_INODE};
use crate::omap::{ObjectMap, OID_FIRST};
use crate::volume::Volume;
use tempfile::TempDir;

fn setup(total_blocks: u64) -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("fsck_test.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    (dir, dev, alloc)
}

fn reserve_meta(alloc: &mut Allocator) {
    // Reserve checkpoint slots + bitmap + refcount blocks
    for _ in 0..FIRST_DATA_BLOCK + 2 {
        let _ = alloc.alloc();
    }
}

fn make_sb(total: u64, vol_root: BlockAddress) -> Superblock {
    let mut sb = Superblock::new(
        total, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol_root;
    sb
}

#[test]
fn clean_empty_filesystem() {
    let (_dir, mut dev, mut alloc) = setup(200);
    reserve_meta(&mut alloc);

    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let sb = make_sb(200, vol.inode_tree_root());

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "empty FS should be clean:\n{}", report);
    assert!(report.inodes_checked >= 1, "should check root inode");
}

#[test]
fn clean_filesystem_with_files() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create several files with data
    for i in 0..10 {
        let name = format!("file_{}.txt", i);
        let inode = vol.create_entry(
            &mut dev, &mut alloc, ROOT_INODE, &name, InodeType::File,
        ).unwrap();
        let data = vec![i as u8; BLOCK_SIZE * 2];
        vol.write_at(&mut dev, &mut alloc, inode.id, 0, &data).unwrap();
    }

    let sb = make_sb(500, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "FS with files should be clean:\n{}", report);
    assert!(report.inodes_checked >= 11, "root + 10 files");
    assert!(report.data_blocks_counted >= 20, "10 files × 2 blocks each");
}

#[test]
fn detects_orphaned_block() {
    let (_dir, mut dev, mut alloc) = setup(200);
    reserve_meta(&mut alloc);

    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Allocate a block but don't attach it to any inode
    let _orphan = alloc.alloc().unwrap();

    let sb = make_sb(200, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "should detect orphan");
    assert!(report.bitmap_errors >= 1, "orphan = bitmap error");
}

#[test]
fn detects_refcount_mismatch() {
    let (_dir, mut dev, mut alloc) = setup(300);
    reserve_meta(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let inode = vol.create_entry(
        &mut dev, &mut alloc, ROOT_INODE, "data.bin", InodeType::File,
    ).unwrap();
    let data = vec![0xABu8; BLOCK_SIZE];
    vol.write_at(&mut dev, &mut alloc, inode.id, 0, &data).unwrap();

    // Get the data block address and corrupt its refcount
    let inode_obj = vol.get_inode(&mut dev, inode.id).unwrap();
    let data_addr = inode_obj.extents[0].start;
    // Artificially bump refcount (simulates lost clone decrement)
    alloc.ref_block(data_addr).unwrap();

    let sb = make_sb(300, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "should detect refcount mismatch");
    assert!(report.refcount_mismatches >= 1);
}

#[test]
fn clean_after_file_delete() {
    let (_dir, mut dev, mut alloc) = setup(300);
    reserve_meta(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let inode = vol.create_entry(
        &mut dev, &mut alloc, ROOT_INODE, "temp.bin", InodeType::File,
    ).unwrap();
    vol.write_at(&mut dev, &mut alloc, inode.id, 0, &vec![0u8; BLOCK_SIZE * 4]).unwrap();

    // Delete the file — must release data blocks + remove dir entry + delete inode
    vol.remove_dir_entry(&mut dev, &mut alloc, ROOT_INODE, "temp.bin").unwrap();
    let deleted_inode = vol.delete_inode(&mut dev, &mut alloc, inode.id).unwrap();
    // Free data blocks (delete_inode does NOT free them — caller must)
    for ext in &deleted_inode.extents {
        for b in 0..ext.count {
            alloc.unref_block(ext.start + b).unwrap();
        }
    }

    let sb = make_sb(300, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "FS after delete should be clean:\n{}", report);
}

#[test]
fn clean_with_nested_directories() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let subdir = vol.create_entry(
        &mut dev, &mut alloc, ROOT_INODE, "subdir", InodeType::Directory,
    ).unwrap();
    for i in 0..5 {
        let name = format!("nested_{}.txt", i);
        let f = vol.create_entry(
            &mut dev, &mut alloc, subdir.id, &name, InodeType::File,
        ).unwrap();
        vol.write_at(&mut dev, &mut alloc, f.id, 0, &vec![i as u8; 100]).unwrap();
    }

    let sb = make_sb(500, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "nested dirs should be clean:\n{}", report);
}

#[test]
fn fsck_clean_with_snapshots() {
    use crate::snapshot::{SnapshotCatalog, SnapshotRecord};

    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    // Create a non-omap volume with files (known to be clean with fsck)
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let inode = vol.create_entry(
        &mut dev, &mut alloc, ROOT_INODE, "data.txt", InodeType::File,
    ).unwrap();
    vol.write_at(&mut dev, &mut alloc, inode.id, 0, &vec![0x42u8; 4096]).unwrap();

    let mut sb = make_sb(500, vol.inode_tree_root());

    // Verify clean without snapshot
    let pre = fsck(&mut dev, &alloc, &sb);
    assert!(pre.is_clean(), "pre-snapshot should be clean:\n{}", pre);

    // Create a snapshot catalog with a record pointing at the volume root.
    // The snapshot record points to the same physical B-tree root as live volume
    // (simulating a snapshot taken at this point in time, without omap indirection).
    let mut catalog = SnapshotCatalog::new();
    let rec = SnapshotRecord {
        name: "v1".to_string(),
        created: 1_700_000_000_000_000_000,
        omap_root: 0,  // no omap — fsck skips omap walk for omap_root==0
        volume_root: vol.inode_tree_root(),
        next_oid: 0,
        next_inode_id: 2,
        used_blocks: 2,
        volume_id: 1,
        locked: 0,
    };
    let mut container_omap = ObjectMap::new(OID_FIRST);
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec).unwrap();
    sb.snapshot_catalog_root = catalog.root();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    alloc.flush(&mut dev).unwrap();

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "FS with snapshot should be clean:\n{}", report);
    // Should report 1 snapshot in catalog (Info-level finding)
    assert!(report.count(Severity::Info) >= 1, "should report snapshot info");
}

/// Regression test: omap-aware CoW operations must not leak stale B-tree node blocks.
///
/// Creates an omap-aware volume and performs heavy insert/update/delete churn
/// to force B-tree node rewrites. After flushing the omap (which frees stale
/// blocks), fsck must report zero bitmap orphans.
///
/// This directly tests the fix for the "24 bitmap orphans" bug where
/// write_node_omap / always_cow rewrites allocated new blocks but never
/// freed the old ones.
#[test]
fn fsck_clean_after_omap_cow_churn() {
    let (_dir, mut dev, mut alloc) = setup(2000);
    reserve_meta(&mut alloc);

    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "churn_test", 0, 0,
    ).unwrap();

    // Phase 1: Heavy inserts — force B-tree splits and CoW rewrites
    let mut file_ids: Vec<(String, u64)> = Vec::new();
    for i in 0..30u64 {
        let name = format!("file_{:03}.txt", i);
        let inode = vol.create_inode_with_omap(
            &mut dev, &mut alloc, &mut omap, InodeType::File,
        ).unwrap();
        vol.add_dir_entry_with_omap(
            &mut dev, &mut alloc, &mut omap, ROOT_INODE,
            &name, inode.id, InodeType::File,
        ).unwrap();
        // Write data to each file (forces inode update via omap)
        let data = vec![i as u8; 100];
        vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, inode.id, 0, &data).unwrap();
        file_ids.push((name, inode.id));
    }

    // Phase 2: Updates — rewrite existing inodes (more CoW churn)
    for i in 0..15 {
        let inode_id = file_ids[i].1;
        let data = vec![(i as u8).wrapping_add(100); 200];
        vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, inode_id, 0, &data).unwrap();
    }

    // Phase 3: Deletes — remove some entries (CoW on delete path)
    for i in 20..30 {
        let (ref name, inode_id) = file_ids[i];
        vol.remove_dir_entry_with_omap(
            &mut dev, &mut alloc, &mut omap, ROOT_INODE, name,
        ).unwrap();
        let deleted = vol.delete_inode_with_omap(
            &mut dev, &mut alloc, &mut omap, inode_id,
        ).unwrap();
        // Free data blocks
        for ext in &deleted.extents {
            for b in 0..ext.count {
                alloc.unref_block(ext.start + b).unwrap();
            }
        }
    }

    // Flush omap — this frees all stale blocks from CoW rewrites
    omap.flush(&mut dev, &mut alloc).unwrap();

    // Build superblock reflecting current state
    let mut sb = make_sb(2000, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();

    alloc.flush(&mut dev).unwrap();

    // fsck must be CLEAN — no bitmap orphans from stale CoW blocks
    let report = fsck(&mut dev, &alloc, &sb);
    eprintln!("{}", report);
    assert_eq!(report.bitmap_errors, 0,
        "omap CoW churn must not leave bitmap orphans:\n{}", report);
    assert_eq!(report.refcount_mismatches, 0,
        "omap CoW churn must not cause refcount mismatches:\n{}", report);
    assert!(report.is_clean(),
        "omap-aware FS after heavy CoW churn must be clean:\n{}", report);
}

// ── Integration: fsck clean after all major ops ─────────────────

#[test]
fn fsck_clean_after_all_ops() {
    let (_dir, mut dev, mut alloc) = setup(800);
    reserve_meta(&mut alloc);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create files.
    let f1 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let f1_id = f1.id;
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f1_id, &vec![0xAAu8; BLOCK_SIZE * 3]).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "data.bin", f1_id, InodeType::File).unwrap();

    // Clone file.
    let cloned = crate::clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, f1_id).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "data_clone.bin", cloned.id, InodeType::File).unwrap();

    // Delete original — re-read inode to get current extents.
    let f1_current = vol.get_inode_with_omap(&mut dev, &omap, f1_id).unwrap();
    crate::clone::release_file_blocks(&mut alloc, &mut vol, &f1_current).unwrap();
    vol.delete_inode_with_omap(&mut dev, &mut alloc, &mut omap, f1_id).unwrap();
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "data.bin").unwrap();

    // Flush.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(800, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "fsck not clean after create + clone + delete:\n{}", report);
}

// ── Integration: refcount B-tree consistency check ──────────────

#[test]
fn fsck_refcount_btree_consistency() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create file and clone it twice → data blocks at rc=3.
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &vec![0xCCu8; BLOCK_SIZE * 2]).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "orig.dat", f.id, InodeType::File).unwrap();

    let c1 = crate::clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, f.id).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "c1.dat", c1.id, InodeType::File).unwrap();

    let c2 = crate::clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, f.id).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "c2.dat", c2.id, InodeType::File).unwrap();

    // Verify in-memory refcounts: 2 data blocks each referenced 3 times.
    let source = vol.get_inode_with_omap(&mut dev, &omap, f.id).unwrap();
    for ext in &source.extents {
        for i in 0..ext.count {
            assert_eq!(alloc.refcount(ext.start + i).unwrap(), 3,
                "data block {} should have rc=3", ext.start + i);
        }
    }

    // Flush and verify fsck.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(500, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.refcount_mismatches, 0,
        "refcount mismatches with cloned data at rc=3:\n{}", report);
    assert!(report.is_clean(),
        "fsck not clean with multi-cloned file:\n{}", report);
}

// ── Integration: large volume with few shared blocks ────────────

#[test]
fn large_volume_few_shared() {
    let (_dir, mut dev, mut alloc) = setup(600);
    reserve_meta(&mut alloc);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create 5 small files.
    for i in 0..5u64 {
        let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &vec![i as u8; BLOCK_SIZE]).unwrap();
        vol.add_dir_entry_with_omap(
            &mut dev, &mut alloc, &mut omap, ROOT_INODE,
            &format!("f{}.dat", i), f.id, InodeType::File,
        ).unwrap();
    }

    // Clone only 2 of the 5 files.
    let entries = vol.list_dir_entries_with_omap(&mut dev, &omap, ROOT_INODE).unwrap();
    for entry in entries.iter().take(2) {
        let c = crate::clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, entry.inode_id).unwrap();
        vol.add_dir_entry_with_omap(
            &mut dev, &mut alloc, &mut omap, ROOT_INODE,
            &format!("{}_clone", entry.name), c.id, InodeType::File,
        ).unwrap();
    }

    // Flush and check.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(600, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.bitmap_errors, 0, "bitmap errors:\n{}", report);
    assert_eq!(report.refcount_mismatches, 0, "refcount mismatches:\n{}", report);
    assert!(report.is_clean(), "not clean:\n{}", report);
}

// ── Phase 1 Sprint 6: fsck metadata awareness after snapshots ───

#[test]
fn fsck_metadata_refcounts_after_snapshot() {
    use crate::snapshot::{SnapshotCatalog, snapshot_create};

    let (_dir, mut dev, mut alloc) = setup(1000);
    reserve_meta(&mut alloc);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a file with data.
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &vec![0xBBu8; BLOCK_SIZE * 2]).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "snap_test.bin", f.id, InodeType::File).unwrap();

    // Flush omap before snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    // Build superblock for snapshot_create.
    let mut sb = make_sb(1000, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // Take snapshot — this calls ref_all_blocks on all data + metadata.
    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let _rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "s1", 1).unwrap();

    // Flush after snapshot (persist refcount increments).
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    sb.snapshot_catalog_root = catalog.root();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    // fsck must be CLEAN — no false-positive warnings about metadata blocks.
    let report = fsck(&mut dev, &alloc, &sb);
    eprintln!("{}", report);
    assert_eq!(report.refcount_mismatches, 0,
        "metadata blocks after snapshot should have correct computed_refs:\n{}", report);
    assert_eq!(report.bitmap_errors, 0, "no bitmap errors:\n{}", report);
    // Also check for warnings — the old bug showed as "on-disk rc=2 but no data extent references it".
    let metadata_warnings = report.findings.iter()
        .filter(|f| f.severity == Severity::Warning && f.message.contains("no data extent"))
        .count();
    assert_eq!(metadata_warnings, 0,
        "no metadata warning false-positives after snapshot:\n{}", report);
    assert!(report.is_clean(), "should be clean after snapshot:\n{}", report);
}

#[test]
fn fsck_metadata_refcounts_two_snapshots() {
    use crate::snapshot::{SnapshotCatalog, snapshot_create};

    let (_dir, mut dev, mut alloc) = setup(1500);
    reserve_meta(&mut alloc);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create initial file.
    let f1 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f1.id, &vec![0x11u8; BLOCK_SIZE]).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "a.txt", f1.id, InodeType::File).unwrap();

    // Snapshot 1.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(1500, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let _rec1 = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap1", 1).unwrap();
    alloc.flush(&mut dev).unwrap();

    // Modify live volume: add another file.
    let f2 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f2.id, &vec![0x22u8; BLOCK_SIZE]).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "b.txt", f2.id, InodeType::File).unwrap();

    // Snapshot 2.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.volume_root = vol.inode_tree_root();

    let _rec2 = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap2", 1).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    sb.snapshot_catalog_root = catalog.root();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    let report = fsck(&mut dev, &alloc, &sb);
    eprintln!("{}", report);
    assert_eq!(report.refcount_mismatches, 0,
        "two snapshots should not cause refcount mismatches:\n{}", report);
    assert_eq!(report.bitmap_errors, 0, "no bitmap errors:\n{}", report);
    let metadata_warnings = report.findings.iter()
        .filter(|f| f.severity == Severity::Warning && f.message.contains("no data extent"))
        .count();
    assert_eq!(metadata_warnings, 0,
        "no metadata warning false-positives:\n{}", report);
    assert!(report.is_clean(), "should be clean after two snapshots:\n{}", report);
}

#[test]
fn fsck_clean_after_snapshot_and_clone() {
    use crate::snapshot::{SnapshotCatalog, snapshot_create};

    let (_dir, mut dev, mut alloc) = setup(1000);
    reserve_meta(&mut alloc);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create file.
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &vec![0xDDu8; BLOCK_SIZE * 3]).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "original.dat", f.id, InodeType::File).unwrap();

    // Clone file.
    let cloned = crate::clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, f.id).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "cloned.dat", cloned.id, InodeType::File).unwrap();

    // Take snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(1000, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let _rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "with_clone", 1).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    sb.snapshot_catalog_root = catalog.root();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    let report = fsck(&mut dev, &alloc, &sb);
    eprintln!("{}", report);
    assert_eq!(report.refcount_mismatches, 0,
        "snapshot + clone should not cause refcount mismatches:\n{}", report);
    assert_eq!(report.bitmap_errors, 0, "no bitmap errors:\n{}", report);
    assert!(report.is_clean(), "should be clean after snapshot + clone:\n{}", report);
}

// ── CIB verification tests ──────────────────────────────────────────

/// Helper: create a filesystem with real CIB blocks for CIB-aware tests.
fn setup_with_cib(total_blocks: u64) -> (TempDir, BlockDevice, Allocator, Superblock) {
    use crate::bitmap::bitmap_blocks_needed;
    use crate::allocator::refcount_blocks_needed;
    use crate::spaceherd::cib_blocks_needed;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cib_fsck_test.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();

    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(total_blocks);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(total_blocks);
    let refcount_start = cib_start + cib_blocks;
    let refcount_blocks = refcount_blocks_needed(total_blocks);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, total_blocks, cib_start);
    // Reserve metadata blocks.
    for _ in 0..metadata_blocks {
        alloc.alloc().unwrap();
    }

    let mut sb = Superblock::new(
        total_blocks, bitmap_start, bitmap_blocks, refcount_start, refcount_blocks,
    );
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;

    (dir, dev, alloc, sb)
}

#[test]
fn fsck_cib_verification_clean() {
    let (_dir, mut dev, mut alloc, mut sb) = setup_with_cib(500);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a file with data.
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &vec![0xAAu8; BLOCK_SIZE]).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "data.bin", f.id, InodeType::File).unwrap();

    // Flush everything including CIB.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.cib_errors, 0, "CIB should be clean:\n{}", report);
    assert!(report.is_clean(), "FS with CIB should be clean:\n{}", report);
}

#[test]
fn fsck_cib_verification_detects_mismatch() {
    use crate::spaceherd::SpaceHerd;

    let (_dir, mut dev, mut alloc, mut sb) = setup_with_cib(500);
    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Flush allocator to persist bitmap and CIB.
    alloc.flush(&mut dev).unwrap();

    sb.volume_root = vol.inode_tree_root();

    // Corrupt the CIB: read CIB block, change a free_count value, rewrite with valid checksum.
    let mut sm = SpaceHerd::load(&mut dev, sb.cib_start, sb.block_count).unwrap();
    // Tamper: artificially set chunk 0's free_count to an incorrect value.
    // We know chunk 0 has some used blocks (metadata), so setting free_count=0 is wrong.
    sm.update_free_count(0, -(sm.chunk(0).free_count as i64)); // set to 0
    sm.flush(&mut dev).unwrap(); // re-persist with valid checksum but wrong data

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.cib_errors >= 1, "should detect CIB free_count mismatch:\n{}", report);
    assert!(!report.is_clean(), "should not be clean with corrupt CIB:\n{}", report);
}

// ── ScrubState tests ─────────────────────────────────────────────────

#[test]
fn scrub_state_serialize_roundtrip() {
    let state = ScrubState {
        last_inode_id: 42,
        inodes_verified: 100,
        blocks_scanned: 5000,
        blocks_verified: 250,
        checksum_errors: 3,
        affected_inodes: 2,
        complete: false,
        started_ns: 1_700_000_000_000_000_000,
        last_checkpoint_ns: 1_700_000_001_000_000_000,
        last_volume_id: 7,
    };
    let bytes = state.to_bytes();
    assert_eq!(bytes.len(), SCRUB_STATE_SIZE);
    let decoded = ScrubState::from_bytes(&bytes).unwrap();
    assert_eq!(decoded, state);
}

#[test]
fn scrub_state_complete_flag() {
    let mut state = ScrubState::default();
    assert!(!state.complete);

    state.complete = true;
    let bytes = state.to_bytes();
    let decoded = ScrubState::from_bytes(&bytes).unwrap();
    assert!(decoded.complete);
}

#[test]
fn scrub_state_save_load() {
    let dir = TempDir::new().unwrap();
    let sidecar = dir.path().join("test.img.scrub");

    let state = ScrubState {
        last_inode_id: 99,
        inodes_verified: 50,
        blocks_scanned: 2000,
        blocks_verified: 100,
        checksum_errors: 1,
        affected_inodes: 1,
        complete: false,
        started_ns: 123456789,
        last_checkpoint_ns: 123456790,
        last_volume_id: 3,
    };
    state.save(&sidecar).unwrap();

    let loaded = ScrubState::load(&sidecar).unwrap().unwrap();
    assert_eq!(loaded, state);
}

#[test]
fn scrub_state_load_missing() {
    let dir = TempDir::new().unwrap();
    let sidecar = dir.path().join("nonexistent.scrub");
    let result = ScrubState::load(&sidecar).unwrap();
    assert!(result.is_none());
}

#[test]
fn scrub_resumable_fresh() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create a file. Scrub walks every inode and reads each data block —
    // there is no per-block checksum to compare, so "verified" now means
    // "read back without an I/O error".
    let f = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "data.bin", InodeType::File).unwrap();
    vol.write_at(&mut dev, &mut alloc, f.id, 0, &vec![0xAA; BLOCK_SIZE]).unwrap();

    let mut sb = make_sb(500, vol.inode_tree_root());
    sb.sampling_factor = 0; // disabled

    let report = scrub_resumable(&mut dev, &sb, false, None, None);
    assert!(report.is_clean());
    assert_eq!(report.blocks_scanned, 1); // 1 data block
    assert_eq!(report.blocks_verified, 1); // readable
}

#[test]
fn scrub_resume_skips_verified_inodes() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create 3 files with data.
    let mut ids = Vec::new();
    for i in 0..3u8 {
        let f = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE,
            &format!("f{}.bin", i), InodeType::File).unwrap();
        vol.write_at(&mut dev, &mut alloc, f.id, 0, &vec![i; BLOCK_SIZE]).unwrap();
        ids.push(f.id);
    }

    let mut sb = make_sb(500, vol.inode_tree_root());
    sb.sampling_factor = 0; // disabled

    // Full scrub first.
    let full = scrub_resumable(&mut dev, &sb, false, None, None);
    assert_eq!(full.blocks_scanned, 3);

    // Resume from after the second file: should skip inodes with id <= ids[1].
    let state = ScrubState {
        last_inode_id: ids[1],
        blocks_scanned: 2,
        blocks_verified: 0,
        ..Default::default()
    };
    let resumed = scrub_resumable(&mut dev, &sb, false, Some(state), None);
    // Should have scanned 2 (prior) + 1 (remaining) = 3 total.
    assert_eq!(resumed.blocks_scanned, 3);
}

#[test]
fn scrub_resumable_with_sidecar() {
    let dir = TempDir::new().unwrap();
    let sidecar = dir.path().join("test.img.scrub");

    let (_dir2, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let mut sb = make_sb(500, vol.inode_tree_root());
    sb.sampling_factor = 0;

    let report = scrub_resumable(&mut dev, &sb, false, None, Some(&sidecar));
    assert!(report.is_clean());

    // Sidecar should have been saved.
    let state = ScrubState::load(&sidecar).unwrap().unwrap();
    assert!(state.complete);
}

#[test]
fn scrub_online_concurrent_open() {
    // Two BlockDevice instances on the same file (simulating online scrub).
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("online.img");
    let blocks = 200u64;

    let mut dev1 = BlockDevice::create(&path, blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }

    let vol = Volume::format(&mut dev1, &mut alloc, 1, "test", 0, 0).unwrap();
    alloc.flush(&mut dev1).unwrap();
    dev1.sync().unwrap();

    let sb = make_sb(blocks, vol.inode_tree_root());

    // Open a second BlockDevice on the same backing file.
    let mut dev2 = BlockDevice::open(&path).unwrap();

    // Scrub on dev2 while dev1 still has the file open.
    let report = scrub_resumable(&mut dev2, &sb, false, None, None);
    assert!(report.is_clean());
}

// ── Escalation integration tests ─────────────────────────────────────

#[test]
fn escalation_scrub_clean_resets() {
    use crate::integrity::{IntegrityState, IntegrityLevel};

    let state = IntegrityState::new(64);
    // Simulate anomalies → escalated.
    state.report_anomaly();
    state.report_anomaly();
    state.report_anomaly();
    assert_eq!(state.level(), IntegrityLevel::Full);

    // Clean scrub → reset.
    state.scrub_completed_clean();
    assert_eq!(state.level(), IntegrityLevel::Normal);
    assert_eq!(state.anomaly_count(), 0);
    assert_eq!(state.effective_sampling_factor(), 64);
}

#[test]
fn escalation_scrub_errors_escalates() {
    use crate::integrity::{IntegrityState, IntegrityLevel};

    let state = IntegrityState::new(64);
    assert_eq!(state.level(), IntegrityLevel::Normal);

    // Scrub found errors → ScrubRecommended.
    state.scrub_found_errors(5);
    assert_eq!(state.level(), IntegrityLevel::ScrubRecommended);
    assert_eq!(state.effective_sampling_factor(), 1);
}

// ── Multi-volume fsck tests (B8) ─────────────────────────────────────

/// Helper: build a multi-volume superblock with VolumeCatalog containing two volumes.
/// Returns (dev, alloc, sb, vol1, vol2) where vol1/vol2 are the Volume handles.
fn setup_multi_volume(total_blocks: u64) -> (
    TempDir, BlockDevice, Allocator, Superblock,
    Volume, Volume,
) {
    use crate::volume::{VolumeCatalog, VolumeRecord};

    let (dir, mut dev, mut alloc) = setup(total_blocks);
    reserve_meta(&mut alloc);

    // Volume 1: "root"
    let mut omap1 = ObjectMap::new(OID_FIRST);
    let vol1 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap1, 1, "root", 0, 0).unwrap();
    omap1.flush(&mut dev, &mut alloc).unwrap();

    let rec1 = VolumeRecord {
        volume_id: 1,
        name: "root".to_string(),
        inode_tree_root: vol1.inode_tree_root(),
        next_inode_id: vol1.record.next_inode_id,
        quota_blocks: 0,
        reserve_blocks: 0,
        used_blocks: vol1.used_blocks(),
        created: 0,
        modified: 0,
        omap_root: omap1.root(),
        next_oid: omap1.next_oid(),
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };

    // Volume 2: "data"
    let mut omap2 = ObjectMap::new(OID_FIRST);
    let vol2 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap2, 2, "data", 0, 0).unwrap();
    omap2.flush(&mut dev, &mut alloc).unwrap();

    let rec2 = VolumeRecord {
        volume_id: 2,
        name: "data".to_string(),
        inode_tree_root: vol2.inode_tree_root(),
        next_inode_id: vol2.record.next_inode_id,
        quota_blocks: 0,
        reserve_blocks: 0,
        used_blocks: vol2.used_blocks(),
        created: 0,
        modified: 0,
        omap_root: omap2.root(),
        next_oid: omap2.next_oid(),
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };

    let mut container_omap = ObjectMap::new(OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec1).unwrap();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec2).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();

    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(
        total_blocks, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_root = vol1.inode_tree_root();
    sb.omap_root = omap1.root();
    sb.next_oid = omap1.next_oid();
    sb.next_inode_id = vol1.record.next_inode_id;
    sb.used_blocks = vol1.used_blocks();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    (dir, dev, alloc, sb, vol1, vol2)
}

#[test]
fn fsck_multi_volume_clean() {
    let (_dir, mut dev, alloc, sb, _vol1, _vol2) = setup_multi_volume(500);

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "multi-volume FS should be clean:\n{}", report);
    assert_eq!(report.volume_count, 2, "should find 2 volumes");
    assert_eq!(report.volumes_checked, 2, "should check both volumes");
}

#[test]
fn fsck_multi_volume_all_volumes_walked() {
    use crate::volume::{VolumeCatalog, VolumeRecord};

    let (_dir, mut dev, mut alloc) = setup(600);
    reserve_meta(&mut alloc);

    // Volume 1 with files
    let mut omap1 = ObjectMap::new(OID_FIRST);
    let mut vol1 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap1, 1, "root", 0, 0).unwrap();
    let f1 = vol1.create_inode_with_omap(&mut dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap1, ROOT_INODE, "a.txt", f1.id, InodeType::File).unwrap();
    vol1.write_at_with_omap(&mut dev, &mut alloc, &mut omap1, f1.id, 0, &vec![0xAA; 100]).unwrap();
    omap1.flush(&mut dev, &mut alloc).unwrap();

    let rec1 = VolumeRecord {
        volume_id: 1, name: "root".to_string(),
        inode_tree_root: vol1.inode_tree_root(), next_inode_id: vol1.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol1.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap1.root(), next_oid: omap1.next_oid(),
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };

    // Volume 2 with files
    let mut omap2 = ObjectMap::new(OID_FIRST);
    let mut vol2 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap2, 2, "data", 0, 0).unwrap();
    let f2 = vol2.create_inode_with_omap(&mut dev, &mut alloc, &mut omap2, InodeType::File).unwrap();
    vol2.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap2, ROOT_INODE, "b.txt", f2.id, InodeType::File).unwrap();
    vol2.write_at_with_omap(&mut dev, &mut alloc, &mut omap2, f2.id, 0, &vec![0xBB; 100]).unwrap();
    omap2.flush(&mut dev, &mut alloc).unwrap();

    let rec2 = VolumeRecord {
        volume_id: 2, name: "data".to_string(),
        inode_tree_root: vol2.inode_tree_root(), next_inode_id: vol2.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol2.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap2.root(), next_oid: omap2.next_oid(),
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };

    let mut container_omap = ObjectMap::new(OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec1).unwrap();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec2).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(600, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_root = vol1.inode_tree_root();
    sb.omap_root = omap1.root();
    sb.next_oid = omap1.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "multi-vol with files should be clean:\n{}", report);
    // Root inode in each vol + 1 file in each = 4 inodes total
    assert!(report.inodes_checked >= 4,
        "should check inodes from both volumes, got {}", report.inodes_checked);
    // Each file has 1 data block
    assert!(report.data_blocks_counted >= 2,
        "should count data blocks from both volumes, got {}", report.data_blocks_counted);
}

#[test]
fn fsck_catalog_nodes_in_reachable_set() {
    // If catalog B-tree nodes are NOT in reachable set, they'd appear as orphaned blocks.
    let (_dir, mut dev, alloc, sb, _vol1, _vol2) = setup_multi_volume(500);

    let report = fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.bitmap_errors, 0,
        "catalog nodes must be reachable — no orphans:\n{}", report);
    assert!(report.is_clean(), "should be clean:\n{}", report);
}

#[test]
fn recover_orphans_multi_volume() {
    use crate::checkpoint::recover_orphans;
    use crate::volume::{VolumeCatalog, VolumeRecord};

    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    // Volume 1
    let mut omap1 = ObjectMap::new(OID_FIRST);
    let mut vol1 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap1, 1, "root", 0, 0).unwrap();
    let f = vol1.create_inode_with_omap(&mut dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap1, ROOT_INODE, "data.bin", f.id, InodeType::File).unwrap();
    vol1.write_at_with_omap(&mut dev, &mut alloc, &mut omap1, f.id, 0, &vec![0xCC; BLOCK_SIZE]).unwrap();
    omap1.flush(&mut dev, &mut alloc).unwrap();

    let rec1 = VolumeRecord {
        volume_id: 1, name: "root".to_string(),
        inode_tree_root: vol1.inode_tree_root(), next_inode_id: vol1.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol1.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap1.root(), next_oid: omap1.next_oid(),
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };

    let mut container_omap = ObjectMap::new(OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec1).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();

    // Allocate an orphan block
    let orphan_addr = alloc.alloc().unwrap();
    let free_before = alloc.free_count();

    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(500, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_root = vol1.inode_tree_root();
    sb.omap_root = omap1.root();
    sb.next_oid = omap1.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = recover_orphans(&mut dev, &mut alloc, &sb).unwrap();
    assert_eq!(report.blocks_reclaimed, 1, "should reclaim exactly the orphan");
    assert!(!alloc.is_used(orphan_addr).unwrap(), "orphan should be freed");
    assert_eq!(alloc.free_count(), free_before + 1);
}

#[test]
fn fsck_multi_volume_detects_orphan() {
    // In multi-volume mode, an unreachable allocated block should be detected.
    use crate::volume::{VolumeCatalog, VolumeRecord};

    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    let mut omap1 = ObjectMap::new(OID_FIRST);
    let vol1 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap1, 1, "root", 0, 0).unwrap();
    omap1.flush(&mut dev, &mut alloc).unwrap();

    let rec1 = VolumeRecord {
        volume_id: 1, name: "root".to_string(),
        inode_tree_root: vol1.inode_tree_root(), next_inode_id: vol1.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol1.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap1.root(), next_oid: omap1.next_oid(),
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };

    let mut container_omap = ObjectMap::new(OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec1).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();

    // Allocate an orphan block
    let _orphan = alloc.alloc().unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(500, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_root = vol1.inode_tree_root();
    sb.omap_root = omap1.root();
    sb.next_oid = omap1.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "should detect orphan in multi-volume mode");
    assert!(report.bitmap_errors >= 1, "orphan = bitmap error");
}

#[test]
fn fsck_snapshot_invalid_volume_id_warns() {
    use crate::snapshot::{SnapshotCatalog, snapshot_create};
    use crate::volume::{VolumeCatalog, VolumeRecord};

    let (_dir, mut dev, mut alloc) = setup(1000);
    reserve_meta(&mut alloc);
    let mut omap = ObjectMap::new(OID_FIRST);
    let vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();

    // Set up volume catalog with only volume_id=1.
    let rec1 = VolumeRecord {
        volume_id: 1, name: "root".to_string(),
        inode_tree_root: vol.inode_tree_root(), next_inode_id: vol.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap.root(), next_oid: omap.next_oid(),
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let mut vol_catalog = VolumeCatalog::new();
    vol_catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec1).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();

    // Build superblock.
    let mut sb = make_sb(1000, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.volume_catalog_root = vol_catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    // Create snapshot with volume_id=99 (nonexistent volume).
    let mut snap_catalog = SnapshotCatalog::new();
    let _rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut snap_catalog, &mut container_omap, "bad_snap", 99).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    sb.snapshot_catalog_root = snap_catalog.root();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    let report = fsck(&mut dev, &alloc, &sb);
    // Should warn about snapshot referencing nonexistent volume.
    let vol_warnings = report.findings.iter()
        .filter(|f| f.message.contains("volume_id 99") && f.message.contains("does not match"))
        .count();
    assert_eq!(vol_warnings, 1,
        "should warn about invalid snapshot volume_id:\n{}", report);
}

#[test]
fn fsck_snapshot_valid_volume_id_clean() {
    use crate::snapshot::{SnapshotCatalog, snapshot_create};
    use crate::volume::{VolumeCatalog, VolumeRecord};

    let (_dir, mut dev, mut alloc) = setup(1000);
    reserve_meta(&mut alloc);
    let mut omap = ObjectMap::new(OID_FIRST);
    let vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();

    let rec1 = VolumeRecord {
        volume_id: 1, name: "root".to_string(),
        inode_tree_root: vol.inode_tree_root(), next_inode_id: vol.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap.root(), next_oid: omap.next_oid(),
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let mut vol_catalog = VolumeCatalog::new();
    vol_catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec1).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();

    let mut sb = make_sb(1000, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.volume_catalog_root = vol_catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    // Create snapshot with volume_id=1 (valid).
    let mut snap_catalog = SnapshotCatalog::new();
    snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut snap_catalog, &mut container_omap, "good_snap", 1).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    sb.snapshot_catalog_root = snap_catalog.root();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    let report = fsck(&mut dev, &alloc, &sb);
    let vol_warnings = report.findings.iter()
        .filter(|f| f.message.contains("does not match any known volume"))
        .count();
    assert_eq!(vol_warnings, 0,
        "no volume_id warnings for valid snapshot:\n{}", report);
    assert!(report.is_clean(), "should be clean:\n{}", report);
}

// ── Compressed file fsck tests (Sprint 10 B6) ──────────────────────

/// Helper: create a compressed file in a volume and return its inode ID.
fn setup_compressed_file_fsck(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    data: &[u8],
) -> u64 {
    let inode = vol.create_inode(dev, alloc, InodeType::File).unwrap();
    let id = inode.id;
    let mut inode = vol.get_inode(dev, id).unwrap();

    let chunk_size = COMPRESSION_CHUNK_SIZE;
    let chunk_count = if data.is_empty() { 0 } else {
        ((data.len() + chunk_size - 1) / chunk_size) as u32
    };

    let mut chunks = Vec::new();
    let mut extents = Vec::new();

    for ci in 0..chunk_count as usize {
        let start = ci * chunk_size;
        let end = std::cmp::min(start + chunk_size, data.len());
        let chunk_data = &data[start..end];
        let crc = crate::checksum::crc32c(chunk_data);

        let (stored_data, compressed_size) = match compress_chunk(chunk_data, DEFAULT_ZSTD_LEVEL) {
            Some(compressed) => (compressed.clone(), compressed.len() as u32),
            None => (chunk_data.to_vec(), chunk_data.len() as u32),
        };

        let num_blocks = blocks_needed(compressed_size as u64);
        let mut block_addrs = Vec::new();
        for _ in 0..num_blocks {
            block_addrs.push(alloc.alloc().unwrap());
        }
        let first_block = block_addrs[0];

        for (b, &addr) in block_addrs.iter().enumerate() {
            let mut block = [0u8; BLOCK_SIZE];
            let bstart = b * BLOCK_SIZE;
            let bend = std::cmp::min(bstart + BLOCK_SIZE, stored_data.len());
            if bstart < stored_data.len() {
                block[..bend - bstart].copy_from_slice(&stored_data[bstart..bend]);
            }
            dev.write_block(addr, &block).unwrap();
        }

        chunks.push(ChunkEntry {
            physical_start: first_block,
            compressed_size,
            uncompressed_crc32c: crc,
        });
        extents.push(Extent { start: first_block, count: num_blocks });
    }

    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: data.len() as u64,
            chunk_count,
        },
        chunks,
    };
    let table_bytes = block_table_to_bytes(&table);

    inode.set_compressed(true);
    inode.size = data.len() as u64;
    inode.extents = extents;
    vol.update_inode(dev, alloc, &inode).unwrap();
    vol.set_xattr(dev, alloc, id, COMPRESSION_XATTR_NAME, &table_bytes, 0).unwrap();

    id
}

#[test]
fn fsck_compressed_file_clean() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create a compressed file
    let data = vec![0xAAu8; 50000]; // ~50KB, compressible
    let _inode_id = setup_compressed_file_fsck(&dev, &mut alloc, &mut vol, &data);

    let sb = make_sb(500, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "compressed file should pass fsck: {:?}", report.findings);
}

#[test]
fn fsck_compressed_missing_xattr_error() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create file, set compressed flag but NO xattr
    let inode = vol.create_inode(&dev, &mut alloc, InodeType::File).unwrap();
    let id = inode.id;
    let mut inode = vol.get_inode(&dev, id).unwrap();
    inode.set_compressed(true);
    inode.size = 1000;
    vol.update_inode(&dev, &mut alloc, &inode).unwrap();

    let sb = make_sb(500, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "missing xattr on compressed file should fail fsck");
    let has_compress_error = report.findings.iter().any(|f|
        f.category == "compress" && f.severity == Severity::Error
    );
    assert!(has_compress_error, "should have compress error finding");
}

#[test]
fn fsck_compressed_bad_block_table() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create file with compressed flag and garbage xattr
    let inode = vol.create_inode(&dev, &mut alloc, InodeType::File).unwrap();
    let id = inode.id;
    let mut inode = vol.get_inode(&dev, id).unwrap();
    inode.set_compressed(true);
    inode.size = 1000;
    vol.update_inode(&dev, &mut alloc, &inode).unwrap();
    // Set garbage xattr
    vol.set_xattr(&dev, &mut alloc, id, COMPRESSION_XATTR_NAME, &[0xFF; 10], 0).unwrap();

    let sb = make_sb(500, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "bad block table should fail fsck");
}

#[test]
fn fsck_compressed_out_of_bounds_chunk() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create a compressed file
    let inode = vol.create_inode(&dev, &mut alloc, InodeType::File).unwrap();
    let id = inode.id;
    let mut inode = vol.get_inode(&dev, id).unwrap();
    inode.set_compressed(true);
    inode.size = 50000;

    // Build a block table with an out-of-bounds physical address
    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: 50000,
            chunk_count: 1,
        },
        chunks: vec![ChunkEntry {
            physical_start: 99999, // way out of bounds for 500-block device
            compressed_size: 4000,
            uncompressed_crc32c: 0,
        }],
    };
    let table_bytes = block_table_to_bytes(&table);

    // Set a single extent to something valid just so inode works
    let addr = alloc.alloc().unwrap();
    inode.extents.push(Extent { start: addr, count: 1 });
    vol.update_inode(&dev, &mut alloc, &inode).unwrap();
    vol.set_xattr(&dev, &mut alloc, id, COMPRESSION_XATTR_NAME, &table_bytes, 0).unwrap();

    let sb = make_sb(500, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "out-of-bounds chunk should fail fsck");
    let has_oob_error = report.findings.iter().any(|f|
        f.category == "compress" && f.message.contains("out of bounds")
    );
    assert!(has_oob_error, "should detect out-of-bounds chunk: {:?}", report.findings);
}

#[test]
fn fsck_compressed_refcount_correct() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xBBu8; 80000]; // ~80KB, 2 chunks
    let _inode_id = setup_compressed_file_fsck(&dev, &mut alloc, &mut vol, &data);

    let sb = make_sb(500, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "refcounts should match for compressed file: {:?}", report.findings);
    assert!(report.data_blocks_counted > 0, "should count data blocks");
}

#[test]
fn fsck_compressed_reports_ratio() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xCCu8; 50000];
    let _inode_id = setup_compressed_file_fsck(&dev, &mut alloc, &mut vol, &data);

    let sb = make_sb(500, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean());
    let has_ratio_info = report.findings.iter().any(|f|
        f.severity == Severity::Info && f.message.contains("ratio")
    );
    assert!(has_ratio_info, "should report compression ratio: {:?}", report.findings);
}

// ── B7: Scrub deep integrity for compressed files ────────────────────

#[test]
fn scrub_deep_compressed_clean() {
    // Full scrub on a compressed file should decompress chunks and verify CRC32C.
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xAAu8; 50000]; // compressible single chunk
    let _id = setup_compressed_file_fsck(&dev, &mut alloc, &mut vol, &data);

    let mut sb = make_sb(500, vol.inode_tree_root());
    sb.sampling_factor = 0; // disable layer-1 CRC32C to isolate layer-2 test

    let report = scrub_resumable(&mut dev, &sb, true, None, None);
    assert!(report.is_clean());
    assert!(report.compressed_chunks_verified >= 1,
        "should verify at least 1 compressed chunk, got {}", report.compressed_chunks_verified);
    assert_eq!(report.compressed_chunk_errors, 0);
}

#[test]
fn scrub_deep_compressed_detects_corrupt_chunk() {
    // Corrupt the compressed data on disk so decompression produces wrong CRC32C.
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xBBu8; 50000]; // compressible
    let id = setup_compressed_file_fsck(&dev, &mut alloc, &mut vol, &data);

    // Corrupt the stored uncompressed_crc32c in the xattr (modify the CRC field of chunk 0).
    let xattr_val = vol.get_xattr(&dev, id, COMPRESSION_XATTR_NAME).unwrap().unwrap();
    let mut corrupted = xattr_val.clone();
    // ChunkEntry[0] CRC32C is at offset HEADER_SIZE + 12..16 (bytes 26..30)
    let crc_offset = 14 + 12; // HEADER_SIZE=14, CRC field starts at offset 12 within ChunkEntry
    corrupted[crc_offset] ^= 0xFF; // flip bits
    vol.set_xattr(&dev, &mut alloc, id, COMPRESSION_XATTR_NAME, &corrupted, 0).unwrap();

    let mut sb = make_sb(500, vol.inode_tree_root());
    sb.sampling_factor = 0;

    let report = scrub_resumable(&mut dev, &sb, true, None, None);
    assert!(!report.is_clean(), "corrupted CRC should be detected");
    assert!(report.compressed_chunk_errors >= 1,
        "should have at least 1 chunk error, got {}", report.compressed_chunk_errors);
    assert!(report.affected_inodes >= 1);
}

#[test]
fn scrub_deep_compressed_multi_chunk() {
    // Multi-chunk file: all chunks verified in deep mode.
    let (_dir, mut dev, mut alloc) = setup(1000);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // 3 chunks: 64KB + 64KB + partial
    let data = vec![0xCCu8; 150_000];
    let _id = setup_compressed_file_fsck(&dev, &mut alloc, &mut vol, &data);

    let mut sb = make_sb(1000, vol.inode_tree_root());
    sb.sampling_factor = 0;

    let report = scrub_resumable(&mut dev, &sb, true, None, None);
    assert!(report.is_clean());
    assert_eq!(report.compressed_chunks_verified, 3,
        "should verify all 3 chunks, got {}", report.compressed_chunks_verified);
    assert_eq!(report.compressed_chunk_errors, 0);
}

#[test]
fn scrub_sampled_skips_deep_check() {
    // Non-full (sampled) scrub should NOT do deep compressed chunk verification.
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xDDu8; 50000];
    let _id = setup_compressed_file_fsck(&dev, &mut alloc, &mut vol, &data);

    let mut sb = make_sb(500, vol.inode_tree_root());
    sb.sampling_factor = 0;

    // Non-full scrub (sampled mode)
    let report = scrub_resumable(&mut dev, &sb, false, None, None);
    assert!(report.is_clean());
    assert_eq!(report.compressed_chunks_verified, 0,
        "sampled scrub should not deep-check compressed chunks");
    assert_eq!(report.compressed_chunk_errors, 0);
}

#[test]
fn fsck_reports_fragmentation() {
    let (_dir, mut dev, mut alloc) = setup(2048);
    reserve_meta(&mut alloc);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create a file with 6 separate single-block extents (>4 threshold).
    let inode = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "frag.dat", InodeType::File).unwrap();
    let mut extents = Vec::new();
    for _ in 0..6 {
        let addr = alloc.alloc().unwrap();
        // Write some data to each block.
        let mut buf = crate::block::zero_block();
        buf[0] = 0xBB;
        dev.write_block(addr, &buf).unwrap();
        extents.push(Extent { start: addr, count: 1 });
    }
    let mut updated = inode;
    updated.extents = extents;
    updated.size = 6 * BLOCK_SIZE as u64;
    vol.update_inode(&mut dev, &mut alloc, &updated).unwrap();

    // Also create a normal contiguous file (1 extent, should NOT be fragmented).
    let inode2 = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "clean.dat", InodeType::File).unwrap();
    let data = vec![0xAAu8; BLOCK_SIZE * 3];
    vol.write_at(&mut dev, &mut alloc, inode2.id, 0, &data).unwrap();

    let sb = make_sb(2048, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);

    // Should still be clean (fragmentation is Info, not Error).
    assert!(report.is_clean(), "fragmented FS should still be clean:\n{}", report);
    assert_eq!(report.fragmented_file_count, 1, "one file has >4 extents");
    assert!(report.total_file_extents >= 7, "6 frag extents + at least 1 clean extent");

    // Verify Info finding emitted.
    let frag_findings: Vec<_> = report.findings.iter()
        .filter(|f| f.category == "fragmentation")
        .collect();
    assert_eq!(frag_findings.len(), 1);
    assert_eq!(frag_findings[0].severity, Severity::Info);
    assert!(frag_findings[0].message.contains("1 file(s)"));
}

// ── fsck repair tests ──────────────────────────────────────────────

#[test]
fn repair_clean_filesystem_is_noop() {
    let (_dir, mut dev, mut alloc) = setup(200);
    reserve_meta(&mut alloc);

    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let mut sb = make_sb(200, vol.inode_tree_root());

    let result = fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap();
    assert!(result.post_repair_clean);
    assert_eq!(result.orphans_freed, 0);
    assert_eq!(result.refcounts_fixed, 0);
    assert_eq!(result.bitmap_fixes, 0);
}

#[test]
fn repair_orphan_blocks() {
    let (_dir, mut dev, mut alloc) = setup(200);
    reserve_meta(&mut alloc);

    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let mut sb = make_sb(200, vol.inode_tree_root());

    // Inject orphan: allocate a block but don't reference it in any inode.
    let orphan1 = alloc.alloc().unwrap();
    let orphan2 = alloc.alloc().unwrap();
    // Flush to persist bitmap so fsck sees them as allocated.
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // Confirm fsck detects orphans.
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "orphan blocks should make fsck dirty");
    assert!(report.bitmap_errors >= 2, "should detect at least 2 orphans");

    // Now repair.
    let result = fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap();
    assert!(result.orphans_freed >= 2, "should free at least 2 orphans: freed={}", result.orphans_freed);
    assert!(result.post_repair_clean, "post-repair fsck should be clean");

    // Verify the orphan blocks are now free.
    assert!(!alloc.is_used(orphan1).unwrap(), "orphan1 should be free after repair");
    assert!(!alloc.is_used(orphan2).unwrap(), "orphan2 should be free after repair");
}

#[test]
fn repair_refcount_mismatch() {
    let (_dir, mut dev, mut alloc) = setup(200);
    reserve_meta(&mut alloc);

    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a file with one data block.
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &[0xABu8; 100]).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "shared.txt",
        f.id, InodeType::File).unwrap();

    // Get the data block address from the file's inode.
    let inode = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
    assert!(!inode.extents.is_empty());
    let data_block = inode.extents[0].start;

    // Flush omap + alloc to persist all B-tree nodes before fsck.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    // Manually set the on-disk refcount to 5 (wrong — should be 1).
    alloc.set_refcount(data_block, 5).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(200, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // Confirm fsck detects the mismatch.
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "refcount mismatch should make fsck dirty:\n{}", report);
    assert!(report.refcount_mismatches >= 1, "should detect at least 1 refcount mismatch");

    // Repair.
    let result = fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap();
    assert!(result.refcounts_fixed >= 1, "should fix at least 1 refcount: fixed={}", result.refcounts_fixed);
    assert!(result.post_repair_clean, "post-repair fsck should be clean");

    // Verify the refcount is now correct (should be 1).
    let rc = alloc.refcount(data_block).unwrap();
    assert_eq!(rc, 1, "data block refcount should be 1 after repair");
}

#[test]
fn repair_plan_dry_run() {
    let (_dir, mut dev, mut alloc) = setup(200);
    reserve_meta(&mut alloc);

    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let mut sb = make_sb(200, vol.inode_tree_root());

    // Inject 3 orphan blocks.
    let _orphan1 = alloc.alloc().unwrap();
    let _orphan2 = alloc.alloc().unwrap();
    let _orphan3 = alloc.alloc().unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // Dry-run: should plan to free 3 orphans.
    let plan = fsck_repair_plan(&mut dev, &alloc, &sb);
    assert!(plan.orphans_freed >= 3, "plan should identify 3 orphans: {}", plan.orphans_freed);

    // Verify disk is unchanged (dry-run).
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "dry-run should NOT change disk");
}

#[test]
fn repair_multiple_issues() {
    let (_dir, mut dev, mut alloc) = setup(300);
    reserve_meta(&mut alloc);

    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a file.
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &[0xCDu8; 200]).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "f.txt",
        f.id, InodeType::File).unwrap();

    let inode = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
    let data_block = inode.extents[0].start;

    // Flush omap + alloc to persist all B-tree nodes before injecting faults.
    omap.flush(&mut dev, &mut alloc).unwrap();

    // Inject orphan block.
    let _orphan = alloc.alloc().unwrap();

    // Inject refcount mismatch on data block (set to 3, should be 1).
    alloc.set_refcount(data_block, 3).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(300, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // Repair should fix both issues in one pass.
    let result = fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap();
    assert!(result.orphans_freed >= 1, "should free orphan");
    assert!(result.refcounts_fixed >= 1, "should fix refcount");
    assert!(result.post_repair_clean, "post-repair fsck should be clean");
}

#[test]
fn repair_display_format() {
    let report = FsckRepairReport {
        orphans_freed: 5,
        refcounts_fixed: 2,
        bitmap_fixes: 0,
        dirs_rebuilt: 1,
        inodes_relinked: 7,
        usage_corrected: 0,
        post_repair_clean: true,
        initial_report: FsckReport::default(),
    };
    let output = format!("{}", report);
    assert!(output.contains("Orphan blocks freed:     5"));
    assert!(output.contains("Refcounts corrected:     2"));
    assert!(output.contains("Directories rebuilt:     1"));
    assert!(output.contains("Inodes into lost+found:  7"));
    assert!(output.contains("Post-repair fsck clean:  YES"));
}

// ── B2: B-tree key ordering corruption detection ────────────────────

#[test]
fn detects_btree_key_ordering_corruption() {
    use crate::btree::BTreeNode;

    let (_dir, mut dev, mut alloc) = setup(300);
    reserve_meta(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    // Create several files to populate the inode tree.
    for i in 0..5 {
        let name = format!("f{}", i);
        vol.create_entry(&dev, &mut alloc, ROOT_INODE, &name, InodeType::File).unwrap();
    }

    let sb = make_sb(300, vol.inode_tree_root());

    // Baseline: filesystem should be clean.
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "baseline should be clean:\n{}", report);

    // Corrupt: read root node, swap two keys, rewrite with valid checksum.
    let root_addr = vol.inode_tree_root();
    let mut buf = crate::block::zero_block();
    dev.read_block(root_addr, &mut buf).unwrap();
    let mut node = BTreeNode::from_block(&buf, root_addr).unwrap();
    assert!(node.keys.len() >= 2, "need at least 2 keys to swap");
    node.keys.swap(0, 1);
    if node.is_leaf {
        node.values.swap(0, 1);
    }
    let corrupted = node.to_block().unwrap(); // valid checksum, wrong key order
    dev.write_block(root_addr, &corrupted).unwrap();

    // fsck must detect the ordering violation.
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "corrupted ordering should be detected");
    let has_btree_error = report.findings.iter().any(|f|
        f.category == "btree" && f.severity == Severity::Critical
    );
    assert!(has_btree_error, "should have a critical btree finding: {:?}", report.findings);
}

// ── Sprint 13.10: Parallel fsck tests ────────────────────────────────

#[test]
fn report_merge() {
    // Unit test: create two FsckReports with known values, merge, verify combined.
    let mut a = FsckReport::default();
    a.nodes_checked = 10;
    a.inodes_checked = 5;
    a.data_blocks_counted = 20;
    a.refcount_mismatches = 1;
    a.bitmap_errors = 2;
    a.snapshot_count = 3;
    a.superblock_ok = true;
    a.has_omap = false;
    a.data_checksum_errors = 0;
    a.root_checksum_errors = 1;
    a.cib_errors = 0;
    a.volume_count = 2;
    a.volumes_checked = 2;
    a.total_file_extents = 8;
    a.fragmented_file_count = 1;
    a.add(Severity::Error, "bitmap", "orphan at 100".into());

    let mut b = FsckReport::default();
    b.nodes_checked = 7;
    b.inodes_checked = 3;
    b.data_blocks_counted = 15;
    b.refcount_mismatches = 0;
    b.bitmap_errors = 1;
    b.snapshot_count = 0;
    b.superblock_ok = true;
    b.has_omap = true;
    b.data_checksum_errors = 2;
    b.root_checksum_errors = 0;
    b.cib_errors = 1;
    b.volume_count = 1;
    b.volumes_checked = 1;
    b.total_file_extents = 4;
    b.fragmented_file_count = 0;
    b.add(Severity::Warning, "refcount", "suspicious rc".into());

    a.merge(b);

    assert_eq!(a.nodes_checked, 17);
    assert_eq!(a.inodes_checked, 8);
    assert_eq!(a.data_blocks_counted, 35);
    assert_eq!(a.refcount_mismatches, 1);
    assert_eq!(a.bitmap_errors, 3);
    assert_eq!(a.snapshot_count, 3);
    assert!(a.superblock_ok, "phase-1 field, owned by the receiver");
    assert!(a.has_omap, "OR: false || true → true");
    assert_eq!(a.data_checksum_errors, 2);
    assert_eq!(a.root_checksum_errors, 1);
    assert_eq!(a.cib_errors, 1);
    assert_eq!(a.volume_count, 3);
    assert_eq!(a.volumes_checked, 3);
    assert_eq!(a.total_file_extents, 12);
    assert_eq!(a.fragmented_file_count, 1);
    assert_eq!(a.findings.len(), 2, "findings combined");

    // `superblock_ok` survives a merge. Only phase 1 sets it, and every
    // report merged in is a parallel worker's `Default` — which is false.
    // AND-ing those made every clean image report "Superblock: ERRORS".
    let mut c = FsckReport::default();
    c.superblock_ok = true;
    c.merge(FsckReport::default());
    assert!(c.superblock_ok, "a worker's default must not clear phase 1's verdict");
}

/// The end-to-end version of the above: a clean image must not accuse its own
/// superblock. Needs a volume catalog, because it is the per-volume walk whose
/// merged report used to clear the flag.
#[test]
fn clean_filesystem_reports_superblock_ok() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let inode = vol.create_entry(
        &mut dev, &mut alloc, ROOT_INODE, "f.txt", InodeType::File,
    ).unwrap();
    vol.write_at(&mut dev, &mut alloc, inode.id, 0, b"payload").unwrap();

    let sb = make_sb(500, vol.inode_tree_root());
    let report = fsck(&mut dev, &alloc, &sb);

    assert!(report.is_clean(), "should be clean:\n{}", report);
    assert!(report.superblock_ok, "clean image reported superblock errors:\n{}", report);
    assert!(!format!("{}", report).contains("Superblock:          ERRORS"));
}

#[test]
fn parallel_fsck_multi_volume_clean() {
    // 3-volume container with files in each — verify fsck is clean with correct per-volume counts.
    use crate::volume::{VolumeCatalog, VolumeRecord};

    let (_dir, mut dev, mut alloc) = setup(800);
    reserve_meta(&mut alloc);

    // Volume 1
    let mut omap1 = ObjectMap::new(OID_FIRST);
    let mut vol1 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap1, 1, "alpha", 0, 0).unwrap();
    let f1 = vol1.create_inode_with_omap(&mut dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap1, ROOT_INODE, "a.txt", f1.id, InodeType::File).unwrap();
    vol1.write_at_with_omap(&mut dev, &mut alloc, &mut omap1, f1.id, 0, &vec![0xAA; 100]).unwrap();
    omap1.flush(&mut dev, &mut alloc).unwrap();

    let rec1 = VolumeRecord {
        volume_id: 1, name: "alpha".to_string(),
        inode_tree_root: vol1.inode_tree_root(), next_inode_id: vol1.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol1.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap1.root(), next_oid: omap1.next_oid(),
        encrypted: false, keybag_block: 0, encryption_mode: 0,
        volume_uuid: [0; 16], vkb_mirror: 0,
    };

    // Volume 2
    let mut omap2 = ObjectMap::new(OID_FIRST);
    let mut vol2 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap2, 2, "beta", 0, 0).unwrap();
    let f2 = vol2.create_inode_with_omap(&mut dev, &mut alloc, &mut omap2, InodeType::File).unwrap();
    vol2.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap2, ROOT_INODE, "b.txt", f2.id, InodeType::File).unwrap();
    vol2.write_at_with_omap(&mut dev, &mut alloc, &mut omap2, f2.id, 0, &vec![0xBB; 200]).unwrap();
    omap2.flush(&mut dev, &mut alloc).unwrap();

    let rec2 = VolumeRecord {
        volume_id: 2, name: "beta".to_string(),
        inode_tree_root: vol2.inode_tree_root(), next_inode_id: vol2.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol2.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap2.root(), next_oid: omap2.next_oid(),
        encrypted: false, keybag_block: 0, encryption_mode: 0,
        volume_uuid: [0; 16], vkb_mirror: 0,
    };

    // Volume 3
    let mut omap3 = ObjectMap::new(OID_FIRST);
    let mut vol3 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap3, 3, "gamma", 0, 0).unwrap();
    let f3 = vol3.create_inode_with_omap(&mut dev, &mut alloc, &mut omap3, InodeType::File).unwrap();
    vol3.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap3, ROOT_INODE, "c.txt", f3.id, InodeType::File).unwrap();
    vol3.write_at_with_omap(&mut dev, &mut alloc, &mut omap3, f3.id, 0, &vec![0xCC; 300]).unwrap();
    omap3.flush(&mut dev, &mut alloc).unwrap();

    let rec3 = VolumeRecord {
        volume_id: 3, name: "gamma".to_string(),
        inode_tree_root: vol3.inode_tree_root(), next_inode_id: vol3.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol3.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap3.root(), next_oid: omap3.next_oid(),
        encrypted: false, keybag_block: 0, encryption_mode: 0,
        volume_uuid: [0; 16], vkb_mirror: 0,
    };

    // Build catalog
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec1).unwrap();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec2).unwrap();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec3).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(800, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_root = vol1.inode_tree_root();
    sb.omap_root = omap1.root();
    sb.next_oid = omap1.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "3-volume container should be clean:\n{}", report);
    assert_eq!(report.volume_count, 3, "should find 3 volumes");
    assert_eq!(report.volumes_checked, 3, "should check all 3 volumes");
    // 3 root inodes + 3 file inodes = 6
    assert!(report.inodes_checked >= 6,
        "should check inodes from all 3 volumes, got {}", report.inodes_checked);
    // 3 data blocks (one per file)
    assert!(report.data_blocks_counted >= 3,
        "should count data blocks from all 3 volumes, got {}", report.data_blocks_counted);
}

#[test]
fn parallel_bitmap_chunk_boundary() {
    // Verify that the parallel chunked bitmap check correctly detects orphans
    // across multiple chunk boundaries. We create many orphan blocks scattered
    // across the address space. With CHUNK=8192 in check_bitmap_parallel, the
    // blocks will be verified by different parallel chunk workers.
    let total_blocks: u64 = 500;
    let (_dir, mut dev, mut alloc) = setup(total_blocks);
    reserve_meta(&mut alloc);

    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Inject 5 orphan blocks via alloc() — allocated but unreferenced by any inode.
    let mut orphan_addrs = Vec::new();
    for _ in 0..5 {
        orphan_addrs.push(alloc.alloc().unwrap());
    }
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(total_blocks, vol.inode_tree_root());
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    // All 5 orphans should be detected by the parallel bitmap check.
    let orphan_findings: Vec<_> = report.findings.iter()
        .filter(|f| f.category == "bitmap" && f.message.contains("orphan"))
        .collect();
    assert!(orphan_findings.len() >= 5,
        "should detect all 5 orphan blocks, got {} findings: {:?}",
        orphan_findings.len(), orphan_findings);
    assert!(report.bitmap_errors >= 5,
        "bitmap_errors should be at least 5, got {}", report.bitmap_errors);

    // Verify each specific orphan address is mentioned.
    for addr in &orphan_addrs {
        let found = orphan_findings.iter().any(|f| f.message.contains(&format!("block {}", addr)));
        assert!(found, "orphan at block {} should be detected", addr);
    }
}

#[test]
fn parallel_phases_independent() {
    // Multi-volume container with CIB, verify that parallel execution of
    // phases 5/5b/6 alongside volume walks produces consistent results.
    use crate::bitmap::bitmap_blocks_needed;
    use crate::allocator::refcount_blocks_needed;
    use crate::spaceherd::cib_blocks_needed;
    use crate::volume::{VolumeCatalog, VolumeRecord};

    let total_blocks: u64 = 800;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("parallel_phases.img");
    let mut dev = BlockDevice::create(&path, total_blocks).unwrap();

    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(total_blocks);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(total_blocks);
    let refcount_start = cib_start + cib_blocks;
    let refcount_blocks = refcount_blocks_needed(total_blocks);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, total_blocks, cib_start);
    for _ in 0..metadata_blocks {
        alloc.alloc().unwrap();
    }

    // Volume 1 with files
    let mut omap1 = ObjectMap::new(OID_FIRST);
    let mut vol1 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap1, 1, "data", 0, 0).unwrap();
    let f1 = vol1.create_inode_with_omap(&mut dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap1, ROOT_INODE, "x.bin", f1.id, InodeType::File).unwrap();
    vol1.write_at_with_omap(&mut dev, &mut alloc, &mut omap1, f1.id, 0, &vec![0xEE; 500]).unwrap();
    omap1.flush(&mut dev, &mut alloc).unwrap();

    let rec1 = VolumeRecord {
        volume_id: 1, name: "data".to_string(),
        inode_tree_root: vol1.inode_tree_root(), next_inode_id: vol1.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol1.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap1.root(), next_oid: omap1.next_oid(),
        encrypted: false, keybag_block: 0, encryption_mode: 0,
        volume_uuid: [0; 16], vkb_mirror: 0,
    };

    // Volume 2
    let mut omap2 = ObjectMap::new(OID_FIRST);
    let mut vol2 = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap2, 2, "logs", 0, 0).unwrap();
    let f2 = vol2.create_inode_with_omap(&mut dev, &mut alloc, &mut omap2, InodeType::File).unwrap();
    vol2.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap2, ROOT_INODE, "y.bin", f2.id, InodeType::File).unwrap();
    vol2.write_at_with_omap(&mut dev, &mut alloc, &mut omap2, f2.id, 0, &vec![0xFF; 300]).unwrap();
    omap2.flush(&mut dev, &mut alloc).unwrap();

    let rec2 = VolumeRecord {
        volume_id: 2, name: "logs".to_string(),
        inode_tree_root: vol2.inode_tree_root(), next_inode_id: vol2.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol2.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap2.root(), next_oid: omap2.next_oid(),
        encrypted: false, keybag_block: 0, encryption_mode: 0,
        volume_uuid: [0; 16], vkb_mirror: 0,
    };

    let mut container_omap = ObjectMap::new(OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec1).unwrap();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec2).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();

    // Flush alloc (internally syncs CIB via SpaceHerd::resync_from_bitmap).
    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(
        total_blocks, bitmap_start, bitmap_blocks, refcount_start, refcount_blocks,
    );
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_root = vol1.inode_tree_root();
    sb.omap_root = omap1.root();
    sb.next_oid = omap1.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "multi-vol + CIB should be clean:\n{}", report);
    assert_eq!(report.volume_count, 2);
    assert_eq!(report.volumes_checked, 2);
    assert_eq!(report.cib_errors, 0, "CIB should be consistent");
    assert!(report.inodes_checked >= 4, "2 roots + 2 files = at least 4 inodes");
    assert!(report.data_blocks_counted >= 2, "at least 2 data blocks");
}

#[test]
fn parallel_fsck_repair_unchanged() {
    // Corrupted image (orphan blocks) — verify repair produces correct results
    // even though fsck_inner now runs phases in parallel.
    let (_dir, mut dev, mut alloc) = setup(300);
    reserve_meta(&mut alloc);

    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "keep.txt",
        f.id, InodeType::File).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, f.id, 0, &vec![0x42; 200]).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();

    // Inject 3 orphan blocks.
    let _orph1 = alloc.alloc().unwrap();
    let _orph2 = alloc.alloc().unwrap();
    let _orph3 = alloc.alloc().unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(300, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // Pre-repair: fsck detects the orphans.
    let report = fsck(&mut dev, &alloc, &sb);
    assert!(!report.is_clean(), "should detect orphans");
    assert!(report.bitmap_errors >= 3, "should have at least 3 bitmap errors, got {}", report.bitmap_errors);

    // Repair: should fix the orphans.
    let result = fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap();
    assert!(result.orphans_freed >= 3,
        "repair should free at least 3 orphan blocks, got {}", result.orphans_freed);
    assert!(result.post_repair_clean,
        "post-repair fsck should be clean");

    // Final verification: a fresh fsck should be clean.
    let final_report = fsck(&mut dev, &alloc, &sb);
    assert!(final_report.is_clean(),
        "after repair, filesystem should be clean:\n{}", final_report);
}

// ── Per-file encryption fsck test ────────────────────────────────────

#[test]
fn fsck_per_file_encrypted_clean() {
    use crate::crypto::Vek;
    use crate::volume::{VolumeCatalog, VolumeRecord};

    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    // Create a per-file encrypted volume.
    let mut omap1 = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap1, 1, "root", 0, 0).unwrap();
    let vek = Vek::generate();
    vol.set_per_file_vek(vek);
    vol.record.encryption_mode = 2;
    vol.record.encrypted = true;

    // Create two encrypted files with data.
    let f1 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol.encrypt_inode_with_omap(&mut dev, &mut alloc, &mut omap1, f1.id).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap1, ROOT_INODE,
        "secret.txt", f1.id, InodeType::File).unwrap();
    let data1: Vec<u8> = (0..200).map(|i| (i * 3) as u8).collect();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap1, f1.id, 0, &data1).unwrap();

    let f2 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol.encrypt_inode_with_omap(&mut dev, &mut alloc, &mut omap1, f2.id).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap1, ROOT_INODE,
        "key.bin", f2.id, InodeType::File).unwrap();
    let data2: Vec<u8> = vec![0xAB; 500];
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap1, f2.id, 0, &data2).unwrap();

    // Flush omap.
    omap1.flush(&mut dev, &mut alloc).unwrap();

    let rec1 = VolumeRecord {
        volume_id: 1, name: "root".to_string(),
        inode_tree_root: vol.inode_tree_root(), next_inode_id: vol.record.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: vol.used_blocks(),
        created: 0, modified: 0,
        omap_root: omap1.root(), next_oid: omap1.next_oid(),
        encrypted: true,
        keybag_block: 0, // No actual keybag in unit test — fsck checks structure only.
        encryption_mode: 2,
        volume_uuid: [0; 16],
        vkb_mirror: 0,
    };

    let mut container_omap = ObjectMap::new(OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&mut dev, &mut alloc, &mut container_omap, &rec1).unwrap();
    container_omap.flush(&mut dev, &mut alloc).unwrap();

    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(
        500, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = omap1.root();
    sb.next_oid = omap1.next_oid();
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "fsck on per-file encrypted volume should be clean:\n{}", report);
    assert!(report.inodes_checked >= 3,
        "fsck should check root dir + 2 encrypted files, got {}", report.inodes_checked);

    // Verify that encrypted data reads back correctly through the Volume layer.
    let read1 = vol.read_at_with_omap(&dev, &alloc, &omap1, f1.id, 0, data1.len() as u64).unwrap();
    assert_eq!(read1, data1, "encrypted file 1 must decrypt correctly");
    let read2 = vol.read_at_with_omap(&dev, &alloc, &omap1, f2.id, 0, data2.len() as u64).unwrap();
    assert_eq!(read2, data2, "encrypted file 2 must decrypt correctly");
}

/// Sprint 13.14: Verify that fsck_inner works correctly on state that
/// includes a snapshot — simulating the online fsck flow (take snapshot,
/// run fsck on the live state which includes the snapshot's blocks).
#[test]
fn fsck_inner_on_snapshot_state() {
    use crate::snapshot::{SnapshotCatalog, snapshot_create};

    let (_dir, mut dev, mut alloc) = setup(1000);
    reserve_meta(&mut alloc);

    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "test", 0, 0,
    ).unwrap();

    // Create files with data.
    for i in 0..5u8 {
        let name = format!("file_{}.txt", i);
        let inode = vol.create_inode_with_omap(
            &mut dev, &mut alloc, &mut omap, InodeType::File,
        ).unwrap();
        vol.write_at_with_omap(
            &mut dev, &mut alloc, &mut omap, inode.id, 0,
            &vec![i; BLOCK_SIZE * 2],
        ).unwrap();
        vol.add_dir_entry_with_omap(
            &mut dev, &mut alloc, &mut omap, ROOT_INODE,
            &name, inode.id, InodeType::File,
        ).unwrap();
    }

    // Flush omap and take snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();
    let mut container_omap = ObjectMap::new(OID_FIRST + 1000);
    let mut catalog = SnapshotCatalog::new();
    let mut sb = make_sb(1000, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();

    let _snap_rec = snapshot_create(
        &dev, &mut alloc, &omap, &sb,
        &mut catalog, &mut container_omap, "_fsck-test", 1,
    ).unwrap();

    container_omap.flush(&mut dev, &mut alloc).unwrap();
    sb.snapshot_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    // Run fsck_inner (now pub(crate)) — should be CLEAN.
    let (report, _refs, _reach) = fsck_inner_with_retained(&dev, &alloc, &sb, None);
    assert!(report.is_clean(),
        "fsck_inner on snapshot state should be CLEAN:\n{}", report);
    assert!(report.inodes_checked >= 6, "root + 5 files, got {}", report.inodes_checked);
    assert!(report.snapshot_count >= 1, "should see the _fsck snapshot");
    assert!(report.metadata_nodes_verified > 0, "should verify metadata checksums");
}

// ── Sprint 13.16: Per-inode CRC32C verification in fsck ─────────────

#[test]
fn fsck_verifies_inode_checksums() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("inode_cksum.img");
    let total_blocks = 500u64;
    let mut dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }

    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "cksum", 0, 0).unwrap();

    // Create several files with data to exercise inode CRC32C.
    for i in 0..5 {
        let child = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.add_dir_entry_with_omap(
            &mut dev, &mut alloc, &mut omap,
            ROOT_INODE, &format!("file{}.txt", i), child.id, InodeType::File,
        ).unwrap();
        let data = vec![i as u8 + 1; 100];
        vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, child.id, 0, &data).unwrap();
    }

    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = Superblock::new(total_blocks, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "fsck should be CLEAN:\n{}", report);
    assert!(report.inode_checksums_verified >= 6,
        "should verify CRC32C on root + 5 files, got {}", report.inode_checksums_verified);
    assert_eq!(report.inode_checksums_missing, 0,
        "all inodes should be v4 format");
}

/// A torn bitmap block reads its lost bits as free, so the trees still reach
/// blocks the allocator is about to hand to somebody else. Repair used to
/// count these and refuse to touch them, which left the image permanently
/// unwritable once mutating paths started refusing an untrusted bitmap.
/// Reachability comes from the committed trees, so re-marking is the safe
/// direction: worst case leaks a block, best case saves two files.
#[test]
fn repair_reallocates_reachable_blocks_the_bitmap_lost() {
    let (_dir, mut dev, mut alloc) = setup(400);
    reserve_meta(&mut alloc);

    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "t", 0, 0).unwrap();
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let payload = vec![0xA5u8; 3 * BLOCK_SIZE];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &payload).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "f.bin", f.id, InodeType::File).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(400, vol.inode_tree_root());
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    crate::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    assert!(fsck(&mut dev, &mut alloc, &sb).is_clean());

    // Tear the bitmap: drop the bits for the file's data blocks.
    let inode = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
    let victims: Vec<BlockAddress> = inode.extents.iter()
        .filter(|e| !e.is_hole())
        .flat_map(|e| (0..e.count).map(move |i| e.start + i))
        .collect();
    assert!(victims.len() >= 3);
    for &b in &victims {
        alloc.force_free(b).unwrap();
    }

    let plan = fsck_repair_plan(&mut dev, &alloc, &sb);
    assert!(plan.bitmap_fixes >= victims.len() as u64,
        "plan must offer to re-allocate every lost block");

    let report = fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap();
    assert!(report.bitmap_fixes >= victims.len() as u64);
    assert!(report.post_repair_clean, "repair must leave the image clean");
    for &b in &victims {
        assert!(alloc.is_used(b).unwrap(), "block {} must be allocated again", b);
    }

    // The file still reads back byte-exact — repair fixed the bookkeeping,
    // not the data.
    let back = vol.read_at_with_omap(&mut dev, &alloc, &omap, f.id, 0, payload.len() as u64).unwrap();
    assert_eq!(back, payload);
}

/// The evidence the rollback gate runs on: a checkpoint is only a legal target
/// while every block it points at is still allocated.
#[test]
fn missing_blocks_marks_a_released_generation_unrecoverable() {
    let (_dir, mut dev, mut alloc) = setup(400);
    reserve_meta(&mut alloc);

    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "t", 0, 0).unwrap();
    let mut sb = make_sb(400, vol.inode_tree_root());

    let commit = |dev: &mut BlockDevice, alloc: &mut Allocator,
                      vol: &Volume, omap: &mut ObjectMap, sb: &mut Superblock| {
        omap.flush(dev, alloc).unwrap();
        alloc.flush(dev).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        crate::checkpoint::checkpoint_commit(dev, sb, alloc).unwrap();
    };

    let mut seqs = Vec::new();
    for i in 0..4 {
        let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id,
            &vec![i as u8; 2 * BLOCK_SIZE]).unwrap();
        vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
            &format!("f{}.bin", i), f.id, InodeType::File).unwrap();
        commit(&mut dev, &mut alloc, &vol, &mut omap, &mut sb);
        seqs.push(sb.checkpoint_seq);
    }

    // The newest checkpoint is always a legal target.
    let (missing, unwalked) = checkpoint_missing_blocks(&dev, &sb, &alloc);
    assert!(unwalked.is_empty(), "a healthy generation walks clean: {:?}", unwalked);
    assert!(missing.is_empty(),
        "the current checkpoint must be recoverable");

    // The first one is not: its blocks went back to the free pool generations
    // ago and now belong to other files.
    let oldest = crate::checkpoint::checkpoint_rollback(&mut dev, seqs[0]).unwrap();
    let (missing, unwalked) = checkpoint_missing_blocks(&dev, &oldest, &alloc);
    assert!(unwalked.is_empty(), "a healthy generation walks clean: {:?}", unwalked);
    assert!(!missing.is_empty(),
        "a released generation must be reported as unrecoverable");
}

/// A retained generation whose trees will not read holds blocks that are
/// still allocated. A discarded walk failure reports those blocks as
/// orphans — the set --repair frees. The failure must be named, and the
/// orphan direction of the bitmap check must suspend instead.
#[test]
fn unwalkable_retained_generation_is_named_and_frees_nothing() {
    let (_dir, mut dev, mut alloc) = setup(400);
    reserve_meta(&mut alloc);

    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "t", 0, 0).unwrap();
    let mut sb = make_sb(400, vol.inode_tree_root());

    let commit = |dev: &mut BlockDevice, alloc: &mut Allocator,
                      vol: &Volume, omap: &mut ObjectMap, sb: &mut Superblock| {
        omap.flush(dev, alloc).unwrap();
        alloc.flush(dev).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        crate::checkpoint::checkpoint_commit(dev, sb, alloc).unwrap();
    };

    // Two commits, so the first becomes the retained generation — with a
    // checksum tree the second commit's CoW relocated, i.e. retained blocks
    // that ONLY the retained walk can account for.
    for i in 0..2u8 {
        let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id,
            &vec![i; 2 * BLOCK_SIZE]).unwrap();
        commit(&mut dev, &mut alloc, &vol, &mut omap, &mut sb);
    }
    assert!(fsck(&mut dev, &mut alloc, &sb).is_clean(),
        "the image starts clean");

    // Break the retained generation's checksum tree: retarget its root past
    // the end of the device, so the walk fails before it reaches a node.
    let mut prev = crate::checkpoint::previous_checkpoint(&dev, sb.checkpoint_seq)
        .expect("a retained generation exists after two commits");
    prev.checksum_tree_root = sb.block_count + 100;

    let (report, _refs, _reach) = fsck_inner_with_retained(&dev, &alloc, &sb, Some(&prev));

    assert!(report.findings.iter().any(|f|
            f.category == "retained" && f.severity == Severity::Error),
        "the unwalkable retained generation must be named:\n{}", report);
    assert!(!report.findings.iter().any(|f|
            f.category == "bitmap" && f.message.contains("orphan")),
        "a short reachable set must not produce orphan findings:\n{}", report);
}

/// A directory that is its own ancestor makes a path that never ends —
/// root/a/b/a/b/… — so find, rm -r and any backup run until they are killed.
/// Nothing detected it, and the filesystem carrying one was reported CLEAN.
/// The receive path refuses to create one now; this is the image that already
/// has one, from an older binary or from direct damage.
#[test]
fn a_directory_that_is_its_own_ancestor_is_reported() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cycle.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();

    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);

        let a = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap,
            InodeType::Directory).unwrap();
        let b = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap,
            InodeType::Directory).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "a", a.id, InodeType::Directory).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, a.id,
            "b", b.id, InodeType::Directory).unwrap();
        // Close the loop the way a crafted stream used to be able to.
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, b.id,
            "loop", a.id, InodeType::Directory).unwrap();
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);

    let report = fsck(&mut dev, &mut alloc, &sb);
    assert!(!report.is_clean(), "a directory cycle was reported as a clean filesystem");
    let text = format!("{}", report);
    assert!(text.contains("own ancestor"),
        "the finding must say what is wrong: {}", text);
}

/// A reserve that only `statfs` believes in is worse than none: it reads as a
/// guarantee. Before this, a volume with a 5000-block reserve watched another
/// volume fill the container to zero free.
#[test]
fn one_volume_cannot_take_another_volumes_reserve() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("reserve.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 2000).unwrap();
    crate::fuse_fs::volume_create(img, "reserved", 0, 900, None).unwrap();

    let mut dev = BlockDevice::open(&path).unwrap();
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
        sb.block_count, sb.cib_start).unwrap();

    let free = alloc.free_count();
    assert!(free > 900, "fixture too small to tell the two cases apart");

    // The largest request the allocator will grant. Measured rather than
    // assumed, because a transaction reserve is already subtracted and this
    // test is about the difference the volume reserve makes, not its value.
    let largest_grantable = |a: &Allocator| -> u64 {
        let (mut lo, mut hi) = (0u64, free);
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            if a.ensure_available(mid).is_ok() { lo = mid } else { hi = mid - 1 }
        }
        lo
    };

    let without = largest_grantable(&alloc);
    assert!(without > 900, "nothing was grantable even with no reserve");

    alloc.set_other_reserves(900);
    let with = largest_grantable(&alloc);

    assert_eq!(without - with, 900,
        "a 900-block reserve moved the limit by {} blocks", without - with);
    assert!(alloc.ensure_available(with).is_ok(),
        "the reserve took away space it had no claim to");
    assert!(alloc.ensure_available(with + 1).is_err(),
        "a volume was offered space another volume had reserved");
}

/// `used_blocks` is what quota is enforced against, and it is maintained by
/// hand in two places while blocks are allocated and freed in a dozen. When it
/// drifts, a volume eventually refuses writes on a container that is nearly
/// empty — and fsck only ever checked it was smaller than the whole device.
#[test]
fn a_drifted_usage_counter_is_reported_and_repaired() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("drift.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();
    crate::fuse_fs::populate_test_data(img).unwrap();

    // A healthy image must be quiet: a check that fires when nothing is wrong
    // is how the one real drift gets ignored.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start).unwrap();
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let report = fsck(&mut dev, &mut alloc, &sb);
        assert!(!format!("{}", report).contains("drifted"),
            "a healthy image reported usage drift:\n{}", report);
    }

    // Now drift it the way a delete path that bypasses the counter would.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(
            &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
            sb.block_count, sb.cib_start).unwrap();
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        vol.record.used_blocks += 500;
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }

    let mut dev = BlockDevice::open(&path).unwrap();
    let mut sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
        sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);

    let report = fsck(&mut dev, &mut alloc, &sb);
    assert!(format!("{}", report).contains("drifted"),
        "a 500-block drift went unreported:\n{}", report);

    let fixed = fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap();
    assert_eq!(fixed.usage_corrected, 1);
    assert!(fixed.post_repair_clean, "repairing the counter left the image dirty");
}

// ── Container keybag audit (MED-2 / L6) ─────────────────────────────
//
// The audit's one soft case: a rekey that crashed after its barrier but
// before the slot write leaves a durable CKB NEWER than the checkpoint that
// names it — the CRC mismatches and the keybag is intact. That is a warning,
// not an error; anything else that mismatches stays the hard error.

/// A device with a CKB pair written at fixed blocks, and a superblock that
/// points at them. Returns the device, the superblock, and the block the
/// primary CKB occupies.
fn setup_ckb_audit(
    ckb_gen: u64, recorded_gen: u64, recorded_crc_of_gen: u64,
) -> (TempDir, BlockDevice, Superblock, u64) {
    use crate::crypto::ContainerKeybag;

    let (dir, dev, _alloc) = setup(500);
    let ckb_block = 100u64;
    let ckb_mirror = 101u64;

    // The block as it stands on disk.
    let mut ckb = ContainerKeybag::new();
    ckb.set_generation(ckb_gen);
    dev.write_block_plain(ckb_block, &ckb.to_block()).unwrap();
    dev.write_block_plain(ckb_mirror, &ckb.to_block()).unwrap();

    // What the checkpoint vouches for (possibly an older generation).
    let mut recorded = ContainerKeybag::new();
    recorded.set_generation(recorded_crc_of_gen);

    let mut sb = Superblock::new(500, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.ckb_block = ckb_block;
    sb.ckb_mirror = ckb_mirror;
    sb.ckb_generation = recorded_gen;
    sb.ckb_crc32c = crate::checksum::crc32c(&recorded.to_block());
    dev.sync().unwrap();
    (dir, dev, sb, ckb_block)
}

#[test]
fn ckb_audit_clean_when_the_checkpoint_vouches_for_these_bytes() {
    let (_dir, dev, sb, _) = setup_ckb_audit(3, 3, 3);
    let mut report = FsckReport::default();
    audit_container_keybag(&dev, &sb, &mut report);
    assert!(report.findings.is_empty(),
        "a vouched-for CKB must produce no findings: {:?}", report.findings);
}

#[test]
fn ckb_audit_a_torn_rekey_is_a_warning_not_an_error() {
    // On disk gen 5; the recovered checkpoint vouches for gen 4's bytes.
    let (_dir, dev, sb, _) = setup_ckb_audit(5, 4, 4);
    let mut report = FsckReport::default();
    audit_container_keybag(&dev, &sb, &mut report);
    assert_eq!(report.count(Severity::Error), 0,
        "a newer-than-checkpoint CKB is a torn rekey, not corruption: {:?}",
        report.findings);
    assert_eq!(report.count(Severity::Warning), 1);
    assert!(report.findings[0].message.contains("newer than the checkpoint"),
        "the warning must say what happened: {}", report.findings[0].message);
    assert!(report.is_clean(), "a torn rekey must not fail fsck");
}

#[test]
fn ckb_audit_a_stale_or_equal_mismatch_stays_an_error() {
    // Same CRC mismatch, but the on-disk generation is NOT ahead of the
    // checkpoint's — that is not a torn rekey, that is wrong bytes.
    let (_dir, dev, sb, _) = setup_ckb_audit(4, 4, 3);
    let mut report = FsckReport::default();
    audit_container_keybag(&dev, &sb, &mut report);
    assert_eq!(report.count(Severity::Error), 1,
        "a mismatch at or behind the checkpoint generation stays an error: {:?}",
        report.findings);
    assert!(report.findings[0].message.contains("does not match the checkpoint"));
}

#[test]
fn ckb_audit_an_unreadable_primary_reports_the_mirrors_condition() {
    use crate::crypto::ContainerKeybag;

    let (dir, dev, _alloc) = setup(500);
    let mut sb = Superblock::new(500, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    // Out-of-bounds "primary": read_block_raw refuses it. A valid mirror.
    sb.ckb_block = 499 + 1;
    sb.ckb_mirror = 101;
    let mut ckb = ContainerKeybag::new();
    ckb.set_generation(1);
    dev.write_block_plain(101, &ckb.to_block()).unwrap();
    dev.sync().unwrap();

    let mut report = FsckReport::default();
    audit_container_keybag(&dev, &sb, &mut report);
    assert_eq!(report.count(Severity::Error), 1,
        "a lost primary is redundancy loss and stays an error");
    assert!(report.findings[0].message.contains("still parses"),
        "the message must say the mirror survives: {}", report.findings[0].message);

    // Mirror lost too: the message must say so.
    let mut sb2 = sb;
    sb2.ckb_mirror = 499 + 2;
    let mut report2 = FsckReport::default();
    audit_container_keybag(&dev, &sb2, &mut report2);
    assert_eq!(report2.count(Severity::Error), 1);
    assert!(report2.findings[0].message.contains("is also lost"),
        "the message must say the mirror is gone too: {}",
        report2.findings[0].message);
    drop(dir);
}

/// A resumed scrub must not forget the keyed walk's unsampled I/O errors.
///
/// The keyless backbone recomputes recorded-checksum rot fresh every run, but a
/// block with NO recorded checksum that will not read (a bad sector, an
/// out-of-range extent) is detectable ONLY by the per-volume walk — and the
/// walk skips already-verified inodes on resume. So that error count must ride
/// the sidecar across the interrupt, or a scrub resumed past the bad inode
/// reports CLEAN over rot a fresh scrub flags. This pins that: a resume state
/// carrying `checksum_errors` (exactly what a periodic checkpoint persists) is
/// added back to the verdict.
#[test]
fn resumed_scrub_preserves_the_keyed_walks_io_errors() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_meta(&mut alloc);

    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let f = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "f.bin", InodeType::File).unwrap();
    vol.write_at(&mut dev, &mut alloc, f.id, 0, &vec![0x11; BLOCK_SIZE]).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = make_sb(500, vol.inode_tree_root());
    sb.sampling_factor = 0; // empty checksum tree — the backbone is inert here

    // A fresh scrub of this clean image is CLEAN.
    let fresh = scrub_resumable(&mut dev, &sb, false, None, None);
    assert!(fresh.is_clean(), "clean image must scrub clean:\n{}", fresh);

    // Simulate the sidecar a periodic checkpoint writes after the fresh pass
    // had found one unsampled I/O error and advanced past every inode. `last_
    // inode_id` = u64::MAX skips the whole tree on resume, so the ONLY way the
    // count can survive is the seed — not a re-scan.
    let interrupted = ScrubState {
        last_inode_id: u64::MAX,
        last_volume_id: 1,
        checksum_errors: 1,
        affected_inodes: 1,
        blocks_scanned: 1,
        blocks_verified: 0,
        complete: false,
        ..Default::default()
    };
    let resumed = scrub_resumable(&mut dev, &sb, false, Some(interrupted), None);
    assert_eq!(resumed.checksum_errors, 1,
        "resume dropped the keyed walk's I/O error — false CLEAN over rot:\n{}", resumed);
    assert!(!resumed.is_clean(), "verdict must stay ERRORS DETECTED across resume");
}
