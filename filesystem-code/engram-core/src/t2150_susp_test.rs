//! Jim's t-2150 audit repros, kept as regression tests (t-2153): findings
//! 15 (guards), 17 (the repair gate on legacy images) and 18 (migrate must
//! not leave an openable v1 keybag).
//! Every image is created here; every passphrase is made up for the test.

use crate::allocator::Allocator;
use crate::block::{zero_block, BlockAddress, BlockDevice, KeyId, BLOCK_SIZE};
use crate::btree::BTree;
use crate::fsck::{fsck, fsck_repair, Severity};
use crate::inode::{collect_overflow_blocks, Inode, InodeType, ROOT_INODE};
use crate::omap::ObjectMap;
use crate::superblock::Superblock;
use crate::volume::Volume;
use tempfile::TempDir;

fn open(path: &std::path::Path) -> (BlockDevice, Superblock, Allocator) {
    let mut dev = BlockDevice::open(path).unwrap();
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root,
        sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    (dev, sb, alloc)
}

fn overflow_of(dev: &BlockDevice, root: BlockAddress, omap: &ObjectMap, id: u64, key: KeyId)
    -> Option<BlockAddress>
{
    let tree = BTree::with_root_versioned(root).keyed(key);
    let mut nodes = Vec::new();
    let mut found = None;
    tree.walk_all_with_omap(dev, omap, &mut nodes, |k, v| {
        if k.len() >= 8 && u64::from_le_bytes(k[..8].try_into().unwrap()) == id {
            if let Ok((_, ov)) = Inode::from_bytes_ext(v) { found = ov; }
        }
        Ok(())
    }).unwrap();
    found
}

