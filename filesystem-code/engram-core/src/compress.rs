/// Transparent compression engine — 64KB chunk-based zstd compression.
///
/// Each file is divided into 64KB logical chunks (16 x 4KB blocks),
/// each compressed independently with zstd. Compression metadata
/// (block table) is stored as the xattr `engram.compression`.
///
/// Two table modes are defined:
///   TABLE_INLINE (0x00): block table entries stored directly in the xattr value.
///   TABLE_EXTERNAL (0x01): reserved for future use (not implemented in Sprint 10).

use crate::block::{BlockAddress, BlockDevice, BLOCK_SIZE};
use crate::checksum::crc32c;

// ── Constants ──────────────────────────────────────────────────────

/// Compression chunk size: 64KB (16 x 4KB blocks).
pub const COMPRESSION_CHUNK_SIZE: usize = 65536;

/// Number of 4KB blocks per compression chunk.
pub const BLOCKS_PER_CHUNK: u64 = (COMPRESSION_CHUNK_SIZE / BLOCK_SIZE) as u64;

/// Xattr name used to store the compression block table.
pub const COMPRESSION_XATTR_NAME: &str = "engram.compression";

/// Algorithm ID: zstd.
pub const ALGO_ZSTD: u8 = 1;

/// Default zstd compression level.
pub const DEFAULT_ZSTD_LEVEL: i32 = 3;

/// Table mode: entries stored inline in xattr value.
pub const TABLE_INLINE: u8 = 0x00;

/// Table mode: entries stored in external metadata blocks (reserved).
pub const TABLE_EXTERNAL: u8 = 0x01;

/// Size of CompressionHeader on disk (bytes).
const HEADER_SIZE: usize = 14;

/// Size of ChunkEntry on disk (bytes).
const CHUNK_ENTRY_SIZE: usize = 16;

// ── Errors ─────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum CompressError {
    /// Unknown or unsupported compression algorithm.
    UnknownAlgorithm(u8),
    /// External table mode not yet supported.
    ExternalTableNotSupported,
    /// Block table data is too short to parse.
    TruncatedBlockTable { expected: usize, actual: usize },
    /// Chunk count does not match expected from uncompressed size.
    ChunkCountMismatch { expected: u32, actual: u32 },
    /// A chunk's compressed_size is larger than a chunk can ever be.
    ChunkSizeInvalid { chunk_index: u32, compressed_size: u32 },
    /// A chunk's physical_start is out of device bounds.
    ChunkOutOfBounds { chunk_index: u32, physical_start: BlockAddress },
    /// Decompression produced wrong size.
    DecompressSizeMismatch { expected: usize, actual: usize },
    /// CRC32C mismatch on decompressed chunk data.
    Crc32cMismatch { chunk_index: u32, expected: u32, actual: u32 },
    /// Zstd compression/decompression error.
    Zstd(String),
    /// Block device I/O error.
    Io(String),
    /// File is too large for inline block table.
    FileTooLarge { size: u64, max: u64 },
    /// File is not compressed.
    NotCompressed,
    /// Compression xattr is missing.
    MissingXattr,
}

impl std::fmt::Display for CompressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompressError::UnknownAlgorithm(a) =>
                write!(f, "compress: unknown algorithm {}", a),
            CompressError::ExternalTableNotSupported =>
                write!(f, "compress: external table mode not yet supported"),
            CompressError::TruncatedBlockTable { expected, actual } =>
                write!(f, "compress: block table too short (expected {} bytes, got {})", expected, actual),
            CompressError::ChunkCountMismatch { expected, actual } =>
                write!(f, "compress: chunk count mismatch (expected {}, got {})", expected, actual),
            CompressError::ChunkSizeInvalid { chunk_index, compressed_size } =>
                write!(f, "compress: chunk {} compressed_size {} exceeds chunk size {}",
                       chunk_index, compressed_size, COMPRESSION_CHUNK_SIZE),
            CompressError::ChunkOutOfBounds { chunk_index, physical_start } =>
                write!(f, "compress: chunk {} physical_start {} out of bounds", chunk_index, physical_start),
            CompressError::DecompressSizeMismatch { expected, actual } =>
                write!(f, "compress: decompressed size mismatch (expected {}, got {})", expected, actual),
            CompressError::Crc32cMismatch { chunk_index, expected, actual } =>
                write!(f, "compress: chunk {} CRC32C mismatch (expected {:#010x}, got {:#010x})", chunk_index, expected, actual),
            CompressError::Zstd(e) =>
                write!(f, "compress: zstd: {}", e),
            CompressError::Io(e) =>
                write!(f, "compress: io: {}", e),
            CompressError::FileTooLarge { size, max } =>
                write!(f, "compress: file too large ({} bytes, max {})", size, max),
            CompressError::NotCompressed =>
                write!(f, "compress: file is not compressed"),
            CompressError::MissingXattr =>
                write!(f, "compress: compression xattr missing"),
        }
    }
}

