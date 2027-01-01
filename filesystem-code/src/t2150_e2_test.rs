//! Jim's t-2150 audit repros, kept as regression tests (t-2153): erratum E2
//! (a stale bitmap_crc32c on the fallback slot, and E2-avail: repair must
//! clear it) and finding #16 (a crash during fsck --repair must not leave the
//! durable checkpoint pointing at free blocks).

use crate::allocator::Allocator;
use crate::block::{BlockDevice, BLOCK_SIZE};
use crate::checkpoint::{checkpoint_commit, checkpoint_commit_retaining, checkpoint_list,
                        checkpoint_recover};
use crate::faultdev::{Armed, Fault, writes_seen};
use crate::fsck::Severity;
use crate::inode::{InodeType, ROOT_INODE};
use crate::omap::ObjectMap;
use crate::superblock::Superblock;
use crate::volume::{Volume, VolumeCatalog};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

type Files = BTreeMap<String, Vec<u8>>;

fn fixture(name: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{}.img", name));
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();
    crate::fuse_fs::populate_test_data(img).unwrap();
    (dir, path)
}

fn open_res(path: &Path) -> Result<(BlockDevice, Allocator, Superblock), String> {
    let mut dev = BlockDevice::open(path).map_err(|e| e.to_string())?;
    let sb = checkpoint_recover(&mut dev).map_err(|e| e.to_string())?;
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count,
        sb.cib_start).map_err(|e| e.to_string())?;
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    Ok((dev, alloc, sb))
}

/// What main.rs `open_image` does: no require_trusted_bitmap.
fn open(path: &Path) -> (BlockDevice, Allocator, Superblock) { open_res(path).unwrap() }

fn load(dev: &BlockDevice, sb: &Superblock) -> (Volume, ObjectMap) {
    let (record, omap) = crate::fuse_fs::load_volume(dev, sb, "root", false).unwrap();
    (Volume::open_versioned(record, sb.sampling_factor), omap)
}

/// commit_volume_state minus the commit; `used_skew` falsifies the volume's
/// used_blocks counter (to give fsck --repair something to correct).
fn stage(dev: &mut BlockDevice, alloc: &mut Allocator, sb: &mut Superblock,
         vol: &mut Volume, omap: &mut ObjectMap, used_skew: u64) {
    vol.sync_record();
    vol.record.used_blocks += used_skew;
    omap.flush(dev, alloc).unwrap();
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    if sb.volume_catalog_root != 0 {
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut co = crate::fuse_fs::load_container_omap(sb);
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
}

fn add_file(dev: &BlockDevice, alloc: &mut Allocator, vol: &mut Volume, omap: &mut ObjectMap,
            name: &str, fill: u8, blocks: usize) {
    let f = vol.create_inode_with_omap(dev, alloc, omap, InodeType::File).unwrap();
    vol.write_file_with_omap(dev, alloc, omap, f.id, &vec![fill; blocks * BLOCK_SIZE]).unwrap();
    vol.add_dir_entry_with_omap(dev, alloc, omap, ROOT_INODE, name, f.id, InodeType::File).unwrap();
}

fn delete_named(dev: &BlockDevice, alloc: &mut Allocator, vol: &mut Volume,
                omap: &mut ObjectMap, name: &str) {
    let e = vol.lookup_dir_entry_with_omap(dev, omap, ROOT_INODE, name).unwrap().unwrap();
    let inode = vol.get_inode_with_omap(dev, omap, e.inode_id).unwrap();
    vol.remove_dir_entry_with_omap(dev, alloc, omap, ROOT_INODE, name).unwrap();
    crate::clone::release_file_blocks(alloc, vol, &inode).unwrap();
    vol.delete_inode_with_omap(dev, alloc, omap, e.inode_id).unwrap();
}

/// Every regular file in the root of volume "root", by content.
fn files(path: &Path) -> Result<Files, String> {
    let (dev, alloc, sb) = open_res(path)?;
    let (record, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false)?;
    let vol = Volume::open_versioned(record, sb.sampling_factor);
    let ents = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE).map_err(|e| e.to_string())?;
    let mut out = Files::new();
    for e in ents {
        if e.entry_type != InodeType::File { continue }
        let ino = vol.get_inode_with_omap(&dev, &omap, e.inode_id).map_err(|e| e.to_string())?;
        let data = vol.read_at_with_omap(&dev, &alloc, &omap, e.inode_id, 0, ino.size)
            .map_err(|x| format!("{}: {}", e.name, x))?;
        out.insert(e.name, data);
    }
    Ok(out)
}

