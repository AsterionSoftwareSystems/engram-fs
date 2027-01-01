/// Clone operations — instant file duplication via block sharing.
///
/// CONTRACT §3: Cloning a file creates a new inode pointing to the same
/// data blocks. Refcounts are incremented for each shared block.
/// No data is duplicated. A 1GB file cloned 10 times consumes ~1GB
/// of data + metadata overhead.
///
/// CONTRACT §4: When the original is deleted, surviving clones keep their
/// references. Blocks are only freed when the last reference is removed.
/// No defensive copying on delete.

use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::cow;
use crate::inode::{Inode, InodeId, InodeType, now_ns};
use crate::omap::ObjectMap;
use crate::snapshot::SnapshotRecord;
use crate::volume::{Volume, VolumeError};

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum CloneError {
    Volume(VolumeError),
    /// Source inode is not a file (for file-clone operations).
    NotAFile { id: InodeId },
    /// Source inode is not a directory (for directory-clone operations).
    NotADirectory { id: InodeId },
    /// Maximum directory recursion depth exceeded.
    MaxDepthExceeded,
    /// Path not found in snapshot.
    SnapshotPathNotFound { path: String },
}

impl std::fmt::Display for CloneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloneError::Volume(e) => write!(f, "clone: {}", e),
            CloneError::NotAFile { id } => write!(f, "clone: inode {} is not a file", id),
            CloneError::NotADirectory { id } => write!(f, "clone: inode {} is not a directory", id),
            CloneError::MaxDepthExceeded => write!(f, "clone: maximum directory recursion depth exceeded"),
            CloneError::SnapshotPathNotFound { path } => write!(f, "clone: path '{}' not found in snapshot", path),
        }
    }
}

impl std::error::Error for CloneError {}

impl From<VolumeError> for CloneError {
    fn from(e: VolumeError) -> Self { CloneError::Volume(e) }
}

// ── Clone Operations ────────────────────────────────────────────────

/// Clone a file within the same volume.
///
/// Creates a new inode with its own ID and timestamps, but sharing
/// all data blocks with the source. Each shared block's refcount is
/// incremented. No data is copied.
///
/// Returns the new (clone) inode.
pub fn clone_file(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    source_id: InodeId,
) -> Result<Inode, CloneError> {
    let source = vol.get_inode(dev, source_id)?;
    if !source.is_file() {
        return Err(CloneError::NotAFile { id: source_id });
    }

    // Create new inode (gets its own ID and fresh timestamps).
    let mut clone_inode = vol.create_inode(dev, alloc, InodeType::File)?;

    // Share all data blocks: increment refcount for each (skip holes).
    for ext in &source.extents {
        if ext.is_hole() { continue; }
        for i in 0..ext.count {
            cow::clone_block(alloc, ext.start + i)
                .map_err(|e| CloneError::Volume(VolumeError::Cow(e)))?;
        }
    }

    // Copy extent list and size to the clone.
    clone_inode.extents = source.extents.clone();
    clone_inode.size = source.size;
    clone_inode.modified = now_ns();
    clone_inode.changed = clone_inode.modified;

    // Copy sparse and per-file encryption metadata.
    clone_inode.set_sparse(source.is_sparse());
    clone_inode.set_encrypted(source.is_encrypted());

    // Persist the updated clone inode.
    vol.update_inode(dev, alloc, &clone_inode)?;

    // Copy FEK xattr if source is encrypted.
    if source.is_encrypted() {
        if let Ok(Some(fek_id)) = vol.get_xattr(dev, source_id, crate::crypto::FEK_XATTR_NAME) {
            let _ = vol.set_xattr(dev, alloc, clone_inode.id,
                crate::crypto::FEK_XATTR_NAME, &fek_id, 0);
        }
    }

    Ok(clone_inode)
}

