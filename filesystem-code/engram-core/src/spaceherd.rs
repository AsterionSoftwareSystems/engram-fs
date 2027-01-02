/// Chunk-based space herd — hierarchical index over the block bitmap.
///
/// Replaces flat linear scan with a two-tier allocation:
///   1. Scan ChunkInfo array (CIB) to find a chunk with free space — O(chunks).
///   2. Scan only that chunk's bitmap block — O(CHUNK_SIZE).
///
/// Each chunk covers exactly one bitmap block (32,768 blocks = 128MB at 4KB).
/// The CIB (Chunk Information Block) array is stored in dedicated blocks
/// referenced from the superblock.

use crate::block::{BlockAddress, BlockDevice, BlockError, BLOCK_SIZE, zero_block};
use crate::checksum::fletcher64;

/// Blocks per chunk. Matches `BITS_PER_BITMAP_BLOCK` (one bitmap block per chunk).
pub const CHUNK_SIZE: u64 = 32768;

/// On-disk size of a single ChunkInfo entry (bytes).
pub const CHUNK_INFO_SIZE: usize = 24;

/// Fletcher-64 checksum size (same as B-tree metadata).
const CHECKSUM_SIZE: usize = 8;

/// Usable bytes per CIB block (after Fletcher-64 footer).
const CIB_USABLE_SIZE: usize = BLOCK_SIZE - CHECKSUM_SIZE;

/// Maximum ChunkInfo entries per CIB block.
pub const ENTRIES_PER_CIB_BLOCK: usize = CIB_USABLE_SIZE / CHUNK_INFO_SIZE;

/// On-disk size of a single CabEntry (bytes).
pub const CAB_ENTRY_SIZE: usize = 16;

/// Maximum CabEntry entries per CAB block.
pub const ENTRIES_PER_CAB_BLOCK: usize = CIB_USABLE_SIZE / CAB_ENTRY_SIZE;

/// CAB activation threshold: CAB is only created when `cib_block_count` exceeds
/// this value. Below threshold, the flat CIB scan is used (fast enough).
/// 16 CIB blocks ≈ 2,720 chunks ≈ ~10.4 GB at 4KB blocks.
pub const CAB_THRESHOLD: u64 = 16;

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum SpaceHerdError {
    /// Underlying block I/O error.
    BlockIo(BlockError),
    /// CIB data is corrupt or truncated.
    CorruptCib(String),
}

impl std::fmt::Display for SpaceHerdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpaceHerdError::BlockIo(e) => write!(f, "spaceherd I/O error: {}", e),
            SpaceHerdError::CorruptCib(msg) => write!(f, "corrupt CIB: {}", msg),
        }
    }
}

impl From<BlockError> for SpaceHerdError {
    fn from(e: BlockError) -> Self {
        SpaceHerdError::BlockIo(e)
    }
}

// ── ChunkInfo ───────────────────────────────────────────────────────

/// Per-chunk metadata for fast allocation decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkInfo {
    /// First block address of this chunk (chunk_index * CHUNK_SIZE).
    pub addr: u64,
    /// Index of the bitmap block that covers this chunk.
    pub bitmap_block_index: u32,
    /// Number of free blocks in this chunk.
    pub free_count: u32,
    /// Total blocks in this chunk (< CHUNK_SIZE for the last chunk).
    pub block_count: u32,
    /// Allocation hint: offset within chunk to start scanning.
    pub alloc_hint: u32,
}

impl ChunkInfo {
    /// Serialize to 24 bytes (little-endian).
    pub fn to_bytes(&self) -> [u8; CHUNK_INFO_SIZE] {
        let mut buf = [0u8; CHUNK_INFO_SIZE];
        buf[0..8].copy_from_slice(&self.addr.to_le_bytes());
        buf[8..12].copy_from_slice(&self.bitmap_block_index.to_le_bytes());
        buf[12..16].copy_from_slice(&self.free_count.to_le_bytes());
        buf[16..20].copy_from_slice(&self.block_count.to_le_bytes());
        buf[20..24].copy_from_slice(&self.alloc_hint.to_le_bytes());
        buf
    }

