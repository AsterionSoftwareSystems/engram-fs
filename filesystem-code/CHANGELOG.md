# ENGRAM-fs — Changelog

All notable changes to this project are documented here.
Format: phase/sprint, date, summary, details.
For the pre-v0.7 implementation log, see `CHANGELOG_v0.6.md`.

---

## v0.13.0 — Sprint 13.0: Snapshot-to-Live Clones (2026-02-10)

### Added
- **`restore_file_from_snapshot()`** in `clone.rs`: Restore a single file from any snapshot into the live volume. Opens frozen snapshot omap/volume, resolves path in snapshot tree, creates new inode sharing all data blocks via refcount increment (no data copy).
- **`restore_dir_from_snapshot()`** in `clone.rs`: Recursive directory restore from a snapshot. Files share blocks via refcount, subdirectories recursed with depth guard (128 levels).
- **`CloneError::SnapshotPathNotFound`**: New error variant for missing paths in snapshot tree.
- **`engram-fs restore` CLI command**: `restore <image> --snapshot <name> <snap_path> <dest_path> [--passphrase P]`. Auto-detects file vs directory, flushes omap + allocator + checkpoint.
- **`smoke_p_snapshot_restore`**: 7-part integration test — create file → snapshot → modify → restore → verify data + refcounts + dir restore → fsck CLEAN.
- 10 new unit tests + 1 smoke test.

### Stats
- **494 tests** (478 unit + 16 smoke), 0 failing, 0 warnings
- Net +11 tests from Sprint 12.3
- **SUPERBLOCK_VERSION**: remains 7 (no on-disk format changes)

---

## v0.12.3 — Sprint 12.3: CAB Blocks — >2TB Support (2026-02-10)

### Added
- **CAB (CIB Address Block)**: Two-level index over CIB blocks for large volumes (>2TB). Each CAB entry = 16 bytes (`cib_block_addr: u64` + `total_free: u64`), 255 entries per CAB block.
- **Two-level allocation search**: Level 1 scans CAB entries to find the CIB block with the most free space. Level 2 scans only that CIB block's chunks. Falls back to flat CIB scan when below threshold.
- **`CAB_THRESHOLD = 16`**: CAB only activated when >16 CIB blocks (~10.4GB at 4KB block size). Below threshold, existing flat scan is used unchanged.
- **`CabEntry` type** in `spaceherd.rs`: `to_bytes()` / `from_bytes()` serialization with Fletcher-64 checksummed CAB blocks.
- **`cab_blocks_needed()`**: Returns 0 below threshold, otherwise `ceil(cib_blocks / 255)`.
- **`SpaceHerd::setup_cab()` / `load_cab()` / `flush_cab()`**: Full CAB lifecycle — create during format, load on mount, flush with CIB.
- **`Allocator::load_cab()` / `setup_cab()`**: Allocator-level wrappers for SpaceHerd CAB operations.
- **Superblock fields**: `cab_start: BlockAddress` and `cab_block_count: u64` at serialization offset 168–183. Default 0 = no CAB (backward compatible).
- **fsck `check_cab()`**: Validates Fletcher-64 checksums, CIB block address correctness, and `total_free` summary accuracy vs actual CIB chunk free_counts. CAB blocks marked reachable.
- **mkfs CAB layout**: Disk layout becomes `[checkpoint][bitmap][CIB][CAB][data...]` when CAB is needed. Both `mkfs()` and `mkfs_encrypted()` handle CAB block reservation.
- **`smoke_o_cab_verification`**: Integration test verifying no-CAB backward compat, CAB setup/flush/load roundtrip, and CAB-directed allocation.
- 7 new CAB unit tests + 1 smoke test.

