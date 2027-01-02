use super::*;

fn make_allocator(total_blocks: u64) -> Allocator {
    Allocator::new(0, 10, total_blocks, 0)
}

// ── CONTRACT Invariant 1: alloc sets refcount to 1 ──────────────

#[test]
fn alloc_sets_refcount_one() {
    let mut alloc = make_allocator(10);
    let addr = alloc.alloc().unwrap();
    assert_eq!(alloc.refcount(addr).unwrap(), 1);
    assert!(!alloc.is_shared(addr).unwrap());
}

// ── CONTRACT Invariant: ref_block increments ─────────────────────

#[test]
fn ref_block_increments() {
    let mut alloc = make_allocator(10);
    let addr = alloc.alloc().unwrap();
    let rc = alloc.ref_block(addr).unwrap();
    assert_eq!(rc, 2);
    assert!(alloc.is_shared(addr).unwrap());
}

// ── CONTRACT Invariant: ref unallocated block fails ──────────────

#[test]
fn ref_unallocated_fails() {
    let mut alloc = make_allocator(10);
    let result = alloc.ref_block(0);
    assert!(result.is_err());
}

// ── CONTRACT Invariant: unref to 0 = immediate free ─────────────

#[test]
fn unref_to_zero_frees_block() {
    let mut alloc = make_allocator(10);
    let addr = alloc.alloc().unwrap();
    assert_eq!(alloc.free_count(), 9);

    let rc = alloc.unref_block(addr).unwrap();
    assert_eq!(rc, 0);
    assert_eq!(alloc.free_count(), 10); // Block is free again
}

// ── CONTRACT Invariant: unref shared block does NOT free ─────────

#[test]
fn unref_shared_does_not_free() {
    let mut alloc = make_allocator(10);
    let addr = alloc.alloc().unwrap();
    alloc.ref_block(addr).unwrap(); // refcount = 2
    assert_eq!(alloc.free_count(), 9);

    let rc = alloc.unref_block(addr).unwrap();
    assert_eq!(rc, 1);
    assert_eq!(alloc.free_count(), 9); // Still used — one reference remains
}

// ── Clone scenario: 1GB file cloned, delete original ────────────

#[test]
fn clone_and_delete_original() {
    let mut alloc = make_allocator(100);

    // "File A" uses blocks 0..5
    let mut blocks = Vec::new();
    for _ in 0..5 {
        blocks.push(alloc.alloc().unwrap());
    }
    assert_eq!(alloc.free_count(), 95);

    // Clone: refcount each block (File B shares same blocks)
    for &addr in &blocks {
        alloc.ref_block(addr).unwrap();
    }
    // Still 95 free — no data duplicated
    assert_eq!(alloc.free_count(), 95);

    // Delete original (File A): unref each block
    for &addr in &blocks {
        let rc = alloc.unref_block(addr).unwrap();
        assert_eq!(rc, 1); // B still references them
    }
    // Still 95 free — blocks NOT freed, B holds them
    assert_eq!(alloc.free_count(), 95);

    // Delete clone (File B): unref → refcount 0 → freed
    for &addr in &blocks {
        let rc = alloc.unref_block(addr).unwrap();
        assert_eq!(rc, 0);
    }
    assert_eq!(alloc.free_count(), 100); // All space reclaimed
}

// ── Exhaustion: alloc all, free some, alloc again ────────────────

#[test]
fn exhaust_free_reuse() {
    let mut alloc = make_allocator(5);
    let mut addrs = Vec::new();
    for _ in 0..5 {
        addrs.push(alloc.alloc().unwrap());
    }
    assert_eq!(alloc.free_count(), 0);
    assert!(alloc.alloc().is_err());

    // Free one
    alloc.unref_block(addrs[2]).unwrap();
    assert_eq!(alloc.free_count(), 1);

    // Alloc reuses it
    let reused = alloc.alloc().unwrap();
    assert_eq!(reused, addrs[2]);
    assert_eq!(alloc.free_count(), 0);
}

