use super::*;
use crate::allocator::Allocator;
use crate::block::{BlockDevice, BLOCK_SIZE, zero_block, KEY_VOLUME_DEFAULT};
use tempfile::TempDir;

/// Helper: create device + allocator, reserve first `reserved` blocks for metadata.
fn setup(total_blocks: u64, reserved: u64) -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(0, 2, total_blocks, 0);
    for _ in 0..reserved {
        alloc.alloc().unwrap();
    }
    (dir, dev, alloc)
}

fn make_data(fill: u8) -> Block {
    [fill; BLOCK_SIZE]
}

fn read_back(dev: &mut BlockDevice, addr: u64) -> Block {
    let mut buf = zero_block();
    dev.read_block(addr, &mut buf).unwrap();
    buf
}

// ── alloc_and_write ─────────────────────────────────────────────────

#[test]
fn alloc_and_write_basic() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);
    let data = make_data(0xAA);
    let addr = alloc_and_write(&mut dev, &mut alloc, &data, 0, KEY_VOLUME_DEFAULT).unwrap();

    assert_eq!(alloc.refcount(addr).unwrap(), 1);
    assert_eq!(read_back(&mut dev, addr), data);
}

// ── cow_write: sole owner writes in-place ───────────────────────────

#[test]
fn cow_write_sole_owner_in_place() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);

    let original = make_data(0xBB);
    let addr = alloc_and_write(&mut dev, &mut alloc, &original, 0, KEY_VOLUME_DEFAULT).unwrap();
    let free_before = alloc.free_count();

    let updated = make_data(0xCC);
    let new_addr = cow_write(&mut dev, &mut alloc, addr, &updated, 0, KEY_VOLUME_DEFAULT).unwrap();

    // Same address — no new block allocated.
    assert_eq!(new_addr, addr);
    assert_eq!(alloc.free_count(), free_before);
    assert_eq!(alloc.refcount(addr).unwrap(), 1);
    assert_eq!(read_back(&mut dev, addr), updated);
}

// ── cow_write: shared block triggers CoW ────────────────────────────

#[test]
fn cow_write_shared_block_copies() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);

    let original = make_data(0xDD);
    let addr = alloc_and_write(&mut dev, &mut alloc, &original, 0, KEY_VOLUME_DEFAULT).unwrap();
    clone_block(&mut alloc, addr).unwrap(); // refcount = 2
    let free_before = alloc.free_count();

    let updated = make_data(0xEE);
    let new_addr = cow_write(&mut dev, &mut alloc, addr, &updated, 0, KEY_VOLUME_DEFAULT).unwrap();

    // New address — CoW happened.
    assert_ne!(new_addr, addr);
    // Original block untouched (CONTRACT §2).
    assert_eq!(read_back(&mut dev, addr), original);
    // New block has updated data.
    assert_eq!(read_back(&mut dev, new_addr), updated);
    // Original refcount decremented to 1, new block has refcount 1.
    assert_eq!(alloc.refcount(addr).unwrap(), 1);
    assert_eq!(alloc.refcount(new_addr).unwrap(), 1);
    // One new block allocated, one unref (not freed since rc was 2→1).
    assert_eq!(alloc.free_count(), free_before - 1);
}

// ── cow_modify: read-modify-write ───────────────────────────────────

#[test]
fn cow_modify_sole_owner() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);

    let mut original = zero_block();
    original[0] = 0x01;
    original[1] = 0x02;
    let addr = alloc_and_write(&mut dev, &mut alloc, &original, 0, KEY_VOLUME_DEFAULT).unwrap();

    let new_addr = cow_modify(&mut dev, &mut alloc, addr, |block| {
        block[0] = 0xFF;
    }, 0, KEY_VOLUME_DEFAULT).unwrap();

    assert_eq!(new_addr, addr); // In-place.
    let data = read_back(&mut dev, addr);
    assert_eq!(data[0], 0xFF);
    assert_eq!(data[1], 0x02); // Unchanged byte preserved.
}

