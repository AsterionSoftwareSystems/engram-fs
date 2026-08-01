# ENGRAM-fs — Development Roadmap

# Updated: 2026-02-10 (post Sprint 13.6)

# Sources: APFS specification, apfsprogs, linux-apfs-rw, current codebase analysis

---

## Current State (v0.13.6 — Sprint 13.6 completed)

### What exists and works:

- **Block I/O**: 4096-byte blocks, file-backed device, interior mutability (Mutex<File> + RwLock<HashMap>), AES-256-XTS encryption at I/O boundary
- **Chunk-Based Space Herd**: two-level allocator — CIB index selects best chunk, bitmap scan within chunk. O(N/32768) allocation. CAB two-level index for >2TB volumes
- **Reference count B-tree**: on-disk persistence for shared block tracking. Only blocks with rc >= 2 stored. insert_raw/delete_raw for metadata trees
- **B-tree**: with CoW support, Fletcher-64 per node, virtual mode with omap support, insert_raw/delete_raw for metadata trees
- **Object Map (omap)**: OID→physical indirection layer for all virtual trees. Container omap for catalog virtualization
- **Inodes**: file + directory + symlink types, nanosecond timestamps, extent overflow chains, inode v3 format (80-byte header with mode/uid/gid/xattr_tree_root), flags byte (offset 9)
- **Extended attributes (xattrs)**: per-inode B-tree, FUSE getxattr/setxattr/listxattr/removexattr, POSIX flags
- **POSIX metadata**: real mode/uid/gid in inodes, setattr handles chmod/chown, create/mkdir respect FUSE request parameters
- **Symlinks**: InodeType::Symlink, FUSE symlink()/readlink(), target stored as file data, survives snapshot/clone/fsck
- **Hard links**: FUSE link(), unlink() and rename() with link_count awareness, directories rejected with EPERM
- **Directory operations**: create, lookup, list, remove, rename (backed by B-tree with omap support)
- **Multi-volume container model**: VolumeCatalog (virtualized through container omap), per-volume omap, inode tree, quota/reserve, cross-volume move (copy+unlink semantics)
- **CoW engine**: cow_write (rc=1 in-place, rc>1 copy), cow_modify, CRC32C stamping on sampled blocks, alloc_near locality
- **Cloning**: file + directory cloning via refcount increment, FUSE copy_file_range (full-file + partial range), CLI engram-fs clone
- **Directory cloning**: recursive with depth guard (128), symlink-aware
- **Snapshot-to-live clones**: restore_file_from_snapshot(), restore_dir_from_snapshot() — block-sharing clone from any snapshot
- **Checkpoint**: 64-slot ring buffer, commit/recover/list/rollback
- **Checkpoint rollback**: fully functional — restores exact filesystem state
- **FUSE**: multi-threaded read-write mount (RwLock). All POSIX ops + xattrs + copy_file_range. 28 operations implemented
- **Adaptive Integrity Layer**: deterministic CRC32C sampling (default factor=64, ~1.5%). Anomaly escalation (Normal→Elevated→Full→ScrubRecommended). Double checksum on 3 root nodes
- **Resumable Scrub**: scrub --resume, online retry, checkpoints every 1000 inodes, escalation hooks
- **Transparent Compression**: offline-only zstd, independent 64KB chunks, block table in xattr, transparent decompression on read, decompression on write
- **Per-volume encryption**: AES-256-XTS at block I/O boundary, Argon2id key derivation (time=3, mem=64MB, par=4), keybag format, instant rekey
- **TRIM/discard**: batched PUNCH_HOLE per checkpoint, graceful degradation on unsupported FS, offline trim CLI
- **Offline defragmentation**: analyze_fragmentation(), defrag_file() with CoW-safe block relocation, skip compressed files
- **Crash-injection tests**: 5 scenarios (mid-checkpoint recovery, orphan reclamation, incomplete CoW, partial snapshot, failed multi-alloc)
- **Allocation locality**: alloc_near() (file affinity), alloc_metadata() (metadata zone preference), alloc_run_near() for contiguous runs
- **Snapshot diff engine**: omap_diff() parallel sorted walk, snapshot_diff() inode-level resolution
- **Auto-snapshots**: on mount/unmount (configurable via --no-auto-snapshot), file history CLI, auto-pruning (--max-auto-snapshots)
- **Catalog virtualization**: snapshot catalog + volume catalog through container omap, ObjectType enum for runtime classification
- **engram-fsck**: offline verification — metadata-aware, snapshot-aware, compressed file validation, data checksum verification, CAB validation, keybag reachability. **--repair mode** (orphan reclamation + refcount correction)
- **Orphan recovery**: reachable block analysis + reclamation on rollback/crash, snapshot-aware
- **Concurrent mount lock file**: `.lock` sidecar with PID, stale detection, auto-release on destroy()
- **Signal handling**: SIGTERM/SIGINT → `fusermount3 -u` → destroy() → auto-snapshot + checkpoint + lock release
- **Integrity persistence**: escalation level survives remount via superblock field
- **Snapshots**: create/delete/list/mount-snap/exclusive-space/restore/diff — all CLI commands operational
- **CLI tools**: mkfs, mount, mount-ro, mount-snap, fsck (--repair --yes), checkpoint (list/rollback), snapshot (create/list/delete/space), clone, diff, history, restore, move, volume (create/delete/list/rename), compress, decompress, scrub, info, rekey, defrag, trim
- **Systemd**: user service for automounting
- **Tests**: 536 passing (517 unit + 19 smoke), 0 warnings
- **On-disk format**: SUPERBLOCK_VERSION = 8, inode v3 (80-byte header), integrity_level byte in superblock
- **Stress tested**: 238K+ files, 500MB writes, rollback verified as fsck-clean

