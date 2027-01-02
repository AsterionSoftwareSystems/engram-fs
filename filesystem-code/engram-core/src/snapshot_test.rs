use super::*;
use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::checkpoint::FIRST_DATA_BLOCK;
use crate::inode::{InodeType, ROOT_INODE};
use crate::omap::{ObjectMap, OID_FIRST};
use crate::superblock::Superblock;
use crate::volume::Volume;
use tempfile::TempDir;

fn setup(total_blocks: u64) -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("snap_test.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    // Reserve metadata blocks (checkpoint ring + bitmap + refcount)
    for _ in 0..FIRST_DATA_BLOCK + 2 {
        let _ = alloc.alloc();
    }
    (dir, dev, alloc)
}

fn make_record(name: &str) -> SnapshotRecord {
    SnapshotRecord {
        name: name.to_string(),
        created: 1_700_000_000_000_000_000,
        omap_root: 100,
        volume_root: 200,
        next_oid: 50,
        next_inode_id: 64,
        used_blocks: 10,
        volume_id: 1,
        locked: 0,}
}

// ── SnapshotRecord serialization ──────────────────────────────────

#[test]
fn snapshot_record_roundtrip() {
    let rec = make_record("daily-backup");
    let bytes = rec.to_bytes();
    let loaded = SnapshotRecord::from_bytes(&bytes).unwrap();
    assert_eq!(loaded.name, "daily-backup");
    assert_eq!(loaded.created, 1_700_000_000_000_000_000);
    assert_eq!(loaded.omap_root, 100);
    assert_eq!(loaded.volume_root, 200);
    assert_eq!(loaded.next_oid, 50);
    assert_eq!(loaded.next_inode_id, 64);
    assert_eq!(loaded.used_blocks, 10);
}

#[test]
fn snapshot_record_long_name() {
    let long_name: String = "x".repeat(200);
    let rec = make_record(&long_name);
    let bytes = rec.to_bytes();
    let loaded = SnapshotRecord::from_bytes(&bytes).unwrap();
    assert_eq!(loaded.name, long_name);
    assert_eq!(loaded.omap_root, 100);
}

#[test]
fn snapshot_record_truncated_fails() {
    let rec = make_record("snap1");
    let bytes = rec.to_bytes();
    // The tail fields are appended and optional: dropping `locked`, or
    // `locked` and `volume_id`, is how an older writer left the record and must
    // still parse. Cutting into `used_blocks` is real truncation.
    assert!(SnapshotRecord::from_bytes(&bytes[..bytes.len() - 8]).is_ok());
    assert!(SnapshotRecord::from_bytes(&bytes[..bytes.len() - 16]).is_ok());
    let short = &bytes[..bytes.len() - 24];
    assert!(SnapshotRecord::from_bytes(short).is_err());
    // Very short
    assert!(SnapshotRecord::from_bytes(&[0u8; 1]).is_err());
}

// ── Snapshot catalog CRUD ─────────────────────────────────────────

#[test]
fn catalog_insert_and_lookup() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = make_record("snap1");
    cat.insert(&dev, &mut alloc, &mut container_omap, &rec).unwrap();

    let loaded = cat.lookup(&dev, &container_omap, "snap1").unwrap();
    assert_eq!(loaded.name, "snap1");
    assert_eq!(loaded.omap_root, 100);
    assert_eq!(loaded.volume_root, 200);
    assert_eq!(loaded.next_oid, 50);
    assert_eq!(loaded.next_inode_id, 64);
    assert_eq!(loaded.used_blocks, 10);
}

#[test]
fn catalog_duplicate_fails() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    cat.insert(&dev, &mut alloc, &mut container_omap, &make_record("snap1")).unwrap();
    let result = cat.insert(&dev, &mut alloc, &mut container_omap, &make_record("snap1"));
    assert!(matches!(result, Err(SnapshotError::AlreadyExists { .. })));
}

#[test]
fn catalog_lookup_nonexistent() {
    let (_dir, dev, _alloc) = setup(500);
    let cat = SnapshotCatalog::new();
    let container_omap = ObjectMap::new(OID_FIRST);
    let result = cat.lookup(&dev, &container_omap, "nope");
    assert!(matches!(result, Err(SnapshotError::NotFound { .. })));
}