### Changed
- **`SpaceHerd::flush(&mut self)`**: Changed from `&self` to `&mut self` — rebuilds CAB entries before flushing CIB and CAB blocks.
- **`best_chunk()` / `chunk_for_contiguous()`**: Auto-delegate to CAB-directed two-level search when CAB is active.
- All read-write `Allocator::load()` call sites now followed by `load_cab()` when `sb.cab_start != 0`.
- `open_image_with_passphrase()` in `main.rs` centrally loads CAB for all offline tools.

### Stats
- **483 tests** (468 unit + 15 smoke), 0 failing, 0 warnings
- Net +8 tests from Sprint 12.2
- **SUPERBLOCK_VERSION**: remains 7 (CAB fields use existing superblock padding, default 0)

---

## v0.12.2 — Sprint 12.2: Crash-Injection Tests + Partial copy_file_range (2026-02-10)

### Added
- **Crash-injection test suite** (`src/crash_test.rs`): 5 scenarios testing recovery from interrupted operations:
  - C1: Mid-checkpoint recovery (corrupted Fletcher-64 → falls back to prior valid checkpoint)
  - C2: Orphan block reclamation (allocated blocks not linked to inodes)
  - C3: Incomplete CoW detection (new block ref'd, old block not unref'd)
  - C4: Partial snapshot detection (catalog entry without persisted snapshot tree)
  - C5: Failed multi-alloc recovery (partial `alloc_run` with truncated image)
- **Partial `clone_range_with_omap()`** in `src/clone.rs`: Sub-file extent sharing — block-aligned ranges share blocks via refcount increment, unaligned edges do data copy.
- **Alignment constraint enforcement**: Block sharing only when `src_offset % BLOCK_SIZE == dest_offset % BLOCK_SIZE`. Otherwise falls back to pure data copy (256KB chunks).
- **FUSE `copy_file_range` generalization**: Removed offset-zero and full-length restrictions. All valid ranges route through `clone_range_with_omap()`. Full-file reflink fast path preserved.
- **`smoke_n_partial_clone`**: Integration test for partial range clone with aligned and unaligned offsets.
- 5 crash-injection tests + 7 partial clone unit tests + 1 smoke test.

### Stats
- **475 tests** (461 unit + 14 smoke), 0 failing, 0 warnings
- Net +28 tests from Sprint 12.1
- **SUPERBLOCK_VERSION**: remains 7 (no on-disk format changes)

---

## v0.12.1 — Sprint 12.1: TRIM + Offline Defragmentation (2026-02-10)

### Added
- **TRIM support**: `fallocate(PUNCH_HOLE | KEEP_SIZE)` reclaims backing-file space for freed blocks. Batched per checkpoint — `Allocator.trim_queue` populated in `unref_block()` when rc→0, drained and coalesced in `flush()`.
- **Graceful TRIM degradation**: `detect_trim_support()` probes at open time. Silently skips on unsupported filesystems.
- **Offline trim CLI**: `engram-fs trim <image> [--dry-run] [--passphrase]` — walks bitmap, punches holes for all free blocks.
- **Fragmentation analysis**: `analyze_fragmentation()` walks inode B-tree, counts extents per file. `DEFAULT_THRESHOLD = 4`, `MIN_BLOCKS_FOR_DEFRAG = 16`.
- **Offline defragmentation engine**: `defrag_file()` — allocates contiguous run, copies blocks (with CRC32C stamp), updates inode, unrefs old blocks. CoW-safe (shared blocks preserved for snapshots). Skips compressed files.
- **fsck fragmentation reporting**: `total_file_extents` and `fragmented_file_count` in FsckReport, Info finding emitted.
- **Defrag CLI**: `defrag <image> [--analyze] [--threshold N] [--dry-run] [--volume] [--passphrase]`.
- **`smoke_l_trim_defrag`** and **`smoke_m_trim_defrag_encrypted`**: Integration tests for TRIM + defrag on plain and encrypted volumes.
- New module `src/defrag.rs`.

### Stats
- **447 tests** (436 unit + 11 smoke), 0 failing, 0 warnings
- **SUPERBLOCK_VERSION**: remains 7