// ── Persistence: flush and reload ────────────────────────────────

#[test]
fn flush_and_load_roundtrip() {
    use crate::block::BlockDevice;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    // Need enough blocks: bitmap(1) + refcount(1) + data(100)
    let mut dev = BlockDevice::create(&path, 200).unwrap();

    let bitmap_start = 0;
    let refcount_start = 2; // bitmap uses ~1 block for 100 blocks
    let total = 100u64;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, total, 0);
    let a = alloc.alloc().unwrap();
    let b = alloc.alloc().unwrap();
    alloc.ref_block(a).unwrap(); // a refcount = 2
    alloc.flush(&mut dev).unwrap();

    let rc_tree_root = alloc.refcount_tree_root();
    let free_before_reload = alloc.free_count();
    let loaded = Allocator::load(&mut dev, 0, bitmap_start, rc_tree_root, total, 0).unwrap();
    assert_eq!(loaded.refcount(a).unwrap(), 2);
    assert_eq!(loaded.refcount(b).unwrap(), 1);
    // free_count may be less than 98 because flush allocates B-tree node(s)
    // for the refcount entry (rc=2). The loaded bitmap must match exactly.
    assert_eq!(loaded.free_count(), free_before_reload);
}

// ── B-tree refcount roundtrip: alloc → ref → flush → load ──────

#[test]
fn allocator_btree_refcount_roundtrip() {
    use crate::block::BlockDevice;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_btree_rc.img");
    let mut dev = BlockDevice::create(&path, 300).unwrap();

    let bitmap_start = 0;
    let total = 200u64;

    let mut alloc = Allocator::new(bitmap_start, 0, total, 0);

    // Allocate several blocks and share some.
    let a = alloc.alloc().unwrap();
    let b = alloc.alloc().unwrap();
    let c = alloc.alloc().unwrap();

    alloc.ref_block(a).unwrap(); // a: rc=2
    alloc.ref_block(a).unwrap(); // a: rc=3
    alloc.ref_block(c).unwrap(); // c: rc=2

    assert_eq!(alloc.refcount(a).unwrap(), 3);
    assert_eq!(alloc.refcount(b).unwrap(), 1);
    assert_eq!(alloc.refcount(c).unwrap(), 2);

    alloc.flush(&mut dev).unwrap();
    let root = alloc.refcount_tree_root();

    // Reload from disk.
    let loaded = Allocator::load(&mut dev, 0, bitmap_start, root, total, 0).unwrap();
    assert_eq!(loaded.refcount(a).unwrap(), 3);
    assert_eq!(loaded.refcount(b).unwrap(), 1);
    assert_eq!(loaded.refcount(c).unwrap(), 2);
    assert!(loaded.is_shared(a).unwrap());
    assert!(!loaded.is_shared(b).unwrap());
    assert!(loaded.is_shared(c).unwrap());
}

// ── B-tree flush persists dirty entries only ────────────────────

#[test]
fn allocator_btree_flush_persist() {
    use crate::block::BlockDevice;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_btree_persist.img");
    let mut dev = BlockDevice::create(&path, 300).unwrap();

    let bitmap_start = 0;
    let total = 200u64;

    let mut alloc = Allocator::new(bitmap_start, 0, total, 0);

    // First session: create shared blocks and flush.
    let x = alloc.alloc().unwrap();
    let y = alloc.alloc().unwrap();
    alloc.ref_block(x).unwrap(); // x: rc=2
    alloc.flush(&mut dev).unwrap();
    let root1 = alloc.refcount_tree_root();

    // Second session: reload, modify, flush again.
    let mut alloc2 = Allocator::load(&mut dev, 0, bitmap_start, root1, total, 0).unwrap();
    assert_eq!(alloc2.refcount(x).unwrap(), 2);

    alloc2.ref_block(y).unwrap(); // y: rc=2
    alloc2.unref_block(x).unwrap(); // x: rc=1 (no longer shared)
    alloc2.flush(&mut dev).unwrap();
    let root2 = alloc2.refcount_tree_root();

    // Third session: verify final state.
    let alloc3 = Allocator::load(&mut dev, 0, bitmap_start, root2, total, 0).unwrap();
    assert_eq!(alloc3.refcount(x).unwrap(), 1); // unshared
    assert_eq!(alloc3.refcount(y).unwrap(), 2); // shared
    assert!(!alloc3.is_shared(x).unwrap());
    assert!(alloc3.is_shared(y).unwrap());
}

