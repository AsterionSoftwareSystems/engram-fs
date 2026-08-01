# Next Session Handover — Sprint 13.1 (Snapshot Diff Engine)

## Current State

- **Sprint 13.0 COMPLETE**: Snapshot-to-Live Clones
- **494 tests** (478 unit + 16 smoke), **0 failures**, **0 warnings**
- `SUPERBLOCK_VERSION = 7` (unchanged)
- `cargo build` → 0 warnings
- `cargo test` → all 494 pass

## What Was Just Completed (Sprint 13.0)

Snapshot restore — the ability to cheaply restore a file or directory from any
snapshot into the live volume. Data blocks are shared via refcount (no copy).

### Files changed in Sprint 13.0:
| File | What |
|------|------|
| `src/clone.rs` | `restore_file_from_snapshot()`, `restore_dir_from_snapshot()`, `restore_dir_recursive()`, `SnapshotPathNotFound` error |
| `src/clone_test.rs` | 10 new unit tests + `setup_snap_restore()` / `flush_snap_state()` helpers |
| `src/main.rs` | `engram-fs restore` CLI command + `run_restore()` + usage line |
| `tests/smoke.rs` | `smoke_p_snapshot_restore` (7-part integration test) |

## Approved Plan for Remaining Sprint 13 Work

The full plan is in `/home/neindev8/.claude/plans/parsed-strolling-journal.md`.

Sprint 13 closes 5 APFS architectural gaps. Sprint 13.0 (Gap 2: snapshot clones)
is done. The remaining 3 sub-sprints:

### Sprint 13.1 — Snapshot Diff Engine (Gap 4 foundation)
**Goal**: Compute what changed between two snapshots (or snapshot vs live).

**B1 — `omap_diff()` in `src/omap.rs`**
- Parallel sorted walk of two frozen omap B-trees
- Emit `Added(oid)`, `Deleted(oid)`, `Modified(oid, old_phys, new_phys)`
- Reuse: `ObjectMap::for_each()` pattern for sorted B-tree walk
- Tests: identical omaps, added nodes, deleted nodes, modified nodes (~4 tests)

**B2 — `snapshot_diff()` in `src/snapshot.rs`**
- Higher-level wrapper: takes two snapshot names, calls `omap_diff()`, resolves
  OID changes to inode-level meaning (name, size, change type)
- New struct: `SnapshotDiffEntry { inode_id, name, change, old_size, new_size }`
- Tests: diff between two snapshots, diff snapshot vs live, no changes (~3 tests)

**B3 — CLI + smoke test**
- `engram-fs diff <image> --from <snap_a> --to <snap_b|live> [--passphrase P]`
- `smoke_q_snapshot_diff`: snap1 → modify → snap2 → diff → verify changes → fsck CLEAN
- Estimated: ~800 LOC (550 prod + 250 test), ~8 new tests

### Sprint 13.2 — Allocation Locality (Gap 3)
**Goal**: File affinity + metadata zone preference.

**B1 — `alloc_near()` in `src/allocator.rs`**
- When extending a file, prefer the chunk containing the file's last extent
- Fallback to `alloc()` (best-chunk greedy) if preferred chunk is full

**B2 — `alloc_metadata()` in `src/allocator.rs`**
- Prefer first N chunks (metadata zone) for B-tree node allocation
- `METADATA_ZONE_CHUNKS = 4` (~512MB)

**B3 — Wire into write paths** (`src/volume.rs`, `src/cow.rs`)
**B4 — `smoke_r_allocation_locality`**
- Estimated: ~500 LOC, ~7 new tests

### Sprint 13.3 — UX Transparency + Catalog Virtualization (Gaps 1 & 5)
- Auto-snapshot on mount/unmount
- `engram-fs history` CLI command
- Snapshot catalog through omap (transactional consistency)
- Volume catalog through omap
- `ObjectType` enum for tooling
- Estimated: ~800 LOC, ~8 new tests

## Critical Knowledge for Next Session

### How to run tests safely
```bash
cargo build          # Must be 0 warnings
cargo test           # Must be 494+ tests, 0 failures
```

### Key architecture patterns to know
1. **BlockDevice uses interior mutability**: `read_block(&self)`, `write_block(&self)`.
   All downstream functions take `dev: &BlockDevice` (not `&mut`).

2. **`_with_omap` variants**: Every volume/directory/btree operation has a
   `_with_omap` variant for CoW semantics. Always use these.

3. **Snapshot pattern**: `snapshot_open(record)` returns frozen `(ObjectMap, Volume)`.
   Read-only views. All writes go through live omap/volume.

4. **fsck symmetry**: Every block category in `ref_all_blocks()` must also be
   counted in `computed_refs`. Missing categories → false bitmap errors.

5. **Superblock fields for fsck tests**: Always set `sb.snapshot_catalog_root`,
   `sb.refcount_tree_root`, `sb.omap_root`, `sb.volume_root`, `sb.next_oid`,
   `sb.next_inode_id` before running fsck.

6. **CAB load**: Every read-write `Allocator::load()` must be followed by
   `load_cab()` when `sb.cab_start != 0`.

### File map (most relevant for Sprint 13.1)
- `src/omap.rs` — ObjectMap: `for_each()` for sorted B-tree walk, `with_root()` for frozen omaps
- `src/snapshot.rs` — `snapshot_open()`, `snapshot_create()`, `SnapshotRecord`, `SnapshotCatalog`
- `src/clone.rs` — `restore_file_from_snapshot()`, `restore_dir_from_snapshot()` (Sprint 13.0)
- `src/volume.rs` — `Volume::open_versioned()`, `resolve_path_with_omap()`
- `src/allocator.rs` — `Allocator::load()`, `alloc()`, `ref_block()`, `unref_block()`
- `src/main.rs` — CLI dispatch, `open_image_with_passphrase()`, `run_restore()`
- `src/fuse_fs.rs` — FUSE layer, `load_volume()`, `mkfs()`, mount functions
- `src/fsck.rs` — Offline verification, `check_cab()`, `check_cib()`
- `tests/smoke.rs` — Integration tests (smoke_a through smoke_p)

### Test naming convention
- Unit tests: `src/{module}_test.rs`, included via `#[cfg(test)] #[path = "{module}_test.rs"] mod tests;`
- Smoke tests: `tests/smoke.rs`, named `smoke_{letter}_{description}`
- Next smoke test letter: **q** (`smoke_q_snapshot_diff`)

### What NOT to change
- `SUPERBLOCK_VERSION` — remains 7 across all Sprint 13 sub-sprints
- On-disk format — no changes planned
- Existing test expectations — all 494 tests must continue passing

## Verification Checklist (run before committing)
1. `cargo build` → 0 warnings
2. `cargo test` → 494+ tests, 0 failures
3. New feature-specific test passes
4. fsck CLEAN in smoke test