---

## v0.12.0 — Sprint 12: Per-Volume Encryption (2026-02-10)

### Added
- **New module `src/crypto.rs`**: AES-256-XTS encryption, Argon2id key derivation, Keybag format with passphrase-protected VEK wrapping.
- **Transparent block-level encryption**: encrypt/decrypt at `BlockDevice` I/O boundary — all upper layers (volume, fsck, snapshot, clone, compress) unchanged.
- **Dynamic encryption boundary**: `encrypt_start` per-image (container metadata always plaintext, volume data encrypted).
- **Keybag format**: 141 bytes — version, salt, Argon2 params (time=3, mem=64MB, par=4), encrypted VEK, SHA-256 verify hash.
- **VolumeRecord encryption fields**: `encrypted: bool`, `keybag_block: BlockAddress` (backward-compatible serialization).
- **`mkfs --encrypt`**: Creates encrypted filesystem images with passphrase-protected keybag.
- **Encrypted mount**: `--passphrase` / `--passphrase-file` flags, auto-detects encrypted volumes. Wrong passphrase → clean error.
- **`engram-fs rekey`**: Change passphrase without re-encrypting data (VEK unchanged, instant operation).
- **fsck/scrub encrypted support**: `--passphrase` flag, keybag block reachability tracking (fixes orphan false positive).
- **smoke_k_encryption**: 10-step integration test (mkfs → mount → CRUD → reopen → wrong passphrase → fsck → rekey → verify).
- **BlockDevice VEK take/restore**: `take_encryption_key()` / `restore_encryption_key()` for container metadata write isolation.
- 23 new tests (15 crypto, 6 block encryption, 1 fsck keybag, 1 smoke).

### Changed
- `BlockDevice` gains `encryption_key: RwLock<Option<Vek>>` and `encrypt_start: RwLock<u64>` fields
- `set_encryption_key()` now takes `(vek, start_block)` — dynamic boundary per image
- Checkpoint flow uses sync-before-take-VEK pattern for correct container/volume metadata separation
- Removed unused `ENCRYPT_START_BLOCK` constant from crypto.rs

### Dependencies
- `aes = "0.8"`, `xts-mode = "0.5"`, `argon2 = "0.5"`, `sha2 = "0.10"`, `rand = "0.8"`

### Stats
- **447 tests** (436 unit + 11 smoke), 0 failing, 0 warnings
- Net +23 tests from Sprint 11
- **SUPERBLOCK_VERSION**: remains 7 (encryption metadata in VolumeRecord, not superblock)

---

## v0.11.0 — Sprint 11: Multi-Volume Support (2026-02-10)

### Added
- **Per-volume snapshot scoping**: `snapshot_create()` gains `volume_id` parameter. CLI `--volume <name>` on snapshot create/list.
- **Cross-volume move**: `move_file_cross_volume()` in volume.rs — copy+unlink semantics, files + symlinks only, hardlinks with link_count > 1 rejected.
- **MoveError enum**: `IsDirectory`, `HardLinked`, `SameVolume`, `Volume` error variants for cross-volume operations.
- **Volume rename**: `VolumeCatalog::rename()` + CLI `engram-fs volume rename <old> <new>`.
- **Volume set-quota**: `VolumeCatalog::set_quota()` with validation against current used_blocks. CLI `volume set-quota`.
- **Volume set-reserve**: `VolumeCatalog::set_reserve()` with overcommit validation across all volumes. CLI `volume set-reserve`.
- **Cross-volume move CLI**: `engram-fs move <image> volA:/path volB:/path` with `parse_vol_path()` helper.
- **fsck snapshot volume_id validation**: `check_snapshot_catalog()` verifies each snapshot's volume_id against known volumes.
- **smoke_j_multi_volume_full_lifecycle**: 9-step integration test (mkfs → volumes → snapshots → move → rename → quota → fsck CLEAN).
- 20 new tests (6 snapshot, 8 cross-volume move, 3 rename, 4 quota/reserve, 1 smoke).

