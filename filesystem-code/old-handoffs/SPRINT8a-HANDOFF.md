# ENGRAM-fs Sprint 8a — Handoff Document
## Extended Attributes (xattrs)
### Generated: 2026-02-09

---

## Pre-Sprint State (post Sprint 7.5)

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.7.4                         |
| Tests               | 226 passing (223 unit + 3 smoke) |
| Warnings            | 0                              |
| Modules             | 17 public modules              |
| SUPERBLOCK_VERSION  | 3                              |
| Inode header        | 72 bytes (v2)                  |

---

## Sprint 8a Scope

From ROADMAP.md — extended attributes are the last missing POSIX primitive. Needed for SELinux labels, ACLs, user metadata, and as a prerequisite for transparent compression (Sprint 10, which stores compression metadata as xattr `engram.compression`).

**Architecture decision**: Per-inode xattr B-tree (mirroring the existing directory B-tree pattern), NOT a single volume catalog with composite keys.

**On-disk format break**: Inode header grows from 72 to 80 bytes. SUPERBLOCK_VERSION bumped from 3 to 4. No migration — no production users.

**Seven deliverables:**

---

## Block 1 — Inode v3 format: `xattr_tree_root` field

### Problem
No inode field to point to per-inode xattr storage.

### Solution
- Added `pub xattr_tree_root: BlockAddress` field to Inode struct (0 = no xattrs)
- Fixed header grows from 72 to 80 bytes: `xattr_tree_root: u64` at offset @72
- `num_extents` stays at @68 (preserves overflow flag logic)
- Extents data shifts from @72 to @80
- All constructors (`new_file_with`, `new_directory_with`, `new_symlink`) default to 0
- Updated `to_bytes_inner()` and `from_bytes_ext()` for 80-byte header
- `SUPERBLOCK_VERSION`: 3 → 4

### On-disk layout v3 (inode)
```
@0   id:                u64
@8   type:              u8
@9   _pad:              3 bytes
@12  link_count:        u32
@16  size:              u64
@24  created:           u64
@32  modified:          u64
@40  changed:           u64
@48  accessed:          u64
@56  mode:              u32
@60  uid:               u32
@64  gid:               u32
@68  num_extents:       u32
@72  xattr_tree_root:   u64   ← NEW
@80  extents/overflow   ...    ← was @72
```

### Files changed
- `src/inode.rs`, `src/superblock.rs`

---

## Block 2 — New module: `src/xattr.rs`

### Problem
No xattr storage abstraction.

### Solution
- `XattrStore` struct wrapping `BTree` (mirrors `Directory` pattern from `directory.rs`)
- `new()`, `with_root()`, `root()` constructors
- Core ops: `get`, `set`, `list`, `remove` — all with `_with_omap` variants (8 methods)
- `set()` supports POSIX flags: `XATTR_CREATE` (1), `XATTR_REPLACE` (2), 0 (upsert)
- Name validation: non-empty, no NUL, max 255 bytes
- Value validation: max 65536 bytes
- Error type: `XattrError` with `AlreadyExists`, `NotFound`, `InvalidName`, `ValueTooLarge`, `BTree` variants

### Files changed
- `src/xattr.rs` (NEW), `src/lib.rs` (added `pub mod xattr`)

---

## Block 3 — Volume xattr operations

### Problem
No volume-level API for xattr CRUD.

### Solution
- `load_xattrs(inode)` → `XattrStore` (mirrors `load_dir`)
- `save_xattrs(dev, alloc, inode, xattrs)` + `save_xattrs_with_omap()` (mirrors `save_dir`)
- 8 public methods: `get_xattr`, `set_xattr`, `list_xattrs`, `remove_xattr` + `_with_omap` variants
- Added `VolumeError::Xattr(XattrError)` variant + Display arm + `From<XattrError>`

### Files changed
- `src/volume.rs`

---

## Block 4 — FUSE xattr operations

### Problem
Default FUSE xattr methods return ENOSYS.

### Solution
- `getxattr`: size=0 returns size, size>0 returns data or ERANGE. Not found → ENODATA.
- `setxattr`: validates flags, calls `set_xattr_with_omap`, optional checkpoint.
- `listxattr`: size=0 returns total buffer size, size>0 returns NUL-separated list or ERANGE.
- `removexattr`: calls `remove_xattr_with_omap`, not found → ENODATA, optional checkpoint.
- Added `VolumeError::Xattr` arm to `vol_err_to_errno`: NotFound → ENODATA, AlreadyExists → EEXIST, InvalidName → EINVAL, ValueTooLarge → E2BIG.

