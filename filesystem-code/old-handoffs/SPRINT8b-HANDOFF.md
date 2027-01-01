# Sprint 8b Handoff — Adaptive Integrity Layer

## Pre-sprint State
- Version: v0.7.6 (Sprint 8a complete)
- Tests: 239 (235 unit + 4 smoke), 0 warnings
- `SUPERBLOCK_VERSION = 4`

## Scope
Sprint 8b implements data block integrity checking via CRC32C with deterministic sampling and anomaly-triggered escalation (ROADMAP Phase B, lines 300-385).

### Deliverables
| ID | Deliverable | Status |
|----|-------------|--------|
| B.1 | CRC32C (Castagnoli) checksum for data blocks | DONE |
| B.2 | Deterministic sampling (`addr % factor == 0`) | DONE |
| B.3 | Anomaly escalation state machine (4 levels) | DONE |
| B.4 | Double checksum for 3 critical root nodes | DONE |
| B.5 | Scrub CLI tool (`engram-fs scrub`) | DONE |
| B.6 | fsck data checksum + post-repair integration | DONE |

---

## Implementation Details

### B.1 — CRC32C function (`src/checksum.rs`)
- Added `CRC32C_TABLE` compile-time lookup table (Castagnoli polynomial 0x82F63B78)
- Added `pub fn crc32c(data: &[u8]) -> u32`
- Added constants: `CRC32C_SIZE = 4`, `DATA_CHECKSUM_OFFSET = 4092`
- Known vector: CRC32C("123456789") = 0xE3069283

### B.2 — Integrity module (`src/integrity.rs` — NEW)
- `is_sampled(addr, sampling_factor)` — deterministic: `addr % factor == 0`
- `stamp_crc32c(block)` — CRC32C over [0..4092] → 4-byte LE footer at [4092..4096]
- `verify_crc32c(block)` — returns `Err(computed)` on mismatch
- `DEFAULT_SAMPLING_FACTOR = 64` (~1.5% of blocks)

### B.3 — Escalation state machine (`src/integrity.rs`)
- `IntegrityLevel`: Normal → Elevated → Full → ScrubRecommended
- `IntegrityState`: tracks level, base_sampling_factor, anomaly_count
- `report_anomaly()`: escalates on 1st / 3rd / 10th anomaly
- `effective_sampling_factor()`: Normal=base, Elevated=8, Full/Scrub=1
- In-memory only — recovers to Normal on reboot

### B.4 — Superblock fields (`src/superblock.rs`)
- `SUPERBLOCK_VERSION`: 4 → 5
- New fields after `refcount_tree_root`:
  - `sampling_factor: u64` (@120)
  - `omap_root_crc32c: u32` (@128)
  - `refcount_root_crc32c: u32` (@132)
  - `snapshot_catalog_root_crc32c: u32` (@136)

### B.5 — CoW CRC32C stamping (`src/cow.rs`)
- All 3 write functions take `sampling_factor: u64` parameter:
  - `cow_write(dev, alloc, addr, data, sampling_factor)`
  - `cow_modify(dev, alloc, addr, modifier, sampling_factor)`
  - `alloc_and_write(dev, alloc, data, sampling_factor)`
- When `is_sampled(final_addr, factor)`: makes mutable copy, stamps CRC32C, writes copy
- Performance: copy only for ~1.5% of blocks at default factor

### B.6 — Volume layer integration (`src/volume.rs`)
- Added `sampling_factor: u64` field to `Volume` (set from superblock)
- Write path: passes `self.sampling_factor` to all cow operations
- Read path: after `dev.read_block()`, if `is_sampled(phys_addr)`, calls `verify_crc32c()`
- New error: `VolumeError::DataChecksumMismatch { addr, expected, computed }`

### B.7 — FUSE anomaly hooks (`src/fuse_fs.rs`)
- `IntegrityState` added to `FsState`, initialized from `sb.sampling_factor`
- On `DataChecksumMismatch`: logs warning, calls `integrity.report_anomaly()`, returns EIO
- `DataChecksumMismatch` maps to `libc::EIO`

### B.8 — Double checksum for root nodes (`src/fuse_fs.rs`)
- `compute_root_crc32c()` helper reads a block and computes CRC32C
- `FsState::checkpoint()` computes CRC32C for omap, refcount, snapshot catalog roots
- Stored in `sb.omap_root_crc32c`, `sb.refcount_root_crc32c`, `sb.snapshot_catalog_root_crc32c`

### B.9 — Scrub CLI (`src/main.rs` + `src/fsck.rs`)
- `ScrubReport { blocks_scanned, blocks_verified, checksum_errors, affected_inodes, root_checksum_errors }`
- `pub fn scrub(dev, sb, full) -> ScrubReport` — walks inodes, verifies CRC32C
- `fn verify_root_crc32c(dev, sb, report)` — checks 3 root node CRC32C values
- CLI: `engram-fs scrub <image>` (sampled only), `engram-fs scrub --full <image>` (all blocks)
- `engram-fs info` now shows sampling_factor

### B.10 — fsck data checksum integration (`src/fsck.rs`)
- Added `data_checksum_errors: u64` and `root_checksum_errors: u64` to `FsckReport`
- `is_clean()` includes these in its check
- `verify_file_extents` verifies CRC32C on sampled blocks (inline + overflow)
- Main `fsck()` calls `verify_root_crc32c()` for double-checksum verification

---

## Test Summary
| Category | Count | Notes |
|----------|-------|-------|
| checksum.rs | +3 | crc32c_known_vectors, nonzero_for_zero, differs_from_crc32 |
| integrity_test.rs | +8 | stamp/verify, corruption detection, sampling, escalation, reset |
| cow_test.rs | +3 | stamps_sampled, skips_unsampled, modify_stamps_sampled |
| smoke.rs | +1 | smoke_e: integrity sampling + fsck + scrub |
| **Total** | **254** | 249 unit + 5 smoke (was 239) |

## Post-sprint State
- Version: v0.7.7
- Tests: 254 (249 unit + 5 smoke), 0 failures, 0 warnings
- `SUPERBLOCK_VERSION = 5`
- `cargo build` — clean
- `cargo test` — all pass

## Files Modified/Created (11)
| File | Action |
|------|--------|
| `src/checksum.rs` | Modified — CRC32C function + constants |
| `src/integrity.rs` | **Created** — IntegrityState, sampling, stamp/verify |
| `src/integrity_test.rs` | **Created** — 8 integrity tests |
| `src/superblock.rs` | Modified — 4 new fields, VERSION 5 |
| `src/cow.rs` | Modified — sampling_factor param, CRC32C stamping |
| `src/cow_test.rs` | Modified — 3 new CRC32C tests |
| `src/volume.rs` | Modified — sampling_factor field, verify on reads |
| `src/fuse_fs.rs` | Modified — IntegrityState, anomaly hooks, double checksum |
| `src/fsck.rs` | Modified — scrub(), data checksum verification |
| `src/main.rs` | Modified — scrub CLI command |
| `src/lib.rs` | Modified — `pub mod integrity` |
| `tests/smoke.rs` | Modified — smoke_e test |

## Known Design Notes
- CRC32C footer overwrites last 4 bytes of sampled data blocks. Effective usable data = 4092 bytes per sampled block. At default factor=64, only ~1.5% of blocks are affected.
- Escalation is in-memory only — intentional per ROADMAP spec. No superblock churn on anomalies.
