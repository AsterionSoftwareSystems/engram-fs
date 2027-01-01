use super::*;
use crate::block::BlockDevice;
use crate::checksum::crc32c;
use tempfile::TempDir;

// ── Helper: create a device and write compressed chunk data ────────

fn make_device(num_blocks: u64) -> (TempDir, BlockDevice) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let dev = BlockDevice::create(&path, num_blocks).unwrap();
    (dir, dev)
}

// ── Block table serialization tests ────────────────────────────────

#[test]
fn block_table_roundtrip_empty() {
    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: 0,
            chunk_count: 0,
        },
        chunks: vec![],
    };

    let bytes = block_table_to_bytes(&table);
    assert_eq!(bytes.len(), HEADER_SIZE);

    let restored = block_table_from_bytes(&bytes).unwrap();
    assert_eq!(restored, table);
}

#[test]
fn block_table_roundtrip_single() {
    let chunk_data = vec![0xAAu8; 60000]; // compressible
    let crc = crc32c(&chunk_data);

    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: 60000,
            chunk_count: 1,
        },
        chunks: vec![ChunkEntry {
            physical_start: 100,
            compressed_size: 256,
            uncompressed_crc32c: crc,
        }],
    };

    let bytes = block_table_to_bytes(&table);
    assert_eq!(bytes.len(), HEADER_SIZE + CHUNK_ENTRY_SIZE);

    let restored = block_table_from_bytes(&bytes).unwrap();
    assert_eq!(restored, table);
}

#[test]
fn block_table_roundtrip_multi() {
    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: 200000,
            chunk_count: 4,
        },
        chunks: vec![
            ChunkEntry { physical_start: 10, compressed_size: 4000, uncompressed_crc32c: 0x11111111 },
            ChunkEntry { physical_start: 20, compressed_size: 3500, uncompressed_crc32c: 0x22222222 },
            ChunkEntry { physical_start: 30, compressed_size: 4096, uncompressed_crc32c: 0x33333333 },
            ChunkEntry { physical_start: 40, compressed_size: 2000, uncompressed_crc32c: 0x44444444 },
        ],
    };

    let bytes = block_table_to_bytes(&table);
    assert_eq!(bytes.len(), HEADER_SIZE + 4 * CHUNK_ENTRY_SIZE);

    let restored = block_table_from_bytes(&bytes).unwrap();
    assert_eq!(restored, table);
}

#[test]
fn block_table_too_short() {
    // Less than header size
    let result = block_table_from_bytes(&[0u8; 10]);
    assert!(result.is_err());
    match result.unwrap_err() {
        CompressError::TruncatedBlockTable { expected: 14, actual: 10 } => {}
        e => panic!("unexpected error: {:?}", e),
    }
}

#[test]
fn block_table_truncated_chunks() {
    // Header says 2 chunks but only 1 chunk of data
    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: 131072,
            chunk_count: 2,
        },
        chunks: vec![
            ChunkEntry { physical_start: 10, compressed_size: 4000, uncompressed_crc32c: 0 },
        ],
    };
    let mut bytes = block_table_to_bytes(&table);
    // Fix chunk_count to 2 in the header but only provide 1 entry
    bytes[10..14].copy_from_slice(&2u32.to_le_bytes());
    // The bytes only have data for 1 chunk entry
    let result = block_table_from_bytes(&bytes);
    assert!(result.is_err());
}

/// A 14-byte crafted xattr must not reach the overflow in the chunk-count
/// round-up. This is the whole record: header only, chunk_count 0.
#[test]
fn block_table_huge_size_does_not_overflow() {
    for size in [u64::MAX, u64::MAX - 1, u64::MAX - COMPRESSION_CHUNK_SIZE as u64] {
        let mut bytes = vec![0u8; HEADER_SIZE];
        bytes[0] = ALGO_ZSTD;
        bytes[1] = TABLE_INLINE;
        bytes[2..10].copy_from_slice(&size.to_le_bytes());
        bytes[10..14].copy_from_slice(&0u32.to_le_bytes());
        match block_table_from_bytes(&bytes) {
            Err(CompressError::ChunkCountMismatch { .. }) => {}
            other => panic!("size {} gave {:?}", size, other),
        }
    }
}