/// Two files written one block at a time, interleaved, so each ends up with
/// > 200 extents (an overflow chain). Returns the first file's id.
fn write_fragmented(dev: &BlockDevice, alloc: &mut Allocator, omap: &mut ObjectMap,
                    vol: &mut Volume) -> u64 {
    let a = vol.create_inode_with_omap(dev, alloc, omap, InodeType::File).unwrap();
    let b = vol.create_inode_with_omap(dev, alloc, omap, InodeType::File).unwrap();
    for i in 0..300u64 {
        vol.write_at_with_omap(dev, alloc, omap, a.id, i * BLOCK_SIZE as u64,
            &vec![(i % 251) as u8 + 1; BLOCK_SIZE]).unwrap();
        vol.write_at_with_omap(dev, alloc, omap, b.id, i * BLOCK_SIZE as u64,
            &vec![0xEE; BLOCK_SIZE]).unwrap();
    }
    vol.add_dir_entry_with_omap(dev, alloc, omap, ROOT_INODE, "big", a.id, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(dev, alloc, omap, ROOT_INODE, "pad", b.id, InodeType::File).unwrap();
    a.id
}

/// (chain blocks, overflow-extent data blocks) of inode `id`.
fn overflow_blocks(dev: &BlockDevice, root: BlockAddress, omap: &ObjectMap, id: u64, key: KeyId)
    -> (BlockAddress, Vec<BlockAddress>, Vec<BlockAddress>)
{
    let ov = overflow_of(dev, root, omap, id, key).expect("fixture: file must have an overflow chain");
    let (chain, exts) = collect_overflow_blocks(dev, ov, key).unwrap();
    let data: Vec<BlockAddress> = exts.iter().filter(|e| !e.is_hole())
        .flat_map(|e| (0..e.count).map(move |i| e.start + i)).collect();
    (ov, chain, data)
}

fn rcs(alloc: &Allocator, blocks: &[BlockAddress]) -> Vec<u32> {
    blocks.iter().map(|&b| alloc.refcount(b).unwrap()).collect()
}

fn hard_errors(r: &crate::fsck::FsckReport) -> Vec<String> {
    r.findings.iter()
        .filter(|f| matches!(f.severity, Severity::Error | Severity::Critical))
        .map(|f| format!("[{}] {}", f.category, f.message)).collect()
}

/// Snapshot create + delete of `vol` in one session, on the given key slot,
/// asserting the overflow chain's refcounts go +1 then back. If create fails
/// the test accepts it only when it failed CLOSED (no refcount moved).
fn snapshot_roundtrip_balanced(tag: &str, dev: &mut BlockDevice, alloc: &mut Allocator,
    sb: &mut Superblock, vol: &Volume, omap: &ObjectMap, file_id: u64, key: KeyId)
{
    let (_ov, chain, data) = overflow_blocks(dev, vol.inode_tree_root(), omap, file_id, key);
    let mut all = chain.clone();
    all.extend(&data);
    let before = rcs(alloc, &all);
    assert!(before.iter().all(|&r| r == 1), "{}: fixture: live blocks must start at rc 1", tag);

    // Install this volume into the legacy fields, as the mount / ctl do.
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    let mut catalog = match sb.snapshot_catalog_root {
        0 => crate::snapshot::SnapshotCatalog::new(),
        r => crate::snapshot::SnapshotCatalog::with_root(r),
    };
    let mut container_omap = crate::fuse_fs::load_container_omap(sb);
    let created = crate::snapshot::snapshot_create(dev, alloc, omap, sb, &mut catalog,
        &mut container_omap, "s15", vol.record.volume_id);
    match created {
        Err(e) => {
            let after = rcs(alloc, &all);
            eprintln!("T2150 {}: snapshot_create refused: {}", tag, e);
            assert_eq!(after, before, "{}: create failed but moved refcounts", tag);
            return;
        }
        Ok(_) => {}
    }
    let after_create = rcs(alloc, &all);
    let inc = after_create.iter().zip(&before).filter(|(a, b)| **a == **b + 1).count();
    eprintln!("T2150 {}: create ok, overflow blocks ref'd +1: {} of {}", tag, inc, all.len());
    assert_eq!(inc, all.len(), "{}: snapshot_create did not ref the overflow chain", tag);

    let del = crate::snapshot::snapshot_delete_keyed(dev, alloc, &mut catalog,
        &mut container_omap, "s15", key);
    let after_delete = rcs(alloc, &all);
    let back = after_delete.iter().zip(&before).filter(|(a, b)| a == b).count();
    eprintln!("T2150 {}: delete {:?}, overflow blocks back at rc 1: {} of {}",
        tag, del.as_ref().map(|r| r.total_blocks_freed), back, all.len());
    assert!(del.is_ok(), "{}: delete failed: {:?}", tag, del.err());
    assert_eq!(back, all.len(), "{}: create/delete refcounts do not balance", tag);
}

// ── Finding 15 ────────────────────────────────────────────────────────

/// 15a. Encrypted second volume (v2, `volume create --passphrase`), unlocked
/// the way the mount unlocks it (slot 1), snapshot create + keyed delete.
#[test]
fn zz_t2150_f15a_second_encrypted_volume_mount_slot() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("f15a.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 20000).unwrap();
    crate::fuse_fs::volume_create(img, "B", 0, 0, Some(b"made-up-pass-B-15a")).unwrap();

    let (mut dev, mut sb, mut alloc) = open(&path);
    let (rec, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "B", false).unwrap();
    assert_eq!(rec.encryption_mode, 3);
    assert_eq!(rec.key_slot(), crate::block::KEY_VOLUME_DEFAULT);
    crate::fuse_fs::unlock_volume(&dev, &rec, b"made-up-pass-B-15a").unwrap();
    let mut vol = Volume::open_versioned(rec, sb.sampling_factor);
    let id = write_fragmented(&dev, &mut alloc, &mut omap, &mut vol);
    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    snapshot_roundtrip_balanced("f15a", &mut dev, &mut alloc, &mut sb, &vol, &omap, id, 1);
}

/// 15b. The same volume with its key on slot 2 (library API: another key
/// already holds slot 1). Nothing in production does this; this asks whether
/// the overflow walk alone goes wrong, or the whole create fails closed.
#[test]
fn zz_t2150_f15b_encrypted_volume_on_slot_2() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("f15b.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 20000).unwrap();
    crate::fuse_fs::volume_create(img, "B", 0, 0, Some(b"made-up-pass-B-15b")).unwrap();

    let (mut dev, mut sb, mut alloc) = open(&path);
    let (rec, _) = crate::fuse_fs::load_volume(&dev, &sb, "B", false).unwrap();
    // Slot 1: an unrelated key.
    dev.set_encryption_key(crate::crypto::Vek::generate(),
        crate::fuse_fs::container_data_frontier(sb.block_count));
    let vkb = crate::fuse_fs::read_volume_keybag(&dev, rec.keybag_block, rec.vkb_mirror).unwrap();
    let (_s, vek) = vkb.unlock(b"made-up-pass-B-15b").unwrap();
    let slot = dev.add_volume_key("B", vek);
    assert_eq!(slot, 2);
    let mut omap = ObjectMap::with_root(rec.omap_root, rec.next_oid).keyed(slot);
    let mut vol = Volume::open_versioned(rec, sb.sampling_factor);
    vol.set_key_id(slot);
    let id = write_fragmented(&dev, &mut alloc, &mut omap, &mut vol);
    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    snapshot_roundtrip_balanced("f15b", &mut dev, &mut alloc, &mut sb, &vol, &omap, id, slot);
}

/// 15c. Plaintext second volume (key_slot = container slot 0) in an encrypted
/// container, with the encrypted root unlocked on slot 1 in the same session
/// (the worst case for ref_all_blocks' slot-1 reads).
#[test]
#[ignore = "invalid by design (Jim, t-2150): a plaintext volume cannot be added to a volume-wide-encrypted container, so its setup is refused"]
fn zz_t2150_f15c_plaintext_volume_beside_unlocked_encrypted_root() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("f15c.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs_encrypted(img, 20000, b"made-up-pass-root-15c").unwrap();
    crate::fuse_fs::volume_create(img, "P", 0, 0, None).unwrap();

    let (mut dev, mut sb, mut alloc) = open(&path);
    let (root, _) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    crate::fuse_fs::unlock_volume(&dev, &root, b"made-up-pass-root-15c").unwrap();
    let (rec, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "P", false).unwrap();
    assert!(!rec.encrypted);
    let key = rec.key_slot();
    eprintln!("T2150 f15c: plaintext volume key_slot = {}", key);
    let mut vol = Volume::open_versioned(rec, sb.sampling_factor);
    let id = write_fragmented(&dev, &mut alloc, &mut omap, &mut vol);
    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    snapshot_roundtrip_balanced("f15c", &mut dev, &mut alloc, &mut sb, &vol, &omap, id, key);
}

/// 15d. The real asymmetric production pair: snapshot created in a mount-like
/// session (B on slot 1), file deleted, then `volume delete B --passphrase`,
/// whose cascade deletes the snapshot with B's key on slot 2. fsck must be
/// clean and the file's overflow data must be free, not underflowed.
#[test]
fn zz_t2150_f15d_snapshot_then_volume_delete_cascade() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("f15d.img");
    let img = path.to_str().unwrap();
    let pass: &[u8] = b"made-up-pass-B-15d";
    crate::fuse_fs::mkfs(img, 20000).unwrap();
    crate::fuse_fs::volume_create(img, "B", 0, 0, Some(pass)).unwrap();

    let (id, all);
    {
        let (mut dev, mut sb, mut alloc) = open(&path);
        let (rec, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "B", false).unwrap();
        crate::fuse_fs::unlock_volume(&dev, &rec, pass).unwrap();
        let mut vol = Volume::open_versioned(rec, sb.sampling_factor);
        id = write_fragmented(&dev, &mut alloc, &mut omap, &mut vol);
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
        let (_ov, chain, data) = overflow_blocks(&dev, vol.inode_tree_root(), &omap, id, 1);
        let mut v = chain; v.extend(data); all = v;
        let mut catalog = crate::snapshot::SnapshotCatalog::new();
        let mut co = crate::fuse_fs::load_container_omap(&sb);
        crate::snapshot::snapshot_create(&dev, &mut alloc, &omap, &sb, &mut catalog, &mut co,
            "s15d", vol.record.volume_id).unwrap();
        let r = rcs(&alloc, &all);
        assert!(r.iter().all(|&x| x == 2), "create (slot 1) must ref the chain");
        co.flush(&dev, &mut alloc).unwrap();
        sb.container_omap_root = co.root();
        sb.container_omap_next_oid = co.next_oid();
        sb.snapshot_catalog_root = catalog.root();
        // Empty the live volume so `volume delete` accepts it.
        vol.remove_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "big").unwrap();
        vol.delete_inode_with_omap(&dev, &mut alloc, &mut omap, id).unwrap();
        vol.remove_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "pad").unwrap();
        vol.delete_inode_with_omap(&dev, &mut alloc, &mut omap, id + 1).unwrap();
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }
    let del = crate::fuse_fs::volume_delete(img, "B", Some(pass));
    eprintln!("T2150 f15d: volume delete: {:?}", del);
    assert!(del.is_ok(), "volume delete failed: {:?}", del.err());
    let (mut dev, sb, alloc) = open(&path);
    let r = fsck(&mut dev, &alloc, &sb);
    let errs = hard_errors(&r);
    let still_used = all.iter().filter(|&&b| alloc.is_used(b).unwrap()).count();
    eprintln!("T2150 f15d: fsck errors={} overflow blocks still used={} of {}",
        errs.len(), still_used, all.len());
    assert!(errs.is_empty(), "fsck after cascade:\n{}", errs.join("\n"));
}