### Changed
- `snapshot_create()` signature expanded with `volume_id: u64` parameter (all 29 callers updated)
- `run_snapshot_list()` now shows volume_id column and supports `--volume` filter
- fsck `check_snapshot_catalog()` now accepts `&HashSet<u64>` of known volume IDs

### Stats
- **424 tests** (414 unit + 10 smoke), 0 failing, 0 warnings
- Net +20 tests from Sprint 10
- **SUPERBLOCK_VERSION**: remains 7 (all multi-volume fields already existed)

---

## v0.10.0 — Sprint 10: Transparent Compression (2026-02-09)

### Added
- **Transparent compression (zstd)**: Offline-only compression with transparent decompression on read (APFS model).
- **New module `src/compress.rs`**: Core zstd engine, 64KB independent chunks, block table, `compress_file_offline` / `decompress_file_offline`.
- **Inode flags byte** at serialization offset 9 (formerly padding): `INODE_FLAG_COMPRESSED = 0x01`, with `is_compressed()` / `set_compressed()` / `clear_compressed()` methods.
- **Block table in xattr** `engram.compression` (TABLE_INLINE mode): CompressionHeader (14 bytes) + ChunkEntry array (16 bytes each).
- **Transparent decompression on read**: Volume read path checks `is_compressed()`, decompresses relevant 64KB chunks.
- **Decompress-on-write / decompress-on-truncate**: Writing or truncating compressed files decompresses first, clears flag + xattr.
- **fsck compressed file validation**: `verify_compressed_file()` checks xattr header, chunk count, block table bounds.
- **Scrub Layer 2 deep integrity**: Per-chunk `uncompressed_crc32c` verification in `--full` scrub mode.
- **CLI**: `engram-fs compress <image> <path> [--level N]`, `engram-fs decompress <image> <path>`.
- 64 new tests (28 compress_test, 7 inode flags, 8 read, 10 write, 8 CLI, 6 fsck, 4 scrub, 1 smoke).

### Changed
- **`SUPERBLOCK_VERSION`**: bumped from 6 to 7

### New dependency
- `zstd` crate for zstd compression

### Stats
- **404 tests** (395 unit + 9 smoke), 0 failing, 0 warnings
- Net +64 tests from Sprint 9

---

## v0.9.0 — Sprint 9: Performance + Scalability (2026-02-09)

### Added
- **Chunk-Based Space Herd** (`src/spaceherd.rs`): Two-tier allocator — CIB index selects best chunk, bitmap does bit-level scan within chunk. CHUNK_SIZE = 32768 blocks. 170 ChunkInfo entries per CIB block, Fletcher-64 checksummed.
- **FUSE multi-threading**: `RwLock<FsState>` replaces `Mutex<FsState>`. Read ops take read lock, write ops take write lock. BlockDevice interior mutability via `Mutex<File>` + `RwLock<HashMap>`.
- **Resumable scrub**: `ScrubState` 72-byte sidecar file, `scrub_resumable()` walks inodes in B-tree order with 1000-inode checkpoints. Online retry on CRC32C mismatch. `scrub --resume <image>` CLI.
- **Escalation hooks**: `scrub_completed_clean()` resets to Normal; `scrub_found_errors(n)` sets ScrubRecommended.
- **IntegrityState atomics**: `AtomicU8` level + `AtomicU64` anomaly_count for lock-free `report_anomaly()`.
- 3 new smoke tests (smoke_f spaceherd, smoke_g multithreading, smoke_h resumable scrub).

### Changed
- **`SUPERBLOCK_VERSION`**: bumped from 5 to 6
- **BlockDevice signature cascade**: All downstream functions use `dev: &BlockDevice` (not `&mut`)
- **Allocator internals**: SpaceHerd integration with `resync_from_bitmap()` before CIB flush
- Superblock fields: `cib_start`, `cib_block_count`

