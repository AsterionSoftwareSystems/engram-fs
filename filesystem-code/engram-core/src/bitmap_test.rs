use super::*;
use crate::block::BlockDevice;
use tempfile::TempDir;

fn make_bitmap(total_blocks: u64) -> Bitmap {
    Bitmap::new(0, total_blocks)
}

fn temp_device_and_bitmap(total_blocks: u64) -> (TempDir, BlockDevice, Bitmap) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let bm_blocks = bitmap_blocks_needed(total_blocks);
    // Device needs at least enough blocks for the bitmap itself
    let dev_blocks = total_blocks.max(bm_blocks);
    let dev = BlockDevice::create(&path, dev_blocks).unwrap();
    let bm = Bitmap::new(0, total_blocks);
    (dir, dev, bm)
}

#[test]
fn new_bitmap_all_free() {
    let bm = make_bitmap(100);
    assert_eq!(bm.free_count(), 100);
    assert_eq!(bm.used_count(), 0);
    assert_eq!(bm.total_blocks(), 100);
}

#[test]
fn alloc_returns_sequential() {
    let mut bm = make_bitmap(10);
    let a = bm.alloc().unwrap();
    let b = bm.alloc().unwrap();
    let c = bm.alloc().unwrap();
    assert_eq!(a, 0);
    assert_eq!(b, 1);
    assert_eq!(c, 2);
    assert_eq!(bm.free_count(), 7);
}

#[test]
fn set_used_and_free() {
    let mut bm = make_bitmap(10);
    bm.set_used(5).unwrap();
    assert!(bm.is_used(5).unwrap());
    assert!(bm.is_free(4).unwrap());
    assert_eq!(bm.free_count(), 9);

    bm.set_free(5).unwrap();
    assert!(bm.is_free(5).unwrap());
    assert_eq!(bm.free_count(), 10);
}

#[test]
fn double_use_fails() {
    let mut bm = make_bitmap(10);
    bm.set_used(3).unwrap();
    let result = bm.set_used(3);
    assert!(result.is_err());
}

#[test]
fn double_free_fails() {
    let mut bm = make_bitmap(10);
    let result = bm.set_free(0);
    assert!(result.is_err());
}

#[test]
fn out_of_range_fails() {
    let bm = make_bitmap(10);
    assert!(bm.is_free(10).is_err());
    assert!(bm.is_free(100).is_err());
}

#[test]
fn alloc_exhaustion() {
    let mut bm = make_bitmap(3);
    bm.alloc().unwrap();
    bm.alloc().unwrap();
    bm.alloc().unwrap();
    let result = bm.alloc();
    assert!(result.is_err());
    assert_eq!(bm.free_count(), 0);
}

#[test]
fn alloc_reuses_freed_block() {
    let mut bm = make_bitmap(3);
    let a = bm.alloc().unwrap();
    let _b = bm.alloc().unwrap();
    let _c = bm.alloc().unwrap();

    bm.set_free(a).unwrap();
    let d = bm.alloc().unwrap();
    assert_eq!(d, a); // Reuses the first freed block
}

#[test]
fn flush_and_load_roundtrip() {
    let (_dir, mut dev, mut bm) = temp_device_and_bitmap(100);
    bm.set_used(0).unwrap();
    bm.set_used(10).unwrap();
    bm.set_used(99).unwrap();
    bm.flush(&mut dev).unwrap();

    let loaded = Bitmap::load(&mut dev, 0, 100).unwrap();
    assert_eq!(loaded.free_count(), 97);
    assert!(loaded.is_used(0).unwrap());
    assert!(loaded.is_used(10).unwrap());
    assert!(loaded.is_used(99).unwrap());
    assert!(loaded.is_free(1).unwrap());
    assert!(loaded.is_free(50).unwrap());
}

#[test]
fn bitmap_blocks_needed_calculation() {
    // One bitmap block covers 32768 blocks
    assert_eq!(bitmap_blocks_needed(1), 1);
    assert_eq!(bitmap_blocks_needed(32768), 1);
    assert_eq!(bitmap_blocks_needed(32769), 2);
    assert_eq!(bitmap_blocks_needed(65536), 2);
}

// ── Chunk-scoped allocation ─────────────────────────────────────────

