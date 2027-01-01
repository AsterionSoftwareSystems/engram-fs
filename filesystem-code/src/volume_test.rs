use super::*;
use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::checkpoint::FIRST_DATA_BLOCK;
use tempfile::TempDir;

/// Setup: device with enough blocks, allocator starting after checkpoint slots.
fn setup(total_blocks: u64) -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    // Reserve metadata blocks (checkpoint ring + bitmap + refcount).
    for _ in 0..(FIRST_DATA_BLOCK + 2) {
        alloc.alloc().unwrap();
    }
    (dir, dev, alloc)
}

// ── Format creates volume with root directory ───────────────────────

#[test]
fn format_creates_root_inode() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let root = vol.get_inode(&mut dev, ROOT_INODE).unwrap();
    assert!(root.is_dir());
    assert_eq!(root.id, ROOT_INODE);
    assert_eq!(vol.name(), "test");
    assert_eq!(vol.volume_id(), 1);
}

// ── Inode CRUD ──────────────────────────────────────────────────────

#[test]
fn create_and_get_inode() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    assert!(file.is_file());
    assert!(file.id >= FIRST_USER_INODE);

    let fetched = vol.get_inode(&mut dev, file.id).unwrap();
    assert_eq!(fetched.id, file.id);
}

#[test]
fn delete_inode_removes_it() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    vol.delete_inode(&mut dev, &mut alloc, file.id).unwrap();

    let result = vol.get_inode(&mut dev, file.id);
    assert!(result.is_err());
}

#[test]
fn get_nonexistent_inode_fails() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    assert!(vol.get_inode(&mut dev, 9999).is_err());
}

// ── File write/read ─────────────────────────────────────────────────

#[test]
fn write_and_read_file() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = b"Hello, ENGRAM-fs filesystem!";
    vol.write_file(&mut dev, &mut alloc, file.id, data).unwrap();

    let read_back = vol.read_file(&mut dev, file.id).unwrap();
    assert_eq!(read_back, data);
}

#[test]
fn write_multi_block_file() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    // 10KB — spans 3 blocks (4096 each).
    let data = vec![0xABu8; 10_000];
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();

    let read_back = vol.read_file(&mut dev, file.id).unwrap();
    assert_eq!(read_back.len(), 10_000);
    assert_eq!(read_back, data);
}

#[test]
fn overwrite_file_frees_old_blocks() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let big_data = vec![0xFFu8; 8192]; // 2 blocks
    vol.write_file(&mut dev, &mut alloc, file.id, &big_data).unwrap();
    let used_after_big = vol.used_blocks();

    let small_data = b"tiny";
    vol.write_file(&mut dev, &mut alloc, file.id, small_data).unwrap();
    // Should have freed 2 blocks, allocated 1. Net: -1.
    assert!(vol.used_blocks() < used_after_big);

    let read_back = vol.read_file(&mut dev, file.id).unwrap();
    assert_eq!(read_back, b"tiny");
}

// ── Quota enforcement ───────────────────────────────────────────────

#[test]
fn quota_prevents_overallocation() {
    let (_dir, mut dev, mut alloc) = setup(200);
    // Quota = 5 blocks.
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 5, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    // 5 blocks of data = at quota.
    let data = vec![0u8; BLOCK_SIZE * 5];
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();

    // One more block should fail.
    let file2 = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let result = vol.write_file(&mut dev, &mut alloc, file2.id, &[0u8; BLOCK_SIZE]);
    assert!(result.is_err());
}

#[test]
fn no_quota_allows_unlimited() {
    let (_dir, mut dev, mut alloc) = setup(500);
    // quota = 0 means unlimited.
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = vec![0u8; BLOCK_SIZE * 50];
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();
    assert!(vol.used_blocks() >= 50);
}

// ── VolumeRecord serialization ──────────────────────────────────────

#[test]
fn volume_record_roundtrip() {
    let rec = VolumeRecord {
        volume_id: 42,
        name: "my-volume".to_string(),
        inode_tree_root: 100,
        next_inode_id: 200,
        quota_blocks: 1000,
        reserve_blocks: 50,
        used_blocks: 300,
        created: 111,
        modified: 222,
        omap_root: 5000,
        next_oid: 6000,
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };
    let bytes = rec.to_bytes();
    let restored = VolumeRecord::from_bytes(&bytes).unwrap();
    assert_eq!(restored.volume_id, 42);
    assert_eq!(restored.name, "my-volume");
    assert_eq!(restored.inode_tree_root, 100);
    assert_eq!(restored.next_inode_id, 200);
    assert_eq!(restored.quota_blocks, 1000);
    assert_eq!(restored.reserve_blocks, 50);
    assert_eq!(restored.used_blocks, 300);
    assert_eq!(restored.omap_root, 5000);
    assert_eq!(restored.next_oid, 6000);
}

// ── Invalid name ────────────────────────────────────────────────────

#[test]
fn empty_name_rejected() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let result = Volume::format(&mut dev, &mut alloc, 1, "", 0, 0);
    assert!(result.is_err());
}

// ── Write to directory inode fails ──────────────────────────────────

#[test]
fn write_to_dir_fails() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let result = vol.write_file(&mut dev, &mut alloc, ROOT_INODE, b"data");
    assert!(result.is_err());
}

// ── read_at tests ───────────────────────────────────────────────────

#[test]
fn read_at_basic() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    vol.write_file(&mut dev, &mut alloc, file.id, b"Hello, world!").unwrap();

    // Read substring.
    let got = vol.read_at(&mut dev, &alloc, file.id, 7, 5).unwrap();
    assert_eq!(got, b"world");

    // Read from offset 0.
    let got = vol.read_at(&mut dev, &alloc, file.id, 0, 5).unwrap();
    assert_eq!(got, b"Hello");
}

#[test]
fn read_at_beyond_eof_returns_empty() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    vol.write_file(&mut dev, &mut alloc, file.id, b"short").unwrap();

    let got = vol.read_at(&mut dev, &alloc, file.id, 100, 10).unwrap();
    assert!(got.is_empty());
}

#[test]
fn read_at_clamps_to_eof() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    vol.write_file(&mut dev, &mut alloc, file.id, b"abcde").unwrap();

    // Request 100 bytes from offset 3 — only 2 available.
    let got = vol.read_at(&mut dev, &alloc, file.id, 3, 100).unwrap();
    assert_eq!(got, b"de");
}

// ── write_at tests ──────────────────────────────────────────────────

#[test]
fn write_at_empty_file_offset_zero() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let written = vol.write_at(&mut dev, &mut alloc, file.id, 0, b"hello").unwrap();
    assert_eq!(written, 5);

    let got = vol.read_file(&mut dev, file.id).unwrap();
    assert_eq!(got, b"hello");
}

#[test]
fn write_at_cross_block_boundary() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    // Fill first block so we have a file of BLOCK_SIZE bytes.
    let filler = vec![0xAAu8; BLOCK_SIZE];
    vol.write_file(&mut dev, &mut alloc, file.id, &filler).unwrap();

    // Write 20 bytes crossing the block boundary at offset 4090.
    let cross = vec![0xBBu8; 20];
    vol.write_at(&mut dev, &mut alloc, file.id, 4090, &cross).unwrap();

    // Verify: bytes 0..4090 = 0xAA, 4090..4110 = 0xBB, rest of block 2 = 0x00.
    let all = vol.read_at(&mut dev, &alloc, file.id, 0, 4110).unwrap();
    assert_eq!(all.len(), 4110);
    assert!(all[..4090].iter().all(|&b| b == 0xAA));
    assert!(all[4090..4110].iter().all(|&b| b == 0xBB));
}

#[test]
fn write_at_beyond_eof_gap_is_zero() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    vol.write_at(&mut dev, &mut alloc, file.id, 0, b"start").unwrap();
    assert_eq!(vol.get_inode(&mut dev, file.id).unwrap().size, 5);

    // Write at offset 8192 (2 blocks away). Gap must be zero.
    vol.write_at(&mut dev, &mut alloc, file.id, 8192, b"end").unwrap();

    let inode = vol.get_inode(&mut dev, file.id).unwrap();
    assert_eq!(inode.size, 8195);

    // Read the gap region (bytes 5..8192) — must all be zero.
    let gap = vol.read_at(&mut dev, &alloc, file.id, 5, 8192 - 5).unwrap();
    assert!(gap.iter().all(|&b| b == 0), "gap must be zero-filled");

    // Original data and end data intact.
    let head = vol.read_at(&mut dev, &alloc, file.id, 0, 5).unwrap();
    assert_eq!(head, b"start");
    let tail = vol.read_at(&mut dev, &alloc, file.id, 8192, 3).unwrap();
    assert_eq!(tail, b"end");
}

#[test]
fn write_at_overwrite_middle() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    vol.write_file(&mut dev, &mut alloc, file.id, b"AAABBBCCC").unwrap();

    // Overwrite "BBB" with "XXX".
    vol.write_at(&mut dev, &mut alloc, file.id, 3, b"XXX").unwrap();

    let got = vol.read_file(&mut dev, file.id).unwrap();
    assert_eq!(got, b"AAAXXXCCC");
    assert_eq!(got.len(), 9); // Size unchanged.
}

#[test]
fn write_at_empty_data_is_noop() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    vol.write_file(&mut dev, &mut alloc, file.id, b"data").unwrap();

    let written = vol.write_at(&mut dev, &mut alloc, file.id, 0, b"").unwrap();
    assert_eq!(written, 0);

    let got = vol.read_file(&mut dev, file.id).unwrap();
    assert_eq!(got, b"data");
}

// ── truncate tests ──────────────────────────────────────────────────

#[test]
fn truncate_shrink_frees_blocks() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = vec![0xFFu8; BLOCK_SIZE * 5]; // 5 blocks
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();
    let used_before = vol.used_blocks();
    let free_before = alloc.free_count();

    // Shrink to 1 block. Should free 4 blocks.
    vol.truncate(&mut dev, &mut alloc, file.id, BLOCK_SIZE as u64).unwrap();

    assert_eq!(vol.used_blocks(), used_before - 4);
    assert_eq!(alloc.free_count(), free_before + 4);
    assert_eq!(vol.get_inode(&mut dev, file.id).unwrap().size, BLOCK_SIZE as u64);
}

#[test]
fn truncate_shrink_zeroes_tail() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data = vec![0xCCu8; BLOCK_SIZE]; // full block of 0xCC
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();

    // Truncate to 100 bytes. Bytes 100..4096 must now be zero.
    vol.truncate(&mut dev, &mut alloc, file.id, 100).unwrap();
    assert_eq!(vol.get_inode(&mut dev, file.id).unwrap().size, 100);

    // Extend back to full block and verify tail is zero.
    vol.truncate(&mut dev, &mut alloc, file.id, BLOCK_SIZE as u64).unwrap();
    let all = vol.read_at(&mut dev, &alloc, file.id, 0, BLOCK_SIZE as u64).unwrap();
    assert!(all[..100].iter().all(|&b| b == 0xCC), "head preserved");
    assert!(all[100..].iter().all(|&b| b == 0), "tail zeroed");
}

#[test]
fn truncate_to_zero_frees_all() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let free_before_write = alloc.free_count();

    let data = vec![0xAAu8; BLOCK_SIZE * 3];
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();
    assert_eq!(alloc.free_count(), free_before_write - 3);

    vol.truncate(&mut dev, &mut alloc, file.id, 0).unwrap();
    assert_eq!(vol.get_inode(&mut dev, file.id).unwrap().size, 0);
    assert_eq!(vol.get_inode(&mut dev, file.id).unwrap().extents.len(), 0);
    assert_eq!(alloc.free_count(), free_before_write);
}

#[test]
fn truncate_extend_reads_zero() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    vol.write_at(&mut dev, &mut alloc, file.id, 0, b"hi").unwrap();

    // Extend to 2 blocks.
    vol.truncate(&mut dev, &mut alloc, file.id, (BLOCK_SIZE * 2) as u64).unwrap();

    let inode = vol.get_inode(&mut dev, file.id).unwrap();
    assert_eq!(inode.size, (BLOCK_SIZE * 2) as u64);
    // Sparse extend: 1 physical block + 1 hole = 2 logical blocks.
    assert_eq!(inode.logical_blocks(), 2);
    assert_eq!(inode.total_blocks(), 1); // only the first block is physical
    assert!(inode.is_sparse(), "extended file must be sparse");

    // Original data preserved.
    let head = vol.read_at(&mut dev, &alloc, file.id, 0, 2).unwrap();
    assert_eq!(head, b"hi");

    // Extended region is zero.
    let ext = vol.read_at(&mut dev, &alloc, file.id, 2, (BLOCK_SIZE * 2 - 2) as u64).unwrap();
    assert!(ext.iter().all(|&b| b == 0), "extended region must be zero");
}

