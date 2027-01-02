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

// ── H1 ─────────────────────────────────────────────────────────────
// Jim's t-2150 repros (fs-a zz_t2150_hazards.rs), in their own module so
// their helpers do not collide with the ones above.
mod h1 {

    use crate::allocator::Allocator;
    use crate::block::BlockDevice;
    use crate::checkpoint::{checkpoint_commit, checkpoint_recover};
    use crate::fuse_fs::{load_container_omap, load_volume};
    use crate::inode::{InodeId, InodeType, ROOT_INODE};
    use crate::omap::ObjectMap;
    use crate::superblock::Superblock;
    use crate::volume::{Volume, VolumeCatalog};
    use tempfile::TempDir;

    /// 4096 - 8 (fletcher) - 24 (trailer) - 16 (header) - 4 (kl+vl) - 9 (value).
    const MAX_FIT_NAME: usize = 4035;

    struct S {
        dev: BlockDevice,
        alloc: Allocator,
        sb: Superblock,
        vol: Volume,
        omap: ObjectMap,
    }

    fn open_alloc(path: &std::path::Path) -> (BlockDevice, Allocator, Superblock) {
        let mut dev = BlockDevice::open(path).unwrap();
        let sb = checkpoint_recover(&mut dev).unwrap();
        let mut alloc = Allocator::load(&mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count).unwrap();
        }
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        (dev, alloc, sb)
    }

    impl S {
        fn open(path: &std::path::Path) -> S {
            let (dev, mut alloc, sb) = open_alloc(path);
            alloc.set_transaction_id(sb.checkpoint_seq + 1);
            let (record, omap) = load_volume(&dev, &sb, "root", false).unwrap();
            let vol = Volume::open_versioned(record, sb.sampling_factor);
            S { dev, alloc, sb, vol, omap }
        }

        /// Same commit sequence as populate_test_data.
        fn commit(mut self) {
            let S { ref mut dev, ref mut alloc, ref mut sb, ref mut vol, ref mut omap } = self;
            vol.sync_record();
            sb.volume_root = vol.inode_tree_root();
            sb.next_inode_id = vol.record.next_inode_id;
            sb.used_blocks = vol.used_blocks();
            omap.flush(dev, alloc).unwrap();
            sb.omap_root = omap.root();
            sb.next_oid = omap.next_oid();
            if sb.volume_catalog_root != 0 {
                vol.record.omap_root = omap.root();
                vol.record.next_oid = omap.next_oid();
                let mut co = load_container_omap(sb);
                let mut cat = VolumeCatalog::with_root(sb.volume_catalog_root);
                cat.update(dev, alloc, &mut co, &vol.record).unwrap();
                co.flush(dev, alloc).unwrap();
                sb.container_omap_root = co.root();
                sb.container_omap_next_oid = co.next_oid();
                sb.volume_catalog_root = cat.root();
            }
            alloc.flush(dev).unwrap();
            sb.refcount_tree_root = alloc.refcount_tree_root();
            sb.checksum_tree_root = alloc.checksum_tree_root();
            checkpoint_commit(dev, sb, alloc).unwrap();
            dev.sync().unwrap();
        }

        fn mk(&mut self, parent: InodeId, name: &str) -> Result<InodeId, String> {
            let S { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *self;
            let i = vol.create_inode_with_omap(dev, alloc, omap, InodeType::File).unwrap();
            match vol.add_dir_entry_with_omap(dev, alloc, omap, parent, name, i.id, InodeType::File) {
                Ok(()) => Ok(i.id),
                Err(e) => {
                    let _ = vol.delete_inode_with_omap(dev, alloc, omap, i.id); // as fuse create does
                    Err(e.to_string())
                }
            }
        }

        fn mkdir(&mut self, parent: InodeId, name: &str) -> InodeId {
            let S { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *self;
            let i = vol.create_inode_with_omap(dev, alloc, omap, InodeType::Directory).unwrap();
            vol.add_dir_entry_with_omap(dev, alloc, omap, parent, name, i.id, InodeType::Directory).unwrap();
            i.id
        }

        fn lookup(&self, parent: InodeId, name: &str) -> InodeId {
            self.vol.lookup_dir_entry_with_omap(&self.dev, &self.omap, parent, name).unwrap().unwrap().inode_id
        }

        /// Tolerant listing: (names with their lengths, damage description).
        fn list(&self, dir: InodeId) -> (Vec<String>, String) {
            let (e, dmg) = self.vol.list_dir_entries_tolerant_with_omap(&self.dev, &self.omap, dir).unwrap();
            (e.into_iter().map(|e| e.name).collect(), format!("{:?}", dmg))
        }
    }

    fn short(names: &[String]) -> Vec<String> {
        names.iter().map(|n| if n.len() > 12 { format!("{}..(len {})", &n[..4], n.len()) } else { n.clone() }).collect()
    }

    fn fixture(tag: &str) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(format!("{}.img", tag));
        crate::fuse_fs::mkfs(path.to_str().unwrap(), 4000).unwrap();
        crate::fuse_fs::populate_test_data(path.to_str().unwrap()).unwrap();
        (dir, path)
    }

    /// fsck the committed image; print findings; then try fsck_repair on a copy.
    fn fsck_and_repair(path: &std::path::Path, tag: &str) -> bool {
        let (mut dev, alloc, sb) = open_alloc(path);
        let rep = crate::fsck::fsck(&mut dev, &alloc, &sb);
        eprintln!("[{}] fsck clean={} findings={}", tag, rep.is_clean(), rep.findings.len());
        for f in rep.findings.iter().take(12) {
            eprintln!("[{}]   {:?} {}: {}", tag, f.severity, f.category, &f.message[..f.message.len().min(200)]);
        }
        let clean = rep.is_clean();
        drop(dev);
        let copy = path.with_extension("repair.img");
        std::fs::copy(path, &copy).unwrap();
        let (mut dev, mut alloc, mut sb) = open_alloc(&copy);
        match crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb) {
            Ok(r) => eprintln!("[{}] fsck_repair: dirs_rebuilt={} relinked={} orphans_freed={} refcounts_fixed={} post_clean={}",
                tag, r.dirs_rebuilt, r.inodes_relinked, r.orphans_freed, r.refcounts_fixed, r.post_repair_clean),
            Err(e) => eprintln!("[{}] fsck_repair error: {}", tag, e),
        }
        drop(dev);
        let s = S::open(&copy);
        if let Ok(Some(lf)) = s.vol.lookup_dir_entry_with_omap(&s.dev, &s.omap, ROOT_INODE, "lost+found") {
            eprintln!("[{}] after repair lost+found: {:?}", tag, short(&s.list(lf.inode_id).0));
        }
        let docs = s.vol.lookup_dir_entry_with_omap(&s.dev, &s.omap, ROOT_INODE, "docs").ok().flatten();
        if let Some(d) = docs {
            eprintln!("[{}] after repair /docs: {:?}", tag, short(&s.list(d.inode_id).0));
        }
        clean
    }

    fn n(len: usize, c: char) -> String { std::iter::repeat(c).take(len).collect() }

    /// H1 exact reproduction of specgen: 255, 256, 1000 then 4000 in /docs.
    #[test]
    fn h1a_oversized_name_keeps_prior_entries_and_fsck_clean() {
        let (_d, path) = fixture("h1a");
        let mut s = S::open(&path);
        let docs = s.lookup(ROOT_INODE, "docs");
        for len in [255usize, 256, 1000] { s.mk(docs, &n(len, 'n')).unwrap(); }
        let (before, _) = s.list(docs);
        let r = s.mk(docs, &n(4000, 'n'));
        eprintln!("[h1a] 4000-byte insert result: {:?}", r.as_ref().map(|_| ()).map_err(|e| e.clone()));
        let (after_mem, dmg) = s.list(docs);
        eprintln!("[h1a] before={:?}\n[h1a] after (in memory)={:?} damage={}", short(&before), short(&after_mem), dmg);
        s.commit();

        let s = S::open(&path);
        let (after, _) = s.list(docs);
        eprintln!("[h1a] after commit+reopen={:?}", short(&after));
        let clean = fsck_and_repair(&path, "h1a");

        // Jim's repro asserted this insert must fail. It fits a node on its
        // own (4013 of 4048 bytes), so with byte-chosen split points it now
        // succeeds, beside readme.txt. What matters is the same either way:
        // nothing already there is lost, and a success is really there.
        if r.is_ok() {
            assert!(after.contains(&n(4000, 'n')), "insert reported Ok but the entry is missing");
        }
        let _ = MAX_FIT_NAME;
        for name in &before {
            assert!(after.contains(name), "entry {:?} lost after a FAILED insert", short(&[name.clone()]));
        }
        assert!(clean, "fsck must be clean after a failed insert");
    }

    /// H1 control: the largest name that fits (4035) inserts and lists, in an
    /// empty dir and in /docs beside readme.txt; 4036 is refused with nothing lost.
    #[test]
    fn h1b_largest_fitting_name_and_no_leak_on_refusal() {
        let (_d, path) = fixture("h1b");
        let mut s = S::open(&path);
        let docs = s.lookup(ROOT_INODE, "docs");
        let empty = s.mkdir(ROOT_INODE, "empty");
        s.mk(empty, &n(MAX_FIT_NAME, 'm')).expect("4035 into an empty dir");
        s.mk(docs, &n(MAX_FIT_NAME, 'm')).expect("4035 into /docs");
        let r36 = s.mk(docs, &n(MAX_FIT_NAME + 1, 'z'));
        eprintln!("[h1b] 4036 result: {:?}", r36);
        s.commit();
        let s = S::open(&path);
        let (e, _) = s.list(empty);
        let (d, _) = s.list(docs);
        eprintln!("[h1b] empty={:?} docs={:?}", short(&e), short(&d));
        assert!(e.contains(&n(MAX_FIT_NAME, 'm')));
        assert!(d.contains(&n(MAX_FIT_NAME, 'm')) && d.contains(&"readme.txt".to_string()));
        assert!(r36.is_err());
        assert!(fsck_and_repair(&path, "h1b"));
    }

    /// H1 via names the kernel lets through FUSE (<= 1024 = FUSE_NAME_MAX):
    /// three short names, three 1024-byte names, then a fourth 1024-byte name.
    /// Count-midpoint split puts all four long entries (4164 B) in the right half.
    #[test]
    fn h1c_fuse_sized_1024_names_keep_siblings() {
        let (_d, path) = fixture("h1c");
        let mut s = S::open(&path);
        let dir = s.mkdir(ROOT_INODE, "d");
        for x in ["a", "b", "c"] { s.mk(dir, x).unwrap(); }
        for c in ['w', 'x', 'y'] { s.mk(dir, &n(1024, c)).unwrap(); }
        let (before, _) = s.list(dir);
        let r = s.mk(dir, &n(1024, 'z'));
        eprintln!("[h1c] 4th 1024-byte insert: {:?}", r.as_ref().map(|_| ()).map_err(|e| e.clone()));
        s.commit();
        let s = S::open(&path);
        let (after, _) = s.list(dir);
        eprintln!("[h1c] before={:?}\n[h1c] after={:?}", short(&before), short(&after));
        let clean = fsck_and_repair(&path, "h1c");
        for name in &before {
            assert!(after.contains(name), "entry {:?} lost", short(&[name.clone()]));
        }
        assert!(r.is_ok(), "a 1024-byte name fits a node on its own; the insert should succeed");
        assert!(clean);
    }

    /// H1 via rename (same dir): rename "d" to a 1024-byte name.
    #[test]
    fn h1d_rename_to_1024_name_keeps_siblings() {
        let (_d, path) = fixture("h1d");
        let mut s = S::open(&path);
        let dir = s.mkdir(ROOT_INODE, "d");
        for x in ["a", "b", "c", "d"] { s.mk(dir, x).unwrap(); }
        for c in ['w', 'x', 'y'] { s.mk(dir, &n(1024, c)).unwrap(); }
        let (before, _) = s.list(dir);
        let r = {
            let S { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = s;
            vol.rename_dir_entry_with_omap(dev, alloc, omap, dir, "d", &n(1024, 'z')).map(|_| ())
        };
        eprintln!("[h1d] rename result: {:?}", r);
        s.commit();
        let s = S::open(&path);
        let (after, _) = s.list(dir);
        eprintln!("[h1d] before={:?}\n[h1d] after={:?}", short(&before), short(&after));
        let clean = fsck_and_repair(&path, "h1d");
        let expect_d = r.is_err();
        for name in before.iter().filter(|x| expect_d || x.as_str() != "d") {
            assert!(after.contains(name), "entry {:?} lost by rename", short(&[name.clone()]));
        }
        assert!(clean);
    }

    /// H1 review (Jim): the 255-byte limit is for NEW names only. A longer
    /// name that already exists must stay reachable: the handlers for
    /// lookup, unlink, rmdir and rename's old name take `existing_name`, and
    /// the volume can look such an entry up, rename it short and remove it.
    #[test]
    fn h1_existing_long_name_stays_reachable() {
        use std::ffi::OsStr;
        let long = n(300, 'L');
        assert_eq!(crate::fuse_fs::existing_name(OsStr::new(&long)), Ok(long.as_str()));
        assert_eq!(crate::fuse_fs::entry_name(OsStr::new(&long)), Err(libc::ENAMETOOLONG));

        let (_d, path) = fixture("h1x");
        let mut s = S::open(&path);
        let id = s.mk(ROOT_INODE, &long).unwrap(); // as created before the limit
        assert_eq!(s.lookup(ROOT_INODE, &long), id);
        {
            let S { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = s;
            vol.rename_dir_entry_with_omap(dev, alloc, omap, ROOT_INODE, &long, "short").unwrap();
        }
        assert_eq!(s.lookup(ROOT_INODE, "short"), id);
        {
            let S { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = s;
            vol.remove_dir_entry_with_omap(dev, alloc, omap, ROOT_INODE, "short").unwrap();
        }
        assert!(!s.list(ROOT_INODE).0.contains(&"short".to_string()));
    }

    /// H1 review (Jim, reasoned): after a leaf split has remapped the node's
    /// OID to its left half, running out of space for the parent (here the
    /// new root) used to drop the right half. Insert into a full one-leaf
    /// directory with k free blocks, for every k up to a success: a failed
    /// insert must leave every existing entry listed.
    #[test]
    fn h1e_enospc_during_split_keeps_entries() {
        let name = |i: usize| format!("{:03}{}", i, n(197, 'e'));
        let (_d, path) = fixture("h1e");
        let dir = {
            let mut s = S::open(&path);
            let dir = s.mkdir(ROOT_INODE, "d");
            // 19 entries of 213 bytes (+16 header) fill a 4064-byte node; the
            // 20th splits it, and the split leaf is the root.
            for i in 0..19 { s.mk(dir, &name(i)).unwrap(); }
            s.commit();
            dir
        };
        let mut failures = 0;
        for k in 0..80u64 {
            let p = path.with_extension(format!("k{}.img", k));
            std::fs::copy(&path, &p).unwrap();
            let mut s = S::open(&p);
            while s.alloc.free_count() > k { s.alloc.alloc().unwrap(); }
            let (before, _) = s.list(dir);
            let r: Result<(), String> = {
                let S { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = s;
                vol.create_inode_with_omap(dev, alloc, omap, InodeType::File)
                    .map_err(|e| e.to_string())
                    .and_then(|i| vol.add_dir_entry_with_omap(dev, alloc, omap, dir, &name(99),
                        i.id, InodeType::File).map_err(|e| e.to_string()))
            };
            let (after, dmg) = s.list(dir);
            std::fs::remove_file(&p).ok();
            if r.is_ok() {
                assert!(after.contains(&name(99)), "insert reported Ok but the entry is missing");
                assert!(s.vol.lookup_dir_entry_with_omap(&s.dev, &s.omap, dir, &name(0)).is_ok());
                break;
            }
            failures += 1;
            let lost: Vec<_> = before.iter().filter(|x| !after.contains(x)).collect();
            assert!(lost.is_empty(), "{} free: failed insert ({:?}) lost {} entries; damage {}",
                k, r.err(), lost.len(), dmg);
        }
        assert!(failures > 0, "the insert never ran out of space");
    }

    /// The same hazard one layer down, where no volume pre-check stands in
    /// front: a B-tree insert that splits the root leaf with k free blocks,
    /// for every k up to a success. A failure must leave every key readable.
    #[test]
    fn h1e_btree_enospc_during_split_keeps_keys() {
        let (_d, path) = fixture("h1f");
        let key = |i: usize| format!("{:03}{}", i, n(197, 'k')).into_bytes();
        let mut failures = 0;
        for k in 0..40u64 {
            let mut s = S::open(&path);
            let mut tree = crate::btree::BTree::new_versioned();
            for i in 0..19 {
                let S { ref dev, ref mut alloc, ref mut omap, .. } = s;
                tree.insert_with_omap(dev, alloc, omap, key(i), vec![1u8; 9]).unwrap();
            }
            while s.alloc.free_count() > k { s.alloc.alloc().unwrap(); }
            let r = {
                let S { ref dev, ref mut alloc, ref mut omap, .. } = s;
                tree.insert_with_omap(dev, alloc, omap, key(99), vec![1u8; 9])
            };
            let mut seen = Vec::new();
            let walk = tree.for_each_with_omap(&s.dev, &s.omap, |kk, _| { seen.push(kk.to_vec()); true });
            if r.is_ok() {
                assert!(seen.contains(&key(99)));
                break;
            }
            failures += 1;
            let lost = (0..19).filter(|&i| !seen.contains(&key(i))).count();
            assert!(walk.is_ok() && lost == 0, "{} free: failed insert ({:?}) lost {} keys (walk {:?})",
                k, r.err(), lost, walk.err());
        }
        assert!(failures > 0, "the insert never ran out of space");
    }

    /// H1 part 2: the FUSE handlers refuse names over the advertised 255.
    #[test]
    fn h1_fuse_names_over_255_are_enametoolong() {
        use std::ffi::OsStr;
        assert_eq!(crate::fuse_fs::entry_name(OsStr::new(&n(255, 'a'))), Ok(n(255, 'a').as_str()));
        assert_eq!(crate::fuse_fs::entry_name(OsStr::new(&n(256, 'a'))), Err(libc::ENAMETOOLONG));
        assert_eq!(crate::fuse_fs::entry_name(OsStr::new(&n(1024, 'a'))), Err(libc::ENAMETOOLONG));
    }
}

// ── #3 ─────────────────────────────────────────────────────────────

fn open_tx(path: &std::path::Path) -> (BlockDevice, Superblock, Allocator) {
    let (dev, alloc, sb) = open(path);
    let mut alloc = alloc;
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    (dev, sb, alloc)
}

fn overflow_of(dev: &BlockDevice, root: crate::block::BlockAddress, omap: &crate::omap::ObjectMap, id: u64)
    -> Option<crate::block::BlockAddress>
{
    let tree = crate::btree::BTree::with_root_versioned(root);
    let mut nodes = Vec::new();
    let mut found = None;
    tree.walk_all_with_omap(dev, omap, &mut nodes, |k, v| {
        if k.len() >= 8 && u64::from_le_bytes(k[..8].try_into().unwrap()) == id {
            if let Ok((_, ov)) = crate::inode::Inode::from_bytes_ext(v) { found = ov; }
        }
        Ok(())
    }).unwrap();
    found
}

/// #3: a snapshot-only file whose overflow chain is torn: fsck recorded
/// nothing, its data read as orphans, and fsck --repair freed it.
/// A fragmented file (overflow chain) that only snapshot "s1" still holds,
/// with one bit flipped in its chain head. Returns the data blocks.
fn snapshot_only_torn_chain(path: &std::path::Path) -> Vec<crate::block::BlockAddress> {
    let path = path.to_path_buf();
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 20000).unwrap();

    // 1. A fragmented file (> MAX_INLINE_EXTENTS extents → overflow chain).
    let file_id;
    {
        let (mut dev, mut sb, mut alloc) = open_tx(&path);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        file_id = f.id;
        for i in 0..300u64 {
            vol.write_at_with_omap(&dev, &mut alloc, &mut omap, f.id,
                i * 2 * BLOCK_SIZE as u64, &vec![(i % 251) as u8 + 1; BLOCK_SIZE]).unwrap();
        }
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "big", f.id, InodeType::File).unwrap();
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }

    // 2. Snapshot it (same sequence as main.rs run_snapshot_create).
    {
        let (mut dev, mut sb, mut alloc) = open_tx(&path);
        let (vrec, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut catalog = crate::snapshot::SnapshotCatalog::new();
        let mut container_omap = crate::fuse_fs::load_container_omap(&sb);
        crate::snapshot::snapshot_create(&dev, &mut alloc, &omap, &sb, &mut catalog,
            &mut container_omap, "s1", vrec.volume_id).unwrap();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.snapshot_catalog_root = catalog.root();
        alloc.flush(&mut dev).unwrap();
        crate::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }

    // 3. Delete the file from the live volume: only the snapshot holds it now.
    let (ov_head, data_blocks) = {
        let (mut dev, mut sb, mut alloc) = open_tx(&path);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let ov = overflow_of(&dev, record.inode_tree_root, &omap, file_id)
            .expect("fixture: file must have an overflow chain");
        let (_chain, exts) = crate::inode::collect_overflow_blocks(&dev, ov, crate::block::KEY_VOLUME_DEFAULT).unwrap();
        let data: Vec<crate::block::BlockAddress> = exts.iter().filter(|e| !e.is_hole())
            .flat_map(|e| (0..e.count).map(move |i| e.start + i)).collect();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        vol.remove_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "big").unwrap();
        vol.delete_inode_with_omap(&dev, &mut alloc, &mut omap, file_id).unwrap();
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
        // One more commit so the retained generation is post-delete.
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
        (ov, data)
    };
    assert!(data_blocks.len() >= 300);

    {
        let (mut dev, sb, alloc) = open_tx(&path);
        let r = crate::fsck::fsck(&mut dev, &alloc, &sb);
        let nonrc = r.findings.iter().filter(|f| matches!(f.severity, crate::fsck::Severity::Error | crate::fsck::Severity::Critical) && f.category != "refcount").count();
        eprintln!("AUDIT pre-damage: clean={} refcount_mismatches={} other errors={}", r.is_clean(), r.refcount_mismatches, nonrc);
        assert_eq!(nonrc, 0, "fixture: unexpected non-refcount errors:\n{}", r);
        for &b in &data_blocks { assert!(alloc.is_used(b).unwrap()); }
    }

    // 4. One bit of damage in the snapshot-only overflow chain block.
    {
        let dev = BlockDevice::open(&path).unwrap();
        let mut buf = zero_block();
        dev.read_block_raw(ov_head, &mut buf).unwrap();
        buf[100] ^= 0x01;
        dev.write_block(ov_head, &buf).unwrap();
        dev.sync().unwrap();
    }

    data_blocks
}

#[test]
fn f3_snapshot_overflow_walk_failure_blocks_repair() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("snapov.img");
    let data_blocks = snapshot_only_torn_chain(&path);
    let (mut dev, mut sb, mut alloc) = open_tx(&path);
    let r = crate::fsck::fsck(&mut dev, &alloc, &sb);
    let snap_errs = r.findings.iter().filter(|f| f.category == "snapshot"
        && matches!(f.severity, crate::fsck::Severity::Error | crate::fsck::Severity::Critical)).count();
    let orphans = r.findings.iter().filter(|f| f.message.contains("orphan")).count();
    eprintln!("AUDIT fsck: snapshot errors={} orphan findings={} reachable_incomplete={}",
        snap_errs, orphans, r.reachable_incomplete);

    let rep = crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb);
    match &rep {
        Ok(rr) => eprintln!("AUDIT repair: Ok, orphans_freed={} post_clean={}",
            rr.orphans_freed, rr.post_repair_clean),
        Err(e) => eprintln!("AUDIT repair refused: {}", e),
    }
    let freed = data_blocks.iter().filter(|&&b| !alloc.is_used(b).unwrap()).count();
    eprintln!("AUDIT snapshot-held data blocks now FREE: {} of {}", freed, data_blocks.len());
    assert_eq!(freed, 0, "fsck --repair freed {} data blocks a live snapshot holds", freed);
}