#[test]
fn catalog_list_empty() {
    let (_dir, dev, _alloc) = setup(500);
    let cat = SnapshotCatalog::new();
    let container_omap = ObjectMap::new(OID_FIRST);
    let list = cat.list(&dev, &container_omap).unwrap();
    assert!(list.is_empty());
}

#[test]
fn catalog_list_multiple() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    cat.insert(&dev, &mut alloc, &mut container_omap, &make_record("beta")).unwrap();
    cat.insert(&dev, &mut alloc, &mut container_omap, &make_record("alpha")).unwrap();
    cat.insert(&dev, &mut alloc, &mut container_omap, &make_record("gamma")).unwrap();

    let list = cat.list(&dev, &container_omap).unwrap();
    assert_eq!(list.len(), 3);
    // B-tree key order = byte order = alphabetical
    assert_eq!(list[0].name, "alpha");
    assert_eq!(list[1].name, "beta");
    assert_eq!(list[2].name, "gamma");
}

#[test]
fn catalog_delete_and_verify() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    cat.insert(&dev, &mut alloc, &mut container_omap, &make_record("snap1")).unwrap();

    let removed = cat.delete(&dev, &mut alloc, &mut container_omap, "snap1").unwrap();
    assert_eq!(removed.name, "snap1");

    let result = cat.lookup(&dev, &container_omap, "snap1");
    assert!(matches!(result, Err(SnapshotError::NotFound { .. })));
}

#[test]
fn catalog_delete_nonexistent_fails() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let result = cat.delete(&dev, &mut alloc, &mut container_omap, "nope");
    assert!(matches!(result, Err(SnapshotError::NotFound { .. })));
}

#[test]
fn catalog_persist_and_reload() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    cat.insert(&dev, &mut alloc, &mut container_omap, &make_record("snap1")).unwrap();
    cat.insert(&dev, &mut alloc, &mut container_omap, &make_record("snap2")).unwrap();

    // Save root, create new catalog from that root
    let root = cat.root();
    let cat2 = SnapshotCatalog::with_root(root);
    let s1 = cat2.lookup(&dev, &container_omap, "snap1").unwrap();
    assert_eq!(s1.name, "snap1");
    let s2 = cat2.lookup(&dev, &container_omap, "snap2").unwrap();
    assert_eq!(s2.name, "snap2");
}

// ── Helpers for omap-backed volume ────────────────────────────────

/// Setup an omap-backed volume with a file containing data.
/// Returns everything needed for snapshot testing.
fn setup_omap_volume(total_blocks: u64) -> (
    TempDir, BlockDevice, Allocator, ObjectMap, Superblock, Volume,
) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("snap_omap_test.img");
    let mut dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    for _ in 0..FIRST_DATA_BLOCK + 2 {
        alloc.alloc().unwrap();
    }
    let mut omap = ObjectMap::new(OID_FIRST);
    let vol = Volume::format_with_omap(
        &mut dev, &mut alloc, &mut omap, 1, "test", 0, 0,
    ).unwrap();

    let sb = Superblock::new(
        total_blocks, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );

    (dir, dev, alloc, omap, sb, vol)
}

/// Flush omap and build a superblock reflecting current state.
fn flush_state(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    omap: &mut ObjectMap,
    sb: &mut Superblock,
    vol: &Volume,
) {
    omap.flush(dev, alloc).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.record.used_blocks;
}

// ── Snapshot create tests ─────────────────────────────────────────

#[test]
fn create_snapshot_basic() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, vol) = setup_omap_volume(1000);
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);

    let rec = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();
    assert_eq!(rec.name, "v1");
    assert_eq!(rec.omap_root, sb.omap_root);
    assert_eq!(rec.volume_root, sb.volume_root);
    assert_eq!(rec.next_oid, sb.next_oid);

    // Should be in catalog
    let loaded = cat.lookup(&dev, &container_omap, "v1").unwrap();
    assert_eq!(loaded.name, "v1");
}

#[test]
fn create_snapshot_protects_omap_nodes() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, vol) = setup_omap_volume(1000);
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);

    // Get omap root refcount before snapshot
    let omap_root = omap.root();
    let rc_before = alloc.refcount(omap_root).unwrap();

    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    let rc_after = alloc.refcount(omap_root).unwrap();
    assert!(rc_after > rc_before, "omap root refcount should increase");
}