#[test]
fn truncate_on_directory_fails() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    let result = vol.truncate(&mut dev, &mut alloc, ROOT_INODE, 0);
    assert!(result.is_err());
}

// ── CoW correctness with write_at ───────────────────────────────────

#[test]
fn write_at_shared_block_cow_preserves_original() {
    use crate::clone::{clone_file, release_file_blocks};

    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let original_data = vec![0xAAu8; BLOCK_SIZE];
    vol.write_file(&mut dev, &mut alloc, file.id, &original_data).unwrap();

    // Clone the file — block is now shared (refcount=2).
    let cloned = clone_file(&mut dev, &mut alloc, &mut vol, file.id).unwrap();

    // write_at on the original — should CoW (new block), not touch shared block.
    vol.write_at(&mut dev, &mut alloc, file.id, 0, b"MODIFIED").unwrap();

    // Original file has the modification.
    let orig = vol.read_at(&mut dev, &alloc, file.id, 0, 8).unwrap();
    assert_eq!(orig, b"MODIFIED");

    // Clone still has the untouched original data.
    let clone_data = vol.read_file(&mut dev, cloned.id).unwrap();
    assert!(clone_data.iter().all(|&b| b == 0xAA),
        "clone must still be all 0xAA — CoW violated");
    assert_eq!(clone_data.len(), BLOCK_SIZE);

    // Cleanup.
    let clone_inode = vol.get_inode(&mut dev, cloned.id).unwrap();
    release_file_blocks(&mut alloc, &mut vol, &clone_inode).unwrap();
}


// ── Volume-level directory operations ───────────────────────────────

#[test]
fn create_entry_adds_to_dir() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "hello.txt", InodeType::File).unwrap();
    assert!(file.is_file());

    // Lookup by name.
    let found = vol.lookup_dir_entry(&mut dev, ROOT_INODE, "hello.txt").unwrap().unwrap();
    assert_eq!(found.inode_id, file.id);
    assert_eq!(found.entry_type, InodeType::File);
}

#[test]
fn list_dir_entries_returns_sorted() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "charlie", InodeType::File).unwrap();
    vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "alpha", InodeType::File).unwrap();
    vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "bravo", InodeType::Directory).unwrap();

    let entries = vol.list_dir_entries(&mut dev, ROOT_INODE).unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].name, "alpha");
    assert_eq!(entries[1].name, "bravo");
    assert_eq!(entries[2].name, "charlie");
}

#[test]
fn remove_dir_entry_removes() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "gone.txt", InodeType::File).unwrap();
    let removed = vol.remove_dir_entry(&mut dev, &mut alloc, ROOT_INODE, "gone.txt").unwrap();
    assert_eq!(removed.inode_id, file.id);

    assert!(vol.lookup_dir_entry(&mut dev, ROOT_INODE, "gone.txt").unwrap().is_none());
}

#[test]
fn rename_dir_entry_works() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "old.txt", InodeType::File).unwrap();
    vol.rename_dir_entry(&mut dev, &mut alloc, ROOT_INODE, "old.txt", "new.txt").unwrap();

    assert!(vol.lookup_dir_entry(&mut dev, ROOT_INODE, "old.txt").unwrap().is_none());
    let found = vol.lookup_dir_entry(&mut dev, ROOT_INODE, "new.txt").unwrap().unwrap();
    assert_eq!(found.inode_id, file.id);
}

#[test]
fn nested_directories() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create /subdir/
    let subdir = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "subdir", InodeType::Directory).unwrap();

    // Create /subdir/file.txt
    let file = vol.create_entry(&mut dev, &mut alloc, subdir.id, "file.txt", InodeType::File).unwrap();

    // Write data to the nested file.
    vol.write_file(&mut dev, &mut alloc, file.id, b"nested content").unwrap();

    // Traverse: root → subdir → file.txt
    let sub_entry = vol.lookup_dir_entry(&mut dev, ROOT_INODE, "subdir").unwrap().unwrap();
    assert_eq!(sub_entry.inode_id, subdir.id);

    let file_entry = vol.lookup_dir_entry(&mut dev, subdir.id, "file.txt").unwrap().unwrap();
    assert_eq!(file_entry.inode_id, file.id);

    let content = vol.read_file(&mut dev, file_entry.inode_id).unwrap();
    assert_eq!(content, b"nested content");
}

#[test]
fn create_entry_rollback_on_duplicate_name() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "dup.txt", InodeType::File).unwrap();
    let next_id_before = vol.record.next_inode_id;

    let result = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "dup.txt", InodeType::File);
    assert!(result.is_err());

    // The inode that was created before the directory error should have been cleaned up.
    // next_inode_id advanced by 1 (inode was created then deleted), but the inode
    // itself should not be findable.
    let orphan_id = next_id_before;
    assert!(vol.get_inode(&mut dev, orphan_id).is_err());
}

#[test]
fn write_large_file_over_1mb() {
    // Regression test: files > ~1MB previously caused inode serialization overflow
    // because replace_block split extents unnecessarily on in-place CoW writes.
    let (_dir, mut dev, mut alloc) = setup(2000);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let inode = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "big.bin", InodeType::File).unwrap();

    // Write 1.5MB in 128KB chunks (simulating FUSE max_write behavior).
    let total_size: usize = 1536 * 1024; // 1.5MB = 384 blocks
    let chunk_size: usize = 128 * 1024;  // 128KB per FUSE write
    let mut offset: u64 = 0;

    while (offset as usize) < total_size {
        let remaining = total_size - offset as usize;
        let len = chunk_size.min(remaining);
        let data: Vec<u8> = (0..len).map(|i| ((offset as usize + i) % 251) as u8).collect();
        let written = vol.write_at(&mut dev, &mut alloc, inode.id, offset, &data).unwrap();
        assert_eq!(written, len);
        offset += len as u64;
    }

    // Verify inode extent count is compact (should be 1-2 extents, not 384).
    let inode_after = vol.get_inode(&mut dev, inode.id).unwrap();
    assert_eq!(inode_after.size, total_size as u64);
    assert!(inode_after.extents.len() <= 10,
        "extent fragmentation: {} extents for 384 blocks", inode_after.extents.len());

    // Verify data integrity.
    let read_buf = vol.read_at(&mut dev, &alloc, inode.id, 0, total_size as u64).unwrap();
    assert_eq!(read_buf.len(), total_size);
    for i in 0..total_size {
        assert_eq!(read_buf[i], (i % 251) as u8, "mismatch at byte {}", i);
    }
}

// ── Large file: 10MB in 128KB FUSE-style chunks ────────────────────

#[test]
fn large_file_10mb_fuse_chunks() {
    // 10MB = 2560 blocks + overhead for B-tree/metadata → ~3000 blocks
    let (_dir, mut dev, mut alloc) = setup(4000);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let inode = vol.create_inode(&mut dev, &mut alloc, super::InodeType::File).unwrap();
    let inode_id = inode.id;

    let total_size: usize = 10 * 1024 * 1024; // 10MB
    let chunk_size: usize = 128 * 1024;        // 128KB (FUSE default max_write)
    let mut offset: u64 = 0;

    // Write in 128KB chunks, verifying inode survives each write.
    let mut chunk_count = 0;
    while (offset as usize) < total_size {
        let remaining = total_size - offset as usize;
        let len = chunk_size.min(remaining);
        let data: Vec<u8> = (0..len).map(|i| ((offset as usize + i) % 199) as u8).collect();

        let written = vol.write_at(&mut dev, &mut alloc, inode_id, offset, &data)
            .unwrap_or_else(|e| panic!("write failed at offset {} (chunk {}): {}", offset, chunk_count, e));
        assert_eq!(written, len);

        // Verify inode is still readable from B-tree after each write.
        let check = vol.get_inode(&mut dev, inode_id)
            .unwrap_or_else(|e| panic!("inode lost after chunk {} at offset {}: {}", chunk_count, offset, e));
        assert_eq!(check.size, offset + len as u64,
            "size mismatch after chunk {}: expected {}, got {}", chunk_count, offset + len as u64, check.size);

        offset += len as u64;
        chunk_count += 1;
    }

    // Final verification.
    let final_inode = vol.get_inode(&mut dev, inode_id).unwrap();
    assert_eq!(final_inode.size, total_size as u64);
    assert_eq!(final_inode.total_blocks(), 2560);
    // With alloc_run, extents should be very compact.
    assert!(final_inode.extents.len() <= 20,
        "excessive fragmentation: {} extents for 10MB file", final_inode.extents.len());

    // Read back and verify full integrity.
    // Read in chunks to avoid huge single allocation.
    let mut read_offset: u64 = 0;
    while (read_offset as usize) < total_size {
        let to_read = chunk_size.min(total_size - read_offset as usize);
        let buf = vol.read_at(&mut dev, &alloc, inode_id, read_offset, to_read as u64).unwrap();
        assert_eq!(buf.len(), to_read);
        for i in 0..to_read {
            let expected = ((read_offset as usize + i) % 199) as u8;
            assert_eq!(buf[i], expected,
                "data mismatch at byte {}", read_offset as usize + i);
        }
        read_offset += to_read as u64;
    }
}

// ── ENOSPC pre-check tests ──────────────────────────────────────────

#[test]
fn enospc_create_entry_fails_cleanly() {
    // 200 blocks total: 4 reserved → 196 usable.
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let inode = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "fill", InodeType::File).unwrap();

    // Fill in stages until writes are refused. The allocator holds back a
    // small txn reserve (total/64, min 128) on top of the per-op overhead,
    // so demand = extend_blocks + 8 + reserve must stay <= free.
    let reserve = 200u64 / 64; // txn_reserve for a 200-block image
    while alloc.free_count() >= 8 + reserve {
        let free = alloc.free_count();
        // Write just 1 block when close to the edge.
        let to_write = if free <= 10 + reserve { 1 } else { free - 9 - reserve };
        let current_size = vol.get_inode(&mut dev, inode.id).unwrap().size;
        let data = vec![0xABu8; (to_write as usize) * BLOCK_SIZE];
        if vol.write_at(&mut dev, &mut alloc, inode.id, current_size, &data).is_err() {
            break; // Hit ENOSPC during fill — that's fine.
        }
    }

    let free_after = alloc.free_count();
    // Pre-check prevents dropping below BTREE_WRITE_OVERHEAD (8) via single-block writes,
    // because each write demands extend_blocks + 8. With 8 free, demand = 9 > 8 → fails.
    // create_entry demands 2 * BTREE_WRITE_OVERHEAD = 16, so 8 free is well below threshold.
    assert!(free_after <= 8 + reserve,
        "should have <= overhead+reserve free, got {}", free_after);

    let entries_before = vol.list_dir_entries(&mut dev, ROOT_INODE).unwrap().len();

    // Attempt to create a new entry → should fail.
    let result = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "fail", InodeType::File);
    assert!(result.is_err(), "create_entry should fail when nearly full");

    // Directory unchanged — no orphan inode created.
    let entries_after = vol.list_dir_entries(&mut dev, ROOT_INODE).unwrap().len();
    assert_eq!(entries_before, entries_after,
        "directory must be unchanged after failed create");

    assert!(vol.get_inode(&mut dev, inode.id).is_ok());
}

#[test]
fn enospc_write_at_fails_cleanly() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let inode = vol.create_entry(&mut dev, &mut alloc, ROOT_INODE, "f", InodeType::File).unwrap();

    // Fill until writes are refused (accounting for the txn reserve).
    let reserve = 200u64 / 64;
    while alloc.free_count() >= 8 + reserve {
        let free = alloc.free_count();
        let to_write = if free <= 10 + reserve { 1 } else { free - 9 - reserve };
        let current_size = vol.get_inode(&mut dev, inode.id).unwrap().size;
        let data = vec![0xCDu8; (to_write as usize) * BLOCK_SIZE];
        if vol.write_at(&mut dev, &mut alloc, inode.id, current_size, &data).is_err() {
            break;
        }
    }

    let size_before = vol.get_inode(&mut dev, inode.id).unwrap().size;

    // Try to extend file by 20 blocks — must fail.
    let big_data = vec![0xEFu8; 20 * BLOCK_SIZE];
    let result = vol.write_at(&mut dev, &mut alloc, inode.id, size_before, &big_data);
    assert!(result.is_err(), "write_at should fail when not enough space");

    // File size must be unchanged.
    let size_after = vol.get_inode(&mut dev, inode.id).unwrap().size;
    assert_eq!(size_before, size_after,
        "file size must be unchanged after failed write");
}

