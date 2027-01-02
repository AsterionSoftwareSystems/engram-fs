//! Tests for `ctl::space`. Spec §11.1: one end-to-end test per action against
//! an image built in a `TempDir`, asserting the exit-code-relevant `Status`,
//! the documented `data` keys, and that `fsck` stays clean after every
//! mutating action.
//!
//! Nothing is written outside the `TempDir` (§11.3).

use super::*;
use crate::ctl::args::{Flags, Format};
use tempfile::TempDir;

/// Blocks for a test image: the documented minimum (16 MiB).
const TEST_BLOCKS: u64 = 4096;

/// A formatted image inside a fresh `TempDir`.
fn image_fixture() -> (TempDir, String) {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("test.img");
    let path = path.to_string_lossy().to_string();
    crate::fuse_fs::mkfs(&path, TEST_BLOCKS).expect("mkfs");
    (dir, path)
}

/// A context for one action, with the safety flags a test needs.
fn ctx_for(action: &str, yes: bool, dry_run: bool) -> Ctx {
    let mut ctx = Ctx::new(&format!("space {}", action), Format::Json);
    ctx.yes = yes;
    ctx.dry_run = dry_run;
    ctx
}

/// An invocation of one `space` action.
fn invocation(
    action: &str,
    targets: Vec<String>,
    flags: Vec<(String, Option<String>)>,
) -> Invocation {
    Invocation::new("space", action, targets, Flags::from_pairs(flags))
        .expect("space action exists in COMMANDS")
}

/// A required `data` key.
fn key<'a>(data: &'a JsonValue, name: &str) -> &'a JsonValue {
    match data.get(name) {
        Some(value) => value,
        None => panic!("missing data key '{}'", name),
    }
}

/// `Result::expect_err` needs `T: Debug`, which `CmdOutput` does not have.
fn expect_err<T>(result: Result<T, CtlError>, what: &str) -> CtlError {
    match result {
        Ok(_) => panic!("expected an error: {}", what),
        Err(e) => e,
    }
}

/// Re-verify the image the way an operator would.
fn assert_fsck_clean(path: &str) {
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(path)).expect("open image");
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).expect("recover checkpoint");
    let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root,
        sb.block_count,
        sb.cib_start,
    )
    .expect("load allocator");
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc
            .load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .expect("load CAB");
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    assert!(report.is_clean(), "fsck not clean: {}", report.summary());
}

/// Take one snapshot with the library's own sequence (`main.rs` §4.4/§4.7), so
/// the `--by snapshot` path runs against a real catalog.
fn take_snapshot(path: &str, name: &str) {
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(path)).expect("open image");
    let mut sb = crate::checkpoint::checkpoint_recover(&mut dev).expect("recover checkpoint");
    let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root,
        sb.block_count,
        sb.cib_start,
    )
    .expect("load allocator");
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    let (record, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).expect("load volume");
    let mut catalog = if sb.snapshot_catalog_root != 0 {
        crate::snapshot::SnapshotCatalog::with_root(sb.snapshot_catalog_root)
    } else {
        crate::snapshot::SnapshotCatalog::new()
    };
    let mut container_omap = crate::fuse_fs::load_container_omap(&sb);
    crate::snapshot::snapshot_create(
        &dev,
        &mut alloc,
        &omap,
        &sb,
        &mut catalog,
        &mut container_omap,
        name,
        record.volume_id,
    )
    .expect("snapshot create");
    container_omap
        .flush(&dev, &mut alloc)
        .expect("flush container omap");
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.snapshot_catalog_root = catalog.root();
    alloc.flush(&mut dev).expect("flush allocator");
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    crate::checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).expect("commit");
    dev.sync().expect("sync");
}

/// A record with the quota and encryption fields a unit test needs.
fn record_fixture(quota: u64, used: u64, mode: u8) -> VolumeRecord {
    VolumeRecord {
        volume_id: 1,
        name: "root".to_string(),
        inode_tree_root: 0,
        next_inode_id: 1,
        quota_blocks: quota,
        reserve_blocks: 0,
        used_blocks: used,
        created: 0,
        modified: 0,
        omap_root: 0,
        next_oid: 0,
        encrypted: mode != 0,
        keybag_block: 0,
        encryption_mode: mode,
        volume_uuid: [0; 16],
        vkb_mirror: 0,
    }
}

// ------------------------------------------------------------------ usage --

#[test]
fn usage_by_container_reports_the_whole_image() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("usage", false, false);
    let output =
        dispatch(&ctx, &invocation("usage", vec![path.clone()], Vec::new())).expect("space usage");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "by"), &JsonValue::s("container"));
    assert_eq!(
        key(&output.data, "total_blocks"),
        &JsonValue::u(TEST_BLOCKS)
    );
    assert_eq!(key(&output.data, "consistency"), &JsonValue::s("stable"));
    for name in [
        "image",
        "block_size_bytes",
        "used_blocks",
        "free_blocks",
        "used_pct",
        "free_pct",
        "total_size_bytes",
        "total_size_human",
        "used_size_bytes",
        "used_size_human",
        "free_size_bytes",
        "free_size_human",
        "shared_block_count",
        "trim_queue_length",
        "punch_hole_supported",
    ] {
        let _ = key(&output.data, name);
    }
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    let text = output.table.render(false);
    assert!(text.starts_with(&format!("Space usage: {}\n", path)), "{}", text);
}