// ── #4 ─────────────────────────────────────────────────────────────

/// #4: recover_orphans (crash-mount, rollback) freed a live file's data when
/// its overflow chain could not be read: the failure was only printed.
#[test]
fn f4_recover_orphans_keeps_data_behind_unreadable_overflow_chain() {
    let (_d, path) = fixture("ovf");
    let (data_blocks, ov_first);
    {
        let (mut dev, mut alloc, mut sb) = open(&path);
        let (mut vol, mut omap) = load(&dev, &sb);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        // Every other block: 260 data extents separated by holes.
        for k in 0..260u64 {
            vol.write_at_with_omap(&dev, &mut alloc, &mut omap, f.id, 2 * k * BLOCK_SIZE as u64,
                &vec![0x5A; BLOCK_SIZE]).unwrap();
        }
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "frag.bin", f.id, InodeType::File).unwrap();
        let ino = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
        assert!(ino.needs_overflow(), "file has only {} extents", ino.extents.len());
        data_blocks = ino.extents.iter().filter(|e| !e.is_hole())
            .flat_map(|e| e.start..e.start + e.count).collect::<Vec<u64>>();
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
        // Find the overflow head from the raw inode record.
        let (vol2, omap2) = load(&dev, &sb);
        let _ = &vol2;
        let raw = crate::btree::BTree::with_root(sb.volume_root)
            .search_with_omap(&dev, &omap2, &f.id.to_le_bytes()).unwrap().unwrap();
        ov_first = crate::inode::Inode::from_bytes_ext(&raw).unwrap().1.expect("no overflow addr");
    }
    // One flipped byte in the overflow block (bit rot / torn write).
    {
        let dev = BlockDevice::open(&path).unwrap();
        let mut b = zero_block();
        dev.read_block(ov_first, &mut b).unwrap();
        b[100] ^= 0xFF;
        dev.write_block(ov_first, &b).unwrap();
        dev.sync().unwrap();
    }
    let (mut dev, mut alloc, sb) = open(&path);
    let rep = crate::checkpoint::recover_orphans(&mut dev, &mut alloc, &sb).unwrap();
    let freed_live = data_blocks.iter().filter(|&&b| alloc.is_free(b).unwrap()).count();
    eprintln!("AUDIT F4: overflow head {} corrupted; recover_orphans reclaimed {} blocks, unwalked={:?}; \
               {} of {} live data blocks of frag.bin now FREE",
        ov_first, rep.blocks_reclaimed, rep.unwalked, freed_live, data_blocks.len());
    assert_eq!(freed_live, 0, "AUDIT F4 CONFIRMED: recover_orphans freed live file data");
}