### Files changed
- `src/fuse_fs.rs`

---

## Block 5 — fsck xattr verification

### Problem
fsck didn't know about xattr B-tree nodes; would report false refcount mismatches.

### Solution
- Added `verify_xattrs()` function (mirrors `verify_directory()`):
  - If `inode.xattr_tree_root != 0`: walk xattr B-tree, collect node addresses, count in `computed_refs`
  - Called from `verify_inode_entry()` for ALL inode types (files, dirs, symlinks)
- Added snapshot xattr verification in `check_snapshot_catalog()`:
  - Collects `snap_xattr_roots` during snapshot inode walk
  - Walks each snapshot xattr B-tree via omap, counts nodes in `computed_refs`

### Critical lesson
The fsck symmetry principle extends to snapshots: every block category that `ref_all_blocks()` refs must also be counted in BOTH the live-tree `verify_*` functions AND the snapshot catalog verification in fsck. Missing the snapshot side caused a refcount mismatch (on-disk rc=2, computed rc=1) that was caught by the smoke_d test.

### Files changed
- `src/fsck.rs`

---

## Block 6 — Snapshot xattr support

### Problem
Snapshot `ref_all_blocks` and `collect_all_referenced_blocks` didn't ref xattr tree nodes.

### Solution
- Both functions now collect `xattr_roots` during the inode walk callback (for all inode types)
- Walk each xattr B-tree via omap, ref/collect all node addresses
- Same pattern as existing directory tree walking

### Files changed
- `src/snapshot.rs`

---

## Block 7 — Tests

### New tests (+13)

**`src/xattr_test.rs`** (10 tests):
1. `xattr_set_and_get` — basic CRUD
2. `xattr_overwrite_existing` — upsert behavior
3. `xattr_create_flag_rejects_existing` — XATTR_CREATE semantics
4. `xattr_replace_flag_rejects_missing` — XATTR_REPLACE semantics
5. `xattr_remove_basic` — remove + verify gone
6. `xattr_remove_nonexistent_fails` — NotFound error
7. `xattr_list_multiple` — multiple attrs sorted
8. `xattr_list_empty` — empty store returns empty list
9. `xattr_name_validation` — empty, NUL, too long, max valid
10. `xattr_value_size_limit` — rejects values > 65536 bytes

**`src/inode_test.rs`** (2 tests):
11. `inode_v3_xattr_tree_root_default` — all constructors default to 0
12. `inode_v3_xattr_tree_root_roundtrip` — serialization preserves value

**`tests/smoke.rs`** (1 test):
13. `smoke_d_xattr_snapshot_fsck` — set xattrs on file+dir, snapshot, modify after snapshot, fsck CLEAN

### Files changed
- `src/xattr_test.rs` (NEW), `src/inode_test.rs`, `tests/smoke.rs`

---

## Final Status

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.7.6                         |
| Unit tests          | 235 passing                    |
| Smoke tests         | 4 passing                      |
| Total tests         | 239                            |
| Warnings            | 0                              |
| Build               | clean                          |
| Smoke gates         | all 4 CLEAN                    |
| SUPERBLOCK_VERSION  | 4                              |
| Inode header        | 80 bytes (v3)                  |

### Test delta from Sprint 7.5
- +10 (xattr tests)
- +2 (inode v3 tests)
- +1 (smoke_d)
- **Net: +13 tests** (226 to 239)

### What changed on-disk
- Inode header: 72 → 80 bytes (new `xattr_tree_root: u64` at offset @72)
- Extents data: shifted from offset @72 to @80
- SUPERBLOCK_VERSION: 3 → 4

### Files modified/created (11 total, 2 new)
| File | Status |
|------|--------|
| `src/inode.rs` | Modified — v3 format, xattr_tree_root field |
| `src/superblock.rs` | Modified — VERSION 3 → 4 |
| `src/xattr.rs` | **NEW** — XattrStore module (~230 LOC) |
| `src/xattr_test.rs` | **NEW** — 10 xattr tests (~140 LOC) |
| `src/lib.rs` | Modified — added `pub mod xattr` |
| `src/volume.rs` | Modified — xattr ops (load/save + 8 methods) |
| `src/fuse_fs.rs` | Modified — 4 FUSE xattr methods |
| `src/fsck.rs` | Modified — verify_xattrs + snapshot xattr verification |
| `src/snapshot.rs` | Modified — ref_all_blocks + collect for xattr trees |
| `src/inode_test.rs` | Modified — 2 new v3 tests |
| `tests/smoke.rs` | Modified — smoke_d xattr test |
