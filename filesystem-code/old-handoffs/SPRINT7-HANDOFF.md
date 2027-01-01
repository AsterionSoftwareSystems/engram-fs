# ENGRAM-fs Sprint 7 — Handoff Document
## POSIX MVP + UX Hardening
### Generated: 2026-02-09

---

## Pre-Sprint State (post Sprint 6)

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.7.2                         |
| Tests               | 219 passing, 0 failing         |
| Warnings            | 0                              |
| Modules             | 18 public modules              |
| fsck                | CLEAN on all images            |

### Sprints completados

| Sprint | Scope                                             | Tests al cierre |
|--------|---------------------------------------------------|-----------------|
| 1      | Hardening (CRC, pre-alloc, crash recovery, fsck)  | 79  |
| 2      | Checkpoint v2 (64-slot ring, rollback)             | 110 |
| 3      | Object Map (omap-aware B-tree, FUSE, fsck)         | 146 |
| 4      | Snapshots (create/delete/mount/space/fsck)          | 177 |
| 4+     | Stale CoW fix + fsck UX rewrite                    | 178 |
| 5      | Clones + Scale (reflink, copy_file_range, rc B-tree)| 213 |
| 6      | fsck Metadata Awareness + Sparse Cache              | 219 |

---

## Sprint 7 Scope

From ROADMAP.md — ENGRAM-fs lacked basic POSIX semantics: `setattr` silently ignored mode/uid/gid, symlinks and hard links returned ENOSYS, `unlink` never checked `link_count`, and legacy `refcount.rs` was dead code. This sprint makes the FS usable for real workflows (tar, rsync, git, cp -a).

**On-disk format break**: Inode fixed header grew from 60 to 72 bytes (added mode/uid/gid). SUPERBLOCK_VERSION bumped from 1 to 2. No migration — no production users.

**Six deliverables:**

---

## Block 1 — setattr real (mode/uid/gid)

### Problem
`setattr` silently ignored mode/uid/gid. The inode had no fields for POSIX ownership. `inode_to_attr()` returned hardcoded values (`0o644`, `getuid()`).

### Solution
- Added `mode: u32`, `uid: u32`, `gid: u32` fields to `Inode` struct
- New constructors: `new_file_with(id, mode, uid, gid)`, `new_directory_with(id, mode, uid, gid)`
- `to_bytes_inner()` / `from_bytes_ext()`: fixed header 60 to 72 bytes. Layout: mode(u32 @56), uid(u32 @60), gid(u32 @64), num_extents moved to @68
- `SUPERBLOCK_VERSION` bumped to 2 (public const)
- `inode_to_attr()`: uses `inode.mode`, `inode.uid`, `inode.gid`
- `setattr()`: handles mode/uid/gid params, persists to inode
- `create()` / `mkdir()`: pass mode/uid/gid from FUSE request

### Files changed
- `src/inode.rs`, `src/superblock.rs`, `src/fuse_fs.rs`, `src/clone.rs`

### Tests added (+3)
- `inode_v2_roundtrip_mode_uid_gid`, `inode_v2_directory_mode_uid_gid`, `inode_v2_default_permissions`

---

## Block 2 — Symlinks

### Problem
`symlink()` and `readlink()` returned ENOSYS. No `InodeType::Symlink` existed.

### Solution
- Added `InodeType::Symlink = 3` with `is_symlink()`, `new_symlink(id, uid, gid)` (mode=0o777)
- Symlinks store target as file data (reuses `write_at`/`read_at`)
- FUSE `symlink()`: create Symlink inode, write target, add dir entry
- FUSE `readlink()`: read data from symlink inode
- All type guards changed from `!is_file()` to `is_dir()` (allows both File and Symlink through read/write/truncate)
- Updated 12 exhaustive match arms across: checkpoint.rs (4), volume.rs (2), clone.rs (2), fuse_fs.rs (2), fsck.rs (2), snapshot.rs (2), main.rs (1)