// ── F5: exclusive space ignores blocks a snapshot references twice ──

/// #4, snapshot side (the audit's SUSPECTED sites): the sweep's snapshot walk
/// dropped an unreadable chain with `if let Ok`, so the same snapshot-only
/// file as #3 was freed by recover_orphans.
#[test]
fn f4_recover_orphans_keeps_snapshot_data_behind_unreadable_chain() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("snapov4.img");
    let data_blocks = snapshot_only_torn_chain(&path);
    let (mut dev, sb, mut alloc) = open_tx(&path);
    let rep = crate::checkpoint::recover_orphans(&mut dev, &mut alloc, &sb).unwrap();
    let freed = data_blocks.iter().filter(|&&b| !alloc.is_used(b).unwrap()).count();
    eprintln!("AUDIT F4s: reclaimed {} unwalked={:?}; snapshot data FREE: {} of {}",
        rep.blocks_reclaimed, rep.unwalked, freed, data_blocks.len());
    assert_eq!(freed, 0, "recover_orphans freed {} blocks a live snapshot holds", freed);
}

// ── #5 ─────────────────────────────────────────────────────────────

/// #5: the retained-checkpoint walk covered only the legacy-mirror volume, so
/// another volume's blocks held only by the previous checkpoint were freed
/// by repair and the rollback gate approved a checkpoint it never walked.
#[test]
fn f5_retained_generation_covers_every_volume() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("retain.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 8000).unwrap();
    crate::fuse_fs::volume_create(img, "B", 0, 0, None).unwrap();

    // c1: volume B writes X.
    let x_id;
    {
        let (mut dev, mut sb, mut alloc) = open_tx(&path);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "B", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        x_id = f.id;
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![0x5Au8; 20 * BLOCK_SIZE]).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "x", f.id, InodeType::File).unwrap();
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }
    // c2: root commits (legacy mirror now = root).
    {
        let (mut dev, mut sb, mut alloc) = open_tx(&path);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, b"r").unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "r", f.id, InodeType::File).unwrap();
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }
    let c2_seq;
    let x_blocks: Vec<crate::block::BlockAddress>;
    // c3: a live session on B deletes X and commits with the RETAINING commit
    // (what a mount does between intervals), then the process dies.
    {
        let (mut dev, mut sb, mut alloc) = open_tx(&path);
        c2_seq = sb.checkpoint_seq;
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "B", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let xi = vol.get_inode_with_omap(&dev, &omap, x_id).unwrap();
        x_blocks = xi.extents.iter().filter(|e| !e.is_hole())
            .flat_map(|e| (0..e.count).map(move |i| e.start + i)).collect();
        vol.remove_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "x").unwrap();
        vol.delete_inode_with_omap(&dev, &mut alloc, &mut omap, x_id).unwrap();
        vol.sync_record();
        omap.flush(&dev, &mut alloc).unwrap();
        sb.volume_root = vol.inode_tree_root();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut container_omap = crate::fuse_fs::load_container_omap(&sb);
        let mut catalog = crate::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
        container_omap.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
        alloc.flush(&mut dev).unwrap();
        crate::checkpoint::checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap();
        // crash: no release
    }
    assert!(!x_blocks.is_empty());

    let (mut dev, mut sb, mut alloc) = open_tx(&path);
    let prev = crate::checkpoint::previous_checkpoint(&dev, sb.checkpoint_seq).unwrap();
    eprintln!("AUDIT prev seq={} (c2={})", prev.checkpoint_seq, c2_seq);
    let held = x_blocks.iter().filter(|&&b| alloc.is_used(b).unwrap()).count();
    eprintln!("AUDIT X blocks still allocated (retained for c2): {} of {}", held, x_blocks.len());

    let r = crate::fsck::fsck(&mut dev, &alloc, &sb);
    let orphans = r.findings.iter().filter(|f| f.message.contains("orphan")).count();
    eprintln!("AUDIT fsck clean={} orphan findings={} retained_blocks={}",
        r.is_clean(), orphans, r.retained_blocks);

    let rep = crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb);
    match &rep {
        Ok(rr) => eprintln!("AUDIT repair: Ok orphans_freed={}", rr.orphans_freed),
        Err(e) => eprintln!("AUDIT repair refused: {}", e),
    }
    let freed = x_blocks.iter().filter(|&&b| !alloc.is_used(b).unwrap()).count();
    eprintln!("AUDIT X blocks freed by repair: {} of {}", freed, x_blocks.len());
    // t-2153 (#16 follow-up): repair may free X, but only after its own
    // commits have moved c2 out of retention (two generations back), so the
    // repair ends clean. What #5 forbids is freeing blocks the RETAINED
    // generation holds, and the gate below blessing c2 regardless.
    if freed > 0 {
        let prev_now = crate::checkpoint::previous_checkpoint(&dev, sb.checkpoint_seq)
            .map(|p| p.checkpoint_seq);
        assert_ne!(prev_now, Some(c2_seq),
            "repair freed {} blocks of c2 while c2 is still the retained generation", freed);
        assert!(rep.as_ref().map_or(false, |r| r.post_repair_clean),
            "repair freed c2's blocks yet did not end clean");
    }

    // Rollback gate over c2, AFTER repair freed its blocks.
    let c2 = crate::checkpoint::checkpoint_rollback(&mut dev, c2_seq);
    if let Ok(c2) = c2 {
        let (missing, unwalked) = crate::fsck::checkpoint_missing_blocks(&dev, &c2, &alloc);
        let x_missing = x_blocks.iter().filter(|b| missing.contains(b)).count();
        eprintln!("AUDIT rollback gate on c2: missing={} (of which X: {}) unwalked={:?}",
            missing.len(), x_missing, unwalked);
        assert!(freed == 0 || x_missing > 0 || !unwalked.is_empty(),
            "rollback gate blesses c2 although {} of its blocks are free", freed);
    } else {
        eprintln!("AUDIT checkpoint_rollback(c2) failed: {:?}", c2.err());
    }
}

