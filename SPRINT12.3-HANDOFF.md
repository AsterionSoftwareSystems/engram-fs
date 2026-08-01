# Sprint 12.3 — CAB Blocks (>2TB Support) — COMPLETE

## Summary
Two-level CIB Address Block (CAB) index for large volumes. Extends SpaceHerd
with a second-level index over CIB blocks. Below-threshold volumes use existing
flat CIB scan unchanged.

## What Changed

### New: CabEntry + Two-Level Index (`src/spaceherd.rs`)
- `CabEntry`: 16-byte struct (cib_block_addr:u64, total_free:u64). 255 entries per CAB block.
- `CAB_THRESHOLD = 16`: CAB only created when >16 CIB blocks (~10.4GB at 4KB blocks).
- `cab_blocks_needed()`: Returns 0 below threshold, otherwise ceil(cib_blocks/255).
- `SpaceHerd` gains `cab_entries`, `cab_start`, `cab_block_count` fields.
- `best_chunk()` and `chunk_for_contiguous()` auto-delegate to CAB-directed search when active.
- `best_chunk_cab()`: Level 1 scans CAB for best CIB block, Level 2 scans that CIB's chunks.
- `setup_cab()`, `load_cab()`, `flush_cab()`: Full lifecycle management.
- `rebuild_cab_entries()`: Recomputes total_free summaries from chunk state.
- `flush(&mut self)`: Changed from `&self` to `&mut self` — rebuilds CAB before flushing.

### Superblock CAB Fields (`src/superblock.rs`)
- Added `cab_start: BlockAddress` and `cab_block_count: u64` (at serialization offset 168-183).
- Default 0 = no CAB (backward compatible, no SUPERBLOCK_VERSION bump).

### Allocator CAB Integration (`src/allocator.rs`)
- `load_cab()`: Loads CAB from disk after Allocator::load().
- `setup_cab()`: Configures CAB during mkfs format.

### fsck CAB Validation (`src/fsck.rs`)
- CAB blocks marked reachable in Phase 1 (block counting).
- `check_cab()`: Validates Fletcher-64 checksums, CIB block address correctness,
  total_free summary accuracy vs actual CIB chunk free_counts.
- Errors reported under "cab" category, counted in cib_errors.

### CLI Integration (`src/fuse_fs.rs`, `src/main.rs`)
- `mkfs()` and `mkfs_encrypted()`: Compute CAB layout, allocate CAB blocks between CIB and data.
- All `Allocator::load()` sites followed by `load_cab()` when `sb.cab_start != 0`.
- Read-write FUSE mount loads CAB for allocation during FUSE operations.
- `open_image_with_passphrase()` in main.rs loads CAB centrally for all offline tools.

## Test Results
- **483 tests** (468 unit + 15 smoke), 0 failures, 0 warnings
- New unit tests: 7 (CabEntry roundtrip, cab_blocks_needed thresholds, CAB setup/flush/load,
  below-threshold fallback, CAB-directed allocation)
- New smoke test: `smoke_o_cab_verification`

## Files Modified
| File | Change |
|------|--------|
| `src/spaceherd.rs` | CabEntry, CAB two-level search, setup/load/flush |
| `src/spaceherd_test.rs` | 7 CAB unit tests |
| `src/superblock.rs` | cab_start, cab_block_count fields |
| `src/allocator.rs` | load_cab(), setup_cab() |
| `src/fsck.rs` | check_cab(), CAB reachability |
| `src/fuse_fs.rs` | mkfs CAB layout, load_cab at all mount paths |
| `src/main.rs` | load_cab in open_image_with_passphrase + rollback |
| `tests/smoke.rs` | smoke_o_cab_verification |

## No Format Changes
- No SUPERBLOCK_VERSION bump (cab_start/cab_block_count use existing padding, default 0).
- Existing images continue to work unchanged.