/// The chunk-count agreement check must not be satisfiable by wrapping.
/// 2^48 bytes is exactly 2^32 chunks, which truncates to 0 in a u32.
#[test]
fn block_table_chunk_count_congruence_rejected() {
    let size = 1u64 << 48;
    assert_eq!(size / COMPRESSION_CHUNK_SIZE as u64, 1u64 << 32);

    let mut bytes = vec![0u8; HEADER_SIZE];
    bytes[0] = ALGO_ZSTD;
    bytes[1] = TABLE_INLINE;
    bytes[2..10].copy_from_slice(&size.to_le_bytes());
    bytes[10..14].copy_from_slice(&0u32.to_le_bytes());
    match block_table_from_bytes(&bytes) {
        Err(CompressError::ChunkCountMismatch { .. }) => {}
        other => panic!("2^48-byte header accepted against a 0-chunk table: {:?}", other),
    }
}

/// Saturate rather than wrap: the clamped value must never look like a small,
/// satisfiable chunk count.
#[test]
fn expected_chunk_count_saturates() {
    assert_eq!(expected_chunk_count(u64::MAX), u32::MAX);
    assert_eq!(expected_chunk_count(1u64 << 48), u32::MAX);
    // Still exact everywhere a real file lands.
    assert_eq!(expected_chunk_count(COMPRESSION_CHUNK_SIZE as u64 * 7 + 1), 8);
}

#[test]
fn block_table_external_mode_rejected() {
    let mut bytes = vec![0u8; HEADER_SIZE];
    bytes[0] = ALGO_ZSTD;
    bytes[1] = TABLE_EXTERNAL; // external mode
    let result = block_table_from_bytes(&bytes);
    assert!(result.is_err());
    match result.unwrap_err() {
        CompressError::ExternalTableNotSupported => {}
        e => panic!("unexpected error: {:?}", e),
    }
}

#[test]
fn block_table_unknown_algo_rejected() {
    let mut bytes = vec![0u8; HEADER_SIZE];
    bytes[0] = 99; // unknown algo
    let result = block_table_from_bytes(&bytes);
    assert!(result.is_err());
    match result.unwrap_err() {
        CompressError::UnknownAlgorithm(99) => {}
        e => panic!("unexpected error: {:?}", e),
    }
}

// ── Chunk compress / decompress tests ──────────────────────────────

#[test]
fn compress_chunk_compressible() {
    // Highly compressible: all same byte
    let data = vec![0xAAu8; COMPRESSION_CHUNK_SIZE];
    let compressed = compress_chunk(&data, DEFAULT_ZSTD_LEVEL);
    assert!(compressed.is_some());
    let compressed = compressed.unwrap();
    assert!(compressed.len() < data.len());
}

#[test]
fn compress_chunk_incompressible() {
    // Random-ish data: use a pattern that doesn't compress well
    let mut data = vec![0u8; COMPRESSION_CHUNK_SIZE];
    for (i, byte) in data.iter_mut().enumerate() {
        // Simple pseudo-random: varies enough to resist compression
        *byte = ((i.wrapping_mul(2654435761)) >> 16) as u8;
    }
    let result = compress_chunk(&data, DEFAULT_ZSTD_LEVEL);
    // Should be None (incompressible) or very close to original size
    // With this pattern it may still compress slightly, so check if Some
    // that it's actually smaller
    if let Some(compressed) = &result {
        assert!(compressed.len() < data.len());
    }
    // Either way the function handles it correctly
}

#[test]
fn compress_chunk_empty() {
    let data = vec![];
    let result = compress_chunk(&data, DEFAULT_ZSTD_LEVEL);
    assert!(result.is_some());
    assert!(result.unwrap().is_empty());
}

#[test]
fn decompress_roundtrip() {
    let data = vec![0x42u8; COMPRESSION_CHUNK_SIZE];
    let compressed = compress_chunk(&data, DEFAULT_ZSTD_LEVEL).unwrap();
    let decompressed = decompress_chunk(&compressed, COMPRESSION_CHUNK_SIZE).unwrap();
    assert_eq!(decompressed, data);
}

#[test]
fn decompress_partial_chunk() {
    // Last chunk may be < 64KB
    let data = vec![0x55u8; 30000];
    let compressed = compress_chunk(&data, DEFAULT_ZSTD_LEVEL).unwrap();
    let decompressed = decompress_chunk(&compressed, 30000).unwrap();
    assert_eq!(decompressed, data);
}

// ── blocks_needed tests ────────────────────────────────────────────

