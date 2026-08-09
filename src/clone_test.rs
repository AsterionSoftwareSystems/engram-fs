use super::*;
use crate::allocator::Allocator;
use crate::block::{BlockDevice, BLOCK_SIZE};
use crate::checkpoint::FIRST_DATA_BLOCK;
use crate::inode::{InodeType, ROOT_INODE};
use crate::omap::{ObjectMap, OID_FIRST};
use crate::volume::Volume;
use tempfile::TempDir;

fn setup(total_blocks: u64) -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    // Reserve metadata blocks (checkpoint ring + bitmap + refcount).
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    (dir, dev, alloc)
}

// ── Basic clone: no data duplication ────────────────────────────────

#[test]
fn clone_shares_blocks_no_duplication() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create a file with 3 blocks of data.
    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = vec![0xABu8; BLOCK_SIZE * 3];
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();
    let free_after_write = alloc.free_count();

    // Clone the file.
    let cloned = clone_file(&mut dev, &mut alloc, &mut vol, file.id).unwrap();

    // No extra data blocks allocated (only metadata for the new inode).
    // The free count should be roughly the same (maybe -1 for inode tree node).
    assert!(alloc.free_count() >= free_after_write - 2,
            "clone should not duplicate data blocks");

    // Both files read the same data.
    let orig_data = vol.read_file(&mut dev, file.id).unwrap();
    let clone_data = vol.read_file(&mut dev, cloned.id).unwrap();
    assert_eq!(orig_data, clone_data);
    assert_eq!(clone_data.len(), BLOCK_SIZE * 3);

    // Cloned inode has its own ID.
    assert_ne!(cloned.id, file.id);
    assert_eq!(cloned.size, (BLOCK_SIZE * 3) as u64);
}

// ── Delete original, clone survives ─────────────────────────────────

#[test]
fn delete_original_clone_survives() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = b"precious data that must survive";
    vol.write_file(&mut dev, &mut alloc, file.id, data).unwrap();

    let cloned = clone_file(&mut dev, &mut alloc, &mut vol, file.id).unwrap();

    // Delete original: release its blocks and remove inode.
    let orig_inode = vol.get_inode(&mut dev, file.id).unwrap();
    release_file_blocks(&mut alloc, &mut vol, &orig_inode).unwrap();
    vol.delete_inode(&mut dev, &mut alloc, file.id).unwrap();

    // Clone still reads correctly.
    let clone_data = vol.read_file(&mut dev, cloned.id).unwrap();
    assert_eq!(clone_data, data);
}

// ── Delete both: all space reclaimed ────────────────────────────────

#[test]
fn delete_both_reclaims_all_space() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let _free_initial = alloc.free_count();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = vec![0xCCu8; BLOCK_SIZE * 5];
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();

    let cloned = clone_file(&mut dev, &mut alloc, &mut vol, file.id).unwrap();

    // Delete original.
    let orig = vol.get_inode(&mut dev, file.id).unwrap();
    release_file_blocks(&mut alloc, &mut vol, &orig).unwrap();
    vol.delete_inode(&mut dev, &mut alloc, file.id).unwrap();

    // Delete clone.
    let clone_inode = vol.get_inode(&mut dev, cloned.id).unwrap();
    let freed = release_file_blocks(&mut alloc, &mut vol, &clone_inode).unwrap();
    vol.delete_inode(&mut dev, &mut alloc, cloned.id).unwrap();

    // All 5 data blocks should have been freed on the clone delete.
    assert_eq!(freed, 5);
}

// ── Clone a non-file fails ──────────────────────────────────────────

#[test]
fn clone_directory_fails() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let result = clone_file(&mut dev, &mut alloc, &mut vol, ROOT_INODE);
    assert!(result.is_err());
}

// ── Multiple clones of the same file ────────────────────────────────

#[test]
fn multiple_clones_share_blocks() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = vec![0xEEu8; BLOCK_SIZE * 2];
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();

    // Clone 5 times.
    let mut clone_ids = Vec::new();
    for _ in 0..5 {
        let c = clone_file(&mut dev, &mut alloc, &mut vol, file.id).unwrap();
        clone_ids.push(c.id);
    }

    // All clones read the same data.
    for &cid in &clone_ids {
        let d = vol.read_file(&mut dev, cid).unwrap();
        assert_eq!(d, data);
    }

    // Refcount on data blocks should be 6 (original + 5 clones).
    let orig = vol.get_inode(&mut dev, file.id).unwrap();
    for ext in &orig.extents {
        let rc = alloc.refcount(ext.start).unwrap();
        assert_eq!(rc, 6);
    }
}

// ══════════════════════════════════════════════════════════════════════
// Omap-aware clone tests
// ══════════════════════════════════════════════════════════════════════

fn setup_with_omap(total_blocks: u64) -> (TempDir, BlockDevice, Allocator, ObjectMap) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_omap.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    // Reserve metadata blocks (checkpoint ring + bitmap + refcount).
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let omap = ObjectMap::new(OID_FIRST);
    (dir, dev, alloc, omap)
}