#[test]
fn create_snapshot_protects_data_blocks() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    // Create a file with data
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let data = b"snapshot test data";
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, data).unwrap();

    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    // Find the file's data block address
    let inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let data_block = inode.extents[0].start;
    let rc_before = alloc.refcount(data_block).unwrap();

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    let rc_after = alloc.refcount(data_block).unwrap();
    assert!(rc_after > rc_before, "data block refcount should increase after snapshot");
}

#[test]
fn create_snapshot_cow_diverges() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    // Create file, write initial data
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"original").unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let inode_before = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let old_data_block = inode_before.extents[0].start;

    // Create snapshot
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Data block now has rc >= 2
    assert!(alloc.refcount(old_data_block).unwrap() >= 2);

    // Modify the file — CoW should allocate a new block
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"modified").unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();

    let inode_after = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let new_data_block = inode_after.extents[0].start;

    // The old data block should still exist (rc decremented but not freed)
    assert_ne!(old_data_block, new_data_block, "CoW should allocate new block");
    assert!(alloc.refcount(old_data_block).unwrap() >= 1, "old block still referenced by snapshot");
}

#[test]
fn create_duplicate_fails() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, vol) = setup_omap_volume(1000);
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);

    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();
    let result = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1);
    assert!(matches!(result, Err(SnapshotError::AlreadyExists { .. })));
}

#[test]
fn create_multiple_snapshots() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    // Create file
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"data").unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let data_block = inode.extents[0].start;

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v2", 1).unwrap();

    // Data block referenced by live + 2 snapshots = rc >= 3
    assert!(alloc.refcount(data_block).unwrap() >= 3);

    let list = cat.list(&dev, &container_omap).unwrap();
    assert_eq!(list.len(), 2);
}

// ── Snapshot open/mount tests ─────────────────────────────────────

#[test]
fn snapshot_open_reads_file_content() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    // Create file with known data
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"hello snapshot").unwrap();
    // Add to root directory so it's findable
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "test.txt", file.id, InodeType::File,
    ).unwrap();

    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    // Create snapshot
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Open snapshot and read file
    let (snap_omap, snap_vol) = snapshot_open(&rec, 0);
    let data = snap_vol.read_at_with_omap(&mut dev, &alloc, &snap_omap, file.id, 0, 14).unwrap();
    assert_eq!(&data, b"hello snapshot");
}

#[test]
fn snapshot_open_sees_pre_modification_data() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    // Create file with v1 data
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"version1").unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    // Snapshot at v1
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Modify file to v2 on live volume
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"version2").unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();

    // Live volume sees v2
    let live_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, file.id, 0, 8).unwrap();
    assert_eq!(&live_data, b"version2");

    // Snapshot still sees v1
    let (snap_omap, snap_vol) = snapshot_open(&rec, 0);
    let snap_data = snap_vol.read_at_with_omap(&mut dev, &alloc, &snap_omap, file.id, 0, 8).unwrap();
    assert_eq!(&snap_data, b"version1");
}

#[test]
fn snapshot_open_lists_directory() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    // Create files in root directory
    let f1 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "alpha.txt", f1.id, InodeType::File,
    ).unwrap();
    let f2 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "beta.txt", f2.id, InodeType::File,
    ).unwrap();

    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    // Create snapshot
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Open snapshot and list root directory
    let (snap_omap, snap_vol) = snapshot_open(&rec, 0);
    let entries = snap_vol.list_dir_entries_with_omap(&mut dev, &snap_omap, ROOT_INODE).unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"alpha.txt"));
    assert!(names.contains(&"beta.txt"));
}

// ── Snapshot delete & exclusive space tests ────────────────────────

#[test]
fn delete_snapshot_basic() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"data").unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let data_block = inode.extents[0].start;

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();
    assert!(alloc.refcount(data_block).unwrap() >= 2);

    // Delete snapshot — refcounts should go back to 1
    let report = snapshot_delete(&dev, &mut alloc, &mut cat, &mut container_omap, "v1").unwrap();
    assert_eq!(alloc.refcount(data_block).unwrap(), 1);
    assert_eq!(report.total_blocks_freed, 0); // blocks still referenced by live volume

    // Catalog should be empty
    assert!(cat.lookup(&dev, &container_omap, "v1").is_err());
}