### What's missing or primitive:

- No structured logging (uses env_logger + eprintln)
- No performance benchmarks or CI regression detection
- Send/receive diff engine exists but no stream serialization/apply
- No readahead/prefetch for sequential reads
- No inode LRU cache (every FUSE lookup traverses B-tree)

---

## Codebase Snapshot (v0.13.6)

| Module | LOC (prod) | LOC (test) | Status |
|--------|-----------|-----------|--------|
| fuse_fs.rs | ~2,010 | — | FUSE multi-threaded, 28 ops, CLI wrappers |
| volume.rs | ~1,880 | ~1,660 | Inode/dir/file/xattr, VolumeCatalog |
| fsck.rs | ~1,460 | ~1,200 | Scrub, compression, CRC data, CAB, keybag |
| main.rs | ~1,640 | — | CLI 21 commands + subcommands |
| btree.rs | ~975 | ~236 | CoW+omap+Fletcher-64, mature |
| snapshot.rs | ~640 | ~597 | Create/delete/mount/diff, catalog virtualized |
| checkpoint.rs | ~570 | ~255 | 64-slot ring |
| allocator.rs | ~550 | ~434 | SpaceHerd + alloc_near + alloc_metadata |
| compress.rs | ~490 | ~505 | zstd engine, block table, CLI |
| spaceherd.rs | ~450 | ~271 | CIB index, chunk allocation |
| inode.rs | ~450 | ~169 | v3 format, flags byte |
| clone.rs | ~415 | ~848 | File+dir clone, partial range, snapshot restore |
| omap.rs | ~360 | ~321 | OID→physical, omap_diff, ObjectType |
| block.rs | ~315 | ~335 | Interior mutability, AES-256-XTS |
| bitmap.rs | ~295 | ~183 | Flat bitmap |
| directory.rs | ~275 | ~126 | B-tree backed |
| defrag.rs | ~275 | ~182 | Fragmentation analysis + offline defrag |
| superblock.rs | ~215 | ~87 | Version 8 |
| crypto.rs | ~220 | ~135 | AES-XTS + Argon2id + Keybag |
| xattr.rs | ~190 | ~111 | Per-inode B-tree |
| refcount_btree.rs | ~130 | ~161 | Sparse on-disk |
| cow.rs | ~125 | ~147 | rc-aware CoW + CRC32C stamping |
| integrity.rs | ~105 | ~122 | CRC32C sampling, escalation |
| checksum.rs | ~70 | ~49 | Fletcher-64 + CRC32C |
| lib.rs | ~25 | — | Module exports |
| crash_test.rs | — | ~211 | 5 crash-injection scenarios |
| smoke.rs (tests/) | — | ~1,630 | 19 integration smoke tests |
| **TOTAL** | **~14,485** | **~8,845** | **517 tests** |

---

## Completed Phases

### Phase 7 — Hardening & Correctness (Sprint 1, v0.5.0)

- **7.1 Metadata Checksums**: CRC32 footer on every B-tree node, verification on read, rejection on mismatch
- **7.2 Transaction Pre-allocation**: worst-case block reservation before mutations, ENOSPC before touching anything
- **7.3 Crash Recovery Hardening**: bitmap generation counter, orphan reclamation on recovery
- **7.4 engram-fsck**: offline verification — superblock, inode B-tree walk, extent enumeration, bitmap verification

### Phase 8 — Checkpoint Evolution (Sprint 2, v0.6.0)

- **8.1 Ring Buffer**: 64-slot ring replacing dual-slot. `checkpoint list` / `checkpoint rollback <seq>`
- **8.2 Object Map**: omap.rs with B-tree mapping OID→physical. Superblock fields: omap_root, next_oid, checkpoint_ring_index

### Phase 9 — Object Map & Snapshots (Sprints 3+4, v0.7.0)

- **9.1 Object Map** (Sprint 3): B-tree CRUD with omap support, all virtual trees routed through omap, 146 tests
- **9.2 Snapshot Create/Mount** (Sprint 4): freeze omap root + volume state, SnapshotCatalog B-tree, mount-snap read-only
- **9.3 Snapshot Delete/Reclaim** (Sprint 4): walk snapshot omap, decrement refcounts, exclusive space computation
- **9.4 Snapshot-Aware FUSE** (Sprint 4): full CLI, fsck + orphan recovery with snapshot awareness, stale CoW block leak fix

### Phase 10 — FUSE Cloning (Sprint 5, v0.7.1)

- **10.1 FUSE Clone**: copy_file_range → `cp --reflink=always`, omap-aware reflink, clone CLI command
- **10.2 Directory Cloning**: recursive with depth guard (128), symlink-aware, O(1) per file

### Phase 11 — Scalability (Partial) (Sprint 5+6)

- **11.1 Reference Count B-tree** (Sprint 5): refcount_btree.rs, only rc>=2 stored, insert_raw/delete_raw for metadata trees
- **Sprint 6**: sparse cache HashMap<BlockAddress, u32>, metadata-aware fsck (omap/inode/directory nodes in computed_refs)

### Phase 12 — POSIX Completeness (Partial) (Sprint 7, v0.7.3)

- **12.1 Symlinks**: InodeType::Symlink, FUSE symlink/readlink, target as file data, 0o777 default
- **12.2 Hard Links**: FUSE link(), unlink/rename with link_count awareness, EPERM on directories
- **12.4 Permissions & Ownership**: inode v2 (72-byte header: mode/uid/gid), SUPERBLOCK_VERSION = 2, real setattr

### Phase 15.1 — Info CLI (Partial) (Sprint 7)

- `engram-fs info <image>`: full container/volume metadata summary

### Phase F — Metadata Migration to Fletcher-64 (Sprint 7.5, v0.7.4)