// ── #6 ─────────────────────────────────────────────────────────────

/// #6: truncate released the tail blocks before its fallible steps; on a
/// full container the failed truncate left the inode pointing at rc-0 blocks.
#[test]
fn f6_truncate_enospc_keeps_inode_blocks_referenced() {
    let (_d, path) = fixture("f6");
    let (mut dev, mut alloc, mut sb) = open(&path);
    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![7u8; 20 * BLOCK_SIZE]).unwrap();
    vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "big.bin", f.id, InodeType::File).unwrap();
    // Commit so the file's blocks belong to a durable checkpoint (tail CoW must relocate).
    vol.sync_record();
    omap.flush(&dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap();

    // Container full (metadata allocations are not reserve-limited).
    let mut n = 0;
    while alloc.alloc().is_ok() { n += 1; }
    eprintln!("exhausted pool with {} allocations, free={}", n, alloc.free_count());

    let before = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
    let r = vol.truncate_with_omap(&dev, &mut alloc, &mut omap, f.id, 5 * BLOCK_SIZE as u64 + 100);
    eprintln!("truncate result: {:?}", r.as_ref().err().map(|e| e.to_string()));
    assert!(r.is_err());
    let after = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
    let dangling: Vec<_> = after.all_block_addrs()
        .filter(|a| alloc.refcount(*a).unwrap() == 0).collect();
    eprintln!("stored inode size {}->{}; {} referenced blocks now have refcount 0",
        before.size, after.size, dangling.len());
    assert!(dangling.is_empty(), "failed truncate left {} reachable blocks at rc=0", dangling.len());
}