// ── resolve_path_with_omap tests ────────────────────────────────────

fn setup_with_omap(total_blocks: u64) -> (TempDir, BlockDevice, Allocator, crate::omap::ObjectMap) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_omap.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    (dir, dev, alloc, omap)
}

#[test]
fn resolve_path_root() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // "/" resolves to ROOT_INODE.
    let id = vol.resolve_path_with_omap(&mut dev, &omap, "/").unwrap();
    assert_eq!(id, ROOT_INODE);

    // Empty string also resolves to ROOT_INODE (no components to walk).
    let id2 = vol.resolve_path_with_omap(&mut dev, &omap, "").unwrap();
    assert_eq!(id2, ROOT_INODE);
}

#[test]
fn resolve_path_basic() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create /docs/ directory.
    let docs = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Directory).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, ROOT_INODE, "docs", docs.id, InodeType::Directory,
    ).unwrap();

    // Create /docs/readme.txt file.
    let readme = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(
        &mut dev, &mut alloc, &mut omap, docs.id, "readme.txt", readme.id, InodeType::File,
    ).unwrap();

    // Resolve /docs/readme.txt → readme inode.
    let resolved = vol.resolve_path_with_omap(&mut dev, &omap, "/docs/readme.txt").unwrap();
    assert_eq!(resolved, readme.id);

    // Resolve /docs → docs directory inode.
    let resolved_dir = vol.resolve_path_with_omap(&mut dev, &omap, "/docs").unwrap();
    assert_eq!(resolved_dir, docs.id);
}

#[test]
fn resolve_path_not_found() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Non-existent path returns error.
    let result = vol.resolve_path_with_omap(&mut dev, &omap, "/nonexistent/path");
    assert!(result.is_err(), "resolve of nonexistent path should fail");
}

// ── Symlink tests ─────────────────────────────────────────────────

#[test]
fn symlink_create_and_readlink() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a symlink inode.
    let sym = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Symlink).unwrap();
    assert!(sym.is_symlink());
    assert_eq!(sym.mode, 0o777);

    // Write symlink target as data.
    let target = b"/etc/passwd";
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, sym.id, 0, target).unwrap();

    // Read it back.
    let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, sym.id, 0, target.len() as u64).unwrap();
    assert_eq!(&data, target);

    // Add as dir entry.
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "mylink", sym.id, InodeType::Symlink).unwrap();

    // Look it up — should have Symlink type.
    let entry = vol.lookup_dir_entry_with_omap(&mut dev, &omap, ROOT_INODE, "mylink")
        .unwrap().unwrap();
    assert_eq!(entry.entry_type, InodeType::Symlink);
    assert_eq!(entry.inode_id, sym.id);
}

#[test]
fn symlink_survives_snapshot() {
    use crate::snapshot::{SnapshotCatalog, snapshot_create};

    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a symlink.
    let sym = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Symlink).unwrap();
    let target = b"/usr/bin/hello";
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, sym.id, 0, target).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "link1", sym.id, InodeType::Symlink).unwrap();

    // Flush omap so roots are stable for snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();

    // Build superblock before snapshot (snapshot_create reads omap/volume roots).
    let mut sb = crate::superblock::Superblock::new(1000, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    snapshot_create(
        &mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap1", 1,
    ).unwrap();

    // Update sb with catalog root for fsck.
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.snapshot_catalog_root = catalog.root();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "fsck must be CLEAN after snapshot with symlink:\n{}", report);
}

#[test]
fn symlink_clone_dir_roundtrip() {
    use crate::clone::clone_directory_with_omap;

    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a dir with a file and a symlink.
    let dir_inode = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Directory).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "mydir", dir_inode.id, InodeType::Directory).unwrap();

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"hello").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, dir_inode.id,
        "data.txt", file.id, InodeType::File).unwrap();

    let sym = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Symlink).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, sym.id, 0, b"/tmp/target").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, dir_inode.id,
        "shortcut", sym.id, InodeType::Symlink).unwrap();

    // Clone the directory.
    let cloned = clone_directory_with_omap(
        &mut dev, &mut alloc, &mut vol, &mut omap, dir_inode.id, ROOT_INODE, "mydir_clone",
    ).unwrap();

    // Verify the cloned directory has both entries.
    let entries = vol.list_dir_entries_with_omap(&mut dev, &omap, cloned.id).unwrap();
    assert_eq!(entries.len(), 2);

    let sym_entry = entries.iter().find(|e| e.name == "shortcut").unwrap();
    assert_eq!(sym_entry.entry_type, InodeType::Symlink);

    // Read back the symlink target from the cloned symlink.
    let cloned_sym = vol.get_inode_with_omap(&mut dev, &omap, sym_entry.inode_id).unwrap();
    assert!(cloned_sym.is_symlink());
    let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, cloned_sym.id, 0, cloned_sym.size).unwrap();
    assert_eq!(&data, b"/tmp/target");
}

// ── Hard link tests ──────────────────────────────────────────────

#[test]
fn hardlink_two_names_same_inode() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create a file with data.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"hardlink data").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "original", file.id, InodeType::File).unwrap();

    // Simulate link(): increment link_count + add second dir entry.
    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    assert_eq!(inode.link_count, 1);
    inode.link_count += 1;
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &inode).unwrap();

    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "hardlink", file.id, InodeType::File).unwrap();

    // Both names resolve to the same inode.
    let e1 = vol.lookup_dir_entry_with_omap(&mut dev, &omap, ROOT_INODE, "original")
        .unwrap().unwrap();
    let e2 = vol.lookup_dir_entry_with_omap(&mut dev, &omap, ROOT_INODE, "hardlink")
        .unwrap().unwrap();
    assert_eq!(e1.inode_id, e2.inode_id);
    assert_eq!(e1.inode_id, file.id);

    // link_count is 2.
    let reread = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    assert_eq!(reread.link_count, 2);
}

#[test]
fn unlink_one_keeps_other() {
    use crate::clone::release_file_blocks;

    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create file with two names (simulating link).
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"persist").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "name1", file.id, InodeType::File).unwrap();

    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    inode.link_count = 2;
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &inode).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "name2", file.id, InodeType::File).unwrap();

    // Simulate unlink("name1"): remove dir entry, decrement link_count.
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "name1").unwrap();
    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    inode.link_count -= 1;
    assert_eq!(inode.link_count, 1);
    // link_count > 0: don't delete inode, just update.
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &inode).unwrap();

    // name1 is gone.
    let gone = vol.lookup_dir_entry_with_omap(&mut dev, &omap, ROOT_INODE, "name1").unwrap();
    assert!(gone.is_none());

    // name2 still works — data intact.
    let e2 = vol.lookup_dir_entry_with_omap(&mut dev, &omap, ROOT_INODE, "name2")
        .unwrap().unwrap();
    assert_eq!(e2.inode_id, file.id);
    let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, file.id, 0, 7).unwrap();
    assert_eq!(&data, b"persist");

    // Now unlink("name2"): link_count drops to 0, inode deleted.
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "name2").unwrap();
    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    inode.link_count -= 1;
    assert_eq!(inode.link_count, 0);
    release_file_blocks(&mut alloc, &mut vol, &inode).unwrap();
    vol.delete_inode_with_omap(&mut dev, &mut alloc, &mut omap, file.id).unwrap();

    // Inode is gone.
    assert!(vol.get_inode_with_omap(&mut dev, &omap, file.id).is_err());
}

#[test]
fn nlink_persists_after_checkpoint() {
    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create file with link_count = 3.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    inode.link_count = 3;
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &inode).unwrap();

    // Flush omap to persist.
    omap.flush(&mut dev, &mut alloc).unwrap();
    let omap_root = omap.root();
    let inode_root = vol.inode_tree_root();
    let next_inode = vol.record.next_inode_id;

    // Reload from persisted roots.
    let omap2 = ObjectMap::with_root(omap_root, omap.next_oid());
    let record = VolumeRecord {
        volume_id: 1,
        name: "test".to_string(),
        inode_tree_root: inode_root,
        next_inode_id: next_inode,
        quota_blocks: 0,
        reserve_blocks: 0,
        used_blocks: 0,
        created: 0,
        modified: 0,
        omap_root: 0,
        next_oid: 0,
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };
    let vol2 = Volume::open_versioned(record, 0);

    let reloaded = vol2.get_inode_with_omap(&mut dev, &omap2, file.id).unwrap();
    assert_eq!(reloaded.link_count, 3, "link_count must survive checkpoint/reload");
}

#[test]
fn hardlink_with_snapshot_fsck_clean() {
    use crate::snapshot::{SnapshotCatalog, snapshot_create};

    let (_dir, mut dev, mut alloc, mut omap) = setup_with_omap(1000);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "test", 0, 0).unwrap();

    // Create file with two hard links.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, b"snapshot test").unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "a", file.id, InodeType::File).unwrap();
    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    inode.link_count = 2;
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &inode).unwrap();
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
        "b", file.id, InodeType::File).unwrap();

    // Snapshot.
    omap.flush(&mut dev, &mut alloc).unwrap();
    let mut sb = crate::superblock::Superblock::new(1000, FIRST_DATA_BLOCK, 1, FIRST_DATA_BLOCK + 1, 1);
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();

    let mut catalog = SnapshotCatalog::new();
    let mut container_omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    snapshot_create(
        &mut dev, &mut alloc, &omap, &sb, &mut catalog, &mut container_omap, "snap1", 1,
    ).unwrap();

    // Unlink one name (link_count 2→1, inode stays).
    vol.remove_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE, "a").unwrap();
    let mut inode = vol.get_inode_with_omap(&mut dev, &omap, file.id).unwrap();
    inode.link_count -= 1;
    vol.update_inode_with_omap(&mut dev, &mut alloc, &mut omap, &inode).unwrap();

    // fsck should be CLEAN.
    container_omap.flush(&mut dev, &mut alloc).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.snapshot_catalog_root = catalog.root();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();

    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(),
        "fsck must be CLEAN after snapshot + hardlink unlink:\n{}", report);
}

// ── VolumeRecord new fields ─────────────────────────────────────────

#[test]
fn volume_record_roundtrip_with_omap_fields() {
    let rec = VolumeRecord {
        volume_id: 7,
        name: "data".to_string(),
        inode_tree_root: 100,
        next_inode_id: 200,
        quota_blocks: 500,
        reserve_blocks: 50,
        used_blocks: 300,
        created: 111,
        modified: 222,
        omap_root: 9999,
        next_oid: 42,
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };
    let bytes = rec.to_bytes();
    assert_eq!(bytes.len(), 82 + "data".len() + 10 + 24); // 82 + name_len + 10 (encrypted + keybag_block + encryption_mode) + 24 (volume_uuid + vkb_mirror)

    let restored = VolumeRecord::from_bytes(&bytes).unwrap();
    assert_eq!(restored.volume_id, 7);
    assert_eq!(restored.name, "data");
    assert_eq!(restored.omap_root, 9999);
    assert_eq!(restored.next_oid, 42);
    assert_eq!(restored.inode_tree_root, 100);
    assert_eq!(restored.quota_blocks, 500);
}

#[test]
fn volume_record_backward_compat() {
    // Simulate old-format record (66 + name_len bytes, no omap_root/next_oid).
    let rec = VolumeRecord {
        volume_id: 1,
        name: "root".to_string(),
        inode_tree_root: 10,
        next_inode_id: 20,
        quota_blocks: 0,
        reserve_blocks: 0,
        used_blocks: 5,
        created: 100,
        modified: 200,
        omap_root: 0,
        next_oid: 0,
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };
    // Manually build old-format bytes: strip omap_root, next_oid, encrypted,
    // keybag_block, encryption_mode, volume_uuid, and vkb_mirror (50 bytes)
    // to simulate pre-omap format.
    let full = rec.to_bytes();
    let old_bytes = &full[..full.len() - 50]; // strip omap + encryption + v2 key fields

    let restored = VolumeRecord::from_bytes(old_bytes).unwrap();
    assert_eq!(restored.volume_id, 1);
    assert_eq!(restored.name, "root");
    assert_eq!(restored.omap_root, 0); // defaulted
    assert_eq!(restored.next_oid, 0);  // defaulted
}