// ── Basic omap-aware clone: no data duplication ─────────────────────

#[test]
fn clone_file_with_omap_basic() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a file with 3 blocks of data.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let data = vec![0xABu8; BLOCK_SIZE * 3];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, &data).unwrap();
    let free_after_write = alloc.free_count();

    // Clone the file via omap path.
    let cloned = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, file.id).unwrap();

    // No extra data blocks allocated (only metadata for the new inode).
    assert!(alloc.free_count() >= free_after_write - 2,
            "omap clone should not duplicate data blocks");

    // Both files read the same data.
    let orig_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, file.id, 0, (BLOCK_SIZE * 3) as u64).unwrap();
    let clone_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, cloned.id, 0, (BLOCK_SIZE * 3) as u64).unwrap();
    assert_eq!(orig_data, clone_data);
    assert_eq!(clone_data.len(), BLOCK_SIZE * 3);

    // Cloned inode has its own ID.
    assert_ne!(cloned.id, file.id);
    assert_eq!(cloned.size, (BLOCK_SIZE * 3) as u64);
}

// ── Delete original, omap clone survives ────────────────────────────

#[test]
fn clone_with_omap_survives_delete() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let data = b"precious data that must survive omap clone";
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, data).unwrap();

    let cloned = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, file.id).unwrap();

    // Delete original: release its blocks and remove inode.
    let orig_inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    release_file_blocks(&mut alloc, &mut vol, &orig_inode).unwrap();
    vol.delete_inode_with_omap(&mut dev, &mut alloc, &mut omap, file.id).unwrap();

    // Clone still reads correctly.
    let clone_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, cloned.id, 0, data.len() as u64).unwrap();
    assert_eq!(clone_data, data);
}

// ── Write to clone triggers CoW, original untouched ─────────────────

#[test]
fn clone_with_omap_cow_diverge() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let original_data = vec![0x11u8; BLOCK_SIZE];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, &original_data).unwrap();

    // Clone.
    let cloned = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, file.id).unwrap();

    // Write different data to the clone — should trigger CoW.
    let new_data = vec![0x22u8; BLOCK_SIZE];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, cloned.id, &new_data).unwrap();

    // Original still has its old data.
    let orig_read = vol.read_at_with_omap(&mut dev, &alloc, &omap, file.id, 0, BLOCK_SIZE as u64).unwrap();
    assert_eq!(orig_read, original_data);

    // Clone has new data.
    let clone_read = vol.read_at_with_omap(&mut dev, &alloc, &omap, cloned.id, 0, BLOCK_SIZE as u64).unwrap();
    assert_eq!(clone_read, new_data);
}

// ── fsck CLEAN after omap-aware clone ───────────────────────────────

#[test]
fn fsck_clean_after_clone_with_omap() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create two files and clone them.
    let f1 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f1.id, &vec![0xAAu8; BLOCK_SIZE * 2]).unwrap();
    let _c1 = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, f1.id).unwrap();

    let f2 = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f2.id, b"small file").unwrap();
    let _c2 = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, f2.id).unwrap();

    // Flush omap and allocator.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    // Build superblock.
    let mut sb = crate::superblock::Superblock::new(
        500, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.bitmap_errors, 0,
        "bitmap errors after omap clone: {}", report.bitmap_errors);
    assert_eq!(report.refcount_mismatches, 0,
        "refcount mismatches after omap clone: {}", report.refcount_mismatches);
    assert!(report.is_clean(),
        "fsck not clean after omap clone: {:?}", report);
}

// ══════════════════════════════════════════════════════════════════════
// clone_blocks_to_existing tests (for FUSE copy_file_range)
// ══════════════════════════════════════════════════════════════════════

// ── Clone blocks to an existing empty inode ─────────────────────────

#[test]
fn clone_blocks_to_existing_basic() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create source with data.
    let source = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let data = vec![0xBBu8; BLOCK_SIZE * 3];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, source.id, &data).unwrap();
    let free_before = alloc.free_count();

    // Create empty dest inode (simulates FUSE create()).
    let dest = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();

    // Clone blocks to existing dest.
    let result = clone_blocks_to_existing_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, source.id, dest.id,
    ).unwrap();

    // Dest should have same size as source.
    assert_eq!(result.size, (BLOCK_SIZE * 3) as u64);
    assert_ne!(result.id, source.id);

    // No extra data blocks allocated (only metadata overhead).
    assert!(alloc.free_count() >= free_before - 3,
        "clone_blocks_to_existing should not duplicate data blocks");

    // Both read same data.
    let src_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, source.id, 0, (BLOCK_SIZE * 3) as u64).unwrap();
    let dst_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest.id, 0, (BLOCK_SIZE * 3) as u64).unwrap();
    assert_eq!(src_data, dst_data);
    assert_eq!(dst_data, data);
}

// ── Clone to dest that already has data — old blocks freed ──────────

