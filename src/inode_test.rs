use super::*;

#[test]
fn file_inode_roundtrip() {
    let mut inode = Inode::new_file(42);
    inode.size = 8192;
    inode.extents.push(Extent { start: 100, count: 2 });

    let bytes = inode.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();

    assert_eq!(restored.id, 42);
    assert!(restored.is_file());
    assert_eq!(restored.size, 8192);
    assert_eq!(restored.link_count, 1);
    assert_eq!(restored.extents.len(), 1);
    assert_eq!(restored.extents[0].start, 100);
    assert_eq!(restored.extents[0].count, 2);
}

#[test]
fn directory_inode_roundtrip() {
    let inode = Inode::new_directory(ROOT_INODE);
    let bytes = inode.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();

    assert_eq!(restored.id, ROOT_INODE);
    assert!(restored.is_dir());
    assert_eq!(restored.extents.len(), 0);
}

#[test]
fn multiple_extents() {
    let mut inode = Inode::new_file(10);
    inode.extents.push(Extent { start: 50, count: 3 });
    inode.extents.push(Extent { start: 200, count: 10 });
    inode.extents.push(Extent { start: 500, count: 1 });

    let bytes = inode.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();
    assert_eq!(restored.extents.len(), 3);
    assert_eq!(restored.extents[1].start, 200);
    assert_eq!(restored.extents[2].count, 1);
}

#[test]
fn truncated_data_fails() {
    let result = Inode::from_bytes(&[0u8; 10]);
    assert!(result.is_err());
}

#[test]
fn inode_v2_roundtrip_mode_uid_gid() {
    let inode = Inode::new_file_with(99, 0o755, 1000, 2000);
    let bytes = inode.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();

    assert_eq!(restored.id, 99);
    assert!(restored.is_file());
    assert_eq!(restored.mode, 0o755);
    assert_eq!(restored.uid, 1000);
    assert_eq!(restored.gid, 2000);
    assert_eq!(restored.link_count, 1);
}

#[test]
fn inode_v2_directory_mode_uid_gid() {
    let inode = Inode::new_directory_with(10, 0o700, 0, 0);
    let bytes = inode.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();

    assert_eq!(restored.id, 10);
    assert!(restored.is_dir());
    assert_eq!(restored.mode, 0o700);
    assert_eq!(restored.uid, 0);
    assert_eq!(restored.gid, 0);
}

#[test]
fn inode_v2_default_permissions() {
    // new_file() should default to 0o644
    let file = Inode::new_file(1);
    assert_eq!(file.mode, 0o644);

    // new_directory() should default to 0o755
    let dir = Inode::new_directory(2);
    assert_eq!(dir.mode, 0o755);
}

#[test]
fn inode_v3_xattr_tree_root_default() {
    let file = Inode::new_file(1);
    assert_eq!(file.xattr_tree_root, 0);

    let dir = Inode::new_directory(2);
    assert_eq!(dir.xattr_tree_root, 0);

    let sym = Inode::new_symlink(3, 0, 0);
    assert_eq!(sym.xattr_tree_root, 0);
}

#[test]
fn inode_v3_xattr_tree_root_roundtrip() {
    let mut inode = Inode::new_file_with(42, 0o644, 1000, 1000);
    inode.xattr_tree_root = 12345;
    inode.extents.push(Extent { start: 100, count: 2 });

    let bytes = inode.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();

    assert_eq!(restored.id, 42);
    assert_eq!(restored.xattr_tree_root, 12345);
    assert_eq!(restored.mode, 0o644);
    assert_eq!(restored.extents.len(), 1);
    assert_eq!(restored.extents[0].start, 100);
}

// ── Inode flags tests (B1: Sprint 10 Compression) ──────────────────

#[test]
fn inode_flags_default_zero() {
    let file = Inode::new_file(1);
    assert_eq!(file.flags, 0);
    assert!(!file.is_compressed());

    let dir = Inode::new_directory(2);
    assert_eq!(dir.flags, 0);

    let sym = Inode::new_symlink(3, 0, 0);
    assert_eq!(sym.flags, 0);
}

#[test]
fn inode_flags_roundtrip() {
    let mut inode = Inode::new_file(42);
    inode.flags = INODE_FLAG_COMPRESSED;
    inode.extents.push(Extent { start: 100, count: 2 });

    let bytes = inode.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();

    assert_eq!(restored.flags, INODE_FLAG_COMPRESSED);
    assert!(restored.is_compressed());
    assert_eq!(restored.id, 42);
    assert_eq!(restored.extents.len(), 1);
}