// ── Finding 17 ────────────────────────────────────────────────────────

/// Build an image with a fragmented file, optionally converted to the legacy
/// single-volume layout (Part 2 §2.1.1: volume roots in the superblock,
/// volume_catalog_root == 0). Returns (file id, overflow head, overflow data).
fn f17_fixture(path: &std::path::Path, legacy: bool) -> (u64, BlockAddress, Vec<BlockAddress>) {
    crate::fuse_fs::mkfs(path.to_str().unwrap(), 20000).unwrap();
    let (mut dev, mut sb, mut alloc) = open(path);
    if legacy {
        // Drop the catalog: the superblock's legacy fields already name the
        // root volume's trees. The catalog/container-omap nodes become
        // orphans; unref them so the baseline is clean.
        let co = crate::fuse_fs::load_container_omap(&sb);
        let mut phys: Vec<BlockAddress> = co.walk_nodes(&dev).unwrap();
        co.for_each(&dev, |_o, p| { phys.push(p); true }).unwrap();
        phys.sort_unstable(); phys.dedup();
        for p in phys { alloc.unref_block(p).unwrap(); }
        sb.volume_catalog_root = 0;
        sb.container_omap_root = 0;
        sb.container_omap_next_oid = 0;
    }
    let (rec, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let mut vol = Volume::open_versioned(rec, sb.sampling_factor);
    let id = write_fragmented(&dev, &mut alloc, &mut omap, &mut vol);
    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    assert_eq!(sb.volume_catalog_root == 0, legacy);
    let (ov, _chain, data) = overflow_blocks(&dev, vol.inode_tree_root(), &omap, id, 1);
    assert!(data.len() >= 100);
    (id, ov, data)
}

fn f17_run(tag: &str, legacy: bool) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{}.img", tag));
    let (_id, ov, data) = f17_fixture(&path, legacy);
    {
        let (mut dev, sb, alloc) = open(&path);
        let r = fsck(&mut dev, &alloc, &sb);
        let errs = hard_errors(&r);
        eprintln!("T2150 {}: baseline clean={} errors={}", tag, r.is_clean(), errs.len());
        assert!(errs.is_empty(), "{}: fixture not clean:\n{}", tag, errs.join("\n"));
    }
    // One flipped bit in the live file's overflow chain head.
    {
        let dev = BlockDevice::open(&path).unwrap();
        let mut buf = zero_block();
        dev.read_block_raw(ov, &mut buf).unwrap();
        buf[100] ^= 0x01;
        dev.write_block(ov, &buf).unwrap();
        dev.sync().unwrap();
    }
    let (mut dev, mut sb, mut alloc) = open(&path);
    let r = fsck(&mut dev, &alloc, &sb);
    let cats: Vec<&str> = r.findings.iter()
        .filter(|f| matches!(f.severity, Severity::Error | Severity::Critical))
        .map(|f| f.category).collect();
    eprintln!("T2150 {}: post-damage error categories {:?} reachable_incomplete={}",
        tag, cats, r.reachable_incomplete);
    let rep = fsck_repair(&mut dev, &mut alloc, &mut sb);
    match &rep {
        Ok(rr) => eprintln!("T2150 {}: repair Ok orphans_freed={} post_clean={}",
            tag, rr.orphans_freed, rr.post_repair_clean),
        Err(e) => eprintln!("T2150 {}: repair refused: {}", tag, e),
    }
    let freed = data.iter().filter(|&&b| !alloc.is_used(b).unwrap()).count();
    eprintln!("T2150 {}: live overflow data blocks now FREE: {} of {}", tag, freed, data.len());
    assert_eq!(freed, 0, "{}: fsck --repair freed {} blocks of a live file", tag, freed);
}