// ── Dirty set empties after flush ───────────────────────────────

#[test]
fn dirty_set_empty_after_flush() {
    use crate::block::BlockDevice;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_dirty.img");
    let mut dev = BlockDevice::create(&path, 300).unwrap();

    let mut alloc = Allocator::new(0, 0, 200, 0);

    // Fresh allocator has zero dirty entries.
    assert_eq!(alloc.dirty_count(), 0);

    // Alloc + ref creates dirty entries.
    let a = alloc.alloc().unwrap();
    let b = alloc.alloc().unwrap();
    alloc.ref_block(a).unwrap();
    assert!(alloc.dirty_count() > 0, "modifications should mark entries dirty");

    // Flush drains all dirty entries.
    alloc.flush(&mut dev).unwrap();
    assert_eq!(alloc.dirty_count(), 0, "flush must drain dirty set to zero");

    // Further modifications after flush create new dirty entries.
    alloc.ref_block(b).unwrap();
    assert_eq!(alloc.dirty_count(), 1, "one block modified after flush");

    alloc.flush(&mut dev).unwrap();
    assert_eq!(alloc.dirty_count(), 0, "second flush must also drain to zero");
}

// ── Sparse cache: default derivation from bitmap ────────────────

#[test]
fn sparse_cache_default_derivation() {
    let mut alloc = make_allocator(100);

    // Unallocated block → rc = 0 (derived from bitmap: free).
    assert_eq!(alloc.refcount(5).unwrap(), 0);

    // Allocate blocks → rc = 1 (stored in cache after alloc).
    let a = alloc.alloc().unwrap();
    let b = alloc.alloc().unwrap();
    assert_eq!(alloc.refcount(a).unwrap(), 1);
    assert_eq!(alloc.refcount(b).unwrap(), 1);

    // Free block → rc goes back to 0.
    alloc.unref_block(a).unwrap();
    assert_eq!(alloc.refcount(a).unwrap(), 0);

    // Shared block → rc = 2 (stored in cache).
    alloc.ref_block(b).unwrap();
    assert_eq!(alloc.refcount(b).unwrap(), 2);
}

// ── Sparse cache: memory bounded ────────────────────────────────

#[test]
fn sparse_cache_memory_bounded() {
    use crate::block::BlockDevice;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_sparse.img");
    // Large volume: 100_000 blocks. Old Vec<u32> would use 400 KB.
    let total = 100_000u64;
    let mut dev = BlockDevice::create(&path, total + 100).unwrap();

    let mut alloc = Allocator::new(0, 0, total, 0);

    // Fresh allocator: zero cache entries.
    assert_eq!(alloc.cache_entries(), 0);

    // Allocate 10 blocks: chunk-based alloc may distribute across chunks.
    let mut allocated = Vec::new();
    for _ in 0..10 {
        allocated.push(alloc.alloc().unwrap());
    }
    assert!(alloc.cache_entries() <= 10, "cache should only have allocated blocks");

    // Share 2 blocks: those entries go to rc=2.
    alloc.ref_block(allocated[0]).unwrap();
    alloc.ref_block(allocated[1]).unwrap();

    // Flush + reload: only rc >= 2 entries survive in cache.
    alloc.flush(&mut dev).unwrap();
    let root = alloc.refcount_tree_root();
    let loaded = Allocator::load(&mut dev, 0, 0, root, total, 0).unwrap();

    // After reload, cache only has the 2 shared entries (rc >= 2).
    assert_eq!(loaded.cache_entries(), 2, "reload should only cache shared blocks");

    // All 10 blocks still report correct refcounts.
    assert_eq!(loaded.refcount(allocated[0]).unwrap(), 2);
    assert_eq!(loaded.refcount(allocated[1]).unwrap(), 2);
    for i in 2..10 {
        assert_eq!(loaded.refcount(allocated[i]).unwrap(), 1, "block {} should be rc=1", allocated[i]);
    }
}

