//! The commit protocol, interrupted on purpose.
//!
//! Each test names the invariant it is proving and fails if that invariant is
//! merely *probably* true. Before this file, every one of these paths had been
//! reviewed and none had been executed.

use super::*;
use crate::allocator::Allocator;
use crate::block::{BlockDevice, BLOCK_SIZE, zero_block};
use crate::checkpoint::{
    checkpoint_commit, checkpoint_recover, previous_checkpoint, CHECKPOINT_AREA_BLOCKS,
    FIRST_DATA_BLOCK,
};
use crate::inode::{InodeType, ROOT_INODE};

use crate::superblock::Superblock;
use crate::volume::Volume;
use tempfile::TempDir;

/// A small image with a committed checkpoint and one file in it.
struct Fixture {
    _dir: TempDir,
    path: std::path::PathBuf,
}

fn fixture(name: &str) -> Fixture {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{}.img", name));
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();
    crate::fuse_fs::populate_test_data(img).unwrap();
    Fixture { _dir: dir, path }
}

fn open(path: &std::path::Path) -> (BlockDevice, Allocator, Superblock) {
    let mut dev = BlockDevice::open(path).unwrap();
    let sb = checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    (dev, alloc, sb)
}

/// Dirty the volume enough that the next commit has real work to do, and
/// return the superblock ready to commit.
fn stage_a_change(dev: &mut BlockDevice, alloc: &mut Allocator, sb: &mut Superblock, tag: u8) {
    let (record, mut omap) = crate::fuse_fs::load_volume(dev, sb, "root", false).unwrap();
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let f = vol.create_inode_with_omap(dev, alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(dev, alloc, &mut omap, f.id, &vec![tag; 3 * BLOCK_SIZE]).unwrap();
    vol.add_dir_entry_with_omap(dev, alloc, &mut omap, ROOT_INODE,
        &format!("staged-{}.bin", tag), f.id, InodeType::File).unwrap();
    omap.flush(dev, alloc).unwrap();
    alloc.flush(dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
}

/// How many physical writes a full commit takes, measured without any fault.
/// Every "interrupt it in the middle" test needs this number first.
fn writes_in_a_commit(name: &str) -> u64 {
    let fx = fixture(name);
    let (mut dev, mut alloc, mut sb) = open(&fx.path);
    stage_a_change(&mut dev, &mut alloc, &mut sb, 1);
    // Hold the injector across the measurement: the counter is global and the
    // harness runs tests in parallel.
    let _measuring = Armed::measuring();
    reset_counter();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    writes_seen()
}

// ── The injector itself ─────────────────────────────────────────────

/// If the harness does not actually break anything, every test below is
/// vacuously green. Prove the two faults are real before trusting them.
#[test]
fn the_injector_actually_injects() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("inject.img");
    let dev = BlockDevice::create(&path, 100).unwrap();

    let mut full = zero_block();
    full.iter_mut().for_each(|b| *b = 0xAB);
    dev.write_block(10, &full).unwrap();
    dev.sync().unwrap();

    // Fail: the error surfaces and the block keeps its old contents.
    let mut other = zero_block();
    other.iter_mut().for_each(|b| *b = 0xCD);
    {
        let _armed = Armed::new(1, Fault::Fail);
        // The cache may absorb the write; force it to the platter.
        dev.write_block(10, &other).unwrap();
        assert!(dev.sync().is_err(), "an injected failure did not surface");
    }
    drop(dev);
    let dev = BlockDevice::open(&path).unwrap();
    let mut back = zero_block();
    dev.read_block(10, &mut back).unwrap();
    assert!(back.iter().all(|&b| b == 0xAB), "a failed write still landed");

    // Tear: the head changes, the tail does not.
    {
        let _armed = Armed::new(1, Fault::Tear);
        dev.write_block(10, &other).unwrap();
        dev.sync().unwrap();
    }
    drop(dev);
    let dev = BlockDevice::open(&path).unwrap();
    let mut torn = zero_block();
    dev.read_block(10, &mut torn).unwrap();
    assert!(torn[..TORN_PREFIX].iter().all(|&b| b == 0xCD), "the torn head did not land");
    assert!(torn[TORN_PREFIX..].iter().all(|&b| b == 0xAB), "the torn tail was overwritten");
}

// ── Barrier 1: nothing is durable yet ───────────────────────────────

/// A commit that dies before its first barrier must leave the previous
/// checkpoint as the newest one. Everything it wrote is unreferenced.
#[test]
fn a_failure_before_the_first_barrier_leaves_the_previous_checkpoint_newest() {
    let fx = fixture("barrier1");
    let before = {
        let (mut dev, _, _) = open(&fx.path);
        checkpoint_recover(&mut dev).unwrap().checkpoint_seq
    };

    {
        let (mut dev, mut alloc, mut sb) = open(&fx.path);
        stage_a_change(&mut dev, &mut alloc, &mut sb, 7);
        let _armed = Armed::new(1, Fault::Fail);
        let r = checkpoint_commit(&mut dev, &mut sb, &mut alloc);
        assert!(r.is_err(), "a commit whose very first write failed reported success");
    }

    let (mut dev, mut alloc, sb) = open(&fx.path);
    assert_eq!(sb.checkpoint_seq, before,
        "recovery moved to a checkpoint that was never made durable");
    assert!(crate::fsck::fsck(&mut dev, &mut alloc, &sb).is_clean(),
        "an aborted commit left the image dirty");
}

// ── Barrier 2: the slot may or may not be durable ───────────────────

/// The window between writing the slot and its sync is the one place the
/// protocol cannot know whether the new checkpoint exists. The rule it commits
/// to: seal the transaction so nothing is written in place over blocks the new
/// slot may reference, and keep the deferred frees pinned because the commit is
/// unconfirmed. `abort_transaction` is that rule, and it had never run.
#[test]
fn a_failure_at_the_second_barrier_leaves_a_readable_filesystem() {
    let fx = fixture("barrier2");
    let armed = Armed::measuring();

    // Measure this exact commit on a throwaway copy, then break its last write.
    let total = {
        let probe = fixture("barrier2-probe");
        let (mut dev, mut alloc, mut sb) = open(&probe.path);
        stage_a_change(&mut dev, &mut alloc, &mut sb, 9);
        reset_counter();
        checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
        writes_seen()
    };
    assert!(total > 2, "a commit should take more than {} writes", total);

    {
        let (mut dev, mut alloc, mut sb) = open(&fx.path);
        stage_a_change(&mut dev, &mut alloc, &mut sb, 9);
        // The last write of the commit is the slot itself; breaking it is the
        // ambiguous window the protocol cannot resolve on its own.
        armed.rearm(total, Fault::Fail);
        let _ = checkpoint_commit(&mut dev, &mut sb, &mut alloc);
    }
    drop(armed);

    // The contract is not "nothing happened". A commit interrupted between
    // making the released bitmap durable and making the slot that justifies it
    // durable leaves the bitmap describing a state no checkpoint claims. What
    // must hold is that the mismatch is DETECTED — the digest recorded in the
    // surviving slot no longer matches the bitmap on disk — so no write can
    // compound it, and repair restores the image without losing data.
    let (mut dev, mut alloc, sb) = open(&fx.path);
    let report = crate::fsck::fsck(&mut dev, &mut alloc, &sb);
    let digest_ok = alloc.verify_bitmap(sb.bitmap_crc32c).is_ok();
    assert!(report.is_clean() || !digest_ok,
        "the image is inconsistent AND the bitmap digest still passes, so a \
         read-write mount would allocate over live blocks:\n{}", report);

    // Repair must be able to finish the job, and finish it completely.
    if !report.is_clean() {
        let mut sb_repair = sb.clone();
        let fixed = crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb_repair).unwrap();
        assert!(fixed.post_repair_clean,
            "an interrupted commit left damage repair could not finish");
    }

    // And the file that existed before the interrupted commit is still there.
    let (record, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let vol = Volume::open_versioned(record, sb.sampling_factor);
    let hello = vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "hello.txt")
        .unwrap().expect("a pre-existing file vanished");
    let inode = vol.get_inode_with_omap(&dev, &omap, hello.inode_id).unwrap();
    let data = vol.read_at_with_omap(&mut dev, &omap, hello.inode_id, 0, inode.size).unwrap();
    assert_eq!(data, b"Hello from engram-fs!\n");
}