/// Clone a file within the same volume (omap-aware).
///
/// Identical to `clone_file()` but routes all inode tree I/O through
/// the ObjectMap for rollback-safe checkpointing. Physical data block
/// refcount operations (`cow::clone_block`) are unchanged.
///
/// Returns the new (clone) inode.
pub fn clone_file_with_omap(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    source_id: InodeId,
) -> Result<Inode, CloneError> {
    let source = vol.get_inode_with_omap(dev, omap, source_id)?;
    if source.is_dir() {
        return Err(CloneError::NotAFile { id: source_id });
    }

    // Create new inode (gets its own ID and fresh timestamps).
    let mut clone_inode = vol.create_inode_with_omap(dev, alloc, omap, source.inode_type)?;

    // Share all data blocks: increment refcount for each (skip holes).
    for ext in &source.extents {
        if ext.is_hole() { continue; }
        for i in 0..ext.count {
            cow::clone_block(alloc, ext.start + i)
                .map_err(|e| CloneError::Volume(VolumeError::Cow(e)))?;
        }
    }

    // Copy extent list, size, and ownership from source to clone.
    clone_inode.extents = source.extents.clone();
    clone_inode.size = source.size;
    clone_inode.mode = source.mode;
    clone_inode.uid = source.uid;
    clone_inode.gid = source.gid;
    clone_inode.modified = now_ns();
    clone_inode.changed = clone_inode.modified;

    // Copy sparse and per-file encryption metadata.
    clone_inode.set_sparse(source.is_sparse());
    clone_inode.set_encrypted(source.is_encrypted());

    // Persist the updated clone inode.
    vol.update_inode_with_omap(dev, alloc, omap, &clone_inode)?;

    // Copy FEK xattr if source is encrypted.
    if source.is_encrypted() {
        if let Ok(Some(fek_id)) = vol.get_xattr_with_omap(dev, omap, source_id,
            crate::crypto::FEK_XATTR_NAME) {
            let _ = vol.set_xattr_with_omap(dev, alloc, omap, clone_inode.id,
                crate::crypto::FEK_XATTR_NAME, &fek_id, 0);
        }
    }

    Ok(clone_inode)
}

/// Clone data blocks from source to an existing destination inode (omap-aware).
///
/// Used by FUSE `copy_file_range`: the dest inode already exists (created by
/// `create()`). This function shares the source's data blocks with the dest
/// inode via refcount increment — no data is copied.
///
/// If the destination already has data blocks, they are released first.
///
/// Returns the updated destination inode.
pub fn clone_blocks_to_existing_with_omap(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    source_id: InodeId,
    dest_id: InodeId,
) -> Result<Inode, CloneError> {
    let source = vol.get_inode_with_omap(dev, omap, source_id)?;
    if source.is_dir() {
        return Err(CloneError::NotAFile { id: source_id });
    }

    let mut dest = vol.get_inode_with_omap(dev, omap, dest_id)?;
    if dest.is_dir() {
        return Err(CloneError::NotAFile { id: dest_id });
    }

    // Dest's existing blocks are released only after the inode that no
    // longer points at them is stored (t-2148 #6b): releasing first left a
    // failed clone's dest pointing at blocks with no refcount.
    let old_dest = dest.clone();

    // Share all source data blocks: increment refcount for each (skip holes).
    for ext in &source.extents {
        if ext.is_hole() { continue; }
        for i in 0..ext.count {
            cow::clone_block(alloc, ext.start + i)
                .map_err(|e| CloneError::Volume(VolumeError::Cow(e)))?;
        }
    }

    // Copy extent list and size from source to dest.
    dest.extents = source.extents.clone();
    dest.size = source.size;
    dest.modified = now_ns();
    dest.changed = dest.modified;

    // Copy sparse and per-file encryption metadata.
    dest.set_sparse(source.is_sparse());
    dest.set_encrypted(source.is_encrypted());

    // Persist the updated dest inode, then drop what it used to hold.
    vol.update_inode_with_omap(dev, alloc, omap, &dest)?;
    if !old_dest.extents.is_empty() {
        release_file_blocks(alloc, vol, &old_dest)?;
    }

    // Copy FEK xattr if source is encrypted.
    if source.is_encrypted() {
        if let Ok(Some(fek_id)) = vol.get_xattr_with_omap(dev, omap, source_id,
            crate::crypto::FEK_XATTR_NAME) {
            let _ = vol.set_xattr_with_omap(dev, alloc, omap, dest.id,
                crate::crypto::FEK_XATTR_NAME, &fek_id, 0);
        }
    }

    Ok(dest)
}