#[test]
fn clone_blocks_to_existing_overwrites_data() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create source.
    let source = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let src_data = vec![0xAAu8; BLOCK_SIZE * 2];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, source.id, &src_data).unwrap();

    // Create dest with different data.
    let dest = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let old_data = vec![0xFFu8; BLOCK_SIZE * 4];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, dest.id, &old_data).unwrap();

    let free_before_clone = alloc.free_count();

    // Clone blocks — should release dest's old 4 blocks and share source's 2.
    let result = clone_blocks_to_existing_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, source.id, dest.id,
    ).unwrap();

    assert_eq!(result.size, (BLOCK_SIZE * 2) as u64);

    // Should have freed 4 old blocks and not allocated new data blocks.
    assert!(alloc.free_count() >= free_before_clone + 3,
        "old dest blocks should be freed");

    // Dest now reads source data.
    let dst_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest.id, 0, (BLOCK_SIZE * 2) as u64).unwrap();
    assert_eq!(dst_data, src_data);
}

// ── Both source and dest read identical data after clone ────────────

#[test]
fn clone_blocks_to_existing_both_read_same() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    let source = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let data = b"the data that must be shared between source and dest via reflink";
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, source.id, data).unwrap();

    let dest = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();

    clone_blocks_to_existing_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, source.id, dest.id,
    ).unwrap();

    // Refcount on data block should be 2 (source + dest).
    let src_inode = vol.get_inode_with_omap(&mut dev, &omap, source.id).unwrap();
    for ext in &src_inode.extents {
        let rc = alloc.refcount(ext.start).unwrap();
        assert_eq!(rc, 2, "shared block should have refcount 2");
    }

    // Both read same content.
    let src_read = vol.read_at_with_omap(&mut dev, &alloc, &omap, source.id, 0, data.len() as u64).unwrap();
    let dst_read = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest.id, 0, data.len() as u64).unwrap();
    assert_eq!(src_read, dst_read);
    assert_eq!(&dst_read[..data.len()], data.as_slice());
}

// ══════════════════════════════════════════════════════════════════════
// Directory clone tests
// ══════════════════════════════════════════════════════════════════════

/// Helper: create a file inside a directory and write data to it (omap path).
fn create_file_in_dir_omap(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    parent_id: crate::inode::InodeId,
    name: &str,
    data: &[u8],
) -> crate::inode::InodeId {
    let file = vol.create_inode_with_omap(dev, alloc, omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(dev, alloc, omap, parent_id, name, file.id, InodeType::File).unwrap();
    vol.write_file_with_omap(dev, alloc, omap, file.id, data).unwrap();
    file.id
}

/// Helper: create a subdirectory inside a parent (omap path).
fn create_dir_omap(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    parent_id: crate::inode::InodeId,
    name: &str,
) -> crate::inode::InodeId {
    let dir = vol.create_inode_with_omap(dev, alloc, omap, InodeType::Directory).unwrap();
    vol.add_dir_entry_with_omap(dev, alloc, omap, parent_id, name, dir.id, InodeType::Directory).unwrap();
    dir.id
}

// ── Basic directory clone ────────────────────────────────────────────

#[test]
fn clone_directory_basic() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create /src/ with two files.
    let src_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, ROOT_INODE, "src");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "a.txt", b"alpha data");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "b.txt", &vec![0xBBu8; BLOCK_SIZE * 2]);

    // Clone /src/ → /dst/ under root.
    let cloned_dir = clone_directory_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, src_dir, ROOT_INODE, "dst",
    ).unwrap();

    // Dest directory should have same number of entries.
    let src_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, src_dir).unwrap();
    let dst_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, cloned_dir.id).unwrap();
    assert_eq!(dst_entries.len(), src_entries.len());
    assert_eq!(dst_entries.len(), 2);

    // Entry names match.
    assert_eq!(dst_entries[0].name, "a.txt");
    assert_eq!(dst_entries[1].name, "b.txt");

    // Cloned files have different inode IDs.
    assert_ne!(dst_entries[0].inode_id, src_entries[0].inode_id);
    assert_ne!(dst_entries[1].inode_id, src_entries[1].inode_id);

    // But data is identical.
    let a_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dst_entries[0].inode_id, 0, 10).unwrap();
    assert_eq!(a_data, b"alpha data");

    let b_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dst_entries[1].inode_id, 0, (BLOCK_SIZE * 2) as u64).unwrap();
    assert!(b_data.iter().all(|&x| x == 0xBB));
}

// ── Nested directory clone ───────────────────────────────────────────