// ── #6b ────────────────────────────────────────────────────────────
// The audit's SUSPECTED sites of the same release-before-persist order. Each
// test faults the Nth device write of one operation on committed data, for
// every N up to a run that succeeds, and checks the inodes that must still be
// readable for a block whose refcount is gone.
//
// Faultdev cannot reach these: operations write into the block cache and
// the device sees nothing until commit. Running out of space can: every
// allocation inside an operation is a point where it may stop.

/// ENOSPC sweep: run `op` on a fresh copy of the committed image with exactly
/// k blocks left, for k = 0, 1, 2... until it succeeds. After each failure the
/// inodes `still_linked` returns must reference no rc-0 block.
fn fault_sweep(
    tag: &str,
    setup: impl FnOnce(&std::path::Path) -> Vec<crate::inode::InodeId>,
    mut op: impl FnMut(&mut BlockDevice, &mut Allocator, &Superblock, &[crate::inode::InodeId])
        -> (Result<(), String>, Volume, crate::omap::ObjectMap),
    mut still_linked: impl FnMut(&BlockDevice, &Volume, &crate::omap::ObjectMap, crate::inode::InodeId)
        -> Option<crate::inode::Inode>,
) -> (u64, Vec<String>) {
    let (_d, path) = fixture(tag);
    let ids = setup(&path);
    let mut failures = 0;
    let mut bad = Vec::new();
    for k in 0..200u64 {
        let p = path.with_extension(format!("k{}.img", k));
        std::fs::copy(&path, &p).unwrap();
        let (mut dev, mut alloc, sb) = open(&p);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);
        while alloc.free_count() > k {
            alloc.alloc().unwrap();
        }
        // The check reads through the volume and omap the operation left in
        // memory: that, with `alloc`, is the state the next commit writes.
        let (r, vol, omap) = op(&mut dev, &mut alloc, &sb, &ids);
        if r.is_ok() { std::fs::remove_file(&p).ok(); break; }
        failures += 1;
        for &id in &ids {
            if let Some(ino) = still_linked(&dev, &vol, &omap, id) {
                let dangling: Vec<_> = ino.all_block_addrs()
                    .filter(|a| alloc.refcount(*a).unwrap() == 0).collect();
                if !dangling.is_empty() {
                    bad.push(format!("{} free: failed ({:?}), inode {} keeps {} rc-0 blocks {:?} of {:?}",
                        k, r.as_ref().err(), id, dangling.len(), dangling,
                        ino.extents.iter().map(|e| (e.start, e.count)).collect::<Vec<_>>()));
                }
            }
        }
        std::fs::remove_file(&p).ok();
    }
    (failures, bad)
}

/// A committed file of `blocks` blocks filled with `fill`, linked at `name`.
fn committed_file(path: &std::path::Path, name: &str, blocks: usize, fill: u8) -> crate::inode::InodeId {
    let (mut dev, mut alloc, mut sb) = open(path);
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![fill; blocks * BLOCK_SIZE]).unwrap();
    vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, name, f.id, InodeType::File).unwrap();
    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    f.id
}

fn root_vol(dev: &BlockDevice, sb: &Superblock) -> (Volume, crate::omap::ObjectMap) {
    let (record, omap) = crate::fuse_fs::load_volume(dev, sb, "root", false).unwrap();
    (Volume::open_versioned(record, sb.sampling_factor), omap)
}

fn inode_of(dev: &BlockDevice, vol: &Volume, omap: &crate::omap::ObjectMap, id: crate::inode::InodeId)
    -> Option<crate::inode::Inode>
{
    vol.get_inode_with_omap(dev, omap, id).ok()
}

fn report_6b(site: &str, failures: u64, bad: &[String]) {
    eprintln!("AUDIT 6b {}: {} failed runs, {} with rc-0 blocks {:?}", site, failures, bad.len(),
        bad.iter().take(3).collect::<Vec<_>>());
    assert!(failures > 0, "{}: it never ran out of space", site);
    assert!(bad.is_empty(), "{}: a failed operation left a linked inode at rc-0 blocks", site);
}

