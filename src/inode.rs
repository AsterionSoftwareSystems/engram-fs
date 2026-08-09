/// Inode — metadata record for files, directories, and symlinks.
///
/// Stored as values in the metadata B-tree, keyed by inode number.
/// Each inode carries type, timestamps, size, extent references, and
/// an optional xattr B-tree root.
///
/// Four nanosecond-precision timestamps per CONTRACT/DESIGN:
///   created, modified, changed, accessed.
///
/// For files: extents list the data blocks.
/// For directories: the inode points to a B-tree of directory entries.
/// For all types: xattr_tree_root points to a per-inode xattr B-tree (0 = none).

use crate::block::{BlockAddress, BlockDevice, BLOCK_SIZE, zero_block};
use crate::allocator::Allocator;
use crate::checksum::{crc32c, fletcher64};

/// Inode number type.
pub type InodeId = u64;

/// Reserved inode for the root directory.
pub const ROOT_INODE: InodeId = 1;

/// Next available inode (start allocating from here).
pub const FIRST_USER_INODE: InodeId = 64;

// ── Inode types ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum InodeType {
    File = 1,
    Directory = 2,
    Symlink = 3,
}

impl InodeType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(InodeType::File),
            2 => Some(InodeType::Directory),
            3 => Some(InodeType::Symlink),
            _ => None,
        }
    }
}

// ── Timestamps ──────────────────────────────────────────────────────

/// Nanosecond-resolution timestamp (nanos since Unix epoch).
pub type Timestamp = u64;

/// Get current timestamp in nanoseconds.
pub fn now_ns() -> Timestamp {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

// ── Extent ──────────────────────────────────────────────────────────

/// A contiguous range of data blocks belonging to a file.
/// A hole extent (sparse gap) is represented by `start == 0`.
/// Block address 0 is the superblock and is never a valid data block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extent {
    /// First block address of this extent (0 = hole/sparse gap).
    pub start: BlockAddress,
    /// Number of contiguous blocks.
    pub count: u64,
}

impl Extent {
    /// Returns true if this extent represents a hole (no physical storage).
    /// Block address 0 is the superblock and is never a valid data block.
    pub fn is_hole(&self) -> bool {
        self.start == 0
    }
}

/// Reject extents that no container of `total_blocks` blocks could describe.
///
/// `count` comes straight off disk and is used as a loop bound that produces
/// one `Vec` entry per block (`Inode::truncate_tail`, snapshot
/// `ref_all_blocks`). A corrupt count of 2^50 is therefore not a wrong answer,
/// it is an allocation the process cannot survive. The container is the only
/// honest bound: a physical extent that runs past the end of the device is
/// corruption whatever its size.
///
/// Only File and Symlink extents are checked. A Directory stores its entry
/// B-tree root — an *OID*, not a block address — in `extents[0].start`, and
/// OIDs are unrelated to the container's block count.
pub fn validate_extents(
    inode_type: InodeType,
    extents: &[Extent],
    total_blocks: u64,
) -> Result<(), String> {
    if matches!(inode_type, InodeType::Directory) {
        return Ok(());
    }
    let mut physical: u64 = 0;
    for (i, ext) in extents.iter().enumerate() {
        // Holes have no physical storage: their count is a logical length and
        // a sparse file may legitimately be far larger than the container.
        if ext.is_hole() {
            continue;
        }
        let end = ext.start.checked_add(ext.count).ok_or_else(|| {
            format!("extent {} wraps the address space: start={} count={}",
                    i, ext.start, ext.count)
        })?;
        if end > total_blocks {
            return Err(format!(
                "extent {} runs past the container: start={} count={} total_blocks={}",
                i, ext.start, ext.count, total_blocks));
        }
        // Only the u64 overflow is an error here, not "more blocks than the
        // container holds": reflinks let one inode reference the same block
        // from several extents, so a dedup-heavy file may legitimately claim
        // more block references than the image has blocks. Each individual
        // extent still has to fit, which is what bounds the per-block loops.
        physical = physical.checked_add(ext.count).ok_or_else(|| {
            format!("extent {} overflows the physical block total", i)
        })?;
    }
    Ok(())
}

// ── Extent overflow ─────────────────────────────────────────────────

/// Maximum extents stored inline in the B-tree inode value.
/// 200 extents × 16 bytes = 3200 + 72 fixed = 3272 bytes — fits in 4096.
pub const MAX_INLINE_EXTENTS: usize = 200;

/// Flag in the serialized `num_extents` field indicating overflow.
const OVERFLOW_FLAG: u32 = 0x8000_0000;

/// Marker byte at offset 10 in inode serialization indicating v4 format
/// with per-inode CRC32C checksum (Sprint 13.16).
pub const INODE_CHECKSUM_MARKER: u8 = 0xCC;

/// Size of the Fletcher-64 footer in extent overflow blocks.
const OVERFLOW_CHECKSUM_SIZE: usize = 8;

/// Magic for extent overflow blocks.
const EXTENT_OVERFLOW_MAGIC: u32 = 0x4558_544F; // "EXTO"

/// Extents per overflow block: (4096 - 16 header - 8 footer) / 16 = 254.
const EXTENTS_PER_OVERFLOW_BLOCK: usize = (BLOCK_SIZE - 16 - OVERFLOW_CHECKSUM_SIZE) / 16;