#[test]
fn delete_frees_diverged_blocks() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"original").unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let old_block = inode.extents[0].start;

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Modify file — CoW diverges, old block now only held by snapshot
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"modified").unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();

    // Old block has rc=1 (only snapshot references it now)
    assert_eq!(alloc.refcount(old_block).unwrap(), 1);

    // Delete snapshot — old block should be freed
    let report = snapshot_delete(&dev, &mut alloc, &mut cat, &mut container_omap, "v1").unwrap();
    assert_eq!(alloc.refcount(old_block).unwrap(), 0);
    assert!(report.total_blocks_freed > 0);
}

#[test]
fn delete_preserves_shared_blocks() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"shared").unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let data_block = inode.extents[0].start;

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v2", 1).unwrap();

    // Data block: live(1) + snap_v1(1) + snap_v2(1) = rc >= 3
    assert!(alloc.refcount(data_block).unwrap() >= 3);

    // Delete v1 — block still has live + v2 references
    snapshot_delete(&dev, &mut alloc, &mut cat, &mut container_omap, "v1").unwrap();
    assert!(alloc.refcount(data_block).unwrap() >= 2);
}

#[test]
fn delete_nonexistent_fails() {
    let (_dir, dev, mut alloc, _omap, _sb, _vol) = setup_omap_volume(1000);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let result = snapshot_delete(&dev, &mut alloc, &mut cat, &mut container_omap, "nope");
    assert!(matches!(result, Err(SnapshotError::NotFound { .. })));
}

#[test]
fn exclusive_space_sole_snapshot() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"exclusive").unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Modify file — CoW diverges, old block now exclusive to snapshot
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"different").unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();

    let (excl_blocks, excl_bytes) = snapshot_exclusive_space(&dev, &alloc, &cat, &container_omap, "v1").unwrap();
    // At least the old data block is exclusive
    assert!(excl_blocks > 0);
    assert_eq!(excl_bytes, excl_blocks * 4096);
}

#[test]
fn exclusive_space_shared_snapshot() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"shared").unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v2", 1).unwrap();

    // No mutations between snapshots — all blocks shared, exclusive should be 0
    let (excl_blocks, _) = snapshot_exclusive_space(&dev, &alloc, &cat, &container_omap, "v1").unwrap();
    assert_eq!(excl_blocks, 0, "no exclusive blocks when another snapshot shares everything");
}

#[test]
fn delete_then_create_same_name() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, vol) = setup_omap_volume(1000);
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();
    snapshot_delete(&dev, &mut alloc, &mut cat, &mut container_omap, "v1").unwrap();
    // Should succeed — name is free again
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();
    assert!(cat.lookup(&dev, &container_omap, "v1").is_ok());
}

// ── Per-volume snapshot tests (B7) ──────────────────────────────────

#[test]
fn snapshot_record_roundtrip_with_volume_id() {
    let rec = SnapshotRecord {
        name: "per_vol_snap".to_string(),
        created: 1_700_000_000_000_000_000,
        omap_root: 100,
        volume_root: 200,
        next_oid: 50,
        next_inode_id: 64,
        used_blocks: 10,
        volume_id: 7,
        locked: 0,
    };
    let bytes = rec.to_bytes();
    let restored = SnapshotRecord::from_bytes(&bytes).unwrap();
    assert_eq!(restored.name, "per_vol_snap");
    assert_eq!(restored.volume_id, 7);
    assert_eq!(restored.omap_root, 100);
    assert_eq!(restored.used_blocks, 10);
}

#[test]
fn snapshot_record_backward_compat_volume_id() {
    // Simulate old-format record (without volume_id field).
    let rec = SnapshotRecord {
        name: "old_snap".to_string(),
        created: 1_700_000_000_000_000_000,
        omap_root: 100,
        volume_root: 200,
        next_oid: 50,
        next_inode_id: 64,
        used_blocks: 10,
        volume_id: 1,
        locked: 0,
    };
    let full_bytes = rec.to_bytes();
    // Strip the last 8 bytes (volume_id) to simulate old format.
    let old_bytes = &full_bytes[..full_bytes.len() - 8];

    let restored = SnapshotRecord::from_bytes(old_bytes).unwrap();
    assert_eq!(restored.name, "old_snap");
    assert_eq!(restored.volume_id, 1, "old records default to volume_id=1");
    assert_eq!(restored.omap_root, 100);
}