/// 6b write_data_bulk: overwriting committed blocks CoWs each one, releasing
/// the old block at once, and stores the inode only after the loop. Did NOT
/// reproduce on 972580c (every failure left the inode consistent), so the
/// code is unchanged; kept as a guard.
#[test]
fn f6b_overwrite_write_enospc_never_leaves_rc0_blocks() {
    let (f, bad) = fault_sweep("w6b",
        |p| vec![committed_file(p, "w.bin", 12, 3)],
        |dev, alloc, sb, ids| {
            let (mut vol, mut omap) = root_vol(dev, sb);
            let r = vol.write_at_with_omap(dev, alloc, &mut omap, ids[0], 0, &vec![9u8; 12 * BLOCK_SIZE])
                .map(|_| ()).map_err(|e| e.to_string());
            (r, vol, omap)
        },
        inode_of);
    report_6b("write_data_bulk", f, &bad);
}

/// 6b clone.rs:197: reflinking onto a file that has data released the
/// destination's blocks before storing its new extents.
#[test]
fn f6b_reflink_onto_existing_enospc_never_leaves_rc0_blocks() {
    let (f, bad) = fault_sweep("c6b",
        |p| vec![committed_file(p, "src.bin", 6, 1), committed_file(p, "dst.bin", 6, 2)],
        |dev, alloc, sb, ids| {
            let (mut vol, mut omap) = root_vol(dev, sb);
            let r = crate::clone::clone_blocks_to_existing_with_omap(dev, alloc, &mut vol, &mut omap, ids[0], ids[1])
                .map(|_| ()).map_err(|e| e.to_string());
            (r, vol, omap)
        },
        inode_of);
    report_6b("clone_blocks_to_existing", f, &bad);
}

/// 6b clone.rs:342: a range clone unrefs each replaced destination block
/// before the inode update that drops it.
#[test]
fn f6b_clone_range_enospc_never_leaves_rc0_blocks() {
    let (f, bad) = fault_sweep("r6b",
        |p| vec![committed_file(p, "src.bin", 6, 1), committed_file(p, "dst.bin", 6, 2)],
        |dev, alloc, sb, ids| {
            let (mut vol, mut omap) = root_vol(dev, sb);
            let r = crate::clone::clone_range_with_omap(dev, alloc, &mut vol, &mut omap, ids[0], ids[1],
                0, 0, 4 * BLOCK_SIZE as u64, sb.sampling_factor)
                .map(|_| ()).map_err(|e| e.to_string());
            (r, vol, omap)
        },
        inode_of);
    report_6b("clone_range", f, &bad);
}

/// 6b volume.rs cross-volume move: the source's blocks were released before
/// its directory entry was removed. Did NOT reproduce on 972580c under
/// ENOSPC (no failure lands between the two), so the code is unchanged; kept
/// as a guard.
#[test]
fn f6b_cross_volume_move_enospc_never_leaves_rc0_blocks() {
    let (f, bad) = fault_sweep("m6b",
        |p| {
            crate::fuse_fs::volume_create(p.to_str().unwrap(), "B", 0, 0, None).unwrap();
            vec![committed_file(p, "mv.bin", 6, 4)]
        },
        |dev, alloc, sb, _ids| {
            let (mut sv, mut so) = root_vol(dev, sb);
            let (brec, mut bo) = crate::fuse_fs::load_volume(dev, sb, "B", false).unwrap();
            let mut bv = Volume::open_versioned(brec, sb.sampling_factor);
            let r = crate::volume::move_file_cross_volume(dev, alloc, &mut sv, &mut so, &mut bv, &mut bo,
                ROOT_INODE, "mv.bin", ROOT_INODE, "mv.bin")
                .map(|_| ()).map_err(|e| e.to_string());
            (r, sv, so)
        },
        // Only a file still linked in the source must stay readable.
        |dev, vol, omap, id| {
            let linked = vol.lookup_dir_entry_with_omap(dev, omap, ROOT_INODE, "mv.bin").ok().flatten();
            linked.filter(|e| e.inode_id == id).and_then(|_| vol.get_inode_with_omap(dev, omap, id).ok())
        });
    report_6b("move_file_cross_volume", f, &bad);
}

/// Jim's residual on PR #7: the cross-volume move released the source's
/// blocks before removing its entry and deleting its inode. Unlike the 6b
/// guard above, this checks every surviving source inode, linked or not: an
/// orphan naming rc-0 blocks is released again by the next orphan sweep.
#[test]
fn move_failure_never_leaves_a_source_inode_at_rc0_blocks() {
    let (f, bad) = fault_sweep("mvo",
        |p| {
            crate::fuse_fs::volume_create(p.to_str().unwrap(), "B", 0, 0, None).unwrap();
            vec![committed_file(p, "mv.bin", 6, 4)]
        },
        |dev, alloc, sb, _ids| {
            let (mut sv, mut so) = root_vol(dev, sb);
            let (brec, mut bo) = crate::fuse_fs::load_volume(dev, sb, "B", false).unwrap();
            let mut bv = Volume::open_versioned(brec, sb.sampling_factor);
            let r = crate::volume::move_file_cross_volume(dev, alloc, &mut sv, &mut so, &mut bv, &mut bo,
                ROOT_INODE, "mv.bin", ROOT_INODE, "mv.bin")
                .map(|_| ()).map_err(|e| e.to_string());
            (r, sv, so)
        },
        inode_of);
    report_6b("move_file_cross_volume (any source inode)", f, &bad);
}

/// #6 ordering: truncate a committed file with k free blocks, every k. Its
/// tail CoW released the old block at once and the removed blocks came first.
#[test]
fn f6_truncate_enospc_sweep_never_leaves_rc0_blocks() {
    let (f, bad) = fault_sweep("t6",
        |p| vec![committed_file(p, "t.bin", 20, 7)],
        |dev, alloc, sb, ids| {
            let (mut vol, mut omap) = root_vol(dev, sb);
            let r = vol.truncate_with_omap(dev, alloc, &mut omap, ids[0], 5 * BLOCK_SIZE as u64 + 100)
                .map_err(|e| e.to_string());
            (r, vol, omap)
        },
        inode_of);
    report_6b("truncate", f, &bad);
}

// ── #8 ─────────────────────────────────────────────────────────────
// Jim's fs-d repros: a 41-block DAG (every level's 16 children are the
// same node) passes checksum, ordering and count checks, and the walk visited
// 16^40 leaves. Reached from mount (Allocator::load) and fsck.
mod f8 {
    use crate::allocator::Allocator;
    use crate::block::BlockDevice;
    use crate::btree::{BTree, BTreeNode};
    use crate::checkpoint::FIRST_DATA_BLOCK;
    use std::time::Duration;
    use tempfile::TempDir;

    /// Build `levels` internal levels, each a single node whose `fanout` children
    /// all point at the next level's single node; bottom is one leaf. 0 cycles,
    /// passes checksums, ordering and child-count checks.
    fn build_dag(dev: &BlockDevice, base: u64, levels: u64, fanout: usize) -> u64 {
        let leaf_addr = base + levels;
        let mut leaf = BTreeNode::new_leaf();
        leaf.keys.push(7u64.to_le_bytes().to_vec());
        leaf.values.push(3u32.to_le_bytes().to_vec());
        dev.write_block_plain(leaf_addr, &leaf.to_block().unwrap()).unwrap();
        for lvl in (0..levels).rev() {
            let addr = base + lvl;
            let child = addr + 1;
            let mut n = BTreeNode::new_internal();
            for k in 1..fanout {
                n.keys.push((k as u64).to_be_bytes().to_vec());
            }
            n.children = vec![child; fanout];
            dev.write_block_plain(addr, &n.to_block().unwrap()).unwrap();
        }
        dev.sync().unwrap();
        base
    }