fn corrupt_slot(path: &Path, seq: u64) {
    let slot = seq % crate::checkpoint::CHECKPOINT_AREA_BLOCKS;
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    let off = slot * BLOCK_SIZE as u64 + 4088;
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(off)).unwrap();
    f.read_exact(&mut b).unwrap();
    b[0] ^= 0xFF;
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(&b).unwrap();
    f.sync_all().unwrap();
}

/// One-line state of an image: recovered seq, digest check, fsck counts,
/// blocks the recovered checkpoint references that the bitmap calls free.
fn observe(tag: &str, path: &Path) -> (u64, bool, bool, usize) {
    let (mut dev, alloc, sb) = open(path);
    let digest_ok = alloc.verify_bitmap(sb.bitmap_crc32c).is_ok();
    let rep = crate::fsck::fsck(&mut dev, &alloc, &sb);
    let (missing, unwalked) = crate::fsck::checkpoint_missing_blocks(&dev, &sb, &alloc);
    let mut cats: BTreeMap<String, usize> = BTreeMap::new();
    for f in &rep.findings {
        if matches!(f.severity, Severity::Error | Severity::Critical) {
            *cats.entry(format!("{:?}/{}", f.severity, f.category)).or_default() += 1;
        }
    }
    eprintln!("[{}] seq={} digest_ok={} fsck_clean={} err={} crit={} cats={:?} \
               missing_from_bitmap={} unwalked={:?} free={}",
        tag, sb.checkpoint_seq, digest_ok, rep.is_clean(), rep.count(Severity::Error),
        rep.count(Severity::Critical), cats, missing.len(), unwalked, alloc.free_count());
    for f in rep.findings.iter().filter(|f| matches!(f.severity, Severity::Error | Severity::Critical)).take(4) {
        eprintln!("    [{}]   {:?} {}: {}", tag, f.severity, f.category, f.message);
    }
    (sb.checkpoint_seq, digest_ok, rep.is_clean(), missing.len())
}

/// A gated RW entry point (require_trusted_bitmap runs before the path is
/// resolved): Err mentioning the bitmap = refused; any other Err = passed gate.
fn gate_refuses(path: &Path) -> bool {
    let r = crate::fuse_fs::compress_file(path.to_str().unwrap(), "/zz-no-such-file", 3);
    let refused = matches!(&r, Err(e) if e.contains("bitmap does not match"));
    eprintln!("    gated RW probe (compress_file): refused={} ({:?})", refused,
        r.as_ref().err().map(|e| e.lines().next().unwrap_or("").to_string()));
    refused
}

/// Ungated later writer, as `engram-fs clone` etc. do via main.rs open_image:
/// allocate a lot and commit.
fn ungated_big_write(path: &Path, name: &str, fill: u8, blocks: usize) {
    let (mut dev, mut alloc, mut sb) = open(path);
    let (mut vol, mut omap) = load(&dev, &sb);
    add_file(&dev, &mut alloc, &mut vol, &mut omap, name, fill, blocks);
    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
}

fn bin() -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target-b/release/engram-fs");
    p.exists().then_some(p)
}

fn run_bin(args: &[&str]) {
    if let Some(b) = bin() {
        let o = std::process::Command::new(b).args(args).output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        let tail: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
        eprintln!("    $ engram-fs {} -> exit {:?}; {}", args.join(" "), o.status.code(),
            tail.iter().rev().take(3).rev().cloned().collect::<Vec<_>>().join(" | "));
    }
}