/// Control: the catalog image refuses (overflow error -> volume unverified).
#[test]
fn zz_t2150_f17_control_catalog_image_refuses() { f17_run("f17cat", false); }

/// Legacy image: same damage, the gate has no "overflow" category.
#[test]
fn zz_t2150_f17_legacy_repair_frees_live_overflow_data() { f17_run("f17leg", true); }

// ── Finding 18 ────────────────────────────────────────────────────────

/// The engram-fs binary of the same build as this test. `cargo test` builds
/// every bin target next to the test executable (`<target>/<profile>/`,
/// the parent of `deps/`), so that copy is the one built from this source.
/// CI sets no CARGO_TARGET_DIR, which the old lookup required (PR #10 CI).
/// Fallbacks: $CARGO_TARGET_DIR/<profile>, then the workspace root's
/// target/<profile> (t-2149 stage B: this crate is now a workspace member
/// at `filesystem-code/engram-core`, not the workspace root itself, so the
/// shared `target/` dir is one level up from `CARGO_MANIFEST_DIR` -- the old
/// `<manifest>/target/<profile>` fallback pointed at a `target/` that no
/// longer exists under this crate at all).
fn engram_bin() -> std::path::PathBuf {
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent().and_then(|deps| deps.parent()) {
            candidates.push(dir.join("engram-fs"));
        }
    }
    if let Some(t) = std::env::var("CARGO_TARGET_DIR").ok().or(option_env!("CARGO_TARGET_DIR").map(String::from)) {
        candidates.push(std::path::PathBuf::from(t).join(profile).join("engram-fs"));
    }
    candidates.push(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("target").join(profile).join("engram-fs"));
    candidates.push(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(profile).join("engram-fs"));
    candidates.iter().find(|p| p.is_file()).cloned().unwrap_or_else(|| panic!(
        "engram-fs binary not found (looked in {:?}); run the full `cargo test`, which builds it, \
         or `cargo build --bin engram-fs` with the same profile", candidates))
}