    fn finishes_within<F: FnOnce() + Send + 'static>(secs: u64, f: F) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || { f(); let _ = tx.send(()); });
        rx.recv_timeout(Duration::from_secs(secs)).is_ok()
    }

    #[test]
    fn f8_btree_dag_for_each_terminates() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("dag.img");
        let dev = BlockDevice::create(&path, 200).unwrap();
        let root = build_dag(&dev, 100, 40, 16);
        drop(dev);
        let done = finishes_within(20, move || {
            let dev = BlockDevice::open(&path).unwrap();
            let mut n = 0u64;
            let r = BTree::with_root(root).plain().for_each(&dev, |_k, _v| { n += 1; true });
            eprintln!("for_each returned {:?} after {} leaf visits", r.is_ok(), n);
            let _ = dir;
        });
        assert!(done, "BTree::for_each on a 41-block DAG did not finish in 20s (16^40 leaf visits)");
    }

    #[test]
    fn f8_allocator_load_dag_refcount_tree_terminates() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("dag2.img");
        let total = 400u64;
        let dev = BlockDevice::create(&path, total).unwrap();
        let root = build_dag(&dev, 300, 40, 16);
        drop(dev);
        let done = finishes_within(20, move || {
            let mut dev = BlockDevice::open(&path).unwrap();
            let r = Allocator::load(&mut dev, 1, FIRST_DATA_BLOCK, root, total, 0);
            eprintln!("Allocator::load returned ok={}", r.is_ok());
            let _ = dir;
        });
        assert!(done, "Allocator::load (mount path) with a DAG refcount tree did not finish in 20s");
    }
}

// ── #9 ─────────────────────────────────────────────────────────────

/// #9: rescue wrote orphans through a `lost+found` symlink the image planted,
/// outside its output directory.
#[test]
fn f9_rescue_never_writes_through_image_symlinks() {
    let dir = TempDir::new().unwrap();
    let outside = dir.path().join("OUTSIDE");
    std::fs::create_dir_all(&outside).unwrap();
    let path = dir.path().join("evil.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();
    {
        let (mut dev, mut sb, mut alloc) = open_tx(&path);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);
        let l = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::Symlink).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, l.id,
            outside.to_str().unwrap().as_bytes()).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "lost+found", l.id, InodeType::Symlink).unwrap();
        // One unlinked inode. Rescue walks a HashMap, so the symlink comes
        // before the orphan in about half of the runs; without the fix each
        // such run writes the orphan outside. 40 runs: a miss is 2^-40
        // (it was 8 orphans x 10 runs, about 31% misses; Jim, PR #7).
        for _ in 0..1 {
            let o = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
            vol.write_file_with_omap(&dev, &mut alloc, &mut omap, o.id, b"PWNED\n").unwrap();
        }
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
        // Destroy the ring (the rescue precondition).
        let zero = zero_block();
        for slot in 0..crate::checkpoint::CHECKPOINT_AREA_BLOCKS {
            dev.write_block(slot, &zero).unwrap();
        }
        dev.sync().unwrap();
    }
    let mut escaped = 0;
    for attempt in 0..40 {
        let out = dir.path().join(format!("out{}", attempt));
        let rep = crate::rescue::rescue(&path, &out, &crate::rescue::RescueOptions::default());
        if attempt == 0 { eprintln!("AUDIT rescue result: {:?}", rep.as_ref().map(|r| r.files_written));
            eprintln!("AUDIT manifest:\n{}", std::fs::read_to_string(out.join("MANIFEST.tsv")).unwrap_or_default()); }
        escaped = std::fs::read_dir(&outside).unwrap().count();
        if escaped > 0 { break; }
    }
    let names: Vec<_> = std::fs::read_dir(&outside).unwrap()
        .map(|e| e.unwrap().file_name()).collect();
    eprintln!("AUDIT files written OUTSIDE the output dir: {:?}", names);
    assert_eq!(escaped, 0, "rescue wrote {} file(s) outside its output directory", escaped);
}

// ── #11 ────────────────────────────────────────────────────────────
// Jim's fs-d repro: an encrypted image whose recorded CRCs predate the
// ciphertext convention (plaintext CRCs, sub_version < 11).
mod f11 {
    use crate::allocator::Allocator;
    use crate::block::{BlockDevice, BLOCK_SIZE};
    use crate::checkpoint::FIRST_DATA_BLOCK;
    use crate::inode::InodeType;
    use crate::volume::{Volume, VolumeError};
    use tempfile::TempDir;

    pub(super) fn setup(total_blocks: u64) -> (TempDir, BlockDevice, Allocator) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.img");
        let dev = BlockDevice::create(&path, total_blocks).unwrap();
        let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
        for _ in 0..(FIRST_DATA_BLOCK + 2) {
            alloc.alloc().unwrap();
        }
        (dir, dev, alloc)
    }

    fn corrupt_platter_byte(dir: &TempDir, addr: u64) {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().read(true).write(true)
            .open(dir.path().join("test.img")).unwrap();
        let off = addr * BLOCK_SIZE as u64;
        let mut b = [0u8; 1];
        f.seek(SeekFrom::Start(off)).unwrap();
        f.read_exact(&mut b).unwrap();
        b[0] ^= 0xFF;
        f.seek(SeekFrom::Start(off)).unwrap();
        f.write_all(&b).unwrap();
        f.sync_all().unwrap();
    }

    fn data_blocks(inode: &crate::inode::Inode) -> Vec<u64> {
        let mut v = Vec::new();
        for e in &inode.extents {
            if e.is_hole() { continue; }
            for i in 0..e.count { v.push(e.start + i); }
        }
        v
    }
    #[test]
    fn f11_legacy_plaintext_checksums_read_intact_data() {
        let (_dir, mut dev, mut alloc) = setup(500);
        dev.set_encryption_key(crate::crypto::Vek::generate(), FIRST_DATA_BLOCK);
        let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
        vol.sampling_factor = 1;
        let f = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
        let data: Vec<u8> = (0..BLOCK_SIZE * 2).map(|i| (i * 7) as u8).collect();
        vol.write_file(&mut dev, &mut alloc, f.id, &data).unwrap();
        dev.sync().unwrap();
        let inode = vol.get_inode(&dev, f.id).unwrap();
        for (i, b) in data_blocks(&inode).into_iter().enumerate() {
            let plain = &data[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE];
            alloc.record_checksum(b, crate::checksum::crc32c(plain)); // legacy convention
        }
        alloc.flush(&mut dev).unwrap();
        let r = vol.read_at(&dev, &alloc, f.id, 0, data.len() as u64);
        match r {
            Ok(got) => assert_eq!(got, data),
            Err(e) => panic!("intact legacy encrypted data refused: {}", e),
        }
    }

    /// The legacy CRC still catches rot: same image, one byte flipped on
    /// the platter, and the read must fail instead of returning garbage.
    #[test]
    fn f11_legacy_plaintext_checksums_still_detect_rot() {
        let (dir, mut dev, mut alloc) = setup(500);
        dev.set_encryption_key(crate::crypto::Vek::generate(), FIRST_DATA_BLOCK);
        let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
        vol.sampling_factor = 1;
        let f = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
        let data: Vec<u8> = (0..BLOCK_SIZE * 2).map(|i| (i * 7) as u8).collect();
        vol.write_file(&mut dev, &mut alloc, f.id, &data).unwrap();
        dev.sync().unwrap();
        let inode = vol.get_inode(&dev, f.id).unwrap();
        let blocks = data_blocks(&inode);
        for (i, &b) in blocks.iter().enumerate() {
            let plain = &data[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE];
            alloc.record_checksum(b, crate::checksum::crc32c(plain));
        }
        alloc.flush(&mut dev).unwrap();
        dev.sync().unwrap();
        assert_eq!(vol.read_at(&dev, &alloc, f.id, 0, data.len() as u64).unwrap(), data);
        corrupt_platter_byte(&dir, blocks[1]);
        let r = vol.read_at(&dev, &alloc, f.id, 0, data.len() as u64);
        assert!(matches!(r, Err(VolumeError::DataChecksumMismatch { addr, .. }) if addr == blocks[1]),
            "rot on a legacy image was not caught: {:?}", r.map(|g| g == data));
    }
}