#[test]
fn volume_record_v2_key_fields_roundtrip() {
    let mut rec = make_record(9, "v2vol");
    rec.volume_uuid = [0x5A; 16];
    rec.vkb_mirror = 12345;
    let bytes = rec.to_bytes();
    let restored = VolumeRecord::from_bytes(&bytes).unwrap();
    assert_eq!(restored.volume_uuid, [0x5A; 16]);
    assert_eq!(restored.vkb_mirror, 12345);
}

#[test]
fn volume_record_v2_key_fields_legacy_default() {
    // A record serialized without the v8l tail (volume_uuid + vkb_mirror)
    // must still parse: uuid defaults to all-zero, mirror to 0.
    let rec = make_record(1, "legacy");
    let full = rec.to_bytes();
    let old_bytes = &full[..full.len() - 24]; // strip only the v8l tail

    let restored = VolumeRecord::from_bytes(old_bytes).unwrap();
    assert_eq!(restored.volume_id, 1);
    assert_eq!(restored.encryption_mode, 0); // still parsed
    assert_eq!(restored.volume_uuid, [0u8; 16]);
    assert_eq!(restored.vkb_mirror, 0);
}

// ── VolumeCatalog ───────────────────────────────────────────────────

fn make_record(id: u64, name: &str) -> VolumeRecord {
    VolumeRecord {
        volume_id: id,
        name: name.to_string(),
        inode_tree_root: 100 + id,
        next_inode_id: 1024,
        quota_blocks: 0,
        reserve_blocks: 0,
        used_blocks: 0,
        created: 0,
        modified: 0,
        omap_root: 200 + id,
        next_oid: 1,
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    }
}

#[test]
fn catalog_insert_and_lookup() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = VolumeCatalog::new();
    let mut omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);

    let rec = make_record(1, "root");
    cat.insert(&dev, &mut alloc, &mut omap, &rec).unwrap();

    let found = cat.lookup(&dev, &omap, 1).unwrap();
    assert_eq!(found.volume_id, 1);
    assert_eq!(found.name, "root");
    assert_eq!(found.omap_root, 201);
}

#[test]
fn catalog_insert_duplicate_fails() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = VolumeCatalog::new();
    let mut omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);

    let rec = make_record(1, "root");
    cat.insert(&dev, &mut alloc, &mut omap, &rec).unwrap();

    let dup = make_record(1, "different-name");
    assert!(cat.insert(&dev, &mut alloc, &mut omap, &dup).is_err());
}

#[test]
fn catalog_lookup_by_name() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = VolumeCatalog::new();
    let mut omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);

    cat.insert(&dev, &mut alloc, &mut omap, &make_record(1, "root")).unwrap();
    cat.insert(&dev, &mut alloc, &mut omap, &make_record(2, "data")).unwrap();
    cat.insert(&dev, &mut alloc, &mut omap, &make_record(3, "logs")).unwrap();

    let found = cat.lookup_by_name(&dev, &omap, "data").unwrap();
    assert_eq!(found.volume_id, 2);
    assert_eq!(found.name, "data");

    assert!(cat.lookup_by_name(&dev, &omap, "missing").is_err());
}

#[test]
fn catalog_list() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = VolumeCatalog::new();
    let mut omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);

    cat.insert(&dev, &mut alloc, &mut omap, &make_record(1, "root")).unwrap();
    cat.insert(&dev, &mut alloc, &mut omap, &make_record(2, "data")).unwrap();

    let list = cat.list(&dev, &omap).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].volume_id, 1); // B-tree key order
    assert_eq!(list[1].volume_id, 2);
}

#[test]
fn catalog_delete() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = VolumeCatalog::new();
    let mut omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);

    cat.insert(&dev, &mut alloc, &mut omap, &make_record(1, "root")).unwrap();
    cat.insert(&dev, &mut alloc, &mut omap, &make_record(2, "data")).unwrap();

    let removed = cat.delete(&dev, &mut alloc, &mut omap, 2).unwrap();
    assert_eq!(removed.volume_id, 2);
    assert_eq!(removed.name, "data");

    assert!(cat.lookup(&dev, &omap, 2).is_err());
    assert_eq!(cat.list(&dev, &omap).unwrap().len(), 1);

    // Delete non-existent fails.
    assert!(cat.delete(&dev, &mut alloc, &mut omap, 99).is_err());
}

#[test]
fn catalog_update() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = VolumeCatalog::new();
    let mut omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);

    let mut rec = make_record(1, "root");
    cat.insert(&dev, &mut alloc, &mut omap, &rec).unwrap();

    // Update used_blocks and omap_root.
    rec.used_blocks = 42;
    rec.omap_root = 5555;
    cat.update(&dev, &mut alloc, &mut omap, &rec).unwrap();

    let found = cat.lookup(&dev, &omap, 1).unwrap();
    assert_eq!(found.used_blocks, 42);
    assert_eq!(found.omap_root, 5555);
}

#[test]
fn catalog_next_volume_id() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut cat = VolumeCatalog::new();
    let mut omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);

    // Empty catalog: next id is 1.
    assert_eq!(cat.next_volume_id(&dev, &omap).unwrap(), 1);

    cat.insert(&dev, &mut alloc, &mut omap, &make_record(1, "root")).unwrap();
    assert_eq!(cat.next_volume_id(&dev, &omap).unwrap(), 2);

    cat.insert(&dev, &mut alloc, &mut omap, &make_record(5, "data")).unwrap();
    assert_eq!(cat.next_volume_id(&dev, &omap).unwrap(), 6);
}

// ── Volume create / delete / list (B5 integration) ──────────────────

/// Helper: mkfs an image file and return its path string.
fn mkfs_image(dir: &TempDir, name: &str, blocks: u64) -> String {
    let path = dir.path().join(name);
    let path_str = path.to_str().unwrap().to_string();
    crate::fuse_fs::mkfs(&path_str, blocks).unwrap();
    path_str
}

#[test]
fn volume_create_second_volume() {
    let dir = TempDir::new().unwrap();
    let img = mkfs_image(&dir, "vol_create.img", 2000);

    // Create a second volume.
    crate::fuse_fs::volume_create(&img, "data", 0, 0, None).unwrap();

    // Verify via volume_list path: load catalog, should have 2 volumes.
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(&img)).unwrap();
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    assert_ne!(sb.volume_catalog_root, 0);
    let container_omap = crate::fuse_fs::load_container_omap(&sb);
    let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    let vols = catalog.list(&dev, &container_omap).unwrap();
    assert_eq!(vols.len(), 2);
    assert_eq!(vols[0].name, "root");
    assert_eq!(vols[1].name, "data");
    assert_ne!(vols[1].omap_root, 0, "new volume must have an omap");
    assert_ne!(vols[1].volume_id, vols[0].volume_id, "volume IDs must differ");

    // fsck must be clean with multi-volume support.
    let alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).unwrap();
    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "fsck must be CLEAN after volume create:\n{}", report);
    assert_eq!(report.volume_count, 2);
    assert_eq!(report.volumes_checked, 2);
}

#[test]
fn volume_create_duplicate_name_fails() {
    let dir = TempDir::new().unwrap();
    let img = mkfs_image(&dir, "vol_dup.img", 2000);

    // "root" already exists from mkfs.
    let result = crate::fuse_fs::volume_create(&img, "root", 0, 0, None);
    assert!(result.is_err(), "duplicate volume name must fail");
    assert!(result.unwrap_err().contains("already exists"));
}

#[test]
fn volume_delete_empty_volume() {
    let dir = TempDir::new().unwrap();
    let img = mkfs_image(&dir, "vol_del.img", 2000);

    // Create a second volume, then delete it.
    crate::fuse_fs::volume_create(&img, "ephemeral", 0, 0, None).unwrap();
    crate::fuse_fs::volume_delete(&img, "ephemeral", None).unwrap();

    // Verify only "root" remains.
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(&img)).unwrap();
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let container_omap = crate::fuse_fs::load_container_omap(&sb);
    let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    let vols = catalog.list(&dev, &container_omap).unwrap();
    assert_eq!(vols.len(), 1);
    assert_eq!(vols[0].name, "root");

    // Verify the deleted volume's name is truly gone from catalog.
    assert!(catalog.lookup_by_name(&dev, &container_omap, "ephemeral").is_err(),
        "deleted volume must not be found in catalog");

    // fsck must be clean after volume delete.
    let alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).unwrap();
    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "fsck must be CLEAN after volume delete:\n{}", report);
}

#[test]
fn volume_delete_nonempty_fails() {
    let dir = TempDir::new().unwrap();
    let img = mkfs_image(&dir, "vol_nonempty.img", 2000);

    // Create "data" volume, mount it, write a file.
    crate::fuse_fs::volume_create(&img, "data", 0, 0, None).unwrap();

    // Open the "data" volume, add a file.
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(&img)).unwrap();
    let mut sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).unwrap();

    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "data", true).unwrap();
    let mut vol = Volume::open_versioned(record, 0);
    let file = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_at_with_omap(&dev, &mut alloc, &mut omap, file.id, 0, b"hello").unwrap();
    vol.add_dir_entry_with_omap(
        &dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "hello.txt", file.id, InodeType::File,
    ).unwrap();
    vol.sync_record();
    omap.flush(&dev, &mut alloc).unwrap();
    vol.record.omap_root = omap.root();
    vol.record.next_oid = omap.next_oid();

    // Update catalog with new volume state.
    let mut container_omap = crate::fuse_fs::load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
    container_omap.flush(&dev, &mut alloc).unwrap();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    crate::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    drop(dev);

    // Now try to delete "data" — must fail because it has files.
    let result = crate::fuse_fs::volume_delete(&img, "data", None);
    assert!(result.is_err(), "deleting non-empty volume must fail");
    assert!(result.unwrap_err().contains("not empty"));
}

#[test]
fn volume_list_shows_all() {
    let dir = TempDir::new().unwrap();
    let img = mkfs_image(&dir, "vol_list.img", 2000);

    crate::fuse_fs::volume_create(&img, "data", 100, 10, None).unwrap();
    crate::fuse_fs::volume_create(&img, "logs", 200, 0, None).unwrap();

    // Verify all three exist in catalog.
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(&img)).unwrap();
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let container_omap = crate::fuse_fs::load_container_omap(&sb);
    let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    let vols = catalog.list(&dev, &container_omap).unwrap();
    assert_eq!(vols.len(), 3);
    assert_eq!(vols[0].name, "root");
    assert_eq!(vols[1].name, "data");
    assert_eq!(vols[1].quota_blocks, 100);
    assert_eq!(vols[1].reserve_blocks, 10);
    assert_eq!(vols[2].name, "logs");
    assert_eq!(vols[2].quota_blocks, 200);
}

#[test]
fn volume_reserve_overcommit_rejected() {
    let dir = TempDir::new().unwrap();
    // Use a small image (200 blocks) so reserve enforcement triggers.
    let img = mkfs_image(&dir, "vol_reserve.img", 200);

    // Try to create a volume with reserve > total blocks.
    let result = crate::fuse_fs::volume_create(&img, "huge", 0, 999, None);
    assert!(result.is_err(), "reserve larger than total blocks must fail");
    assert!(result.unwrap_err().contains("over-commitment"));
}

// ── Per-volume quota enforcement (B6) ───────────────────────────────

#[test]
fn volume_quota_enforced_on_write() {
    let dir = TempDir::new().unwrap();
    let img = mkfs_image(&dir, "vol_quota.img", 2000);

    // Create a volume with a very tight quota (10 blocks).
    crate::fuse_fs::volume_create(&img, "tiny", 10, 0, None).unwrap();

    // Open the "tiny" volume and try to write more data than quota allows.
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(&img)).unwrap();
    let mut sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).unwrap();

    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "tiny", true).unwrap();
    assert_eq!(record.quota_blocks, 10);
    let mut vol = Volume::open_versioned(record, 0);

    // Write a file that fits within quota (5 blocks = 5 * 4096 bytes).
    let file = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(
        &dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "data.bin", file.id, InodeType::File,
    ).unwrap();
    let data_5blocks = vec![0xAAu8; 5 * crate::block::BLOCK_SIZE];
    vol.write_at_with_omap(&dev, &mut alloc, &mut omap, file.id, 0, &data_5blocks).unwrap();
    assert!(vol.used_blocks() <= 10, "5-block write must be within 10-block quota");

    // Now try to write 6 more blocks — total 11 > quota 10 → must fail.
    let data_6blocks = vec![0xBBu8; 6 * crate::block::BLOCK_SIZE];
    let current_size = vol.get_inode_with_omap(&dev, &omap, file.id).unwrap().size;
    let result = vol.write_at_with_omap(
        &dev, &mut alloc, &mut omap, file.id, current_size, &data_6blocks,
    );
    assert!(result.is_err(), "writing beyond quota must fail");

    // Flush and checkpoint to verify state is consistent.
    vol.sync_record();
    omap.flush(&dev, &mut alloc).unwrap();
    vol.record.omap_root = omap.root();
    vol.record.next_oid = omap.next_oid();
    let mut container_omap = crate::fuse_fs::load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
    container_omap.flush(&dev, &mut alloc).unwrap();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    crate::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
}