fn diff(expected: &Files, got: &Result<Files, String>) -> Vec<String> {
    match got {
        Err(e) => vec![format!("UNREADABLE: {}", e)],
        Ok(g) => {
            let mut v = Vec::new();
            for (k, data) in expected {
                match g.get(k) {
                    None => v.push(format!("{} missing", k)),
                    Some(d) if d != data => v.push(format!("{} CONTENT DIFFERS", k)),
                    _ => {}
                }
            }
            v
        }
    }
}

// ── E2-a: CLI-produced image (P/F slot pairs), newest slot torn ─────────

#[test]
fn zz_t2150_e2_cli_image_torn_newest_slot() {
    let (_d, path) = fixture("e2cli");
    {
        let (mut dev, mut alloc, mut sb) = open(&path);
        let (mut vol, mut omap) = load(&dev, &sb);
        add_file(&dev, &mut alloc, &mut vol, &mut omap, "a.bin", 0xA1, 6);
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }
    {
        let (mut dev, mut alloc, mut sb) = open(&path);
        let (mut vol, mut omap) = load(&dev, &sb);
        let e = vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "a.bin").unwrap().unwrap();
        let c = crate::clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, e.inode_id).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE, "c.bin", c.id, InodeType::File).unwrap();
        add_file(&dev, &mut alloc, &mut vol, &mut omap, "b.bin", 0xB2, 4);
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }
    crate::fuse_fs::compress_file(path.to_str().unwrap(), "/b.bin", 3).unwrap();
    {
        let (mut dev, mut alloc, mut sb) = open(&path);
        let (mut vol, mut omap) = load(&dev, &sb);
        delete_named(&dev, &mut alloc, &mut vol, &mut omap, "a.bin");
        add_file(&dev, &mut alloc, &mut vol, &mut omap, "d.bin", 0xD4, 5);
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }
    let before = files(&path).unwrap();
    let ring = { let (d, _, _) = open(&path); checkpoint_list(&d).unwrap() };
    let (seq_new, ..) = observe("E2a before", &path);
    eprintln!("    ring tail (slot,seq): {:?}", &ring[ring.len().saturating_sub(6)..]);

    corrupt_slot(&path, seq_new);
    let (seq_fb, digest_ok, clean_fb, missing_fb) = observe("E2a after tearing newest", &path);
    assert_eq!(seq_fb, seq_new - 1);
    let after = files(&path);
    eprintln!("    files diff vs pre-tear: {:?}", diff(&before, &after));
    let refused = gate_refuses(&path);
    run_bin(&["fsck", path.to_str().unwrap()]);
    run_bin(&["compress", path.to_str().unwrap(), "/d.bin"]);

    // fsck --repair (library), then the gate again.
    let rr = {
        let (mut dev, mut alloc, mut sb) = open(&path);
        crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb)
    };
    eprintln!("    fsck_repair -> {:?}", rr.as_ref().map(|r| (r.initial_report.is_clean(), r.orphans_freed,
        r.bitmap_fixes, r.refcounts_fixed, r.post_repair_clean)));
    let (seq_rep, digest_rep, ..) = observe("E2a after fsck_repair", &path);
    let refused_after_repair = gate_refuses(&path);

    // An ungated CLI writer (main.rs open_image path) goes ahead regardless.
    ungated_big_write(&path, "e.bin", 0xE5, 300);
    let (_, digest_w, clean_w, missing_w) = observe("E2a after ungated write", &path);
    let final_files = files(&path);
    let d = diff(&before, &final_files);
    eprintln!("E2a SUMMARY: fallback seq {}->{} digest_ok={} fsck_clean={} missing={} gate_refused={} \
               repair seq={} digest_after_repair={} gate_refused_after_repair={} \
               after_ungated: digest_ok={} clean={} missing={} data_diff={:?}",
        seq_new, seq_fb, digest_ok, clean_fb, missing_fb, refused, seq_rep, digest_rep,
        refused_after_repair, digest_w, clean_w, missing_w, d);
    assert!(d.is_empty(), "E2a: live data damaged after fallback + later writes: {:?}", d);
    assert!(missing_fb == 0 && missing_w == 0, "E2a: fallback checkpoint references free blocks");
}

