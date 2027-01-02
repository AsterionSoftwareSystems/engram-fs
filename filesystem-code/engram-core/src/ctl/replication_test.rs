//! Tests for the `replication` object module (§11.1).
//!
//! The load-bearing assertion is the one about the footer: a stream whose
//! trailing SHA-256 does not match must be refused with `ENG-E-0702` *before*
//! the destination image is touched, and the destination must still pass
//! `fsck` afterwards. Everything is confined to a `TempDir` (§11.3).

use super::*;
use crate::ctl::args::{Flags, Format};
use crate::ctl::diag::Status;

/// A temp directory plus the image paths inside it.
struct Fixture {
    _dir: tempfile::TempDir,
    source: String,
    dest: String,
    stream: String,
}

impl Fixture {
    /// Two freshly formatted 4096-block images and a path for the stream file.
    fn new() -> Fixture {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(e) => panic!("tempdir: {}", e),
        };
        let source = dir.path().join("src.img").to_string_lossy().into_owned();
        let dest = dir.path().join("dst.img").to_string_lossy().into_owned();
        let stream = dir.path().join("stream.bin").to_string_lossy().into_owned();
        for image in [&source, &dest] {
            if let Err(e) = crate::fuse_fs::mkfs(image, 4096) {
                panic!("mkfs: {}", e);
            }
        }
        Fixture {
            _dir: dir,
            source,
            dest,
            stream,
        }
    }

    /// Create `/<name>` with `len` bytes in the source image's root volume.
    ///
    /// Persistence goes through [`persist_volume`], the same path `receive`
    /// uses, so the catalog record and the legacy superblock fields stay in
    /// step and `fsck` has something consistent to check.
    fn write_file(&self, name: &str, len: usize) {
        use crate::inode::{InodeType, ROOT_INODE};
        let ctx = Ctx::new("test setup", Format::Json);
        let mut image = match image::open_rw(&ctx, &self.source) {
            Ok(image) => image,
            Err(e) => panic!("open image: {} {}", e.code, e.message),
        };
        let (record, mut omap) = match image.volume("root") {
            Ok(pair) => pair,
            Err(e) => panic!("load volume: {} {}", e.code, e.message),
        };
        let mut vol = Volume::open_versioned(record, 0);
        let inode = match vol.create_inode_with_omap(
            &image.dev,
            &mut image.alloc,
            &mut omap,
            InodeType::File,
        ) {
            Ok(inode) => inode,
            Err(e) => panic!("create inode: {:?}", e),
        };
        let data = vec![0x5Au8; len];
        if let Err(e) = vol.write_at_with_omap(
            &image.dev,
            &mut image.alloc,
            &mut omap,
            inode.id,
            0,
            &data,
        ) {
            panic!("write: {:?}", e);
        }
        if let Err(e) = vol.add_dir_entry_with_omap(
            &image.dev,
            &mut image.alloc,
            &mut omap,
            ROOT_INODE,
            name,
            inode.id,
            InodeType::File,
        ) {
            panic!("link: {:?}", e);
        }
        if let Err(e) = persist_volume(&mut image, &mut vol, &mut omap) {
            panic!("persist: {} {}", e.code, e.message);
        }
    }

    /// Take a snapshot of the source image through the `snapshot` module.
    fn snapshot(&self, name: &str) {
        let ctx = Ctx::new("snapshot create", Format::Json);
        let inv = match Invocation::new(
            "snapshot",
            "create",
            vec![self.source.clone(), name.to_string()],
            Flags::none(),
        ) {
            Some(inv) => inv,
            None => panic!("no spec for 'snapshot create'"),
        };
        if let Err(e) = crate::ctl::snapshot::dispatch(&ctx, &inv) {
            panic!("snapshot create: {} {}", e.code, e.message);
        }
    }

    /// Assert one image passes a full `fsck` (§11.1c).
    fn assert_clean(&self, image: &str) {
        let mut dev = match crate::block::BlockDevice::open(std::path::Path::new(image)) {
            Ok(dev) => dev,
            Err(e) => panic!("open: {}", e),
        };
        let sb = match crate::checkpoint::checkpoint_recover(&mut dev) {
            Ok(sb) => sb,
            Err(e) => panic!("recover: {}", e),
        };
        let mut alloc = match crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start,
            sb.refcount_tree_root,
            sb.block_count,
            sb.cib_start,
        ) {
            Ok(alloc) => alloc,
            Err(e) => panic!("alloc: {}", e),
        };
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
        assert!(report.is_clean(), "fsck not clean: {}", report.summary());
    }
}

