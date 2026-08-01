# Sprint 12.1 Handoff — TRIM + Offline Defragmentation

**Status**: COMPLETE
**Tests**: 451 unit + 13 smoke = 464 total, 0 warnings
**Superblock version**: 7 (unchanged — no format changes)

## What Was Built

### TRIM (Backing-file Space Reclamation)
- `fallocate(PUNCH_HOLE | KEEP_SIZE)` reclaims physical storage for freed blocks
- Batched per checkpoint: Allocator accumulates freed addrs, coalesces into contiguous runs, queues on BlockDevice, flushes after `alloc.flush()`
- Graceful degradation: probe at open time, silently skip on unsupported FS (tmpfs, old kernels)
- Offline `trim` CLI command for images created before TRIM support

### Offline Defragmentation
- Analysis engine: walks inode B-tree, counts extents per file, builds fragmentation report
- Defrag engine: allocates contiguous run, copies data block-by-block (with CRC32C stamp on sampled blocks), updates inode extents, unrefs old blocks
- CoW-safe: shared blocks (snapshots/clones) are unref'd but not freed (rc > 1 stays)
- Compressed files skipped (already optimal layout)
- Small files (< 16 blocks) skipped
- Dry-run mode
- Encryption-transparent (BlockDevice handles encrypt/decrypt at I/O boundary)

### fsck Fragmentation Reporting
- `total_file_extents` and `fragmented_file_count` tracked during inode walk
- `Severity::Info` finding emitted for fragmented files
- New "Fragmentation" section in fsck Display output

## Files Changed/Created

| File | Change |
|------|--------|
| `src/block.rs` | TRIM: `trim_pending`, `trim_supported`, `queue_trim()`, `flush_trim()`, `detect_trim_support()`, `trim_stats()` |
| `src/block_test.rs` | +4 TRIM tests |
| `src/allocator.rs` | `trim_queue` field, population in `unref_block()`/`force_free()`, drain in `flush()`, `trim_queue_len()`, `is_free()` |
| `src/allocator_test.rs` | +3 TRIM tests |
| `src/defrag.rs` | **NEW** — analysis + defrag engine (~380 LOC) |
| `src/defrag_test.rs` | **NEW** — 7 defrag unit tests |
| `src/lib.rs` | `pub mod defrag` |
| `src/fuse_fs.rs` | `flush_trim()` in checkpoint, `TrimReport` + `trim_image()`, `defrag_analyze()` + `defrag_run()` wrappers |
| `src/fsck.rs` | Fragmentation metrics in `FsckReport`, counting in `verify_inode_entry()`, Info finding, Display section |
| `src/fsck_test.rs` | +1 fragmentation reporting test |
| `src/main.rs` | `trim` + `defrag` CLI commands, `run_trim()` + `run_defrag()` |
| `tests/smoke.rs` | +2 smoke tests: `smoke_l_trim_defrag`, `smoke_m_trim_defrag_encrypted` |

## CLI Commands Added

```
engram-fs trim <image> [--dry-run] [--passphrase <p>]
engram-fs defrag <image> [--threshold N] [--dry-run] [--volume <name>] [--passphrase <p>]
engram-fs defrag --analyze <image> [--volume <name>] [--passphrase <p>]
```

## Design Decisions

1. **Batch TRIM per checkpoint** — reduces syscalls (one per merged run, not per 4KB block)
2. **Offline-only defrag** — matches compression model; online would race with FsState RwLock
3. **Default threshold = 4 extents for files >= 16 blocks** — small files don't benefit
4. **Skip compressed files** — already optimal layout; defrag would require decompress+recompress
5. **CONTRACT Section 6 compliance** — unref IS the liberation; TRIM is a separate I/O optimization

## Test Breakdown

- 4 TRIM tests (block_test.rs): queue+merge, zero-count, real PUNCH_HOLE, degradation
- 3 Allocator TRIM tests: unref populates queue, shared doesn't queue, flush drains
- 7 Defrag unit tests: analyze empty/contiguous/fragmented/threshold, defrag reduces/skips/dry-run
- 1 fsck fragmentation test
- 2 smoke tests: unencrypted + encrypted TRIM+defrag end-to-end