/// Write extents to overflow blocks.  Returns the address of the first block
/// and the list of all overflow block addresses (for cleanup / refcount).
pub fn write_extent_overflow(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    extents: &[Extent],
    key: crate::block::KeyId,
) -> Result<(BlockAddress, Vec<BlockAddress>), String> {
    let chunks: Vec<&[Extent]> = extents.chunks(EXTENTS_PER_OVERFLOW_BLOCK).collect();
    let n = chunks.len();

    // Allocate all overflow blocks up front.
    let mut addrs = Vec::with_capacity(n);
    for _ in 0..n {
        let a = alloc.alloc().map_err(|e| format!("alloc overflow block: {}", e))?;
        addrs.push(a);
    }

    for (i, chunk) in chunks.iter().enumerate() {
        let next = if i + 1 < n { addrs[i + 1] } else { 0 };
        let mut buf = zero_block();
        let mut pos = 0;
        buf[pos..pos+4].copy_from_slice(&EXTENT_OVERFLOW_MAGIC.to_le_bytes()); pos += 4;
        buf[pos..pos+8].copy_from_slice(&next.to_le_bytes()); pos += 8;
        buf[pos..pos+4].copy_from_slice(&(chunk.len() as u32).to_le_bytes()); pos += 4;
        for ext in *chunk {
            buf[pos..pos+8].copy_from_slice(&ext.start.to_le_bytes()); pos += 8;
            buf[pos..pos+8].copy_from_slice(&ext.count.to_le_bytes()); pos += 8;
        }
        // Stamp Fletcher-64 footer at BLOCK_SIZE - 8
        let checksum_offset = BLOCK_SIZE - OVERFLOW_CHECKSUM_SIZE;
        let cksum = fletcher64(&buf[0..checksum_offset]);
        buf[checksum_offset..checksum_offset+8].copy_from_slice(&cksum.to_le_bytes());
        dev.write_block_keyed(addrs[i], &buf, key)
            .map_err(|e| format!("write overflow block: {}", e))?;
    }

    Ok((addrs[0], addrs))
}

/// Read extents from an overflow block chain starting at `first`.
///
/// The result is validated against the device's block count before it is
/// handed back: an overflow chain is where a large extent list lives, and the
/// callers turn those counts into per-block vectors.
pub fn read_extent_overflow(
    dev: &BlockDevice,
    first: BlockAddress,
    key: crate::block::KeyId,
) -> Result<Vec<Extent>, String> {
    let mut result = Vec::new();
    let mut addr = first;
    let mut seen = std::collections::HashSet::new();

    while addr != 0 {
        if !seen.insert(addr) {
            return Err(format!("overflow chain loops at block {}", addr));
        }
        let mut buf = zero_block();
        dev.read_block_keyed(addr, &mut buf, key)
            .map_err(|e| format!("read overflow block: {}", e))?;

        let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if magic != EXTENT_OVERFLOW_MAGIC {
            return Err(format!("bad overflow magic at block {}: 0x{:08X}", addr, magic));
        }
        // Verify Fletcher-64 footer
        let checksum_offset = BLOCK_SIZE - OVERFLOW_CHECKSUM_SIZE;
        let stored = u64::from_le_bytes(buf[checksum_offset..checksum_offset+8].try_into().unwrap());
        let computed = fletcher64(&buf[0..checksum_offset]);
        if stored != computed {
            return Err(format!(
                "overflow block {} checksum mismatch: stored=0x{:016X} computed=0x{:016X}",
                addr, stored, computed
            ));
        }

        let next = u64::from_le_bytes(buf[4..12].try_into().unwrap());
        let count = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as usize;
        if count > EXTENTS_PER_OVERFLOW_BLOCK {
            return Err(format!("overflow block {}: extent count {} exceeds {}",
                               addr, count, EXTENTS_PER_OVERFLOW_BLOCK));
        }

        let mut pos = 16;
        for _ in 0..count {
            let start = u64::from_le_bytes(buf[pos..pos+8].try_into().unwrap()); pos += 8;
            let cnt = u64::from_le_bytes(buf[pos..pos+8].try_into().unwrap()); pos += 8;
            result.push(Extent { start, count: cnt });
        }
        addr = next;
    }
    // An overflow chain only ever belongs to a file or symlink; directories
    // never spill their single extent.
    validate_extents(InodeType::File, &result, dev.block_count())
        .map_err(|e| format!("overflow chain at block {}: {}", first, e))?;
    Ok(result)
}

/// Walk an overflow chain collecting ALL block addresses:
/// both the overflow blocks themselves and the extent data blocks.
/// Used by orphan recovery to build the reachable set.
pub fn collect_overflow_blocks(
    dev: &BlockDevice,
    first: BlockAddress,
    key: crate::block::KeyId,
) -> Result<(Vec<BlockAddress>, Vec<Extent>), String> {
    let mut chain_blocks = Vec::new();
    let mut extents = Vec::new();
    let mut addr = first;
    let mut seen = std::collections::HashSet::new();

    while addr != 0 {
        if !seen.insert(addr) {
            return Err(format!("overflow chain loops at block {}", addr));
        }
        chain_blocks.push(addr);
        let mut buf = zero_block();
        dev.read_block_keyed(addr, &mut buf, key)
            .map_err(|e| format!("read overflow block: {}", e))?;

        let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if magic != EXTENT_OVERFLOW_MAGIC {
            return Err(format!("bad overflow magic at block {}: 0x{:08X}", addr, magic));
        }
        // Sprint 13.16 gave these blocks a Fletcher-64 footer so a torn one is
        // caught, and `read_extent_overflow` checks it — this walker did not.
        // Every caller that reads extents through here (salvage, and the free
        // path) accepted a flipped bit in an extent address as a valid block
        // pointer, for the largest and most fragmented files in the image.
        let checksum_offset = BLOCK_SIZE - OVERFLOW_CHECKSUM_SIZE;
        let stored = u64::from_le_bytes(
            buf[checksum_offset..checksum_offset + 8].try_into().unwrap());
        let computed = fletcher64(&buf[0..checksum_offset]);
        if stored != computed {
            return Err(format!(
                "overflow block {} checksum mismatch: stored=0x{:016X} computed=0x{:016X}",
                addr, stored, computed));
        }
        let next = u64::from_le_bytes(buf[4..12].try_into().unwrap());
        let count = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as usize;
        if count > EXTENTS_PER_OVERFLOW_BLOCK {
            return Err(format!("overflow block {}: extent count {} exceeds {}",
                               addr, count, EXTENTS_PER_OVERFLOW_BLOCK));
        }

        let mut pos = 16;
        for _ in 0..count {
            let start = u64::from_le_bytes(buf[pos..pos+8].try_into().unwrap()); pos += 8;
            let cnt = u64::from_le_bytes(buf[pos..pos+8].try_into().unwrap()); pos += 8;
            extents.push(Extent { start, count: cnt });
        }
        addr = next;
    }
    Ok((chain_blocks, extents))
}