/// Build a context. `yes` mirrors `--yes`, `dry` mirrors `--dry-run`.
fn ctx_of(command: &str, yes: bool, dry: bool) -> Ctx {
    let mut ctx = Ctx::new(command, Format::Json);
    ctx.yes = yes;
    ctx.dry_run = dry;
    ctx
}

/// Build an invocation from targets and `(flag, value)` pairs.
fn inv_of(action: &str, targets: &[&str], flags: &[(&str, Option<&str>)]) -> Invocation {
    let pairs = flags
        .iter()
        .map(|(name, value)| (name.to_string(), value.map(|v| v.to_string())))
        .collect();
    match Invocation::new(
        "replication",
        action,
        targets.iter().map(|t| t.to_string()).collect(),
        Flags::from_pairs(pairs),
    ) {
        Some(inv) => inv,
        None => panic!("no command spec for 'replication {}'", action),
    }
}

/// Run one action and unwrap the output.
fn run(ctx: &Ctx, inv: &Invocation) -> CmdOutput {
    match dispatch(ctx, inv) {
        Ok(output) => output,
        Err(e) => panic!("{} failed: {} {}", inv.command(), e.code, e.message),
    }
}

/// Read a string key out of a `data` object.
fn text_at(data: &JsonValue, key: &str) -> String {
    match data.get(key) {
        Some(JsonValue::Str(s)) => s.clone(),
        other => panic!("key '{}' is not a string: {:?}", key, other),
    }
}

/// Read an unsigned key out of a `data` object.
fn uint_at(data: &JsonValue, key: &str) -> u64 {
    match data.get(key) {
        Some(JsonValue::UInt(n)) => *n,
        other => panic!("key '{}' is not an integer: {:?}", key, other),
    }
}

/// A source image with one file and one snapshot, plus a stream on disk.
fn sent_fixture() -> Fixture {
    let fx = Fixture::new();
    fx.write_file("payload", 12288);
    fx.snapshot("s1");
    let ctx = ctx_of("replication send", false, false);
    let out = run(
        &ctx,
        &inv_of(
            "send",
            &[&fx.source, "s1"],
            &[("output", Some(fx.stream.as_str()))],
        ),
    );
    assert_eq!(out.status, Status::Ok);
    assert_eq!(text_at(&out.data, "stream_type"), "full");
    assert_eq!(text_at(&out.data, "output"), fx.stream);
    assert!(uint_at(&out.data, "stream_size_bytes") > 0);
    fx
}

/// `send --output` writes a stream that `inspect` accepts.
#[test]
fn send_then_inspect_round_trip() {
    let fx = sent_fixture();
    let ctx = ctx_of("replication inspect", false, false);
    let out = run(
        &ctx,
        &inv_of("inspect", &[], &[("input", Some(fx.stream.as_str()))]),
    );
    assert_eq!(out.status, Status::Ok);
    assert_eq!(text_at(&out.data, "stream_type"), "full");
    assert_eq!(text_at(&out.data, "snapshot"), "s1");
    assert_eq!(text_at(&out.data, "parent"), "");
    assert_eq!(out.data.get("checksum_verified"), Some(&JsonValue::b(true)));
    assert!(out.data.get("stream_created_at").is_some());
    assert!(out.data.get("stream_size_human").is_some());
}

/// A tampered stream fails the footer check with `ENG-E-0702`.
#[test]
fn inspect_rejects_a_tampered_stream() {
    let fx = sent_fixture();
    corrupt(&fx.stream);
    let ctx = ctx_of("replication inspect", false, false);
    let err = match dispatch(
        &ctx,
        &inv_of("inspect", &[], &[("input", Some(fx.stream.as_str()))]),
    ) {
        Err(e) => e,
        Ok(_) => panic!("a tampered stream was accepted"),
    };
    assert_eq!(err.code, "ENG-E-0702");
    assert_eq!(err.exit_code(), 2);
}