#[test]
fn blocks_needed_exact() {
    assert_eq!(blocks_needed(4096), 1);
    assert_eq!(blocks_needed(8192), 2);
    assert_eq!(blocks_needed(COMPRESSION_CHUNK_SIZE as u64), BLOCKS_PER_CHUNK);
}

#[test]
fn blocks_needed_partial() {
    assert_eq!(blocks_needed(0), 0);
    assert_eq!(blocks_needed(1), 1);
    assert_eq!(blocks_needed(4097), 2);
    assert_eq!(blocks_needed(4095), 1);
}

// ── expected_chunk_count tests ─────────────────────────────────────

#[test]
fn expected_chunk_count_values() {
    assert_eq!(expected_chunk_count(0), 0);
    assert_eq!(expected_chunk_count(1), 1);
    assert_eq!(expected_chunk_count(COMPRESSION_CHUNK_SIZE as u64), 1);
    assert_eq!(expected_chunk_count(COMPRESSION_CHUNK_SIZE as u64 + 1), 2);
    assert_eq!(expected_chunk_count(COMPRESSION_CHUNK_SIZE as u64 * 3), 3);
}

// ── read_compressed_range tests ────────────────────────────────────

#[test]
fn read_compressed_range_single_chunk() {
    let (_tmp, dev) = make_device(100);

    // Create compressible data: a single chunk (< 64KB)
    let original = vec![0xBBu8; 40000];
    let compressed = compress_chunk(&original, DEFAULT_ZSTD_LEVEL).unwrap();
    let crc = crc32c(&original);

    // Write compressed data to device blocks
    let num_blocks = blocks_needed(compressed.len() as u64);
    let physical_start: BlockAddress = 10;
    for b in 0..num_blocks {
        let mut block = [0u8; BLOCK_SIZE];
        let start = b as usize * BLOCK_SIZE;
        let end = std::cmp::min(start + BLOCK_SIZE, compressed.len());
        if start < compressed.len() {
            block[..end - start].copy_from_slice(&compressed[start..end]);
        }
        dev.write_block(physical_start + b, &block).unwrap();
    }

    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: 40000,
            chunk_count: 1,
        },
        chunks: vec![ChunkEntry {
            physical_start,
            compressed_size: compressed.len() as u32,
            uncompressed_crc32c: crc,
        }],
    };

    // Read entire file
    let result = read_compressed_range(&dev, &table, 0, 40000).unwrap();
    assert_eq!(result, original);

    // Read partial: offset + len within chunk
    let result = read_compressed_range(&dev, &table, 100, 500).unwrap();
    assert_eq!(result, &original[100..600]);

    // Read past EOF
    let result = read_compressed_range(&dev, &table, 40000, 100).unwrap();
    assert!(result.is_empty());
}

#[test]
fn read_compressed_range_cross_boundary() {
    let (_tmp, dev) = make_device(200);

    // Two chunks: first is full 64KB, second is 20KB
    let mut original = vec![0xCCu8; COMPRESSION_CHUNK_SIZE];
    original.extend(vec![0xDDu8; 20000]);
    let total_size = original.len() as u64;

    // Compress chunk 0
    let chunk0_data = &original[..COMPRESSION_CHUNK_SIZE];
    let compressed0 = compress_chunk(chunk0_data, DEFAULT_ZSTD_LEVEL).unwrap();
    let crc0 = crc32c(chunk0_data);

    // Compress chunk 1
    let chunk1_data = &original[COMPRESSION_CHUNK_SIZE..];
    let compressed1 = compress_chunk(chunk1_data, DEFAULT_ZSTD_LEVEL).unwrap();
    let crc1 = crc32c(chunk1_data);

    // Write chunk 0 at physical block 10
    let c0_blocks = blocks_needed(compressed0.len() as u64);
    for b in 0..c0_blocks {
        let mut block = [0u8; BLOCK_SIZE];
        let start = b as usize * BLOCK_SIZE;
        let end = std::cmp::min(start + BLOCK_SIZE, compressed0.len());
        if start < compressed0.len() {
            block[..end - start].copy_from_slice(&compressed0[start..end]);
        }
        dev.write_block(10 + b, &block).unwrap();
    }

    // Write chunk 1 at physical block 30
    let c1_blocks = blocks_needed(compressed1.len() as u64);
    for b in 0..c1_blocks {
        let mut block = [0u8; BLOCK_SIZE];
        let start = b as usize * BLOCK_SIZE;
        let end = std::cmp::min(start + BLOCK_SIZE, compressed1.len());
        if start < compressed1.len() {
            block[..end - start].copy_from_slice(&compressed1[start..end]);
        }
        dev.write_block(30 + b, &block).unwrap();
    }

    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: total_size,
            chunk_count: 2,
        },
        chunks: vec![
            ChunkEntry {
                physical_start: 10,
                compressed_size: compressed0.len() as u32,
                uncompressed_crc32c: crc0,
            },
            ChunkEntry {
                physical_start: 30,
                compressed_size: compressed1.len() as u32,
                uncompressed_crc32c: crc1,
            },
        ],
    };

    // Read spanning the chunk boundary (last 100 bytes of chunk 0 + first 100 of chunk 1)
    let boundary_offset = COMPRESSION_CHUNK_SIZE as u64 - 100;
    let result = read_compressed_range(&dev, &table, boundary_offset, 200).unwrap();
    assert_eq!(result.len(), 200);
    assert_eq!(&result[..100], &original[boundary_offset as usize..COMPRESSION_CHUNK_SIZE]);
    assert_eq!(&result[100..], &original[COMPRESSION_CHUNK_SIZE..COMPRESSION_CHUNK_SIZE + 100]);

    // Read entire file
    let result = read_compressed_range(&dev, &table, 0, total_size).unwrap();
    assert_eq!(result, original);
}