#[test]
fn volume_quota_zero_unlimited() {
    let dir = TempDir::new().unwrap();
    let img = mkfs_image(&dir, "vol_unlimited.img", 2000);

    // Create volume with quota=0 (unlimited).
    crate::fuse_fs::volume_create(&img, "big", 0, 0, None).unwrap();

    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(&img)).unwrap();
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).unwrap();

    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "big", true).unwrap();
    assert_eq!(record.quota_blocks, 0);
    let mut vol = Volume::open_versioned(record, 0);

    // Write 50 blocks — should succeed with no quota limit.
    let file = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(
        &dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "large.bin", file.id, InodeType::File,
    ).unwrap();
    let data_50blocks = vec![0xCCu8; 50 * crate::block::BLOCK_SIZE];
    vol.write_at_with_omap(&dev, &mut alloc, &mut omap, file.id, 0, &data_50blocks).unwrap();
    assert!(vol.used_blocks() >= 50, "50-block write must succeed with unlimited quota");
}

#[test]
fn volume_statfs_reflects_quota() {
    // This test verifies the statfs logic at the FsState level.
    // We check that quota > 0 reports quota-based stats.
    let dir = TempDir::new().unwrap();
    let img = mkfs_image(&dir, "vol_statfs.img", 2000);

    // Create volume with quota=100.
    crate::fuse_fs::volume_create(&img, "limited", 100, 0, None).unwrap();

    // Load the volume and verify quota_blocks is set.
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(&img)).unwrap();
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();

    let (record, _omap) = crate::fuse_fs::load_volume(&dev, &sb, "limited", false).unwrap();
    assert_eq!(record.quota_blocks, 100);
    // For a fresh volume: used_blocks should be 0 (only root inode, no data blocks).
    // statfs would report: total=100, free=100-used.
    assert!(record.used_blocks <= 100,
        "fresh volume used_blocks ({}) should be within quota (100)", record.used_blocks);
}

#[test]
fn volume_reserve_enforcement_at_create() {
    let dir = TempDir::new().unwrap();
    let img = mkfs_image(&dir, "vol_reserves.img", 300);

    // Create first volume with reserve=100 — should succeed.
    crate::fuse_fs::volume_create(&img, "vol_a", 0, 100, None).unwrap();

    // Create second volume with reserve=100 — should succeed (100+100=200 < 300).
    crate::fuse_fs::volume_create(&img, "vol_b", 0, 100, None).unwrap();

    // Create third volume with reserve=200 — should fail (100+100+200=400 > 300).
    let result = crate::fuse_fs::volume_create(&img, "vol_c", 0, 200, None);
    assert!(result.is_err(), "reserve over-commitment must be rejected");
    assert!(result.unwrap_err().contains("over-commitment"));
}

// ── Compressed file read tests (Sprint 10 B3) ──────────────────────

use crate::compress::{
    ALGO_ZSTD, TABLE_INLINE, COMPRESSION_XATTR_NAME, COMPRESSION_CHUNK_SIZE,
    CompressionHeader, ChunkEntry, BlockTable,
    block_table_to_bytes, compress_chunk, blocks_needed, DEFAULT_ZSTD_LEVEL,
};

/// Helper: set up a compressed file in a volume.
///
/// Creates a file, compresses `data`, writes compressed blocks, sets the
/// compression xattr, and returns the inode ID. The inode's `size` field
/// holds the uncompressed size (per APFS convention).
fn setup_compressed_file(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    data: &[u8],
) -> InodeId {
    // Create a file inode
    let inode = vol.create_inode(dev, alloc, InodeType::File).unwrap();
    let id = inode.id;
    let mut inode = vol.get_inode(dev, id).unwrap();

    // Divide data into 64KB chunks, compress each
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

        // Try to compress
        let (stored_data, compressed_size) = match compress_chunk(chunk_data, DEFAULT_ZSTD_LEVEL) {
            Some(compressed) => (compressed.clone(), compressed.len() as u32),
            None => (chunk_data.to_vec(), chunk_data.len() as u32),
        };

        // Allocate blocks for this chunk's compressed data (one at a time)
        let num_blocks = blocks_needed(compressed_size as u64);
        let mut block_addrs = Vec::new();
        for _ in 0..num_blocks {
            block_addrs.push(alloc.alloc().unwrap());
        }
        let first_block = block_addrs[0];

        // Write compressed data to blocks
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

    // Build block table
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

    // Update inode: set compressed flag, size, extents
    inode.set_compressed(true);
    inode.size = data.len() as u64;
    inode.extents = extents;
    vol.update_inode(dev, alloc, &inode).unwrap();

    // Set compression xattr
    vol.set_xattr(dev, alloc, id, COMPRESSION_XATTR_NAME, &table_bytes, 0).unwrap();

    id
}

#[test]
fn read_compressed_empty_file() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &[]);
    let result = vol.read_at(&dev, &alloc, inode_id, 0, 1024).unwrap();
    assert!(result.is_empty());
}

#[test]
fn read_compressed_small_file() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xAAu8; 5000]; // Small file, well under 64KB
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    let result = vol.read_at(&dev, &alloc, inode_id, 0, 5000).unwrap();
    assert_eq!(result, data);
}

#[test]
fn read_compressed_exact_chunk() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Exactly one 64KB chunk
    let data = vec![0xBBu8; COMPRESSION_CHUNK_SIZE];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    let result = vol.read_at(&dev, &alloc, inode_id, 0, COMPRESSION_CHUNK_SIZE as u64).unwrap();
    assert_eq!(result, data);
}

#[test]
fn read_compressed_multi_chunk() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // 2.5 chunks: 64KB + 64KB + 32KB
    let total = COMPRESSION_CHUNK_SIZE * 2 + COMPRESSION_CHUNK_SIZE / 2;
    let mut data = Vec::with_capacity(total);
    for i in 0..total {
        data.push((i % 251) as u8); // Mildly varied but compressible
    }
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    let result = vol.read_at(&dev, &alloc, inode_id, 0, total as u64).unwrap();
    assert_eq!(result.len(), data.len());
    assert_eq!(result, data);
}

#[test]
fn read_compressed_offset_within_chunk() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xCCu8; 50000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Read 100 bytes from offset 1000
    let result = vol.read_at(&dev, &alloc, inode_id, 1000, 100).unwrap();
    assert_eq!(result, &data[1000..1100]);
}

#[test]
fn read_compressed_cross_boundary() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Two chunks
    let total = COMPRESSION_CHUNK_SIZE + 20000;
    let mut data = Vec::with_capacity(total);
    for i in 0..total {
        data.push((i % 199) as u8);
    }
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Read spanning chunk boundary: last 100 bytes of chunk 0 + first 100 of chunk 1
    let offset = COMPRESSION_CHUNK_SIZE as u64 - 100;
    let result = vol.read_at(&dev, &alloc, inode_id, offset, 200).unwrap();
    assert_eq!(result.len(), 200);
    assert_eq!(result, &data[offset as usize..(offset as usize + 200)]);
}

#[test]
fn read_compressed_past_eof() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xDDu8; 10000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Read past EOF
    let result = vol.read_at(&dev, &alloc, inode_id, 10000, 100).unwrap();
    assert!(result.is_empty());

    // Read that extends past EOF — should clamp
    let result = vol.read_at(&dev, &alloc, inode_id, 9900, 200).unwrap();
    assert_eq!(result.len(), 100);
    assert_eq!(result, &data[9900..10000]);
}

#[test]
fn read_compressed_missing_xattr_error() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create file, set compressed flag but do NOT set xattr
    let inode = vol.create_inode(&dev, &mut alloc, InodeType::File).unwrap();
    let id = inode.id;
    let mut inode = vol.get_inode(&dev, id).unwrap();
    inode.set_compressed(true);
    inode.size = 1000;
    vol.update_inode(&dev, &mut alloc, &inode).unwrap();

    let result = vol.read_at(&dev, &alloc, id, 0, 100);
    assert!(result.is_err());
}

// ── Decompress-on-write / truncate tests (Sprint 10 B4) ────────────

#[test]
fn write_decompresses_file() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xAAu8; 50000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Verify it's compressed
    let inode = vol.get_inode(&dev, inode_id).unwrap();
    assert!(inode.is_compressed());

    // Write triggers decompression
    vol.write_at(&dev, &mut alloc, inode_id, 0, &[0xBB; 10]).unwrap();

    // Should no longer be compressed
    let inode = vol.get_inode(&dev, inode_id).unwrap();
    assert!(!inode.is_compressed());
}

#[test]
fn write_after_decompress_data_correct() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let mut data = vec![0xAAu8; 50000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Write 10 bytes at offset 100
    vol.write_at(&dev, &mut alloc, inode_id, 100, &[0xBB; 10]).unwrap();

    // Expected: data[100..110] = 0xBB, rest unchanged
    data[100..110].fill(0xBB);
    let result = vol.read_at(&dev, &alloc, inode_id, 0, 50000).unwrap();
    assert_eq!(result, data);
}

#[test]
fn write_at_offset_decompresses() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xCCu8; 30000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Write at end
    vol.write_at(&dev, &mut alloc, inode_id, 29990, &[0xFF; 10]).unwrap();

    let inode = vol.get_inode(&dev, inode_id).unwrap();
    assert!(!inode.is_compressed());

    let result = vol.read_at(&dev, &alloc, inode_id, 29990, 10).unwrap();
    assert_eq!(result, vec![0xFF; 10]);
}

#[test]
fn truncate_zero_frees_compressed() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xDDu8; 50000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    let inode = vol.get_inode(&dev, inode_id).unwrap();
    assert!(inode.is_compressed());

    // Truncate to 0 — fast path, no decompression needed
    vol.truncate(&dev, &mut alloc, inode_id, 0).unwrap();

    let inode = vol.get_inode(&dev, inode_id).unwrap();
    assert!(!inode.is_compressed());
    assert_eq!(inode.size, 0);
    assert!(inode.extents.is_empty());
}

#[test]
fn truncate_shrink_decompresses() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0xEEu8; 50000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Truncate to half
    vol.truncate(&dev, &mut alloc, inode_id, 25000).unwrap();

    let inode = vol.get_inode(&dev, inode_id).unwrap();
    assert!(!inode.is_compressed());
    assert_eq!(inode.size, 25000);

    // Data up to 25000 should still be correct
    let result = vol.read_at(&dev, &alloc, inode_id, 0, 25000).unwrap();
    assert_eq!(result, vec![0xEE; 25000]);
}

#[test]
fn truncate_extend_decompresses() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0x11u8; 10000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Extend to 20000
    vol.truncate(&dev, &mut alloc, inode_id, 20000).unwrap();

    let inode = vol.get_inode(&dev, inode_id).unwrap();
    assert!(!inode.is_compressed());
    assert_eq!(inode.size, 20000);

    // First 10000 bytes should be original data
    let result = vol.read_at(&dev, &alloc, inode_id, 0, 10000).unwrap();
    assert_eq!(result, vec![0x11; 10000]);

    // Extended region should be zero-filled
    let result = vol.read_at(&dev, &alloc, inode_id, 10000, 10000).unwrap();
    assert_eq!(result, vec![0; 10000]);
}

#[test]
fn decompress_removes_xattr() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0x22u8; 20000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Verify xattr exists
    let xattrs = vol.list_xattrs(&dev, inode_id).unwrap();
    assert!(xattrs.contains(&COMPRESSION_XATTR_NAME.to_string()));

    // Write triggers decompression
    vol.write_at(&dev, &mut alloc, inode_id, 0, &[0xFF]).unwrap();

    // Xattr should be gone
    let xattrs = vol.list_xattrs(&dev, inode_id).unwrap();
    assert!(!xattrs.contains(&COMPRESSION_XATTR_NAME.to_string()));
}