impl std::error::Error for CompressError {}

// ── Types ──────────────────────────────────────────────────────────

/// Compression header stored at the start of the xattr value.
///
/// On-disk layout (14 bytes):
///   [0]      algo: u8
///   [1]      table_mode: u8
///   [2..10]  uncompressed_size: u64 LE
///   [10..14] chunk_count: u32 LE
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressionHeader {
    /// Compression algorithm (ALGO_ZSTD = 1).
    pub algo: u8,
    /// Table mode: TABLE_INLINE or TABLE_EXTERNAL.
    pub table_mode: u8,
    /// Original uncompressed file size in bytes.
    pub uncompressed_size: u64,
    /// Number of compressed chunks.
    pub chunk_count: u32,
}

/// Per-chunk metadata entry in the block table.
///
/// On-disk layout (16 bytes):
///   [0..8]   physical_start: u64 LE (BlockAddress)
///   [8..12]  compressed_size: u32 LE
///   [12..16] uncompressed_crc32c: u32 LE
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkEntry {
    /// First physical block address holding compressed data.
    pub physical_start: BlockAddress,
    /// Size of compressed data in bytes.
    pub compressed_size: u32,
    /// CRC32C of the uncompressed 64KB chunk data.
    pub uncompressed_crc32c: u32,
}

/// Complete block table: header + chunk entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockTable {
    pub header: CompressionHeader,
    pub chunks: Vec<ChunkEntry>,
}

/// Compression statistics returned by offline compress.
#[derive(Debug, Clone)]
pub struct CompressionStats {
    pub original_size: u64,
    pub compressed_size: u64,
    pub blocks_before: u64,
    pub blocks_after: u64,
    pub ratio: f64,
}

// ── Serialization ──────────────────────────────────────────────────

/// Serialize a block table to bytes (for xattr storage).
pub fn block_table_to_bytes(table: &BlockTable) -> Vec<u8> {
    let size = HEADER_SIZE + table.chunks.len() * CHUNK_ENTRY_SIZE;
    let mut buf = Vec::with_capacity(size);

    // Header
    buf.push(table.header.algo);
    buf.push(table.header.table_mode);
    buf.extend_from_slice(&table.header.uncompressed_size.to_le_bytes());
    buf.extend_from_slice(&table.header.chunk_count.to_le_bytes());

    // Chunk entries
    for chunk in &table.chunks {
        buf.extend_from_slice(&chunk.physical_start.to_le_bytes());
        buf.extend_from_slice(&chunk.compressed_size.to_le_bytes());
        buf.extend_from_slice(&chunk.uncompressed_crc32c.to_le_bytes());
    }

    buf
}