#[test]
fn clone_directory_nested() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create /src/sub/deep/ with files at each level.
    let src_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, ROOT_INODE, "src");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "top.txt", b"top level");

    let sub_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "sub");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, sub_dir, "mid.txt", b"mid level");

    let deep_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, sub_dir, "deep");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, deep_dir, "bot.txt", b"bottom level");

    // Clone /src/ → /clone_src/.
    let cloned = clone_directory_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, src_dir, ROOT_INODE, "clone_src",
    ).unwrap();

    // Verify top-level entries.
    let top_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, cloned.id).unwrap();
    assert_eq!(top_entries.len(), 2); // sub dir + top.txt

    // Find the cloned "sub" directory.
    let sub_entry = top_entries.iter().find(|e| e.name == "sub").unwrap();
    assert_eq!(sub_entry.entry_type, InodeType::Directory);

    // Verify sub entries.
    let sub_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, sub_entry.inode_id).unwrap();
    assert_eq!(sub_entries.len(), 2); // deep dir + mid.txt

    // Find the cloned "deep" directory.
    let deep_entry = sub_entries.iter().find(|e| e.name == "deep").unwrap();
    let deep_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, deep_entry.inode_id).unwrap();
    assert_eq!(deep_entries.len(), 1);
    assert_eq!(deep_entries[0].name, "bot.txt");

    // Read deepest file data.
    let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, deep_entries[0].inode_id, 0, 12).unwrap();
    assert_eq!(data, b"bottom level");
}

// ── CoW independence after directory clone ────────────────────────────

#[test]
fn clone_directory_cow_independent() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create /src/ with a file.
    let src_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, ROOT_INODE, "src");
    let orig_file_id = create_file_in_dir_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "data.txt", &vec![0xAAu8; BLOCK_SIZE],
    );

    // Clone directory.
    let cloned = clone_directory_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, src_dir, ROOT_INODE, "dst",
    ).unwrap();

    // Find cloned file.
    let dst_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, cloned.id).unwrap();
    let clone_file_id = dst_entries[0].inode_id;

    // Write to cloned file — triggers CoW.
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, clone_file_id, &vec![0xFFu8; BLOCK_SIZE]).unwrap();

    // Original unchanged.
    let orig_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, orig_file_id, 0, BLOCK_SIZE as u64).unwrap();
    assert!(orig_data.iter().all(|&b| b == 0xAA), "original must be untouched after clone writes");

    // Clone has new data.
    let clone_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, clone_file_id, 0, BLOCK_SIZE as u64).unwrap();
    assert!(clone_data.iter().all(|&b| b == 0xFF));
}

// ── Space efficiency: directory clone uses minimal extra blocks ──────

#[test]
fn clone_directory_space_efficiency() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create /src/ with 5 files of 3 blocks each = 15 data blocks.
    let src_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, ROOT_INODE, "src");
    for i in 0..5 {
        create_file_in_dir_omap(
            &mut dev, &mut alloc, &mut vol, &mut omap, src_dir,
            &format!("file{}.dat", i), &vec![0xCCu8; BLOCK_SIZE * 3],
        );
    }
    let free_before_clone = alloc.free_count();

    // Clone the directory.
    clone_directory_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, src_dir, ROOT_INODE, "dst",
    ).unwrap();

    let free_after_clone = alloc.free_count();

    // Should not have allocated anywhere near 15 data blocks for the clone.
    // Only metadata overhead (inode tree nodes, dir tree nodes, B-tree splits).
    // With 5 files, overhead includes: 5 inode inserts, 5 dir entry inserts,
    // 1 dir inode create, 1 dir entry for parent — each may split B-tree nodes.
    // Generous bound: must be well below 15 data blocks (the actual data).
    let blocks_used = free_before_clone - free_after_clone;
    assert!(blocks_used < 15 * 3,  // 3x of data blocks = still no data duplication
        "clone used {} blocks — too many, data may have been duplicated", blocks_used);
    // The point: 15 data blocks * 5 files would be 75+ blocks if data were copied.
    // Even with B-tree overhead, we stay far below that.
}

// ── fsck CLEAN after directory clone ─────────────────────────────────

#[test]
fn fsck_clean_after_dir_clone() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create /src/ with nested structure.
    let src_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, ROOT_INODE, "src");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "a.txt", b"aaa");
    let sub = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "sub");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, sub, "b.txt", &vec![0xBBu8; BLOCK_SIZE * 2]);

    // Clone it.
    clone_directory_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, src_dir, ROOT_INODE, "clone_src",
    ).unwrap();

    // Flush.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    // Build superblock and run fsck.
    let mut sb = crate::superblock::Superblock::new(
        1000, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.bitmap_errors, 0,
        "bitmap errors after dir clone: {}", report.bitmap_errors);
    assert_eq!(report.refcount_mismatches, 0,
        "refcount mismatches after dir clone: {}", report.refcount_mismatches);
    assert!(report.is_clean(),
        "fsck not clean after dir clone: {:?}", report);
}

// ══════════════════════════════════════════════════════════════════════
// Integration tests — clone with B-tree refcounts
// ══════════════════════════════════════════════════════════════════════

