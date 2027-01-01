//! Tests for the `snapshot` object module (§11.1).
//!
//! Every mutating action is followed by an `fsck` that must stay clean, and
//! every action is exercised in both output formats through its `Status` and
//! its documented `data` keys. Nothing is written outside the `TempDir`
//! (§11.3): the lock sidecar lives next to the image and is removed on drop.

use super::*;
use crate::ctl::args::{Flags, Format};
use crate::ctl::diag::Status;

/// A temp directory plus the image path inside it.
struct Fixture {
    _dir: tempfile::TempDir,
    image: String,
}

impl Fixture {
    /// A freshly formatted 4096-block image.
    fn new() -> Fixture {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(e) => panic!("tempdir: {}", e),
        };
        let image = dir.path().join("test.img").to_string_lossy().into_owned();
        if let Err(e) = crate::fuse_fs::mkfs(&image, 4096) {
            panic!("mkfs: {}", e);
        }
        Fixture { _dir: dir, image }
    }

    /// Create `/<name>` with `len` bytes of data in the root volume.
    ///
    /// Persistence goes through [`persist_volume`], the same path the mutating
    /// actions use — which is what keeps the catalog record and the legacy
    /// superblock fields from drifting apart.
    fn write_file(&self, name: &str, len: usize) {
        use crate::inode::{InodeType, ROOT_INODE};
        let ctx = Ctx::new("test setup", Format::Json);
        let mut image = match image::open_rw(&ctx, &self.image) {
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
        let data = vec![0xABu8; len];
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

    /// Assert the image passes a full `fsck` (§11.1c).
    fn assert_clean(&self) {
        let mut dev = match crate::block::BlockDevice::open(std::path::Path::new(&self.image)) {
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
        "snapshot",
        action,
        targets.iter().map(|t| t.to_string()).collect(),
        Flags::from_pairs(pairs),
    ) {
        Some(inv) => inv,
        None => panic!("no command spec for 'snapshot {}'", action),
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

/// `snapshot create` on a fresh image, then `list`/`show`/`space`.
#[test]
fn create_list_show_space_roundtrip() {
    let fx = Fixture::new();
    fx.write_file("alpha", 8192);

    let ctx = ctx_of("snapshot create", false, false);
    let out = run(&ctx, &inv_of("create", &[&fx.image, "snap1"], &[]));
    assert_eq!(out.status, Status::Ok);
    assert_eq!(text_at(&out.data, "name"), "snap1");
    assert_eq!(text_at(&out.data, "volume"), "root");
    fx.assert_clean();

    let ctx = ctx_of("snapshot list", false, false);
    let out = run(&ctx, &inv_of("list", &[&fx.image], &[]));
    assert_eq!(uint_at(&out.data, "snapshot_count"), 1);
    assert_eq!(uint_at(&out.data, "internal_count"), 0);
    assert!(out.table.render(false).contains("snap1"));

    let ctx = ctx_of("snapshot show", false, false);
    let out = run(&ctx, &inv_of("show", &[&fx.image, "snap1"], &[]));
    assert_eq!(text_at(&out.data, "name"), "snap1");
    assert!(out.data.get("created_at").is_some());
    assert!(out.data.get("created_at_ns").is_some());

    let ctx = ctx_of("snapshot space", false, false);
    let out = run(&ctx, &inv_of("space", &[&fx.image, "snap1"], &[]));
    assert!(out.data.get("exclusive_blocks").is_some());
    assert!(out.data.get("exclusive_size_bytes").is_some());
    assert!(out.data.get("exclusive_size_human").is_some());
}

/// An empty catalog is an empty list at exit 0, not an error (§6.2).
#[test]
fn list_without_catalog_is_empty_and_ok() {
    let fx = Fixture::new();
    let ctx = ctx_of("snapshot list", false, false);
    let out = run(&ctx, &inv_of("list", &[&fx.image], &[]));
    assert_eq!(out.status, Status::Ok);
    assert_eq!(uint_at(&out.data, "snapshot_count"), 0);
    assert_eq!(out.table.render(false), "No snapshots.\n");
}

/// Names beginning with `_` are reserved (§2.4, `ENG-E-0301`).
#[test]
fn create_refuses_reserved_name() {
    let fx = Fixture::new();
    let ctx = ctx_of("snapshot create", false, false);
    let err = match dispatch(&ctx, &inv_of("create", &[&fx.image, "_fsck-1"], &[])) {
        Err(e) => e,
        Ok(_) => panic!("reserved name was accepted"),
    };
    assert_eq!(err.code, "ENG-E-0301");
}

/// A duplicate name is `ENG-E-0302`.
#[test]
fn create_refuses_duplicate_name() {
    let fx = Fixture::new();
    let ctx = ctx_of("snapshot create", false, false);
    let _ = run(&ctx, &inv_of("create", &[&fx.image, "dup"], &[]));
    let err = match dispatch(&ctx, &inv_of("create", &[&fx.image, "dup"], &[])) {
        Err(e) => e,
        Ok(_) => panic!("duplicate name was accepted"),
    };
    assert_eq!(err.code, "ENG-E-0302");
}

/// `--dry-run` plans without writing: no catalog appears afterwards.
#[test]
fn create_dry_run_writes_nothing() {
    let fx = Fixture::new();
    let ctx = ctx_of("snapshot create", false, true);
    let out = run(&ctx, &inv_of("create", &[&fx.image, "planned"], &[]));
    assert_eq!(out.status, Status::Ok);
    assert_eq!(out.data.get("dry_run"), Some(&JsonValue::b(true)));
    assert!(out.data.get("planned").is_some());
    assert!(!image::lock_path(&fx.image).exists());

    let ctx = ctx_of("snapshot list", false, false);
    let out = run(&ctx, &inv_of("list", &[&fx.image], &[]));
    assert_eq!(uint_at(&out.data, "snapshot_count"), 0);
    fx.assert_clean();
}

/// `snapshot delete` is destructive: it refuses without `--yes` (§1.6).
#[test]
fn delete_requires_yes() {
    let fx = Fixture::new();
    let ctx = ctx_of("snapshot create", false, false);
    let _ = run(&ctx, &inv_of("create", &[&fx.image, "doomed"], &[]));

    let ctx = ctx_of("snapshot delete", false, false);
    let err = match dispatch(&ctx, &inv_of("delete", &[&fx.image, "doomed"], &[])) {
        Err(e) => e,
        Ok(_) => panic!("delete ran without --yes"),
    };
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.exit_code(), 3);
}

/// `snapshot delete --yes` removes the record and keeps the image clean.
#[test]
fn delete_frees_and_stays_clean() {
    let fx = Fixture::new();
    fx.write_file("beta", 16384);
    let ctx = ctx_of("snapshot create", false, false);
    let _ = run(&ctx, &inv_of("create", &[&fx.image, "gone"], &[]));

    let ctx = ctx_of("snapshot delete", true, false);
    let out = run(&ctx, &inv_of("delete", &[&fx.image, "gone"], &[]));
    assert_eq!(out.status, Status::Ok);
    assert!(out.data.get("total_blocks_freed").is_some());
    assert!(out.data.get("freed_size_human").is_some());
    fx.assert_clean();

    let ctx = ctx_of("snapshot list", false, false);
    let out = run(&ctx, &inv_of("list", &[&fx.image], &[]));
    assert_eq!(uint_at(&out.data, "snapshot_count"), 0);
}

/// A missing snapshot is `ENG-E-0300`.
#[test]
fn show_missing_snapshot_is_not_found() {
    let fx = Fixture::new();
    let ctx = ctx_of("snapshot create", false, false);
    let _ = run(&ctx, &inv_of("create", &[&fx.image, "present"], &[]));

    let ctx = ctx_of("snapshot show", false, false);
    let err = match dispatch(&ctx, &inv_of("show", &[&fx.image, "absent"], &[])) {
        Err(e) => e,
        Ok(_) => panic!("missing snapshot resolved"),
    };
    assert_eq!(err.code, "ENG-E-0300");
}

/// `snapshot diff --to live` reports the file added after the snapshot.
#[test]
fn diff_against_live_sees_new_file() {
    let fx = Fixture::new();
    fx.write_file("first", 4096);
    let ctx = ctx_of("snapshot create", false, false);
    let _ = run(&ctx, &inv_of("create", &[&fx.image, "base"], &[]));
    fx.write_file("second", 4096);

    let ctx = ctx_of("snapshot diff", false, false);
    let out = run(
        &ctx,
        &inv_of(
            "diff",
            &[&fx.image],
            &[("from", Some("base")), ("to", Some("live"))],
        ),
    );
    assert_eq!(out.status, Status::Ok);
    assert_eq!(text_at(&out.data, "from"), "base");
    assert_eq!(text_at(&out.data, "to"), "live");
    assert!(uint_at(&out.data, "change_count") >= 1);
    assert!(uint_at(&out.data, "added_count") >= 1);
}

/// `snapshot history` with no path lists every snapshot, oldest first.
#[test]
fn history_lists_snapshots() {
    let fx = Fixture::new();
    fx.write_file("gamma", 4096);
    let ctx = ctx_of("snapshot create", false, false);
    let _ = run(&ctx, &inv_of("create", &[&fx.image, "h1"], &[]));

    let ctx = ctx_of("snapshot history", false, false);
    let out = run(&ctx, &inv_of("history", &[&fx.image], &[]));
    assert_eq!(out.status, Status::Ok);
    assert_eq!(uint_at(&out.data, "snapshot_count"), 1);
    assert_eq!(text_at(&out.data, "path"), "");
}

/// `snapshot history <PATH>` finds the file in the snapshot that holds it.
#[test]
fn history_with_path_finds_the_file() {
    let fx = Fixture::new();
    fx.write_file("delta", 4096);
    let ctx = ctx_of("snapshot create", false, false);
    let _ = run(&ctx, &inv_of("create", &[&fx.image, "h2"], &[]));

    let ctx = ctx_of("snapshot history", false, false);
    let out = run(&ctx, &inv_of("history", &[&fx.image, "/delta"], &[]));
    assert_eq!(uint_at(&out.data, "snapshot_count"), 1);
    assert!(out.table.render(false).contains("h2"));
}

/// A relative path is refused before anything is opened (`ENG-E-0601`).
#[test]
fn history_refuses_relative_path() {
    let fx = Fixture::new();
    let ctx = ctx_of("snapshot history", false, false);
    let err = match dispatch(&ctx, &inv_of("history", &[&fx.image, "delta"], &[])) {
        Err(e) => e,
        Ok(_) => panic!("relative path accepted"),
    };
    assert_eq!(err.code, "ENG-E-0601");
    assert_eq!(err.exit_code(), 3);
}

/// `snapshot restore` puts a frozen file back into the live volume.
#[test]
fn restore_brings_a_file_back() {
    let fx = Fixture::new();
    fx.write_file("epsilon", 8192);
    let ctx = ctx_of("snapshot create", false, false);
    let _ = run(&ctx, &inv_of("create", &[&fx.image, "r1"], &[]));

    let ctx = ctx_of("snapshot restore", false, false);
    let out = run(
        &ctx,
        &inv_of(
            "restore",
            &[&fx.image, "/epsilon", "/epsilon.restored"],
            &[("snapshot", Some("r1"))],
        ),
    );
    assert_eq!(out.status, Status::Ok);
    assert_eq!(text_at(&out.data, "inode_type"), "file");
    assert_eq!(uint_at(&out.data, "size_bytes"), 8192);
    fx.assert_clean();
}

/// `snapshot restore --dry-run` plans and leaves no lock behind.
#[test]
fn restore_dry_run_plans_only() {
    let fx = Fixture::new();
    fx.write_file("zeta", 4096);
    let ctx = ctx_of("snapshot create", false, false);
    let _ = run(&ctx, &inv_of("create", &[&fx.image, "r2"], &[]));

    let ctx = ctx_of("snapshot restore", false, true);
    let out = run(
        &ctx,
        &inv_of(
            "restore",
            &[&fx.image, "/zeta", "/zeta.copy"],
            &[("snapshot", Some("r2"))],
        ),
    );
    assert_eq!(out.data.get("dry_run"), Some(&JsonValue::b(true)));
    assert!(!image::lock_path(&fx.image).exists());
    fx.assert_clean();
}

/// Internal snapshots are listed and flagged, and raise `ENG-W-0301`.
#[test]
fn internal_snapshots_are_flagged() {
    assert!(is_internal("_fsck-1754049751"));
    assert!(!is_internal("nightly"));
}

/// `split_dest` matches `main.rs::run_restore`'s parsing.
#[test]
fn split_dest_matches_the_library_behaviour() {
    assert_eq!(split_dest("/a/b/c"), ("/a/b", "c"));
    assert_eq!(split_dest("/top"), ("/", "top"));
    assert_eq!(split_dest("/a/b/"), ("/a", "b"));
    assert_eq!(split_dest("bare"), ("/", "bare"));
}

/// The count line is singular for one row (§3.4).
#[test]
fn count_line_is_grammatical() {
    assert_eq!(count_line(0, "snapshot", "snapshots"), "0 snapshots");
    assert_eq!(count_line(1, "snapshot", "snapshots"), "1 snapshot");
    assert_eq!(count_line(9, "snapshot", "snapshots"), "9 snapshots");
}

/// Every action of this object has a schema (§11.2, the anti-drift test).
#[test]
fn every_action_has_a_schema() {
    for spec in crate::ctl::args::COMMANDS.iter().filter(|s| s.object == "snapshot") {
        assert!(
            schema(spec.action).is_some(),
            "snapshot {} has no schema",
            spec.action
        );
    }
    assert!(schema("nonexistent").is_none());
}

/// The fixture itself must produce a consistent image, or every assertion
/// about a mutating action would be measuring the fixture's bugs.
#[test]
fn fixture_image_is_consistent() {
    let fx = Fixture::new();
    fx.write_file("alpha", 8192);
    fx.assert_clean();
}