- Fletcher-64 checksum function in checksum.rs
- All metadata objects (B-tree nodes, checkpoint blocks) migrated to Fletcher-64 footers
- SUPERBLOCK_VERSION bumped to 3

### Phase A — Extended Attributes (Sprint 8a, v0.7.6)

- xattr.rs module with per-inode B-tree storage
- FUSE: getxattr, setxattr, listxattr, removexattr
- Inode v3 format (80-byte header, xattr_tree_root at @72)
- fsck verification of xattrs + snapshot xattr awareness
- SUPERBLOCK_VERSION bumped to 4

### Phase B — Adaptive Integrity Layer (Sprint 8b, v0.7.7)

- integrity.rs — deterministic CRC32C sampling, anomaly escalation (4 levels)
- CoW CRC32C stamping on sampled blocks
- Double checksum for 3 critical root nodes
- Scrub CLI: `engram-fs scrub` / `scrub --full`
- Data checksum integration in fsck
- SUPERBLOCK_VERSION bumped to 5

### Phase E — Chunk-Based Space Herd (Sprint 9, v0.9.0)

- spaceherd.rs — CIB index over bitmap, two-level allocation
- CHUNK_SIZE = 32768 blocks, 170 entries per CIB block, Fletcher-64 checksummed
- `resync_from_bitmap()` reconciliation before CIB flush
- SUPERBLOCK_VERSION bumped to 6

### Phase 11.3 — Multi-threaded FUSE (Sprint 9, v0.9.0)

- BlockDevice interior mutability (Mutex<File> + RwLock<HashMap>)
- RwLock<FsState>: read ops take read lock, write ops take write lock
- IntegrityState atomics for lock-free anomaly reporting
- &BlockDevice signature cascade through all modules

### Phase 13.2 — Resumable Scrub (Sprint 9, v0.9.0)

- ScrubState 72-byte sidecar, scrub_resumable(), checkpoints every 1000 inodes
- Online retry on CRC32C mismatch
- Escalation hooks: scrub_completed_clean(), scrub_found_errors(n)
- CLI: `scrub --resume <image>`

### Phase C — Transparent Compression (Sprint 10, v0.10.0)

- compress.rs — zstd engine, independent 64KB chunks, block table in xattr
- Transparent decompression on read, decompression on write/truncate
- Offline CLI: `compress <image> <path> [--level N]`, `decompress <image> <path>`
- Two-layer integrity: Layer 1 (CRC32C) skipped for compressed; Layer 2 (per-chunk CRC32C) in full scrub
- fsck validation of compressed files
- SUPERBLOCK_VERSION bumped to 7

### Phase 14 — Multi-Volume Container Model (Sprint 11, v0.11.0)

- VolumeCatalog B-tree with VolumeRecord entries, per-volume omap/inode-tree/quota/reserve
- Cross-volume move (copy+unlink semantics), volume create/delete/list/rename CLI
- Per-volume snapshots with explicit volume_id param
- fsck multi-volume awareness (known_volume_ids validation)
- FUSE mounts 1 volume; cross-volume ops are CLI offline only

### Phase D1 — Per-Volume Encryption (Sprint 12, v0.12.0)

- crypto.rs: AES-256-XTS at block I/O boundary, Argon2id key derivation (time=3, mem=64MB, par=4)
- Keybag format: 141-byte struct with salt, Argon2 params, encrypted VEK, SHA-256 verify hash
- Dynamic encrypt_start per image, VEK take/restore pattern for container metadata writes
- CLI: `mkfs --encrypt`, `mount --passphrase`, `fsck --passphrase`, `scrub --passphrase`, `rekey`

### Phase G — TRIM + Offline Defragmentation (Sprint 12.1)

- TRIM via `fallocate(PUNCH_HOLE | KEEP_SIZE)`, batched per checkpoint, graceful degradation
- Offline trim CLI: `engram-fs trim <image> [--dry-run] [--passphrase]`
- Defrag analysis: `analyze_fragmentation()`, DEFAULT_THRESHOLD = 4, MIN_BLOCKS_FOR_DEFRAG = 16
- Defrag engine: `defrag_file()` — alloc_run → copy blocks (CRC32C stamp) → update_inode → unref old
- CLI: `defrag <image> [--analyze] [--threshold N] [--dry-run] [--volume] [--passphrase]`

### Phase H — Crash-Injection Tests + Partial copy_file_range (Sprint 12.2)

- 5 crash-injection tests: mid-checkpoint recovery, orphan reclamation, incomplete CoW, partial snapshot, failed multi-alloc
- Partial `clone_range_with_omap()`: block-aligned ranges share blocks, unaligned edges do data copy
- FUSE copy_file_range: removed offset-zero/full-length restrictions, all valid ranges supported

### Phase I — CAB Blocks >2TB Support (Sprint 12.3)

- CAB (CIB Address Block): two-level index over CIB blocks, 255 entries per CAB block
- CAB_THRESHOLD = 16: only created when >16 CIB blocks (~10.4GB)
- Superblock fields: cab_start, cab_block_count (at serialization offset 168-183)
- fsck: check_cab validates Fletcher-64 checksums, cib_block_addr correctness, total_free accuracy

### Phase J — Snapshot-to-Live Clones (Sprint 13.0)

- `restore_file_from_snapshot()`: open frozen snapshot omap/volume, clone into live state with block sharing
- `restore_dir_from_snapshot()`: recursive directory restore from snapshot with depth guard (128)
- CLI: `engram-fs restore <image> --snapshot <name> <snap_path> <dest_path> [--passphrase P]`

### Phase K — Snapshot Diff Engine (Sprint 13.1)

