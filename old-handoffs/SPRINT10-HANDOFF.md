# ENGRAM-fs Sprint 10 — Handoff Document
## Transparent Compression (zstd)
### Generated: 2026-02-09

---

## Pre-Sprint State (post Sprint 9)

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.9.0                         |
| Tests               | 340 passing (331 unit + 9 smoke) |
| Warnings            | 0                              |
| SUPERBLOCK_VERSION  | 6                              |
| Inode header        | 80 bytes (v3)                  |

---

## Sprint 10 Scope

From ROADMAP Phase C — Transparent Compression. APFS-style offline-only zstd compression with transparent decompression on read. Writes to compressed files decompress first.

**Eight blocks completed (B1 → B2 → B3 → B6 → B4 → B5 → B7 → B8):**

---

## B1 — Inode flags byte (offset 9)

### Problem
No inode-level flag to mark a file as compressed. Offset @9 was unused padding.

### Solution
- Repurposed padding byte at serialization offset 9 as `flags: u8`
- Defined `INODE_FLAG_COMPRESSED = 0x01`
- Added `is_compressed()` / `set_compressed()` / `clear_compressed()` methods to Inode
- SUPERBLOCK_VERSION: 6 → 7

### Files changed
- `src/inode.rs`, `src/superblock.rs`

### Tests: +7

---

## B2 — Compression core engine (`src/compress.rs` — NEW)

### Problem
No compression/decompression engine.

### Solution
- **New module `src/compress.rs`**: core zstd compression engine
- **64KB compression chunks** (16 × 4KB blocks), each compressed independently
- **CompressionHeader**: 14 bytes
  - `algo: u8` (1 = zstd)
  - `table_mode: u8` (0x00 = TABLE_INLINE)
  - `uncompressed_size: u64`
  - `chunk_count: u32`
- **ChunkEntry**: 16 bytes
  - `physical_start: u64` — starting block address of compressed data
  - `compressed_size: u32` — bytes of compressed data
  - `uncompressed_crc32c: u32` — CRC32C of original uncompressed 64KB chunk
- **Block table stored as xattr** `engram.compression`
- **Max inline**: ~255 MB (4095 chunks × 64KB)
- Compression level configurable (default: zstd level 3)

### Files changed
- `src/compress.rs` (NEW), `src/lib.rs`

### Tests: +20

---

## B3 — Transparent decompression on read

### Problem
FUSE read path didn't know about compressed files.

### Solution
- Volume `read_file_at` / `read_at` checks `inode.is_compressed()`
- If compressed: reads `engram.compression` xattr, locates relevant chunk(s), decompresses into buffer
- Handles partial reads across chunk boundaries
- Returns uncompressed data transparently to FUSE caller

### Files changed
- `src/volume.rs`

### Tests: +8

---

## B4 — Decompress-on-write and decompress-on-truncate

### Problem
APFS model: writing to a compressed file should decompress it first.

### Solution
- Write path checks `inode.is_compressed()` — if compressed, decompresses entire file first, then writes
- Truncate path: same — decompresses before truncating
- Uses `cow::alloc_and_write` (stamps CRC only on sampled blocks) for decompressed data
- Clears `INODE_FLAG_COMPRESSED`, removes `engram.compression` xattr

### Files changed
- `src/volume.rs`

### Tests: +10

---

## B5 — Offline compress/decompress CLI

### Problem
No way to compress existing files or decompress compressed files from CLI.

### Solution
- `compress_file_offline(dev, alloc, vol, omap, inode_id, level)` — reads file data, compresses in 64KB chunks, writes compressed blocks, sets xattr + flag
- `decompress_file_offline(dev, alloc, vol, omap, inode_id)` — reads compressed data, decompresses, writes uncompressed blocks via `alloc_and_write`, clears flag + xattr
- CLI: `engram-fs compress <image> <path> [--level N]`
- CLI: `engram-fs decompress <image> <path>`
- FUSE entry points: `compress_file()`, `decompress_file()` in `fuse_fs.rs`

### Files changed
- `src/compress.rs`, `src/fuse_fs.rs`, `src/main.rs`

### Tests: +8

---

## B6 — fsck validation for compressed files

### Problem
fsck didn't validate compression metadata or compressed file structure.