/// Free all overflow blocks in a chain starting at `first`.
///
/// Validate-then-free: the whole chain is walked and checked BEFORE the first
/// unref. Freeing as we walked meant a corrupt link mid-chain aborted with the
/// head blocks already freed while the stored inode still referenced them.
pub fn free_extent_overflow(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    first: BlockAddress,
    key: crate::block::KeyId,
) -> Result<(), String> {
    let mut chain: Vec<BlockAddress> = Vec::new();
    let mut addr = first;
    let mut seen = std::collections::HashSet::new();
    while addr != 0 {
        if !seen.insert(addr) {
            return Err(format!("overflow chain loops at block {}", addr));
        }
        let mut buf = zero_block();
        dev.read_block_keyed(addr, &mut buf, key)
            .map_err(|e| format!("read overflow block for free: {}", e))?;
        let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if magic != EXTENT_OVERFLOW_MAGIC {
            // Never unref a block that is not ours — a stale `next` pointer
            // would otherwise decrement refcounts of live data.
            return Err(format!("bad overflow magic at block {}: 0x{:08X}", addr, magic));
        }
        chain.push(addr);
        addr = u64::from_le_bytes(buf[4..12].try_into().unwrap());
    }
    for addr in chain {
        alloc.unref_block(addr).map_err(|e| format!("free overflow block: {}", e))?;
    }
    Ok(())
}

// ── Inode flags ────────────────────────────────────────────────────

/// Per-inode flags byte (stored at serialization offset 9, formerly padding).
/// Backward-compatible: old images have 0 at this offset.
pub const INODE_FLAG_COMPRESSED: u8     = 0x01; // bit 0: file has compressed data
pub const INODE_FLAG_EXTERNAL_TABLE: u8 = 0x02; // bit 1: compression table is external (reserved)
pub const INODE_FLAG_ENCRYPTED: u8      = 0x04; // bit 2: reserved for per-file encryption
pub const INODE_FLAG_CLONE_HINT: u8     = 0x08; // bit 3: reserved for clone optimization
pub const INODE_FLAG_SPARSE: u8         = 0x10; // bit 4: file has hole extents (sparse)

// ── Inode ───────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Inode {
    pub id: InodeId,
    pub inode_type: InodeType,
    /// Per-inode flags (bit 0 = compressed, bit 2 = encrypted, bit 4 = sparse).
    pub flags: u8,
    pub size: u64,
    pub link_count: u32,

    // Timestamps (nanoseconds since epoch)
    pub created: Timestamp,
    pub modified: Timestamp,
    pub changed: Timestamp,
    pub accessed: Timestamp,

    // POSIX ownership & permissions (v2 format)
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,

    /// Root of per-inode xattr B-tree (0 = no xattrs).
    /// Applicable to files, directories, and symlinks.
    pub xattr_tree_root: BlockAddress,

    /// For files: list of extents (data block ranges).
    /// For directories: single extent pointing to the dir entry B-tree root.
    pub extents: Vec<Extent>,
}

/// Return the current process uid (for default inode ownership).
pub fn default_uid() -> u32 { unsafe { libc::getuid() } }
/// Return the current process gid (for default inode ownership).
pub fn default_gid() -> u32 { unsafe { libc::getgid() } }

impl Inode {
    /// Create a new file inode with default permissions (0o644) and current uid/gid.
    pub fn new_file(id: InodeId) -> Self {
        Self::new_file_with(id, 0o644, default_uid(), default_gid())
    }

    /// Create a new file inode with explicit mode/uid/gid.
    pub fn new_file_with(id: InodeId, mode: u32, uid: u32, gid: u32) -> Self {
        let ts = now_ns();
        Inode {
            id,
            inode_type: InodeType::File,
            flags: 0,
            size: 0,
            link_count: 1,
            created: ts,
            modified: ts,
            changed: ts,
            accessed: ts,
            mode,
            uid,
            gid,
            xattr_tree_root: 0,
            extents: Vec::new(),
        }
    }

    /// Create a new directory inode with default permissions (0o755) and current uid/gid.
    pub fn new_directory(id: InodeId) -> Self {
        Self::new_directory_with(id, 0o755, default_uid(), default_gid())
    }

    /// Create a new directory inode with explicit mode/uid/gid.
    pub fn new_directory_with(id: InodeId, mode: u32, uid: u32, gid: u32) -> Self {
        let ts = now_ns();
        Inode {
            id,
            inode_type: InodeType::Directory,
            flags: 0,
            size: 0,
            link_count: 1,
            created: ts,
            modified: ts,
            changed: ts,
            accessed: ts,
            mode,
            uid,
            gid,
            xattr_tree_root: 0,
            extents: Vec::new(),
        }
    }