/// Forge a v1 (mode 1) image exactly as tests/smoke.rs smoke_al does.
fn forge_v1(path: &std::path::Path, pass: &[u8]) -> BlockAddress {
    use crate::checkpoint::FIRST_DATA_BLOCK;
    let blocks = 3000u64;
    let mut dev = BlockDevice::create(path, blocks).unwrap();
    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = crate::bitmap::bitmap_blocks_needed(blocks);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = crate::spaceherd::cib_blocks_needed(blocks);
    let cab_blks = crate::spaceherd::cab_blocks_needed(cib_blocks);
    let cab_start_addr = if cab_blks > 0 { cib_start + cib_blocks } else { 0 };
    let refcount_start = cib_start + cib_blocks + cab_blks;
    let refcount_blocks = crate::allocator::refcount_blocks_needed(blocks);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + cab_blks + refcount_blocks;
    let mut alloc = Allocator::new(bitmap_start, refcount_start, blocks, cib_start);
    for addr in 0..metadata_blocks { alloc.reserve(addr).unwrap(); }
    if cab_blks > 0 { alloc.setup_cab(cab_start_addr, cab_blks); }

    let (keybag, vek) = crate::crypto::Keybag::create(pass).unwrap();
    let keybag_block = alloc.alloc().unwrap();
    dev.write_block_plain(keybag_block, &keybag.to_block()).unwrap();
    dev.set_encryption_key(vek, keybag_block + 1);

    let mut vol_omap = ObjectMap::new(crate::omap::OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut vol_omap, 1, "root", 0, 0).unwrap();
    vol.sync_record();
    vol_omap.flush(&mut dev, &mut alloc).unwrap();
    vol.record.omap_root = vol_omap.root();
    vol.record.next_oid = vol_omap.next_oid();
    vol.record.encrypted = true;
    vol.record.keybag_block = keybag_block;
    vol.record.encryption_mode = 1;
    vol.record.volume_uuid = [0; 16];
    vol.record.vkb_mirror = 0;
    dev.sync().unwrap();
    let mut container_omap = ObjectMap::new(crate::omap::OID_FIRST).plain();
    let mut catalog = crate::volume::VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record).unwrap();
    container_omap.flush(&dev, &mut alloc).unwrap();
    let mut sb = Superblock::new(blocks, bitmap_start, bitmap_blocks, refcount_start, refcount_blocks);
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = vol_omap.root();
    sb.next_oid = vol_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.cab_start = cab_start_addr;
    sb.cab_block_count = cab_blks;
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    crate::checkpoint::checkpoint_format(&mut dev, &sb).unwrap();
    dev.sync().unwrap();
    keybag_block
}