### Stats
- **340 tests** (331 unit + 9 smoke), 0 failing, 0 warnings
- Net +86 tests from Sprint 8b

---

## v0.7.7 — Sprint 8b: Adaptive Integrity Layer (2026-02-09)

### Added
- **CRC32C (Castagnoli) data checksums**: deterministic sampling (`block_addr % sampling_factor == 0`), 4-byte footer at [4092..4096] on sampled blocks.
- **New module `src/integrity.rs`**: `IntegrityState`, `IntegrityLevel` (Normal → Elevated → Full → ScrubRecommended), `stamp_crc32c` / `verify_crc32c`, anomaly escalation.
- **Double checksum**: CRC32C for omap root, refcount B-tree root, snapshot catalog root — stored in superblock fields.
- **Scrub CLI**: `engram-fs scrub <image>` (sampled), `engram-fs scrub --full <image>` (all blocks).
- **fsck data checksum integration**: `data_checksum_errors` + `root_checksum_errors` in FsckReport.
- **CoW CRC32C stamping**: All cow write functions take `sampling_factor` param, stamp on sampled blocks.
- 15 new tests (3 checksum, 8 integrity, 3 cow, 1 smoke).

### Changed
- **`SUPERBLOCK_VERSION`**: bumped from 4 to 5
- Superblock fields: `sampling_factor: u64`, `omap_root_crc32c: u32`, `refcount_root_crc32c: u32`, `snapshot_catalog_root_crc32c: u32`

### Stats
- **254 tests** (249 unit + 5 smoke), 0 failing, 0 warnings
- Net +15 tests from Sprint 8a

---

## v0.7.6 — Sprint 8a: Extended Attributes (2026-02-09)

### Added
- **Extended attributes (xattrs)**: Full POSIX xattr support for files, directories, and symlinks.
- **New module `src/xattr.rs`**: `XattrStore` wrapping per-inode B-tree. Supports `get`, `set`, `list`, `remove` with `_with_omap` variants.
- **POSIX setxattr flags**: `XATTR_CREATE` (fail if exists), `XATTR_REPLACE` (fail if missing), 0 (upsert).
- **Inode v3 format**: `xattr_tree_root: u64` field at offset @72. Header grows from 72 to 80 bytes. `num_extents` remains at @68.
- **Volume xattr operations**: `get_xattr`, `set_xattr`, `list_xattrs`, `remove_xattr` + `_with_omap` variants (8 methods total).
- **FUSE xattr ops**: `getxattr`, `setxattr`, `listxattr`, `removexattr` fully implemented.
- **fsck xattr verification**: `verify_xattrs()` walks xattr B-trees, counts nodes in `computed_refs`. Snapshot xattr refs also verified.
- **Snapshot xattr support**: `ref_all_blocks` and `collect_all_referenced_blocks` walk xattr trees.
- 10 new xattr unit tests, 2 new inode v3 tests, 1 new smoke test (`smoke_d_xattr_snapshot_fsck`).

### Changed
- **`SUPERBLOCK_VERSION`**: bumped from 3 to 4

### Breaking
- On-disk format change: inode header grows from 72 to 80 bytes. Old v3 images rejected with `UnsupportedVersion`.

### Stats
- **239 tests** (235 unit + 4 smoke), 0 failing, 0 warnings
- Net +13 tests from Sprint 7.5 (10 xattr + 2 inode + 1 smoke)

---

## v0.7.4 — Sprint 7.5: Fletcher-64 Metadata Migration (2026-02-09)

### Added
- **Fletcher-64 checksum**: `pub fn fletcher64(data: &[u8]) -> u64` in `checksum.rs`. APFS-compatible algorithm from `apfsprogs/lib/checksum.c`.
- 2 new tests: `fletcher64_known_vectors`, `fletcher64_nonzero_for_zero_data`

