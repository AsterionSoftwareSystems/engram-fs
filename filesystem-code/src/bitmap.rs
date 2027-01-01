/// Block allocation bitmap — tracks free/used state for every block.
///
/// Stored on-disk as a contiguous range of blocks within the container.
/// Each bit represents one block: 0 = free, 1 = used.
/// One bitmap block covers BLOCK_SIZE * 8 = 32768 blocks.

use crate::block::{Block, BlockAddress, BlockDevice, BlockError, BLOCK_SIZE, zero_block};

/// Number of block states tracked per bitmap block.
pub const BITS_PER_BITMAP_BLOCK: u64 = (BLOCK_SIZE as u64) * 8;

/// Calculate how many blocks the bitmap itself needs to cover `total_blocks`.
pub fn bitmap_blocks_needed(total_blocks: u64) -> u64 {
    (total_blocks + BITS_PER_BITMAP_BLOCK - 1) / BITS_PER_BITMAP_BLOCK
}

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum BitmapError {
    /// No free blocks available.
    NoFreeBlocks,
    /// Block address is outside the tracked range.
    OutOfRange { addr: BlockAddress, total: u64 },
    /// Attempted to free a block that is already free.
    AlreadyFree { addr: BlockAddress },
    /// Attempted to allocate a block that is already used.
    AlreadyUsed { addr: BlockAddress },
    /// Underlying block I/O error.
    BlockIo(BlockError),
}

impl std::fmt::Display for BitmapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BitmapError::NoFreeBlocks => write!(f, "no free blocks available"),
            BitmapError::OutOfRange { addr, total } => {
                write!(f, "block {} out of bitmap range (total: {})", addr, total)
            }
            BitmapError::AlreadyFree { addr } => {
                write!(f, "block {} is already free", addr)
            }
            BitmapError::AlreadyUsed { addr } => {
                write!(f, "block {} is already used", addr)
            }
            BitmapError::BlockIo(e) => write!(f, "bitmap I/O error: {}", e),
        }
    }
}

impl std::error::Error for BitmapError {}

impl From<BlockError> for BitmapError {
    fn from(e: BlockError) -> Self {
        BitmapError::BlockIo(e)
    }
}

// ── Bitmap ──────────────────────────────────────────────────────────

/// In-memory bitmap with on-disk persistence.
///
/// Loaded from the block device, modified in memory, flushed on demand.
/// Dirty tracking per bitmap block minimizes I/O on flush.
pub struct Bitmap {
    /// First block address on disk where this bitmap is stored.
    start_addr: BlockAddress,
    /// Total number of blocks this bitmap tracks.
    total_blocks: u64,
    /// Number of bitmap blocks on disk.
    bitmap_block_count: u64,
    /// In-memory copy of bitmap blocks.
    blocks: Vec<Block>,
    /// Dirty flag per bitmap block — true if modified since last flush.
    dirty: Vec<bool>,
    /// Cached count of free blocks (avoids full scan).
    free_count: u64,
    /// Hint: start next allocation scan from here (avoids O(used) scan).
    alloc_hint: u64,
}

impl Bitmap {
    /// Calculate which bitmap block and bit offset correspond to a given block address.
    fn bit_position(addr: BlockAddress) -> (usize, usize, u8) {
        let bitmap_index = (addr / BITS_PER_BITMAP_BLOCK) as usize;
        let bit_within = (addr % BITS_PER_BITMAP_BLOCK) as usize;
        let byte_index = bit_within / 8;
        let bit_offset = (bit_within % 8) as u8;
        (bitmap_index, byte_index, bit_offset)
    }

    /// Validate that a block address is within the tracked range.
    fn validate_addr(&self, addr: BlockAddress) -> Result<(), BitmapError> {
        if addr >= self.total_blocks {
            Err(BitmapError::OutOfRange {
                addr,
                total: self.total_blocks,
            })
        } else {
            Ok(())
        }
    }