// ── Sparse cache: reload equivalence ────────────────────────────

#[test]
fn sparse_cache_reload_equivalence() {
    use crate::block::BlockDevice;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_reload_equiv.img");
    let mut dev = BlockDevice::create(&path, 500).unwrap();

    let total = 300u64;
    let mut alloc = Allocator::new(0, 0, total, 0);

    // Create a mix of refcounts.
    let mut addrs = Vec::new();
    for _ in 0..20 {
        addrs.push(alloc.alloc().unwrap());
    }
    // rc=2 for addrs 0,1,2
    alloc.ref_block(addrs[0]).unwrap();
    alloc.ref_block(addrs[1]).unwrap();
    alloc.ref_block(addrs[2]).unwrap();
    // rc=3 for addr 0
    alloc.ref_block(addrs[0]).unwrap();
    // Free addr 10 (rc=0)
    alloc.unref_block(addrs[10]).unwrap();

    alloc.flush(&mut dev).unwrap();
    let root = alloc.refcount_tree_root();

    // Reload and verify shared blocks match.
    let loaded = Allocator::load(&mut dev, 0, 0, root, total, 0).unwrap();
    assert_eq!(loaded.refcount(addrs[0]).unwrap(), 3);
    assert_eq!(loaded.refcount(addrs[1]).unwrap(), 2);
    assert_eq!(loaded.refcount(addrs[2]).unwrap(), 2);
    for i in 3..10 {
        assert_eq!(loaded.refcount(addrs[i]).unwrap(), 1, "addr[{}] should be rc=1", i);
    }
    // addrs[10] was freed, but flush() may reuse the block for B-tree nodes.
    // Either rc=0 (still free) or rc=1 (reused by infrastructure) is valid.
    let rc10 = loaded.refcount(addrs[10]).unwrap();
    assert!(rc10 <= 1, "freed block should be rc=0 or rc=1 if reused, got {}", rc10);
    for i in 11..20 {
        assert_eq!(loaded.refcount(addrs[i]).unwrap(), 1, "addr[{}] should be rc=1", i);
    }

    // Free count matches between pre-reload and post-reload.
    assert_eq!(loaded.free_count(), alloc.free_count());
}

// ── Chunk-based allocation integration ──────────────────────────────

#[test]
fn alloc_uses_chunks() {
    // With a single chunk (small volume), all allocations come from chunk 0.
    let mut alloc = make_allocator(100);
    let a = alloc.alloc().unwrap();
    let b = alloc.alloc().unwrap();
    let c = alloc.alloc().unwrap();

    // All blocks are within chunk 0 (addresses < CHUNK_SIZE=32768).
    assert!(a < 100);
    assert!(b < 100);
    assert!(c < 100);
    assert_eq!(alloc.free_count(), 97);

    // Chunk metadata should reflect the allocations.
    let chunk = alloc.spaceherd().chunk(0);
    assert_eq!(chunk.free_count, 97);
}

#[test]
fn free_updates_chunks() {
    let mut alloc = make_allocator(100);
    let a = alloc.alloc().unwrap();
    let _b = alloc.alloc().unwrap();

    assert_eq!(alloc.spaceherd().chunk(0).free_count, 98);

    // Free block a — chunk free_count should increment.
    alloc.unref_block(a).unwrap();
    assert_eq!(alloc.spaceherd().chunk(0).free_count, 99);
    assert_eq!(alloc.free_count(), 99);
}