### Changed
- **B-tree nodes**: metadata footer changed from CRC32 (4 bytes) to Fletcher-64 (8 bytes). `CHECKSUM_SIZE=8`, `CHECKSUM_OFFSET=4088`, `USABLE_SIZE=4088`.
- **Checkpoint blocks**: same CRC32→Fletcher-64 migration. Footer now 8 bytes at offset 4088.
- **`BTreeError::ChecksumMismatch`**: fields changed from `u32` to `u64`
- **`CheckpointError::ChecksumMismatch`**: fields changed from `u32` to `u64`
- **`SUPERBLOCK_VERSION`**: bumped from 2 to 3

### Breaking
- On-disk format change: metadata checksum footer grows from 4 to 8 bytes. Old v2 images rejected with `UnsupportedVersion`.

### Stats
- **226 tests** (223 unit + 3 smoke), 0 failing, 0 warnings
- Net +2 tests from Sprint 7 (2 fletcher64 tests)

---

## v0.7.3 — Sprint 7: POSIX MVP + UX Hardening (2026-02-09)

### Added
- **Inode v2 format**: `mode`, `uid`, `gid` fields added to Inode struct. Fixed header grows 60 to 72 bytes. `SUPERBLOCK_VERSION` bumped to 2.
- **Real `setattr`**: mode/uid/gid params handled, persisted to inode. `create()` and `mkdir()` pass mode/uid/gid from FUSE request.
- **Symlinks**: `InodeType::Symlink = 3`, FUSE `symlink()` and `readlink()` fully implemented. Target stored as file data. Survives snapshot, clone, fsck.
- **Hard links**: FUSE `link()` implemented (increments `link_count`, adds dir entry). Directories rejected with EPERM.
- **CLI `engram-fs info <image>`**: prints superblock, allocator stats, volume roots, omap, snapshot catalog.
- **3 integration smoke tests** (`tests/smoke.rs`): chmod/chown+snapshot, symlink+snapshot, hardlink+unlink — all fsck CLEAN.

### Changed
- `inode_to_attr()`: uses `inode.mode`/`inode.uid`/`inode.gid` instead of hardcoded values
- `unlink()`: now respects `link_count` — decrements and only deletes inode when count reaches 0
- `rename()` cross-directory target-exists: same `link_count`-aware logic as `unlink()`
- Type guards across volume.rs, clone.rs changed from `!is_file()` to `is_dir()` (allows symlinks through read/write/truncate paths)
- `RefcountError` and `refcount_blocks_needed()` moved from `refcount.rs` to `allocator.rs`

### Removed
- `src/refcount.rs` and `src/refcount_test.rs` — legacy flat refcount table, dead since Sprint 5

### Breaking
- On-disk format change: inode header 60 to 72 bytes. Old v1 images rejected with `UnsupportedVersion`.

### Stats
- **224 tests** (221 unit + 3 smoke), 0 failing, 0 warnings
- Net +5 tests from Sprint 6 (+3 inode v2, +3 symlinks, +4 hardlinks, +3 smoke, -8 legacy refcount)

---

## v0.7.2 — Sprint 6: fsck Metadata Awareness + Sparse Cache (2026-02-09)

### Added
- Sparse refcount cache: `HashMap<BlockAddress, u32>` replaces `Vec<u32>` — O(shared_blocks) memory instead of O(total_blocks)
- `Allocator::cache_entries()` diagnostic method
- fsck metadata-aware `computed_refs`: omap nodes, inode tree nodes, directory nodes, overflow chain blocks all counted for both live volume and snapshots
- `verify_directory()` now propagates `computed_refs` for directory B-tree node tracking

