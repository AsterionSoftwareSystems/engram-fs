# ENGRAM-fs — Implementation Log

---

## Phase 1 — Foundation (Block I/O + Bitmap + Refcount)

- **block.rs** — 4096-byte block abstraction, file-backed BlockDevice (create, open, read_block, write_block, zero_block_at)
- **block_test.rs** — 6 tests (create, open, roundtrip, out-of-bounds, zero, independence)
- **bitmap.rs** — Bit-level allocation bitmap (set_used, set_free, alloc, is_used, flush/load persistence)
- **bitmap_test.rs** — 8 tests (alloc, free, reuse, exhaustion, double-free, out-of-range, flush/load roundtrip)
- **refcount.rs** — Per-block reference counting table (increment, decrement, is_shared, set_direct, flush/load)
- **refcount_test.rs** — 7 tests (inc/dec, zero-fail, shared check, set_direct, out-of-range, flush/load roundtrip)
- **allocator.rs** — Unified allocator combining bitmap + refcount (alloc, ref_block, unref_block, free_count, alloc_run for contiguous runs, ensure_available, is_used, force_free)
- **allocator_test.rs** — 7 tests (alloc sets rc=1, ref increments, unref frees, shared blocks, clone+delete lifecycle, flush/load roundtrip)

## Phase 2 — B-tree Indexing

- **btree.rs** — CoW-aware B-tree with variable-size keys/values. Leaf and internal nodes, binary search, insert with recursive split, delete (no rebalance), for_each iteration, walk_all (collects node addresses). Single-block nodes (4096 bytes).
- **btree_test.rs** — 11 tests (empty search, single insert, sorted order, update, delete, delete-last, serialization roundtrip, split trigger at ~200 entries, for_each no duplicates, early stop)

## Phase 3 — Superblock + Checkpoint

- **superblock.rs** — Superblock struct (block_size, block_count, bitmap/refcount layout, checkpoint_seq, volume_root, next_inode_id, used_blocks). Serialization to/from block. Checkpoint sequence management.
- **superblock_test.rs** — 3 tests (roundtrip, invalid magic, checkpoint increment)
- **checkpoint.rs** — Dual-slot atomic checkpoint (blocks 0 and 1). CRC32 integrity per slot. Commit alternates slots. Recovery reads both, picks highest valid seq. Orphan block recovery (full B-tree walk + bitmap scan + reclaim).
- **checkpoint_test.rs** — 10 tests (CRC vectors, format writes both slots, commit alternates, recover picks highest, survives corrupt slot, both corrupt fails, empty device, orphan recovery clean/leaked/preserves-data)

## Phase 4 — Inodes + Directory Operations

- **inode.rs** — Inode struct (id, type File/Directory, size, link_count, nanosecond timestamps ×4, extents with start+count). Extent overflow mechanism for large files (MAX_INLINE_EXTENTS=200, overflow chain blocks). Serialization with optional overflow address. Helper: resolve_block, push_block, total_blocks, needs_overflow, collect_overflow_blocks.
- **inode_test.rs** — 4 tests (file roundtrip, directory roundtrip, truncated data, multiple extents)
- **directory.rs** — Directory as B-tree (name → DirEntry with inode_id + type). Add, lookup, list (sorted), remove, rename operations.
- **directory_test.rs** — 9 tests (add+lookup, duplicate fails, invalid names, list sorted, remove, remove nonexistent, rename basic, rename preserves type, rename to existing fails)

## Phase 5 — CoW Engine + Clone + Volume

- **cow.rs** — CoW primitives: cow_write (rc=1 → in-place, rc>1 → copy to new block + unref old), cow_modify (read-modify-write with CoW). Foundation for all data mutations.
- **cow_test.rs** — 7 tests (alloc+write, sole owner in-place, shared block copies, modify sole/shared, unallocated fails, clone lifecycle)
- **clone.rs** — File cloning: clone_file (new inode + refcount increment on shared blocks, zero data copy), release_file_blocks (decrement refcounts, free when rc=0).
- **clone_test.rs** — 5 tests (clone shares blocks, multiple clones, delete original clone survives, delete both reclaims all, directory clone fails)
- **volume.rs** — Volume layer: format, create/get/update/delete inodes, directory entry operations (create_entry, remove, rename), alloc_block, release_block, write_file, read_file, read_at, write_at (with gap-fill zero blocks, cross-block boundary, CoW per block), truncate (extend with zeros, shrink frees blocks + zeroes tail). Quota/reserve fields. Pre-allocation checks (ensure_available + check_quota) on all mutation paths.
- **volume_test.rs** — 25 tests (create/get inode, format root, delete, empty name, write+read file, multi-block, overwrite frees old, nested dirs, dir entries sorted, remove entry, rename, create_entry adds+rollback on duplicate, quota enforcement, no-quota unlimited, read_at basic/beyond-eof/clamp, write_at empty/offset-zero/middle/cross-boundary/beyond-eof-gap/shared-CoW/empty-noop, truncate zero/shrink/extend/shrink-zeroes-tail/dir-fails, large files 1MB+10MB)