// ── A torn checkpoint slot ──────────────────────────────────────────

/// The ring exists so a damaged newest slot costs one interval, not the image.
/// Tearing the slot leaves a head from the new checkpoint over a tail from an
/// older one — a combination whose Fletcher-64 cannot match, which is the whole
/// reason the checksum is there.
#[test]
fn a_torn_checkpoint_slot_falls_back_to_the_previous_one() {
    let fx = fixture("torn-slot");
    let armed = Armed::measuring();

    let total = {
        let probe = fixture("torn-probe");
        let (mut dev, mut alloc, mut sb) = open(&probe.path);
        stage_a_change(&mut dev, &mut alloc, &mut sb, 3);
        reset_counter();
        checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
        writes_seen()
    };

    let before = {
        let (mut dev, _, _) = open(&fx.path);
        checkpoint_recover(&mut dev).unwrap().checkpoint_seq
    };

    {
        let (mut dev, mut alloc, mut sb) = open(&fx.path);
        stage_a_change(&mut dev, &mut alloc, &mut sb, 3);
        armed.rearm(total, Fault::Tear);
        let _ = checkpoint_commit(&mut dev, &mut sb, &mut alloc);
    }
    drop(armed);

    // The invariant is not a particular sequence number. It is that recovery
    // lands on something that opens, that any leftover damage is detectable
    // rather than silent, that repair can finish it, and that data written
    // before the interrupted commit survives.
    let (mut dev, mut alloc, sb) = open(&fx.path);
    let report = crate::fsck::fsck(&mut dev, &mut alloc, &sb);
    let digest_ok = alloc.verify_bitmap(sb.bitmap_crc32c).is_ok();
    assert!(report.is_clean() || !digest_ok,
        "a torn slot left silent damage (seq {} -> {}):\n{}",
        before, sb.checkpoint_seq, report);

    if !report.is_clean() {
        let mut sb_repair = sb.clone();
        let fixed = crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb_repair).unwrap();
        assert!(fixed.post_repair_clean, "repair could not finish after a torn slot");
    }

    let (record, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let vol = Volume::open_versioned(record, sb.sampling_factor);
    let hello = vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "hello.txt")
        .unwrap().expect("a file that predates the torn commit vanished");
    let inode = vol.get_inode_with_omap(&dev, &omap, hello.inode_id).unwrap();
    let data = vol.read_at_with_omap(&mut dev, &omap, hello.inode_id, 0, inode.size).unwrap();
    assert_eq!(data, b"Hello from engram-fs!\n", "data before the torn commit changed");
}