#[test]
fn decompress_clears_flag() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let data = vec![0x33u8; 20000];
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    assert!(vol.get_inode(&dev, inode_id).unwrap().is_compressed());

    vol.write_at(&dev, &mut alloc, inode_id, 0, &[0xFF]).unwrap();

    assert!(!vol.get_inode(&dev, inode_id).unwrap().is_compressed());
}

#[test]
fn uncompressed_file_unchanged_by_write() {
    let (_dir, dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Normal (uncompressed) file
    let inode = vol.create_inode(&dev, &mut alloc, InodeType::File).unwrap();
    let id = inode.id;
    vol.write_at(&dev, &mut alloc, id, 0, &[0xAA; 1000]).unwrap();

    // Writing to an uncompressed file should work normally
    vol.write_at(&dev, &mut alloc, id, 0, &[0xBB; 10]).unwrap();

    let inode = vol.get_inode(&dev, id).unwrap();
    assert!(!inode.is_compressed());
    assert_eq!(inode.size, 1000);

    let result = vol.read_at(&dev, &alloc, id, 0, 10).unwrap();
    assert_eq!(result, vec![0xBB; 10]);
}

#[test]
fn decompress_multi_chunk_file() {
    let (_dir, dev, mut alloc) = setup(1000);
    let mut vol = Volume::format(&dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // ~160KB = 3 chunks (64KB + 64KB + 32KB)
    let total = COMPRESSION_CHUNK_SIZE * 2 + COMPRESSION_CHUNK_SIZE / 2;
    let mut data = Vec::with_capacity(total);
    for i in 0..total {
        data.push((i % 251) as u8);
    }
    let inode_id = setup_compressed_file(&dev, &mut alloc, &mut vol, &data);

    // Write triggers decompression of all 3 chunks
    vol.write_at(&dev, &mut alloc, inode_id, 0, &[0xFF; 5]).unwrap();

    let inode = vol.get_inode(&dev, inode_id).unwrap();
    assert!(!inode.is_compressed());
    assert_eq!(inode.size as usize, total);

    // Verify data integrity after decompression
    let mut expected = data.clone();
    expected[..5].fill(0xFF);
    let result = vol.read_at(&dev, &alloc, inode_id, 0, total as u64).unwrap();
    assert_eq!(result, expected);
}

// ── Cross-volume move tests (Sprint 11 B2) ────────────────────────

/// Set up two omap-backed volumes sharing the same device and allocator.
fn setup_two_volumes(total_blocks: u64) -> (
    TempDir, BlockDevice, Allocator,
    Volume, crate::omap::ObjectMap,
    Volume, crate::omap::ObjectMap,
) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("two_vol.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }

    let mut omap1 = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let vol1 = Volume::format_with_omap(&dev, &mut alloc, &mut omap1, 1, "src", 0, 0).unwrap();

    let mut omap2 = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let vol2 = Volume::format_with_omap(&dev, &mut alloc, &mut omap2, 2, "dst", 0, 0).unwrap();

    (dir, dev, alloc, vol1, omap1, vol2, omap2)
}

#[test]
fn move_file_cross_volume_basic() {
    let (_dir, dev, mut alloc, mut vol1, mut omap1, mut vol2, mut omap2) = setup_two_volumes(2000);

    // Create file in vol1.
    let f = vol1.create_inode_with_omap(&dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.write_file_with_omap(&dev, &mut alloc, &mut omap1, f.id, b"cross volume data").unwrap();
    vol1.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap1, ROOT_INODE, "test.txt", f.id, InodeType::File).unwrap();

    // Move from vol1 to vol2.
    let new_id = move_file_cross_volume(
        &dev, &mut alloc,
        &mut vol1, &mut omap1,
        &mut vol2, &mut omap2,
        ROOT_INODE, "test.txt",
        ROOT_INODE, "test.txt",
    ).unwrap();

    // File should exist in vol2.
    let data = vol2.read_at_with_omap(&dev, &alloc, &omap2, new_id, 0, 17).unwrap();
    assert_eq!(&data, b"cross volume data");

    // File should be gone from vol1.
    let entries = vol1.list_dir_entries_with_omap(&dev, &omap1, ROOT_INODE).unwrap();
    assert!(!entries.iter().any(|e| e.name == "test.txt"));
}

#[test]
fn move_file_preserves_metadata() {
    let (_dir, dev, mut alloc, mut vol1, mut omap1, mut vol2, mut omap2) = setup_two_volumes(2000);

    let f = vol1.create_inode_with_omap(&dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.write_file_with_omap(&dev, &mut alloc, &mut omap1, f.id, b"data").unwrap();
    vol1.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap1, ROOT_INODE, "f.txt", f.id, InodeType::File).unwrap();

    // Set mode, uid, gid on source.
    let mut inode = vol1.get_inode_with_omap(&dev, &omap1, f.id).unwrap();
    inode.mode = 0o644;
    inode.uid = 1000;
    inode.gid = 1000;
    vol1.update_inode_with_omap(&dev, &mut alloc, &mut omap1, &inode).unwrap();

    let new_id = move_file_cross_volume(
        &dev, &mut alloc,
        &mut vol1, &mut omap1,
        &mut vol2, &mut omap2,
        ROOT_INODE, "f.txt",
        ROOT_INODE, "f.txt",
    ).unwrap();

    let dst_inode = vol2.get_inode_with_omap(&dev, &omap2, new_id).unwrap();
    assert_eq!(dst_inode.mode, 0o644);
    assert_eq!(dst_inode.uid, 1000);
    assert_eq!(dst_inode.gid, 1000);
}

#[test]
fn move_file_copies_xattrs() {
    let (_dir, dev, mut alloc, mut vol1, mut omap1, mut vol2, mut omap2) = setup_two_volumes(2000);

    let f = vol1.create_inode_with_omap(&dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.write_file_with_omap(&dev, &mut alloc, &mut omap1, f.id, b"data").unwrap();
    vol1.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap1, ROOT_INODE, "x.txt", f.id, InodeType::File).unwrap();
    vol1.set_xattr_with_omap(&dev, &mut alloc, &mut omap1, f.id, "user.tag", b"hello", 0).unwrap();

    let new_id = move_file_cross_volume(
        &dev, &mut alloc,
        &mut vol1, &mut omap1,
        &mut vol2, &mut omap2,
        ROOT_INODE, "x.txt",
        ROOT_INODE, "x.txt",
    ).unwrap();

    let val = vol2.get_xattr_with_omap(&dev, &omap2, new_id, "user.tag").unwrap();
    assert_eq!(val, Some(b"hello".to_vec()));
}

#[test]
fn move_symlink_cross_volume() {
    let (_dir, dev, mut alloc, mut vol1, mut omap1, mut vol2, mut omap2) = setup_two_volumes(2000);

    let s = vol1.create_inode_with_omap(&dev, &mut alloc, &mut omap1, InodeType::Symlink).unwrap();
    vol1.write_file_with_omap(&dev, &mut alloc, &mut omap1, s.id, b"/target/path").unwrap();
    vol1.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap1, ROOT_INODE, "link", s.id, InodeType::Symlink).unwrap();

    let new_id = move_file_cross_volume(
        &dev, &mut alloc,
        &mut vol1, &mut omap1,
        &mut vol2, &mut omap2,
        ROOT_INODE, "link",
        ROOT_INODE, "link",
    ).unwrap();

    let data = vol2.read_at_with_omap(&dev, &alloc, &omap2, new_id, 0, 12).unwrap();
    assert_eq!(&data, b"/target/path");
    let inode = vol2.get_inode_with_omap(&dev, &omap2, new_id).unwrap();
    assert!(inode.is_symlink());
}

#[test]
fn move_rejects_directory() {
    let (_dir, dev, mut alloc, mut vol1, mut omap1, mut vol2, mut omap2) = setup_two_volumes(2000);

    let d = vol1.create_inode_with_omap(&dev, &mut alloc, &mut omap1, InodeType::Directory).unwrap();
    vol1.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap1, ROOT_INODE, "subdir", d.id, InodeType::Directory).unwrap();

    let result = move_file_cross_volume(
        &dev, &mut alloc,
        &mut vol1, &mut omap1,
        &mut vol2, &mut omap2,
        ROOT_INODE, "subdir",
        ROOT_INODE, "subdir",
    );
    assert!(matches!(result, Err(MoveError::IsDirectory { .. })));
}

#[test]
fn move_rejects_hardlinked() {
    let (_dir, dev, mut alloc, mut vol1, mut omap1, mut vol2, mut omap2) = setup_two_volumes(2000);

    let f = vol1.create_inode_with_omap(&dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.write_file_with_omap(&dev, &mut alloc, &mut omap1, f.id, b"data").unwrap();
    vol1.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap1, ROOT_INODE, "a", f.id, InodeType::File).unwrap();

    // Simulate hardlink (link_count=2).
    let mut inode = vol1.get_inode_with_omap(&dev, &omap1, f.id).unwrap();
    inode.link_count = 2;
    vol1.update_inode_with_omap(&dev, &mut alloc, &mut omap1, &inode).unwrap();

    let result = move_file_cross_volume(
        &dev, &mut alloc,
        &mut vol1, &mut omap1,
        &mut vol2, &mut omap2,
        ROOT_INODE, "a",
        ROOT_INODE, "a",
    );
    assert!(matches!(result, Err(MoveError::HardLinked { .. })));
}

#[test]
fn move_rejects_same_volume() {
    let (_dir, dev, mut alloc, mut vol1, mut omap1, _, _) = setup_two_volumes(2000);
    let mut omap1_dup = crate::omap::ObjectMap::with_root(omap1.root(), omap1.next_oid());

    let f = vol1.create_inode_with_omap(&dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap1, ROOT_INODE, "f", f.id, InodeType::File).unwrap();

    // Same volume (same volume_id) — should fail.
    let mut vol1_dup = Volume::open_versioned(vol1.record.clone(), 0);
    let result = move_file_cross_volume(
        &dev, &mut alloc,
        &mut vol1, &mut omap1,
        &mut vol1_dup, &mut omap1_dup,
        ROOT_INODE, "f",
        ROOT_INODE, "f2",
    );
    assert!(matches!(result, Err(MoveError::SameVolume)));
}

#[test]
fn move_different_dest_name() {
    let (_dir, dev, mut alloc, mut vol1, mut omap1, mut vol2, mut omap2) = setup_two_volumes(2000);

    let f = vol1.create_inode_with_omap(&dev, &mut alloc, &mut omap1, InodeType::File).unwrap();
    vol1.write_file_with_omap(&dev, &mut alloc, &mut omap1, f.id, b"renamed").unwrap();
    vol1.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap1, ROOT_INODE, "old.txt", f.id, InodeType::File).unwrap();

    let new_id = move_file_cross_volume(
        &dev, &mut alloc,
        &mut vol1, &mut omap1,
        &mut vol2, &mut omap2,
        ROOT_INODE, "old.txt",
        ROOT_INODE, "new.txt",
    ).unwrap();

    // Verify new name in dest.
    let entries = vol2.list_dir_entries_with_omap(&dev, &omap2, ROOT_INODE).unwrap();
    assert!(entries.iter().any(|e| e.name == "new.txt"));
    assert!(!entries.iter().any(|e| e.name == "old.txt"));

    let data = vol2.read_at_with_omap(&dev, &alloc, &omap2, new_id, 0, 7).unwrap();
    assert_eq!(&data, b"renamed");
}

// ── Volume rename tests (Sprint 11 B4) ────────────────────────────

#[test]
fn volume_rename_basic() {
    let (_dir, dev, mut alloc, mut omap) = setup_with_omap(500);
    let vol = Volume::format_with_omap(&dev, &mut alloc, &mut omap, 1, "alpha", 0, 0).unwrap();

    let mut cat_omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut cat_omap, &vol.record).unwrap();

    catalog.rename(&dev, &mut alloc, &mut cat_omap, "alpha", "beta").unwrap();

    // Old name gone.
    assert!(catalog.lookup_by_name(&dev, &cat_omap, "alpha").is_err());
    // New name exists.
    let rec = catalog.lookup_by_name(&dev, &cat_omap, "beta").unwrap();
    assert_eq!(rec.volume_id, 1);
    assert_eq!(rec.name, "beta");
}