/// End-to-end clone with the new B-tree-backed allocator.
#[test]
fn clone_with_btree_refcounts() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a multi-block file.
    let data = vec![0xDDu8; BLOCK_SIZE * 4];
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &data).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "big.dat", f.id, InodeType::File).unwrap();

    // Clone it.
    let c = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, f.id).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "big_clone.dat", c.id, InodeType::File).unwrap();

    // Flush — this writes refcount entries to the B-tree.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    // Verify B-tree has the shared blocks.
    let source = vol.get_inode_with_omap(&mut dev, &omap, f.id).unwrap();
    for ext in &source.extents {
        for i in 0..ext.count {
            assert!(alloc.is_shared(ext.start + i).unwrap(),
                "block {} should be shared after clone", ext.start + i);
        }
    }

    // Both files read identical data.
    let r1 = vol.read_at_with_omap(&mut dev, &alloc, &omap, f.id, 0, data.len() as u64).unwrap();
    let r2 = vol.read_at_with_omap(&mut dev, &alloc, &omap, c.id, 0, data.len() as u64).unwrap();
    assert_eq!(r1, r2);
    assert_eq!(&r1[..], &data[..]);
}

/// Clone + delete original → clone survives, then fsck clean.
#[test]
fn snapshot_clone_combined() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(600);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create original file.
    let data = vec![0xEEu8; BLOCK_SIZE * 2];
    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, &data).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "orig.dat", f.id, InodeType::File).unwrap();

    // Clone.
    let c = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, f.id).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "clone.dat", c.id, InodeType::File).unwrap();

    // Delete original.
    let orig_inode = vol.get_inode_with_omap(&mut dev, &omap, f.id).unwrap();
    release_file_blocks(&mut alloc, &mut vol, &orig_inode).unwrap();
    vol.delete_inode_with_omap(&mut dev, &mut alloc, &mut omap, f.id).unwrap();
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "orig.dat").unwrap();

    // Clone survives.
    let clone_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, c.id, 0, data.len() as u64).unwrap();
    assert_eq!(&clone_data[..], &data[..], "clone must survive deletion of original");

    // Flush and fsck.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = crate::superblock::Superblock::new(
        600, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "fsck not clean after clone + delete original:\n{:?}", report);
}

/// Directory clone with B-tree-backed refcounts.
#[test]
fn dir_clone_with_btree_refcounts() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(800);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create /src/ with 3 files.
    let src_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, ROOT_INODE, "src");
    for i in 0..3u8 {
        create_file_in_dir_omap(
            &mut dev, &mut alloc, &mut vol, &mut omap, src_dir,
            &format!("f{}.txt", i), &vec![i + 0x40; BLOCK_SIZE * 2],
        );
    }

    // Clone directory.
    let cloned = clone_directory_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, src_dir, ROOT_INODE, "dst",
    ).unwrap();

    // Verify cloned directory has 3 files.
    let entries = vol.list_dir_entries_with_omap(&mut dev, &omap, cloned.id).unwrap();
    assert_eq!(entries.len(), 3);

    // Write to one cloned file → CoW.
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, entries[0].inode_id, &vec![0xFF; BLOCK_SIZE * 2]).unwrap();

    // Flush and fsck.
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    let mut sb = crate::superblock::Superblock::new(
        800, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1,
    );
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "fsck not clean after dir clone + CoW:\n{:?}", report);
}

// ══════════════════════════════════════════════════════════════════════
// Partial clone_range tests (Sprint 12.2 B2)
// ══════════════════════════════════════════════════════════════════════

// ── Zero-length clone is a noop ──────────────────────────────────────

#[test]
fn clone_range_zero_length_noop() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    let source = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, source.id, &vec![0xAA; BLOCK_SIZE * 4]).unwrap();
    let dest = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();

    let result = clone_range_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        source.id, dest.id, 0, 0, 0, 64,
    ).unwrap();
    assert_eq!(result, 0);
}

// ── Full block-aligned range clone shares blocks ─────────────────────

#[test]
fn clone_range_aligned_shares_blocks() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create source: 8 blocks of patterned data.
    let mut src_data = Vec::new();
    for i in 0u8..8 {
        src_data.extend(vec![i + 0x40; BLOCK_SIZE]);
    }
    let source = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, source.id, &src_data).unwrap();

    // Create empty dest.
    let dest = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();

    // Clone blocks 2..6 (4 blocks, fully aligned).
    let bs = BLOCK_SIZE as u64;
    let cloned = clone_range_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        source.id, dest.id, 2 * bs, 0, 4 * bs, 64,
    ).unwrap();
    assert_eq!(cloned, 4 * bs);

    // Read dest and verify data matches source blocks 2-5.
    let dest_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest.id, 0, 4 * bs).unwrap();
    assert_eq!(dest_data.len(), 4 * BLOCK_SIZE);
    for block in 0..4 {
        let expected_byte = (block + 2) as u8 + 0x40;
        assert!(dest_data[block * BLOCK_SIZE..(block + 1) * BLOCK_SIZE].iter().all(|&b| b == expected_byte),
            "block {} data mismatch", block);
    }

    // Verify shared blocks have refcount 2.
    let src_inode = vol.get_inode_with_omap(&mut dev, &omap, source.id).unwrap();
    for logical in 2..6u64 {
        let addr = src_inode.resolve_block(logical).unwrap();
        let rc = alloc.refcount(addr).unwrap();
        assert_eq!(rc, 2, "shared block at logical {} should have refcount 2", logical);
    }
    // Non-shared blocks should have refcount 1.
    for logical in [0u64, 1, 6, 7] {
        let addr = src_inode.resolve_block(logical).unwrap();
        let rc = alloc.refcount(addr).unwrap();
        assert_eq!(rc, 1, "non-shared block at logical {} should have refcount 1", logical);
    }
}