#[test]
fn inode_is_compressed_helper() {
    let mut inode = Inode::new_file(1);
    assert!(!inode.is_compressed());

    inode.flags = INODE_FLAG_COMPRESSED;
    assert!(inode.is_compressed());

    inode.flags = INODE_FLAG_COMPRESSED | INODE_FLAG_CLONE_HINT;
    assert!(inode.is_compressed());

    inode.flags = INODE_FLAG_CLONE_HINT;
    assert!(!inode.is_compressed());
}

#[test]
fn inode_set_compressed_roundtrip() {
    let mut inode = Inode::new_file(10);
    inode.set_compressed(true);
    assert!(inode.is_compressed());
    assert_eq!(inode.flags, INODE_FLAG_COMPRESSED);

    let bytes = inode.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();
    assert!(restored.is_compressed());

    let mut restored = restored;
    restored.set_compressed(false);
    assert!(!restored.is_compressed());
    assert_eq!(restored.flags, 0);
}

#[test]
fn inode_flags_backward_compat() {
    // Simulate old-format bytes: flags byte at offset 9 is 0 (was padding).
    let old_inode = Inode::new_file(99);
    let bytes = old_inode.to_bytes();
    // Verify offset 9 is 0 in old-style inode.
    assert_eq!(bytes[9], 0);

    let restored = Inode::from_bytes(&bytes).unwrap();
    assert_eq!(restored.flags, 0);
    assert!(!restored.is_compressed());
}

#[test]
fn inode_multiple_flags_preserved() {
    let mut inode = Inode::new_file(5);
    // Set multiple flags (some reserved) — all must survive roundtrip.
    inode.flags = INODE_FLAG_COMPRESSED | INODE_FLAG_EXTERNAL_TABLE | INODE_FLAG_ENCRYPTED | INODE_FLAG_CLONE_HINT;
    assert_eq!(inode.flags, 0x0F);

    let bytes = inode.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();
    assert_eq!(restored.flags, 0x0F);
    assert!(restored.is_compressed());
}

#[test]
fn inode_flags_no_affect_on_dir() {
    let mut dir = Inode::new_directory(1);
    dir.flags = INODE_FLAG_COMPRESSED; // unusual, but flags must still roundtrip

    let bytes = dir.to_bytes();
    let restored = Inode::from_bytes(&bytes).unwrap();
    assert!(restored.is_dir());
    assert_eq!(restored.flags, INODE_FLAG_COMPRESSED);
}

#[test]
fn replace_block_out_of_range_returns_error() {
    let mut inode = Inode::new_file(1);
    inode.extents.push(Extent { start: 100, count: 2 });
    // Block 0 and 1 exist, block 5 does not.
    assert!(inode.replace_block(0, 200).is_ok());
    assert!(inode.replace_block(1, 201).is_ok());
    let err = inode.replace_block(5, 300);
    assert!(err.is_err());
    assert!(err.unwrap_err().contains("out of range"));
}

#[test]
fn replace_block_empty_inode_returns_error() {
    let mut inode = Inode::new_file(1);
    // No extents → any logical block is out of range.
    let err = inode.replace_block(0, 100);
    assert!(err.is_err());
    assert!(err.unwrap_err().contains("out of range"));
}

// ── resolve_block_range tests ──────────────────────────────────────

#[test]
fn resolve_block_range_single_extent() {
    let mut inode = Inode::new_file(1);
    inode.extents.push(Extent { start: 100, count: 8 });
    let runs = inode.resolve_block_range(0, 8);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0], (100, 8));
}

#[test]
fn resolve_block_range_multi_extent() {
    let mut inode = Inode::new_file(1);
    // 3 non-contiguous extents: [100..103], [200..202], [300..304]
    inode.extents.push(Extent { start: 100, count: 3 });
    inode.extents.push(Extent { start: 200, count: 2 });
    inode.extents.push(Extent { start: 300, count: 4 });
    // Total: 9 blocks. Resolve all.
    let runs = inode.resolve_block_range(0, 9);
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0], (100, 3));
    assert_eq!(runs[1], (200, 2));
    assert_eq!(runs[2], (300, 4));
}