### Files changed
- `src/inode.rs`, `src/fuse_fs.rs`, `src/volume.rs`, `src/clone.rs`, `src/fsck.rs`, `src/snapshot.rs`, `src/checkpoint.rs`, `src/main.rs`

### Tests added (+3)
- `symlink_create_and_readlink`, `symlink_survives_snapshot`, `symlink_clone_dir_roundtrip`

---

## Block 3 — Hard links

### Problem
`link()` returned ENOSYS. `unlink()` always deleted the inode regardless of `link_count`. `rename()` target-exists path also ignored `link_count`.

### Solution
- FUSE `link()`: read inode, reject dirs (EPERM), increment `link_count`, add dir entry. Rollback on failure.
- FUSE `unlink()` fix: decrement `link_count`. If 0: release data blocks + delete inode. If >0: just persist decremented count.
- FUSE `rename()` fix: cross-directory target-exists case now respects `link_count` (same logic as unlink).

### Files changed
- `src/fuse_fs.rs`

### Tests added (+4)
- `hardlink_two_names_same_inode`, `unlink_one_keeps_other`, `nlink_persists_after_checkpoint`, `hardlink_with_snapshot_fsck_clean`

---

## Block 4 — Remove legacy refcount.rs

### Problem
`refcount.rs` (flat refcount table) was dead code since Sprint 5 introduced the refcount B-tree. Only `RefcountError` and `refcount_blocks_needed` were still imported.

### Solution
- Moved `RefcountError` enum + impls and `refcount_blocks_needed()` to `src/allocator.rs`
- Changed `fuse_fs.rs` import path
- Removed `pub mod refcount;` from `lib.rs`
- Deleted `src/refcount.rs` and `src/refcount_test.rs`

### Files changed
- `src/allocator.rs`, `src/fuse_fs.rs`, `src/lib.rs`
- DELETED: `src/refcount.rs`, `src/refcount_test.rs`

### Tests: net -8 (removed legacy refcount tests, no new tests needed)

---

## Block 5 — CLI `engram-fs info <image>`

### Problem
No way to inspect image metadata without mounting or running fsck.

### Solution
- `engram-fs info <image>` prints superblock (version, block count, total size, checkpoint seq), allocator (bitmap, used/free/shared blocks, refcount tree), volume (root, next inode), omap (root, next OID), snapshots (catalog root, count, names).
- `fmt_addr()` helper: displays `BLOCK_ADDR_INVALID` as `(none)`.

### Files changed
- `src/main.rs`

---

## Block 6 — Smoke tests (exit gates)

Three integration smoke tests in `tests/smoke.rs`:

| Test | Flow | Gate |
|------|------|------|
| `smoke_a_chmod_chown_snapshot_fsck` | mkfs, create file, chmod/chown, snapshot, fsck | CLEAN |
| `smoke_b_symlink_snapshot_fsck` | mkfs, create symlink, readlink, snapshot, fsck | CLEAN |
| `smoke_c_hardlink_unlink_read_fsck` | mkfs, create file, hardlink, unlink original, read via link, fsck | CLEAN |

### Files created
- `tests/smoke.rs`

---

## Final Status

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.7.3                         |
| Unit tests          | 221 passing                    |
| Smoke tests         | 3 passing                      |
| Total tests         | 224                            |
| Warnings            | 0                              |
| Build               | clean                          |
| Smoke gates         | all 3 CLEAN                    |

### Test delta from Sprint 6
- +3 (inode v2 format)
- +3 (symlinks)
- +4 (hard links)
- -8 (removed legacy refcount tests)
- +3 (smoke tests)
- **Net: +5 tests** (219 to 224)

### POSIX compliance gained
- `setattr` mode/uid/gid: real
- `symlink` / `readlink`: real
- `link`: real
- `unlink` / `rename`: link_count-aware
- chmod/chown persists across checkpoint/snapshot/fsck