/// Clone a byte range from source to dest, sharing block-aligned extents
/// and copying unaligned edge blocks (omap-aware).
///
/// Shares block-aligned blocks via refcount increment (no data copy).
/// Unaligned head/tail bytes are copied via read+CoW-write.
///
/// Returns the number of bytes cloned.
pub fn clone_range_with_omap(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    source_id: InodeId,
    dest_id: InodeId,
    src_offset: u64,
    dest_offset: u64,
    len: u64,
    _sampling_factor: u64,
) -> Result<u64, CloneError> {
    use crate::block::BLOCK_SIZE;

    if len == 0 {
        return Ok(0);
    }

    let bs = BLOCK_SIZE as u64;

    let source = vol.get_inode_with_omap(dev, omap, source_id)?;
    if source.is_dir() {
        return Err(CloneError::NotAFile { id: source_id });
    }
    let dest_check = vol.get_inode_with_omap(dev, omap, dest_id)?;
    if dest_check.is_dir() {
        return Err(CloneError::NotAFile { id: dest_id });
    }

    // Clamp len to source bounds.
    let src_end = source.size.min(src_offset + len);
    if src_end <= src_offset {
        return Ok(0);
    }
    let actual_len = src_end - src_offset;

    // Block sharing is only possible when both source and dest offsets have
    // the same sub-block alignment, so source blocks map to dest blocks 1:1.
    // When alignments differ, we fall back to a data copy for all bytes.
    let can_share = src_offset % bs == dest_offset % bs;

    if can_share {
        // Compute block-aligned boundaries within the source range.
        let first_full_block = (src_offset + bs - 1) / bs; // ceil(src_offset / bs)
        let last_full_block = src_end / bs;                 // floor(src_end / bs)

        // Phase 1: Copy unaligned head (if src_offset is not block-aligned).
        let head_bytes = if src_offset % bs != 0 {
            let head_end = (first_full_block * bs).min(src_end);
            let head_len = head_end - src_offset;
            if head_len > 0 {
                let head_data = vol.read_at_with_omap(dev, alloc, omap, source_id, src_offset, head_len)?;
                vol.write_at_with_omap(dev, alloc, omap, dest_id, dest_offset, &head_data)?;
            }
            head_len
        } else {
            0
        };
        let _ = head_bytes; // used for offset computation below

        // Phase 2: Share block-aligned middle blocks via refcount.
        if first_full_block < last_full_block {
            // Ensure dest file has enough blocks to cover the range.
            let dest_end = dest_offset + actual_len;
            let dest_blocks_needed = (dest_end + bs - 1) / bs;
            let mut dest_inode = vol.get_inode_with_omap(dev, omap, dest_id)?;
            let current_dest_blocks = dest_inode.logical_blocks();

            if dest_blocks_needed > current_dest_blocks {
                // Extend dest with hole extents (sparse — no allocation).
                let gap = dest_blocks_needed - current_dest_blocks;
                dest_inode.insert_hole(gap);
                dest_inode.set_sparse(true);
                if dest_end > dest_inode.size {
                    dest_inode.size = dest_end;
                }
                vol.update_inode_with_omap(dev, alloc, omap, &dest_inode)?;
            }

            // Share each aligned block. Source block B maps to dest block
            // at the same relative offset.
            let dest_first_full = (dest_offset + bs - 1) / bs;
            for src_block in first_full_block..last_full_block {
                let src_addr = match source.resolve_block(src_block) {
                    Some(addr) => addr,
                    None => {
                        // Source block is a hole — dest block stays as-is
                        // (either existing data or hole). No sharing needed.
                        continue;
                    }
                };

                // Increment refcount on source block (share it).
                cow::clone_block(alloc, src_addr)
                    .map_err(|e| CloneError::Volume(VolumeError::Cow(e)))?;

                // Replace dest block at corresponding position.
                let dest_logical = dest_first_full + (src_block - first_full_block);
                let mut dest_inode = vol.get_inode_with_omap(dev, omap, dest_id)?;
                let old_dest_addr = dest_inode.resolve_block(dest_logical);
                dest_inode.replace_block(dest_logical, src_addr)
                    .map_err(|e| CloneError::Volume(VolumeError::Format(e)))?;
                vol.update_inode_with_omap(dev, alloc, omap, &dest_inode)?;
                // Unref the replaced dest block only now that the stored
                // inode no longer points at it (t-2148 #6b).
                // Through the volume, so a block that reaches rc 0 leaves
                // its used_blocks too (t-2148 #7: unref_block drifted it).
                if let Some(old_dest_addr) = old_dest_addr {
                    vol.release_block(alloc, old_dest_addr)?;
                }
            }
        }

        // Phase 3: Copy unaligned tail (if src_end is not block-aligned).
        if src_end % bs != 0 && last_full_block * bs < src_end {
            let tail_start = last_full_block * bs;
            if tail_start >= src_offset {
                let tail_len = src_end - tail_start;
                let tail_data = vol.read_at_with_omap(dev, alloc, omap, source_id, tail_start, tail_len)?;
                let dest_tail_offset = dest_offset + (tail_start - src_offset);
                vol.write_at_with_omap(dev, alloc, omap, dest_id, dest_tail_offset, &tail_data)?;
            }
        }
    } else {
        // Offsets are not block-aligned the same way — pure data copy.
        // Still efficient for the kernel: avoids user-space round-trip.
        let chunk_size = 64 * bs; // Copy in 256KB chunks.
        let mut copied = 0u64;
        while copied < actual_len {
            let remaining = actual_len - copied;
            let to_copy = remaining.min(chunk_size);
            let src_data = vol.read_at_with_omap(dev, alloc, omap, source_id, src_offset + copied, to_copy)?;
            vol.write_at_with_omap(dev, alloc, omap, dest_id, dest_offset + copied, &src_data)?;
            copied += to_copy;
        }
    }

    // Update dest size if the cloned range extends it.
    let mut dest_inode = vol.get_inode_with_omap(dev, omap, dest_id)?;
    let new_dest_end = dest_offset + actual_len;
    let mut need_update = false;
    if new_dest_end > dest_inode.size {
        dest_inode.size = new_dest_end;
        dest_inode.modified = now_ns();
        dest_inode.changed = dest_inode.modified;
        need_update = true;
    }

    // Copy per-file encryption metadata if source is encrypted
    // and dest is not yet marked encrypted.
    let source_inode = vol.get_inode_with_omap(dev, omap, source_id)?;
    if source_inode.is_encrypted() && !dest_inode.is_encrypted() {
        dest_inode.set_encrypted(true);
        need_update = true;
    }
    if need_update {
        vol.update_inode_with_omap(dev, alloc, omap, &dest_inode)?;
    }
    if source_inode.is_encrypted() {
        if let Ok(Some(fek_id)) = vol.get_xattr_with_omap(dev, omap, source_id,
            crate::crypto::FEK_XATTR_NAME) {
            let _ = vol.set_xattr_with_omap(dev, alloc, omap, dest_id,
                crate::crypto::FEK_XATTR_NAME, &fek_id, 0);
        }
    }

    Ok(actual_len)
}