#[test]
fn volume_rename_duplicate_fails() {
    let (_dir, dev, mut alloc, mut omap) = setup_with_omap(500);
    let vol1 = Volume::format_with_omap(&dev, &mut alloc, &mut omap, 1, "first", 0, 0).unwrap();

    let mut omap2 = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let vol2 = Volume::format_with_omap(&dev, &mut alloc, &mut omap2, 2, "second", 0, 0).unwrap();

    let mut cat_omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut cat_omap, &vol1.record).unwrap();
    catalog.insert(&dev, &mut alloc, &mut cat_omap, &vol2.record).unwrap();

    let result = catalog.rename(&dev, &mut alloc, &mut cat_omap, "first", "second");
    assert!(result.is_err(), "rename to existing name should fail");
}

#[test]
fn volume_rename_nonexistent_fails() {
    let (_dir, dev, mut alloc, mut omap) = setup_with_omap(500);
    let vol = Volume::format_with_omap(&dev, &mut alloc, &mut omap, 1, "exists", 0, 0).unwrap();

    let mut cat_omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut cat_omap, &vol.record).unwrap();

    let result = catalog.rename(&dev, &mut alloc, &mut cat_omap, "nope", "newname");
    assert!(result.is_err(), "rename nonexistent volume should fail");
}

// ── Volume set-quota / set-reserve tests (Sprint 11 B5) ──────────

#[test]
fn volume_set_quota_basic() {
    let (_dir, dev, mut alloc, mut omap) = setup_with_omap(500);
    let vol = Volume::format_with_omap(&dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();

    let mut cat_omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut cat_omap, &vol.record).unwrap();

    // Set quota.
    catalog.set_quota(&dev, &mut alloc, &mut cat_omap, "root", 100).unwrap();
    let rec = catalog.lookup_by_name(&dev, &cat_omap, "root").unwrap();
    assert_eq!(rec.quota_blocks, 100);

    // Remove quota (set to 0).
    catalog.set_quota(&dev, &mut alloc, &mut cat_omap, "root", 0).unwrap();
    let rec = catalog.lookup_by_name(&dev, &cat_omap, "root").unwrap();
    assert_eq!(rec.quota_blocks, 0);
}

#[test]
fn volume_set_quota_below_usage_fails() {
    let (_dir, dev, mut alloc, mut omap) = setup_with_omap(500);
    let mut vol = Volume::format_with_omap(&dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();

    // Write some data so used_blocks > 0.
    let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0xAAu8; 4096 * 5]).unwrap();

    let mut cat_omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut cat_omap, &vol.record).unwrap();

    // Try to set quota below current usage — should fail.
    let result = catalog.set_quota(&dev, &mut alloc, &mut cat_omap, "root", 1);
    assert!(result.is_err(), "quota below used_blocks should fail");
}

#[test]
fn volume_set_reserve_basic() {
    let (_dir, dev, mut alloc, mut omap) = setup_with_omap(500);
    let vol = Volume::format_with_omap(&dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();

    let mut cat_omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut cat_omap, &vol.record).unwrap();

    catalog.set_reserve(&dev, &mut alloc, &mut cat_omap, "root", 50, 500).unwrap();
    let rec = catalog.lookup_by_name(&dev, &cat_omap, "root").unwrap();
    assert_eq!(rec.reserve_blocks, 50);
}

#[test]
fn volume_set_reserve_overcommit_fails() {
    let (_dir, dev, mut alloc, mut omap) = setup_with_omap(500);
    let vol1 = Volume::format_with_omap(&dev, &mut alloc, &mut omap, 1, "vol1", 0, 200).unwrap();

    let mut omap2 = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let vol2 = Volume::format_with_omap(&dev, &mut alloc, &mut omap2, 2, "vol2", 0, 0).unwrap();

    let mut cat_omap = crate::omap::ObjectMap::new(crate::omap::OID_FIRST);
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut cat_omap, &vol1.record).unwrap();
    catalog.insert(&dev, &mut alloc, &mut cat_omap, &vol2.record).unwrap();

    // vol1 has reserve=200. Setting vol2 reserve=400 → total=600 > 500 blocks.
    let result = catalog.set_reserve(&dev, &mut alloc, &mut cat_omap, "vol2", 400, 500);
    assert!(result.is_err(), "reserve overcommit should fail");
}

// ── Bulk read tests (Sprint 13.9 D1) ──────────────────────────────

#[test]
fn read_at_bulk_multi_block() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    // Write data spanning 3 blocks (3 × 4096 = 12288 bytes).
    let data: Vec<u8> = (0u8..=255).cycle().take(BLOCK_SIZE * 3).collect();
    vol.write_at(&mut dev, &mut alloc, file.id, 0, &data).unwrap();

    // Full read: all 3 blocks.
    let got = vol.read_at(&dev, &alloc, file.id, 0, data.len() as u64).unwrap();
    assert_eq!(got.len(), data.len());
    assert_eq!(got, data);

    // Partial read crossing block boundary: offset 4090, len 20.
    let partial = vol.read_at(&dev, &alloc, file.id, 4090, 20).unwrap();
    assert_eq!(partial.len(), 20);
    assert_eq!(partial, &data[4090..4110]);

    // Read middle block only.
    let mid = vol.read_at(&dev, &alloc, file.id, BLOCK_SIZE as u64, BLOCK_SIZE as u64).unwrap();
    assert_eq!(mid.len(), BLOCK_SIZE);
    assert_eq!(mid, &data[BLOCK_SIZE..BLOCK_SIZE * 2]);
}

#[test]
fn read_at_bulk_cross_extent_boundary() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create a file, write 5 blocks of data.
    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data: Vec<u8> = (0u8..=255).cycle().take(BLOCK_SIZE * 5).collect();
    vol.write_at(&mut dev, &mut alloc, file.id, 0, &data).unwrap();

    // Read back the full file — exercises bulk read across whatever extent
    // layout the allocator produced.
    let got = vol.read_at(&dev, &alloc, file.id, 0, data.len() as u64).unwrap();
    assert_eq!(got, data, "bulk read must match written data byte-for-byte");

    // Verify partial reads at each block boundary.
    for blk in 0..5 {
        let off = blk * BLOCK_SIZE;
        let chunk = vol.read_at(&dev, &alloc, file.id, off as u64, BLOCK_SIZE as u64).unwrap();
        assert_eq!(chunk, &data[off..off + BLOCK_SIZE],
            "block {} mismatch", blk);
    }
}

// ── Bulk write tests (Sprint 13.9 D2) ─────────────────────────────

#[test]
fn write_at_bulk_multi_block() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();

    // Write 3 blocks via bulk path.
    let data: Vec<u8> = (0u8..=255).cycle().take(BLOCK_SIZE * 3).collect();
    let written = vol.write_at(&mut dev, &mut alloc, file.id, 0, &data).unwrap();
    assert_eq!(written, data.len());

    // Read back and verify byte-for-byte match.
    let got = vol.read_at(&dev, &alloc, file.id, 0, data.len() as u64).unwrap();
    assert_eq!(got, data);

    // Overwrite middle block via offset.
    let patch = vec![0xFFu8; BLOCK_SIZE];
    vol.write_at(&mut dev, &mut alloc, file.id, BLOCK_SIZE as u64, &patch).unwrap();

    let got2 = vol.read_at(&dev, &alloc, file.id, 0, data.len() as u64).unwrap();
    assert_eq!(&got2[..BLOCK_SIZE], &data[..BLOCK_SIZE], "first block unchanged");
    assert_eq!(&got2[BLOCK_SIZE..BLOCK_SIZE * 2], &patch[..], "middle block overwritten");
    assert_eq!(&got2[BLOCK_SIZE * 2..], &data[BLOCK_SIZE * 2..], "last block unchanged");
}

#[test]
fn write_at_bulk_cow_preserves_shared() {
    use crate::clone;
    let (_dir, mut dev, mut alloc) = setup(800);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Create original file with 4 blocks of data.
    let orig = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data: Vec<u8> = (0u8..=255).cycle().take(BLOCK_SIZE * 4).collect();
    vol.write_at(&mut dev, &mut alloc, orig.id, 0, &data).unwrap();

    // Clone the file (reflink — shares all blocks).
    let clone_inode = clone::clone_file(&mut dev, &mut alloc, &mut vol, orig.id).unwrap();
    let clone_id = clone_inode.id;

    // Write to the clone — CoW should allocate new blocks for modified data.
    let patch = vec![0xBBu8; BLOCK_SIZE * 2];
    vol.write_at(&mut dev, &mut alloc, clone_id, BLOCK_SIZE as u64, &patch).unwrap();

    // Original must be unchanged.
    let orig_data = vol.read_at(&dev, &alloc, orig.id, 0, data.len() as u64).unwrap();
    assert_eq!(orig_data, data, "original file must be unchanged after clone write");

    // Clone should have modified data.
    let clone_data = vol.read_at(&dev, &alloc, clone_id, 0, data.len() as u64).unwrap();
    assert_eq!(&clone_data[..BLOCK_SIZE], &data[..BLOCK_SIZE], "clone block 0 unchanged");
    assert_eq!(&clone_data[BLOCK_SIZE..BLOCK_SIZE * 3], &patch[..], "clone blocks 1-2 overwritten");
    assert_eq!(&clone_data[BLOCK_SIZE * 3..], &data[BLOCK_SIZE * 3..], "clone block 3 unchanged");
}

// ── Per-File Encryption Tests ────────────────────────────────────────

#[test]
fn read_write_encrypted_file() {
    use crate::crypto::{Vek, FEK_XATTR_NAME};
    use crate::omap::{ObjectMap, OID_FIRST};
    use crate::inode::InodeType;
    use crate::block::BLOCK_SIZE;

    let (_dir, mut dev, mut alloc) = setup(500);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();

    // Install a per-file VEK.
    let vek = Vek::generate();
    vol.set_per_file_vek(vek);
    vol.record.encryption_mode = 2;

    // Create an encrypted file.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.encrypt_inode_with_omap(&mut dev, &mut alloc, &mut omap, file.id).unwrap();

    // Verify encrypted flag is set.
    let inode = vol.get_inode_with_omap(&dev, &omap, file.id).unwrap();
    assert!(inode.is_encrypted(), "inode must have encrypted flag set");

    // Verify FEK xattr exists.
    let fek_id = vol.get_xattr_with_omap(&dev, &omap, file.id, FEK_XATTR_NAME).unwrap();
    assert!(fek_id.is_some(), "encrypted inode must have fek_id xattr");
    assert_eq!(fek_id.unwrap().len(), 16, "fek_id must be 16 bytes");

    // Write data to the encrypted file.
    let data: Vec<u8> = (0..BLOCK_SIZE * 3).map(|i| (i % 251) as u8).collect();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, &data).unwrap();

    // Read it back — should decrypt transparently.
    let readback = vol.read_at_with_omap(&dev, &alloc, &omap, file.id, 0, data.len() as u64).unwrap();
    assert_eq!(readback, data, "decrypted data must match original");

    // Verify that raw blocks on disk differ from plaintext (they're ciphertext).
    let inode2 = vol.get_inode_with_omap(&dev, &omap, file.id).unwrap();
    let phys_addr = inode2.extents[0].start;
    let mut raw_block = [0u8; BLOCK_SIZE];
    dev.read_block(phys_addr, &mut raw_block).unwrap();
    // Raw block should NOT equal the plaintext data (it's encrypted).
    assert_ne!(&raw_block[..], &data[..BLOCK_SIZE],
        "raw block on disk must be ciphertext, not plaintext");
}

#[test]
fn clone_encrypted_file_shared_blocks() {
    use crate::crypto::Vek;
    use crate::omap::{ObjectMap, OID_FIRST};
    use crate::inode::InodeType;
    use crate::clone::clone_file_with_omap;
    use crate::block::BLOCK_SIZE;

    let (_dir, mut dev, mut alloc) = setup(500);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();

    let vek = Vek::generate();
    vol.set_per_file_vek(vek);
    vol.record.encryption_mode = 2;

    // Create and encrypt a file.
    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.encrypt_inode_with_omap(&mut dev, &mut alloc, &mut omap, file.id).unwrap();

    // Write data to the original.
    let data: Vec<u8> = (0..BLOCK_SIZE * 4).map(|i| ((i * 7 + 13) % 256) as u8).collect();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, &data).unwrap();

    // Clone the encrypted file.
    let clone_inode = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, file.id).unwrap();

    // Both inodes should be encrypted.
    let orig = vol.get_inode_with_omap(&dev, &omap, file.id).unwrap();
    let cloned = vol.get_inode_with_omap(&dev, &omap, clone_inode.id).unwrap();
    assert!(orig.is_encrypted(), "original must be encrypted");
    assert!(cloned.is_encrypted(), "clone must be encrypted");

    // Both should have the same FEK xattr (same encryption_id → same FEK → shared blocks work).
    let orig_fek = vol.get_xattr_with_omap(&dev, &omap, file.id, crate::crypto::FEK_XATTR_NAME).unwrap().unwrap();
    let clone_fek = vol.get_xattr_with_omap(&dev, &omap, clone_inode.id, crate::crypto::FEK_XATTR_NAME).unwrap().unwrap();
    assert_eq!(orig_fek, clone_fek, "clone must have same encryption_id");

    // Both should share blocks (same physical addresses).
    assert_eq!(orig.extents, cloned.extents, "clone must share same extents");

    // Both should read back the same data.
    let orig_data = vol.read_at_with_omap(&dev, &alloc, &omap, file.id, 0, data.len() as u64).unwrap();
    let clone_data = vol.read_at_with_omap(&dev, &alloc, &omap, clone_inode.id, 0, data.len() as u64).unwrap();
    assert_eq!(orig_data, data, "original must read correctly");
    assert_eq!(clone_data, data, "clone must read correctly");
}

