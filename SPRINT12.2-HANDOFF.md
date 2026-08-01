# Sprint 12.2 — Crash-Injection Tests + Partial copy_file_range

## Status: COMPLETE

- **475 tests** (461 unit + 14 smoke), 0 warnings
- `SUPERBLOCK_VERSION = 7` (unchanged)
- No on-disk format changes

## What Was Built

### B1 — Crash-Injection Test Suite (`src/crash_test.rs`)

5 crash scenarios validating recovery from interrupted operations:

| # | Scenario | Validates |
|---|----------|-----------|
| C1 | Mid-checkpoint (corrupted Fletcher-64) | `checkpoint_recover()` falls back to prior valid slot |
| C2 | Orphan blocks (allocated, no inode ref) | `recover_orphans()` frees unreachable blocks |
| C3 | Incomplete CoW (new block allocated, old not unref'd) | fsck detects bitmap/refcount mismatch |
| C4 | Partial snapshot (bogus catalog entry, invalid volume_id) | fsck detects dangling snapshot |
| C5 | Failed multi-alloc (partial alloc_run, no inode) | `recover_orphans()` reclaims partial allocation |

### B2 — Partial copy_file_range Clone Engine (`src/clone.rs`)

New function: `clone_range_with_omap()` — sub-file extent sharing.

**Algorithm**:
- When `src_offset % BLOCK_SIZE == dest_offset % BLOCK_SIZE` (alignments match):
  - Aligned middle blocks: `alloc.ref_block()` for zero-copy sharing
  - Unaligned head/tail: `vol.write_at_with_omap()` data copy
- When alignments differ: pure data copy in 256KB chunks via `vol.read_at_with_omap()` + `vol.write_at_with_omap()`

5 unit tests: zero-length noop, aligned block sharing, unaligned head, unaligned tail, cross-extent range.

### B3 — FUSE Integration (`src/fuse_fs.rs`)

- Removed `src_offset != 0` and `len < source.size` restrictions from `copy_file_range()`
- Full-file reflink fast path preserved (when `src_off == 0 && dest_off == 0 && len >= source.size`)
- All other ranges routed through `clone_range_with_omap()`

### B4 — Integration Smoke Test (`tests/smoke.rs`)

`smoke_n_partial_clone`:
1. Creates 20-block source with patterned data
2. Block-aligned partial clone (blocks 5-15), verifies refcount=2 on shared blocks
3. Unaligned partial clone (offset 100, 200 bytes), verifies data integrity
4. fsck → CLEAN

## Files Changed

| File | Change |
|------|--------|
| `src/crash_test.rs` | **NEW** — 5 crash-injection tests |
| `src/lib.rs` | Added `#[cfg(test)] mod crash_test;` |
| `src/clone.rs` | Added `clone_range_with_omap()` |
| `src/clone_test.rs` | Added 5 partial clone unit tests |
| `src/fuse_fs.rs` | Removed offset/length restrictions in copy_file_range |
| `tests/smoke.rs` | Added `smoke_n_partial_clone` |

## Test Count Delta

| Category | Before | After | Delta |
|----------|--------|-------|-------|
| Unit tests | 451 | 461 | +10 |
| Smoke tests | 13 | 14 | +1 |
| **Total** | **464** | **475** | **+11** |

## Key Design Decision

Block sharing requires matching sub-block alignment (`src_offset % bs == dest_offset % bs`). When alignments differ, data is copied rather than shared. This prevents block boundary mismatches that would corrupt data reads.