// ── Snapshot Restore Operations ─────────────────────────────────────

/// Restore a single file from a snapshot into the live volume.
///
/// Opens the snapshot's frozen omap and volume tree, resolves `snap_path`
/// to a file inode in the snapshot, then creates a new inode in the live
/// volume sharing all data blocks (via refcount increment — no data copy).
///
/// The restored file is placed in `dest_parent` with name `dest_name`.
/// If the source inode is a symlink, it is restored as a symlink.
///
/// Returns the new (restored) inode in the live volume.
pub fn restore_file_from_snapshot(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    live_vol: &mut Volume,
    live_omap: &mut ObjectMap,
    snap_record: &SnapshotRecord,
    snap_path: &str,
    dest_parent: InodeId,
    dest_name: &str,
) -> Result<Inode, CloneError> {
    // A restore shares blocks: the live inode references the snapshot's
    // extents and the refcounts go up. Sharing only works inside one volume —
    // a snapshot of volume A restored into volume B leaves blocks owned by
    // both, and under per-volume encryption keys one of the two cannot
    // decrypt them. The container refcount tree would happily count it, which
    // is exactly why it has to be refused here, where the volumes are known.
    {
        let snap_vol_id = if snap_record.volume_id == 0 { 1 } else { snap_record.volume_id };
        if snap_vol_id != live_vol.volume_id() {
            return Err(CloneError::Volume(crate::volume::VolumeError::Format(format!(
                "snapshot '{}' belongs to volume {} and cannot be restored into \
                 volume {} — blocks may not be shared across volumes",
                snap_record.name, snap_vol_id, live_vol.volume_id()))));
        }
    }

    // Step 1: Open frozen snapshot state.
    let (snap_omap, mut snap_vol) = crate::snapshot::snapshot_open_as(
        snap_record, live_vol.sampling_factor, Some(&live_vol.record));
    if let Some(vek) = live_vol.per_file_vek.as_ref() {
        snap_vol.set_per_file_vek(vek.clone());
    }

    // Step 2: Resolve path in the frozen tree.
    let snap_inode_id = snap_vol.resolve_path_with_omap(dev, &snap_omap, snap_path)
        .map_err(|_| CloneError::SnapshotPathNotFound { path: snap_path.to_string() })?;

    // Step 3: Read source inode from snapshot.
    let source = snap_vol.get_inode_with_omap(dev, &snap_omap, snap_inode_id)?;
    if source.is_dir() {
        return Err(CloneError::NotAFile { id: snap_inode_id });
    }

    // Step 4: Create new inode in live volume.
    let mut restored = live_vol.create_inode_with_omap(dev, alloc, live_omap, source.inode_type)?;

    // Step 5: Share all data blocks via refcount increment (skip holes).
    for ext in &source.extents {
        if ext.is_hole() { continue; }
        for i in 0..ext.count {
            cow::clone_block(alloc, ext.start + i)
                .map_err(|e| CloneError::Volume(VolumeError::Cow(e)))?;
        }
    }

    // Step 6: Copy extent list, size, and ownership from snapshot source.
    restored.extents = source.extents.clone();
    restored.size = source.size;
    restored.mode = source.mode;
    restored.uid = source.uid;
    restored.gid = source.gid;
    restored.modified = now_ns();
    restored.changed = restored.modified;

    // Copy sparse and per-file encryption metadata from snapshot source.
    restored.set_sparse(source.is_sparse());
    restored.set_encrypted(source.is_encrypted());

    // Step 7: Persist the restored inode.
    live_vol.update_inode_with_omap(dev, alloc, live_omap, &restored)?;

    // Copy FEK xattr from snapshot source to live clone.
    if source.is_encrypted() {
        if let Ok(Some(fek_id)) = snap_vol.get_xattr_with_omap(dev, &snap_omap,
            snap_inode_id, crate::crypto::FEK_XATTR_NAME) {
            let _ = live_vol.set_xattr_with_omap(dev, alloc, live_omap, restored.id,
                crate::crypto::FEK_XATTR_NAME, &fek_id, 0);
        }
    }

    // Step 8: Add directory entry in live volume.
    live_vol.add_dir_entry_with_omap(
        dev, alloc, live_omap, dest_parent, dest_name, restored.id, source.inode_type,
    )?;

    Ok(restored)
}