- `omap_diff()`: parallel sorted walk of two omap roots, emits Added/Deleted/Modified changes
- `snapshot_diff()`: resolves OID changes to inode-level entries (name, change type, sizes)
- CLI: `engram-fs diff <image> --from <snap_a> --to <snap_b|live> [--passphrase P]`

### Phase L — Allocation Locality (Sprint 13.2)

- `alloc_near()`: prefer chunk containing file's last extent for write extension
- `alloc_metadata()`: prefer first N chunks (metadata zone) for B-tree node allocation
- `alloc_run_near()`: contiguous multi-block allocation with locality hint
- Wired into volume.rs write paths and cow.rs CoW paths

### Phase M — UX Transparency + Catalog Virtualization (Sprint 13.3)

- Auto-snapshot on mount/unmount (configurable via `--no-auto-snapshot`)
- `engram-fs history <image> [<path>]` — list snapshots containing path with sizes
- Snapshot + volume catalogs virtualized through container omap
- ObjectType enum for runtime B-tree node classification
- SUPERBLOCK_VERSION bumped to 8

### Phase N — Safety Critical Hardening (Sprint 13.4)

- Fix 3 `expect()` crash points → proper `Result<>` propagation (B1): inode.rs `replace_block()`, volume.rs truncate paths
- Concurrent mount lock file (C3): `.lock` sidecar with PID, stale detection via `kill(pid, 0)`, auto-release in `destroy()`
- Signal handling (C4): `ctrlc` crate → `fusermount3 -u` → triggers `destroy()` → auto-snapshot + checkpoint + lock release
- 2 tests: lock_file_acquire_and_release, lock_file_stale_recovery

### Phase N.1 — Operational Reliability (Sprint 13.5)

- Snapshot auto-pruning (C2): `--max-auto-snapshots N` flag (default 10), prune oldest auto-/unmount- snapshots on mount
- Persist integrity escalation level (C1): `integrity_level: u8` in superblock, `IntegrityState::new_with_level()`, restores on remount with warning log
- 9 tests: 6 integrity persistence + 3 superblock roundtrip

### Phase N.2 — fsck Repair Mode (Sprint 13.6)

- `fsck --repair` dry-run mode: shows repair plan without modifying disk
- `fsck --repair --yes` apply mode: orphan blocks freed (force_free), refcount mismatches corrected
- Use-after-free detected but NOT auto-repaired (too dangerous — requires manual intervention)
- Post-repair fsck verification pass confirms clean state
- `Allocator::set_refcount()` public API for repair
- 6 tests: clean noop, orphan repair, refcount repair, dry-run plan, multiple issues, display format
- Snapshot catalog virtualized through container omap (new_versioned/with_root_versioned)
- Volume catalog virtualized through container omap
- ObjectType enum for runtime classification of omap objects
- SUPERBLOCK_VERSION bumped to 8

---

## Sprint History

```
Sprint 1   (Hardening):       7.1 → 7.2 → 7.3 → 7.4                         v0.5.0     79 tests
Sprint 2   (Checkpoint v2):   8.1 → 8.2                                      v0.6.0    110 tests
Sprint 3   (Object Map):      9.1                                            v0.7.0    146 tests
Sprint 4   (Snapshots):       9.2 → 9.3 → 9.4                               v0.7.0    178 tests
Sprint 5   (Clones+Scale):    10.1 → 10.2 → 11.1                            v0.7.1    213 tests
Sprint 6   (fsck+Cache):      Sparse cache, metadata-aware fsck              v0.7.2    219 tests
Sprint 7   (POSIX MVP):       12.1 → 12.2 → 12.4 + cleanup + 15.1          v0.7.3    224 tests
Sprint 7.5 (Fletcher-64):     Phase F — metadata checksums                   v0.7.4    226 tests
Sprint 8a  (xattrs):          Phase A — extended attributes                  v0.7.6    239 tests
Sprint 8b  (Integrity):       Phase B — adaptive integrity layer             v0.7.7    254 tests
Sprint 9   (Perf+Scale):      Phase E + 11.3 + 13.2                         v0.9.0    340 tests
Sprint 10  (Compression):     Phase C — transparent compression              v0.10.0   404 tests
Sprint 11  (Multi-Volume):    Phase 14 — container/volume model              v0.11.0   424 tests
Sprint 12  (Encryption):      Phase D1 — per-volume AES-256-XTS             v0.12.0   447 tests
Sprint 12.1(TRIM+Defrag):     Phase G — TRIM + offline defragmentation                 464 tests
Sprint 12.2(Crash+Range):     Phase H — crash-injection + partial clone                475 tests
Sprint 12.3(CAB):             Phase I — CAB blocks >2TB support                        483 tests
Sprint 13.0(Snap Restore):    Phase J — snapshot-to-live clones                        494 tests
Sprint 13.1(Snap Diff):       Phase K — snapshot diff engine                           504 tests
Sprint 13.2(Locality):        Phase L — allocation locality                            511 tests
Sprint 13.3(UX+Catalogs):     Phase M — auto-snapshot + catalog virtualization         517 tests
Sprint 13.4(Safety):          Phase N — fix expect() + lock file + signal handling    521 tests
Sprint 13.5(Reliability):     Phase N.1 — auto-pruning + persist integrity level      530 tests
Sprint 13.6(Repair):          Phase N.2 — fsck --repair mode                          536 tests
```

## Sprint Results Archive

**Sprint 1** — Hardening (7.1 → 7.4) — 79 tests - Metadata CRC32 checksums, transaction pre-allocation, crash recovery hardening, engram-fsck offline verification

**Sprint 2** — Checkpoint v2 (8.1 → 8.2) — v0.6.0, 110 tests - 64-slot ring buffer replacing dual-slot, Object Map with OID→physical B-tree mapping

