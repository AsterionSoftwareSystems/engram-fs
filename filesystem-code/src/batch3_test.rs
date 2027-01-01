//! t-2153 regression tests (third core batch: Jim's t-2150 addendum and the
//! residuals from the t-2144 and PR #7 reviews). Each test fails on main
//! 039d80d and passes with its fix.

use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::checkpoint::checkpoint_recover;
use crate::inode::{InodeType, ROOT_INODE};
use crate::superblock::Superblock;
use crate::volume::Volume;
use tempfile::TempDir;

fn fixture(name: &str) -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{}.img", name));
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();
    crate::fuse_fs::populate_test_data(img).unwrap();
    (dir, path)
}

fn open(path: &std::path::Path) -> (BlockDevice, Allocator, Superblock) {
    let mut dev = BlockDevice::open(path).unwrap();
    let sb = checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    (dev, alloc, sb)
}

// ── readdir key order (WinFsp stage 0, spec erratum PR #6) ─────────

/// A directory spread over several leaves must list in B-tree key order
/// (byte-lexicographic). The tolerant walk that readdir uses pushed each
/// internal node's children in order onto a LIFO stack, so it listed the
/// last leaf first. WinFsp resumes a listing from the last name it saw, so
/// it needs key order.
#[test]
fn readdir_lists_a_multi_leaf_directory_in_key_order() {
    let (_d, path) = fixture("rdo");
    let (dev, mut alloc, sb) = open(&path);
    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let d = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::Directory).unwrap();
    vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "big", d.id, InodeType::Directory).unwrap();
    let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    // 300 names of ~60 bytes: well past one 4 KiB leaf, so at least two
    // levels. Inserted in a scrambled order.
    let mut names: Vec<String> = (0..300u32)
        .map(|i| format!("{:03}-{}", (i * 7919) % 300, "x".repeat(56))).collect();
    for n in &names {
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, d.id, n, f.id, InodeType::File).unwrap();
    }
    let (listed, damage) = vol.list_dir_entries_tolerant_with_omap(&dev, &omap, d.id).unwrap();
    assert!(damage.is_clean());
    let got: Vec<String> = listed.into_iter().map(|e| e.name).collect();
    names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    assert_eq!(got.len(), names.len());
    let first_bad = got.iter().zip(&names).position(|(g, w)| g != w);
    assert!(first_bad.is_none(), "listing leaves key order at index {:?}: got {:?}, want {:?}",
        first_bad, first_bad.map(|i| &got[i]), first_bad.map(|i| &names[i]));
}

// ── Jim's t-2144 residual 1: FUSE getxattr served engram.* ─────────

/// engram.* stored on an inode (the key derivation, the block table) must
/// not reach a FUSE reader, through getxattr or listxattr. User xattrs
/// still do. The handlers call these two helpers; before the fix they read
/// the stored xattrs directly, which is what the "raw" asserts show.
#[test]
fn fuse_xattr_reads_hide_internal_engram_names() {
    let (_d, path) = fixture("xa");
    let (dev, mut alloc, sb) = open(&path);
    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.set_xattr_with_omap(&dev, &mut alloc, &mut omap, f.id, "engram.fek_id", b"SECRET-KEY-ID", 0).unwrap();
    vol.set_xattr_with_omap(&dev, &mut alloc, &mut omap, f.id, "user.note", b"hi", 0).unwrap();

    // What the handlers used to serve: the library keeps them, as it must.
    assert!(vol.get_xattr_with_omap(&dev, &omap, f.id, "engram.fek_id").unwrap().is_some());

    assert_eq!(crate::fuse_fs::visible_stored_xattr(&dev, &vol, &omap, f.id, "engram.fek_id").unwrap(), None);
    assert_eq!(crate::fuse_fs::visible_stored_xattr(&dev, &vol, &omap, f.id, "user.note").unwrap(),
        Some(b"hi".to_vec()));
    let names = crate::fuse_fs::visible_stored_xattr_names(&dev, &vol, &omap, f.id).unwrap();
    assert_eq!(names, vec!["user.note".to_string()]);
}

// ── #11 follow-ups (Jim, PR #7): the legacy CRC fallback ────────────

/// A volume-wide encrypted file whose recorded CRCs follow the legacy
/// (plaintext) convention, read back. `slot2` puts the volume on key slot 2,
/// as a legacy image converted to per-volume keys is; `sub_version` is what
/// `checkpoint_recover` would have recorded (None: no superblock read).
fn legacy_crc_read(slot2: bool, sub_version: Option<u8>)
    -> Result<bool, crate::volume::VolumeError>
{
    use crate::block::BLOCK_SIZE;
    use crate::checkpoint::FIRST_DATA_BLOCK;
    let dir = TempDir::new().unwrap();
    let dev = BlockDevice::create(&dir.path().join("l.img"), 500).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, 500, 0);
    for _ in 0..(FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut dev = dev;
    dev.set_encryption_key(crate::crypto::Vek::generate(), FIRST_DATA_BLOCK);
    let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
    if slot2 {
        let k = dev.add_volume_key("second", crate::crypto::Vek::generate());
        vol.set_key_id(k);
    }
    vol.sampling_factor = 1;
    let f = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
    let data: Vec<u8> = (0..BLOCK_SIZE * 2).map(|i| (i * 13) as u8).collect();
    vol.write_file(&mut dev, &mut alloc, f.id, &data).unwrap();
    dev.sync().unwrap();
    let inode = vol.get_inode(&dev, f.id).unwrap();
    let mut i = 0;
    for e in inode.extents.iter().filter(|e| !e.is_hole()) {
        for b in e.start..e.start + e.count {
            alloc.record_checksum(b, crate::checksum::crc32c(&data[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE]));
            i += 1;
        }
    }
    alloc.flush(&mut dev).unwrap();
    if let Some(v) = sub_version { dev.set_format_sub_version(v); }
    vol.read_at(&dev, &alloc, f.id, 0, data.len() as u64).map(|g| g == data)
}

/// Residual (a): the fallback is for images older than sub_version 11 only.
/// On a current image a CRC of the plaintext is not a valid CRC.
#[test]
fn legacy_crc_fallback_is_off_on_current_images() {
    assert_eq!(legacy_crc_read(false, Some(10)).unwrap(), true, "a legacy image must still read");
    let r = legacy_crc_read(false, Some(crate::block::CIPHERTEXT_CRC_SUB_VERSION + 1));
    assert!(matches!(r, Err(crate::volume::VolumeError::DataChecksumMismatch { .. })),
        "a plaintext CRC was accepted on a current image: {:?}", r);
}

/// `checkpoint_recover` records the version the fallback gates on.
#[test]
fn checkpoint_recover_records_the_format_sub_version() {
    let (_d, path) = fixture("sv");
    let (dev, _alloc, sb) = open(&path);
    assert!(sb.sub_version >= crate::block::CIPHERTEXT_CRC_SUB_VERSION);
    assert!(!dev.may_hold_plaintext_crcs());
    assert!(BlockDevice::open(&path).unwrap().may_hold_plaintext_crcs(), "nothing known before recovery");
}

/// Residual (b): a legacy volume on key slot 2 reads. The fallback
/// decrypted with slot 1, so its intact data was EIO.
#[test]
fn legacy_crc_fallback_uses_the_volumes_key_slot() {
    match legacy_crc_read(true, Some(10)) {
        Ok(same) => assert!(same, "read back different data"),
        Err(e) => panic!("intact legacy data on slot 2 refused: {}", e),
    }
}