/// Restore an entire directory tree from a snapshot into the live volume.
///
/// Opens the snapshot's frozen omap and volume tree, resolves `snap_path`
/// to a directory in the snapshot, then recursively restores all files
/// (sharing data blocks via refcount) and subdirectories into the live volume.
///
/// The restored directory is placed under `dest_parent` with name `dest_name`.
///
/// Returns the new (restored) directory inode in the live volume.
pub fn restore_dir_from_snapshot(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    live_vol: &mut Volume,
    live_omap: &mut ObjectMap,
    snap_record: &SnapshotRecord,
    snap_path: &str,
    dest_parent: InodeId,
    dest_name: &str,
) -> Result<Inode, CloneError> {
    // A restore shares blocks: the live inode references the snapshot's
    // extents and the refcounts go up. Sharing only works inside one volume —
    // a snapshot of volume A restored into volume B leaves blocks owned by
    // both, and under per-volume encryption keys one of the two cannot
    // decrypt them. The container refcount tree would happily count it, which
    // is exactly why it has to be refused here, where the volumes are known.
    {
        let snap_vol_id = if snap_record.volume_id == 0 { 1 } else { snap_record.volume_id };
        if snap_vol_id != live_vol.volume_id() {
            return Err(CloneError::Volume(crate::volume::VolumeError::Format(format!(
                "snapshot '{}' belongs to volume {} and cannot be restored into \
                 volume {} — blocks may not be shared across volumes",
                snap_record.name, snap_vol_id, live_vol.volume_id()))));
        }
    }

    // Open frozen snapshot state.
    let (snap_omap, mut snap_vol) = crate::snapshot::snapshot_open_as(
        snap_record, live_vol.sampling_factor, Some(&live_vol.record));
    if let Some(vek) = live_vol.per_file_vek.as_ref() {
        snap_vol.set_per_file_vek(vek.clone());
    }

    // Resolve path in the frozen tree.
    let snap_dir_id = snap_vol.resolve_path_with_omap(dev, &snap_omap, snap_path)
        .map_err(|_| CloneError::SnapshotPathNotFound { path: snap_path.to_string() })?;

    // Verify source is a directory.
    let source = snap_vol.get_inode_with_omap(dev, &snap_omap, snap_dir_id)?;
    if !source.is_dir() {
        return Err(CloneError::NotADirectory { id: snap_dir_id });
    }

    restore_dir_recursive(
        dev, alloc, live_vol, live_omap,
        &snap_omap, &snap_vol,
        snap_dir_id, dest_parent, dest_name, 0,
    )
}