**Sprint 3** — Object Map (9.1) — v0.7.0, 146 tests - B-tree CRUD with omap support, all virtual trees routed through omap

**Sprint 4** — Snapshots (9.2 → 9.4) — v0.7.0, 178 tests - Snapshot create/delete/list/mount-snap/space — all CLI commands operational. fsck + orphan recovery with snapshot awareness. Stale CoW block leak fix (deferred release in omap.flush, durability barrier)

**Sprint 5** — Clones + Scale (10.1 → 10.2 → 11.1) — v0.7.1, 213 tests - FUSE copy_file_range, recursive directory cloning, reference count B-tree. Clone CLI command, resolve_path_with_omap, ~1,300 LOC added

**Sprint 6** — Metadata-Aware fsck + Sparse Cache — v0.7.2, 219 tests - Sparse refcount cache replaces Vec<u32>, metadata-aware fsck. Double-counting fix + false positive warnings in fsck after snapshots

**Sprint 7** — POSIX MVP + UX Hardening — v0.7.3, 224 tests (221 unit + 3 smoke) - Inode v2, real setattr, symlinks, hard links, info CLI. Legacy refcount.rs removal, 3 smoke integration tests as exit gates

**Sprint 7.5** — Metadata Migration to Fletcher-64 — v0.7.4, 226 tests (223 unit + 3 smoke) - All metadata objects migrated from CRC32 to Fletcher-64 checksums. SUPERBLOCK_VERSION bumped to 3

**Sprint 8a** — Extended Attributes — v0.7.6, 239 tests (235 unit + 4 smoke) - xattr.rs per-inode B-tree, FUSE operations, inode v3 (80-byte header), xattr-aware fsck + snapshots. SUPERBLOCK_VERSION bumped to 4

**Sprint 8b** — Adaptive Integrity Layer — v0.7.7, 254 tests (249 unit + 5 smoke) - Deterministic CRC32C sampling, anomaly escalation, double checksum on root nodes. Scrub CLI, data checksum integration in fsck. SUPERBLOCK_VERSION bumped to 5

**Sprint 9** — Performance + Scalability — v0.9.0, 340 tests (331 unit + 9 smoke) - Chunk-based SpaceHerd (CIB index), multi-threaded FUSE (RwLock), resumable scrub. BlockDevice interior mutability, IntegrityState atomics. SUPERBLOCK_VERSION bumped to 6

**Sprint 10** — Transparent Compression — v0.10.0, 404 tests (395 unit + 9 smoke) - Offline zstd compression, 64KB chunks, block table in xattr, transparent decompression. Decompression on write, two-layer integrity, fsck + scrub Layer 2. SUPERBLOCK_VERSION bumped to 7

**Sprint 11** — Multi-Volume — v0.11.0, 424 tests (414 unit + 10 smoke) - VolumeCatalog B-tree, per-volume omap/inode-tree, cross-volume move, quota enforcement. Per-volume snapshots, volume create/delete/list/rename CLI

**Sprint 12** — Per-Volume Encryption — v0.12.0, 447 tests (436 unit + 11 smoke) - AES-256-XTS at I/O boundary, Argon2id key derivation, keybag format. mkfs --encrypt, mount --passphrase, fsck --passphrase, rekey. VEK take/restore pattern

**Sprint 12.1** — TRIM + Offline Defragmentation — 464 tests (451 unit + 13 smoke) - Batched TRIM via PUNCH_HOLE, graceful degradation. Fragmentation analysis, defrag engine with CoW-safe relocation

**Sprint 12.2** — Crash-Injection + Partial Clone — 475 tests (461 unit + 14 smoke) - 5 crash-injection test scenarios. Partial clone_range_with_omap() with block-aligned sharing

**Sprint 12.3** — CAB Blocks >2TB — 483 tests (468 unit + 15 smoke) - Two-level CIB Address Blocks, CAB_THRESHOLD = 16, fsck check_cab validation

**Sprint 13.0** — Snapshot-to-Live Clones — 494 tests (478 unit + 16 smoke) - restore_file/dir_from_snapshot() with block sharing from frozen snapshot omap

**Sprint 13.1** — Snapshot Diff Engine — 504 tests - omap_diff() parallel sorted walk, snapshot_diff() inode-level resolution, diff CLI

**Sprint 13.2** — Allocation Locality — 511 tests - alloc_near(), alloc_metadata(), alloc_run_near() wired into write/CoW paths

**Sprint 13.3** — UX Transparency + Catalog Virtualization — 517 tests (498 unit + 19 smoke) - Auto-snapshots on mount/unmount, history CLI, snapshot/volume catalog virtualized through container omap, ObjectType enum. SUPERBLOCK_VERSION bumped to 8

**Sprint 13.4** — Safety Critical Hardening — 521 tests (502 unit + 19 smoke) - Fix 3 expect() crash points (replace_block Result<>), concurrent mount lock file (.lock sidecar + PID), SIGTERM/SIGINT signal handler (ctrlc → fusermount3 -u)

**Sprint 13.5** — Operational Reliability — 530 tests (511 unit + 19 smoke) - Snapshot auto-pruning (--max-auto-snapshots, default 10), persist integrity escalation level in superblock (integrity_level: u8, restored on remount)

**Sprint 13.6** — fsck Repair Mode — 536 tests (517 unit + 19 smoke) - fsck --repair (dry-run) + --repair --yes (apply). Orphan block reclamation, refcount mismatch correction. Post-repair verification pass. Allocator::set_refcount() API

---

## Gap Analysis: engram-fs vs APFS Reference

### Legend

- Implemented — Planned (not started) — New in this roadmap — Out of scope

### Core Structures