/// The availability half of E2-a on its own: after a harmless one-slot
/// fallback, does the documented remedy (`fsck --repair`) actually clear the
/// RW-mount refusal?
#[test]
fn zz_t2150_e2_repair_clears_stale_digest_on_clean_fallback() {
    let (_d, path) = fixture("e2avail");
    {
        let (mut dev, mut alloc, mut sb) = open(&path);
        let (mut vol, mut omap) = load(&dev, &sb);
        add_file(&dev, &mut alloc, &mut vol, &mut omap, "a.bin", 0xA1, 6);
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }
    let seq = { let (d, _, _) = open(&path); checkpoint_recover(&d).unwrap().checkpoint_seq };
    corrupt_slot(&path, seq);
    let (_, digest_ok, clean, _) = observe("E2avail fallback", &path);
    let refused = gate_refuses(&path);
    let p = path.to_str().unwrap();
    run_bin(&["fsck", p, "--repair", "--yes"]);
    if bin().is_none() {
        let (mut dev, mut alloc, mut sb) = open(&path);
        let _ = crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb);
    }
    let (_, digest_after, ..) = observe("E2avail after repair", &path);
    let refused_after = gate_refuses(&path);
    eprintln!("E2avail SUMMARY: digest_ok={} fsck_clean={} gate_refused={} -> after repair digest_ok={} gate_refused={}",
        digest_ok, clean, refused, digest_after, refused_after);
    assert!(!(clean && refused_after),
        "E2avail: fsck reports the fallback image clean, --repair therefore commits nothing, and every gated \
         RW entry point (mount, compress, populate, volume create/delete) stays refused");
}

// ── E2-b: mount-style session (retaining commits), crash, newest torn ───

#[test]
fn zz_t2150_e2_mount_session_torn_newest_slot() {
    let (_d, path) = fixture("e2mount");
    let (s1_files, s_files);
    let seq_s;
    {
        let (mut dev, mut alloc, mut sb) = open(&path);
        let (mut vol, mut omap) = load(&dev, &sb);
        add_file(&dev, &mut alloc, &mut vol, &mut omap, "a.bin", 0xA1, 8);
        add_file(&dev, &mut alloc, &mut vol, &mut omap, "b.bin", 0xB2, 8);
        stage(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap, 0);
        checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap(); // S-2
        delete_named(&dev, &mut alloc, &mut vol, &mut omap, "a.bin");     // freed in txn S-1
        add_file(&dev, &mut alloc, &mut vol, &mut omap, "c.bin", 0xC3, 8);
        stage(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap, 0);
        checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap(); // S-1
        s1_files = files(&path).unwrap();
        delete_named(&dev, &mut alloc, &mut vol, &mut omap, "b.bin");     // freed in txn S (S-1 holds it)
        add_file(&dev, &mut alloc, &mut vol, &mut omap, "d.bin", 0xD4, 8);
        stage(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap, 0);
        checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap(); // S
        seq_s = sb.checkpoint_seq;
        s_files = files(&path).unwrap();
        // crash: no unmount, no release
    }
    observe("E2b before tear (S)", &path);
    corrupt_slot(&path, seq_s);
    let (seq_fb, digest_ok, clean_fb, missing_fb) = observe("E2b fallback S-1", &path);
    assert_eq!(seq_fb, seq_s - 1);
    let fb = files(&path);
    let d_fb = diff(&s1_files, &fb);
    eprintln!("    S-1 files diff: {:?} (b.bin present: {})", d_fb,
        fb.as_ref().map(|f| f.contains_key("b.bin")).unwrap_or(false));
    let refused = gate_refuses(&path);

    // Ungated later writer allocates a lot: does it land on b.bin (held only by S-1)?
    ungated_big_write(&path, "e.bin", 0xE5, 600);
    let (_, digest_w, clean_w, missing_w) = observe("E2b after ungated write", &path);
    let d_w = diff(&s1_files, &files(&path));
    let rr = {
        let (mut dev, mut alloc, mut sb) = open(&path);
        crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb).map(|r| (r.orphans_freed, r.bitmap_fixes, r.post_repair_clean))
    };
    eprintln!("    fsck_repair -> {:?}", rr);
    observe("E2b after repair", &path);
    let d_r = diff(&s1_files, &files(&path));
    eprintln!("E2b SUMMARY: S={} fallback={} digest_ok={} fsck_clean={} missing={} gate_refused={} \
               after ungated 600-block write: digest_ok={} clean={} missing={} diff={:?}; after repair diff={:?}; \
               (S files {:?})",
        seq_s, seq_fb, digest_ok, clean_fb, missing_fb, refused, digest_w, clean_w, missing_w, d_w, d_r,
        s_files.keys().collect::<Vec<_>>());
    assert!(d_fb.is_empty() && d_w.is_empty() && d_r.is_empty(), "E2b: S-1 data damaged");
    assert_eq!(missing_fb, 0, "E2b: S-1 references blocks the on-disk bitmap calls free");
}