    /// Deserialize from 24 bytes (little-endian).
    pub fn from_bytes(data: &[u8]) -> Result<Self, SpaceHerdError> {
        if data.len() < CHUNK_INFO_SIZE {
            return Err(SpaceHerdError::CorruptCib(
                format!("ChunkInfo too short: {} bytes", data.len()),
            ));
        }
        Ok(ChunkInfo {
            addr: u64::from_le_bytes(data[0..8].try_into().unwrap()),
            bitmap_block_index: u32::from_le_bytes(data[8..12].try_into().unwrap()),
            free_count: u32::from_le_bytes(data[12..16].try_into().unwrap()),
            block_count: u32::from_le_bytes(data[16..20].try_into().unwrap()),
            alloc_hint: u32::from_le_bytes(data[20..24].try_into().unwrap()),
        })
    }
}

// ── CabEntry ──────────────────────────────────────────────────────

/// Per-CIB-block summary for two-level CAB index.
///
/// Each CabEntry summarizes one CIB block: the physical address and
/// the total free count across all chunks stored in that CIB block.
/// SpaceHerd scans CAB entries first to pick the best CIB block,
/// then scans only that CIB block's chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CabEntry {
    /// Physical block address of the CIB block.
    pub cib_block_addr: BlockAddress,
    /// Total free blocks across all chunks in this CIB block.
    pub total_free: u64,
}

impl CabEntry {
    /// Serialize to 16 bytes (little-endian).
    pub fn to_bytes(&self) -> [u8; CAB_ENTRY_SIZE] {
        let mut buf = [0u8; CAB_ENTRY_SIZE];
        buf[0..8].copy_from_slice(&self.cib_block_addr.to_le_bytes());
        buf[8..16].copy_from_slice(&self.total_free.to_le_bytes());
        buf
    }

    /// Deserialize from 16 bytes (little-endian).
    pub fn from_bytes(data: &[u8]) -> Result<Self, SpaceHerdError> {
        if data.len() < CAB_ENTRY_SIZE {
            return Err(SpaceHerdError::CorruptCib(
                format!("CabEntry too short: {} bytes", data.len()),
            ));
        }
        Ok(CabEntry {
            cib_block_addr: u64::from_le_bytes(data[0..8].try_into().unwrap()),
            total_free: u64::from_le_bytes(data[8..16].try_into().unwrap()),
        })
    }
}

/// How many CAB blocks are needed to index `cib_blocks` CIB blocks.
/// Returns 0 if below the CAB threshold.
pub fn cab_blocks_needed(cib_blocks: u64) -> u64 {
    if cib_blocks <= CAB_THRESHOLD {
        return 0;
    }
    let per_block = ENTRIES_PER_CAB_BLOCK as u64;
    (cib_blocks + per_block - 1) / per_block
}

// ── SpaceHerd ──────────────────────────────────────────────────────

/// Chunk-based space herd — CIB index over the block bitmap.
pub struct SpaceHerd {
    /// Per-chunk metadata, indexed by chunk number.
    chunks: Vec<ChunkInfo>,
    /// Block address where CIB blocks start on disk.
    cib_start: BlockAddress,
    /// Number of CIB blocks on disk.
    cib_block_count: u64,
    /// CAB (CIB Address Block) entries — two-level index for large volumes.
    /// None when below CAB_THRESHOLD or cab_start == 0.
    cab_entries: Option<Vec<CabEntry>>,
    /// Block address where CAB blocks start on disk. 0 = no CAB.
    cab_start: BlockAddress,
    /// Number of CAB blocks on disk.
    cab_block_count: u64,
}

/// How many chunks are needed for `total_blocks` blocks.
pub fn chunk_count(total_blocks: u64) -> u64 {
    (total_blocks + CHUNK_SIZE - 1) / CHUNK_SIZE
}

/// How many CIB blocks are needed to store chunk metadata for `total_blocks`.
pub fn cib_blocks_needed(total_blocks: u64) -> u64 {
    let chunks = chunk_count(total_blocks);
    let per_block = ENTRIES_PER_CIB_BLOCK as u64;
    (chunks + per_block - 1) / per_block
}

