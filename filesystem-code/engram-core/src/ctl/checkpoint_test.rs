//! Tests for `ctl::checkpoint`. Spec §11.1: one end-to-end test per action
//! against an image built in a `TempDir`, asserting the resulting `Status`,
//! the documented `data` keys, and that `fsck` stays clean after the mutating
//! action.
//!
//! Every test stays inside its own `TempDir` — no lock file and no sidecar is
//! ever left behind (§11.3).

use super::*;
use crate::ctl::args::{Flags, Format};
use crate::ctl::diag::{ErrClass, Status};
use crate::fsck;
use tempfile::TempDir;

/// Blocks for a test image: the documented minimum (16 MiB).
const TEST_BLOCKS: u64 = 4096;

/// A formatted image inside a fresh `TempDir`.
fn image_fixture() -> (TempDir, String) {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("test.img").to_string_lossy().to_string();
    fuse_fs::mkfs(&path, TEST_BLOCKS).expect("mkfs");
    (dir, path)
}

fn ctx_for(action: &str) -> Ctx {
    Ctx::new(&format!("checkpoint {}", action), Format::Text)
}

fn invocation(action: &str, targets: &[&str]) -> Invocation {
    Invocation::new(
        "checkpoint",
        action,
        targets.iter().map(|t| t.to_string()).collect(),
        Flags::none(),
    )
    .expect("the command exists in COMMANDS")
}

fn run(ctx: &Ctx, action: &str, targets: &[&str]) -> CmdOutput {
    match dispatch(ctx, &invocation(action, targets)) {
        Ok(output) => output,
        Err(e) => panic!("{} failed: {} {}", action, e.code, e.message),
    }
}

fn run_err(ctx: &Ctx, action: &str, targets: &[&str]) -> CtlError {
    match dispatch(ctx, &invocation(action, targets)) {
        Ok(_) => panic!("{} unexpectedly succeeded", action),
        Err(e) => e,
    }
}

/// Fetch a documented key, failing the test when it is absent.
fn field(data: &JsonValue, key: &str) -> JsonValue {
    match data.get(key) {
        Some(value) => value.clone(),
        None => panic!("data is missing the key '{}'", key),
    }
}

fn as_u64(value: JsonValue) -> u64 {
    match value {
        JsonValue::UInt(n) => n,
        other => panic!("expected an unsigned integer, got {:?}", other),
    }
}

/// The sequence the image would currently recover to.
fn current_seq(path: &str) -> u64 {
    as_u64(field(
        &run(&ctx_for("show"), "show", &[path]).data,
        "checkpoint_seq",
    ))
}

/// Commit one extra checkpoint by setting the container label.
fn set_label(path: &str, text: &str) {
    let ctx = Ctx::new("container label", Format::Text);
    let inv = Invocation::new(
        "container",
        "label",
        vec![path.to_string(), text.to_string()],
        Flags::none(),
    )
    .expect("command exists");
    if let Err(e) = crate::ctl::container::dispatch(&ctx, &inv) {
        panic!("set label: {} {}", e.code, e.message);
    }
}

/// The container label as `container label` reports it.
fn read_label(path: &str) -> String {
    let ctx = Ctx::new("container label", Format::Text);
    let inv = Invocation::new(
        "container",
        "label",
        vec![path.to_string()],
        Flags::none(),
    )
    .expect("command exists");
    match crate::ctl::container::dispatch(&ctx, &inv) {
        Ok(output) => match field(&output.data, "label") {
            JsonValue::Str(s) => s,
            other => panic!("label is not a string: {:?}", other),
        },
        Err(e) => panic!("read label: {} {}", e.code, e.message),
    }
}

fn assert_fsck_clean(path: &str) {
    let ctx = ctx_for("show");
    let mut image = match image::open_ro(&ctx, path) {
        Ok(image) => image,
        Err(e) => panic!("open for fsck: {} {}", e.code, e.message),
    };
    let report = fsck::fsck(&mut image.dev, &image.alloc, &image.sb);
    assert!(report.is_clean(), "fsck not clean: {}", report.summary());
}

// ------------------------------------------------------------- schema --

#[test]
fn schema_covers_every_action_and_nothing_else() {
    for action in ["list", "show", "rollback"] {
        assert!(schema(action).is_some(), "no schema for '{}'", action);
    }
    assert!(schema("nonexistent").is_none());
}

// --------------------------------------------------------------- list --

#[test]
fn list_reports_the_ring() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("list");
    let output = run(&ctx, "list", &[&path]);
    assert_eq!(output.status, Status::Ok);
    for key in [
        "image",
        "consistency",
        "ring_slots",
        "checkpoint_count",
        "active_seq",
        "checkpoints",
    ] {
        field(&output.data, key);
    }
    let count = as_u64(field(&output.data, "checkpoint_count"));
    assert!(count >= 1, "a formatted image has at least one checkpoint");
    assert_eq!(
        field(&output.data, "ring_slots"),
        JsonValue::u(crate::checkpoint::CHECKPOINT_AREA_BLOCKS)
    );

    let rendered = output.table.render(false);
    assert!(rendered.contains("SLOT"));
    assert!(rendered.contains("SEQ"));
    assert!(rendered.ends_with('\n'));
    for line in rendered.lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace: {:?}", line);
    }
}