### Changed
- `Allocator::load()` eliminates O(N) bitmap scan — only loads B-tree entries (rc >= 2), defaults derived from bitmap
- `Allocator::cache_get()` derives default rc from bitmap: 1 if used, 0 if free
- `Allocator::unref_block()` / `force_free()` remove cache entries at rc=0 (prevents zombie entries)
- `ref_all_blocks()` (snapshot.rs): changed inode tree walk from `for_each_with_omap` to `walk_all_with_omap`, removed redundant omap entry walk — fixes double-counting of directory B-tree nodes
- `collect_all_referenced_blocks()` (snapshot.rs): same fix as `ref_all_blocks`
- fsck snapshot walk: changed from `for_each_with_omap` to `walk_all_with_omap` for collecting inode tree node addresses

### Fixed
- **`ref_all_blocks` double-counting bug**: directory B-tree nodes were ref'd both via omap entries (step 2) and via directory tree walk (step 5), causing on-disk rc=3 instead of rc=2 after snapshot. Fixed by collecting all virtual tree node addresses via `walk_all_with_omap` and removing the separate omap entry ref walk.
- **fsck false-positive warnings after snapshots**: "block N: on-disk rc=2 but no data extent references it" — metadata blocks are now correctly tracked in `computed_refs`

### Stats
- **219 tests**, 0 failing, 0 warnings
- +6 tests (3 sparse cache + 3 fsck metadata)

### Known limits resolved
- ~~Refcount cache is full-volume in RAM~~ — now sparse HashMap, scales O(shared_blocks)

---

## v0.7.1 — Sprint 5: Clones + Scale (2026-02-09)

### Added
- Omap-aware reflink cloning: `clone_file_with_omap()`, `clone_blocks_to_existing_with_omap()`
- Recursive directory clone: `clone_directory_with_omap()` with depth guard (128)
- FUSE `copy_file_range` — `cp --reflink=always` works without data duplication
- CLI `engram-fs clone <image> <src> <dest>` for file and directory clones
- Path resolution: `resolve_path_with_omap()` for CLI path→inode lookup
- Refcount B-tree (`refcount_btree.rs`) — on-disk backing store for shared block tracking
- `RefcountBTree` struct: only stores entries for `rc >= 2`, implicit `rc = 1`
- `BTree::insert_raw()` / `delete_raw()` — bitmap-only node allocation, breaks Allocator↔BTree circular dependency
- Superblock field `refcount_tree_root` for persisting refcount B-tree across checkpoints
- fsck walks refcount B-tree nodes into reachable set (no false orphan errors)
- `Allocator::dirty_count()` diagnostic method

### Changed
- Allocator internals: hybrid cache (`Vec<u32>` in-memory + B-tree on-disk) replaces flat `RefcountTable`
- `Allocator::load()` second param changed from `refcount_start` to `refcount_tree_root`
- `Allocator::flush()` writes dirty entries to B-tree via `insert_raw`/`delete_raw`
- Refcount dirty tracking: `Vec<bool>` → `HashSet<BlockAddress>` (O(k) memory vs O(N))
- `copy_file_range` partial ranges return `EOPNOTSUPP` (was `EINVAL`) — enables userland fallback
- Unsupported `copy_file_range` flags return `EINVAL`

### Fixed
- Clone tests correctly re-read inode after `write_file_with_omap` to get current extents
- fsck `check_superblock` no longer flags `refcount_block_count == 0` when B-tree root exists

### Breaking
- On-disk format not backward compatible with v0.7.0 images (superblock v2)

### Stats
- **213 tests**, 0 failing, 0 warnings
- ~1,300 LOC added across 6 implementation blocks

### Known limits
- Refcount cache is full-volume in RAM (`Vec<u32>` = 4 bytes/block). Paged/LRU cache planned for Sprint 6.
- `copy_file_range` only supports full-file clone (offset=0, len>=size). Partial ranges fall back to normal copy.
- Directory clone is not atomic — partial clone is valid but incomplete on failure.

---

## v0.7.0 — Sprint 3+4: Omap + Snapshots (2026-02-08)