impl SpaceHerd {
    /// Create a new SpaceHerd for a freshly formatted volume.
    ///
    /// All blocks are initially free (free_count = block_count per chunk).
    pub fn new(total_blocks: u64, cib_start: BlockAddress) -> Self {
        let n = chunk_count(total_blocks);
        let mut chunks = Vec::with_capacity(n as usize);
        for i in 0..n {
            let addr = i * CHUNK_SIZE;
            let block_count = if i == n - 1 {
                let remainder = total_blocks % CHUNK_SIZE;
                if remainder == 0 { CHUNK_SIZE as u32 } else { remainder as u32 }
            } else {
                CHUNK_SIZE as u32
            };
            chunks.push(ChunkInfo {
                addr,
                bitmap_block_index: i as u32,
                free_count: block_count,
                block_count,
                alloc_hint: 0,
            });
        }
        SpaceHerd {
            chunks,
            cib_start,
            cib_block_count: cib_blocks_needed(total_blocks),
            cab_entries: None,
            cab_start: 0,
            cab_block_count: 0,
        }
    }

    /// Load SpaceHerd from disk (reads CIB blocks).
    pub fn load(
        dev: &BlockDevice,
        cib_start: BlockAddress,
        total_blocks: u64,
    ) -> Result<Self, SpaceHerdError> {
        let n = chunk_count(total_blocks);
        let cib_blocks = cib_blocks_needed(total_blocks);
        let mut chunks = Vec::with_capacity(n as usize);
        let mut remaining = n;

        for blk_idx in 0..cib_blocks {
            let mut block = zero_block();
            dev.read_block_plain(cib_start + blk_idx, &mut block)?;

            // Verify Fletcher-64 checksum.
            let stored = u64::from_le_bytes(
                block[CIB_USABLE_SIZE..CIB_USABLE_SIZE + 8]
                    .try_into()
                    .unwrap(),
            );
            let computed = fletcher64(&block[..CIB_USABLE_SIZE]);
            if stored != computed {
                return Err(SpaceHerdError::CorruptCib(format!(
                    "CIB block {} checksum mismatch: stored={:#x}, computed={:#x}",
                    cib_start + blk_idx, stored, computed,
                )));
            }

            let entries_in_block = remaining.min(ENTRIES_PER_CIB_BLOCK as u64);
            for i in 0..entries_in_block {
                let offset = (i as usize) * CHUNK_INFO_SIZE;
                let ci = ChunkInfo::from_bytes(&block[offset..offset + CHUNK_INFO_SIZE])?;
                chunks.push(ci);
            }
            remaining -= entries_in_block;
        }

        Ok(SpaceHerd {
            chunks,
            cib_start,
            cib_block_count: cib_blocks,
            cab_entries: None,
            cab_start: 0,
            cab_block_count: 0,
        })
    }

    /// Flush CIB blocks (and CAB blocks if active) to disk with Fletcher-64 checksums.
    pub fn flush(&mut self, dev: &mut BlockDevice) -> Result<(), SpaceHerdError> {
        let mut chunk_idx = 0usize;
        for blk_idx in 0..self.cib_block_count {
            let mut block = zero_block();
            let entries_in_block = (self.chunks.len() - chunk_idx).min(ENTRIES_PER_CIB_BLOCK);

            for i in 0..entries_in_block {
                let offset = i * CHUNK_INFO_SIZE;
                let bytes = self.chunks[chunk_idx + i].to_bytes();
                block[offset..offset + CHUNK_INFO_SIZE].copy_from_slice(&bytes);
            }

            // Write Fletcher-64 checksum in footer.
            let checksum = fletcher64(&block[..CIB_USABLE_SIZE]);
            block[CIB_USABLE_SIZE..CIB_USABLE_SIZE + 8]
                .copy_from_slice(&checksum.to_le_bytes());

            dev.write_block_plain(self.cib_start + blk_idx, &block)?;
            chunk_idx += entries_in_block;
        }

        // Flush CAB if active: rebuild summaries from current chunks, then write.
        if self.cab_entries.is_some() {
            self.rebuild_cab_entries();
            self.flush_cab(dev)?;
        }

        Ok(())
    }

