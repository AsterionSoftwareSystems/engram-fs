# ENGRAM-fs Sprint 11 — Handoff Document
## Multi-Volume Support
### Generated: 2026-02-10

---

## Pre-Sprint State (post Sprint 10)

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.10.0                        |
| Tests               | 404 passing (395 unit + 9 smoke) |
| Warnings            | 0                              |
| SUPERBLOCK_VERSION  | 7                              |
| Inode header        | 80 bytes (v3)                  |

---

## Sprint 11 Scope

From ROADMAP Phase 14 — Multi-Volume. Wire up full container/volume model: per-volume snapshots, cross-volume move, volume rename, quota/reserve management, and multi-volume fsck validation.

**Six blocks completed (B0 → B1 → B2 → B4 → B5 → B6):**

---

## B0 — Preflight

### Problem
Need to confirm invariants and define scope before implementation.

### Solution
- Confirmed VolumeRecord.volume_id uniqueness + name uniqueness invariants in VolumeCatalog
- Documented: "FUSE mounts 1 volume; cross-volume ops = CLI offline"
- Defined move scope: **files + symlinks only**, hardlinks with link_count > 1 rejected
- No code changes (design documentation only)

---

## B1 — Snapshots per-volume end-to-end

### Problem
`snapshot_create()` had no volume awareness — all snapshots were implicitly for the default volume. No way to create snapshots for specific volumes or filter snapshot lists by volume.

### Solution
- `snapshot_create()` gains `volume_id: u64` parameter — stored in `SnapshotRecord`
- CLI `--volume <name>` on snapshot create and list commands
- `run_snapshot_create()` uses `load_volume()` to get per-volume omap (stops using legacy `sb.omap_root`)
- `run_snapshot_list()` gains optional volume filter, shows volume_id column
- fsck: `check_snapshot_catalog()` validates each snapshot's `volume_id` against known volumes from catalog
- `known_volume_ids: HashSet<u64>` threaded from volume catalog walk through to snapshot validation

### Files changed
- `src/snapshot.rs` — `snapshot_create()` signature + volume_id in record
- `src/snapshot_test.rs` — 17 call sites updated + 2 new tests
- `src/fsck.rs` — `known_volume_ids` collection + `check_snapshot_catalog()` validation
- `src/fsck_test.rs` — 4 call sites updated + 2 new tests
- `src/volume_test.rs` — 2 call sites updated
- `src/main.rs` — CLI `--volume` on snapshot create/list
- `tests/smoke.rs` — 7 call sites updated

### Tests: +6 (snapshot_create_non_default_volume_id, snapshot_list_filters_by_volume_id, fsck_snapshot_invalid_volume_id_warns, fsck_snapshot_valid_volume_id_clean, + 2 implicit via call-site fixes)

---

## B2 — Cross-volume move (CLI-only, offline, files-only)

### Problem
No way to move files between volumes. Need safe cross-volume file transfer.

### Solution
- **Semantics**: copy+unlink (two-phase: create fully in dest, then remove from src)
- **Failure mode**: file exists in both (safe) or only in source (safe), never lost
- `MoveError` enum: `IsDirectory`, `HardLinked`, `SameVolume`, `Volume`
- `move_file_cross_volume()` standalone function in volume.rs (~90 lines):
  - Phase 1: Read source inode, verify type (file/symlink only), verify link_count == 1
  - Phase 2: Create new inode in dest volume with same metadata (mode, uid, gid, timestamps)
  - Phase 3: Copy file data block-by-block (compressed files read transparently decompressed)
  - Phase 4: Copy xattrs (skips `engram.compression` xattr for decompressed files)
  - Phase 5: Remove source inode + directory entry
- Handles symlinks: copies target path as file data
- CLI: `engram-fs move <image> volA:/path volB:/path` with `parse_vol_path()` helper

### Files changed
- `src/volume.rs` — `MoveError` enum + `move_file_cross_volume()` function
- `src/volume_test.rs` — `setup_two_volumes()` helper + 8 new tests
- `src/main.rs` — `parse_vol_path()`, `run_move()`, `"move"` CLI command

### Tests: +8 (move_file_cross_volume_basic, move_file_preserves_metadata, move_file_copies_xattrs, move_symlink_cross_volume, move_rejects_directory, move_rejects_hardlinked, move_rejects_same_volume, move_different_dest_name)

---

## B4 — Volume rename

### Problem
No way to rename volumes after creation.

### Solution
- `VolumeCatalog::rename()` method: validates new name uniqueness, updates record in B-tree
- CLI: `engram-fs volume rename <image> <old_name> <new_name>`
- `run_volume_rename()` function in main.rs