// ── #7 ─────────────────────────────────────────────────────────────

/// #7: overwriting clones relocated shared blocks without charging them, so
/// 10 clones of an 8-block file held 88 new blocks under a 16-block quota.
/// The writes now stop at the quota; the volume must hold no more than it.
#[test]
fn f7_clone_overwrite_is_charged_to_quota() {
    let (_d, path) = fixture("f7");
    let (mut dev, mut alloc, sb) = open(&path);
    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let base = vol.used_blocks();
    vol.record.quota_blocks = base + 16;

    let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![1u8; 8 * BLOCK_SIZE]).unwrap();
    let mut all = std::collections::HashSet::new();
    for round in 0..10u8 {
        let c = match crate::clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, f.id) {
            Ok(c) => c,
            Err(e) => { eprintln!("round {}: clone refused: {}", round, e); break; }
        };
        if let Err(e) = vol.write_at_with_omap(&dev, &mut alloc, &mut omap, c.id, 0, &vec![round + 2; 8 * BLOCK_SIZE]) {
            eprintln!("round {}: overwrite refused: {}", round, e);
            let ci = vol.get_inode_with_omap(&dev, &omap, c.id).unwrap();
            all.extend(ci.all_block_addrs());
            break;
        }
        let ci = vol.get_inode_with_omap(&dev, &omap, c.id).unwrap();
        all.extend(ci.all_block_addrs());
    }
    let fi = vol.get_inode_with_omap(&dev, &omap, f.id).unwrap();
    all.extend(fi.all_block_addrs());
    eprintln!("quota={} used_blocks={} distinct data blocks held by new files={}",
        vol.record.quota_blocks, vol.used_blocks(), all.len());
    assert!(all.len() as u64 <= vol.record.quota_blocks - base,
        "volume holds {} new data blocks with a quota headroom of 16 (used_blocks says {})",
        all.len(), vol.used_blocks() - base);
}


// ── unlink residual (Jim's review of PR #5) ────────────────────────

/// The last-link delete that unlink, release() and rename-over-a-target use:
/// run with k free blocks for every k. A failed delete must leave any inode
/// that still exists pointing only at blocks that still have a refcount.
#[test]
fn unlink_delete_failure_never_leaves_rc0_blocks() {
    let (f, bad) = fault_sweep("u6b",
        |p| vec![committed_file(p, "gone.bin", 8, 5)],
        |dev, alloc, sb, ids| {
            let (mut vol, mut omap) = root_vol(dev, sb);
            let inode = vol.get_inode_with_omap(dev, &omap, ids[0]).unwrap();
            let r = crate::fuse_fs::delete_then_release(dev, alloc, &mut vol, &mut omap, &inode)
                .map_err(|e| match e {
                    crate::fuse_fs::DeleteError::Delete(e) => format!("delete: {}", e),
                    crate::fuse_fs::DeleteError::Release(e) => format!("release: {}", e),
                });
            (r, vol, omap)
        },
        inode_of);
    report_6b("unlink (delete_then_release)", f, &bad);
}

// ── #7 follow-up (Jim, PR #7): the truncate-tail CoW is charged ─────
mod f7_truncate {
    use super::*;
    use crate::volume::VolumeError;

    const TAIL: u64 = 2 * BLOCK_SIZE as u64 + 100; // 3 logical blocks, partial tail

    /// A committed sole-owner file of 4 blocks truncated to 2 blocks + 100
    /// bytes holds 3 blocks: one removed, the tail relocated (+1 new, -1 old).
    #[test]
    fn f7_truncate_tail_sole_owner_used_blocks_exact() {
        let (_d, path) = fixture("f7ts");
        let id = committed_file(&path, "t.bin", 4, 3);
        let (dev, mut alloc, sb) = open(&path);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);
        let (mut vol, mut omap) = root_vol(&dev, &sb);
        let base = vol.used_blocks();
        vol.truncate_with_omap(&dev, &mut alloc, &mut omap, id, TAIL).unwrap();
        assert_eq!(vol.used_blocks(), base - 1, "4 blocks -> 3: used_blocks {} -> {}", base, vol.used_blocks());
    }

    /// A clone truncated the same way keeps every original block (the source
    /// still holds them) and adds its own relocated tail: +1. Then at a quota
    /// with no headroom the same truncate is refused rather than overrun.
    #[test]
    fn f7_truncate_tail_shared_used_blocks_exact_and_quota() {
        let (_d, path) = fixture("f7tc");
        let id = committed_file(&path, "t.bin", 4, 3);
        let (mut dev, mut alloc, sb) = open(&path);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);
        let (mut vol, mut omap) = root_vol(&dev, &sb);
        let c = crate::clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, id).unwrap();
        let base = vol.used_blocks();
        vol.truncate_with_omap(&dev, &mut alloc, &mut omap, c.id, TAIL).unwrap();
        assert_eq!(vol.used_blocks(), base + 1, "shared tail: used_blocks {} -> {}", base, vol.used_blocks());

        let c2 = crate::clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, id).unwrap();
        vol.record.quota_blocks = vol.used_blocks();
        let r = vol.truncate_with_omap(&dev, &mut alloc, &mut omap, c2.id, TAIL);
        assert!(matches!(r, Err(VolumeError::QuotaExceeded { .. })), "tail CoW past the quota: {:?}", r);
    }

    /// Guard: a tail allocated in this transaction is rewritten in place,
    /// so only the removed block comes off.
    #[test]
    fn f7_truncate_tail_in_place_used_blocks_exact() {
        let (_d, path) = fixture("f7ti");
        let (dev, mut alloc, sb) = open(&path);
        alloc.set_transaction_id(sb.checkpoint_seq + 1);
        let (mut vol, mut omap) = root_vol(&dev, &sb);
        let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![5u8; 4 * BLOCK_SIZE]).unwrap();
        let base = vol.used_blocks();
        vol.truncate_with_omap(&dev, &mut alloc, &mut omap, f.id, TAIL).unwrap();
        assert_eq!(vol.used_blocks(), base - 1);
    }

    /// The same on the plain (non-omap) path, `Volume::truncate`.
    #[test]
    fn f7_truncate_tail_plain_path_sole_owner_used_blocks_exact() {
        let (_dir, mut dev, mut alloc) = super::f11::setup(600);
        let mut vol = Volume::format(&mut dev, &mut alloc, 1, "test", 0, 0).unwrap();
        let f = vol.create_inode(&mut dev, &mut alloc, InodeType::File).unwrap();
        vol.write_file(&mut dev, &mut alloc, f.id, &vec![7u8; 4 * BLOCK_SIZE]).unwrap();
        alloc.seal_transaction(); // as after a durable checkpoint
        let base = vol.used_blocks();
        vol.truncate(&mut dev, &mut alloc, f.id, TAIL).unwrap();
        assert_eq!(vol.used_blocks(), base - 1, "plain path: used_blocks {} -> {}", base, vol.used_blocks());
    }
}