    pub fn is_file(&self) -> bool { self.inode_type == InodeType::File }
    pub fn is_dir(&self) -> bool { self.inode_type == InodeType::Directory }
    pub fn is_symlink(&self) -> bool { self.inode_type == InodeType::Symlink }

    /// Returns true if this inode contains compressed data.
    pub fn is_compressed(&self) -> bool { self.flags & INODE_FLAG_COMPRESSED != 0 }

    /// Set or clear the compressed flag.
    pub fn set_compressed(&mut self, compressed: bool) {
        if compressed {
            self.flags |= INODE_FLAG_COMPRESSED;
        } else {
            self.flags &= !INODE_FLAG_COMPRESSED;
        }
    }

    /// True if this inode has per-file encryption enabled.
    pub fn is_encrypted(&self) -> bool { self.flags & INODE_FLAG_ENCRYPTED != 0 }

    /// Set or clear the per-file encryption flag.
    pub fn set_encrypted(&mut self, encrypted: bool) {
        if encrypted {
            self.flags |= INODE_FLAG_ENCRYPTED;
        } else {
            self.flags &= !INODE_FLAG_ENCRYPTED;
        }
    }

    /// True if this inode has sparse holes.
    pub fn is_sparse(&self) -> bool { self.flags & INODE_FLAG_SPARSE != 0 }

    /// Set or clear the sparse flag.
    pub fn set_sparse(&mut self, sparse: bool) {
        if sparse {
            self.flags |= INODE_FLAG_SPARSE;
        } else {
            self.flags &= !INODE_FLAG_SPARSE;
        }
    }

    /// Returns true if any extent is a hole.
    pub fn has_holes(&self) -> bool {
        self.extents.iter().any(|e| e.is_hole())
    }

    /// Recompute and set the sparse flag based on current extent list.
    pub fn sync_sparse_flag(&mut self) {
        self.set_sparse(self.has_holes());
    }

    /// Create a new symlink inode. Mode is always 0o777 per POSIX convention.
    pub fn new_symlink(id: InodeId, uid: u32, gid: u32) -> Self {
        let ts = now_ns();
        Inode {
            id,
            inode_type: InodeType::Symlink,
            flags: 0,
            size: 0,
            link_count: 1,
            created: ts,
            modified: ts,
            changed: ts,
            accessed: ts,
            mode: 0o777,
            uid,
            gid,
            xattr_tree_root: 0,
            extents: Vec::new(),
        }
    }

    // ── Extent helpers (multi-block extent support) ─────────────────

    /// Total number of *physical* data blocks (excluding holes).
    pub fn total_blocks(&self) -> u64 {
        self.extents.iter().filter(|e| !e.is_hole()).map(|e| e.count).sum()
    }

    /// Total number of *logical* blocks including holes.
    /// This equals the sum of all extent counts (both physical and hole).
    pub fn logical_blocks(&self) -> u64 {
        self.extents.iter().map(|e| e.count).sum()
    }

    /// Resolve logical block index to physical block address.
    /// Returns `None` for hole extents (sparse gaps) and out-of-range blocks.
    pub fn resolve_block(&self, logical: u64) -> Option<BlockAddress> {
        let mut remaining = logical;
        for ext in &self.extents {
            if remaining < ext.count {
                if ext.is_hole() {
                    return None; // Hole: no physical block
                }
                return Some(ext.start + remaining);
            }
            remaining -= ext.count;
        }
        None
    }

    /// Find which extent contains the given logical block.
    /// Returns (extent_index, offset_within_extent).
    pub fn find_extent(&self, logical: u64) -> Option<(usize, u64)> {
        let mut remaining = logical;
        for (i, ext) in self.extents.iter().enumerate() {
            if remaining < ext.count {
                return Some((i, remaining));
            }
            remaining -= ext.count;
        }
        None
    }

    /// Resolve a range of logical blocks to physical (addr, count) runs.
    ///
    /// Single O(extents) pass for N blocks — replaces N individual `resolve_block()` calls.
    /// Each returned tuple is a contiguous physical run: (start_addr, block_count).
    /// Hole extents (sparse gaps) emit `(0, count)` — addr=0 is the sentinel.
    /// The returned runs cover exactly `count` logical blocks starting from `start`,
    /// clamped to `logical_blocks()`.
    pub fn resolve_block_range(&self, start: u64, count: u64) -> Vec<(BlockAddress, u64)> {
        if count == 0 {
            return Vec::new();
        }

        let total = self.logical_blocks();
        // Clamp to actual file extent (logical, including holes).
        let end = (start + count).min(total);
        if start >= total {
            return Vec::new();
        }
        let clamped_count = end - start;

        let mut runs: Vec<(BlockAddress, u64)> = Vec::new();
        let mut logical = start;
        let mut remaining = clamped_count;

        // Skip extents before `start`.
        let mut extent_logical_base: u64 = 0;
        let mut ext_iter = self.extents.iter().peekable();
        while let Some(ext) = ext_iter.peek() {
            if extent_logical_base + ext.count > logical {
                break;
            }
            extent_logical_base += ext.count;
            ext_iter.next();
        }

        // Walk extents, emitting physical runs (and hole runs).
        for ext in ext_iter {
            if remaining == 0 {
                break;
            }
            let offset_in_ext = logical - extent_logical_base;
            let avail = ext.count - offset_in_ext;
            let take = avail.min(remaining);

            if ext.is_hole() {
                // Hole extent: emit (0, take). Merge with previous hole run.
                if let Some(last) = runs.last_mut() {
                    if last.0 == 0 {
                        last.1 += take;
                    } else {
                        runs.push((0, take));
                    }
                } else {
                    runs.push((0, take));
                }
            } else {
                let phys_start = ext.start + offset_in_ext;
                // Try to merge with previous run if contiguous physical.
                if let Some(last) = runs.last_mut() {
                    if last.0 != 0 && last.0 + last.1 == phys_start {
                        last.1 += take;
                    } else {
                        runs.push((phys_start, take));
                    }
                } else {
                    runs.push((phys_start, take));
                }
            }

            logical += take;
            remaining -= take;
            extent_logical_base += ext.count;
        }

        runs
    }