#[test]
fn resolve_block_range_partial() {
    let mut inode = Inode::new_file(1);
    inode.extents.push(Extent { start: 100, count: 10 });
    // Resolve blocks 3..7 (4 blocks in the middle).
    let runs = inode.resolve_block_range(3, 4);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0], (103, 4));
}

#[test]
fn resolve_block_range_beyond_eof() {
    let mut inode = Inode::new_file(1);
    inode.extents.push(Extent { start: 100, count: 5 });
    // Request 10 blocks starting at 3 — only 2 available (blocks 3,4).
    let runs = inode.resolve_block_range(3, 10);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0], (103, 2));
}

#[test]
fn resolve_block_range_cross_extent_boundary() {
    let mut inode = Inode::new_file(1);
    inode.extents.push(Extent { start: 100, count: 4 });
    inode.extents.push(Extent { start: 200, count: 4 });
    // Resolve blocks 2..6 (spans both extents).
    let runs = inode.resolve_block_range(2, 4);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0], (102, 2)); // last 2 blocks of first extent
    assert_eq!(runs[1], (200, 2)); // first 2 blocks of second extent
}

#[test]
fn resolve_block_range_contiguous_extents_merge() {
    let mut inode = Inode::new_file(1);
    // Two extents that are physically contiguous: [100..103] [103..106]
    inode.extents.push(Extent { start: 100, count: 3 });
    inode.extents.push(Extent { start: 103, count: 3 });
    let runs = inode.resolve_block_range(0, 6);
    // Should merge into a single run since addresses are contiguous.
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0], (100, 6));
}

#[test]
fn resolve_block_range_empty() {
    let mut inode = Inode::new_file(1);
    inode.extents.push(Extent { start: 100, count: 5 });
    // Zero count → empty.
    assert!(inode.resolve_block_range(0, 0).is_empty());
    // Start beyond total → empty.
    assert!(inode.resolve_block_range(10, 5).is_empty());
    // No extents → empty.
    let empty = Inode::new_file(2);
    assert!(empty.resolve_block_range(0, 5).is_empty());
}

// ── replace_blocks / merge_all_extents tests ───────────────────────

#[test]
fn replace_blocks_single_extent() {
    let mut inode = Inode::new_file(1);
    // 10-block extent: blocks 0..9 at phys 100..109
    inode.extents.push(Extent { start: 100, count: 10 });

    // Replace blocks 2, 5, 8 with new addresses.
    let repls = vec![(2, 500), (5, 600), (8, 700)];
    inode.replace_blocks(&repls).unwrap();

    // Verify the logical→physical mapping.
    assert_eq!(inode.resolve_block(0), Some(100));
    assert_eq!(inode.resolve_block(1), Some(101));
    assert_eq!(inode.resolve_block(2), Some(500));
    assert_eq!(inode.resolve_block(3), Some(103));
    assert_eq!(inode.resolve_block(4), Some(104));
    assert_eq!(inode.resolve_block(5), Some(600));
    assert_eq!(inode.resolve_block(6), Some(106));
    assert_eq!(inode.resolve_block(7), Some(107));
    assert_eq!(inode.resolve_block(8), Some(700));
    assert_eq!(inode.resolve_block(9), Some(109));
    assert_eq!(inode.total_blocks(), 10);
}

#[test]
fn replace_blocks_multi_extent() {
    let mut inode = Inode::new_file(1);
    // Two extents: [100..103] (4 blocks) + [200..202] (3 blocks)
    inode.extents.push(Extent { start: 100, count: 4 });
    inode.extents.push(Extent { start: 200, count: 3 });

    // Replace blocks 1 (in first extent) and 5 (in second extent).
    let repls = vec![(1, 500), (5, 600)];
    inode.replace_blocks(&repls).unwrap();

    assert_eq!(inode.resolve_block(0), Some(100));
    assert_eq!(inode.resolve_block(1), Some(500));
    assert_eq!(inode.resolve_block(2), Some(102));
    assert_eq!(inode.resolve_block(3), Some(103));
    assert_eq!(inode.resolve_block(4), Some(200));
    assert_eq!(inode.resolve_block(5), Some(600));
    assert_eq!(inode.resolve_block(6), Some(202));
    assert_eq!(inode.total_blocks(), 7);
}