#[test]
fn usage_by_volume_lists_every_volume() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("usage", false, false);
    let output = dispatch(
        &ctx,
        &invocation(
            "usage",
            vec![path.clone()],
            vec![("by".to_string(), Some("volume".to_string()))],
        ),
    )
    .expect("space usage --by volume");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "by"), &JsonValue::s("volume"));
    let volumes = match key(&output.data, "volumes") {
        JsonValue::Array(items) => items.clone(),
        other => panic!("expected an array, got {:?}", other),
    };
    assert!(!volumes.is_empty(), "a formatted image has a root volume");
    let first = volumes.first().expect("one volume");
    for name in [
        "volume_id",
        "name",
        "used_blocks",
        "used_size_bytes",
        "used_size_human",
        "quota_blocks",
        "quota_unlimited",
        "reserve_blocks",
        "free_in_quota_blocks",
        "quota_used_pct",
        "encrypted",
        "encryption_mode",
    ] {
        let _ = key(first, name);
    }
    assert_eq!(
        key(&output.data, "volume_count"),
        &JsonValue::u(volumes.len() as u64)
    );
    let text = output.table.render(false);
    assert!(text.contains("NAME"), "{}", text);
    for line in text.lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace in: {:?}", line);
    }
}

#[test]
fn usage_by_snapshot_is_empty_but_successful() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("usage", false, false);
    let output = dispatch(
        &ctx,
        &invocation(
            "usage",
            vec![path],
            vec![("by".to_string(), Some("snapshot".to_string()))],
        ),
    )
    .expect("space usage --by snapshot");
    // An empty result set is not a warning (§6.2).
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "snapshot_count"), &JsonValue::u(0));
    match key(&output.data, "snapshots") {
        JsonValue::Array(items) => assert!(items.is_empty()),
        other => panic!("expected an array, got {:?}", other),
    }
    assert!(output.table.render(false).contains("No snapshots."));
}

#[test]
fn usage_by_snapshot_reports_exclusive_space() {
    let (_dir, path) = image_fixture();
    take_snapshot(&path, "nightly");
    let ctx = ctx_for("usage", false, false);
    let output = dispatch(
        &ctx,
        &invocation(
            "usage",
            vec![path.clone()],
            vec![("by".to_string(), Some("snapshot".to_string()))],
        ),
    )
    .expect("space usage --by snapshot");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "snapshot_count"), &JsonValue::u(1));
    let snapshots = match key(&output.data, "snapshots") {
        JsonValue::Array(items) => items.clone(),
        other => panic!("expected an array, got {:?}", other),
    };
    let first = snapshots.first().expect("one snapshot");
    assert_eq!(key(first, "name"), &JsonValue::s("nightly"));
    assert_eq!(key(first, "internal"), &JsonValue::b(false));
    for name in [
        "volume_id",
        "created_at",
        "created_at_ns",
        "used_blocks",
        "used_size_bytes",
        "used_size_human",
        "exclusive_blocks",
        "exclusive_size_bytes",
        "exclusive_size_human",
    ] {
        let _ = key(first, name);
    }
    let text = output.table.render(false);
    assert!(text.contains("nightly"), "{}", text);
    assert!(text.contains("note: exclusive space is"), "{}", text);
    assert_fsck_clean(&path);
}

#[test]
fn usage_rejects_an_unknown_grouping() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("usage", false, false);
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation(
                "usage",
                vec![path],
                vec![("by".to_string(), Some("galaxy".to_string()))],
            ),
        ),
        "unknown --by value",
    );
    assert_eq!(err.code, "ENG-E-0004");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn low_space_threshold_is_ten_percent() {
    assert!(low_on_space(5, 100));
    assert!(!low_on_space(10, 100));
    assert!(!low_on_space(0, 0));
}

#[test]
fn quota_and_encryption_render_as_documented() {
    let unlimited = record_fixture(0, 10, 0);
    assert_eq!(free_in_quota(&unlimited), None);
    assert_eq!(encryption_mode(&unlimited), "none");

    let limited = record_fixture(100, 40, 2);
    assert_eq!(free_in_quota(&limited), Some(60));
    assert_eq!(encryption_mode(&limited), "per-file");

    let whole_volume = record_fixture(100, 200, 1);
    assert_eq!(free_in_quota(&whole_volume), Some(0));
    assert_eq!(encryption_mode(&whole_volume), "volume");
}

// ----------------------------------------------------------------- defrag --