    /// Push a new block address, merging with the last extent if contiguous.
    /// Never merges with a trailing hole extent.
    pub fn push_block(&mut self, addr: BlockAddress) {
        if let Some(last) = self.extents.last_mut() {
            if !last.is_hole() && last.start + last.count == addr {
                last.count += 1;
                return;
            }
        }
        self.extents.push(Extent { start: addr, count: 1 });
    }

    /// Replace the physical address of a logical block (for CoW).
    /// If the block is inside a multi-block extent, splits it.
    /// If the block is inside a hole extent, splits the hole and inserts the physical block.
    /// After replacement, merges adjacent contiguous extents to minimize fragmentation.
    /// Returns `Err` if the logical block is out of range.
    pub fn replace_block(&mut self, logical: u64, new_addr: BlockAddress) -> Result<(), String> {
        let (ext_idx, offset) = self.find_extent(logical)
            .ok_or_else(|| format!("replace_block: logical block {} out of range (logical_blocks={})", logical, self.logical_blocks()))?;
        let ext = &self.extents[ext_idx];

        if ext.is_hole() {
            // Replacing a block inside a hole: split hole around the new physical block.
            let ext = self.extents[ext_idx].clone();
            let mut parts: Vec<Extent> = Vec::with_capacity(3);
            if offset > 0 {
                parts.push(Extent { start: 0, count: offset }); // hole before
            }
            parts.push(Extent { start: new_addr, count: 1 }); // physical block
            let after = ext.count - offset - 1;
            if after > 0 {
                parts.push(Extent { start: 0, count: after }); // hole after
            }
            let new_idx = ext_idx + if offset > 0 { 1 } else { 0 };
            self.extents.splice(ext_idx..ext_idx + 1, parts);
            self.merge_neighbors(new_idx);
            return Ok(());
        }

        // Short-circuit: if the address hasn't changed, nothing to do.
        // This is the common case for rc=1 in-place CoW writes.
        if ext.start + offset == new_addr {
            return Ok(());
        }

        if ext.count == 1 {
            // Simple: just update the address, then try merging neighbors.
            self.extents[ext_idx].start = new_addr;
            self.merge_neighbors(ext_idx);
            return Ok(());
        }

        // Split the extent into up to 3 parts: [before] [new] [after].
        let ext = self.extents[ext_idx].clone();
        let mut parts: Vec<Extent> = Vec::with_capacity(3);

        if offset > 0 {
            parts.push(Extent { start: ext.start, count: offset });
        }
        parts.push(Extent { start: new_addr, count: 1 });
        let after = ext.count - offset - 1;
        if after > 0 {
            parts.push(Extent { start: ext.start + offset + 1, count: after });
        }

        let new_idx = ext_idx + if offset > 0 { 1 } else { 0 };
        self.extents.splice(ext_idx..ext_idx + 1, parts);
        self.merge_neighbors(new_idx);
        Ok(())
    }

    /// Try to merge extent at `idx` with its left and right neighbors.
    /// Two holes merge unconditionally; two physical extents merge if contiguous;
    /// a hole and a physical extent never merge.
    fn merge_neighbors(&mut self, idx: usize) {
        if idx >= self.extents.len() {
            return;
        }
        // Merge with right neighbor first (so idx stays valid for left merge).
        if idx + 1 < self.extents.len() {
            let cur = &self.extents[idx];
            let next = &self.extents[idx + 1];
            let should_merge = if cur.is_hole() && next.is_hole() {
                true // Two holes always merge
            } else if !cur.is_hole() && !next.is_hole() {
                cur.start + cur.count == next.start // Contiguous physical
            } else {
                false // Never merge hole with physical
            };
            if should_merge {
                self.extents[idx].count += self.extents[idx + 1].count;
                self.extents.remove(idx + 1);
            }
        }
        // Merge with left neighbor.
        if idx > 0 {
            let left = &self.extents[idx - 1];
            let cur = &self.extents[idx];
            let should_merge = if left.is_hole() && cur.is_hole() {
                true
            } else if !left.is_hole() && !cur.is_hole() {
                left.start + left.count == cur.start
            } else {
                false
            };
            if should_merge {
                self.extents[idx - 1].count += self.extents[idx].count;
                self.extents.remove(idx);
            }
        }
    }

    /// Single-pass merge of all adjacent contiguous extents.
    /// Two holes merge; contiguous physical extents merge; hole+physical never merge.
    ///
    /// More efficient than per-replacement `merge_neighbors()` when
    /// multiple replacements have fragmented the extent list.
    fn merge_all_extents(&mut self) {
        if self.extents.len() < 2 {
            return;
        }
        let mut merged = Vec::with_capacity(self.extents.len());
        merged.push(self.extents[0].clone());
        for ext in &self.extents[1..] {
            let last = merged.last_mut().unwrap();
            let can_merge = if last.is_hole() && ext.is_hole() {
                true
            } else if !last.is_hole() && !ext.is_hole() {
                last.start + last.count == ext.start
            } else {
                false
            };
            if can_merge {
                last.count += ext.count;
            } else {
                merged.push(ext.clone());
            }
        }
        self.extents = merged;
    }