// ── E2-c: realistic crash — commit wrote bitmap (barrier 1) but not slot ─

fn e2c_session(path: &Path, release: bool, fault_at: Option<u64>) -> (u64, Files, Files, bool) {
    let (mut dev, mut alloc, mut sb) = open(path);
    let (mut vol, mut omap) = load(&dev, &sb);
    add_file(&dev, &mut alloc, &mut vol, &mut omap, "a.bin", 0xA1, 8);
    add_file(&dev, &mut alloc, &mut vol, &mut omap, "b.bin", 0xB2, 8);
    stage(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap, 0);
    checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap();
    delete_named(&dev, &mut alloc, &mut vol, &mut omap, "a.bin");
    add_file(&dev, &mut alloc, &mut vol, &mut omap, "c.bin", 0xC3, 8);
    stage(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap, 0);
    checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap();
    let old = files(path).unwrap();
    delete_named(&dev, &mut alloc, &mut vol, &mut omap, "b.bin");
    add_file(&dev, &mut alloc, &mut vol, &mut omap, "d.bin", 0xD4, 8);
    stage(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap, 0);
    let mut new = old.clone();
    new.remove("b.bin");
    new.insert("d.bin".into(), vec![0xD4; 8 * BLOCK_SIZE]);
    let a = Armed::measuring();
    if let Some(k) = fault_at { a.rearm(k, Fault::Fail); }
    let r = if release { checkpoint_commit(&mut dev, &mut sb, &mut alloc) }
            else { checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc) };
    (writes_seen(), old, new, r.is_ok())
}

