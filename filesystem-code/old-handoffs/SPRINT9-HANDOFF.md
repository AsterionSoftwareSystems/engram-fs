# ENGRAM-fs Sprint 9 — Handoff Document
## Performance + Scalability (SpaceHerd, Multi-threaded FUSE, Resumable Scrub)
### Generated: 2026-02-09

---

## Pre-Sprint State (post Sprint 8b)

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.7.7                         |
| Tests               | 254 passing (249 unit + 5 smoke) |
| Warnings            | 0                              |
| Modules             | 19 public modules              |
| SUPERBLOCK_VERSION  | 5                              |
| Inode header        | 80 bytes (v3)                  |

---

## Sprint 9 Scope

Three components (C1, C2, C3), all from ROADMAP Phase E + 11.3 + 13.2:
- **C1**: Chunk-Based Space Herd — two-tier allocator replacing flat bitmap scan
- **C2**: FUSE Multi-threading — RwLock concurrency, interior mutability in BlockDevice
- **C3**: Resumable Scrub — online retry, checkpoint-based progress, escalation hooks

---

## C1 — Chunk-Based Space Herd

### Problem
Flat bitmap scan was O(total_blocks) per allocation — doesn't scale beyond a few GB.

### Solution
- **New module `src/spaceherd.rs`**: `SpaceHerd` struct with CIB (Chunk Info Block) index over bitmap
- **CHUNK_SIZE = 32768 blocks** (= BITS_PER_BITMAP_BLOCK) — 1:1 mapping to bitmap blocks
- **ChunkInfo**: 24 bytes on disk (addr, bitmap_block_index, free_count, block_count, alloc_hint)
- **CIB blocks**: Stored after bitmap, before data area. Fletcher-64 checksummed. 170 entries per block.
- **Two-tier allocation**: CIB index selects best chunk (highest free_count), bitmap does bit-level scan within chunk
- **resync_from_bitmap()**: Reconciles CIB free_counts before flush (needed because B-tree `insert_raw` bypasses SpaceHerd)
- **Superblock fields**: `cib_start`, `cib_block_count`
- **SUPERBLOCK_VERSION**: 5 → 6

### Files changed
- `src/spaceherd.rs` (NEW), `src/allocator.rs`, `src/superblock.rs`, `src/fsck.rs`, `src/main.rs`

---

## C2 — FUSE Multi-threading

### Problem
Global `Mutex<FsState>` serialized all FUSE operations — single-threaded bottleneck.

### Solution
- **BlockDevice interior mutability**: `Mutex<File>` for I/O + `RwLock<HashMap>` for cache
  - `read_block(&self)` and `write_block(&self)` — no `&mut self` needed
  - Deadlock-safe cache miss pattern: read-lock → check → drop → disk read → write-lock → double-check → insert
- **FsState**: `RwLock<FsState>` replaces `Mutex<FsState>`
  - Read ops (lookup, getattr, readdir, read, statfs, readlink, getxattr, listxattr) take read lock
  - Write ops (create, write, mkdir, unlink, rmdir, rename, truncate, etc.) take write lock
- **IntegrityState atomics**: `AtomicU8` level + `AtomicU64` anomaly_count → `report_anomaly(&self)` lock-free
- **Signature cascade**: All downstream functions changed to `dev: &BlockDevice` (not `&mut`)

### Files changed
- `src/block.rs`, `src/fuse_fs.rs`, `src/integrity.rs`, and all callers throughout the codebase

---

## C3 — Resumable Scrub

### Problem
Scrub was offline-only, non-resumable, and couldn't distinguish transient from persistent errors.

### Solution
- **ScrubState**: 72-byte binary struct saved to `<image>.scrub` sidecar file
  - Tracks: last_inode_id, cumulative counters (blocks_scanned, blocks_verified, checksum_errors, etc.)
- **scrub_resumable()**: Walks inodes in B-tree order, skips `id <= last_inode_id`. Checkpoints every 1000 inodes.
- **Online retry**: On CRC32C mismatch, re-reads block once. Pass on retry → transient (counted but not error).
- **Escalation hooks**:
  - `scrub_completed_clean()` → reset IntegrityState to Normal
  - `scrub_found_errors(n)` → set IntegrityState to ScrubRecommended
- **CLI**: `engram-fs scrub --resume <image>` loads sidecar and continues from last checkpoint

### Files changed
- `src/fsck.rs`, `src/integrity.rs`, `src/main.rs`

---

## Test Summary

| Category | Count | Notes |
|----------|-------|-------|
| spaceherd_test.rs | +20 | CIB CRUD, two-tier alloc, resync, flush, checksums |
| block_test.rs | +6 | Interior mutability, concurrent reads, cache miss pattern |
| fuse multithreading | +8 | RwLock read/write split, concurrent ops |
| scrub resumable | +10 | Checkpoint, resume, online retry, escalation hooks |
| smoke.rs | +3 | smoke_f (spaceherd), smoke_g (multithreading), smoke_h (resumable scrub) |
| **Total** | **301** | 293 unit + 8 smoke (was 254) |

---

## Post-sprint State

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.9.0                         |
| Unit tests          | 293 passing                    |
| Smoke tests         | 8 passing                      |
| Total tests         | 301                            |
| Warnings            | 0                              |
| Build               | clean                          |
| SUPERBLOCK_VERSION  | 6                              |

### What changed on-disk
- CIB blocks added after bitmap, before data area
- Superblock fields: `cib_start`, `cib_block_count`
- SUPERBLOCK_VERSION: 5 → 6

### Files modified/created
| File | Status |
|------|--------|
| `src/spaceherd.rs` | **NEW** — SpaceHerd CIB index |
| `src/spaceherd_test.rs` | **NEW** — 20 SpaceHerd tests |
| `src/allocator.rs` | Modified — SpaceHerd integration, two-tier alloc |
| `src/block.rs` | Modified — Interior mutability (Mutex+RwLock) |
| `src/fuse_fs.rs` | Modified — RwLock<FsState>, read/write lock split |
| `src/integrity.rs` | Modified — AtomicU8/AtomicU64, escalation hooks |
| `src/fsck.rs` | Modified — scrub_resumable(), ScrubState sidecar |
| `src/superblock.rs` | Modified — CIB fields, VERSION 6 |
| `src/main.rs` | Modified — scrub --resume CLI |
| `src/volume.rs` | Modified — &BlockDevice signatures |
| `src/cow.rs` | Modified — &BlockDevice signatures |
| `src/snapshot.rs` | Modified — &BlockDevice signatures |
| `src/omap.rs` | Modified — &BlockDevice signatures |
| `src/btree.rs` | Modified — &BlockDevice signatures |
| `src/checkpoint.rs` | Modified — &BlockDevice signatures |
| `tests/smoke.rs` | Modified — 3 new smoke tests |
