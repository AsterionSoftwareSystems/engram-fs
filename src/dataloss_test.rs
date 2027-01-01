//! t-2148 regression tests for the data-loss findings of the t-2140 core
//! audit (research/engram-fs/audit-core-jim.md). Each test fails on 972580c
//! and passes with its fix. Repros adapted from Jim's zz_audit_test.rs.

use crate::allocator::Allocator;
use crate::block::{BlockDevice, zero_block};
use crate::checkpoint::{checkpoint_commit_retaining, checkpoint_recover};
use crate::faultdev::{Armed, Fault};
use crate::inode::{InodeType, ROOT_INODE};
use crate::block::BLOCK_SIZE;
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
    (dev, alloc, sb)
}

/// F1: a commit that fails, followed by a retry, releases blocks the last
/// DURABLE checkpoint still references (deferred-free rotation is not undone
/// on failure). Reallocating one and crashing leaves hello.txt with foreign
/// content after recovery.
#[test]
fn f1_failed_commit_retry_keeps_durable_checkpoint_blocks() {
    let (_d, path) = fixture("f1");
    let durable_seq;
    let victim;
    {
        let (mut dev, mut alloc, mut sb) = open(&path);
        durable_seq = sb.checkpoint_seq;
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let hello = vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "hello.txt").unwrap().unwrap();
        let inode = vol.get_inode_with_omap(&dev, &omap, hello.inode_id).unwrap();
        victim = inode.extents.iter().find(|e| !e.is_hole()).unwrap().start;

        // Delete hello.txt in the current transaction (its block is deferred).
        vol.remove_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "hello.txt").unwrap();
        crate::clone::release_file_blocks(&mut alloc, &mut vol, &inode).unwrap();
        vol.delete_inode_with_omap(&dev, &mut alloc, &mut omap, hello.inode_id).unwrap();
        omap.flush(&dev, &mut alloc).unwrap();
        alloc.flush(&mut dev).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.omap_root = omap.root();

        // Attempt 1 fails at its first physical write.
        {
            let _a = Armed::new(1, Fault::Fail);
            let r = checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc);
            eprintln!("attempt 1: {:?}", r.as_ref().err().map(|e| e.to_string()));
            assert!(r.is_err());
        }
        assert!(alloc.is_used(victim).unwrap(), "attempt 1 already released victim");
        // Attempt 2 (the retry) also fails.
        let mut sb2 = sb.clone();
        {
            let _a = Armed::new(1, Fault::Fail);
            let r = checkpoint_commit_retaining(&mut dev, &mut sb2, &mut alloc);
            eprintln!("attempt 2: {:?}", r.as_ref().err().map(|e| e.to_string()));
        }
        let on_disk_seq = checkpoint_recover(&dev).unwrap().checkpoint_seq;
        eprintln!("durable seq before={} after two failed commits={} victim={} victim_used={}",
            durable_seq, on_disk_seq, victim, alloc.is_used(victim).unwrap());
        assert_eq!(on_disk_seq, durable_seq);
        assert!(alloc.is_used(victim).unwrap(),
            "the retry released a block the durable checkpoint still references");

        // The allocator now hands the victim to someone else.
        let mut got = false;
        for _ in 0..4000 {
            match alloc.alloc() { Ok(a) if a == victim => { got = true; break; } Ok(_) => {}, Err(_) => break }
        }
        eprintln!("victim reallocated: {}", got);
        if got {
            let mut junk = zero_block();
            junk.iter_mut().for_each(|b| *b = b'X');
            dev.write_block(victim, &junk).unwrap();
            dev.sync().unwrap();
        }
        // crash: drop without committing
    }
    let (dev, alloc, sb) = open(&path);
    eprintln!("recovered seq={}", sb.checkpoint_seq);
    let (record, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let vol = Volume::open_versioned(record, sb.sampling_factor);
    let hello = vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "hello.txt").unwrap()
        .expect("hello.txt exists in the recovered checkpoint");
    let inode = vol.get_inode_with_omap(&dev, &omap, hello.inode_id).unwrap();
    let data = vol.read_at_with_omap(&dev, &alloc, &omap, hello.inode_id, 0, inode.size).unwrap();
    eprintln!("hello.txt after recovery = {:?}", String::from_utf8_lossy(&data));
    assert_eq!(data, b"Hello from engram-fs!\n", "recovered checkpoint reads foreign content");
}


fn load(dev: &BlockDevice, sb: &Superblock) -> (Volume, crate::omap::ObjectMap) {
    let (record, omap) = crate::fuse_fs::load_volume(dev, sb, "root", false).unwrap();
    (Volume::open_versioned(record, sb.sampling_factor), omap)
}

/// #2: ObjectMap::flush drained `pending` before inserting; an error partway
/// lost the remaining mappings and the next commit made the loss durable.
#[test]
fn f2_omap_flush_error_keeps_pending_mappings() {
    let (_d, path) = fixture("omapflush");
    let (mut dev, mut alloc, mut sb) = open(&path);
    let (mut vol, mut omap) = load(&dev, &sb);
    for i in 0..40u8 {
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![i; BLOCK_SIZE]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            &format!("n{}.bin", i), f.id, InodeType::File).unwrap();
    }
    let pending_before = omap.pending_count();
    // Exhaust the container (ENOSPC).
    let mut held = Vec::new();
    while let Ok(b) = alloc.alloc() { held.push(b); }
    let r = omap.flush(&dev, &mut alloc);
    let pending_after_err = omap.pending_count();
    eprintln!("AUDIT F6: pending before={} flush#1={:?} pending after failed flush={}",
        pending_before, r.as_ref().err().map(|e| e.to_string()), pending_after_err);
    assert!(r.is_err(), "flush did not hit ENOSPC");
    for b in held { alloc.unref_block(b).unwrap(); }
    // Space is back; the session's next checkpoint goes through.
    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    drop(dev);
    let (mut dev, mut alloc, sb) = open(&path);
    let (vol, omap) = load(&dev, &sb);
    let listed = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).map(|v| v.len());
    let report = crate::fsck::fsck(&mut dev, &mut alloc, &sb);
    eprintln!("AUDIT F6: after retry+commit: root listing = {:?}; fsck clean = {}\n{}",
        listed.as_ref().map_err(|e| e.to_string()), report.is_clean(),
        format!("{}", report).lines().take(12).collect::<Vec<_>>().join("\n"));
    assert!(pending_after_err > 0 || r.is_ok(), "AUDIT F6 CONFIRMED: failed flush dropped {} pending mappings", pending_before);
    assert!(report.is_clean() && listed.is_ok(), "AUDIT F6 CONFIRMED: committed image is damaged");
}