#[test]
fn zz_t2150_e2_crash_sweep_commit_bitmap_written_slot_not() {
    let mut harm = Vec::new();
    for release in [false, true] {
        let (_p, probe) = fixture("e2cprobe");
        let (total, ..) = e2c_session(&probe, release, None);
        eprintln!("E2c release={} commit writes={}", release, total);
        for k in 1..=total {
            let (_d, path) = fixture("e2c");
            let (_, old, new, ok) = e2c_session(&path, release, Some(k));
            let (seq, digest_ok, clean, missing) = {
                let (mut dev, alloc, sb) = open(&path);
                let rep = crate::fsck::fsck(&mut dev, &alloc, &sb);
                let (m, _) = crate::fsck::checkpoint_missing_blocks(&dev, &sb, &alloc);
                (sb.checkpoint_seq, alloc.verify_bitmap(sb.bitmap_crc32c).is_ok(), rep.is_clean(), m.len())
            };
            let got = files(&path);
            let is_new = got.as_ref().map(|g| diff(&new, &Ok(g.clone())).is_empty()).unwrap_or(false);
            let is_old = got.as_ref().map(|g| diff(&old, &Ok(g.clone())).is_empty()).unwrap_or(false);
            let refused = crate::fuse_fs::compress_file(path.to_str().unwrap(), "/zz", 3)
                .err().map(|e| e.contains("bitmap does not match")).unwrap_or(false);
            ungated_big_write(&path, "e.bin", 0xE5, 600);
            let g2 = files(&path);
            let still = if is_new { diff(&new, &g2) } else { diff(&old, &g2) };
            eprintln!("  E2c release={} k={:>2} ok={} seq={} state={} digest_ok={} fsck_clean={} missing={} \
                       gate_refused={} after_ungated_write_diff={:?}",
                release, k, ok, seq, if is_new { "NEW" } else if is_old { "OLD" } else { "NEITHER" },
                digest_ok, clean, missing, refused, still);
            if !(is_new || is_old) || missing > 0 || !still.is_empty() {
                harm.push((release, k));
            }
        }
    }
    assert!(harm.is_empty(), "E2c: crash points with damage: {:?}", harm);
}

// ── #16: fsck_repair frees the durable checkpoint's blocks before its commit ─

/// Mount-style image whose two newest checkpoints have DIFFERENT trees (so
/// the retained S-1 does not mask S), with a used_blocks drift in S so that
/// repair rewrites the catalog and takes the Phase-4 re-detect path.
fn build16(path: &Path) -> (u64, Files) {
    let (mut dev, mut alloc, mut sb) = open(path);
    let (mut vol, mut omap) = load(&dev, &sb);
    add_file(&dev, &mut alloc, &mut vol, &mut omap, "f1.bin", 0x11, 3);
    stage(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap, 0);
    checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap(); // S-1
    add_file(&dev, &mut alloc, &mut vol, &mut omap, "f2.bin", 0x22, 3);
    stage(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap, 5);        // S carries drift
    checkpoint_commit_retaining(&mut dev, &mut sb, &mut alloc).unwrap(); // S
    let seq = sb.checkpoint_seq;
    drop((dev, alloc));
    (seq, files(path).unwrap())
}