#[test]
fn snapshot_create_captures_volume_id() {
    let (_dir, mut dev, mut alloc) = setup(1000);
    let mut omap = ObjectMap::new(1);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    vol.sync_record();

    let mut sb = Superblock::new(1000, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "snap1", 1).unwrap();
    assert_eq!(rec.volume_id, 1);
    assert_eq!(rec.omap_root, omap.root());
}

#[test]
fn snapshot_open_uses_volume_id() {
    let rec = SnapshotRecord {
        name: "vol5_snap".to_string(),
        created: 1_700_000_000_000_000_000,
        omap_root: 100,
        volume_root: 200,
        next_oid: 50,
        next_inode_id: 64,
        used_blocks: 10,
        volume_id: 5,
        locked: 0,
    };
    let (_omap, vol) = snapshot_open(&rec, 0);
    assert_eq!(vol.volume_id(), 5, "snapshot_open must use record.volume_id");
    assert_eq!(vol.used_blocks(), 10);
}

#[test]
fn snapshot_create_non_default_volume_id() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, vol) = setup_omap_volume(1000);
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);

    // Create snapshot with volume_id=3 (non-default).
    let rec = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "vol3_snap", 3).unwrap();
    assert_eq!(rec.volume_id, 3);
    assert_eq!(rec.name, "vol3_snap");

    // Verify it persists in catalog.
    let loaded = cat.lookup(&dev, &container_omap, "vol3_snap").unwrap();
    assert_eq!(loaded.volume_id, 3);
}

#[test]
fn snapshot_list_filters_by_volume_id() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, vol) = setup_omap_volume(1000);
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);

    // Create snapshots for different volumes.
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "vol1_snap", 1).unwrap();
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "vol2_snap", 2).unwrap();
    snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "vol1_snap2", 1).unwrap();

    // List all.
    let all = cat.list(&dev, &container_omap).unwrap();
    assert_eq!(all.len(), 3);

    // Filter by volume_id=1.
    let vol1: Vec<_> = all.iter().filter(|s| s.volume_id == 1).collect();
    assert_eq!(vol1.len(), 2);

    // Filter by volume_id=2.
    let vol2: Vec<_> = all.iter().filter(|s| s.volume_id == 2).collect();
    assert_eq!(vol2.len(), 1);
    assert_eq!(vol2[0].name, "vol2_snap");
}

// ── snapshot_diff tests ──────────────────────────────────────────────

#[test]
fn snapshot_diff_no_changes() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    // Create a file
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"stable").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "stable.txt", file.id, InodeType::File,
    ).unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    // Take two snapshots of the same state (no modifications between them)
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec_a = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "snap_a", 1).unwrap();
    let rec_b = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "snap_b", 1).unwrap();

    let diff = snapshot_diff(&dev, &rec_a, &rec_b).unwrap();
    assert!(diff.is_empty(), "same state should produce empty diff");
}

#[test]
fn snapshot_diff_modified_file() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    // Create a file and snapshot
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"version1").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "data.txt", file.id, InodeType::File,
    ).unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec_a = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Modify the file (different size + timestamp)
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"version2-longer").unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let rec_b = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v2", 1).unwrap();

    let diff = snapshot_diff(&dev, &rec_a, &rec_b).unwrap();
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].inode_id, file.id);
    assert_eq!(diff[0].change, ChangeType::Modified);
    assert_eq!(diff[0].name, "/data.txt");
    assert_eq!(diff[0].old_size, Some(8));   // "version1" = 8 bytes
    assert_eq!(diff[0].new_size, Some(15));  // "version2-longer" = 15 bytes
}