#[test]
fn replace_blocks_no_change() {
    let mut inode = Inode::new_file(1);
    inode.extents.push(Extent { start: 100, count: 5 });
    let _orig_extents = inode.extents.clone();

    // "Replace" with the same addresses — should be a no-op (extents unchanged).
    let repls = vec![(1, 101), (3, 103)];
    inode.replace_blocks(&repls).unwrap();

    // After merge_all_extents, should reconstruct the original single extent.
    assert_eq!(inode.extents.len(), 1);
    assert_eq!(inode.extents[0].start, 100);
    assert_eq!(inode.extents[0].count, 5);
}

#[test]
fn replace_blocks_empty() {
    let mut inode = Inode::new_file(1);
    inode.extents.push(Extent { start: 100, count: 5 });

    // Empty replacements → no-op.
    inode.replace_blocks(&[]).unwrap();
    assert_eq!(inode.extents.len(), 1);
    assert_eq!(inode.extents[0], Extent { start: 100, count: 5 });
}

#[test]
fn merge_all_extents_coalesces() {
    let mut inode = Inode::new_file(1);
    // Manually create fragmented but physically contiguous extents.
    inode.extents.push(Extent { start: 100, count: 1 });
    inode.extents.push(Extent { start: 101, count: 1 });
    inode.extents.push(Extent { start: 102, count: 3 });
    inode.extents.push(Extent { start: 200, count: 2 }); // gap
    inode.extents.push(Extent { start: 202, count: 1 });

    // After replace_blocks with no actual changes, merge should coalesce.
    inode.replace_blocks(&[]).unwrap(); // triggers merge_all_extents internally (empty = no-op, but let's call merge directly)
    // Actually, empty replacements returns early. Let's use a dummy replacement at block 0.
    // Better: test via a replacement that matches current address.
    let mut inode2 = inode.clone();
    let repls = vec![(0, 100)]; // same address
    inode2.replace_blocks(&repls).unwrap();

    assert_eq!(inode2.extents.len(), 2);
    assert_eq!(inode2.extents[0], Extent { start: 100, count: 5 });
    assert_eq!(inode2.extents[1], Extent { start: 200, count: 3 });
}

// ── Per-file encryption flag tests ──────────────────────────────

#[test]
fn encrypted_flag_set_clear() {
    let mut inode = Inode::new_file(1);
    assert!(!inode.is_encrypted(), "new inode should not be encrypted");
    assert!(!inode.is_compressed(), "new inode should not be compressed");

    inode.set_encrypted(true);
    assert!(inode.is_encrypted(), "encrypted flag should be set");
    assert!(!inode.is_compressed(), "compressed flag should be unaffected");
    assert_eq!(inode.flags & INODE_FLAG_ENCRYPTED, INODE_FLAG_ENCRYPTED);

    // Both flags can coexist.
    inode.set_compressed(true);
    assert!(inode.is_encrypted(), "encrypted should still be set");
    assert!(inode.is_compressed(), "compressed should now be set");

    inode.set_encrypted(false);
    assert!(!inode.is_encrypted(), "encrypted should be cleared");
    assert!(inode.is_compressed(), "compressed should survive clearing encrypted");

    // Roundtrip through serialization.
    inode.set_encrypted(true);
    let buf = inode.to_bytes();
    let restored = Inode::from_bytes(&buf).unwrap();
    assert!(restored.is_encrypted(), "encrypted flag must survive serialization");
    assert!(restored.is_compressed(), "compressed flag must survive serialization");
}

// ── Sprint 13.16: Per-inode CRC32C checksum tests ──────────────────

#[test]
fn inode_crc32c_roundtrip() {
    let mut inode = Inode::new_file(42);
    inode.size = 4096;
    inode.extents.push(Extent { start: 100, count: 1 });

    let bytes = inode.to_bytes();
    // v4 format: should have checksum marker at offset 10
    assert_eq!(bytes[10], INODE_CHECKSUM_MARKER);
    // Total: 84 header + 1 extent × 16 = 100 bytes
    assert_eq!(bytes.len(), 100);

    // Roundtrip should succeed without error
    let restored = Inode::from_bytes(&bytes).unwrap();
    assert_eq!(restored.id, 42);
    assert_eq!(restored.size, 4096);
    assert_eq!(restored.extents.len(), 1);
    assert_eq!(restored.extents[0].start, 100);
}

#[test]
fn inode_crc32c_corruption_detected() {
    let inode = Inode::new_file(99);
    let mut bytes = inode.to_bytes();

    // Corrupt a byte in the fixed header (flip the size field)
    bytes[16] ^= 0xFF;

    // Deserialization should fail with checksum mismatch
    let result = Inode::from_bytes(&bytes);
    assert!(result.is_err(), "corrupted inode must fail deserialization");
    let err = result.unwrap_err();
    assert!(err.contains("checksum mismatch"), "error should mention checksum: {}", err);
}

