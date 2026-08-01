# Sprint 13.0 — Snapshot-to-Live Clones — COMPLETE

## Summary
Restore files and directories from any snapshot into the live volume with zero
data copying — data blocks are shared via refcount increment (same CoW mechanism
as live clones). CLI command `engram-fs restore` for offline use.

## What Changed

### New: Snapshot Restore API (`src/clone.rs`)

- **`restore_file_from_snapshot()`**: Opens frozen snapshot omap/volume, resolves
  path in snapshot tree, creates new inode in live volume, shares all data blocks
  via `cow::clone_block()` (refcount increment), copies extent list + ownership.
- **`restore_dir_from_snapshot()`**: Same as file restore but recursive. Restores
  entire directory tree from a snapshot. Files share blocks, subdirectories are
  recursed with depth guard (MAX_CLONE_DEPTH = 128).
- **`restore_dir_recursive()`**: Internal recursive helper. Lists snapshot dir
  entries, dispatches File/Symlink to block-sharing clone, Directory to recursion.
- **`CloneError::SnapshotPathNotFound`**: New error variant for when the requested
  path doesn't exist in the snapshot's frozen tree.

### Function Signatures

```rust
pub fn restore_file_from_snapshot(
    dev: &BlockDevice, alloc: &mut Allocator,
    live_vol: &mut Volume, live_omap: &mut ObjectMap,
    snap_record: &SnapshotRecord,
    snap_path: &str, dest_parent: InodeId, dest_name: &str,
) -> Result<Inode, CloneError>

pub fn restore_dir_from_snapshot(
    dev: &BlockDevice, alloc: &mut Allocator,
    live_vol: &mut Volume, live_omap: &mut ObjectMap,
    snap_record: &SnapshotRecord,
    snap_path: &str, dest_parent: InodeId, dest_name: &str,
) -> Result<Inode, CloneError>
```

### CLI Integration (`src/main.rs`)

```
engram-fs restore <image> --snapshot <name> <snap_path> <dest_path> [--passphrase P]
```

- Auto-detects file vs directory in snapshot and calls appropriate restore function.
- Parses dest_path into (parent_path, name), resolves parent in live volume.
- Flushes omap + allocator + checkpoint after restore.
- Added `run_restore()` function and CLI dispatch case.
- Added usage line in `usage()`.

### Algorithm (file restore)

1. `snapshot_open(snap_record)` → get frozen `(ObjectMap, Volume)`
2. `snap_vol.resolve_path_with_omap(dev, &snap_omap, snap_path)` → source inode ID
3. `snap_vol.get_inode_with_omap(dev, &snap_omap, id)` → read source inode
4. `live_vol.create_inode_with_omap(dev, alloc, live_omap, type)` → new live inode
5. For each extent block: `cow::clone_block(alloc, addr)` → refcount increment
6. Copy extents, size, mode, uid, gid to restored inode
7. `live_vol.update_inode_with_omap()` → persist restored inode
8. `live_vol.add_dir_entry_with_omap()` → add to live directory

### Key Reuse

- `snapshot_open()` at `src/snapshot.rs` — resolves SnapshotRecord to frozen omap+vol
- `cow::clone_block()` at `src/cow.rs` — single block refcount increment
- `resolve_path_with_omap()` at `src/volume.rs` — path resolution in any B-tree
- `list_dir_entries_with_omap()` — directory listing in frozen tree

## Test Results
- **494 tests** (478 unit + 16 smoke), 0 failures, 0 warnings
- New unit tests: 10 (restore_file_from_snapshot_basic, restore_file_preserves_data_after_modification,
  restore_file_shares_blocks_via_refcount, restore_file_to_different_name,
  restore_file_from_older_snapshot, restore_file_path_not_found_error,
  restore_directory_rejects_file_path, restore_dir_from_snapshot_basic,
  restore_nested_dir_from_snapshot, fsck_clean_after_snapshot_restore)
- New smoke test: `smoke_p_snapshot_restore`

## Files Modified
| File | Change |
|------|--------|
| `src/clone.rs` | `restore_file_from_snapshot`, `restore_dir_from_snapshot`, `restore_dir_recursive`, `SnapshotPathNotFound` |
| `src/clone_test.rs` | 10 snapshot restore unit tests + helpers (`setup_snap_restore`, `flush_snap_state`) |
| `src/main.rs` | `restore` CLI command dispatch + `run_restore()` function + usage line |
| `tests/smoke.rs` | `smoke_p_snapshot_restore` (7-part integration test) |

## No Format Changes
- No SUPERBLOCK_VERSION bump.
- No new on-disk structures.
- Existing images continue to work unchanged.