#[test]
fn zz_t2150_16_crash_mid_repair_damages_durable_checkpoint() {
    let dir = TempDir::new().unwrap();
    let (_b, base) = fixture("r16base");
    let (seq_s, expected) = build16(&base);
    observe("#16 base (S)", &base);

    // Probe: which blocks does durable S reference that the repair frees?
    let probe = dir.path().join("probe.img");
    std::fs::copy(&base, &probe).unwrap();
    let total;
    {
        let (mut dev, mut alloc, mut sb) = open(&probe);
        let sb_s = sb.clone();
        let a = Armed::measuring();
        let r = crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb);
        total = writes_seen();
        drop(a);
        eprintln!("#16 probe: repair -> {:?}; writes={}",
            r.as_ref().map(|r| (r.usage_corrected, r.orphans_freed, r.refcounts_fixed, r.post_repair_clean)), total);
        let (missing, _) = crate::fsck::checkpoint_missing_blocks(&dev, &sb_s, &alloc);
        eprintln!("#16 probe: after successful repair, blocks of durable S (seq {}) now free: {} {:?}",
            seq_s, missing.len(), &missing[..missing.len().min(12)]);
    }

    let mut harm = Vec::new();
    for k in 1..=total {
        let img = dir.path().join(format!("k{}.img", k));
        std::fs::copy(&base, &img).unwrap();
        let ok = {
            let (mut dev, mut alloc, mut sb) = open(&img);
            let a = Armed::measuring();
            a.rearm(k, Fault::Fail);
            crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb).is_ok()
        };
        let (seq, digest_ok, missing, fsck_bad) = match open_res(&img) {
            Err(e) => { eprintln!("  #16 k={} open failed: {}", k, e); harm.push(k); continue }
            Ok((mut dev, alloc, sb)) => {
                let rep = crate::fsck::fsck(&mut dev, &alloc, &sb);
                let (m, _) = crate::fsck::checkpoint_missing_blocks(&dev, &sb, &alloc);
                let bad: Vec<String> = rep.findings.iter()
                    .filter(|f| matches!(f.severity, Severity::Error | Severity::Critical))
                    .map(|f| format!("{:?}/{}", f.severity, f.category)).collect();
                (sb.checkpoint_seq, alloc.verify_bitmap(sb.bitmap_crc32c).is_ok(), m, bad)
            }
        };
        let d = diff(&expected, &files(&img));
        // The remedy the gate tells the user to run, then a later writer.
        let rr = open_res(&img).and_then(|(mut dev, mut alloc, mut sb)|
            crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb).map(|r| r.post_repair_clean));
        let d_after = if files(&img).is_ok() {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                ungated_big_write(&img, "later.bin", 0x77, 400)));
            let mut v = diff(&expected, &files(&img));
            if r.is_err() { v.push("later write panicked".into()); }
            v
        } else { vec!["unreadable".into()] };
        let mut fsck_bad_s = fsck_bad.clone(); fsck_bad_s.dedup();
        eprintln!("  #16 k={:>2} repair_ok={} recovered_seq={} ({}) digest_ok={} missing={} {:?} fsck_bad={:?} \
                   data_diff={:?} | re-repair={:?} after_later_write_diff={:?}",
            k, ok, seq, if seq == seq_s { "durable S" } else { "new" }, digest_ok, missing.len(),
            &missing[..missing.len().min(6)], fsck_bad_s, d, rr, d_after);
        if !missing.is_empty() || !d.is_empty() || !d_after.is_empty() {
            harm.push(k);
        }
    }
    assert!(harm.is_empty(),
        "#16 CONFIRMED: crash points {:?} (of {}) leave the recovered checkpoint referencing freed/overwritten blocks",
        harm, total);
}

// ── Jim's t-2153 probe, asserting: a #16 repair must end clean ──
//
// The blocks the rebuild replaced are held back until the repair's own
// commit lands, so a crash cannot free the durable checkpoint's blocks. They
// must then be freed once no retained generation holds them, in the same
// run: before, repair reported post_repair_clean=false and fsck kept
// reporting them as orphans until a second repair.
#[test]
fn t2153_16_repair_frees_the_held_back_blocks_and_ends_clean() {
    let (_b, base) = fixture("j16");
    let _ = build16(&base);
    let clean = |path: &Path| {
        let (mut dev, alloc, sb) = open(path);
        let rep = crate::fsck::fsck(&mut dev, &alloc, &sb);
        let bad: Vec<String> = rep.findings.iter()
            .filter(|f| matches!(f.severity, Severity::Error | Severity::Critical))
            .map(|f| format!("{:?}/{}: {}", f.severity, f.category, f.message)).collect();
        (rep.is_clean(), bad)
    };
    let before = files(&base).unwrap();
    let r = {
        let (mut dev, mut alloc, mut sb) = open(&base);
        crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap()
    };
    assert!(r.usage_corrected > 0, "fixture: repair must take the re-detect path");
    let (ok, bad) = clean(&base);
    assert!(r.post_repair_clean && ok,
        "repair reported post_repair_clean={} and fsck after it found {:?}", r.post_repair_clean, bad);
    assert_eq!(files(&base).unwrap(), before, "repair changed file contents");
    // A second repair has nothing left to free.
    let (mut dev, mut alloc, mut sb) = open(&base);
    let r2 = crate::fsck::fsck_repair(&mut dev, &mut alloc, &mut sb).unwrap();
    assert_eq!(r2.orphans_freed, 0, "the first repair left orphans behind");
}