#[test]
fn flush_persists_cib() {
    use crate::block::BlockDevice;
    use crate::bitmap::bitmap_blocks_needed;
    use crate::spaceherd::cib_blocks_needed;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cib_alloc.img");
    let total = 500u64;
    let mut dev = BlockDevice::create(&path, total).unwrap();

    let bitmap_start = 0;
    let bitmap_blocks = bitmap_blocks_needed(total);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(total);
    let refcount_start = cib_start + cib_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, total, cib_start);

    // Reserve metadata blocks (bitmap + CIB + refcount).
    let metadata = bitmap_blocks + cib_blocks + 1;
    for _ in 0..metadata {
        alloc.alloc().unwrap();
    }

    // Allocate some more blocks.
    let a = alloc.alloc().unwrap();
    let b = alloc.alloc().unwrap();
    alloc.ref_block(a).unwrap(); // a: rc=2

    // Flush — should persist bitmap + refcount B-tree + CIB.
    alloc.flush(&mut dev).unwrap();
    let rc_root = alloc.refcount_tree_root();

    // Capture free_count AFTER flush (flush may alloc B-tree nodes).
    let free_after_flush = alloc.free_count();

    // Reload — CIB should be loaded from disk.
    let loaded = Allocator::load(&mut dev, 0, bitmap_start, rc_root, total, cib_start).unwrap();

    // Verify allocator state roundtrips.
    assert_eq!(loaded.refcount(a).unwrap(), 2);
    assert_eq!(loaded.refcount(b).unwrap(), 1);
    assert_eq!(loaded.free_count(), free_after_flush);

    // Verify chunk metadata survived — CIB free_count must match bitmap.
    let chunk = loaded.spaceherd().chunk(0);
    assert_eq!(chunk.free_count as u64, loaded.free_count());
}

// ── TRIM queue tests ────────────────────────────────────────────────

#[test]
fn unref_to_zero_populates_trim_queue() {
    let mut alloc = make_allocator(20);
    let a = alloc.alloc().unwrap();
    let b = alloc.alloc().unwrap();
    let c = alloc.alloc().unwrap();
    assert_eq!(alloc.trim_queue_len(), 0);

    // Unref a (rc 1→0) — should be queued for TRIM.
    alloc.unref_block(a).unwrap();
    assert_eq!(alloc.trim_queue_len(), 1);

    // Unref c (rc 1→0) — queue grows.
    alloc.unref_block(c).unwrap();
    assert_eq!(alloc.trim_queue_len(), 2);

    // b still alive — queue unchanged.
    assert_eq!(alloc.refcount(b).unwrap(), 1);
    assert_eq!(alloc.trim_queue_len(), 2);
}

#[test]
fn shared_unref_does_not_queue_trim() {
    let mut alloc = make_allocator(20);
    let a = alloc.alloc().unwrap();
    alloc.ref_block(a).unwrap(); // rc = 2

    // Unref from 2→1 — block is NOT freed, should NOT be trimmed.
    alloc.unref_block(a).unwrap();
    assert_eq!(alloc.trim_queue_len(), 0);

    // Unref from 1→0 — NOW it should be queued.
    alloc.unref_block(a).unwrap();
    assert_eq!(alloc.trim_queue_len(), 1);
}

#[test]
fn flush_drains_trim_queue_to_device() {
    use crate::block::BlockDevice;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("trim_drain.img");
    let mut dev = BlockDevice::create(&path, 200).unwrap();

    let mut alloc = Allocator::new(0, 0, 100, 0);

    // Allocate and free some blocks.
    let a = alloc.alloc().unwrap();
    let _b = alloc.alloc().unwrap();
    let c = alloc.alloc().unwrap();
    alloc.unref_block(a).unwrap();
    alloc.unref_block(c).unwrap();
    assert_eq!(alloc.trim_queue_len(), 2);

    // Flush does NOT touch the trim queue any more — punching moved to
    // punch_trims(), which runs after a successful commit and re-checks the
    // bitmap at punch time (a stale queue entry for a reallocated address
    // used to zero live data).
    alloc.flush(&mut dev).unwrap();
    assert_eq!(alloc.trim_queue_len(), 2);

    alloc.punch_trims(&mut dev).unwrap();
    assert_eq!(alloc.trim_queue_len(), 0);
}