#[test]
fn inode_v3_backward_compat() {
    // Build a v3 (legacy) inode buffer manually: 80-byte header, no CRC.
    let inode = Inode::new_file(7);
    let v4_bytes = inode.to_bytes();

    // Strip the v4 checksum: copy first 80 bytes (fixed fields) then extents from offset 84.
    let mut v3_bytes = Vec::new();
    v3_bytes.extend_from_slice(&v4_bytes[0..80]);
    // Clear the checksum marker (offset 10) to simulate v3
    v3_bytes[10] = 0x00;
    // No extents, so v3 bytes = 80 bytes exactly

    let restored = Inode::from_bytes(&v3_bytes).unwrap();
    assert_eq!(restored.id, 7);
    assert!(restored.is_file());
    assert_eq!(restored.extents.len(), 0);
}

#[test]
fn inode_crc32c_verify_helper() {
    let inode = Inode::new_file(10);
    let bytes = inode.to_bytes();

    // Valid checksum
    assert_eq!(verify_inode_crc(&bytes), Ok(true));

    // Corrupt and check
    let mut bad = bytes.clone();
    bad[20] ^= 0x01;
    assert!(verify_inode_crc(&bad).is_err());

    // v3 format (no checksum) returns Ok(false)
    let mut v3 = bytes.clone();
    v3[10] = 0x00; // clear marker
    assert_eq!(verify_inode_crc(&v3), Ok(false));
}

#[test]
fn inode_crc32c_with_overflow() {
    // Inode with overflow: to_bytes_for_storage writes overflow addr at offset 84
    let mut inode = Inode::new_file(50);
    inode.size = 1_000_000;
    // Fake many extents (not actually written, just count for overflow flag)
    for i in 0..300 {
        inode.extents.push(Extent { start: 100 + i, count: 1 });
    }

    let bytes = inode.to_bytes_for_storage(Some(999));
    assert_eq!(bytes[10], INODE_CHECKSUM_MARKER);
    // Header 84 + overflow addr 8 = 92 bytes
    assert_eq!(bytes.len(), 92);

    let (restored, ov_addr) = Inode::from_bytes_ext(&bytes).unwrap();
    assert_eq!(restored.id, 50);
    assert_eq!(ov_addr, Some(999));
    assert!(restored.extents.is_empty(), "overflow inodes have empty inline extents");
}

// ── Sprint 13.16: Extent overflow Fletcher-64 tests ────────────────

#[test]
fn extent_overflow_fletcher64_roundtrip() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("overflow.img");
    // The device has to actually hold blocks 10..270: read_extent_overflow
    // now rejects a chain whose extents run past the end of the container.
    let dev = BlockDevice::create(&path, 400).unwrap();
    let mut alloc = crate::allocator::Allocator::new(2, 3, 400, 0);
    for _ in 0..5 { alloc.alloc().unwrap(); } // reserve some blocks

    // Create enough extents to need overflow (> MAX_INLINE_EXTENTS)
    let extents: Vec<Extent> = (0..260).map(|i| Extent { start: 10 + i, count: 1 }).collect();

    let (first, addrs) = write_extent_overflow(&dev, &mut alloc, &extents, crate::block::KEY_VOLUME_DEFAULT).unwrap();
    assert!(addrs.len() >= 2, "should need multiple overflow blocks");

    let read_back = read_extent_overflow(&dev, first, crate::block::KEY_VOLUME_DEFAULT).unwrap();
    assert_eq!(read_back.len(), 260);
    assert_eq!(read_back[0].start, 10);
    assert_eq!(read_back[259].start, 269);
}

#[test]
fn extent_overflow_fletcher64_corruption_detected() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("overflow_corrupt.img");
    let dev = BlockDevice::create(&path, 100).unwrap();
    let mut alloc = crate::allocator::Allocator::new(2, 3, 100, 0);
    for _ in 0..5 { alloc.alloc().unwrap(); }

    let extents: Vec<Extent> = (0..260).map(|i| Extent { start: 10 + i, count: 1 }).collect();
    let (first, _addrs) = write_extent_overflow(&dev, &mut alloc, &extents, crate::block::KEY_VOLUME_DEFAULT).unwrap();

    // Corrupt a byte in the first overflow block
    let mut buf = zero_block();
    dev.read_block(first, &mut buf).unwrap();
    buf[20] ^= 0xFF; // flip a byte in the extent data area
    dev.write_block(first, &buf).unwrap();

    let result = read_extent_overflow(&dev, first, crate::block::KEY_VOLUME_DEFAULT);
    assert!(result.is_err(), "corrupted overflow block must fail");
    let err = result.unwrap_err();
    assert!(err.contains("checksum mismatch"), "error should mention checksum: {}", err);
}