/// Writing to a SHARED block of an encrypted file must re-encrypt with the
/// new block address as XTS tweak. The old code re-encrypted with the old
/// address and let cow relocate the ciphertext — both the written region and
/// the untouched remainder of the block then decrypted to garbage.
#[test]
fn write_to_shared_encrypted_block_retweaks() {
    use crate::crypto::Vek;
    use crate::omap::{ObjectMap, OID_FIRST};
    use crate::inode::InodeType;
    use crate::clone::clone_file_with_omap;
    use crate::block::BLOCK_SIZE;

    let (_dir, mut dev, mut alloc) = setup(500);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();
    vol.set_per_file_vek(Vek::generate());
    vol.record.encryption_mode = 2;

    let file = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.encrypt_inode_with_omap(&mut dev, &mut alloc, &mut omap, file.id).unwrap();

    let data: Vec<u8> = (0..BLOCK_SIZE * 3).map(|i| ((i * 11 + 5) % 256) as u8).collect();
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id, 0, &data).unwrap();

    // Share the blocks (rc goes to 2) so the next write takes the CoW path.
    let clone = clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, file.id).unwrap();

    // Partial overwrite of the middle block of the ORIGINAL — forces
    // decrypt → splice → relocate → re-encrypt.
    let patch = vec![0xEE; 100];
    vol.write_at_with_omap(&mut dev, &mut alloc, &mut omap, file.id,
        BLOCK_SIZE as u64 + 50, &patch).unwrap();

    let mut expected = data.clone();
    expected[BLOCK_SIZE + 50..BLOCK_SIZE + 150].copy_from_slice(&patch);

    let got = vol.read_at_with_omap(&dev, &alloc, &omap, file.id, 0, data.len() as u64).unwrap();
    assert_eq!(got, expected,
        "original must decrypt correctly after CoW relocation of an encrypted block");

    // The clone still sees the ORIGINAL content through the old (shared) block.
    let clone_data = vol.read_at_with_omap(&dev, &alloc, &omap, clone.id, 0, data.len() as u64).unwrap();
    assert_eq!(clone_data, data, "clone must be untouched by the original's CoW write");

    // Truncate to mid-block: tail zeroing must also survive decryption.
    let cut = BLOCK_SIZE as u64 + 100;
    vol.truncate_with_omap(&mut dev, &mut alloc, &mut omap, file.id, cut).unwrap();
    let after = vol.read_at_with_omap(&dev, &alloc, &omap, file.id, 0, cut).unwrap();
    assert_eq!(after, expected[..cut as usize],
        "encrypted truncate tail-zero must not corrupt the kept bytes");
}

/// Deleting an inode must free its xattr B-tree. Every per-file-encrypted
/// file carries engram.fek_id, so this leak grew with every unlink.
#[test]
fn delete_inode_frees_xattr_tree() {
    use crate::omap::{ObjectMap, OID_FIRST};
    use crate::inode::InodeType;

    let (_dir, mut dev, mut alloc) = setup(500);
    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();

    let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.set_xattr_with_omap(&mut dev, &mut alloc, &mut omap, f.id, "user.a", b"v1", 0).unwrap();
    vol.set_xattr_with_omap(&mut dev, &mut alloc, &mut omap, f.id, "user.b", b"v2", 0).unwrap();

    let inode = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
    let root_oid = inode.xattr_tree_root;
    assert_ne!(root_oid, 0, "xattrs must have created a tree");
    let root_phys = omap.lookup(&dev, root_oid).unwrap();
    assert!(!alloc.is_free(root_phys).unwrap(), "tree root block allocated");

    vol.delete_inode_with_omap(&mut dev, &mut alloc, &mut omap, f.id).unwrap();

    assert!(alloc.is_free(root_phys).unwrap(),
        "xattr tree root block must be freed with the inode");
    assert!(omap.lookup(&dev, root_oid).is_err(),
        "xattr tree root OID must be removed from the live omap");
}

// ── Sprint 13.15: Parent directory timestamps ────────────────────────

#[test]
fn save_dir_updates_modified_and_changed() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();

    // Record root inode timestamps right after format.
    let root_before = vol.get_inode(&mut dev, ROOT_INODE).unwrap();
    let modified_before = root_before.modified;
    let changed_before = root_before.changed;

    // Small delay to ensure timestamp differs.
    std::thread::sleep(std::time::Duration::from_millis(2));

    // Add a child — triggers save_dir.
    let child = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    vol.add_dir_entry(&mut dev, &mut alloc, ROOT_INODE, "child.txt", child.id, InodeType::File).unwrap();

    // Both modified and changed should have advanced.
    let root_after = vol.get_inode(&mut dev, ROOT_INODE).unwrap();
    assert!(root_after.modified > modified_before,
        "parent modified must advance on add_dir_entry");
    assert!(root_after.changed > changed_before,
        "parent changed must advance on add_dir_entry");
    assert_eq!(root_after.modified, root_after.changed,
        "modified and changed should be identical (same now_ns call)");
}

// ── Read-path verification of recorded checksums ───────────────────
//
// The recorded CRC covers the STORED bytes — ciphertext on a
// volume-wide-encrypted image, by design, so keyless scrub checks the same
// bytes. Corruption below is introduced behind the filesystem's back with a
// raw write to the image file. The intact-read controls matter more than
// the detections: a verifier that checksums the decrypted buffer passes
// both plaintext tests and still reports every intact block of an
// encrypted volume as rot.

/// Write a 3-block file with every data block sampled, and flush the block
/// cache so the platter holds what a crash would leave behind (a dirty
/// cache entry would legitimately mask the raw corruption from
/// `read_block_stored`).
fn setup_sampled_file(encrypted: bool) -> (TempDir, BlockDevice, Allocator, Volume, crate::inode::Inode, Vec<u8>) {
    let (dir, mut dev, mut alloc) = setup(500);
    if encrypted {
        dev.set_encryption_key(crate::crypto::Vek::generate(), FIRST_DATA_BLOCK);
    }
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    vol.sampling_factor = 1; // every data block gets a recorded checksum
    let file = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data: Vec<u8> = (0..BLOCK_SIZE * 3).map(|i| ((i * 31 + 7) % 256) as u8).collect();
    vol.write_file(&mut dev, &mut alloc, file.id, &data).unwrap();
    dev.sync().unwrap();
    let inode = vol.get_inode(&dev, file.id).unwrap();
    (dir, dev, alloc, vol, inode, data)
}

/// First data block of `inode` that carries a recorded checksum.
fn first_recorded_block(dev: &BlockDevice, alloc: &Allocator, inode: &crate::inode::Inode) -> u64 {
    for ext in &inode.extents {
        if ext.is_hole() {
            continue;
        }
        for i in 0..ext.count {
            let addr = ext.start + i;
            if alloc.block_checksum(dev, addr).is_some() {
                return addr;
            }
        }
    }
    panic!("sampling_factor=1 must have recorded a checksum for every data block");
}

/// Flip one byte of a block directly on the image, bypassing the device
/// cache — rot the filesystem cannot see until it reads the platter.
fn corrupt_platter_byte(dir: &TempDir, addr: u64) {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut f = std::fs::OpenOptions::new()
        .read(true).write(true)
        .open(dir.path().join("test.img")).unwrap();
    let off = addr * BLOCK_SIZE as u64;
    let mut byte = [0u8; 1];
    f.seek(SeekFrom::Start(off)).unwrap();
    f.read_exact(&mut byte).unwrap();
    byte[0] ^= 0xFF;
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(&byte).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn read_detects_rotted_block_with_recorded_checksum() {
    let (dir, dev, alloc, vol, inode, data) = setup_sampled_file(false);
    let addr = first_recorded_block(&dev, &alloc, &inode);
    corrupt_platter_byte(&dir, addr);

    let err = vol.read_at(&dev, &alloc, inode.id, 0, data.len() as u64).unwrap_err();
    match err {
        VolumeError::DataChecksumMismatch { addr: got, expected, computed } => {
            assert_eq!(got, addr, "mismatch must name the rotted block");
            assert_ne!(expected, computed);
        }
        other => panic!("expected DataChecksumMismatch at block {}, got: {}", addr, other),
    }
}

#[test]
fn read_with_recorded_checksums_intact_is_byte_identical() {
    let (_dir, dev, alloc, vol, inode, data) = setup_sampled_file(false);
    let _ = first_recorded_block(&dev, &alloc, &inode); // the control must exercise verification

    let got = vol.read_at(&dev, &alloc, inode.id, 0, data.len() as u64).unwrap();
    assert_eq!(got, data, "intact file with recorded checksums must read back exactly");
    // Second read goes through the already-filled checksum mirror.
    let got2 = vol.read_at(&dev, &alloc, inode.id, 0, data.len() as u64).unwrap();
    assert_eq!(got2, data);
}

#[test]
fn encrypted_volume_read_detects_rotted_ciphertext() {
    let (dir, dev, alloc, vol, inode, data) = setup_sampled_file(true);
    let addr = first_recorded_block(&dev, &alloc, &inode);
    corrupt_platter_byte(&dir, addr);

    let err = vol.read_at(&dev, &alloc, inode.id, 0, data.len() as u64).unwrap_err();
    match err {
        VolumeError::DataChecksumMismatch { addr: got, .. } => {
            assert_eq!(got, addr, "mismatch must name the rotted block");
        }
        other => panic!("expected DataChecksumMismatch at block {}, got: {}", addr, other),
    }
}

#[test]
fn encrypted_volume_intact_read_is_byte_identical() {
    let (_dir, dev, alloc, vol, inode, data) = setup_sampled_file(true);
    let _ = first_recorded_block(&dev, &alloc, &inode);

    // The recorded CRC covers the ciphertext; an intact encrypted volume
    // must read byte-identical. This is the control a verifier checksums
    // the decrypted buffer would fail.
    let got = vol.read_at(&dev, &alloc, inode.id, 0, data.len() as u64).unwrap();
    assert_eq!(got, data, "intact encrypted file must read back exactly");
}

/// If the read path stops honouring the volume's slot, a file written by a
/// non-default volume must come back as garbage. This is the regression pin
/// for the critical asymmetry the review demonstrated.
#[test]
fn a_volume_on_its_own_slot_reads_back_what_it_wrote() {
    use crate::crypto::Keybag;
    use crate::block::BlockDevice;
    use crate::allocator::Allocator;
    use crate::omap::{ObjectMap, OID_FIRST};
    use crate::inode::InodeType;

    let (_d, mut dev, mut alloc, _unused) = setup_with_omap(600);
    let (_kb, vek1) = Keybag::create(b"volume one").unwrap();
    let (_kb2, vek2) = Keybag::create(b"volume two").unwrap();
    dev.set_encryption_key(vek1, 64);
    let slot2 = dev.add_volume_key("second", vek2);

    let mut omap = ObjectMap::new(OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 2, "second", 0, 0).unwrap();
    vol.set_key_id(slot2);
    let mut omap = omap.keyed(slot2);

    let payload = vec![0x7Eu8; 9000];
    let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &payload).unwrap();
    dev.sync().unwrap();

    let got = vol.read_at_with_omap(&dev, &alloc, &omap, f.id, 0, payload.len() as u64).unwrap();
    assert_eq!(got, payload,
        "a volume on slot {} wrote its data under its own key and read it back \
         under another — the read path is not honouring Volume::key_id()", slot2);
}