## Phase 6 — FUSE Read-Write Mount

- **fuse_fs.rs** — Full FUSE filesystem implementation via libfuse. Operations: lookup, getattr, setattr, readdir, create, mkdir, unlink, rmdir, rename, open, read, write, flush, release, fsync, statfs, mknod/symlink/link (ENOSYS stubs). ApfsFs state with global mutex, configurable paranoid checkpoints, auto-checkpoint on fsync. Hardcoded permissions to mounting user.
- **main.rs** — CLI: mkfs (format image), populate (add test files), mount (read-write FUSE), mount-ro (read-only FUSE).
- **systemd service** — ~/.config/systemd/user/engram-fs.service for automount at login.
- **Stress tested**: 238,000+ files created at ~500-740 files/s, 500MB single-file writes verified at ~1.7 MB/s via FUSE.

---

## Sprint 1 — Hardening & Correctness (8/Feb/2026 ~11:00 AM)

### Phase 7.1 — Metadata Checksums on B-tree Nodes ✅
- **checksum.rs** — New shared CRC32 module (polynomial 0xEDB88320, ISO 3309). Extracted from checkpoint.rs to avoid duplication. 2 tests (known vectors, nonzero for zero data).
- **btree.rs** — CRC32 footer in last 4 bytes of every B-tree node. Written on serialize (to_block), verified on deserialize (from_block). `USABLE_SIZE = BLOCK_SIZE - 4` enforced on overflow checks. New error variant `ChecksumMismatch { addr, expected, found }`. CONTRACT §11 compliance: failed checksum = hard error.
- **btree_test.rs** — 4 new tests (CRC roundtrip, detects corruption via bit flip, detects zeroed footer, survives full tree operations with splits + deletes).
- **checkpoint.rs** — Migrated to use `crate::checksum::crc32`, removed inline CRC32 implementation.
- **Breaking change**: Old images without B-tree CRC footers are incompatible — requires reformat.

### Phase 7.2 — Transaction Pre-allocation ✅ (already implemented)
- All write paths in volume.rs already call `alloc.ensure_available(N)` + `self.check_quota(N)` before any mutation.
- `BTREE_WRITE_OVERHEAD` (8 blocks) and `BTREE_DELETE_OVERHEAD` constants used across all operations.
- Verified: create_inode, delete_inode, add_dir_entry, remove_dir_entry, rename_dir_entry, create_entry, write_at, truncate — all pre-check space.

### Phase 7.3 — Crash Recovery Hardening ✅ (already implemented)
- `recover_orphans()` in checkpoint.rs performs full reachability analysis:
  1. Fixed metadata blocks (checkpoint slots, bitmap, refcount)
  2. Walk inode B-tree collecting all node addresses
  3. For each inode: collect data block addresses from extents + overflow chains
  4. Walk directory B-trees collecting their node addresses
  5. Scan bitmap: any allocated-but-unreachable block → force_free
- 3 tests: clean filesystem (0 orphans), leaked block reclaim, preserves file data during recovery.

### Phase 7.4 — Offline Verification Tool (engram-fsck) ✅
- **fsck.rs** — Full offline verifier (~420 lines). Four verification phases:
  1. Superblock field validation (bounds, zero checks)
  2. B-tree structural integrity walk (every node CRC verified via read, sorted keys, valid pointers)
  3. Refcount cross-check (computed from extent walks vs on-disk refcount table)
  4. Bitmap consistency (orphans = allocated but unreachable, use-after-free = reachable but unallocated)
- Report system with severity levels (Info/Warning/Error/Critical), finding categories, human-readable display.
- **fsck_test.rs** — 6 tests (clean empty FS, clean with 10 files, detects orphaned block, detects refcount mismatch, clean after file delete, clean with nested directories).
- CONTRACT §12 compliance: complete state derivable from on-disk structures alone.

---

## Test Count Progression

| Milestone | Tests |
|---|---|
| Phase 1 (Foundation) | 28 |
| Phase 2 (B-tree) | 39 |
| Phase 3 (Checkpoint) | 52 |
| Phase 4 (Inodes+Dir) | 65 |
| Phase 5 (CoW+Clone+Volume) | 102 |
| Phase 6 (FUSE) | 121 |
| Sprint 1 (Hardening) | 137 |

---

## On-disk Format (current, post-Sprint 1)

```
Block 0:        Checkpoint slot 0 (superblock + CRC32)
Block 1:        Checkpoint slot 1 (superblock + CRC32)
Block 2..N:     Bitmap (1 bit per block)
Block N+1..M:   Refcount table (4 bytes per block)
Block M+1..:    Data area (B-tree nodes + file data)

B-tree node layout (4096 bytes):
  [0..16)       Header: magic(4) + flags(4) + num_keys(4) + reserved(4)
  [16..4092)    Entries (leaf: key_len+val_len+key+val, internal: children+keys)
  [4092..4096)  CRC32 footer (covers bytes 0..4092)
```