/// A file that is not a stream at all is `ENG-E-0700`.
#[test]
fn inspect_rejects_a_foreign_file() {
    let fx = Fixture::new();
    if let Err(e) = std::fs::write(&fx.stream, b"this is not an ENGRAM send stream at all") {
        panic!("write: {}", e);
    }
    let ctx = ctx_of("replication inspect", false, false);
    let err = match dispatch(
        &ctx,
        &inv_of("inspect", &[], &[("input", Some(fx.stream.as_str()))]),
    ) {
        Err(e) => e,
        Ok(_) => panic!("a foreign file was accepted"),
    };
    assert_eq!(err.code, "ENG-E-0700");
}

/// `receive` is destructive: it refuses without `--yes` (§1.6).
#[test]
fn receive_requires_yes() {
    let fx = sent_fixture();
    let ctx = ctx_of("replication receive", false, false);
    let err = match dispatch(
        &ctx,
        &inv_of("receive", &[&fx.dest], &[("input", Some(fx.stream.as_str()))]),
    ) {
        Err(e) => e,
        Ok(_) => panic!("receive ran without --yes"),
    };
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.exit_code(), 3);
}

/// A full round trip: send to a file, receive into a second image.
#[test]
fn receive_applies_a_full_stream() {
    let fx = sent_fixture();
    let ctx = ctx_of("replication receive", true, false);
    let out = run(
        &ctx,
        &inv_of("receive", &[&fx.dest], &[("input", Some(fx.stream.as_str()))]),
    );
    assert_eq!(out.status, Status::Ok);
    assert_eq!(out.data.get("checksum_verified"), Some(&JsonValue::b(true)));
    assert_eq!(text_at(&out.data, "snapshot"), "s1");
    assert!(uint_at(&out.data, "inodes_created") >= 1);
    assert_eq!(uint_at(&out.data, "written_bytes"), 12288);
    assert!(out.data.get("written_human").is_some());
    fx.assert_clean(&fx.dest);
    assert!(!image::lock_path(&fx.dest).exists());
}

/// A tampered stream is refused before the destination is touched, and the
/// destination is still consistent afterwards (§7.3).
#[test]
fn receive_rejects_a_tampered_stream_without_mutating() {
    let fx = sent_fixture();
    corrupt(&fx.stream);
    let ctx = ctx_of("replication receive", true, false);
    let err = match dispatch(
        &ctx,
        &inv_of("receive", &[&fx.dest], &[("input", Some(fx.stream.as_str()))]),
    ) {
        Err(e) => e,
        Ok(_) => panic!("a tampered stream was applied"),
    };
    assert_eq!(err.code, "ENG-E-0702");
    fx.assert_clean(&fx.dest);
    assert!(!image::lock_path(&fx.dest).exists());
}

/// `receive --dry-run` reports the plan, takes no lock and writes nothing.
#[test]
fn receive_dry_run_plans_only() {
    let fx = sent_fixture();
    let ctx = ctx_of("replication receive", false, true);
    let out = run(
        &ctx,
        &inv_of("receive", &[&fx.dest], &[("input", Some(fx.stream.as_str()))]),
    );
    assert_eq!(out.data.get("dry_run"), Some(&JsonValue::b(true)));
    assert!(out.data.get("planned").is_some());
    assert!(!image::lock_path(&fx.dest).exists());
    fx.assert_clean(&fx.dest);
}

/// An incremental send names its base and carries a change count.
#[test]
fn incremental_send_reports_its_base() {
    let fx = Fixture::new();
    fx.write_file("one", 4096);
    fx.snapshot("base");
    fx.write_file("two", 4096);
    fx.snapshot("child");

    let ctx = ctx_of("replication send", false, false);
    let out = run(
        &ctx,
        &inv_of(
            "send",
            &[&fx.source, "child"],
            &[("base", Some("base")), ("output", Some(fx.stream.as_str()))],
        ),
    );
    assert_eq!(text_at(&out.data, "stream_type"), "incremental");
    assert_eq!(text_at(&out.data, "base"), "base");
    assert!(out.data.get("change_count").is_some());

    let ctx = ctx_of("replication inspect", false, false);
    let out = run(
        &ctx,
        &inv_of("inspect", &[], &[("input", Some(fx.stream.as_str()))]),
    );
    assert_eq!(text_at(&out.data, "stream_type"), "incremental");
    assert_eq!(text_at(&out.data, "parent"), "base");
    assert_eq!(out.data.get("checksum_verified"), Some(&JsonValue::b(true)));
}