// ── alloc_near: locality-preferring allocation ──────────────────────

#[test]
fn alloc_near_same_chunk() {
    // In a single-chunk volume, alloc_near should allocate from the same chunk.
    let mut alloc = make_allocator(100);
    let a = alloc.alloc().unwrap();
    let b = alloc.alloc_near(a).unwrap();
    let c = alloc.alloc_near(b).unwrap();

    // All blocks should be in the same chunk (addresses < CHUNK_SIZE).
    assert!(a < 100);
    assert!(b < 100);
    assert!(c < 100);
    assert_eq!(alloc.free_count(), 97);
}

#[test]
fn alloc_near_prefers_hint_chunk() {
    use crate::spaceherd::CHUNK_SIZE;

    // Multi-chunk volume: 2 chunks of 32768 blocks each.
    let total = CHUNK_SIZE * 2;
    let mut alloc = make_allocator(total);

    // Exhaust chunk 0 partially to push best_chunk toward chunk 1.
    let mut chunk0_blocks = Vec::new();
    for _ in 0..100 {
        chunk0_blocks.push(alloc.alloc().unwrap());
    }

    // alloc_near with hint in chunk 0 should still allocate from chunk 0.
    let near_addr = alloc.alloc_near(chunk0_blocks[50]).unwrap();
    let chunk_of_near = near_addr / CHUNK_SIZE;
    assert_eq!(chunk_of_near, 0, "alloc_near should prefer chunk 0 (hint's chunk)");

    // Regular alloc() might go to chunk 1 (most free) or chunk 0.
    // But alloc_near guarantees chunk 0 preference.
    assert_eq!(alloc.free_count(), total - 101);
}

#[test]
fn alloc_near_fallback_when_chunk_full() {
    // Single chunk volume: exhaust all but test that it still works.
    let mut alloc = make_allocator(5);
    let a = alloc.alloc().unwrap();
    let b = alloc.alloc().unwrap();
    let c = alloc.alloc().unwrap();
    let d = alloc.alloc().unwrap();
    let e = alloc.alloc().unwrap();

    // Free one block to allow one more allocation.
    alloc.unref_block(c).unwrap();

    // alloc_near with any hint should find the one free block.
    let reused = alloc.alloc_near(a).unwrap();
    assert_eq!(reused, c, "should reuse the freed block");
    assert_eq!(alloc.free_count(), 0);
    let _ = (b, d, e);
}

#[test]
fn alloc_near_out_of_range_hint_clamped() {
    // Hint beyond total_blocks should be safely clamped.
    let mut alloc = make_allocator(50);
    let addr = alloc.alloc_near(999_999).unwrap();
    assert!(addr < 50, "should allocate within valid range");
    assert_eq!(alloc.free_count(), 49);
}

// ── alloc_metadata: metadata-zone-preferring allocation ─────────────

#[test]
fn alloc_metadata_prefers_first_chunks() {
    use crate::spaceherd::CHUNK_SIZE;

    // 4-chunk volume: chunks 0-3 are the metadata zone.
    let total = CHUNK_SIZE * 4;
    let mut alloc = make_allocator(total);

    // Metadata allocation should prefer first METADATA_ZONE_CHUNKS chunks.
    let addr = alloc.alloc_metadata().unwrap();
    let chunk_of = addr / CHUNK_SIZE;
    assert!(chunk_of < 4, "alloc_metadata should prefer metadata zone (chunk {})", chunk_of);
    assert_eq!(alloc.free_count(), total - 1);
}