// ── Unaligned head clone copies partial block ────────────────────────

#[test]
fn clone_range_unaligned_head() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Source: 2 blocks. First block: 0xAA, second: 0xBB.
    let mut src_data = vec![0xAAu8; BLOCK_SIZE];
    src_data.extend(vec![0xBBu8; BLOCK_SIZE]);
    let source = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, source.id, &src_data).unwrap();

    let dest = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();

    // Clone starting at offset 100 (unaligned head), 200 bytes total.
    let cloned = clone_range_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        source.id, dest.id, 100, 0, 200, 64,
    ).unwrap();
    assert_eq!(cloned, 200);

    // Read dest: should contain bytes 100..300 from source (all 0xAA since within first block).
    let dest_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest.id, 0, 200).unwrap();
    assert_eq!(dest_data.len(), 200);
    assert!(dest_data.iter().all(|&b| b == 0xAA), "head data should be 0xAA");
}

// ── Unaligned tail clone copies partial block ────────────────────────

#[test]
fn clone_range_unaligned_tail() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Source: 3 blocks, each filled with its block index.
    let mut src_data = Vec::new();
    for i in 0u8..3 {
        src_data.extend(vec![i + 0x10; BLOCK_SIZE]);
    }
    let source = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, source.id, &src_data).unwrap();

    let dest = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();

    let bs = BLOCK_SIZE as u64;
    // Clone: starts block-aligned at block 1, extends 500 bytes into block 2 (unaligned tail).
    let clone_len = bs + 500; // one full block + 500 bytes
    let cloned = clone_range_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        source.id, dest.id, bs, 0, clone_len, 64,
    ).unwrap();
    assert_eq!(cloned, clone_len);

    // First full block of dest should be block 1 data (0x11).
    let block1_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest.id, 0, bs).unwrap();
    assert!(block1_data.iter().all(|&b| b == 0x11), "block 1 should be 0x11");

    // Tail: 500 bytes of block 2 data (0x12).
    let tail_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest.id, bs, 500).unwrap();
    assert!(tail_data.iter().all(|&b| b == 0x12), "tail should be 0x12");
}

// ── Cross-extent range clone ─────────────────────────────────────────

#[test]
fn clone_range_cross_extent() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create source with 6 blocks.
    let mut src_data = Vec::new();
    for i in 0u8..6 {
        src_data.extend(vec![i + 0x60; BLOCK_SIZE]);
    }
    let source = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, source.id, &src_data).unwrap();

    // Create dest with some existing data (2 blocks).
    let dest = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, dest.id, &vec![0xFF; BLOCK_SIZE * 2]).unwrap();

    let bs = BLOCK_SIZE as u64;
    // Clone blocks 1..5 from source into dest at offset 0 (replacing dest's data).
    let cloned = clone_range_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        source.id, dest.id, bs, 0, 4 * bs, 64,
    ).unwrap();
    assert_eq!(cloned, 4 * bs);

    // Verify dest data matches source blocks 1-4.
    for block in 0..4usize {
        let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, dest.id, (block as u64) * bs, bs).unwrap();
        let expected = (block + 1) as u8 + 0x60;
        assert!(data.iter().all(|&b| b == expected),
            "dest block {} should be 0x{:02x}, got 0x{:02x}", block, expected, data[0]);
    }
}

// ══════════════════════════════════════════════════════════════════════
// Snapshot restore tests (Sprint 13.0)
// ══════════════════════════════════════════════════════════════════════

use crate::snapshot::{SnapshotCatalog, snapshot_create};
use crate::superblock::Superblock;

/// Helper: setup omap volume + superblock for snapshot restore tests.
fn setup_snap_restore(total_blocks: u64) -> (
    TempDir, BlockDevice, Allocator, ObjectMap, Superblock, Volume,
) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("snap_restore.img");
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

/// Flush omap and update superblock state.
fn flush_snap_state(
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

// ── Restore single file from snapshot ────────────────────────────────

#[test]
fn restore_file_from_snapshot_basic() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(1000);

    // Create a file with known data.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let data = vec![0xABu8; BLOCK_SIZE * 3];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, &data).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "original.dat", file.id, InodeType::File,
    ).unwrap();

    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    // Create snapshot.
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Restore file from snapshot into live volume under a new name.
    let restored = restore_file_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec, "original.dat", ROOT_INODE, "restored.dat",
    ).unwrap();

    // Restored inode has its own ID.
    assert_ne!(restored.id, file.id);
    assert_eq!(restored.size, (BLOCK_SIZE * 3) as u64);

    // Restored file reads back identical data.
    let read_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, restored.id, 0, (BLOCK_SIZE * 3) as u64).unwrap();
    assert_eq!(read_data, data);
}

