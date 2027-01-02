use super::*;
use crate::block::BlockDevice;
use tempfile::TempDir;

fn temp_device(blocks: u64) -> (TempDir, BlockDevice) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let dev = BlockDevice::create(&path, blocks).unwrap();
    (dir, dev)
}

#[test]
fn write_and_read_roundtrip() {
    let (_dir, mut dev) = temp_device(100);

    let sb = Superblock::new(100, 1, 1, 2, 1);
    sb.write(&mut dev).unwrap();

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.block_count, 100);
    assert_eq!(loaded.bitmap_start, 1);
    assert_eq!(loaded.refcount_start, 2);
    assert_eq!(loaded.checkpoint_seq, 1);
    assert_eq!(loaded.volume_root, BLOCK_ADDR_INVALID);
}

#[test]
fn checkpoint_increments_seq() {
    let (_dir, mut dev) = temp_device(100);
    let mut sb = Superblock::new(100, 1, 1, 2, 1);
    sb.write(&mut dev).unwrap();

    sb.checkpoint(&mut dev).unwrap();
    assert_eq!(sb.checkpoint_seq, 2);

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.checkpoint_seq, 2);
}

#[test]
fn invalid_magic_detected() {
    let (_dir, mut dev) = temp_device(100);
    // Write garbage to block 0
    let buf = zero_block();
    dev.write_block(0, &buf).unwrap();

    let result = Superblock::read(&mut dev);
    assert!(result.is_err());
}

#[test]
fn superblock_new_default_catalog_root() {
    let sb = Superblock::new(100, 1, 1, 2, 1);
    assert_eq!(sb.snapshot_catalog_root, 0);
}

#[test]
fn superblock_roundtrip_with_catalog_root() {
    let (_dir, mut dev) = temp_device(100);

    let mut sb = Superblock::new(100, 1, 1, 2, 1);
    sb.snapshot_catalog_root = 12345;
    sb.write(&mut dev).unwrap();

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.snapshot_catalog_root, 12345);
    // Verify other fields still intact
    assert_eq!(loaded.block_count, 100);
    assert_eq!(loaded.omap_root, 0);
    assert_eq!(loaded.next_oid, 1);
}

#[test]
fn superblock_volume_catalog_root_default_zero() {
    let sb = Superblock::new(100, 1, 1, 2, 1);
    assert_eq!(sb.volume_catalog_root, 0);
    assert_eq!(sb.volume_catalog_root_crc32c, 0);
}

#[test]
fn superblock_roundtrip_with_volume_catalog_root() {
    let (_dir, mut dev) = temp_device(100);

    let mut sb = Superblock::new(100, 1, 1, 2, 1);
    sb.volume_catalog_root = 99999;
    sb.volume_catalog_root_crc32c = 0xABCD1234;
    sb.write(&mut dev).unwrap();

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.volume_catalog_root, 99999);
    assert_eq!(loaded.volume_catalog_root_crc32c, 0xABCD1234);
    // Verify other fields still intact
    assert_eq!(loaded.block_count, 100);
    assert_eq!(loaded.cib_start, 0);
    assert_eq!(loaded.snapshot_catalog_root, 0);
}

#[test]
fn superblock_version_is_8() {
    assert_eq!(SUPERBLOCK_VERSION, 8);

    let (_dir, mut dev) = temp_device(100);
    let sb = Superblock::new(100, 1, 1, 2, 1);
    sb.write(&mut dev).unwrap();

    // Verify the version written on disk is 8.
    let mut buf = zero_block();
    dev.read_block(0, &mut buf).unwrap();
    let version = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    assert_eq!(version, 8);
}

#[test]
fn superblock_integrity_level_default_zero() {
    let sb = Superblock::new(100, 1, 1, 2, 1);
    assert_eq!(sb.integrity_level, 0);
}

#[test]
fn superblock_integrity_level_roundtrip() {
    let (_dir, mut dev) = temp_device(100);

    let mut sb = Superblock::new(100, 1, 1, 2, 1);
    sb.integrity_level = 2; // Full
    sb.write(&mut dev).unwrap();

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.integrity_level, 2);
    // Verify other fields still intact.
    assert_eq!(loaded.block_count, 100);
    assert_eq!(loaded.container_omap_next_oid, 1);
}

#[test]
fn superblock_integrity_level_backward_compat() {
    // Old images have 0 in the integrity_level byte (was padding).
    // Verify that a fresh superblock reads back as 0 (Normal).
    let (_dir, mut dev) = temp_device(100);

    let sb = Superblock::new(100, 1, 1, 2, 1);
    sb.write(&mut dev).unwrap();

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.integrity_level, 0);
}

// ── Sub-version + container label tests ──────────────────────────

#[test]
fn superblock_sub_version_default() {
    let sb = Superblock::new(100, 1, 1, 2, 1);
    assert_eq!(sb.sub_version, 12); // 'l' — container keybag locator
}

#[test]
fn superblock_sub_version_backward_compat() {
    // Simulate an old v8 image: write a block with sub_version area as zero.
    let (_dir, mut dev) = temp_device(100);

    let mut sb = Superblock::new(100, 1, 1, 2, 1);
    sb.sub_version = 0; // simulate old image
    sb.write(&mut dev).unwrap();

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.sub_version, 0);
    assert_eq!(loaded.container_label, "");
}

#[test]
fn superblock_container_label_roundtrip() {
    let (_dir, mut dev) = temp_device(100);

    let mut sb = Superblock::new(100, 1, 1, 2, 1);
    sb.container_label = "my-container".to_string();
    sb.write(&mut dev).unwrap();

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.container_label, "my-container");
    assert_eq!(loaded.sub_version, 12);
    // Verify other fields still intact.
    assert_eq!(loaded.block_count, 100);
    assert_eq!(loaded.integrity_level, 0);
}

