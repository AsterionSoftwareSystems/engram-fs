use super::*;
use crate::block::BlockDevice;
use tempfile::TempDir;

// ── ChunkInfo serialization ─────────────────────────────────────────

#[test]
fn chunk_info_serialize_roundtrip() {
    let ci = ChunkInfo {
        addr: 32768,
        bitmap_block_index: 1,
        free_count: 12345,
        block_count: 32768,
        alloc_hint: 500,
    };
    let bytes = ci.to_bytes();
    assert_eq!(bytes.len(), CHUNK_INFO_SIZE);
    let ci2 = ChunkInfo::from_bytes(&bytes).unwrap();
    assert_eq!(ci, ci2);
}

#[test]
fn chunk_info_from_bytes_too_short() {
    let result = ChunkInfo::from_bytes(&[0u8; 10]);
    assert!(result.is_err());
}

// ── chunk_count / cib_blocks_needed ─────────────────────────────────

#[test]
fn chunk_count_exact_multiple() {
    // 65536 blocks = exactly 2 chunks
    assert_eq!(chunk_count(65536), 2);
}

#[test]
fn chunk_count_with_remainder() {
    // 65537 blocks = 2 full chunks + 1 partial = 3 chunks
    assert_eq!(chunk_count(65537), 3);
}

#[test]
fn chunk_count_single() {
    // 1000 blocks = 1 chunk
    assert_eq!(chunk_count(1000), 1);
}

#[test]
fn chunk_count_one_block() {
    assert_eq!(chunk_count(1), 1);
}

#[test]
fn cib_blocks_needed_small() {
    // 1000 blocks = 1 chunk → 1 CIB block
    assert_eq!(cib_blocks_needed(1000), 1);
}

#[test]
fn cib_blocks_needed_170_chunks() {
    // 170 chunks fit in 1 CIB block (ENTRIES_PER_CIB_BLOCK = 170)
    let blocks = 170 * CHUNK_SIZE;
    assert_eq!(cib_blocks_needed(blocks), 1);
}

#[test]
fn cib_blocks_needed_171_chunks() {
    // 171 chunks require 2 CIB blocks
    let blocks = 171 * CHUNK_SIZE;
    assert_eq!(cib_blocks_needed(blocks), 2);
}

// ── SpaceHerd::new ───────────────────────────────────────────────

#[test]
fn spaceherd_new_single_chunk() {
    let sm = SpaceHerd::new(1000, 64);
    assert_eq!(sm.len(), 1);
    assert_eq!(sm.chunk(0).addr, 0);
    assert_eq!(sm.chunk(0).block_count, 1000);
    assert_eq!(sm.chunk(0).free_count, 1000);
    assert_eq!(sm.chunk(0).alloc_hint, 0);
    assert_eq!(sm.cib_start(), 64);
    assert_eq!(sm.cib_block_count(), 1);
}

#[test]
fn spaceherd_new_two_chunks() {
    let total = CHUNK_SIZE * 2;
    let sm = SpaceHerd::new(total, 64);
    assert_eq!(sm.len(), 2);
    assert_eq!(sm.chunk(0).addr, 0);
    assert_eq!(sm.chunk(0).block_count, CHUNK_SIZE as u32);
    assert_eq!(sm.chunk(1).addr, CHUNK_SIZE);
    assert_eq!(sm.chunk(1).block_count, CHUNK_SIZE as u32);
}

#[test]
fn spaceherd_new_partial_last_chunk() {
    let total = CHUNK_SIZE + 100;
    let sm = SpaceHerd::new(total, 64);
    assert_eq!(sm.len(), 2);
    assert_eq!(sm.chunk(0).block_count, CHUNK_SIZE as u32);
    assert_eq!(sm.chunk(1).block_count, 100);
    assert_eq!(sm.chunk(1).free_count, 100);
}

// ── best_chunk / chunk_for_contiguous ───────────────────────────────

#[test]
fn best_chunk_picks_most_free() {
    let mut sm = SpaceHerd::new(CHUNK_SIZE * 3, 64);
    // Simulate chunk 0 having fewer free blocks.
    sm.update_free_count(0, -(CHUNK_SIZE as i64 - 100));
    // Simulate chunk 2 having fewer free blocks than chunk 1.
    sm.update_free_count(2, -(CHUNK_SIZE as i64 - 200));
    // Chunk 1 still has full free_count (32768).
    let best = sm.best_chunk().unwrap();
    assert_eq!(best, 1);
}

#[test]
fn best_chunk_all_full() {
    let mut sm = SpaceHerd::new(CHUNK_SIZE, 64);
    sm.update_free_count(0, -(CHUNK_SIZE as i64));
    assert!(sm.best_chunk().is_none());
}

#[test]
fn chunk_for_contiguous_finds_suitable() {
    let mut sm = SpaceHerd::new(CHUNK_SIZE * 3, 64);
    // Chunk 0: 100 free, chunk 1: all free, chunk 2: 50 free
    sm.update_free_count(0, -(CHUNK_SIZE as i64 - 100));
    sm.update_free_count(2, -(CHUNK_SIZE as i64 - 50));
    // Need 200 contiguous — only chunk 1 qualifies
    let idx = sm.chunk_for_contiguous(200).unwrap();
    assert_eq!(idx, 1);
}