#[test]
fn cow_modify_shared_block() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);

    let mut original = zero_block();
    original[0] = 0x42;
    let addr = alloc_and_write(&mut dev, &mut alloc, &original, 0, KEY_VOLUME_DEFAULT).unwrap();
    clone_block(&mut alloc, addr).unwrap(); // refcount = 2

    let new_addr = cow_modify(&mut dev, &mut alloc, addr, |block| {
        block[0] = 0x99;
    }, 0, KEY_VOLUME_DEFAULT).unwrap();

    assert_ne!(new_addr, addr);
    // Original untouched.
    assert_eq!(read_back(&mut dev, addr)[0], 0x42);
    // New block has modification.
    assert_eq!(read_back(&mut dev, new_addr)[0], 0x99);
}

// ── clone_block + release_block: full lifecycle ─────────────────────

#[test]
fn clone_and_release_lifecycle() {
    let (_dir, _dev, mut alloc) = setup(100, 4);

    let addr = alloc.alloc().unwrap();
    let free_after_alloc = alloc.free_count();

    // Clone: refcount 1 → 2. No space consumed.
    let rc = clone_block(&mut alloc, addr).unwrap();
    assert_eq!(rc, 2);
    assert_eq!(alloc.free_count(), free_after_alloc);

    // Release one ref: 2 → 1. Block NOT freed.
    let rc = release_block(&mut alloc, addr).unwrap();
    assert_eq!(rc, 1);
    assert_eq!(alloc.free_count(), free_after_alloc);

    // Release last ref: 1 → 0. Block freed immediately.
    let rc = release_block(&mut alloc, addr).unwrap();
    assert_eq!(rc, 0);
    assert_eq!(alloc.free_count(), free_after_alloc + 1);
}

// ── Error cases ─────────────────────────────────────────────────────

#[test]
fn cow_write_unallocated_fails() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);
    let data = make_data(0x00);
    // Block 50 was never allocated (refcount 0).
    let result = cow_write(&mut dev, &mut alloc, 50, &data, 0, KEY_VOLUME_DEFAULT);
    assert!(result.is_err());
}

#[test]
fn cow_modify_unallocated_fails() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);
    let result = cow_modify(&mut dev, &mut alloc, 50, |_| {}, 0, KEY_VOLUME_DEFAULT);
    assert!(result.is_err());
}

// ── Data blocks are written verbatim ────────────────────────────────
//
// These tests used to assert the opposite: that sampled blocks got a CRC32C
// footer. That footer overwrote bytes [4092..4096] of the caller's data, so a
// file with full 4 KB blocks silently lost 4 bytes out of every sampled block.

#[test]
fn alloc_and_write_never_alters_data() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);
    let data = make_data(0xAA);
    // sampling_factor=1 used to mean "stamp every block".
    let addr = alloc_and_write(&mut dev, &mut alloc, &data, 1, KEY_VOLUME_DEFAULT).unwrap();
    assert_eq!(read_back(&mut dev, addr), data, "block must be byte-identical");
}

#[test]
fn cow_write_skips_unsampled() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);
    let data = make_data(0xBB);
    let addr = alloc_and_write(&mut dev, &mut alloc, &data, 0, KEY_VOLUME_DEFAULT).unwrap();
    assert_eq!(read_back(&mut dev, addr), data);
}

#[test]
fn cow_modify_never_alters_untouched_bytes() {
    let (_dir, mut dev, mut alloc) = setup(100, 4);
    let original = make_data(0xCC);
    let addr = alloc_and_write(&mut dev, &mut alloc, &original, 1, KEY_VOLUME_DEFAULT).unwrap();

    let new_addr = cow_modify(&mut dev, &mut alloc, addr, |block| {
        block[0] = 0x42;
    }, 1, KEY_VOLUME_DEFAULT).unwrap();

    let block = read_back(&mut dev, new_addr);
    assert_eq!(block[0], 0x42);
    let mut expected = original;
    expected[0] = 0x42;
    assert_eq!(block, expected, "only the modified byte may differ");
}