/// Internal recursive helper for directory restore from snapshot.
fn restore_dir_recursive(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    live_vol: &mut Volume,
    live_omap: &mut ObjectMap,
    snap_omap: &ObjectMap,
    snap_vol: &Volume,
    snap_dir_id: InodeId,
    dest_parent: InodeId,
    dest_name: &str,
    depth: u32,
) -> Result<Inode, CloneError> {
    if depth > MAX_CLONE_DEPTH {
        return Err(CloneError::MaxDepthExceeded);
    }

    // Create destination directory in live volume.
    let dest_dir = live_vol.create_inode_with_omap(dev, alloc, live_omap, InodeType::Directory)?;

    // Add dir entry in the parent.
    live_vol.add_dir_entry_with_omap(
        dev, alloc, live_omap, dest_parent, dest_name, dest_dir.id, InodeType::Directory,
    )?;

    // List source entries from the frozen snapshot tree.
    let entries = snap_vol.list_dir_entries_with_omap(dev, snap_omap, snap_dir_id)?;
    for entry in entries {
        match entry.entry_type {
            InodeType::File | InodeType::Symlink => {
                // Read source file inode from snapshot.
                let source = snap_vol.get_inode_with_omap(dev, snap_omap, entry.inode_id)?;

                // Create new inode in live volume.
                let mut restored = live_vol.create_inode_with_omap(
                    dev, alloc, live_omap, source.inode_type,
                )?;

                // Share all data blocks via refcount increment (skip holes).
                for ext in &source.extents {
                    if ext.is_hole() { continue; }
                    for i in 0..ext.count {
                        cow::clone_block(alloc, ext.start + i)
                            .map_err(|e| CloneError::Volume(VolumeError::Cow(e)))?;
                    }
                }

                // Copy extent list, size, and ownership.
                restored.extents = source.extents.clone();
                restored.size = source.size;
                restored.mode = source.mode;
                restored.uid = source.uid;
                restored.gid = source.gid;
                restored.modified = now_ns();
                restored.changed = restored.modified;

                // Copy sparse and per-file encryption metadata from snapshot source.
                restored.set_sparse(source.is_sparse());
                restored.set_encrypted(source.is_encrypted());

                // Persist and add directory entry.
                live_vol.update_inode_with_omap(dev, alloc, live_omap, &restored)?;

                // Copy FEK xattr from snapshot source to live clone.
                if source.is_encrypted() {
                    if let Ok(Some(fek_id)) = snap_vol.get_xattr_with_omap(dev, snap_omap,
                        entry.inode_id, crate::crypto::FEK_XATTR_NAME) {
                        let _ = live_vol.set_xattr_with_omap(dev, alloc, live_omap,
                            restored.id, crate::crypto::FEK_XATTR_NAME, &fek_id, 0);
                    }
                }

                live_vol.add_dir_entry_with_omap(
                    dev, alloc, live_omap, dest_dir.id, &entry.name,
                    restored.id, entry.entry_type,
                )?;
            }
            InodeType::Directory => {
                // Recurse into subdirectory.
                restore_dir_recursive(
                    dev, alloc, live_vol, live_omap,
                    snap_omap, snap_vol,
                    entry.inode_id, dest_dir.id, &entry.name, depth + 1,
                )?;
            }
        }
    }

    // Re-read dest dir inode (may have been updated by add_dir_entry).
    let final_dir = live_vol.get_inode_with_omap(dev, live_omap, dest_dir.id)?;
    Ok(final_dir)
}

/// Maximum recursion depth for directory cloning.
const MAX_CLONE_DEPTH: u32 = 128;