    /// Count free bits across all bitmap blocks.
    fn count_all_free(blocks: &[Block], total_blocks: u64) -> u64 {
        let mut free = 0u64;
        for addr in 0..total_blocks {
            let (bi, byte_idx, bit_off) = Self::bit_position(addr);
            let used = (blocks[bi][byte_idx] >> bit_off) & 1 == 1;
            if !used {
                free += 1;
            }
        }
        free
    }

    /// Find the first free block in the bitmap. Used to initialize
    /// alloc_hint on load so first allocation is O(1) instead of O(used_blocks).
    fn find_first_free(blocks: &[Block], total_blocks: u64) -> Option<u64> {
        for addr in 0..total_blocks {
            let (bi, byte_idx, bit_off) = Self::bit_position(addr);
            if (blocks[bi][byte_idx] >> bit_off) & 1 == 0 {
                return Some(addr);
            }
        }
        None
    }

    /// Create a new bitmap in memory. All blocks start as free.
    /// `start_addr` is where the bitmap will be stored on disk.
    /// `total_blocks` is the number of blocks to track.
    pub fn new(start_addr: BlockAddress, total_blocks: u64) -> Self {
        let bitmap_block_count = bitmap_blocks_needed(total_blocks);
        let blocks = vec![zero_block(); bitmap_block_count as usize];
        let dirty = vec![true; bitmap_block_count as usize];
        Bitmap {
            start_addr,
            total_blocks,
            bitmap_block_count,
            blocks,
            dirty,
            free_count: total_blocks,
            alloc_hint: 0,
        }
    }

    /// Load bitmap from the block device.
    pub fn load(dev: &mut BlockDevice, start_addr: BlockAddress, total_blocks: u64) -> Result<Self, BitmapError> {
        let bitmap_block_count = bitmap_blocks_needed(total_blocks);
        let mut blocks = Vec::with_capacity(bitmap_block_count as usize);

        for i in 0..bitmap_block_count {
            let mut buf = zero_block();
            dev.read_block_plain(start_addr + i, &mut buf)?;
            blocks.push(buf);
        }

        let free_count = Self::count_all_free(&blocks, total_blocks);
        let dirty = vec![false; bitmap_block_count as usize];

        // Compute alloc_hint: find the first free block so we don't
        // scan through thousands of used blocks on first allocation.
        let alloc_hint = Self::find_first_free(&blocks, total_blocks).unwrap_or(0);

        Ok(Bitmap {
            start_addr,
            total_blocks,
            bitmap_block_count,
            blocks,
            dirty,
            free_count,
            alloc_hint,
        })
    }

    /// Flush dirty bitmap blocks to the device.
    pub fn flush(&mut self, dev: &mut BlockDevice) -> Result<(), BitmapError> {
        for i in 0..self.bitmap_block_count as usize {
            if self.dirty[i] {
                dev.write_block_plain(self.start_addr + i as u64, &self.blocks[i])?;
                self.dirty[i] = false;
            }
        }
        Ok(())
    }

    /// CRC32C over every bitmap block, in order.
    ///
    /// The blocks are already resident, so this costs a hash pass over the
    /// bitmap and nothing else. It is the only integrity signal the bitmap
    /// has: its blocks are dense bits with no room for a per-block footer.
    pub fn digest(&self) -> u32 {
        let mut hasher_input: Vec<u8> = Vec::with_capacity(self.blocks.len() * BLOCK_SIZE);
        for b in &self.blocks {
            hasher_input.extend_from_slice(b);
        }
        crate::checksum::crc32c(&hasher_input)
    }

    /// Where the bitmap itself lives on disk.
    pub fn start_addr(&self) -> BlockAddress {
        self.start_addr
    }

    /// Check if a block is free.
    pub fn is_free(&self, addr: BlockAddress) -> Result<bool, BitmapError> {
        self.validate_addr(addr)?;
        let (bi, byte_idx, bit_off) = Self::bit_position(addr);
        Ok((self.blocks[bi][byte_idx] >> bit_off) & 1 == 0)
    }

    /// Check if a block is used.
    pub fn is_used(&self, addr: BlockAddress) -> Result<bool, BitmapError> {
        Ok(!self.is_free(addr)?)
    }

