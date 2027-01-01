# ENGRAM-fs Sprint 7.5 — Handoff Document
## Fletcher-64 Metadata Migration
### Generated: 2026-02-09

---

## Pre-Sprint State (post Sprint 7)

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.7.3                         |
| Tests               | 224 passing (221 unit + 3 smoke) |
| Warnings            | 0                              |
| Modules             | 17 public modules              |
| Checksum algorithm  | CRC32 (4-byte footer)          |
| SUPERBLOCK_VERSION  | 2                              |

---

## Sprint 7.5 Scope

From ROADMAP.md — APFS uses Fletcher-64 for all metadata object checksums. engram-fs used CRC32 since Sprint 1. Fletcher-64 is stronger for burst-error detection and aligns with the APFS spec. This must land before the Adaptive Integrity Layer (Sprint 8b) which builds on metadata checksums being Fletcher-64.

**On-disk format break**: Metadata checksum footer grows from 4 bytes (CRC32) to 8 bytes (Fletcher-64). SUPERBLOCK_VERSION bumped from 2 to 3. No migration — no production users.

**Three deliverables:**

---

## Block 1 — `src/checksum.rs`: Add `fletcher64()`

### Problem
Only CRC32 checksum existed. APFS requires Fletcher-64 for metadata integrity.

### Solution
- Added `pub fn fletcher64(data: &[u8]) -> u64` alongside existing `crc32()`
- Algorithm from `apfsprogs/lib/checksum.c` (Gabriel Krisman Bertazi):
  1. Interpret input as little-endian u32 words
  2. `sum1 += word[i]; sum2 += sum1;` for each word
  3. Fold: `c1 = 0xFFFFFFFF - (sum1+sum2) % 0xFFFFFFFF`
  4. Fold: `c2 = 0xFFFFFFFF - (sum1+c1) % 0xFFFFFFFF`
  5. Return `(c2 << 32) | c1`

### Files changed
- `src/checksum.rs`

### Tests added (+2)
- `fletcher64_known_vectors` — verifies against manually computed reference values
- `fletcher64_nonzero_for_zero_data` — 4088 zeros produces 0xFFFFFFFF_FFFFFFFF (non-zero)

---

## Block 2 — `src/btree.rs` + `src/checkpoint.rs`: Fletcher-64 footer

### Problem
B-tree nodes and checkpoint blocks used CRC32 (4-byte footer at BLOCK_SIZE-4). Needed to switch to Fletcher-64 (8-byte footer at BLOCK_SIZE-8).

### Solution

**btree.rs**:
- Constants: `CHECKSUM_SIZE=8`, `CHECKSUM_OFFSET=BLOCK_SIZE-8 (4088)`, `USABLE_SIZE=BLOCK_SIZE-8 (4088)`
- `BTreeError::ChecksumMismatch { addr, expected: u64, found: u64 }`
- Display: `"fletcher64 mismatch"` with `{:016x}` format
- `to_block()`: `fletcher64(&buf[..CHECKSUM_OFFSET])`, write 8 LE bytes
- `from_block()`: read 8 LE bytes as `u64`, compute `fletcher64`, compare
- Import: `crc32` → `fletcher64`

**checkpoint.rs**:
- `CHECKSUM_OFFSET = BLOCK_SIZE - 8`
- `CheckpointError::ChecksumMismatch { slot, expected: u64, found: u64 }`
- Display: `"fletcher64 mismatch"` with `{:016x}` format
- `write_slot()`: `fletcher64` + 8 LE bytes
- `read_slot()`: read 8 bytes as `u64`, compute `fletcher64`
- Import: `crc32` → `fletcher64`

### Files changed
- `src/btree.rs`, `src/checkpoint.rs`

### Modules that inherit automatically (no changes)
- `src/omap.rs` — uses `BTree`
- `src/refcount_btree.rs` — uses `BTree`
- `src/fsck.rs` — uses btree walk (auto-verifies)
- `src/volume.rs` — uses btree/omap
- `src/fuse_fs.rs` — uses volume
- `tests/smoke.rs` — uses public API

---

## Block 3 — Version bump + test updates

### Solution
- `src/superblock.rs`: `SUPERBLOCK_VERSION` bumped from 2 to 3
- `src/btree_test.rs`: Updated 3 checksum tests:
  - `checksum_roundtrip_leaf`: `u32::from_le_bytes` (4 bytes) → `u64::from_le_bytes` (8 bytes)
  - `checksum_detects_zeroed_footer`: zero last 8 bytes instead of 4
  - `checksum_survives_tree_operations`: comments updated (no code change)
  - `checksum_detects_corruption`: no change needed (uses `..` pattern)
- `src/fsck.rs`: updated doc comments (CRC → Fletcher-64)

### Files changed
- `src/superblock.rs`, `src/btree_test.rs`, `src/fsck.rs`

---

## Final Status

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.7.4                         |
| Unit tests          | 223 passing                    |
| Smoke tests         | 3 passing                      |
| Total tests         | 226                            |
| Warnings            | 0                              |
| Build               | clean                          |
| Smoke gates         | all 3 CLEAN                    |
| SUPERBLOCK_VERSION  | 3                              |
| Checksum algorithm  | Fletcher-64 (8-byte footer)    |

### Test delta from Sprint 7
- +2 (fletcher64 tests)
- **Net: +2 tests** (224 to 226)

### What changed on-disk
- B-tree node footer: 4 bytes (CRC32 at offset 4092) → 8 bytes (Fletcher-64 at offset 4088)
- Checkpoint block footer: same migration
- USABLE_SIZE per node: 4092 → 4088 (4 bytes less payload capacity, negligible)
- SUPERBLOCK_VERSION: 2 → 3