/// Clone a directory recursively within the same volume (omap-aware).
///
/// Creates a new directory under `dest_parent_id` with name `dest_name`.
/// All files are cloned (shared blocks via refcount). Subdirectories are
/// recursed. No data is duplicated — only metadata (directory structure).
///
/// Returns the new (clone) directory inode.
pub fn clone_directory_with_omap(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    source_dir_id: InodeId,
    dest_parent_id: InodeId,
    dest_name: &str,
) -> Result<Inode, CloneError> {
    clone_directory_recursive(dev, alloc, vol, omap, source_dir_id, dest_parent_id, dest_name, 0)
}

fn clone_directory_recursive(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    source_dir_id: InodeId,
    dest_parent_id: InodeId,
    dest_name: &str,
    depth: u32,
) -> Result<Inode, CloneError> {
    if depth > MAX_CLONE_DEPTH {
        return Err(CloneError::MaxDepthExceeded);
    }

    // Verify source is a directory.
    let source = vol.get_inode_with_omap(dev, omap, source_dir_id)?;
    if !source.is_dir() {
        return Err(CloneError::NotADirectory { id: source_dir_id });
    }

    // Create dest directory.
    let dest_dir = vol.create_inode_with_omap(dev, alloc, omap, InodeType::Directory)?;

    // Add dir entry in the parent.
    vol.add_dir_entry_with_omap(
        dev, alloc, omap, dest_parent_id, dest_name, dest_dir.id, InodeType::Directory,
    )?;

    // List source entries and clone each one.
    let entries = vol.list_dir_entries_with_omap(dev, omap, source_dir_id)?;
    for entry in entries {
        match entry.entry_type {
            InodeType::File | InodeType::Symlink => {
                // Clone the file or symlink (symlinks store target as data).
                let cloned = clone_file_with_omap(dev, alloc, vol, omap, entry.inode_id)?;
                // Add entry in the dest directory.
                vol.add_dir_entry_with_omap(
                    dev, alloc, omap, dest_dir.id, &entry.name, cloned.id, entry.entry_type,
                )?;
            }
            InodeType::Directory => {
                // Recurse into subdirectory.
                clone_directory_recursive(
                    dev, alloc, vol, omap, entry.inode_id, dest_dir.id, &entry.name, depth + 1,
                )?;
            }
        }
    }

    // Re-read dest dir inode (may have been updated by add_dir_entry).
    let final_dir = vol.get_inode_with_omap(dev, omap, dest_dir.id)?;
    Ok(final_dir)
}

/// Release all data blocks of a file (for delete).
///
/// Decrements refcount on each data block. Blocks that reach refcount 0
/// are freed immediately (CONTRACT §4). Blocks still referenced by
/// clones/snapshots remain untouched.
pub fn release_file_blocks(
    alloc: &mut Allocator,
    vol: &mut Volume,
    inode: &Inode,
) -> Result<u64, CloneError> {
    let mut blocks_freed = 0u64;
    for ext in &inode.extents {
        if ext.is_hole() { continue; }
        for i in 0..ext.count {
            let rc = vol.release_block(alloc, ext.start + i)?;
            if rc == 0 {
                blocks_freed += 1;
            }
        }
    }
    Ok(blocks_freed)
}

#[cfg(test)]
#[path = "clone_test.rs"]
mod tests;

/// Why `delete_then_release` failed: the inode delete (nothing released yet)
/// or the release after it (the inode is already gone).
pub(crate) enum DeleteError {
    Delete(crate::volume::VolumeError),
    Release(String),
}

/// Remove the last link's inode, then release its data blocks.
///
/// In that order on purpose (t-2148, Jim's unlink residual): releasing first
/// and then failing the delete (ENOSPC on the B-tree delete) left a stored
/// inode whose extents named blocks with refcount 0, which a later sweep could
/// release again after another file had reused them. If the delete fails now,
/// nothing was released and the inode is intact.
pub(crate) fn delete_then_release(
    dev: &crate::block::BlockDevice,
    alloc: &mut crate::allocator::Allocator,
    vol: &mut crate::volume::Volume,
    omap: &mut crate::omap::ObjectMap,
    inode: &crate::inode::Inode,
) -> Result<(), DeleteError> {
    vol.delete_inode_with_omap(dev, alloc, omap, inode.id).map_err(DeleteError::Delete)?;
    if !inode.is_dir() {
        release_file_blocks(alloc, vol, inode).map_err(|e| DeleteError::Release(e.to_string()))?;
    }
    Ok(())
}