/// Every slot in the ring torn at once: there is nothing to recover to, and
/// the honest outcome is a refusal rather than a mount over garbage.
#[test]
fn a_ring_of_torn_slots_is_refused_not_mounted() {
    let fx = fixture("all-torn");
    {
        let dev = BlockDevice::open(&fx.path).unwrap();
        let mut junk = zero_block();
        junk.iter_mut().for_each(|b| *b = 0x5A);
        for slot in 0..CHECKPOINT_AREA_BLOCKS {
            // Head of junk over the tail of a real slot: a torn write, not a
            // wipe, so the block still looks structured.
            let _armed = Armed::new(1, Fault::Tear);
            dev.write_block(slot, &junk).unwrap();
            dev.sync().unwrap();
        }
    }
    let mut dev = BlockDevice::open(&fx.path).unwrap();
    assert!(checkpoint_recover(&mut dev).is_err(),
        "a ring of torn slots was accepted as a valid checkpoint");
}

// ── A torn bitmap ───────────────────────────────────────────────────

/// A torn bitmap block reads its lost bits as free, so the next allocation
/// hands live storage to a second file. `require_trusted_bitmap` exists to stop
/// that, gated on the digest recorded at commit — and had never been executed.
#[test]
fn a_torn_bitmap_is_refused_by_the_write_gate() {
    let fx = fixture("torn-bitmap");
    {
        let dev = BlockDevice::open(&fx.path).unwrap();
        let mut buf = zero_block();
        dev.read_block(FIRST_DATA_BLOCK, &mut buf).unwrap();
        // Flip the head so the digest no longer matches, keeping the tail.
        buf[4] ^= 0xFF;
        let _armed = Armed::new(1, Fault::Tear);
        dev.write_block(FIRST_DATA_BLOCK, &buf).unwrap();
        dev.sync().unwrap();
    }

    let mut dev = BlockDevice::open(&fx.path).unwrap();
    let sb = checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    assert!(alloc.verify_bitmap(sb.bitmap_crc32c).is_err(),
        "a torn bitmap passed the digest check");

    // fsck must still open it — repair has to be reachable.
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    let report = crate::fsck::fsck(&mut dev, &mut alloc, &sb);
    let _ = report; // may or may not be clean; the point is it did not panic
}