    /// Mark a block as used. Fails if already used.
    pub fn set_used(&mut self, addr: BlockAddress) -> Result<(), BitmapError> {
        self.validate_addr(addr)?;
        let (bi, byte_idx, bit_off) = Self::bit_position(addr);
        if (self.blocks[bi][byte_idx] >> bit_off) & 1 == 1 {
            return Err(BitmapError::AlreadyUsed { addr });
        }
        self.blocks[bi][byte_idx] |= 1 << bit_off;
        self.dirty[bi] = true;
        self.free_count -= 1;
        Ok(())
    }

    /// Mark a block as free. Fails if already free.
    pub fn set_free(&mut self, addr: BlockAddress) -> Result<(), BitmapError> {
        self.validate_addr(addr)?;
        let (bi, byte_idx, bit_off) = Self::bit_position(addr);
        if (self.blocks[bi][byte_idx] >> bit_off) & 1 == 0 {
            return Err(BitmapError::AlreadyFree { addr });
        }
        self.blocks[bi][byte_idx] &= !(1 << bit_off);
        self.dirty[bi] = true;
        self.free_count += 1;
        // Pull hint back to reuse freed space sooner
        if addr < self.alloc_hint {
            self.alloc_hint = addr;
        }
        Ok(())
    }

    /// Find and allocate the first free block. Returns its address.
    /// Starts scanning from the last allocation point for O(1) amortized.
    pub fn alloc(&mut self) -> Result<BlockAddress, BitmapError> {
        if self.free_count == 0 {
            return Err(BitmapError::NoFreeBlocks);
        }
        // Scan from hint to end, then wrap around from 0 to hint.
        let start = self.alloc_hint;
        for offset in 0..self.total_blocks {
            let addr = (start + offset) % self.total_blocks;
            let (bi, byte_idx, bit_off) = Self::bit_position(addr);
            if (self.blocks[bi][byte_idx] >> bit_off) & 1 == 0 {
                self.blocks[bi][byte_idx] |= 1 << bit_off;
                self.dirty[bi] = true;
                self.free_count -= 1;
                self.alloc_hint = (addr + 1) % self.total_blocks;
                return Ok(addr);
            }
        }
        // Should not reach here if free_count > 0, but guard anyway.
        Err(BitmapError::NoFreeBlocks)
    }

    /// Number of free blocks.
    pub fn free_count(&self) -> u64 {
        self.free_count
    }

    /// Total number of blocks tracked.
    pub fn total_blocks(&self) -> u64 {
        self.total_blocks
    }

    /// Number of used blocks.
    pub fn used_count(&self) -> u64 {
        self.total_blocks - self.free_count
    }

    /// Number of on-disk blocks the bitmap occupies.
    pub fn bitmap_block_count(&self) -> u64 {
        self.bitmap_block_count
    }

    /// Allocate a single block within a specific chunk.
    ///
    /// Scans from `hint` (offset within the chunk) with wraparound.
    /// Returns `Ok(Some(addr))` on success, `Ok(None)` if the chunk is full.
    /// `chunk_start` and `chunk_blocks` define the chunk's address range.
    pub fn alloc_in_chunk(
        &mut self,
        chunk_start: u64,
        chunk_blocks: u64,
        hint: u32,
    ) -> Result<Option<BlockAddress>, BitmapError> {
        // Skip bytes that are entirely allocated instead of testing their bits
        // one at a time. The bit-at-a-time loop cost grew with how full the
        // chunk was — irrelevant while the allocator hopped between mostly
        // empty chunks, and a 40% throughput loss the moment it started filling
        // one chunk to completion, which is what keeps sequential writes
        // contiguous. Same result, same order of addresses.
        let mut offset = 0u64;
        while offset < chunk_blocks {
            let local = ((hint as u64) + offset) % chunk_blocks;
            let addr = chunk_start + local;
            if addr >= self.total_blocks {
                offset += 1;
                continue;
            }
            let (bi, byte_idx, bit_off) = Self::bit_position(addr);
            let byte = self.blocks[bi][byte_idx];

            // A full byte, entered at its first bit, with all eight blocks
            // still inside this chunk and inside the device: nothing to find
            // here. Anything else falls through to the per-bit test, so the
            // wrap-around and the tail stay exactly as they were.
            if byte == 0xFF
                && bit_off == 0
                && local + 8 <= chunk_blocks
                && addr + 8 <= self.total_blocks
            {
                offset += 8;
                continue;
            }

            if (byte >> bit_off) & 1 == 0 {
                self.blocks[bi][byte_idx] |= 1 << bit_off;
                self.dirty[bi] = true;
                self.free_count -= 1;
                return Ok(Some(addr));
            }
            offset += 1;
        }
        Ok(None)
    }