/// Deserialize a block table from bytes (from xattr value).
pub fn block_table_from_bytes(data: &[u8]) -> Result<BlockTable, CompressError> {
    if data.len() < HEADER_SIZE {
        return Err(CompressError::TruncatedBlockTable {
            expected: HEADER_SIZE,
            actual: data.len(),
        });
    }

    let algo = data[0];
    let table_mode = data[1];
    let uncompressed_size = u64::from_le_bytes(data[2..10].try_into().unwrap());
    let chunk_count = u32::from_le_bytes(data[10..14].try_into().unwrap());

    if algo != ALGO_ZSTD {
        return Err(CompressError::UnknownAlgorithm(algo));
    }
    if table_mode == TABLE_EXTERNAL {
        return Err(CompressError::ExternalTableNotSupported);
    }

    let expected_size = HEADER_SIZE + (chunk_count as usize) * CHUNK_ENTRY_SIZE;
    if data.len() < expected_size {
        return Err(CompressError::TruncatedBlockTable {
            expected: expected_size,
            actual: data.len(),
        });
    }

    // `uncompressed_size` is a bare u64 off disk and every reader uses it to
    // size a buffer — `decompress_full` reserved it outright, so a crafted
    // xattr claiming 2^63 bytes aborted the process before reading a block.
    // The chunk table is the only thing that bounds it: `chunk_count` chunks
    // can yield at most `chunk_count * COMPRESSION_CHUNK_SIZE` bytes, and the
    // writer always derives one from the other, so require exact agreement.
    // Compared in u64: a u32 comparison would accept any size whose chunk
    // count is congruent to `chunk_count` mod 2^32 (e.g. 2^48 bytes against a
    // zero-chunk table), leaving an unbounded `uncompressed_size` in a header
    // that every read path treats as the file length.
    let want_chunks = exact_chunk_count(uncompressed_size);
    if want_chunks != chunk_count as u64 {
        return Err(CompressError::ChunkCountMismatch {
            expected: expected_chunk_count(uncompressed_size),
            actual: chunk_count,
        });
    }

    let mut chunks = Vec::with_capacity(chunk_count as usize);
    for i in 0..chunk_count as usize {
        let off = HEADER_SIZE + i * CHUNK_ENTRY_SIZE;
        let physical_start = u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        let compressed_size = u32::from_le_bytes(data[off + 8..off + 12].try_into().unwrap());
        let uncompressed_crc32c = u32::from_le_bytes(data[off + 12..off + 16].try_into().unwrap());

        // A chunk is at most COMPRESSION_CHUNK_SIZE raw and compression only
        // wins when it shrinks, so this bound always holds for tables we
        // wrote. Without it, readers reserve compressed_size (up to 4 GiB)
        // and walk that many blocks per chunk.
        if compressed_size as usize > COMPRESSION_CHUNK_SIZE {
            return Err(CompressError::ChunkSizeInvalid {
                chunk_index: i as u32,
                compressed_size,
            });
        }

        chunks.push(ChunkEntry {
            physical_start,
            compressed_size,
            uncompressed_crc32c,
        });
    }

    Ok(BlockTable {
        header: CompressionHeader {
            algo,
            table_mode,
            uncompressed_size,
            chunk_count,
        },
        chunks,
    })
}

// ── Chunk compression / decompression ──────────────────────────────

/// Compress a chunk of data using zstd.
///
/// Returns `Some(compressed)` if compression is beneficial (smaller than input),
/// or `None` if the data is incompressible (compressed >= input size).
pub fn compress_chunk(data: &[u8], level: i32) -> Option<Vec<u8>> {
    if data.is_empty() {
        return Some(Vec::new());
    }
    match zstd::bulk::compress(data, level) {
        Ok(compressed) if compressed.len() < data.len() => Some(compressed),
        Ok(_) => None, // Incompressible
        Err(_) => None,
    }
}

/// Decompress a zstd-compressed chunk.
///
/// `max_output` is the expected decompressed size (typically COMPRESSION_CHUNK_SIZE
/// or less for the last chunk).
pub fn decompress_chunk(compressed: &[u8], max_output: usize) -> Result<Vec<u8>, CompressError> {
    if compressed.is_empty() {
        return Ok(Vec::new());
    }
    zstd::bulk::decompress(compressed, max_output)
        .map_err(|e| CompressError::Zstd(e.to_string()))
}

// ── Utility ────────────────────────────────────────────────────────