| APFS Feature | engram-fs | Reference Code | Notes |
|-------------|-----------|---------------|-------|
| Container superblock | superblock | apfsck/super.c | v8 covers essentials |
| Object map (omap) | omap | apfsck/btree.c, object.c | OID→physical complete, checkpoint-aware, container omap |
| B-tree (fixed + variable keys) | btree | apfsck/btree.c | CoW, Fletcher-64 per node, omap-aware |
| Checkpoint descriptor area | checkpoint | apfsck/super.c | 64-slot ring buffer |
| Space herd (spaceman_phys_t) | spaceherd | apfsck/spaceman.c (1,092 L) | Chunk-based CIB allocation |
| Chunk info blocks (CIB) | | apfsck/spaceman.c:220-310 | 170 entries/block, Fletcher-64 |
| CIB address blocks (CAB) | | apfsck/spaceman.c:320-380 | Two-level index, >2TB support |
| Volume superblock | volume | apfsck/super.c | Full multi-volume model |
| Inode records | inode | apfsck/inode.c | v3 format, flags byte, POSIX metadata |
| Directory records | directory | apfsck/dir.c | B-tree backed, omap-aware |
| Extent records | volume | apfsck/extents.c | Overflow chains supported |
| Snapshot metadata | snapshot | apfsck/snapshot.c | Catalog B-tree (virtualized), create/delete/mount/diff/restore |

### Data Features

| APFS Feature | engram-fs | Reference Code | Notes |
|-------------|-----------|---------------|-------|
| Copy-on-Write | cow | linux-apfs-rw/transaction.c | rc-aware, checkpoint-safe, locality hints |
| Cloning (reflink) | clone | linux-apfs-rw/file.c | File + dir, full + partial range, snapshot restore |
| Block refcounting | refcount | apfsck/spaceman.c | Sparse B-tree on disk |
| Metadata checksums | checksum | lib/checksum.c (fletcher64) | Fletcher-64 (Sprint 7.5) |
| Data integrity (adaptive) | integrity | — | CRC32C sampling + escalation (Sprint 8b) |
| Extended attributes (xattrs) | xattr | apfsck/xattr.c, linux-apfs-rw/xattr.c (915 L) | Per-inode B-tree (Sprint 8a) |
| Transparent compression | compress | linux-apfs-rw/compress.c (479 L) | zstd, 64KB chunks (Sprint 10) |
| Per-volume encryption | crypto | apfsck/crypto.c (256 L) | AES-256-XTS + Argon2id keybag (Sprint 12) |
| Per-file encryption | | apfsck/crypto.c | Not planned — per-volume covers use cases |
| Symlinks | inode | linux-apfs-rw/symlink.c | InodeType::Symlink, FUSE operations |
| Hard links | fuse_fs | linux-apfs-rw/namei.c | unlink/rename with link_count awareness |
| TRIM/discard | allocator | — | Batched PUNCH_HOLE (Sprint 12.1) |
| Offline defragmentation | defrag | — | CoW-safe relocation (Sprint 12.1) |
| Allocation locality | allocator | — | alloc_near + alloc_metadata (Sprint 13.2) |

### Tools