    /// Batch-replace logical blocks with new physical addresses.
    ///
    /// `replacements` is a slice of `(logical_block_idx, new_physical_addr)` pairs,
    /// **sorted by logical_block_idx**. Equivalent to calling `replace_block()` for
    /// each pair, but rebuilds affected extents in a single pass and merges once
    /// at the end — O(extents + replacements) instead of O(extents × replacements).
    ///
    /// Handles hole extents: a replacement inside a hole splits the hole and
    /// inserts the physical block. Entries where the new address matches the
    /// current address are skipped (no-op, the common case for rc=1 in-place
    /// CoW writes).
    pub fn replace_blocks(&mut self, replacements: &[(u64, BlockAddress)]) -> Result<(), String> {
        if replacements.is_empty() {
            return Ok(());
        }

        // Build a new extent list by walking existing extents and injecting replacements.
        let mut new_extents: Vec<Extent> = Vec::with_capacity(self.extents.len() + replacements.len());
        let mut repl_idx = 0;
        let mut logical_base: u64 = 0;

        for ext in &self.extents {
            let ext_end = logical_base + ext.count;

            // Find replacements that fall within this extent.
            let first_repl = repl_idx;
            while repl_idx < replacements.len() && replacements[repl_idx].0 < ext_end {
                repl_idx += 1;
            }
            let extent_repls = &replacements[first_repl..repl_idx];

            if extent_repls.is_empty() {
                // No replacements in this extent — keep as-is.
                new_extents.push(ext.clone());
            } else if ext.is_hole() {
                // Hole extent: split around each replacement with physical blocks.
                let mut pos: u64 = 0;
                for &(logical, new_addr) in extent_repls {
                    let offset_in_ext = logical - logical_base;
                    if offset_in_ext >= ext.count {
                        return Err(format!(
                            "replace_blocks: logical {} out of extent range [{}, {})",
                            logical, logical_base, ext_end
                        ));
                    }
                    // Emit hole before this replacement.
                    if offset_in_ext > pos {
                        new_extents.push(Extent { start: 0, count: offset_in_ext - pos });
                    }
                    // Insert physical block.
                    new_extents.push(Extent { start: new_addr, count: 1 });
                    pos = offset_in_ext + 1;
                }
                // Emit remaining hole after last replacement.
                if pos < ext.count {
                    new_extents.push(Extent { start: 0, count: ext.count - pos });
                }
            } else {
                // Physical extent: rebuild with replacements spliced in.
                let mut pos: u64 = 0; // offset within this extent
                for &(logical, new_addr) in extent_repls {
                    let offset_in_ext = logical - logical_base;
                    if offset_in_ext >= ext.count {
                        return Err(format!(
                            "replace_blocks: logical {} out of extent range [{}, {})",
                            logical, logical_base, ext_end
                        ));
                    }
                    // Emit blocks before this replacement.
                    if offset_in_ext > pos {
                        new_extents.push(Extent {
                            start: ext.start + pos,
                            count: offset_in_ext - pos,
                        });
                    }
                    // Check if the replacement is actually different.
                    let current_addr = ext.start + offset_in_ext;
                    if new_addr != current_addr {
                        new_extents.push(Extent { start: new_addr, count: 1 });
                    } else {
                        // Same address — emit as part of surrounding extent.
                        new_extents.push(Extent { start: current_addr, count: 1 });
                    }
                    pos = offset_in_ext + 1;
                }
                // Emit remaining blocks after last replacement.
                if pos < ext.count {
                    new_extents.push(Extent {
                        start: ext.start + pos,
                        count: ext.count - pos,
                    });
                }
            }

            logical_base = ext_end;
        }

        // Check for out-of-range replacements.
        if repl_idx < replacements.len() {
            return Err(format!(
                "replace_blocks: logical block {} out of range (logical_blocks={})",
                replacements[repl_idx].0, self.logical_blocks()
            ));
        }

        self.extents = new_extents;
        self.merge_all_extents();
        Ok(())
    }

    /// Remove blocks from the tail, returning physical addresses of freed blocks.
    /// Keeps exactly `keep_blocks` logical blocks (including holes).
    /// Hole extents are removed but do not contribute physical addresses.
    ///
    /// PRECONDITION: the extents passed `validate_extents` when the inode was
    /// read. `Volume::get_inode`/`get_inode_with_omap` establish this via
    /// `from_bytes_checked` for inline extents and `read_extent_overflow` for
    /// spilled ones — every path that reaches here goes through one of them.
    /// The returned vector holds one entry per *physical* block removed,
    /// so an unvalidated `count` off a corrupt disk is an allocation this
    /// process cannot survive rather than a wrong result. Holes are free —
    /// they contribute no entries, which is why a sparse file may be far
    /// larger than the container without any cost here.
    pub fn truncate_tail(&mut self, keep_blocks: u64) -> Vec<BlockAddress> {
        let current = self.logical_blocks();
        if keep_blocks >= current {
            return Vec::new();
        }
        let mut to_remove = current - keep_blocks;
        let mut removed = Vec::new();

        while to_remove > 0 && !self.extents.is_empty() {
            let last = self.extents.last_mut().unwrap();
            if last.count <= to_remove {
                let ext = self.extents.pop().unwrap();
                if !ext.is_hole() {
                    for i in 0..ext.count {
                        removed.push(ext.start + i);
                    }
                }
                to_remove -= ext.count;
            } else {
                // Partial removal from end of last extent.
                let remove_count = to_remove;
                if !last.is_hole() {
                    for i in 0..remove_count {
                        removed.push(last.start + last.count - remove_count + i);
                    }
                }
                last.count -= remove_count;
                to_remove = 0;
            }
        }
        removed
    }