    /// Find the chunk with the most free space.
    /// Uses CAB-directed two-level search when CAB is active.
    /// Returns `None` if all chunks are full.
    pub fn best_chunk(&self) -> Option<usize> {
        if self.cab_entries.is_some() {
            return self.best_chunk_cab();
        }
        let mut best_idx = None;
        let mut best_free = 0u32;
        for (i, chunk) in self.chunks.iter().enumerate() {
            if chunk.free_count > best_free {
                best_free = chunk.free_count;
                best_idx = Some(i);
            }
        }
        best_idx
    }

    /// Flat scan for best chunk (no CAB).
    fn best_chunk_flat(&self) -> Option<usize> {
        let mut best_idx = None;
        let mut best_free = 0u32;
        for (i, chunk) in self.chunks.iter().enumerate() {
            if chunk.free_count > best_free {
                best_free = chunk.free_count;
                best_idx = Some(i);
            }
        }
        best_idx
    }

    /// Find a chunk with at least `count` free blocks.
    /// Uses CAB-directed search when CAB is active.
    /// Prefers the chunk with the highest free_count.
    pub fn chunk_for_contiguous(&self, count: u64) -> Option<usize> {
        if self.cab_entries.is_some() {
            return self.chunk_for_contiguous_cab(count);
        }
        let mut best_idx = None;
        let mut best_free = 0u32;
        for (i, chunk) in self.chunks.iter().enumerate() {
            if chunk.free_count >= count as u32 && chunk.free_count > best_free {
                best_free = chunk.free_count;
                best_idx = Some(i);
            }
        }
        best_idx
    }

    /// Get the chunk index for a given block address.
    pub fn chunk_of(&self, addr: BlockAddress) -> usize {
        (addr / CHUNK_SIZE) as usize
    }

    /// Update a chunk's free_count by a signed delta.
    /// Uses saturating arithmetic to prevent underflow/overflow.
    pub fn update_free_count(&mut self, chunk_index: usize, delta: i64) {
        let chunk = &mut self.chunks[chunk_index];
        if delta >= 0 {
            chunk.free_count = chunk.free_count.saturating_add(delta as u32)
                .min(chunk.block_count);
        } else {
            chunk.free_count = chunk.free_count.saturating_sub((-delta) as u32);
        }
    }

    /// Update a chunk's allocation hint.
    pub fn update_alloc_hint(&mut self, chunk_index: usize, hint: u32) {
        self.chunks[chunk_index].alloc_hint = hint;
    }

    /// Get a reference to a chunk by index.
    pub fn chunk(&self, index: usize) -> &ChunkInfo {
        &self.chunks[index]
    }

    /// Number of chunks.
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// Check if there are no chunks.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Resync free_counts from actual bitmap state.
    /// Called before CIB flush to ensure chunk metadata matches reality.
    /// Needed because B-tree insert_raw/delete_raw allocate/free bitmap
    /// blocks directly, bypassing spaceherd.update_free_count.
    pub fn resync_from_bitmap(&mut self, bitmap: &crate::bitmap::Bitmap) {
        for chunk in &mut self.chunks {
            let actual_free = bitmap.free_count_in_chunk(chunk.addr, chunk.block_count as u64);
            chunk.free_count = actual_free as u32;
        }
    }

    /// CIB start address on disk.
    pub fn cib_start(&self) -> BlockAddress {
        self.cib_start
    }

    /// Number of CIB blocks.
    pub fn cib_block_count(&self) -> u64 {
        self.cib_block_count
    }

    /// Total free blocks across all chunks.
    pub fn total_free(&self) -> u64 {
        self.chunks.iter().map(|c| c.free_count as u64).sum()
    }

    /// Iterator over chunks.
    pub fn chunks(&self) -> &[ChunkInfo] {
        &self.chunks
    }