#[test]
fn defrag_analyze_is_read_only_and_reports_counters() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("defrag", false, false);
    let output = dispatch(
        &ctx,
        &invocation(
            "defrag",
            vec![path.clone()],
            vec![("analyze".to_string(), None)],
        ),
    )
    .expect("space defrag --analyze");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "analyze"), &JsonValue::b(true));
    assert_eq!(key(&output.data, "volume"), &JsonValue::s("root"));
    for name in [
        "threshold",
        "total_files",
        "fragmented_files",
        "fragmented_pct",
        "total_extents",
        "ideal_extents",
        "excess_extents",
        "compressed_skipped",
        "top_fragmented_count",
        "top_fragmented",
    ] {
        let _ = key(&output.data, name);
    }
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    assert_fsck_clean(&path);
}

#[test]
fn defrag_rejects_a_zero_threshold() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("defrag", false, false);
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation(
                "defrag",
                vec![path],
                vec![
                    ("analyze".to_string(), None),
                    ("threshold".to_string(), Some("0".to_string())),
                ],
            ),
        ),
        "--threshold 0",
    );
    assert_eq!(err.code, "ENG-E-0004");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn defrag_run_refuses_without_yes() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("defrag", false, false);
    let err = expect_err(
        dispatch(&ctx, &invocation("defrag", vec![path], Vec::new())),
        "defrag without --yes",
    );
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn defrag_dry_run_plans_without_writing() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("defrag", false, true);
    let output = dispatch(&ctx, &invocation("defrag", vec![path.clone()], Vec::new()))
        .expect("space defrag --dry-run");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(true));
    let planned = key(&output.data, "planned");
    for name in [
        "files_analyzed",
        "files_defragged",
        "files_skipped",
        "blocks_moved",
        "moved_bytes",
        "moved_human",
        "extents_before",
        "extents_after",
    ] {
        let _ = key(planned, name);
    }
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    assert_fsck_clean(&path);
}

#[test]
fn defrag_run_applies_and_keeps_the_image_clean() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("defrag", true, false);
    let output = dispatch(&ctx, &invocation("defrag", vec![path.clone()], Vec::new()))
        .expect("space defrag --yes");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(false));
    for name in [
        "files_analyzed",
        "files_defragged",
        "files_skipped",
        "blocks_moved",
        "moved_bytes",
        "moved_human",
        "extents_before",
        "extents_after",
        "results",
    ] {
        let _ = key(&output.data, name);
    }
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    assert_fsck_clean(&path);
}

#[test]
fn defrag_reports_an_unknown_volume() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("defrag", false, false);
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation(
                "defrag",
                vec![path],
                vec![
                    ("analyze".to_string(), None),
                    ("volume".to_string(), Some("absent".to_string())),
                ],
            ),
        ),
        "unknown volume",
    );
    assert_eq!(err.code, "ENG-E-0200");
    assert_eq!(err.exit_code(), 2);
}

// ------------------------------------------------------------------- trim --

#[test]
fn trim_dry_run_matches_the_normative_shape() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("trim", false, true);
    let output = dispatch(&ctx, &invocation("trim", vec![path.clone()], Vec::new()))
        .expect("space trim --dry-run");
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(true));
    let planned = key(&output.data, "planned");
    for name in [
        "blocks_trimmed",
        "runs_punched",
        "reclaimed_bytes",
        "reclaimed_human",
    ] {
        let _ = key(planned, name);
    }
    let _ = key(&output.data, "punch_hole_supported");
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    assert_fsck_clean(&path);
}

#[test]
fn trim_refuses_without_yes() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("trim", false, false);
    let err = expect_err(
        dispatch(&ctx, &invocation("trim", vec![path], Vec::new())),
        "trim without --yes",
    );
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn trim_applies_and_keeps_the_image_clean() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("trim", true, false);
    let output = dispatch(&ctx, &invocation("trim", vec![path.clone()], Vec::new()))
        .expect("space trim --yes");
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(false));
    for name in [
        "blocks_trimmed",
        "runs_punched",
        "reclaimed_bytes",
        "reclaimed_human",
        "punch_hole_supported",
    ] {
        let _ = key(&output.data, name);
    }
    // Nothing is reclaimed when the backing filesystem has no PUNCH_HOLE.
    if key(&output.data, "punch_hole_supported") == &JsonValue::b(false) {
        assert_eq!(key(&output.data, "reclaimed_bytes"), &JsonValue::u(0));
    }
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    assert_fsck_clean(&path);
}

// ----------------------------------------------------------------- schema --

#[test]
fn schema_exists_for_every_action() {
    for action in ["usage", "defrag", "trim"] {
        let value = schema(action).expect("schema for a known action");
        assert!(matches!(value, JsonValue::Object(_)));
    }
    assert!(schema("nonexistent").is_none());
}

#[test]
fn dispatch_rejects_an_unknown_action() {
    let ctx = ctx_for("usage", false, false);
    let known = invocation("usage", vec!["/nonexistent.img".to_string()], Vec::new());
    let forged = Invocation {
        object: known.object.clone(),
        action: "vacuum".to_string(),
        targets: known.targets.clone(),
        flags: Flags::none(),
        spec: known.spec,
    };
    let err = expect_err(dispatch(&ctx, &forged), "unknown action");
    assert_eq!(err.code, "ENG-E-0003");
    assert_eq!(err.exit_code(), 3);
}