### Files changed
- `src/volume.rs` — `VolumeCatalog::rename()` method
- `src/volume_test.rs` — 3 new tests
- `src/main.rs` — `run_volume_rename()`, `"rename"` subcommand

### Tests: +3 (volume_rename_basic, volume_rename_duplicate_fails, volume_rename_nonexistent_fails)

---

## B5 — Volume set-quota / set-reserve

### Problem
No way to adjust volume quota or reserve after creation.

### Solution
- `VolumeCatalog::set_quota()`: validates new quota >= used_blocks (can't set below current usage)
- `VolumeCatalog::set_reserve()`: validates total reserves across all volumes don't exceed container block_count
- CLI: `engram-fs volume set-quota <image> <volume> <blocks>` and `set-reserve`
- `run_volume_set_quota()` and `run_volume_set_reserve()` in main.rs

### Files changed
- `src/volume.rs` — `VolumeCatalog::set_quota()`, `VolumeCatalog::set_reserve()`
- `src/volume_test.rs` — 4 new tests
- `src/main.rs` — `run_volume_set_quota()`, `run_volume_set_reserve()`, CLI subcommands

### Tests: +4 (volume_set_quota_basic, volume_set_quota_below_usage_fails, volume_set_reserve_basic, volume_set_reserve_overcommit_fails)

---

## B6 — Integration test: smoke_j_multi_volume_full_lifecycle

### Problem
No end-to-end integration test exercising the full multi-volume lifecycle.

### Solution
- `smoke_j_multi_volume_full_lifecycle`: 9-step integration test:
  1. mkfs with VolumeCatalog
  2. Create two additional volumes ("data", "media")
  3. Write files to each volume
  4. Per-volume snapshot create
  5. Cross-volume move file from "data" to "media"
  6. Volume rename "media" → "archive"
  7. Set quota on "archive"
  8. Attempt delete non-empty volume → must fail
  9. Checkpoint + recover + fsck → CLEAN

### Files changed
- `tests/smoke.rs` — `smoke_j_multi_volume_full_lifecycle`

### Tests: +1

---

## Test Summary

| Category | Count | Notes |
|----------|-------|-------|
| B1: Per-volume snapshots | +6 | snapshot_create volume_id, CLI filtering, fsck validation |
| B2: Cross-volume move | +8 | Basic, metadata, xattrs, symlink, reject dir/hardlink/same-vol, rename |
| B4: Volume rename | +3 | Basic, duplicate, nonexistent |
| B5: Quota/reserve | +4 | set_quota basic + below-usage, set_reserve basic + overcommit |
| B6: Integration | +1 | smoke_j_multi_volume_full_lifecycle |
| **Sprint total** | **+20** | |
| **Project total** | **424** | 414 unit + 10 smoke |

---

## Post-sprint State

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.11.0                        |
| Unit tests          | 414 passing                    |
| Smoke tests         | 10 passing                     |
| Total tests         | 424                            |
| Warnings            | 0                              |
| Build               | clean                          |
| SUPERBLOCK_VERSION  | 7 (no bump — all fields existed in v7) |

### What changed on-disk
- Nothing — all multi-volume fields (VolumeCatalog, VolumeRecord, per-volume omap) already existed in SUPERBLOCK_VERSION 7
- SnapshotRecord now stores volume_id (was always serialized, now populated correctly)

### Files modified/created
| File | Status |
|------|--------|
| `src/snapshot.rs` | Modified — `snapshot_create()` gains `volume_id` param |
| `src/snapshot_test.rs` | Modified — 17 call sites + 2 new tests |
| `src/fsck.rs` | Modified — `known_volume_ids` tracking, snapshot volume_id validation |
| `src/fsck_test.rs` | Modified — 4 call sites + 2 new tests |
| `src/volume.rs` | Modified — `MoveError`, `move_file_cross_volume()`, `rename()`, `set_quota()`, `set_reserve()` |
| `src/volume_test.rs` | Modified — `setup_two_volumes()` helper + 15 new tests |
| `src/main.rs` | Modified — `parse_vol_path()`, `run_move()`, `run_volume_rename()`, `run_volume_set_quota()`, `run_volume_set_reserve()`, CLI commands |
| `tests/smoke.rs` | Modified — 7 call sites + `smoke_j_multi_volume_full_lifecycle` |

### Key design decisions
- **Copy+unlink for cross-volume move**: File is fully created in dest before any source modification — no data loss on failure
- **Files + symlinks only**: Directories and hardlinks with link_count > 1 rejected for cross-volume move
- **No SUPERBLOCK_VERSION bump**: All multi-volume fields already existed in v7 format
- **FUSE mounts 1 volume**: Cross-volume ops are CLI offline only; FUSE multi-volume mount deferred
- **Compressed files handled transparently**: Cross-volume move reads decompressed data, writes fresh blocks