    /// Allocate a contiguous run of `count` free blocks within a chunk.
    ///
    /// Scans the range `[chunk_start .. chunk_start + chunk_blocks)` for a
    /// contiguous run. Returns `Ok(Some(start))` on success, `Ok(None)` if
    /// no such run exists within this chunk.
    pub fn alloc_contiguous_in_chunk(
        &mut self,
        chunk_start: u64,
        chunk_blocks: u64,
        count: u64,
    ) -> Result<Option<BlockAddress>, BitmapError> {
        if count == 0 || count > chunk_blocks {
            return Ok(None);
        }
        let chunk_end = (chunk_start + chunk_blocks).min(self.total_blocks);
        let mut run_start = chunk_start;
        let mut run_len: u64 = 0;

        for addr in chunk_start..chunk_end {
            let (bi, byte_idx, bit_off) = Self::bit_position(addr);
            let free = (self.blocks[bi][byte_idx] >> bit_off) & 1 == 0;
            if free {
                if run_len == 0 {
                    run_start = addr;
                }
                run_len += 1;
                if run_len == count {
                    for a in run_start..run_start + count {
                        let (bi2, by2, bo2) = Self::bit_position(a);
                        self.blocks[bi2][by2] |= 1 << bo2;
                        self.dirty[bi2] = true;
                    }
                    self.free_count -= count;
                    return Ok(Some(run_start));
                }
            } else {
                run_len = 0;
            }
        }
        Ok(None)
    }

    /// Count free blocks within a chunk range.
    ///
    /// Used by SpaceHerd to initialize free_counts from bitmap state.
    pub fn free_count_in_chunk(&self, chunk_start: u64, chunk_blocks: u64) -> u64 {
        let chunk_end = (chunk_start + chunk_blocks).min(self.total_blocks);
        let mut free = 0u64;
        for addr in chunk_start..chunk_end {
            let (bi, byte_idx, bit_off) = Self::bit_position(addr);
            if (self.blocks[bi][byte_idx] >> bit_off) & 1 == 0 {
                free += 1;
            }
        }
        free
    }

    /// Allocate a contiguous run of `count` free blocks.
    /// Returns the starting address of the run.
    /// Falls back: if exact run not found, returns None.
    pub fn alloc_contiguous(&mut self, count: u64) -> Result<Option<BlockAddress>, BitmapError> {
        if count == 0 {
            return Ok(None);
        }
        if count == 1 {
            return self.alloc().map(Some);
        }
        if self.free_count < count {
            return Ok(None);
        }

        let mut run_start: u64 = 0;
        let mut run_len: u64 = 0;

        for addr in 0..self.total_blocks {
            let (bi, byte_idx, bit_off) = Self::bit_position(addr);
            let free = (self.blocks[bi][byte_idx] >> bit_off) & 1 == 0;

            if free {
                if run_len == 0 {
                    run_start = addr;
                }
                run_len += 1;
                if run_len == count {
                    // Found! Mark all as used.
                    for a in run_start..run_start + count {
                        let (bi2, by2, bo2) = Self::bit_position(a);
                        self.blocks[bi2][by2] |= 1 << bo2;
                        self.dirty[bi2] = true;
                    }
                    self.free_count -= count;
                    return Ok(Some(run_start));
                }
            } else {
                run_len = 0;
            }
        }

        Ok(None)
    }
}

#[cfg(test)]
#[path = "bitmap_test.rs"]
mod tests;