| APFS Feature | engram-fs | Reference Code | Notes |
|-------------|-----------|---------------|-------|
| fsck (offline verification + repair) | fsck | apfsck/* (full suite) | Metadata+snapshot+orphan+CAB+keybag aware, --repair mode |
| mkfs (formatting) | main | mkapfs/* | Multi-volume, encryption support |
| Label tool | | apfs-label/ | Container label — low priority |
| Snapshot tool | main | apfs-snap/ | create/list/delete/space/mount-snap/diff/restore |
| Scrub tool | fsck | — | Resumable, two-layer, online retry |
| Defrag tool | main | — | analyze + defrag + dry-run |
| TRIM tool | main | — | Offline + per-checkpoint batched |

---

## Dependency Graph

```
┌─────────────────────────────┐
│  Sprint 7.5                 │
│  Metadata Fletcher-64       │
└──────────────┬──────────────┘
               │
┌──────────────▼──────────────┐
│  Sprint 8                   │
│  xattrs + Adaptive          │
│  Integrity Layer            │
└────┬───────────────┬────────┘
     │               │
┌────▼────┐   ┌──────▼────────┐
│Sprint 9 │   │  Sprint 10    │
│         │   │  Compression  │
└────┬────┘   └──────┬────────┘
     │               │
┌────▼───────────────▼────────┐
│  Sprint 11                  │
│  Multi-Volume               │
└──────────────┬──────────────┘
               │
┌──────────────▼──────────────┐
│  Sprint 12                  │
│  Encryption + TRIM + Defrag │
│  + Crash Tests + CAB        │
└──────────────┬──────────────┘
               │
┌──────────────▼──────────────┐
│  Sprint 13.0-13.3           │
│  Snap Restore + Diff +      │
│  Locality + UX + Catalogs   │
└──────────────┬──────────────┘
               │
┌──────────────▼──────────────┐
│  Sprint 13.4-13.6           │
│  Hardening (safety, reliab, │
│  repair) — DONE             │
└──────────────┬──────────────┘
               │
┌──────────────▼──────────────┐
│  Sprint 14                  │  ← NEXT
│  Send/Receive + Performance │
└──────────────┬──────────────┘
               │
┌──────────────▼──────────────┐
│  Sprint 15                  │
│  Polish + Tooling            │
└──────────────┬──────────────┘
               │
┌──────────────▼──────────────┐
│  Sprint 16 — v1.0.0         │
│  Release Polish             │
└─────────────────────────────┘
```

---

## Upcoming Phase Designs

### Phase O — Send/Receive Stream (Sprint 14.0)

**Builds on omap_diff/snapshot_diff foundation from Sprint 13.1.**

- **Stream serialization**: binary format encoding omap_diff output + file data blocks
- **Stream apply**: receive side creates inodes + writes data blocks into target image
- **CLI**: `engram-fs send <image> --from <snap_a> --to <snap_b> > stream.bin`
- **CLI**: `engram-fs receive <image> < stream.bin`
- **Smoke test**: snap → modify → snap → send → receive on new image → verify data + fsck CLEAN

Scope: ~800 LOC prod, ~8 tests

### Phase P — Performance (Sprint 14.1)

- **Inode LRU cache** in FsState: configurable size (default 1024 entries), eviction on mutation
- **Sequential readahead** in BlockDevice: detect sequential access pattern, prefetch next N blocks

Scope: ~400 LOC prod, ~4 tests

---

## Upcoming Sprint Plans

### Sprint 14 — Send/Receive + Performance ← NEXT

**Depends on**: Sprint 13.6 (hardening complete — done)
**Priority**: user impact × completeness
**Deliverables**:
- Send/receive stream protocol (serialization + apply) — leverages snapshot diff engine
- Inode LRU cache + sequential readahead

**LOC estimated**: +1,200 prod, +500 test
**Exit criteria**: send/receive round-trip verified, LRU cache hit rate measurable, all 536+ tests pass, 0 warnings

### Sprint 15 — Polish + Tooling

**Deliverables**:
- Structured logging (JSON or key=value, replacing eprintln)
- Performance benchmarks (fio integration, ext4/btrfs baselines)
- `engram-fs df` (detailed space breakdown)
- CI regression detection
- B-tree key ordering validation in fsck (B2)
- Remove `#[allow(dead_code)]` on InodeInfo::inode_type (B3)

**LOC estimated**: +500 prod
**Exit criteria**: reproducible benchmarks, structured log output, CI pipeline

### Sprint 16 — Release Polish (v1.0.0)

**Deliverables**:
- Final API surface review + documentation
- Upgrade path from pre-v1.0 images
- Release packaging (deb/rpm/AUR)
- v1.0.0 tag

**Exit criteria**: all features integrated, full test suite green, upgrade path documented

---

## Priority Matrix

| Phase | Name | Priority | Sprint | Depends On | Status |
|-------|------|----------|--------|------------|--------|
| 7.* | Hardening + checksums | HIGH | 1 | — | Sprint 1 |
| 8.* | Checkpoint evolution | HIGH | 2 | — | Sprint 2 |
| 9.* | Object map + snapshots | HIGH | 3-4 | — | Sprints 3-4 |
| 10.* | FUSE cloning | HIGH | 5 | — | Sprint 5 |
| 11.1 | Refcount B-tree | HIGH | 5-6 | — | Sprints 5-6 |
| 12.* | POSIX (symlinks/hardlinks/perms) | MEDIUM | 7 | — | Sprint 7 |
| F | Migration Fletcher-64 | HIGH | 7.5 | — | Sprint 7.5 |
| A | Extended attributes (xattrs) | HIGH | 8a | F (7.5) | Sprint 8a |
| B | Adaptive Integrity Layer | HIGH | 8b | F (7.5) | Sprint 8b |
| E | Chunk-based space herd | HIGH | 9 | — | Sprint 9 |
| 11.3 | Multi-threaded FUSE | HIGH | 9 | — | Sprint 9 |
| 13.2 | Resumable scrub | MEDIUM | 9 | B | Sprint 9 |
| C | Transparent compression | HIGH | 10 | A (xattrs) | Sprint 10 |
| 14.* | Multi-volume | HIGH | 11 | E (spaceherd) | Sprint 11 |
| D1 | Per-volume encryption | HIGH | 12 | 14.* (vols) | Sprint 12 |
| G | TRIM + offline defrag | HIGH | 12.1 | D1 | Sprint 12.1 |
| H | Crash-injection + partial clone | HIGH | 12.2 | G | Sprint 12.2 |
| I | CAB blocks >2TB | MEDIUM | 12.3 | G | Sprint 12.3 |
| J | Snapshot-to-live clones | HIGH | 13.0 | 14.* | Sprint 13.0 |
| K | Snapshot diff engine | HIGH | 13.1 | J | Sprint 13.1 |
| L | Allocation locality | HIGH | 13.2 | K | Sprint 13.2 |
| M | UX + catalog virtualization | HIGH | 13.3 | L | Sprint 13.3 |
| N | Hardening (safety + reliability + repair) | HIGH | 13.4-13.6 | M | Sprints 13.4-13.6 |
| O-P | **Send/Receive + Performance** | **HIGH** | **14** | **N (13.6)** | **← NEXT** |
| — | Polish + tooling | MEDIUM | 15 | O-P | Planned |
| — | Release polish (v1.0.0) | HIGH | 16 | all | Planned |
| D2 | Per-file encryption | LOW | post-16 | D1 | Deferred |

---

## Version Milestones

| Version | Sprint | Headline |
|---------|--------|----------|
| v0.5.0 | 1 (done) | Hardening — checksums, pre-alloc, fsck |
| v0.6.0 | 2 (done) | Checkpoint v2 — 64-slot ring, omap |
| v0.7.0 | 3-4 (done) | Object map + snapshots |
| v0.7.1 | 5 (done) | Clones + refcount B-tree |
| v0.7.2 | 6 (done) | Metadata-aware fsck + sparse cache |
| v0.7.3 | 7 (done) | POSIX MVP — symlinks, hard links, permissions |
| v0.7.4 | 7.5 (done) | Metadata checksums Fletcher-64 |
| v0.7.6 | 8a (done) | Extended attributes (xattrs) |
| v0.7.7 | 8b (done) | Adaptive Integrity Layer (CRC32C + escalation) |
| v0.9.0 | 9 (done) | Chunk allocator + multi-threaded FUSE + scrub |
| v0.10.0 | 10 (done) | Transparent compression (zstd) |
| v0.11.0 | 11 (done) | Multi-volume — container/volume model |
| v0.12.0 | 12 (done) | Per-volume encryption (AES-256-XTS) |
| v0.12.1 | 12.1 (done) | TRIM + offline defragmentation |
| v0.12.2 | 12.2 (done) | Crash-injection tests + partial clone |
| v0.12.3 | 12.3 (done) | CAB blocks >2TB support |
| v0.13.0 | 13.0 (done) | Snapshot-to-live clones |
| v0.13.1 | 13.1 (done) | Snapshot diff engine |
| v0.13.2 | 13.2 (done) | Allocation locality |
| v0.13.3 | 13.3 (done) | Auto-snapshots + catalog virtualization |
| v0.13.4 | 13.4 (done) | Safety hardening — crash fixes, lock file, signal handling |
| v0.13.5 | 13.5 (done) | Operational reliability — auto-pruning, integrity persistence |
| v0.13.6 | 13.6 (done) | fsck --repair mode |
| v0.14.0 | 14 | Send/receive + performance |
| v0.15.0 | 15 | Polish + tooling + benchmarks |
| v1.0.0 | 16 | Release polish — full functionality |

---

## APFS Feature Coverage at v1.0.0 (Sprint 16)

| APFS Core Feature | Coverage |
|-------------------|----------|
| Container/Volume Model | Full |
| Copy-on-Write | Full |
| Snapshots (create/delete/mount/space/restore/diff) | Full |
| Clones (file + dir, full + partial range) | Full |
| Block refcounting (sparse B-tree) | Full |
| Checkpoint crash safety (64-slot ring) | Full |
| Metadata checksums | Fletcher-64 (done, v0.7.4) |
| Data integrity | Adaptive Integrity Layer (done, v0.7.7) — CRC32C + escalation |
| Extended attributes | Full (done, v0.7.6) |
| Space herd (CIB/chunk + CAB) | Full (done, v0.9.0 + v0.12.3) |
| Transparent compression | Simplified (done, v0.10.0) — zstd, no Apple algos |
| Multi-volume | Full (done, v0.11.0) — per-volume snapshots, move, quota |
| Per-volume encryption | Simplified (done, v0.12.0) — no per-file, no HW keybag |
| TRIM/discard | Full (done, v0.12.1) — batched PUNCH_HOLE |
| Offline defragmentation | Full (done, v0.12.1) |
| Crash-injection tests | Full (done, v0.12.2) — 5 scenarios |
| Allocation locality | Full (done, v0.13.2) — file affinity + metadata zone |
| Catalog virtualization | Full (done, v0.13.3) — container omap |
| Auto-snapshots + file history | Full (done, v0.13.3) |
| Send/receive stream | Planned (v0.14.0) — diff engine done, serialization Sprint 14 |
| fsck repair mode | Done (v0.13.6) — orphan reclamation + refcount correction, dry-run + apply modes |
| Per-file encryption | Post-v1.0 |
| Fusion Drive tiering | Out of scope |
| Sealed/signed volumes | Out of scope |

---

## Intentional Divergences from APFS

| Area | APFS | engram-fs | Rationale |
|------|------|-----------|-----------|
| Metadata checksum | fletcher64 | Fletcher-64 | Aligned with APFS (migrated from CRC32 in Sprint 7.5) |
| Data integrity | Per-block checksum (all or nothing) | Adaptive CRC32C sampling + escalation | Zero-overhead baseline, scales on anomaly not complexity |
| Compression | zlib/lzvn/lzfse/lzbitmap | zstd | Better ratio+speed, portable, single algorithm simplicity |
| Compression storage | Resource fork + xattr | Extents + xattr header | No resource fork abstraction needed |
| Encryption scope | Container + volume + file | Volume only (initially) | Deliver useful encryption first, extend later |
| Key derivation | Apple-proprietary + T2 chip | Argon2id | Open standard, memory-hard, no HW dependency |
| Space herd | CIB + CAB two-level | CIB + CAB (CAB at threshold) | CAB only created when >16 CIB blocks (~10.4GB) |
| Catalog consistency | All objects through omap | Snapshot + volume catalogs through container omap; allocator internals physical | Allocator B-trees don't benefit from virtualization |

---

## Not Planned (and Why)

| Item | Reason |
|------|--------|
| Per-file encryption | Per-volume covers real use cases |
| Full unified OID namespace | Allocator internals (refcount B-tree, CIB, CAB) are correctly physical |
| Online fsck | Offline fsck + resumable scrub sufficient |
| Multi-volume FUSE | Matches APFS: each volume = separate mount point |
| Creation timestamp (btime) | Would need inode v4 + SB version bump for marginal POSIX benefit |
| Online defrag | Offline defrag + allocation locality covers fragmentation |
| Kernel driver | FUSE model works; kernel driver is massive scope |

---

## Reference Material Index

| Source | Path | Used For |
|--------|------|----------|
| APFS Spec (Metz) | 2Apple File System (APFS).asciidoc | On-disk structures, flags, keybag format |
| apfsprogs (Fernandez) | 2apfsprogs-master/ | fsck verification logic, spaceherd CIB/CAB, crypto |
| linux-apfs-rw (Fernandez) | 2linux-apfs-rw-master/ | FUSE xattr ops, compression reader, extents |
| engram-fs CONTRACT | engram-fs/CONTRACT.md | Invariants constraining all designs |
| engram-fs DESIGN | engram-fs/DESIGN.md | Architecture principles |

---

Each sprint produces a usable, testable, deployable state. No sprint depends on a later sprint. New features must not regress existing functionality (baseline: 536+ tests).