    /// Iterate all physical block addresses across all extents (skipping holes).
    pub fn all_block_addrs(&self) -> impl Iterator<Item = BlockAddress> + '_ {
        self.extents.iter()
            .filter(|ext| !ext.is_hole())
            .flat_map(|ext| {
                (0..ext.count).map(move |i| ext.start + i)
            })
    }

    /// Append a hole extent (sparse gap) of `count` logical blocks.
    /// Merges with a trailing hole if present.
    pub fn insert_hole(&mut self, count: u64) {
        if count == 0 { return; }
        if let Some(last) = self.extents.last_mut() {
            if last.is_hole() {
                last.count += count;
                return;
            }
        }
        self.extents.push(Extent { start: 0, count });
    }

    /// Serialize inode to bytes (stored as B-tree value).
    ///
    /// On-disk layout v4 (Sprint 13.16, inline, num_extents < OVERFLOW_FLAG):
    ///   id:              u64    @0
    ///   type:            u8     @8
    ///   flags:           u8     @9
    ///   checksum_marker: u8     @10  (0xCC = v4 with CRC32C, 0x00 = v3 legacy)
    ///   _pad:            1 byte @11
    ///   link_count:      u32    @12
    ///   size:            u64    @16
    ///   created:         u64    @24
    ///   modified:        u64    @32
    ///   changed:         u64    @40
    ///   accessed:        u64    @48
    ///   mode:            u32    @56
    ///   uid:             u32    @60
    ///   gid:             u32    @64
    ///   num_extents:     u32    @68
    ///   xattr_tree_root: u64    @72  (0 = no xattrs)
    ///   inode_crc:       u32    @80  (CRC32C of bytes [0..80))
    ///   extents:         [start: u64, count: u64] * num_extents  @84
    ///
    /// Layout (overflow, num_extents has OVERFLOW_FLAG set):
    ///   (same fixed fields up to @80)
    ///   inode_crc:       u32   @80  (CRC32C of bytes [0..80))
    ///   overflow_start:  u64   @84  (address of first overflow block)
    pub fn to_bytes(&self) -> Vec<u8> {
        self.to_bytes_inner(None)
    }

    /// Serialize for B-tree storage.  If extents exceed MAX_INLINE_EXTENTS,
    /// `overflow_start` must be provided (caller wrote overflow blocks first).
    pub fn to_bytes_for_storage(&self, overflow_start: Option<BlockAddress>) -> Vec<u8> {
        self.to_bytes_inner(overflow_start)
    }

    fn to_bytes_inner(&self, overflow_start: Option<BlockAddress>) -> Vec<u8> {
        let use_overflow = overflow_start.is_some();
        let inline_extents = if use_overflow { 0 } else { self.extents.len() };

        // v4 layout: 80 bytes fixed fields + 4 bytes CRC32C = 84 byte header
        let fixed_fields = 8 + 1 + 3 + 4 + 8 + 8 + 8 + 8 + 8 + 4 + 4 + 4 + 4 + 8; // 80 bytes
        let crc_size = 4; // CRC32C checksum
        let fixed = fixed_fields + crc_size; // 84 bytes
        let extent_size = 16;
        let extra = if use_overflow { 8 } else { inline_extents * extent_size };
        let total = fixed + extra;
        let mut buf = vec![0u8; total];
        let mut pos = 0;

        buf[pos..pos+8].copy_from_slice(&self.id.to_le_bytes()); pos += 8;
        buf[pos] = self.inode_type as u8; pos += 1;
        buf[pos] = self.flags; pos += 1;
        buf[pos] = INODE_CHECKSUM_MARKER; // @10: v4 format marker
        pos += 2; // remaining padding (marker byte + 1 pad)
        buf[pos..pos+4].copy_from_slice(&self.link_count.to_le_bytes()); pos += 4;
        buf[pos..pos+8].copy_from_slice(&self.size.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.created.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.modified.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.changed.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.accessed.to_le_bytes()); pos += 8;
        buf[pos..pos+4].copy_from_slice(&self.mode.to_le_bytes()); pos += 4;
        buf[pos..pos+4].copy_from_slice(&self.uid.to_le_bytes()); pos += 4;
        buf[pos..pos+4].copy_from_slice(&self.gid.to_le_bytes()); pos += 4;

        if use_overflow {
            let flagged = OVERFLOW_FLAG | (self.extents.len() as u32);
            buf[pos..pos+4].copy_from_slice(&flagged.to_le_bytes()); pos += 4;
        } else {
            buf[pos..pos+4].copy_from_slice(&(self.extents.len() as u32).to_le_bytes()); pos += 4;
        }

        buf[pos..pos+8].copy_from_slice(&self.xattr_tree_root.to_le_bytes()); pos += 8;
        // pos is now 80 — compute CRC32C over fixed fields [0..80)
        let crc = crc32c(&buf[0..80]);
        buf[pos..pos+4].copy_from_slice(&crc.to_le_bytes()); pos += 4;
        // pos is now 84

        if use_overflow {
            buf[pos..pos+8].copy_from_slice(&overflow_start.unwrap().to_le_bytes());
        } else {
            for ext in &self.extents {
                buf[pos..pos+8].copy_from_slice(&ext.start.to_le_bytes()); pos += 8;
                buf[pos..pos+8].copy_from_slice(&ext.count.to_le_bytes()); pos += 8;
            }
        }
        buf
    }

    /// Returns true if the serialized form needs overflow blocks.
    pub fn needs_overflow(&self) -> bool {
        self.extents.len() > MAX_INLINE_EXTENTS
    }

    /// Deserialize inode from bytes.
    /// If extents are in overflow blocks, returns inode with empty extents
    /// and the overflow block address in the second tuple element.
    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        Self::from_bytes_ext(data).map(|(inode, _)| inode)
    }

    pub fn from_bytes_ext(data: &[u8]) -> Result<(Self, Option<BlockAddress>), String> {
        if data.len() < 80 {
            return Err("inode data too short".into());
        }
        let mut pos = 0;

        let read_u64 = |d: &[u8], p: usize| -> u64 {
            u64::from_le_bytes([d[p], d[p+1], d[p+2], d[p+3], d[p+4], d[p+5], d[p+6], d[p+7]])
        };
        let read_u32 = |d: &[u8], p: usize| -> u32 {
            u32::from_le_bytes([d[p], d[p+1], d[p+2], d[p+3]])
        };

        // Detect v4 format: checksum marker at offset 10
        let has_checksum = data.len() >= 84 && data[10] == INODE_CHECKSUM_MARKER;

        let id = read_u64(data, pos); pos += 8;
        let itype = InodeType::from_u8(data[pos]).ok_or("invalid inode type")?;
        pos += 1;
        let flags = data[pos]; pos += 1;
        pos += 2; // padding (includes checksum marker byte in v4)
        let link_count = read_u32(data, pos); pos += 4;
        let size = read_u64(data, pos); pos += 8;
        let created = read_u64(data, pos); pos += 8;
        let modified = read_u64(data, pos); pos += 8;
        let changed = read_u64(data, pos); pos += 8;
        let accessed = read_u64(data, pos); pos += 8;
        let mode = read_u32(data, pos); pos += 4;
        let uid = read_u32(data, pos); pos += 4;
        let gid = read_u32(data, pos); pos += 4;
        let raw_num = read_u32(data, pos); pos += 4;
        let xattr_tree_root = read_u64(data, pos); pos += 8;
        // pos is now 80

        // v4 format: verify CRC32C and advance past checksum
        if has_checksum {
            let stored_crc = read_u32(data, 80);
            let computed_crc = crc32c(&data[0..80]);
            if stored_crc != computed_crc {
                return Err(format!(
                    "inode {} checksum mismatch: stored=0x{:08X} computed=0x{:08X}",
                    id, stored_crc, computed_crc
                ));
            }
            pos = 84; // skip CRC32C field
        }
        // v3 format: pos stays at 80, extents follow immediately

        let overflow = (raw_num & OVERFLOW_FLAG) != 0;

        let (extents, overflow_addr) = if overflow {
            // Extents stored in overflow blocks — read addr, caller loads them.
            if pos + 8 > data.len() {
                return Err("inode overflow addr truncated".into());
            }
            let addr = read_u64(data, pos);
            (Vec::new(), Some(addr))
        } else {
            let num_extents = raw_num as usize;
            // The loop below rejects a count that overruns the buffer, but the
            // reservation happens first: a corrupt count of 2^31 would ask for
            // 32 GB and abort. Cap it at what the remaining bytes can hold.
            let mut exts = Vec::with_capacity(num_extents.min(data.len().saturating_sub(pos) / 16));
            for _ in 0..num_extents {
                if pos + 16 > data.len() {
                    return Err("inode extent data truncated".into());
                }
                let start = read_u64(data, pos); pos += 8;
                let count = read_u64(data, pos); pos += 8;
                // A physical extent whose range wraps the address space cannot
                // come from any allocation; letting it through hands a bogus
                // count to the per-block loops in truncate_tail and
                // ref_all_blocks. The container-sized bound needs the device
                // block count — see `from_bytes_checked`.
                if start != 0 && start.checked_add(count).is_none() {
                    return Err(format!(
                        "inode {} extent wraps the address space: start={} count={}",
                        id, start, count));
                }
                exts.push(Extent { start, count });
            }
            (exts, None)
        };

        Ok((Inode {
            id, inode_type: itype, flags, size, link_count,
            created, modified, changed, accessed,
            mode, uid, gid, xattr_tree_root, extents,
        }, overflow_addr))
    }

    /// `from_bytes_ext` plus the container bound on the inline extents.
    ///
    /// Prefer this wherever the device block count is at hand: it is what
    /// stops a corrupt `count` from reaching `truncate_tail` — see
    /// `validate_extents`. Overflow extents are validated by
    /// `read_extent_overflow` when the caller loads the chain.
    pub fn from_bytes_checked(
        data: &[u8],
        total_blocks: u64,
    ) -> Result<(Self, Option<BlockAddress>), String> {
        let (inode, ov) = Self::from_bytes_ext(data)?;
        validate_extents(inode.inode_type, &inode.extents, total_blocks)
            .map_err(|e| format!("inode {}: {}", inode.id, e))?;
        Ok((inode, ov))
    }
}

/// Check if raw inode bytes have a v4 CRC32C checksum.
/// Returns `true` if the checksum marker is present, without verifying the checksum value.
pub fn inode_has_checksum(data: &[u8]) -> bool {
    data.len() >= 84 && data[10] == INODE_CHECKSUM_MARKER
}

/// Verify the CRC32C checksum of raw inode bytes.
/// Returns Ok(true) if checksum valid, Ok(false) if no checksum (v3), Err on mismatch.
pub fn verify_inode_crc(data: &[u8]) -> Result<bool, String> {
    if !inode_has_checksum(data) {
        return Ok(false); // v3 format, no checksum to verify
    }
    let stored = u32::from_le_bytes([data[80], data[81], data[82], data[83]]);
    let computed = crc32c(&data[0..80]);
    if stored != computed {
        let id = u64::from_le_bytes([data[0], data[1], data[2], data[3],
                                     data[4], data[5], data[6], data[7]]);
        Err(format!(
            "inode {} checksum mismatch: stored=0x{:08X} computed=0x{:08X}",
            id, stored, computed
        ))
    } else {
        Ok(true)
    }
}

#[cfg(test)]
#[path = "inode_test.rs"]
mod tests;