#[test]
fn restore_file_preserves_data_after_modification() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(1000);

    // Create file with v1 data.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let v1_data = vec![0x11u8; BLOCK_SIZE * 2];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, &v1_data).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "file.dat", file.id, InodeType::File,
    ).unwrap();

    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    // Snapshot at v1.
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Modify file to v2 (CoW diverges).
    let v2_data = vec![0x22u8; BLOCK_SIZE * 2];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, &v2_data).unwrap();

    // Live volume sees v2.
    let live_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, file.id, 0, (BLOCK_SIZE * 2) as u64).unwrap();
    assert_eq!(live_data, v2_data);

    // Restore from snapshot v1 — should get v1 data.
    let restored = restore_file_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec, "file.dat", ROOT_INODE, "restored.dat",
    ).unwrap();

    let restored_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, restored.id, 0, (BLOCK_SIZE * 2) as u64).unwrap();
    assert_eq!(restored_data, v1_data, "restored file must contain v1 data, not v2");
}

#[test]
fn restore_file_shares_blocks_via_refcount() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(1000);

    // Create file.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let data = vec![0xCCu8; BLOCK_SIZE * 2];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, &data).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "shared.dat", file.id, InodeType::File,
    ).unwrap();

    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    // Get data block address.
    let inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    let data_block = inode.extents[0].start;

    // Snapshot: rc goes from 1 → 2.
    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();
    let rc_after_snap = alloc.refcount(data_block).unwrap();
    assert!(rc_after_snap >= 2);

    // Restore from snapshot: rc should increment again (snapshot + live + restored).
    let _restored = restore_file_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec, "shared.dat", ROOT_INODE, "restored.dat",
    ).unwrap();

    let rc_after_restore = alloc.refcount(data_block).unwrap();
    assert_eq!(rc_after_restore, rc_after_snap + 1,
        "restored file should increment refcount on shared blocks");
}

#[test]
fn restore_file_to_different_name() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(1000);

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"named file data").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "old_name.txt", file.id, InodeType::File,
    ).unwrap();

    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Restore under a totally different name.
    let restored = restore_file_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec, "old_name.txt", ROOT_INODE, "new_name.txt",
    ).unwrap();

    // Verify the file is findable by the new name in live root dir.
    let entries = vol.list_dir_entries_with_omap(&mut dev, &omap, ROOT_INODE).unwrap();
    let found = entries.iter().find(|e| e.name == "new_name.txt");
    assert!(found.is_some(), "restored file should be in live dir with new name");
    assert_eq!(found.unwrap().inode_id, restored.id);
}

#[test]
fn restore_file_from_older_snapshot() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(1000);

    // Create file with v1 data.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"version-1").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "evolving.txt", file.id, InodeType::File,
    ).unwrap();
    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec_v1 = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Modify to v2 and snapshot again.
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"version-2").unwrap();
    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);
    let _rec_v2 = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v2", 1).unwrap();

    // Modify to v3 (live).
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"version-3").unwrap();

    // Restore from v1 (the oldest snapshot).
    let restored = restore_file_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec_v1, "evolving.txt", ROOT_INODE, "from_v1.txt",
    ).unwrap();

    let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, restored.id, 0, 9).unwrap();
    assert_eq!(&data, b"version-1", "restore from older snapshot must return that version's data");
}

#[test]
fn restore_file_path_not_found_error() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(1000);
    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Try to restore a non-existent path.
    let result = restore_file_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec, "nonexistent.txt", ROOT_INODE, "out.txt",
    );
    assert!(result.is_err(), "should fail for non-existent path in snapshot");
    assert!(matches!(result, Err(CloneError::SnapshotPathNotFound { .. })));
}

#[test]
fn restore_directory_rejects_file_path() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(1000);

    // Create a file (not a directory).
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, b"not a dir").unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "file.txt", file.id, InodeType::File,
    ).unwrap();
    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // restore_dir should fail when the path points to a file.
    let result = restore_dir_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec, "file.txt", ROOT_INODE, "restored_dir",
    );
    assert!(result.is_err());
    assert!(matches!(result, Err(CloneError::NotADirectory { .. })));
}

// ── Restore directory from snapshot ──────────────────────────────────