/// A `--base` that is not in the catalog is `ENG-E-0705`, not a generic
/// "snapshot not found" — the operator's next step is a full send.
#[test]
fn missing_base_has_its_own_code() {
    let fx = Fixture::new();
    fx.write_file("solo", 4096);
    fx.snapshot("only");
    let ctx = ctx_of("replication send", false, false);
    let err = match dispatch(
        &ctx,
        &inv_of(
            "send",
            &[&fx.source, "only"],
            &[("base", Some("ghost")), ("output", Some(fx.stream.as_str()))],
        ),
    ) {
        Err(e) => e,
        Ok(_) => panic!("a missing base was accepted"),
    };
    assert_eq!(err.code, "ENG-E-0705");
}

/// An image with no catalog cannot send: `ENG-E-0303`.
#[test]
fn send_without_snapshots_is_refused() {
    let fx = Fixture::new();
    let ctx = ctx_of("replication send", false, false);
    let err = match dispatch(
        &ctx,
        &inv_of(
            "send",
            &[&fx.source, "nope"],
            &[("output", Some(fx.stream.as_str()))],
        ),
    ) {
        Err(e) => e,
        Ok(_) => panic!("send succeeded without a catalog"),
    };
    assert_eq!(err.code, "ENG-E-0303");
}

/// A stream shorter than one footer record is malformed, not a panic.
#[test]
fn scan_stream_refuses_a_truncated_stream() {
    let err = match scan_stream(&b"short"[..]) {
        Err(e) => e,
        Ok(_) => panic!("a five-byte stream was accepted"),
    };
    assert_eq!(err.code, "ENG-E-0700");
}

/// `scan_stream` accepts a hand-built minimal stream and rejects a flipped bit.
#[test]
fn scan_stream_matches_the_footer_convention() {
    use sha2::{Digest, Sha256};
    let body = b"ENGRMSND-ish body bytes".to_vec();
    let digest: [u8; 32] = Sha256::digest(&body).into();
    let mut stream = body.clone();
    stream.push(0xFF);
    stream.extend_from_slice(&32u32.to_le_bytes());
    stream.extend_from_slice(&digest);

    let stats = match scan_stream(stream.as_slice()) {
        Ok(stats) => stats,
        Err(e) => panic!("scan failed: {}", e.message),
    };
    assert!(stats.footer_ok);
    assert_eq!(stats.bytes as usize, stream.len());

    if let Some(byte) = stream.get_mut(0) {
        *byte ^= 0xFF;
    }
    let stats = match scan_stream(stream.as_slice()) {
        Ok(stats) => stats,
        Err(e) => panic!("scan failed: {}", e.message),
    };
    assert!(!stats.footer_ok);
}

/// Every action of this object has a schema (§11.2, the anti-drift test).
#[test]
fn every_action_has_a_schema() {
    for spec in crate::ctl::args::COMMANDS
        .iter()
        .filter(|s| s.object == "replication")
    {
        assert!(
            schema(spec.action).is_some(),
            "replication {} has no schema",
            spec.action
        );
    }
    assert!(schema("nonexistent").is_none());
}

/// Flip one byte in the middle of a stream file, leaving its length intact.
fn corrupt(path: &str) {
    let mut bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => panic!("read stream: {}", e),
    };
    assert!(bytes.len() > 64, "stream is too small to corrupt");
    let middle = bytes.len() / 2;
    if let Some(byte) = bytes.get_mut(middle) {
        *byte ^= 0xFF;
    }
    if let Err(e) = std::fs::write(path, &bytes) {
        panic!("write stream: {}", e);
    }
}