fn run_bin(args: &[&str]) {
    let out = std::process::Command::new(engram_bin()).args(args).output().unwrap();
    // Exit status only: stderr could in principle echo arguments.
    assert!(out.status.success(), "engram-fs {} failed (status {:?})", args[0], out.status.code());
}

/// After migrate + rekey to a new passphrase, the old v1 keybag block must
/// no longer open with the OLD passphrase.
#[test]
fn zz_t2150_f18_migrate_then_rekey_leaves_v1_keybag_openable() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("f18.img");
    let img = path.to_str().unwrap();
    let old = "made-up-old-pass-18";
    let new = "made-up-new-pass-18";
    let v1_block = forge_v1(&path, old.as_bytes());

    run_bin(&["migrate", img, "--passphrase", old]);
    run_bin(&["rekey", img, old, new]);

    let (dev, sb, alloc) = open(&path);
    let (rec, _) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    assert_eq!(rec.encryption_mode, 3, "fixture: migrate must have produced v2");
    assert_ne!(rec.keybag_block, v1_block);
    let vkb = crate::fuse_fs::read_volume_keybag(&dev, rec.keybag_block, rec.vkb_mirror).unwrap();
    assert!(vkb.unlock(new.as_bytes()).is_ok(), "fixture: rekey must have taken");
    assert!(vkb.unlock(old.as_bytes()).is_err(), "fixture: old passphrase must be revoked in v2");

    let mut raw = zero_block();
    dev.read_block_raw(v1_block, &mut raw).unwrap();
    let block_in_use = alloc.is_used(v1_block).unwrap();
    let old_opens = match crate::crypto::Keybag::from_block(&raw) {
        Ok(kb) => kb.unlock(old.as_bytes()).is_ok(),
        Err(_) => false,
    };
    eprintln!("T2150 f18: old v1 keybag block in use={} still opens with OLD passphrase={}",
        block_in_use, old_opens);
    assert!(!old_opens,
        "the freed v1 keybag block still unwraps the volume key with the revoked passphrase");
}

// ── t-2153, #18 residual: migrate's crash points ──

fn v1_keybag_opens(dev: &BlockDevice, block: BlockAddress, pass: &[u8]) -> bool {
    let mut raw = zero_block();
    dev.read_block_raw(block, &mut raw).unwrap();
    crate::crypto::Keybag::from_block(&raw).map_or(false, |kb| kb.unlock(pass).is_ok())
}