#[test]
fn alloc_metadata_small_volume_single_chunk() {
    // Small volume (< 1 chunk): alloc_metadata still works — chunk 0 IS the metadata zone.
    let mut alloc = make_allocator(100);
    let addr = alloc.alloc_metadata().unwrap();
    assert!(addr < 100);
    assert_eq!(alloc.free_count(), 99);
}

// ── alloc_run_near: locality-aware contiguous allocation ────────────

#[test]
fn alloc_run_near_locality() {
    use crate::spaceherd::CHUNK_SIZE;

    let total = CHUNK_SIZE * 2;
    let mut alloc = make_allocator(total);

    // Allocate in chunk 0 to establish a hint.
    let seed = alloc.alloc().unwrap();
    assert!(seed < CHUNK_SIZE, "seed should be in chunk 0");

    // Run near the seed should prefer chunk 0.
    let runs = alloc.alloc_run_near(10, seed).unwrap();
    let total_allocated: u64 = runs.iter().map(|(_, c)| *c).sum();
    assert_eq!(total_allocated, 10);

    // All blocks should be in chunk 0.
    for (start, count) in &runs {
        for i in 0..*count {
            let addr = start + i;
            assert!(addr / CHUNK_SIZE == 0, "block {} should be in chunk 0", addr);
        }
    }
}

/// A sequential run of single-block allocations must come back contiguous.
///
/// `alloc()` used to re-pick the globally emptiest chunk on every call, so
/// consecutive blocks of one write landed in different chunks and
/// `merge_all_extents` had nothing adjacent to merge: a 16 MiB file became
/// thousands of one-block extents, past the inline cap and into an overflow
/// chain rewritten on every append. Every existing test used a single-chunk
/// image, which is why none of them saw it.
#[test]
fn sequential_allocations_stay_contiguous_across_a_multi_chunk_image() {
    // Two chunks: CHUNK_SIZE is 32768 blocks, so 70000 gives three.
    let total = 70_000u64;
    let mut alloc = Allocator::new(crate::checkpoint::FIRST_DATA_BLOCK, crate::checkpoint::FIRST_DATA_BLOCK + 1, total, 0);
    assert!(crate::spaceherd::chunk_count(total) > 1,
        "this test is meaningless on a single-chunk image");
    for _ in 0..(crate::checkpoint::FIRST_DATA_BLOCK + 2) {
        alloc.alloc().unwrap();
    }

    let run: Vec<BlockAddress> = (0..1000).map(|_| alloc.alloc().unwrap()).collect();

    // Count how many times the address does not simply follow the previous one.
    let breaks = run.windows(2).filter(|w| w[1] != w[0] + 1).count();
    assert!(breaks <= 1,
        "a 1000-block sequential run fragmented into {} pieces; \
         first few addresses: {:?}", breaks + 1, &run[..8.min(run.len())]);
}

/// Filling a chunk to its last block must not get slower and slower: the
/// per-bit scan made each allocation cost O(blocks already used).
#[test]
fn filling_a_chunk_completely_does_not_degrade() {
    let total = 40_000u64;
    let mut alloc = Allocator::new(crate::checkpoint::FIRST_DATA_BLOCK, crate::checkpoint::FIRST_DATA_BLOCK + 1, total, 0);
    for _ in 0..(crate::checkpoint::FIRST_DATA_BLOCK + 2) {
        alloc.alloc().unwrap();
    }

    // Drain most of the container. The point is that this terminates promptly
    // and every address is unique and in range.
    let mut seen = std::collections::HashSet::new();
    let mut n = 0u64;
    while let Ok(addr) = alloc.alloc() {
        assert!(addr < total, "allocator handed out an out-of-range block {}", addr);
        assert!(seen.insert(addr), "allocator handed out block {} twice", addr);
        n += 1;
        if n > total { panic!("allocator never ran out"); }
    }
    assert!(n > 30_000, "expected to fill most of the container, got {}", n);
}