#[test]
fn chunk_for_contiguous_none_available() {
    let mut sm = SpaceHerd::new(CHUNK_SIZE, 64);
    sm.update_free_count(0, -(CHUNK_SIZE as i64 - 10));
    assert!(sm.chunk_for_contiguous(100).is_none());
}

// ── chunk_of ────────────────────────────────────────────────────────

#[test]
fn chunk_of_basic() {
    let sm = SpaceHerd::new(CHUNK_SIZE * 4, 64);
    assert_eq!(sm.chunk_of(0), 0);
    assert_eq!(sm.chunk_of(CHUNK_SIZE - 1), 0);
    assert_eq!(sm.chunk_of(CHUNK_SIZE), 1);
    assert_eq!(sm.chunk_of(CHUNK_SIZE * 3 + 100), 3);
}

// ── update_free_count ───────────────────────────────────────────────

#[test]
fn update_free_count_decrement_and_increment() {
    let mut sm = SpaceHerd::new(CHUNK_SIZE, 64);
    assert_eq!(sm.chunk(0).free_count, CHUNK_SIZE as u32);

    sm.update_free_count(0, -1);
    assert_eq!(sm.chunk(0).free_count, CHUNK_SIZE as u32 - 1);

    sm.update_free_count(0, 1);
    assert_eq!(sm.chunk(0).free_count, CHUNK_SIZE as u32);
}

// ── update_free_count: underflow/overflow protection ─────────────────

#[test]
fn update_free_count_underflow_saturates() {
    let mut sm = SpaceHerd::new(CHUNK_SIZE, 64);
    // Try to decrement more than available — should saturate at 0.
    sm.update_free_count(0, -(CHUNK_SIZE as i64 + 100));
    assert_eq!(sm.chunk(0).free_count, 0);
}

#[test]
fn update_free_count_overflow_clamps_to_block_count() {
    let mut sm = SpaceHerd::new(100, 64);
    assert_eq!(sm.chunk(0).block_count, 100);
    // Try to increment beyond block_count — should clamp.
    sm.update_free_count(0, 200);
    assert_eq!(sm.chunk(0).free_count, 100);
}

// ── total_free ──────────────────────────────────────────────────────

#[test]
fn total_free_sums_all_chunks() {
    let mut sm = SpaceHerd::new(CHUNK_SIZE * 2 + 100, 64);
    // Initially all blocks are free.
    let expected = CHUNK_SIZE * 2 + 100;
    assert_eq!(sm.total_free(), expected);

    sm.update_free_count(0, -10);
    assert_eq!(sm.total_free(), expected - 10);
}

// ── flush / load roundtrip ──────────────────────────────────────────

#[test]
fn flush_and_load_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cib_test.img");
    let total = CHUNK_SIZE * 3 + 500; // 3.something chunks

    // Create a device with enough blocks for CIB at position 64.
    let mut dev = BlockDevice::create(&path, total).unwrap();

    let mut sm = SpaceHerd::new(total, 64);
    // Modify some state.
    sm.update_free_count(0, -100);
    sm.update_free_count(2, -50);
    sm.update_alloc_hint(1, 42);

    sm.flush(&mut dev).unwrap();

    // Load from disk and compare.
    let sm2 = SpaceHerd::load(&mut dev, 64, total).unwrap();
    assert_eq!(sm2.len(), sm.len());
    for i in 0..sm.len() {
        assert_eq!(sm2.chunk(i), sm.chunk(i),
            "chunk {} mismatch after roundtrip", i);
    }
}

#[test]
fn load_detects_corrupt_checksum() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("corrupt_cib.img");
    let total = 1000u64;

    let mut dev = BlockDevice::create(&path, total).unwrap();
    let mut sm = SpaceHerd::new(total, 64);
    sm.flush(&mut dev).unwrap();

    // Corrupt the CIB block.
    let mut block = zero_block();
    dev.read_block(64, &mut block).unwrap();
    block[0] ^= 0xFF; // flip a byte
    dev.write_block(64, &block).unwrap();
    dev.sync().unwrap();

    let result = SpaceHerd::load(&mut dev, 64, total);
    assert!(result.is_err(), "should detect checksum mismatch");
}

// ── CabEntry serialization ────────────────────────────────────────

#[test]
fn cab_entry_serialize_roundtrip() {
    let entry = CabEntry {
        cib_block_addr: 12345,
        total_free: 9876543,
    };
    let bytes = entry.to_bytes();
    assert_eq!(bytes.len(), CAB_ENTRY_SIZE);
    let entry2 = CabEntry::from_bytes(&bytes).unwrap();
    assert_eq!(entry, entry2);
}

#[test]
fn cab_entry_from_bytes_too_short() {
    let result = CabEntry::from_bytes(&[0u8; 8]);
    assert!(result.is_err());
}

// ── cab_blocks_needed ─────────────────────────────────────────────

