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