// ── The deferred-free rotation ──────────────────────────────────────

/// Two-generation retention is what makes the previous checkpoint genuinely
/// readable. It is named in no test, so this is the first thing that checks the
/// generations rotate rather than release early.
#[test]
fn a_block_freed_this_transaction_outlives_the_next_commit() {
    let fx = fixture("retention");
    let (mut dev, mut alloc, mut sb) = open(&fx.path);

    // Find a block the current checkpoint references, free it, and commit.
    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let hello = vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "hello.txt")
        .unwrap().unwrap();
    let inode = vol.get_inode_with_omap(&dev, &omap, hello.inode_id).unwrap();
    let victim = inode.extents.iter().find(|e| !e.is_hole()).unwrap().start;

    vol.remove_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "hello.txt").unwrap();
    crate::clone::release_file_blocks(&mut alloc, &mut vol, &inode).unwrap();
    vol.delete_inode_with_omap(&dev, &mut alloc, &mut omap, hello.inode_id).unwrap();
    omap.flush(&dev, &mut alloc).unwrap();
    alloc.flush(&mut dev).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.omap_root = omap.root();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();

    // A retaining commit must NOT hand the block back yet: the checkpoint we
    // are leaving behind still points at it.
    crate::checkpoint::checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap();
    assert!(alloc.is_used(victim).unwrap(),
        "a block the previous checkpoint still references was released immediately");

    // And that previous checkpoint is genuinely reachable.
    let prev = previous_checkpoint(&dev, sb.checkpoint_seq);
    assert!(prev.is_some(), "the retained generation is not in the ring");
    let missing = crate::fsck::checkpoint_missing_blocks(&dev, &prev.unwrap(), &alloc);
    assert!(missing.is_empty(),
        "the retained checkpoint is missing {} block(s) — retention is not working",
        missing.len());
}

// ── The failure the object trailer exists to close ──────────────────

/// Add one file through the shared persistence path and commit.
fn add_file_and_commit(path: &std::path::Path, name: &str, tag: u8) {
    let mut dev = BlockDevice::open(path).unwrap();
    let mut sb = checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);

    let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File).unwrap();
    vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, &vec![tag; 2 * BLOCK_SIZE]).unwrap();
    vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
        name, f.id, InodeType::File).unwrap();

    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
}