    // ── CAB (CIB Address Block) support ─────────────────────────────

    /// Configure CAB for this SpaceHerd.
    ///
    /// Called during format when `cib_block_count > CAB_THRESHOLD`.
    /// Sets up CAB entries with initial summary data from chunks.
    pub fn setup_cab(&mut self, cab_start: BlockAddress, cab_block_count: u64) {
        self.cab_start = cab_start;
        self.cab_block_count = cab_block_count;
        self.rebuild_cab_entries();
    }

    /// Rebuild CAB entries from current chunk state.
    /// Each CAB entry summarizes one CIB block worth of chunks.
    fn rebuild_cab_entries(&mut self) {
        if self.cab_start == 0 || self.cab_block_count == 0 {
            self.cab_entries = None;
            return;
        }

        let entries_per_cib = ENTRIES_PER_CIB_BLOCK;
        let mut entries = Vec::with_capacity(self.cib_block_count as usize);

        for cib_idx in 0..self.cib_block_count {
            let chunk_start = (cib_idx as usize) * entries_per_cib;
            let chunk_end = ((cib_idx as usize + 1) * entries_per_cib).min(self.chunks.len());
            let total_free: u64 = self.chunks[chunk_start..chunk_end]
                .iter()
                .map(|c| c.free_count as u64)
                .sum();

            entries.push(CabEntry {
                cib_block_addr: self.cib_start + cib_idx,
                total_free,
            });
        }

        self.cab_entries = Some(entries);
    }

    /// Load CAB entries from disk.
    pub fn load_cab(
        &mut self,
        dev: &BlockDevice,
        cab_start: BlockAddress,
        cab_block_count: u64,
    ) -> Result<(), SpaceHerdError> {
        if cab_start == 0 || cab_block_count == 0 {
            self.cab_entries = None;
            self.cab_start = 0;
            self.cab_block_count = 0;
            return Ok(());
        }

        self.cab_start = cab_start;
        self.cab_block_count = cab_block_count;

        let mut entries = Vec::new();
        let mut remaining = self.cib_block_count; // one CAB entry per CIB block

        for blk_idx in 0..cab_block_count {
            let mut block = zero_block();
            dev.read_block_plain(cab_start + blk_idx, &mut block)?;

            // Verify Fletcher-64 checksum.
            let stored = u64::from_le_bytes(
                block[CIB_USABLE_SIZE..CIB_USABLE_SIZE + 8]
                    .try_into()
                    .unwrap(),
            );
            let computed = fletcher64(&block[..CIB_USABLE_SIZE]);
            if stored != computed {
                return Err(SpaceHerdError::CorruptCib(format!(
                    "CAB block {} checksum mismatch: stored={:#x}, computed={:#x}",
                    cab_start + blk_idx, stored, computed,
                )));
            }

            let entries_in_block = remaining.min(ENTRIES_PER_CAB_BLOCK as u64);
            for i in 0..entries_in_block {
                let offset = (i as usize) * CAB_ENTRY_SIZE;
                let entry = CabEntry::from_bytes(&block[offset..offset + CAB_ENTRY_SIZE])?;
                entries.push(entry);
            }
            remaining -= entries_in_block;
        }

        self.cab_entries = Some(entries);
        Ok(())
    }

    /// Flush CAB blocks to disk with Fletcher-64 checksums.
    fn flush_cab(&self, dev: &mut BlockDevice) -> Result<(), SpaceHerdError> {
        let entries = match &self.cab_entries {
            Some(e) => e,
            None => return Ok(()),
        };
        if self.cab_start == 0 || self.cab_block_count == 0 {
            return Ok(());
        }

        let mut entry_idx = 0usize;
        for blk_idx in 0..self.cab_block_count {
            let mut block = zero_block();
            let entries_in_block = (entries.len() - entry_idx).min(ENTRIES_PER_CAB_BLOCK);

            for i in 0..entries_in_block {
                let offset = i * CAB_ENTRY_SIZE;
                let bytes = entries[entry_idx + i].to_bytes();
                block[offset..offset + CAB_ENTRY_SIZE].copy_from_slice(&bytes);
            }

            // Write Fletcher-64 checksum in footer.
            let checksum = fletcher64(&block[..CIB_USABLE_SIZE]);
            block[CIB_USABLE_SIZE..CIB_USABLE_SIZE + 8]
                .copy_from_slice(&checksum.to_le_bytes());

            dev.write_block_plain(self.cab_start + blk_idx, &block)?;
            entry_idx += entries_in_block;
        }
        Ok(())
    }