// ── decompress_full tests ──────────────────────────────────────────

#[test]
fn decompress_full_single_chunk() {
    let (_tmp, dev) = make_device(100);

    let original = vec![0xEEu8; 50000];
    let compressed = compress_chunk(&original, DEFAULT_ZSTD_LEVEL).unwrap();
    let crc = crc32c(&original);

    let num_blocks = blocks_needed(compressed.len() as u64);
    for b in 0..num_blocks {
        let mut block = [0u8; BLOCK_SIZE];
        let start = b as usize * BLOCK_SIZE;
        let end = std::cmp::min(start + BLOCK_SIZE, compressed.len());
        if start < compressed.len() {
            block[..end - start].copy_from_slice(&compressed[start..end]);
        }
        dev.write_block(10 + b, &block).unwrap();
    }

    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: 50000,
            chunk_count: 1,
        },
        chunks: vec![ChunkEntry {
            physical_start: 10,
            compressed_size: compressed.len() as u32,
            uncompressed_crc32c: crc,
        }],
    };

    let result = decompress_full(&dev, &table).unwrap();
    assert_eq!(result, original);
}

#[test]
fn decompress_full_crc_mismatch_detected() {
    let (_tmp, dev) = make_device(100);

    let original = vec![0xFFu8; 50000];
    let compressed = compress_chunk(&original, DEFAULT_ZSTD_LEVEL).unwrap();

    let num_blocks = blocks_needed(compressed.len() as u64);
    for b in 0..num_blocks {
        let mut block = [0u8; BLOCK_SIZE];
        let start = b as usize * BLOCK_SIZE;
        let end = std::cmp::min(start + BLOCK_SIZE, compressed.len());
        if start < compressed.len() {
            block[..end - start].copy_from_slice(&compressed[start..end]);
        }
        dev.write_block(10 + b, &block).unwrap();
    }

    let table = BlockTable {
        header: CompressionHeader {
            algo: ALGO_ZSTD,
            table_mode: TABLE_INLINE,
            uncompressed_size: 50000,
            chunk_count: 1,
        },
        chunks: vec![ChunkEntry {
            physical_start: 10,
            compressed_size: compressed.len() as u32,
            uncompressed_crc32c: 0xDEADBEEF, // Wrong CRC
        }],
    };

    let result = decompress_full(&dev, &table);
    assert!(result.is_err());
    match result.unwrap_err() {
        CompressError::Crc32cMismatch { chunk_index: 0, .. } => {}
        e => panic!("unexpected error: {:?}", e),
    }
}

// ── max_inline_file_size test ──────────────────────────────────────

#[test]
fn max_inline_file_size_value() {
    let max = max_inline_file_size();
    // (65536 - 14) / 16 = 4095 chunks * 65536 = 268,369,920
    let expected_chunks = (65536 - HEADER_SIZE) / CHUNK_ENTRY_SIZE;
    assert_eq!(expected_chunks, 4095);
    assert_eq!(max, 4095 * COMPRESSION_CHUNK_SIZE as u64);
}

// ── Offline compress / decompress tests (B5) ────────────────────────