#[test]
fn snapshot_diff_added_and_deleted() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_omap_volume(1000);

    // Create file A in snap_a
    let file_a = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file_a.id, b"aaa").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "a.txt", file_a.id, InodeType::File,
    ).unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec_a = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Delete file A, create file B
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "a.txt").unwrap();
    vol.delete_inode_with_omap(&mut dev, &mut alloc, &mut omap, file_a.id).unwrap();
    let file_b = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file_b.id, b"bbbbb").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "b.txt", file_b.id, InodeType::File,
    ).unwrap();
    flush_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let rec_b = snapshot_create(&dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v2", 1).unwrap();

    let diff = snapshot_diff(&dev, &rec_a, &rec_b).unwrap();

    // Should have at least the added file (b.txt)
    // Note: "a.txt" may or may not appear as Deleted depending on whether
    // the inode was truly removed from the tree vs just unlinked.
    // The inode is unlinked (removed from dir + inode tree when link_count=0),
    // so it should appear as Deleted.
    let added: Vec<_> = diff.iter().filter(|e| e.change == ChangeType::Added).collect();
    let deleted: Vec<_> = diff.iter().filter(|e| e.change == ChangeType::Deleted).collect();

    assert!(!added.is_empty(), "should have at least one Added entry");
    // Check the added file
    let b_entry = added.iter().find(|e| e.inode_id == file_b.id);
    assert!(b_entry.is_some(), "file_b should appear as Added");
    assert_eq!(b_entry.unwrap().name, "/b.txt");
    assert_eq!(b_entry.unwrap().new_size, Some(5));

    // Check the deleted file
    let a_entry = deleted.iter().find(|e| e.inode_id == file_a.id);
    assert!(a_entry.is_some(), "file_a should appear as Deleted");
    assert_eq!(a_entry.unwrap().name, "/a.txt");
    assert_eq!(a_entry.unwrap().old_size, Some(3));

    // Verify sorted by inode_id
    for w in diff.windows(2) {
        assert!(w[0].inode_id < w[1].inode_id, "output must be sorted by inode_id");
    }
}

/// A pinned snapshot must survive every deletion path, including the one that
/// runs without anyone deciding: a mounted filesystem prunes its own
/// auto-snapshots oldest-first, with no confirmation, and there was no way to
/// keep one.
#[test]
fn a_locked_snapshot_cannot_be_deleted_until_it_is_unlocked() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("locked.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();
    crate::fuse_fs::populate_test_data(img).unwrap();

    let mut dev = BlockDevice::open(&path).unwrap();
    let mut sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    let mut container_omap = crate::fuse_fs::load_container_omap(&sb);
    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let vol = crate::volume::Volume::open_versioned(record, sb.sampling_factor);
    sb.volume_root = vol.inode_tree_root();

    let mut catalog = if sb.snapshot_catalog_root != 0 {
        SnapshotCatalog::with_root(sb.snapshot_catalog_root)
    } else {
        SnapshotCatalog::new()
    };
    snapshot_create(&dev, &mut alloc, &mut omap, &sb, &mut catalog,
                    &mut container_omap, "keepme", 1).unwrap();
    sb.snapshot_catalog_root = catalog.root();

    // Unlocked: deletable, so the test is not passing for the wrong reason.
    assert!(catalog.lookup(&dev, &container_omap, "keepme").unwrap().locked == 0);

    snapshot_set_lock(&dev, &mut alloc, &mut catalog, &mut container_omap, "keepme", true).unwrap();
    assert_eq!(catalog.lookup(&dev, &container_omap, "keepme").unwrap().locked, 1);

    let err = snapshot_delete(&dev, &mut alloc, &mut catalog, &mut container_omap, "keepme")
        .expect_err("a locked snapshot was deleted");
    assert!(format!("{}", err).contains("locked"), "unexpected error: {}", err);
    assert!(catalog.lookup(&dev, &container_omap, "keepme").is_ok(),
        "the failed delete removed it anyway");

    snapshot_set_lock(&dev, &mut alloc, &mut catalog, &mut container_omap, "keepme", false).unwrap();
    snapshot_delete(&dev, &mut alloc, &mut catalog, &mut container_omap, "keepme").unwrap();
    assert!(catalog.lookup(&dev, &container_omap, "keepme").is_err());
}

/// The field was appended, so a record written before it existed reads back
/// unlocked rather than failing to parse.
#[test]
fn a_record_written_without_the_lock_field_reads_back_unlocked() {
    let full = SnapshotRecord {
        name: "s".to_string(), created: 7, omap_root: 8, volume_root: 9,
        next_oid: 10, next_inode_id: 11, used_blocks: 12, volume_id: 1, locked: 1,
    };
    let bytes = full.to_bytes();
    let round = SnapshotRecord::from_bytes(&bytes).unwrap();
    assert_eq!(round.locked, 1);

    // Truncate the appended field, the way an older writer left it.
    let legacy = &bytes[..bytes.len() - 8];
    let old = SnapshotRecord::from_bytes(legacy).unwrap();
    assert_eq!(old.locked, 0, "a pre-lock record must read back unlocked");
    assert_eq!(old.volume_id, 1);
    assert_eq!(old.used_blocks, 12);
}