### Solution
- `verify_compressed_file()` function: validates xattr header, checks chunk count, verifies block table bounds
- Integrated into `verify_inode_entry()` — called for any inode with `INODE_FLAG_COMPRESSED`
- Validates: algo field, table_mode, uncompressed_size consistency, chunk entry physical_start within volume bounds

### Files changed
- `src/fsck.rs`

### Tests: +6

---

## B7 — Scrub deep integrity (Layer 2 chunk CRC32C)

### Problem
Layer 1 CRC32C verification (on physical 4KB blocks) is skipped for compressed inodes since compressed data blocks don't have CRC32C footers. No integrity check existed for compressed data.

### Solution
- **Two-layer integrity model**:
  - Layer 1 = CRC32C on physical 4KB blocks (skipped for compressed inodes)
  - Layer 2 = per-chunk `uncompressed_crc32c` — only runs in `--full` scrub mode
- Layer 2 deep check: decompresses each chunk, computes CRC32C, compares against stored value in block table
- Scrub `--full` activates Layer 2 for all compressed inodes

### Files changed
- `src/fsck.rs`

### Tests: +4

---

## B8 — smoke_i_compression end-to-end integration

### Problem
No integration test exercising the full compress → read → write → decompress → fsck cycle.

### Solution
- `smoke_i_compression`: creates file, compresses offline, reads back (transparent decompression), writes (triggers decompress-on-write), re-compresses, fsck CLEAN throughout

### Files changed
- `tests/smoke.rs`

### Tests: +1

---

## Test Summary

| Category | Count | Notes |
|----------|-------|-------|
| compress_test.rs (NEW) | +28 | Core engine, header/chunk ser/de, compress/decompress round-trip |
| inode flags | +7 | Flags byte, is_compressed/set_compressed |
| volume read compressed | +8 | Transparent decompression on read |
| volume decompress-on-write | +10 | Write + truncate trigger decompression |
| compress offline CLI | +8 | compress_file_offline, decompress_file_offline |
| fsck compressed | +6 | Compression metadata validation |
| scrub Layer 2 | +4 | Deep chunk CRC32C verification |
| smoke.rs | +1 | smoke_i_compression |
| **Sprint total** | **+64** | |
| **Project total** | **404** | 395 unit + 9 smoke |

---

## Post-sprint State

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.10.0                        |
| Unit tests          | 395 passing                    |
| Smoke tests         | 9 passing                      |
| Total tests         | 404                            |
| Warnings            | 0                              |
| Build               | clean                          |
| SUPERBLOCK_VERSION  | 7                              |

### What changed on-disk
- Inode flags byte at serialization offset 9 (formerly padding): `INODE_FLAG_COMPRESSED = 0x01`
- Block table stored as xattr `engram.compression` (TABLE_INLINE mode)
- SUPERBLOCK_VERSION: 6 → 7

### New dependency
- `zstd` crate in Cargo.toml

### Files modified/created
| File | Status |
|------|--------|
| `src/compress.rs` | **NEW** — Core compression engine, block table, offline ops |
| `src/compress_test.rs` | **NEW** — 28 compression tests |
| `src/inode.rs` | Modified — flags byte, is_compressed/set_compressed |
| `src/superblock.rs` | Modified — VERSION 6 → 7 |
| `src/volume.rs` | Modified — transparent read, decompress-on-write/truncate |
| `src/fsck.rs` | Modified — compressed file verification, scrub Layer 2 |
| `src/fuse_fs.rs` | Modified — compress_file()/decompress_file() entry points |
| `src/main.rs` | Modified — compress/decompress CLI subcommands |
| `src/lib.rs` | Modified — `pub mod compress` |
| `tests/smoke.rs` | Modified — smoke_i_compression |

### Key design decisions
- **Offline-only compression** (APFS model): writes to compressed files decompress first
- **64KB independent chunks**: enables random read access without full-file decompression
- **Two-layer integrity**: Layer 1 (CRC32C footers) skipped for compressed blocks; Layer 2 (chunk CRC32C) handles their integrity
- **`cow::alloc_and_write` for decompressed data** (NOT `stamp_crc32c`): stamps CRC only on sampled blocks, doesn't unconditionally overwrite last 4 bytes