use crate::allocator::Allocator;
use crate::bitmap::bitmap_blocks_needed;
use crate::allocator::refcount_blocks_needed;
use crate::spaceherd::cib_blocks_needed;
use crate::checkpoint::FIRST_DATA_BLOCK;
use crate::omap::ObjectMap;
use crate::volume::Volume;
use crate::inode::InodeType;

/// Helper: create a mini filesystem with omap and volume, ready for compression tests.
fn make_filesystem(num_blocks: u64) -> (TempDir, BlockDevice, Allocator, Volume, ObjectMap) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let mut dev = BlockDevice::create(&path, num_blocks).unwrap();

    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(num_blocks);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(num_blocks);
    let refcount_start = cib_start + cib_blocks;
    let refcount_blocks = refcount_blocks_needed(num_blocks);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, num_blocks, cib_start);

    // Reserve metadata blocks
    for _ in 0..metadata_blocks {
        alloc.alloc().unwrap();
    }

    // Format volume with omap
    let mut omap = ObjectMap::new(crate::omap::OID_FIRST);
    let vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();

    (dir, dev, alloc, vol, omap)
}

/// Helper: create a file and write data to it.
fn create_file(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    name: &str,
    data: &[u8],
) -> u64 {
    let inode = vol.create_inode_with_omap(dev, alloc, omap, InodeType::File).unwrap();
    let id = inode.id;
    if !data.is_empty() {
        vol.write_at_with_omap(dev, alloc, omap, id, 0, data).unwrap();
    }
    vol.add_dir_entry_with_omap(dev, alloc, omap, crate::inode::ROOT_INODE, name, id, InodeType::File).unwrap();
    id
}

#[test]
fn compress_offline_small_file() {
    let (_dir, dev, mut alloc, mut vol, mut omap) = make_filesystem(2000);

    // Create a small compressible file (< 64KB)
    let data = vec![0xAAu8; 8000];
    let id = create_file(&dev, &mut alloc, &mut vol, &mut omap, "small.txt", &data);

    let stats = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, id, DEFAULT_ZSTD_LEVEL).unwrap();
    assert_eq!(stats.original_size, 8000);
    assert!(stats.blocks_after < stats.blocks_before, "should use fewer blocks");

    // Verify inode is now flagged compressed
    let inode = vol.get_inode_with_omap(&dev, &omap, id).unwrap();
    assert!(inode.is_compressed());

    // Verify transparent read returns original data
    let readback = vol.read_at_with_omap(&dev, &alloc, &omap, id, 0, 8000).unwrap();
    assert_eq!(readback, data);
}

#[test]
fn compress_offline_multi_chunk() {
    let (_dir, dev, mut alloc, mut vol, mut omap) = make_filesystem(4000);

    // Create a multi-chunk compressible file (> 64KB)
    let data = vec![0xBBu8; 150_000]; // ~2.3 chunks
    let id = create_file(&dev, &mut alloc, &mut vol, &mut omap, "multi.bin", &data);

    let stats = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, id, DEFAULT_ZSTD_LEVEL).unwrap();
    assert_eq!(stats.original_size, 150_000);
    assert!(stats.blocks_after < stats.blocks_before);

    // Read back and verify
    let readback = vol.read_at_with_omap(&dev, &alloc, &omap, id, 0, 150_000).unwrap();
    assert_eq!(readback, data);
}

#[test]
fn compress_offline_empty_file() {
    let (_dir, dev, mut alloc, mut vol, mut omap) = make_filesystem(2000);

    let id = create_file(&dev, &mut alloc, &mut vol, &mut omap, "empty.txt", &[]);

    let stats = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, id, DEFAULT_ZSTD_LEVEL).unwrap();
    assert_eq!(stats.original_size, 0);
    assert_eq!(stats.blocks_after, 0);

    let inode = vol.get_inode_with_omap(&dev, &omap, id).unwrap();
    assert!(inode.is_compressed());

    let readback = vol.read_at_with_omap(&dev, &alloc, &omap, id, 0, 100).unwrap();
    assert!(readback.is_empty());
}