/// A bogus extent count must be rejected, not read past the end of the block.
/// `collect_overflow_blocks` has no checksum gate, so the guard is the only defence.
#[test]
fn extent_overflow_bogus_count_rejected() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("overflow_count.img");
    let dev = BlockDevice::create(&path, 100).unwrap();
    let mut alloc = crate::allocator::Allocator::new(2, 3, 100, 0);
    for _ in 0..5 { alloc.alloc().unwrap(); }

    let extents: Vec<Extent> = (0..260).map(|i| Extent { start: 10 + i, count: 1 }).collect();
    let (first, _addrs) = write_extent_overflow(&dev, &mut alloc, &extents, crate::block::KEY_VOLUME_DEFAULT).unwrap();

    // Forge an extent count far beyond what fits in a block.
    let mut buf = zero_block();
    dev.read_block(first, &mut buf).unwrap();
    buf[12..16].copy_from_slice(&9999u32.to_le_bytes());
    dev.write_block(first, &buf).unwrap();

    assert!(collect_overflow_blocks(&dev, first, crate::block::KEY_VOLUME_DEFAULT).is_err(), "bogus count must be an error");
    assert!(read_extent_overflow(&dev, first, crate::block::KEY_VOLUME_DEFAULT).is_err());
}

/// A `count` off a corrupt disk drives the per-block loops in truncate_tail and
/// snapshot ref_all_blocks. The container is the bound: anything past it is
/// corruption, and it has to be an error before it becomes a Vec.
#[test]
fn extent_past_container_is_rejected() {
    let exts = vec![Extent { start: 10, count: 1 << 50 }];
    let err = validate_extents(InodeType::File, &exts, 1000).unwrap_err();
    assert!(err.contains("runs past the container"), "got: {}", err);

    let wrap = vec![Extent { start: u64::MAX - 1, count: 8 }];
    assert!(validate_extents(InodeType::File, &wrap, 1000).is_err());
}

/// Holes are logical length, not storage — a sparse file is allowed to be far
/// larger than the container it lives in.
#[test]
fn hole_extents_are_not_bounded_by_the_container() {
    let exts = vec![
        Extent { start: 0, count: 1 << 40 },
        Extent { start: 10, count: 4 },
    ];
    validate_extents(InodeType::File, &exts, 1000).unwrap();
}

/// A directory keeps its entry B-tree *OID* in extents[0].start; OIDs have
/// nothing to do with block addresses, so the container bound cannot apply.
#[test]
fn directory_extents_skip_the_container_bound() {
    let exts = vec![Extent { start: 1_000_000, count: 1 }];
    validate_extents(InodeType::Directory, &exts, 1000).unwrap();
}

/// A reflink lets one inode reference the same block from several extents, so
/// the block references may legitimately outnumber the container's blocks.
/// Only the individual extents have to fit.
#[test]
fn shared_blocks_may_outnumber_the_container() {
    let exts = vec![
        Extent { start: 10, count: 600 },
        Extent { start: 10, count: 600 },
    ];
    validate_extents(InodeType::File, &exts, 1000).unwrap();
}

/// An inline extent whose range wraps the address space never came from an
/// allocation; from_bytes_ext must not hand it on.
#[test]
fn inline_extent_wrapping_address_space_is_rejected() {
    let mut inode = Inode::new_file(7);
    inode.extents = vec![Extent { start: 4, count: 1 }];
    let mut bytes = inode.to_bytes();
    // Overwrite the single extent with a wrapping range.
    let ext_off = bytes.len() - 16;
    bytes[ext_off..ext_off + 8].copy_from_slice(&(u64::MAX - 1).to_le_bytes());
    bytes[ext_off + 8..ext_off + 16].copy_from_slice(&8u64.to_le_bytes());

    let err = Inode::from_bytes_ext(&bytes).unwrap_err();
    assert!(err.contains("wraps the address space"), "got: {}", err);
}