/// Calculate the number of 4KB blocks needed to store `byte_count` bytes.
pub fn blocks_needed(byte_count: u64) -> u64 {
    if byte_count == 0 {
        return 0;
    }
    (byte_count + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64
}

/// Calculate expected chunk count for a given uncompressed file size.
///
/// Saturates instead of truncating: a size whose true chunk count exceeds
/// `u32::MAX` has no valid table, and returning the wrapped low 32 bits would
/// let such a size pass an equality check against a small `chunk_count`.
pub fn expected_chunk_count(uncompressed_size: u64) -> u32 {
    exact_chunk_count(uncompressed_size).try_into().unwrap_or(u32::MAX)
}

/// `expected_chunk_count` without the u32 clamp, in u64.
///
/// The rounding-up form `(n + CHUNK - 1) / CHUNK` overflows for sizes within
/// one chunk of `u64::MAX`, and `uncompressed_size` is a bare u64 read off
/// disk — a crafted xattr reaching this reached a panic instead of a parse
/// error, on the live read path and inside fsck.
fn exact_chunk_count(uncompressed_size: u64) -> u64 {
    let whole = uncompressed_size / COMPRESSION_CHUNK_SIZE as u64;
    let partial = (uncompressed_size % COMPRESSION_CHUNK_SIZE as u64) != 0;
    whole + partial as u64
}

/// Upper bound on the bytes a chunk table can legitimately yield.
///
/// `header.uncompressed_size` is a disk value, and a `BlockTable` does not
/// always come through `block_table_from_bytes` (fsck and callers build one by
/// hand), so read paths clamp every reservation to this instead of trusting
/// the header.
fn table_capacity_bound(table: &BlockTable) -> u64 {
    (table.chunks.len() as u64).saturating_mul(COMPRESSION_CHUNK_SIZE as u64)
}

/// Reject a chunk whose `compressed_size` exceeds what a chunk can hold.
///
/// Readers reserve and then walk `compressed_size` worth of blocks; a u32 off
/// disk would otherwise buy a 4 GiB reservation and a million block reads.
fn check_chunk_size(index: usize, entry: &ChunkEntry) -> Result<(), CompressError> {
    if entry.compressed_size as usize > COMPRESSION_CHUNK_SIZE {
        return Err(CompressError::ChunkSizeInvalid {
            chunk_index: index as u32,
            compressed_size: entry.compressed_size,
        });
    }
    Ok(())
}

/// Maximum inline block table file size (with 16-byte ChunkEntry).
/// XATTR_VALUE_MAX = 65536, header = 14, entry = 16.
/// max_chunks = (65536 - 14) / 16 = 4095
/// max_size = 4095 * 65536 = 268,369,920 bytes (~255 MB)
pub fn max_inline_file_size() -> u64 {
    let max_chunks = (crate::xattr::XATTR_VALUE_MAX - HEADER_SIZE) / CHUNK_ENTRY_SIZE;
    max_chunks as u64 * COMPRESSION_CHUNK_SIZE as u64
}

// ── Read compressed range ──────────────────────────────────────────

/// Read a byte range from a compressed file, decompressing on the fly.
///
/// This is the core transparent read helper. It:
/// 1. Identifies which chunks overlap the requested range
/// 2. Reads and decompresses each relevant chunk
/// 3. Assembles the requested byte slice
pub fn read_compressed_range(
    dev: &BlockDevice,
    table: &BlockTable,
    offset: u64,
    len: u64,
) -> Result<Vec<u8>, CompressError> {
    let file_size = table.header.uncompressed_size;

    if offset >= file_size || len == 0 {
        return Ok(Vec::new());
    }

    // saturating: `len` reaches here straight from a read request.
    let effective_end = std::cmp::min(offset.saturating_add(len), file_size);
    let effective_len = effective_end - offset;

    let first_chunk = (offset / COMPRESSION_CHUNK_SIZE as u64) as usize;
    let last_chunk = ((effective_end - 1) / COMPRESSION_CHUNK_SIZE as u64) as usize;

    let mut result = Vec::with_capacity(
        std::cmp::min(effective_len, table_capacity_bound(table)) as usize);

    for ci in first_chunk..=last_chunk {
        if ci >= table.chunks.len() {
            break;
        }
        let entry = &table.chunks[ci];
        check_chunk_size(ci, entry)?;

        // Determine the uncompressed size of this chunk
        let chunk_start_offset = ci as u64 * COMPRESSION_CHUNK_SIZE as u64;
        let chunk_uncompressed_size = std::cmp::min(
            COMPRESSION_CHUNK_SIZE as u64,
            file_size.saturating_sub(chunk_start_offset),
        ) as usize;

        // Read physical blocks holding compressed data
        let num_blocks = blocks_needed(entry.compressed_size as u64);
        let mut compressed_data = Vec::with_capacity(num_blocks as usize * BLOCK_SIZE);
        for b in 0..num_blocks {
            let block_addr = entry.physical_start + b;
            let mut buf = [0u8; BLOCK_SIZE];
            dev.read_block(block_addr, &mut buf)
                .map_err(|e| CompressError::Io(format!("read block {}: {}", block_addr, e)))?;
            compressed_data.extend_from_slice(&buf);
        }
        // Truncate to actual compressed size
        compressed_data.truncate(entry.compressed_size as usize);

        // Decompress (or use raw if incompressible)
        let decompressed = if entry.compressed_size as usize == chunk_uncompressed_size {
            // Incompressible: stored raw
            compressed_data
        } else {
            decompress_chunk(&compressed_data, chunk_uncompressed_size)?
        };

        // Extract the portion of this chunk that overlaps the requested range
        let chunk_data_start = if ci == first_chunk {
            (offset - chunk_start_offset) as usize
        } else {
            0
        };
        let chunk_data_end = if ci == last_chunk {
            (effective_end - chunk_start_offset) as usize
        } else {
            decompressed.len()
        };

        let chunk_data_end = std::cmp::min(chunk_data_end, decompressed.len());
        if chunk_data_start < chunk_data_end {
            result.extend_from_slice(&decompressed[chunk_data_start..chunk_data_end]);
        }
    }

    Ok(result)
}

/// Decompress an entire compressed file, verifying per-chunk CRC32C.
///
/// Returns the full uncompressed file content.
pub fn decompress_full(
    dev: &BlockDevice,
    table: &BlockTable,
) -> Result<Vec<u8>, CompressError> {
    let file_size = table.header.uncompressed_size;
    if file_size == 0 {
        return Ok(Vec::new());
    }

    let mut result = Vec::with_capacity(
        std::cmp::min(file_size, table_capacity_bound(table)) as usize);

    for (ci, entry) in table.chunks.iter().enumerate() {
        check_chunk_size(ci, entry)?;
        let chunk_start_offset = ci as u64 * COMPRESSION_CHUNK_SIZE as u64;
        let chunk_uncompressed_size = std::cmp::min(
            COMPRESSION_CHUNK_SIZE as u64,
            file_size.saturating_sub(chunk_start_offset),
        ) as usize;

        // Read physical blocks
        let num_blocks = blocks_needed(entry.compressed_size as u64);
        let mut compressed_data = Vec::with_capacity(num_blocks as usize * BLOCK_SIZE);
        for b in 0..num_blocks {
            let block_addr = entry.physical_start + b;
            let mut buf = [0u8; BLOCK_SIZE];
            dev.read_block(block_addr, &mut buf)
                .map_err(|e| CompressError::Io(format!("read block {}: {}", block_addr, e)))?;
            compressed_data.extend_from_slice(&buf);
        }
        compressed_data.truncate(entry.compressed_size as usize);

        // Decompress (or raw if incompressible)
        let decompressed = if entry.compressed_size as usize == chunk_uncompressed_size {
            compressed_data
        } else {
            decompress_chunk(&compressed_data, chunk_uncompressed_size)?
        };

        // Verify per-chunk CRC32C
        let actual_crc = crc32c(&decompressed);
        if actual_crc != entry.uncompressed_crc32c {
            return Err(CompressError::Crc32cMismatch {
                chunk_index: ci as u32,
                expected: entry.uncompressed_crc32c,
                actual: actual_crc,
            });
        }

        result.extend_from_slice(&decompressed);
    }

    // Truncate to exact file size (last chunk may have padding)
    result.truncate(file_size as usize);
    Ok(result)
}

// ── Offline compress / decompress ──────────────────────────────────

/// Compress a file offline, replacing its uncompressed blocks with
/// zstd-compressed chunks and storing the block table as xattr.
///
/// Safety order: write new compressed blocks + update inode (flag + extents + xattr)
/// THEN free old uncompressed blocks. On crash → orphaned old blocks (fsck recoverable).
///
/// Returns `CompressionStats` on success, or error on failure.
/// If the compressed data is not smaller than the original, aborts
/// without modifying the file and returns `CompressionStats` with ratio ≥ 1.0.
pub fn compress_file_offline(
    dev: &BlockDevice,
    alloc: &mut crate::allocator::Allocator,
    vol: &mut crate::volume::Volume,
    omap: &mut crate::omap::ObjectMap,
    inode_id: u64,
    level: i32,
) -> Result<CompressionStats, CompressError> {
    use crate::inode::Extent;

    // 1. Verify: file exists, not already compressed, size within inline limit
    let inode = vol.get_inode_with_omap(dev, omap, inode_id)
        .map_err(|e| CompressError::Io(format!("get inode: {}", e)))?;
    if inode.is_compressed() {
        return Err(CompressError::Io("file is already compressed".into()));
    }
    if !inode.is_file() {
        return Err(CompressError::Io("not a regular file".into()));
    }
    // Encryption is applied at the Volume layer with the block address as XTS
    // tweak. This path reads raw blocks and re-places them at new addresses,
    // so it would compress ciphertext AND break the tweak — the file becomes
    // permanently unreadable. Refuse until compression is FEK-aware.
    if inode.is_encrypted() {
        return Err(CompressError::Io(
            "file is encrypted — offline compression would destroy it \
             (encryption and compression are not yet composable)".into()));
    }
    let max_size = max_inline_file_size();
    if inode.size > max_size {
        return Err(CompressError::FileTooLarge { size: inode.size, max: max_size });
    }
    if inode.size == 0 {
        // Empty file: just set the flag and store an empty block table
        let table = BlockTable {
            header: CompressionHeader {
                algo: ALGO_ZSTD,
                table_mode: TABLE_INLINE,
                uncompressed_size: 0,
                chunk_count: 0,
            },
            chunks: vec![],
        };
        let xattr_data = block_table_to_bytes(&table);
        vol.set_xattr_with_omap(dev, alloc, omap, inode_id, COMPRESSION_XATTR_NAME, &xattr_data, 0)
            .map_err(|e| CompressError::Io(format!("set xattr: {}", e)))?;
        let mut new_inode = vol.get_inode_with_omap(dev, omap, inode_id)
            .map_err(|e| CompressError::Io(format!("get inode: {}", e)))?;
        new_inode.set_compressed(true);
        vol.update_inode_with_omap(dev, alloc, omap, &new_inode)
            .map_err(|e| CompressError::Io(format!("update inode: {}", e)))?;
        return Ok(CompressionStats {
            original_size: 0,
            compressed_size: 0,
            blocks_before: 0,
            blocks_after: 0,
            ratio: 1.0,
        });
    }

    // 2. Read entire file uncompressed
    let data = vol.read_at_with_omap(dev, alloc, omap, inode_id, 0, inode.size)
        .map_err(|e| CompressError::Io(format!("read file: {}", e)))?;

    // 3. Divide into 64KB chunks, compress each
    let chunk_count = expected_chunk_count(inode.size);
    let mut compressed_chunks: Vec<Vec<u8>> = Vec::with_capacity(chunk_count as usize);
    let mut chunk_crcs: Vec<u32> = Vec::with_capacity(chunk_count as usize);

    for ci in 0..chunk_count as usize {
        let start = ci * COMPRESSION_CHUNK_SIZE;
        let end = std::cmp::min(start + COMPRESSION_CHUNK_SIZE, data.len());
        let chunk_data = &data[start..end];

        // Compute CRC32C of uncompressed chunk
        let crc = crc32c(chunk_data);
        chunk_crcs.push(crc);

        match compress_chunk(chunk_data, level) {
            Some(compressed) => compressed_chunks.push(compressed),
            None => {
                // Incompressible: store raw
                compressed_chunks.push(chunk_data.to_vec());
            }
        }
    }

    // 4. Check if compression is worthwhile
    let blocks_before: u64 = inode.extents.iter().map(|e| e.count).sum();
    let total_compressed_blocks: u64 = compressed_chunks.iter()
        .map(|c| blocks_needed(c.len() as u64))
        .sum();

    if total_compressed_blocks >= blocks_before {
        // Not worthwhile — return stats without modifying file
        return Ok(CompressionStats {
            original_size: inode.size,
            compressed_size: compressed_chunks.iter().map(|c| c.len() as u64).sum(),
            blocks_before,
            blocks_after: total_compressed_blocks,
            ratio: if blocks_before > 0 { total_compressed_blocks as f64 / blocks_before as f64 } else { 1.0 },
        });
    }

    // 5. Allocate blocks for compressed data and write them
    let mut chunk_entries: Vec<ChunkEntry> = Vec::with_capacity(chunk_count as usize);
    let sampling = vol.sampling_factor;

    for (ci, compressed) in compressed_chunks.iter().enumerate() {
        let num_blocks = blocks_needed(compressed.len() as u64);
        if num_blocks == 0 {
            // Empty chunk (shouldn't happen for non-empty file, but handle gracefully)
            chunk_entries.push(ChunkEntry {
                physical_start: 0,
                compressed_size: 0,
                uncompressed_crc32c: chunk_crcs[ci],
            });
            continue;
        }

        // Allocate and write blocks. The chunk table stores only
        // `physical_start` and readers assume `start..start+n` — but alloc()
        // gives NO contiguity guarantee. On a fragmented bitmap the run used
        // to break silently: the table then pointed into other files' blocks
        // and step 7 freed blocks this file never owned. Verify contiguity
        // and abort cleanly (compression is optional; corruption is not).
        let mut first_addr: BlockAddress = 0;
        let mut written: Vec<BlockAddress> = Vec::with_capacity(num_blocks as usize);
        for b in 0..num_blocks {
            let block_start = b as usize * BLOCK_SIZE;
            let block_end = std::cmp::min(block_start + BLOCK_SIZE, compressed.len());
            let mut block = crate::block::zero_block();
            block[..block_end - block_start].copy_from_slice(&compressed[block_start..block_end]);

            let addr = if b == 0 {
                crate::cow::alloc_and_write(dev, alloc, &block, sampling, vol.key_id())
            } else {
                // Prefer the block right after the previous one.
                crate::cow::alloc_and_write_near(dev, alloc, &block, sampling, written[b as usize - 1], vol.key_id())
            }.map_err(|e| CompressError::Io(format!("alloc_and_write: {}", e)))?;

            if b == 0 {
                first_addr = addr;
            } else if addr != first_addr + b {
                // Non-contiguous run: roll back this chunk's blocks and fail.
                let _ = alloc.unref_block(addr);
                for w in &written {
                    let _ = alloc.unref_block(*w);
                }
                return Err(CompressError::Io(format!(
                    "cannot allocate {} contiguous blocks for chunk {} (got {} after {}) — \
                     free space too fragmented; run defrag and retry",
                    num_blocks, ci, addr, first_addr + b - 1)));
            }
            written.push(addr);
        }

        chunk_entries.push(ChunkEntry {
            physical_start: first_addr,
            compressed_size: compressed.len() as u32,
            uncompressed_crc32c: chunk_crcs[ci],
        });
    }

    // 6. Build block table and store as xattr
    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: inode.size,
            chunk_count,
        },
        chunks: chunk_entries,
    };
    let xattr_data = block_table_to_bytes(&table);

    // Set compression xattr
    vol.set_xattr_with_omap(dev, alloc, omap, inode_id, COMPRESSION_XATTR_NAME, &xattr_data, 0)
        .map_err(|e| CompressError::Io(format!("set xattr: {}", e)))?;

    // Update inode: set compressed flag, update extents to point to compressed blocks
    let mut new_inode = vol.get_inode_with_omap(dev, omap, inode_id)
        .map_err(|e| CompressError::Io(format!("get inode: {}", e)))?;
    new_inode.set_compressed(true);

    // Build new extent list from compressed blocks
    new_inode.extents.clear();
    for entry in &table.chunks {
        let num_blocks = blocks_needed(entry.compressed_size as u64);
        if num_blocks > 0 {
            new_inode.extents.push(Extent {
                start: entry.physical_start,
                count: num_blocks,
            });
        }
    }

    vol.update_inode_with_omap(dev, alloc, omap, &new_inode)
        .map_err(|e| CompressError::Io(format!("update inode: {}", e)))?;

    // 7. Free old uncompressed blocks (after inode is updated — crash-safe order)
    //
    // The volume's own counter has to move with them. Every free here bypassed
    // Volume::release_block, so compressing a file left `used_blocks` claiming
    // the uncompressed footprint forever — and quota is enforced against that
    // number, so a volume that compresses its way to more free space ends up
    // refusing writes for space it is no longer using.
    let mut released = 0u64;
    for ext in &inode.extents {
        if ext.is_hole() { continue; } // holes own no physical blocks
        for b in 0..ext.count {
            let addr = ext.start + b;
            if let Ok(0) = alloc.unref_block(addr) {
                released += 1;
            }
        }
    }
    let gained: u64 = new_inode.extents.iter().filter(|e| !e.is_hole())
        .map(|e| e.count).sum();
    vol.record.used_blocks = vol.record.used_blocks
        .saturating_sub(released)
        .saturating_add(gained);

    let total_compressed_size: u64 = compressed_chunks.iter().map(|c| c.len() as u64).sum();
    Ok(CompressionStats {
        original_size: inode.size,
        compressed_size: total_compressed_size,
        blocks_before,
        blocks_after: total_compressed_blocks,
        ratio: if inode.size > 0 { total_compressed_size as f64 / inode.size as f64 } else { 1.0 },
    })
}