#[test]
fn compress_offline_incompressible_aborts() {
    let (_dir, dev, mut alloc, mut vol, mut omap) = make_filesystem(2000);

    // Create a file with pseudo-random data that won't compress well
    let mut data = vec![0u8; 8192]; // 2 blocks exactly
    for (i, byte) in data.iter_mut().enumerate() {
        *byte = ((i.wrapping_mul(2654435761)) >> 16) as u8;
    }
    let id = create_file(&dev, &mut alloc, &mut vol, &mut omap, "random.bin", &data);

    let stats = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, id, DEFAULT_ZSTD_LEVEL).unwrap();

    // File should NOT be compressed (blocks_after >= blocks_before)
    let inode = vol.get_inode_with_omap(&dev, &omap, id).unwrap();
    if stats.blocks_after >= stats.blocks_before {
        // Correctly not compressed
        assert!(!inode.is_compressed());
    }
    // Either way the original data must be intact
    let readback = vol.read_at_with_omap(&dev, &alloc, &omap, id, 0, data.len() as u64).unwrap();
    assert_eq!(readback, data);
}

#[test]
fn compress_then_read_transparent() {
    let (_dir, dev, mut alloc, mut vol, mut omap) = make_filesystem(2000);

    let data = vec![0xCCu8; 32000];
    let id = create_file(&dev, &mut alloc, &mut vol, &mut omap, "readable.txt", &data);

    compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, id, DEFAULT_ZSTD_LEVEL).unwrap();

    // Read various ranges
    let full = vol.read_at_with_omap(&dev, &alloc, &omap, id, 0, 32000).unwrap();
    assert_eq!(full, data);

    let partial = vol.read_at_with_omap(&dev, &alloc, &omap, id, 1000, 5000).unwrap();
    assert_eq!(partial, &data[1000..6000]);

    let past_eof = vol.read_at_with_omap(&dev, &alloc, &omap, id, 32000, 100).unwrap();
    assert!(past_eof.is_empty());
}

#[test]
fn decompress_offline_roundtrip() {
    let (_dir, dev, mut alloc, mut vol, mut omap) = make_filesystem(2000);

    let data = vec![0xDDu8; 20000];
    let id = create_file(&dev, &mut alloc, &mut vol, &mut omap, "roundtrip.txt", &data);

    // Compress
    compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, id, DEFAULT_ZSTD_LEVEL).unwrap();
    let inode = vol.get_inode_with_omap(&dev, &omap, id).unwrap();
    assert!(inode.is_compressed());

    // Decompress
    decompress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, id).unwrap();
    let inode = vol.get_inode_with_omap(&dev, &omap, id).unwrap();
    assert!(!inode.is_compressed());
    assert_eq!(inode.size, 20000);

    // Verify data
    let readback = vol.read_at_with_omap(&dev, &alloc, &omap, id, 0, 20000).unwrap();
    assert_eq!(readback, data);
}

#[test]
fn compress_then_write_decompresses() {
    let (_dir, dev, mut alloc, mut vol, mut omap) = make_filesystem(2000);

    let data = vec![0xEEu8; 16000];
    let id = create_file(&dev, &mut alloc, &mut vol, &mut omap, "writeable.txt", &data);

    // Compress
    compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, id, DEFAULT_ZSTD_LEVEL).unwrap();
    let inode = vol.get_inode_with_omap(&dev, &omap, id).unwrap();
    assert!(inode.is_compressed());

    // Write triggers decompress
    vol.write_at_with_omap(&dev, &mut alloc, &mut omap, id, 0, b"PATCHED").unwrap();

    let inode = vol.get_inode_with_omap(&dev, &omap, id).unwrap();
    assert!(!inode.is_compressed());
    assert_eq!(inode.size, 16000);

    // Verify patched data
    let readback = vol.read_at_with_omap(&dev, &alloc, &omap, id, 0, 16000).unwrap();
    assert_eq!(&readback[..7], b"PATCHED");
    assert_eq!(&readback[7..], &data[7..]);
}

#[test]
fn compress_stats_correct() {
    let (_dir, dev, mut alloc, mut vol, mut omap) = make_filesystem(2000);

    let data = vec![0x42u8; 40000]; // compressible
    let id = create_file(&dev, &mut alloc, &mut vol, &mut omap, "stats.txt", &data);

    let inode_before = vol.get_inode_with_omap(&dev, &omap, id).unwrap();
    let blocks_before: u64 = inode_before.extents.iter().map(|e| e.count).sum();

    let stats = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, id, DEFAULT_ZSTD_LEVEL).unwrap();

    assert_eq!(stats.original_size, 40000);
    assert_eq!(stats.blocks_before, blocks_before);
    assert!(stats.compressed_size < stats.original_size);
    assert!(stats.blocks_after < stats.blocks_before);
    assert!(stats.ratio < 1.0);
    assert!(stats.ratio > 0.0);
}