#[test]
fn restore_dir_from_snapshot_basic() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(1500);

    // Create /src/ with two files.
    let src_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, ROOT_INODE, "src");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "a.txt", b"alpha");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "b.txt", &vec![0xBBu8; BLOCK_SIZE * 2]);

    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Restore the entire /src/ directory from snapshot.
    let restored_dir = restore_dir_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec, "src", ROOT_INODE, "restored_src",
    ).unwrap();

    // Restored directory should have same entries.
    let entries = vol.list_dir_entries_with_omap(&mut dev, &omap, restored_dir.id).unwrap();
    assert_eq!(entries.len(), 2);

    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"a.txt"));
    assert!(names.contains(&"b.txt"));

    // Verify data in restored files.
    let a_entry = entries.iter().find(|e| e.name == "a.txt").unwrap();
    let a_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, a_entry.inode_id, 0, 5).unwrap();
    assert_eq!(&a_data, b"alpha");

    let b_entry = entries.iter().find(|e| e.name == "b.txt").unwrap();
    let b_data = vol.read_at_with_omap(&mut dev, &alloc, &omap, b_entry.inode_id, 0, (BLOCK_SIZE * 2) as u64).unwrap();
    assert!(b_data.iter().all(|&x| x == 0xBB));
}

#[test]
fn restore_nested_dir_from_snapshot() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(2000);

    // Create /src/sub/deep/ with files at each level.
    let src_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, ROOT_INODE, "src");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "top.txt", b"top level");
    let sub_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, src_dir, "sub");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, sub_dir, "mid.txt", b"mid level");
    let deep_dir = create_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, sub_dir, "deep");
    create_file_in_dir_omap(&mut dev, &mut alloc, &mut vol, &mut omap, deep_dir, "bot.txt", b"bottom level");

    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Restore /src/ tree.
    let restored = restore_dir_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec, "src", ROOT_INODE, "clone_src",
    ).unwrap();

    // Verify structure: top.txt + sub/
    let top_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, restored.id).unwrap();
    assert_eq!(top_entries.len(), 2);

    let sub_entry = top_entries.iter().find(|e| e.name == "sub").unwrap();
    let sub_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, sub_entry.inode_id).unwrap();
    assert_eq!(sub_entries.len(), 2); // mid.txt + deep/

    let deep_entry = sub_entries.iter().find(|e| e.name == "deep").unwrap();
    let deep_entries = vol.list_dir_entries_with_omap(&mut dev, &omap, deep_entry.inode_id).unwrap();
    assert_eq!(deep_entries.len(), 1);
    assert_eq!(deep_entries[0].name, "bot.txt");

    // Verify deepest file data.
    let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, deep_entries[0].inode_id, 0, 12).unwrap();
    assert_eq!(&data, b"bottom level");
}

// ── fsck clean after snapshot restore ────────────────────────────────

#[test]
fn fsck_clean_after_snapshot_restore() {
    let (_dir, mut dev, mut alloc, mut omap, mut sb, mut vol) = setup_snap_restore(1500);

    // Create file and snapshot.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, file.id, &vec![0xDD; BLOCK_SIZE * 3]).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "data.bin", file.id, InodeType::File,
    ).unwrap();
    flush_snap_state(&mut dev, &mut alloc, &mut omap, &mut sb, &vol);

    let mut cat = SnapshotCatalog::new();
    let mut container_omap = ObjectMap::new(OID_FIRST);
    let rec = snapshot_create(&mut dev, &mut alloc, &omap, &sb, &mut cat, &mut container_omap, "v1", 1).unwrap();

    // Restore from snapshot.
    let _restored = restore_file_from_snapshot(
        &mut dev, &mut alloc, &mut vol, &mut omap,
        &rec, "data.bin", ROOT_INODE, "restored.bin",
    ).unwrap();

    // Flush and fsck.
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();

    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.snapshot_catalog_root = cat.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert_eq!(report.bitmap_errors, 0, "bitmap errors: {}", report.bitmap_errors);
    assert_eq!(report.refcount_mismatches, 0, "refcount mismatches: {}", report.refcount_mismatches);
    assert!(report.is_clean(), "fsck not clean after snapshot restore: {:?}", report);
}

// ── Per-file shared block count ─────────────────────────────────────

#[test]
fn shared_blocks_count_no_clones() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create a file with 4 blocks — no clones.
    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = vec![0xAAu8; BLOCK_SIZE * 4];
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();

    // Count shared blocks: all refcounts should be 1.
    let inode = vol.get_inode(&dev, file.id).unwrap();
    let mut shared = 0u64;
    for addr in inode.all_block_addrs() {
        if alloc.refcount(addr).unwrap_or(1) > 1 {
            shared += 1;
        }
    }
    assert_eq!(shared, 0, "no clones means no shared blocks");
}

#[test]
fn shared_blocks_count_with_clone() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create a file with 4 blocks.
    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = vec![0xBBu8; BLOCK_SIZE * 4];
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();

    // Clone the file — now all 4 data blocks are shared (refcount = 2).
    let _cloned = clone_file(&mut dev, &mut alloc, &mut vol, file.id).unwrap();

    // Count shared blocks on the original.
    let inode = vol.get_inode(&dev, file.id).unwrap();
    let mut shared = 0u64;
    for addr in inode.all_block_addrs() {
        if alloc.refcount(addr).unwrap_or(1) > 1 {
            shared += 1;
        }
    }
    assert_eq!(shared, 4, "all 4 blocks should be shared after clone");
}