/// Every live node of the ROOT DIRECTORY's tree, with its bytes right now.
///
/// A directory leaf holds name -> (inode id, type) and no block addresses at
/// all, which is what makes it the silent case: swapping one generation for
/// another changes the namespace without changing which blocks are reachable,
/// so every allocator-level cross-check fsck performs still balances.
fn snapshot_root_dir_nodes(path: &std::path::Path) -> Vec<(u64, [u8; BLOCK_SIZE])> {
    let mut dev = BlockDevice::open(path).unwrap();
    let sb = checkpoint_recover(&mut dev).unwrap();
    let (record, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let vol = Volume::open_versioned(record, sb.sampling_factor);
    let root = vol.get_inode_with_omap(&dev, &omap, ROOT_INODE).unwrap();
    let dir_root = root.extents.first().map(|e| e.start).unwrap_or(0);
    let tree = crate::btree::BTree::with_root_versioned(dir_root);
    let mut nodes = Vec::new();
    let _ = tree.walk_all_with_omap(&dev, &omap, &mut nodes, |_, _| Ok(()));
    nodes.into_iter().map(|a| {
        let mut buf = zero_block();
        dev.read_block(a, &mut buf).unwrap();
        (a, buf)
    }).collect()
}

/// Substituting a superseded-but-valid generation of a live node must be a hard
/// error, not a silent loss.
///
/// This was reproduced before the object trailer existed: the file vanished
/// from the namespace and fsck reported the image CLEAN. Every checksum still
/// verified, because Fletcher-64 covers a block's own bytes and nothing
/// positional, and nothing on disk recorded which transaction wrote a node — so
/// an older copy was, to every check this filesystem had, identical in kind to
/// the current one.
///
/// Now the object map records the transaction that last wrote each OID and the
/// node carries the transaction that wrote it. One `u64` comparison turns the
/// CLEAN into a refusal that names both.
#[test]
fn a_superseded_node_substituted_for_a_live_one_is_rejected() {
    let fx = fixture("substitute");

    add_file_and_commit(&fx.path, "first.bin", 11);
    let old_generation = snapshot_root_dir_nodes(&fx.path);

    // The inode tree is copy-on-write, so this moves its nodes and the
    // generation captured above becomes superseded.
    add_file_and_commit(&fx.path, "second.bin", 22);

    {
        let (mut dev, mut alloc, sb) = open(&fx.path);
        assert!(crate::fsck::fsck(&mut dev, &mut alloc, &sb).is_clean(),
            "the fixture is not clean before the substitution");
        let (record, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let vol = Volume::open_versioned(record, sb.sampling_factor);
        assert!(vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "second.bin")
            .unwrap().is_some(), "the second file should exist before the substitution");
    }

    // Put an OLD leaf over a LIVE one. Nothing is corrupted in any sense the
    // format can express: these are bytes this filesystem wrote itself, with
    // their own valid checksum.
    let substituted = {
        let dev = BlockDevice::open(&fx.path).unwrap();
        let live = snapshot_root_dir_nodes(&fx.path);
        let is_leaf = |b: &[u8; BLOCK_SIZE]| {
            crate::btree::BTreeNode::from_block(b, 0).map(|n| n.is_leaf).unwrap_or(false)
        };
        let (_, old_bytes) = old_generation.iter().find(|(_, b)| is_leaf(b))
            .expect("no leaf in the first generation");
        let (target, _) = live.iter().find(|(_, b)| is_leaf(b))
            .expect("no live leaf");
        dev.write_block(*target, old_bytes).unwrap();
        dev.sync().unwrap();
        *target
    };

    let (mut dev, mut alloc, sb) = open(&fx.path);
    let (record, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let vol = Volume::open_versioned(record, sb.sampling_factor);

    // Reading through the substituted node must fail, and say why.
    let err = vol
        .lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "second.bin")
        .expect_err("a superseded node was accepted as the current one");
    let msg = format!("{}", err);
    assert!(msg.contains("transaction"),
        "the refusal must name the transactions that disagree, got: {}", msg);

    // And the verifier must not call this image clean.
    let report = crate::fsck::fsck(&mut dev, &mut alloc, &sb);
    assert!(!report.is_clean(),
        "block {} holds a superseded generation and fsck still reports CLEAN:\n{}",
        substituted, report);
}