### Added
- **Object Map integration into all B-trees** — inode tree and directory trees
  now route every node mutation through the omap (`OID → physical address`).
  Every write allocates a new physical block; old blocks survive for previous
  checkpoints. This is the foundation for snapshots.
- **Omap-aware B-tree methods** — `insert_with_omap`, `delete_with_omap`,
  `search_with_omap`, `for_each_with_omap`, `walk_all_with_omap` in `btree.rs`.
  Original physical methods preserved as-is (zero regression to omap's own tree).
- **Omap-aware volume operations** — full `_with_omap` variants for
  `create_inode`, `update_inode`, `delete_inode`, `get_inode`, all directory
  entry operations (`add`, `remove`, `rename`, `lookup`, `list`), and file I/O
  (`read_at`, `write_at`, `truncate`, `write_file`) in `volume.rs`.
- **Omap-aware directory operations** — `add_entry_with_omap`,
  `remove_entry_with_omap`, `rename_entry_with_omap`, `lookup_with_omap`,
  `list_entries_with_omap`, `is_empty_with_omap` in `directory.rs`.
- **FUSE layer wired to omap** — all metadata mutations in `fuse_fs.rs` use
  `_with_omap` methods. Checkpoint persists `omap_root` + `next_oid`.
- **`format_with_omap`** — `mkfs` creates volumes with omap-tracked inode trees
  from the start.
- **fsck omap awareness** — offline verifier resolves virtual trees through omap,
  collects physical addresses correctly for reachability analysis.
- **Orphan recovery omap awareness** — `recover_orphans` in `checkpoint.rs`
  distinguishes virtual (OID) vs physical addresses when walking directory inodes.

### Fixed
- **Checkpoint rollback now produces correct filesystem state.** Previously,
  rollback restored the superblock but child B-tree nodes had been overwritten
  in-place. Now all virtual tree nodes are immutable once written — rollback
  restores the exact state from any checkpoint in the ring buffer.
- **Directory extents correctly handled during orphan recovery.** With omap,
  `ext.start` for directories is an OID, not a physical address — no longer
  incorrectly inserted into the reachable block set.

### Validated
- **146 unit tests pass** — zero regressions from the omap integration.
- **End-to-end rollback test**: mkfs → mount → create STATE A → unmount →
  mount → create STATE B → unmount → rollback to STATE A → mount → only
  STATE A files exist, STATE B completely gone, no ghost entries.
- **fsck reports CLEAN** after rollback + orphan recovery (0 refcount
  mismatches, 0 bitmap errors).
- **44 orphan blocks reclaimed** correctly during rollback (STATE B's
  physical blocks freed).

### Breaking
- **On-disk format change.** Images created before v0.7.0 are incompatible.
  Reformat with `engram-fs mkfs` required.

---

## v0.6.0 — Sprint 2: Checkpoint Ring Buffer (2026-02-08)

### Added
- 64-slot circular checkpoint ring buffer replacing dual-slot scheme.
- `checkpoint list` and `checkpoint rollback <seq>` CLI commands.
- Object Map module (`omap.rs`) with 8 tests — B-tree mapping OID→physical.
- Superblock fields: `omap_root`, `next_oid`, `checkpoint_ring_index`.

### Breaking
- Checkpoint area expanded from 2 blocks to 64. On-disk format change.

See `CHANGELOG_v0.6.md` for full Sprint 2 details.

---

## v0.5.0 — Sprint 1: Hardening & Correctness (2026-02-08)

### Added
- CRC32 integrity footer on every B-tree node (CONTRACT §11).
- Transaction pre-allocation on all write paths (`ensure_available` + `check_quota`).
- Crash recovery with orphan block reclamation (`recover_orphans`).
- Offline verification tool `engram-fsck` (CONTRACT §12).
- Shared `checksum.rs` module.

See `CHANGELOG_v0.6.md` for full Sprint 1 details.

---