#[test]
fn cab_blocks_needed_below_threshold() {
    // 16 or fewer CIB blocks → no CAB
    assert_eq!(cab_blocks_needed(16), 0);
    assert_eq!(cab_blocks_needed(1), 0);
    assert_eq!(cab_blocks_needed(0), 0);
}

#[test]
fn cab_blocks_needed_above_threshold() {
    // 17 CIB blocks → 1 CAB block (255 entries per block)
    assert_eq!(cab_blocks_needed(17), 1);
    // 255 CIB blocks → 1 CAB block
    assert_eq!(cab_blocks_needed(255), 1);
    // 256 CIB blocks → 2 CAB blocks
    assert_eq!(cab_blocks_needed(256), 2);
}

// ── CAB setup / flush / load roundtrip ────────────────────────────

#[test]
fn cab_setup_flush_load_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cab_rt.img");

    // Create a volume with enough chunks to need many CIB blocks.
    // We need > CAB_THRESHOLD CIB blocks.
    // Each CIB block holds ENTRIES_PER_CIB_BLOCK (170) chunks.
    // We need 17 CIB blocks → 17 * 170 = 2890 chunks.
    // Each chunk = CHUNK_SIZE blocks = 32768 blocks.
    // Total blocks = 2890 * 32768 ≈ 94M blocks.
    // That's too many for a test. Instead, test with a smaller volume
    // and manually set up CAB.

    // Use a volume large enough for ~20 CIB blocks via SpaceHerd::new.
    // 20 CIB blocks need 20 * 170 = 3400 chunks → 3400 * 32768 blocks.
    // That's ~111M blocks = ~430GB. Too large for a temp file.

    // Instead: Create a small SpaceHerd, then manually set up CAB.
    // Test that setup_cab + flush + load_cab roundtrips correctly.
    let total = CHUNK_SIZE * 3 + 500;
    let cib_start = 64u64;
    let cib_blocks = cib_blocks_needed(total);
    let cab_start = cib_start + cib_blocks;
    let cab_blks = 1u64; // Manual CAB for testing

    let mut dev = BlockDevice::create(&path, total + 100).unwrap();
    let mut sm = SpaceHerd::new(total, cib_start);

    // Modify some chunk state.
    sm.update_free_count(0, -100);
    sm.update_free_count(2, -50);

    // Set up CAB.
    sm.setup_cab(cab_start, cab_blks);
    assert!(sm.has_cab());

    // Verify CAB entries are populated.
    let entries = sm.cab_entries().unwrap();
    assert_eq!(entries.len(), cib_blocks as usize);
    // Entry 0 should point to cib_start and have a valid total_free.
    assert_eq!(entries[0].cib_block_addr, cib_start);

    // Flush everything to disk.
    sm.flush(&mut dev).unwrap();

    // Load a fresh SpaceHerd from disk.
    let mut sm2 = SpaceHerd::load(&mut dev, cib_start, total).unwrap();
    assert!(!sm2.has_cab()); // CAB not loaded yet

    // Load CAB.
    sm2.load_cab(&mut dev, cab_start, cab_blks).unwrap();
    assert!(sm2.has_cab());

    // Verify CAB entries match.
    let entries2 = sm2.cab_entries().unwrap();
    let entries1 = sm.cab_entries().unwrap();
    assert_eq!(entries2.len(), entries1.len());
    for (a, b) in entries1.iter().zip(entries2.iter()) {
        assert_eq!(a, b);
    }
}

#[test]
fn cab_not_created_below_threshold() {
    // A small volume should not have CAB.
    let total = CHUNK_SIZE * 2;
    let sm = SpaceHerd::new(total, 64);
    assert!(!sm.has_cab());
    assert!(sm.cab_entries().is_none());
    assert_eq!(sm.cab_start(), 0);
    assert_eq!(sm.cab_block_count(), 0);
}

#[test]
fn cab_directed_allocation_picks_best_cib() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cab_alloc.img");
    let total = CHUNK_SIZE * 3 + 500;
    let cib_start = 64u64;
    let cib_blocks = cib_blocks_needed(total);
    let cab_start = cib_start + cib_blocks;
    let cab_blks = 1u64;

    let mut dev = BlockDevice::create(&path, total + 100).unwrap();
    let mut sm = SpaceHerd::new(total, cib_start);

    // Make chunk 0 nearly full, chunk 1 has most free, chunk 2 moderate.
    sm.update_free_count(0, -(CHUNK_SIZE as i64 - 10));
    sm.update_free_count(2, -(CHUNK_SIZE as i64 / 2));

    // Set up CAB.
    sm.setup_cab(cab_start, cab_blks);
    sm.flush(&mut dev).unwrap();

    // Load fresh and use CAB.
    let mut sm2 = SpaceHerd::load(&mut dev, cib_start, total).unwrap();
    sm2.load_cab(&mut dev, cab_start, cab_blks).unwrap();

    // best_chunk should still find chunk 1 (most free).
    let best = sm2.best_chunk().unwrap();
    assert_eq!(best, 1, "CAB-directed allocation should pick chunk with most free");

    // chunk_for_contiguous should also find chunk 1 for large requests.
    let contig = sm2.chunk_for_contiguous(1000).unwrap();
    assert_eq!(contig, 1);
}