#[test]
fn superblock_container_label_empty_default() {
    let sb = Superblock::new(100, 1, 1, 2, 1);
    assert_eq!(sb.container_label, "");
}

#[test]
fn superblock_version_display() {
    let mut sb = Superblock::new(100, 1, 1, 2, 1);

    // Default new SB: sub_version = 12 → "8l"
    assert_eq!(sb.version_display(), "8l");

    // Old image: sub_version = 0 → "8"
    sb.sub_version = 0;
    assert_eq!(sb.version_display(), "8");

    // sub_version = 1 → "8a"
    sb.sub_version = 1;
    assert_eq!(sb.version_display(), "8a");

    // sub_version = 2 → "8b"
    sb.sub_version = 2;
    assert_eq!(sb.version_display(), "8b");

    // sub_version = 3 → "8c"
    sb.sub_version = 3;
    assert_eq!(sb.version_display(), "8c");
}

// ── Corruption robustness ───────────────────────────────────────────

/// A checksummed-but-insane superblock must be rejected at load. Every field
/// below feeds an allocation or a loop bound downstream.
#[test]
fn validate_rejects_impossible_geometry() {
    let good = Superblock::new(1000, 64, crate::bitmap::bitmap_blocks_needed(1000), 65, 2);
    assert!(good.validate(1000).is_ok());
    assert!(good.validate(999).is_err(), "block_count past end of device");

    let mut zero = good.clone();
    zero.block_count = 0;
    assert!(zero.validate(1000).is_err(), "zero-block container");

    let mut huge = good.clone();
    huge.block_count = u64::MAX;
    assert!(huge.validate(1000).is_err(), "block_count = u64::MAX");

    let mut bad_bitmap = good.clone();
    bad_bitmap.bitmap_block_count = 1 << 40;
    assert!(bad_bitmap.validate(1000).is_err(), "bitmap larger than container");

    let mut bad_region = good.clone();
    bad_region.cib_start = u64::MAX - 1;
    bad_region.cib_block_count = 4;
    assert!(bad_region.validate(1000).is_err(), "region wraps past u64");

    let mut bad_sub = good.clone();
    bad_sub.sub_version = 200;
    assert!(bad_sub.validate(1000).is_err(), "sub_version out of a..z");
}

// ── Container keybag locator (8l) ───────────────────────────────────

#[test]
fn superblock_ckb_offsets_do_not_collide() {
    // The label owns at most 203 + 1 + 255 = 459 bytes, the checksum tree
    // root 460..468, the bitmap CRC 468..472. The CKB quad must start at 472
    // and fit: 4 fields, 28 bytes, ending at 500 — deep inside the block.
    assert_eq!(SB_OFF_CKB, 472);
    assert!(SB_OFF_CKB >= 460 + 8 + 4, "CKB quad overlaps checksum tree / bitmap CRC");
    assert!(SB_OFF_CKB + 28 <= BLOCK_SIZE);
    assert_eq!(SB_OFF_CHECKSUM_TREE, 460);
    assert_eq!(SB_OFF_BITMAP_CRC, 468);
}

#[test]
fn superblock_ckb_fields_default_zero() {
    let sb = Superblock::new(100, 1, 1, 2, 1);
    assert_eq!(sb.ckb_block, 0);
    assert_eq!(sb.ckb_mirror, 0);
    assert_eq!(sb.ckb_generation, 0);
    assert_eq!(sb.ckb_crc32c, 0);
}

#[test]
fn superblock_ckb_fields_roundtrip() {
    let (_dir, mut dev) = temp_device(100);

    let mut sb = Superblock::new(100, 1, 1, 2, 1);
    sb.ckb_block = 777;
    sb.ckb_mirror = 888;
    sb.ckb_generation = 9;
    sb.ckb_crc32c = 0xDEADBEEF;
    // A long label exercises the variable-length region right before the
    // fixed offsets — the CKB quad must survive it.
    sb.container_label = "x".repeat(255);
    sb.write(&mut dev).unwrap();

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.ckb_block, 777);
    assert_eq!(loaded.ckb_mirror, 888);
    assert_eq!(loaded.ckb_generation, 9);
    assert_eq!(loaded.ckb_crc32c, 0xDEADBEEF);
    assert_eq!(loaded.container_label, "x".repeat(255));
    assert_eq!(loaded.sub_version, 12);
}

#[test]
fn superblock_ckb_fields_backward_compat() {
    // Pre-8l image: the CKB span was zero padding and must read back as
    // "no CKB", not garbage.
    let (_dir, mut dev) = temp_device(100);

    let mut sb = Superblock::new(100, 1, 1, 2, 1);
    sb.sub_version = 11; // 'k' — predates the CKB fields
    sb.write(&mut dev).unwrap();
    // Scrub the CKB span to simulate an image written before it existed.
    let mut buf = zero_block();
    dev.read_block(0, &mut buf).unwrap();
    for b in &mut buf[SB_OFF_CKB..SB_OFF_CKB + 28] {
        *b = 0;
    }
    dev.write_block(0, &buf).unwrap();

    let loaded = Superblock::read(&mut dev).unwrap();
    assert_eq!(loaded.sub_version, 11);
    assert_eq!(loaded.ckb_block, 0);
    assert_eq!(loaded.ckb_mirror, 0);
    assert_eq!(loaded.ckb_generation, 0);
    assert_eq!(loaded.ckb_crc32c, 0);
}