    /// Find the best chunk using CAB-directed two-level search.
    ///
    /// Level 1: Scan CAB entries to find the CIB block with the most free space.
    /// Level 2: Scan only that CIB block's chunks to find the best individual chunk.
    ///
    /// Returns `None` if all chunks are full.
    fn best_chunk_cab(&self) -> Option<usize> {
        let entries = match &self.cab_entries {
            Some(e) => e,
            None => return self.best_chunk_flat(),
        };

        // Level 1: find the CIB block with the highest total_free.
        let mut best_cib_idx = None;
        let mut best_cib_free = 0u64;
        for (i, entry) in entries.iter().enumerate() {
            if entry.total_free > best_cib_free {
                best_cib_free = entry.total_free;
                best_cib_idx = Some(i);
            }
        }

        let cib_idx = best_cib_idx?;
        if best_cib_free == 0 {
            return None;
        }

        // Level 2: scan only the chunks in this CIB block.
        let chunk_start = cib_idx * ENTRIES_PER_CIB_BLOCK;
        let chunk_end = ((cib_idx + 1) * ENTRIES_PER_CIB_BLOCK).min(self.chunks.len());

        let mut best_idx = None;
        let mut best_free = 0u32;
        for i in chunk_start..chunk_end {
            if self.chunks[i].free_count > best_free {
                best_free = self.chunks[i].free_count;
                best_idx = Some(i);
            }
        }
        best_idx
    }

    /// Find a chunk with at least `count` free blocks using CAB-directed search.
    fn chunk_for_contiguous_cab(&self, count: u64) -> Option<usize> {
        let entries = match &self.cab_entries {
            Some(e) => e,
            None => {
                // Flat fallback
                let mut best_idx = None;
                let mut best_free = 0u32;
                for (i, chunk) in self.chunks.iter().enumerate() {
                    if chunk.free_count >= count as u32 && chunk.free_count > best_free {
                        best_free = chunk.free_count;
                        best_idx = Some(i);
                    }
                }
                return best_idx;
            }
        };

        // Level 1: find CIB blocks with enough total_free (rough filter).
        // Then scan only those CIB blocks' chunks for a suitable match.
        let mut best_idx = None;
        let mut best_free = 0u32;

        for (cib_idx, entry) in entries.iter().enumerate() {
            if (entry.total_free as u32) < count as u32 {
                continue; // skip CIB blocks that can't possibly have enough
            }

            let chunk_start = cib_idx * ENTRIES_PER_CIB_BLOCK;
            let chunk_end = ((cib_idx + 1) * ENTRIES_PER_CIB_BLOCK).min(self.chunks.len());

            for i in chunk_start..chunk_end {
                if self.chunks[i].free_count >= count as u32
                    && self.chunks[i].free_count > best_free
                {
                    best_free = self.chunks[i].free_count;
                    best_idx = Some(i);
                }
            }
        }
        best_idx
    }

    /// CAB start address on disk.
    pub fn cab_start(&self) -> BlockAddress {
        self.cab_start
    }

    /// Number of CAB blocks.
    pub fn cab_block_count(&self) -> u64 {
        self.cab_block_count
    }

    /// Whether CAB is active.
    pub fn has_cab(&self) -> bool {
        self.cab_entries.is_some()
    }

    /// Get CAB entries (for fsck validation).
    pub fn cab_entries(&self) -> Option<&[CabEntry]> {
        self.cab_entries.as_deref()
    }
}

#[cfg(test)]
#[path = "spaceherd_test.rs"]
mod tests;