#[test]
fn list_marks_exactly_one_active_checkpoint() {
    let (_dir, path) = image_fixture();
    set_label(&path, "one");
    let output = run(&ctx_for("list"), "list", &[&path]);
    let active_seq = as_u64(field(&output.data, "active_seq"));
    let entries = match field(&output.data, "checkpoints") {
        JsonValue::Array(items) => items,
        other => panic!("checkpoints is not an array: {:?}", other),
    };
    let active: Vec<&JsonValue> = entries
        .iter()
        .filter(|e| e.get("active") == Some(&JsonValue::b(true)))
        .collect();
    assert_eq!(active.len(), 1, "exactly one checkpoint is active");
    assert_eq!(active_seq, current_seq(&path));
}

// --------------------------------------------------------------- show --

#[test]
fn show_reports_the_recovery_target() {
    let (_dir, path) = image_fixture();
    let output = run(&ctx_for("show"), "show", &[&path]);
    assert_eq!(output.status, Status::Ok);
    for key in [
        "image",
        "consistency",
        "checkpoint_seq",
        "slot",
        "ring_slots",
        "valid_slot_count",
        "oldest_seq",
        "newest_seq",
        "label",
        "version",
        "block_count",
        "total_size_bytes",
        "total_size_human",
        "checksum_tree_root",
    ] {
        field(&output.data, key);
    }
    assert_eq!(
        field(&output.data, "block_count"),
        JsonValue::u(TEST_BLOCKS)
    );
    let seq = as_u64(field(&output.data, "checkpoint_seq"));
    assert_eq!(
        field(&output.data, "slot"),
        JsonValue::u(seq % crate::checkpoint::CHECKPOINT_AREA_BLOCKS)
    );
}

#[test]
fn show_reports_a_missing_image() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("absent.img").to_string_lossy().to_string();
    let err = run_err(&ctx_for("show"), "show", &[&path]);
    assert_eq!(err.code, "ENG-E-0100");
}

// ----------------------------------------------------------- rollback --

#[test]
fn rollback_without_yes_is_a_usage_error() {
    let (_dir, path) = image_fixture();
    let seq = current_seq(&path);
    let err = run_err(&ctx_for("rollback"), "rollback", &[&path, &seq.to_string()]);
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.class, ErrClass::Usage);
    assert_eq!(err.exit_code(), 3);
    assert_eq!(current_seq(&path), seq, "nothing was committed");
}

#[test]
fn rollback_rejects_a_non_numeric_sequence() {
    let (_dir, path) = image_fixture();
    let mut ctx = ctx_for("rollback");
    ctx.yes = true;
    let err = run_err(&ctx, "rollback", &[&path, "newest"]);
    assert_eq!(err.code, "ENG-E-0004");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn rollback_rejects_an_unknown_sequence() {
    let (_dir, path) = image_fixture();
    let mut ctx = ctx_for("rollback");
    ctx.yes = true;
    let err = run_err(&ctx, "rollback", &[&path, "999999"]);
    assert_eq!(err.code, "ENG-E-0105");
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn rollback_dry_run_plans_without_committing() {
    let (_dir, path) = image_fixture();
    set_label(&path, "before");
    let target = current_seq(&path);
    set_label(&path, "after");
    let before = current_seq(&path);

    let mut ctx = ctx_for("rollback");
    ctx.dry_run = true;
    let output = run(&ctx, "rollback", &[&path, &target.to_string()]);
    assert_eq!(field(&output.data, "dry_run"), JsonValue::b(true));
    assert_eq!(field(&output.data, "target_seq"), JsonValue::u(target));
    assert_eq!(field(&output.data, "previous_seq"), JsonValue::u(before));
    field(&output.data, "planned");
    assert!(!image::lock_path(&path).exists(), "dry run took a lock");
    assert_eq!(current_seq(&path), before, "nothing was committed");
    assert_eq!(read_label(&path), "after");
}

#[test]
fn rollback_restores_the_target_state() {
    let (_dir, path) = image_fixture();
    set_label(&path, "before");
    let target = current_seq(&path);
    set_label(&path, "after");
    let before = current_seq(&path);
    assert!(before > target);

    let mut ctx = ctx_for("rollback");
    ctx.yes = true;
    let output = run(&ctx, "rollback", &[&path, &target.to_string()]);
    for key in [
        "image",
        "dry_run",
        "target_seq",
        "target_slot",
        "previous_seq",
        "new_seq",
        "orphans_reclaimed",
        "reclaimed_bytes",
        "reclaimed_human",
    ] {
        field(&output.data, key);
    }
    let new_seq = as_u64(field(&output.data, "new_seq"));
    assert!(
        new_seq > before,
        "the rollback commit must outbid every forward checkpoint"
    );
    assert_eq!(current_seq(&path), new_seq);
    assert_eq!(read_label(&path), "before", "the target state is restored");
    assert_fsck_clean(&path);
    assert!(!image::lock_path(&path).exists(), "lock file left behind");
}