/// Decompress a compressed file offline, restoring it to uncompressed state.
///
/// This is the offline equivalent of `decompress_inode_with_omap` in volume.rs,
/// suitable for CLI use.
pub fn decompress_file_offline(
    dev: &BlockDevice,
    alloc: &mut crate::allocator::Allocator,
    vol: &mut crate::volume::Volume,
    omap: &mut crate::omap::ObjectMap,
    inode_id: u64,
) -> Result<(), CompressError> {
    use crate::inode::Extent;

    let inode = vol.get_inode_with_omap(dev, omap, inode_id)
        .map_err(|e| CompressError::Io(format!("get inode: {}", e)))?;

    if !inode.is_compressed() {
        return Err(CompressError::NotCompressed);
    }
    if inode.is_encrypted() {
        return Err(CompressError::Io(
            "file is encrypted — offline decompression is not FEK-aware".into()));
    }

    // Load block table from xattr
    let xattr_data = vol.get_xattr_with_omap(dev, omap, inode_id, COMPRESSION_XATTR_NAME)
        .map_err(|e| CompressError::Io(format!("get xattr: {}", e)))?;
    let xattr_data = xattr_data.ok_or(CompressError::MissingXattr)?;
    let table = block_table_from_bytes(&xattr_data)?;

    // Decompress all data (verifies per-chunk CRC32C)
    let uncompressed = decompress_full(dev, &table)?;

    // Reserve space up front — decompression grows the file, and freeing the
    // compressed blocks before writing (the old order) let an ENOSPC leave
    // the inode pointing at freed blocks.
    let new_blocks = (uncompressed.len() as u64 + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
    alloc.ensure_available(new_blocks + 8)
        .map_err(|e| CompressError::Io(format!("ensure space: {}", e)))?;

    // Write uncompressed data to new blocks
    let mut new_inode = inode.clone();
    new_inode.extents.clear();
    new_inode.set_compressed(false);
    new_inode.size = uncompressed.len() as u64;

    if !uncompressed.is_empty() {
        let bs = BLOCK_SIZE as u64;
        let total_blocks = (uncompressed.len() as u64 + bs - 1) / bs;
        let sampling = vol.sampling_factor;

        let mut block_addrs = Vec::with_capacity(total_blocks as usize);
        for i in 0..total_blocks as usize {
            let start = i * BLOCK_SIZE;
            let end = std::cmp::min(start + BLOCK_SIZE, uncompressed.len());
            let mut block = crate::block::zero_block();
            block[..end - start].copy_from_slice(&uncompressed[start..end]);
            let addr = crate::cow::alloc_and_write(dev, alloc, &block, sampling, vol.key_id())
                .map_err(|e| CompressError::Io(format!("alloc_and_write: {}", e)))?;
            block_addrs.push(addr);
        }

        // Build extent list
        let mut ext_start = block_addrs[0];
        let mut ext_count: u64 = 1;
        for i in 1..block_addrs.len() {
            if block_addrs[i] == ext_start + ext_count {
                ext_count += 1;
            } else {
                new_inode.extents.push(Extent { start: ext_start, count: ext_count });
                ext_start = block_addrs[i];
                ext_count = 1;
            }
        }
        new_inode.extents.push(Extent { start: ext_start, count: ext_count });
    }

    // Update inode (flag cleared, new extents)
    vol.update_inode_with_omap(dev, alloc, omap, &new_inode)
        .map_err(|e| CompressError::Io(format!("update inode: {}", e)))?;

    // Free old compressed blocks LAST — crash-safe order; failure only leaks.
    // The counter moves with them, for the same reason it does on the way in.
    let mut released = 0u64;
    for ext in &inode.extents {
        if ext.is_hole() { continue; }
        for b in 0..ext.count {
            if let Ok(0) = alloc.unref_block(ext.start + b) {
                released += 1;
            }
        }
    }
    let gained: u64 = new_inode.extents.iter().filter(|e| !e.is_hole())
        .map(|e| e.count).sum();
    vol.record.used_blocks = vol.record.used_blocks
        .saturating_sub(released)
        .saturating_add(gained);

    // Remove compression xattr
    let _ = vol.remove_xattr_with_omap(dev, alloc, omap, inode_id, COMPRESSION_XATTR_NAME);

    Ok(())
}

#[cfg(test)]
#[path = "compress_test.rs"]
mod tests;