/// Fail every write of a migrate in turn. Each outcome must open with the
/// passphrase: either still v1 (record and v1 keybag intact) or v2. Where it
/// is v2 and the v1 keybag survived (the crash came before the release),
/// `fsck --repair` must zero it and free it.
#[test]
fn t2153_f18_migrate_every_crash_point_leaves_an_openable_image() {
    let dir = TempDir::new().unwrap();
    let base = dir.path().join("base.img");
    let pass = "made-up-pass-18b";
    let v1_block = forge_v1(&base, pass.as_bytes());

    let total = {
        let p = dir.path().join("probe.img");
        std::fs::copy(&base, &p).unwrap();
        let (mut dev, mut sb, mut alloc) = open(&p);
        let a = crate::faultdev::Armed::measuring();
        crate::migrate::migrate_v1_to_v2(&mut dev, &mut alloc, &mut sb, pass).unwrap().unwrap();
        let n = crate::faultdev::writes_seen();
        drop(a);
        n
    };
    assert!(total > 4);

    let (mut saw_v1, mut saw_v2_leftover) = (false, false);
    for k in 1..=total {
        let img = dir.path().join(format!("k{}.img", k));
        std::fs::copy(&base, &img).unwrap();
        {
            let (mut dev, mut sb, mut alloc) = open(&img);
            let a = crate::faultdev::Armed::measuring();
            a.rearm(k, crate::faultdev::Fault::Fail);
            let _ = crate::migrate::migrate_v1_to_v2(&mut dev, &mut alloc, &mut sb, pass);
        }
        let (dev, sb, _alloc) = open(&img);
        let (rec, _) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        if rec.encryption_mode < 3 {
            saw_v1 = true;
            assert_eq!(rec.keybag_block, v1_block, "k={}: v1 record lost its keybag", k);
            assert!(v1_keybag_opens(&dev, v1_block, pass.as_bytes()),
                "k={}: the image is still v1 but its keybag no longer opens", k);
            continue;
        }
        let vkb = crate::fuse_fs::read_volume_keybag(&dev, rec.keybag_block, rec.vkb_mirror).unwrap();
        assert!(vkb.unlock(pass.as_bytes()).is_ok(), "k={}: v2 keybag does not open", k);
        if !v1_keybag_opens(&dev, v1_block, pass.as_bytes()) {
            continue;
        }
        saw_v2_leftover = true;
        drop((dev, sb));
        // The v2 commit releases, so the v1 block is already an orphan; the
        // operator repairs.
        // The repair the operator runs, in-process with the key installed
        // as `fsck --passphrase` does it (no prebuilt binary needed). One
        // repair must end clean, and a plain fsck after it must agree
        // (t-2156: the old container nodes only S-1 held were left behind,
        // reported as volume blocks in the clear).
        {
            let (mut dev, mut sb, mut alloc) = open(&img);
            let (rec, _) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
            crate::fuse_fs::unlock_volume(&dev, &rec, pass.as_bytes()).unwrap();
            let r = fsck_repair(&mut dev, &mut alloc, &mut sb)
                .unwrap_or_else(|e| panic!("k={}: repair refused: {}", k, e));
            let after = fsck(&mut dev, &alloc, &sb);
            let bad: Vec<String> = after.findings.iter()
                .filter(|f| matches!(f.severity, Severity::Error | Severity::Critical))
                .map(|f| format!("{}: {}", f.category, f.message)).collect();
            assert!(r.post_repair_clean && bad.is_empty(),
                "k={}: one repair did not end clean: post_repair_clean={} {:?}", k, r.post_repair_clean, bad);
        }
        let (dev, _, alloc) = open(&img);
        assert!(!alloc.is_used(v1_block).unwrap(), "k={}: the v1 keybag block was not freed", k);
        assert!(!v1_keybag_opens(&dev, v1_block, pass.as_bytes()),
            "k={}: after repair the freed v1 keybag still opens with the old passphrase", k);
    }
    assert!(saw_v1 && saw_v2_leftover, "the sweep must reach both sides of the v2 commit");
}

/// Jim's re-check 2 probe, asserting: the keybag gate must be strict.
/// `Keybag::from_block` accepts any block, so the scrub zeroed every orphan
/// repair freed, destroying what rescue could still carve from it.
#[test]
fn t2153_f18_repair_does_not_zero_a_leaked_non_keybag_block() {
    use crate::crypto::Keybag;
    // The predicate: real v1 keybag blocks yes, anything else no.
    let (kb, _) = Keybag::create(b"made-up-pass-gate").unwrap();
    assert!(Keybag::looks_like_v1_block(&kb.to_block()));
    let mut legacy = zero_block();
    legacy[..crate::crypto::KEYBAG_SERIALIZED_SIZE].copy_from_slice(&kb.to_bytes());
    assert!(Keybag::looks_like_v1_block(&legacy), "a legacy (unchecksummed) keybag block");
    assert!(!Keybag::looks_like_v1_block(&[0xABu8; BLOCK_SIZE]));
    assert!(!Keybag::looks_like_v1_block(&zero_block()));
    let mut junk_tail = legacy;
    junk_tail[4000] = 1;
    assert!(!Keybag::looks_like_v1_block(&junk_tail), "legacy layout needs a zero tail");

    // Repair: a leaked plain data block is freed, not zeroed.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("leak.img");
    crate::fuse_fs::mkfs(path.to_str().unwrap(), 3000).unwrap();
    let leaked;
    {
        let (mut dev, mut sb, mut alloc) = open(&path);
        leaked = alloc.alloc().unwrap();
        dev.write_block(leaked, &[0xABu8; BLOCK_SIZE]).unwrap();
        alloc.flush(&mut dev).unwrap();
        crate::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    }
    let (mut dev, mut sb, mut alloc) = open(&path);
    let r = fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap();
    assert!(r.orphans_freed >= 1 && !alloc.is_used(leaked).unwrap(), "fixture: the block must leak and be freed");
    dev.sync().unwrap();
    let mut raw = zero_block();
    BlockDevice::open(&path).unwrap().read_block_raw(leaked, &mut raw).unwrap();
    assert_eq!(raw[..], [0xABu8; BLOCK_SIZE][..], "repair zeroed a leaked block that holds no keybag");
}