#[test]
fn alloc_in_chunk_basic() {
    let mut bm = make_bitmap(BITS_PER_BITMAP_BLOCK * 2); // 2 chunks
    // Mark first 10 blocks of chunk 0 as used.
    for i in 0..10 {
        bm.set_used(i).unwrap();
    }
    // Allocate in chunk 0, hint=0 — should skip the 10 used, return 10.
    let addr = bm.alloc_in_chunk(0, BITS_PER_BITMAP_BLOCK, 0).unwrap();
    assert_eq!(addr, Some(10));
}

#[test]
fn alloc_in_chunk_with_hint() {
    let mut bm = make_bitmap(BITS_PER_BITMAP_BLOCK);
    // Hint starts past block 0, so we get block at the hint position.
    let addr = bm.alloc_in_chunk(0, BITS_PER_BITMAP_BLOCK, 100).unwrap();
    assert_eq!(addr, Some(100));
}

#[test]
fn alloc_in_chunk_wraps_around() {
    let mut bm = make_bitmap(BITS_PER_BITMAP_BLOCK);
    // Use all blocks from hint=100 to end.
    for i in 100..BITS_PER_BITMAP_BLOCK {
        bm.set_used(i).unwrap();
    }
    // Allocate with hint=100 — should wrap around and find block 0.
    let addr = bm.alloc_in_chunk(0, BITS_PER_BITMAP_BLOCK, 100).unwrap();
    assert_eq!(addr, Some(0));
}

#[test]
fn alloc_in_chunk_full_returns_none() {
    let mut bm = make_bitmap(10);
    for i in 0..10 {
        bm.set_used(i).unwrap();
    }
    let result = bm.alloc_in_chunk(0, 10, 0).unwrap();
    assert_eq!(result, None);
}

#[test]
fn alloc_in_chunk_second_chunk() {
    let mut bm = make_bitmap(BITS_PER_BITMAP_BLOCK * 2);
    // Allocate in chunk 1 (starts at BITS_PER_BITMAP_BLOCK).
    let addr = bm.alloc_in_chunk(BITS_PER_BITMAP_BLOCK, BITS_PER_BITMAP_BLOCK, 0).unwrap();
    assert_eq!(addr, Some(BITS_PER_BITMAP_BLOCK));
}

#[test]
fn alloc_contiguous_in_chunk_basic() {
    let mut bm = make_bitmap(BITS_PER_BITMAP_BLOCK);
    let addr = bm.alloc_contiguous_in_chunk(0, BITS_PER_BITMAP_BLOCK, 5).unwrap();
    assert_eq!(addr, Some(0));
    // Blocks 0-4 should be used.
    for i in 0..5 {
        assert!(bm.is_used(i).unwrap());
    }
    assert!(bm.is_free(5).unwrap());
}

#[test]
fn alloc_contiguous_in_chunk_with_gap() {
    let mut bm = make_bitmap(100);
    // Use blocks 0-2, leaving a gap at 3-99.
    bm.set_used(0).unwrap();
    bm.set_used(1).unwrap();
    bm.set_used(2).unwrap();
    let addr = bm.alloc_contiguous_in_chunk(0, 100, 5).unwrap();
    assert_eq!(addr, Some(3));
}

#[test]
fn alloc_contiguous_in_chunk_not_enough() {
    let mut bm = make_bitmap(10);
    // Fragment: used, free, used, free, ...
    bm.set_used(0).unwrap();
    bm.set_used(2).unwrap();
    bm.set_used(4).unwrap();
    bm.set_used(6).unwrap();
    bm.set_used(8).unwrap();
    // No contiguous run of 3.
    let result = bm.alloc_contiguous_in_chunk(0, 10, 3).unwrap();
    assert_eq!(result, None);
}

#[test]
fn free_count_in_chunk_basic() {
    let mut bm = make_bitmap(BITS_PER_BITMAP_BLOCK * 2);
    // Use 10 blocks in chunk 0.
    for i in 0..10 {
        bm.set_used(i).unwrap();
    }
    assert_eq!(bm.free_count_in_chunk(0, BITS_PER_BITMAP_BLOCK), BITS_PER_BITMAP_BLOCK - 10);
    assert_eq!(bm.free_count_in_chunk(BITS_PER_BITMAP_BLOCK, BITS_PER_BITMAP_BLOCK), BITS_PER_BITMAP_BLOCK);
}
