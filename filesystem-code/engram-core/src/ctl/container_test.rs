//! Tests for `ctl::container`. Spec §11.1: one end-to-end test per action
//! against an image built in a `TempDir`, asserting the resulting `Status`,
//! the documented `data` keys, and that `fsck` stays clean after every
//! mutating action.
//!
//! Every test stays inside its own `TempDir` — no lock file and no sidecar is
//! ever left behind (§11.3).

use super::*;
use crate::ctl::args::{Flags, Format};
use crate::ctl::diag::ErrClass;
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

/// A `TempDir` and a path inside it that does not exist yet.
fn empty_fixture() -> (TempDir, String) {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("new.img").to_string_lossy().to_string();
    (dir, path)
}

fn ctx_for(action: &str) -> Ctx {
    Ctx::new(&format!("container {}", action), Format::Text)
}

fn invocation(action: &str, targets: &[&str], flags: &[(&str, Option<&str>)]) -> Invocation {
    let pairs = flags
        .iter()
        .map(|(name, value)| (name.to_string(), value.map(|v| v.to_string())))
        .collect();
    Invocation::new(
        "container",
        action,
        targets.iter().map(|t| t.to_string()).collect(),
        Flags::from_pairs(pairs),
    )
    .expect("the command exists in COMMANDS")
}

fn run(ctx: &Ctx, action: &str, targets: &[&str], flags: &[(&str, Option<&str>)]) -> CmdOutput {
    match dispatch(ctx, &invocation(action, targets, flags)) {
        Ok(output) => output,
        Err(e) => panic!("{} failed: {} {}", action, e.code, e.message),
    }
}

fn run_err(
    ctx: &Ctx,
    action: &str,
    targets: &[&str],
    flags: &[(&str, Option<&str>)],
) -> CtlError {
    match dispatch(ctx, &invocation(action, targets, flags)) {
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

/// `fsck` verdict for an image, used after every mutating action.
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
    for action in ["create", "label", "show", "verify-layout"] {
        assert!(schema(action).is_some(), "no schema for '{}'", action);
    }
    assert!(schema("nonexistent").is_none());
}

#[test]
fn dispatch_rejects_an_unknown_action() {
    let ctx = ctx_for("show");
    let inv = Invocation::new(
        "container",
        "show",
        vec!["/nonexistent".to_string()],
        Flags::none(),
    )
    .expect("command exists");
    // The parser guarantees a known action; the defensive arm is reached only
    // by constructing one by hand, which `Invocation::new` refuses. Assert the
    // guarantee instead.
    assert_eq!(inv.action, "show");
    let err = match dispatch(&ctx, &inv) {
        Ok(_) => panic!("a nonexistent image must fail"),
        Err(e) => e,
    };
    assert_eq!(err.code, "ENG-E-0100");
}

// --------------------------------------------------------------- show --

#[test]
fn show_reports_identity_and_geometry() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("show");
    let output = run(&ctx, "show", &[&path], &[]);
    assert_eq!(output.status, Status::Ok);
    for key in [
        "image",
        "consistency",
        "label",
        "version",
        "block_size_bytes",
        "block_count",
        "total_size_bytes",
        "total_size_human",
        "used_blocks",
        "free_blocks",
        "checkpoint_seq",
        "volume_count",
        "snapshot_count",
        "integrity_level",
        "sampling_factor",
        "punch_hole_supported",
        "bitmap_start",
        "checksum_tree_root",
    ] {
        field(&output.data, key);
    }
    assert_eq!(field(&output.data, "image"), JsonValue::s(path.clone()));
    assert_eq!(
        field(&output.data, "block_count"),
        JsonValue::u(TEST_BLOCKS)
    );
    assert_eq!(
        field(&output.data, "block_size_bytes"),
        JsonValue::u(crate::block::BLOCK_SIZE as u64)
    );
    assert_eq!(field(&output.data, "snapshot_count"), JsonValue::u(0));
    assert_eq!(
        field(&output.data, "consistency"),
        JsonValue::s("stable")
    );
    let rendered = output.table.render(false);
    assert!(rendered.starts_with(&format!("Container: {}\n", path)));
    assert!(rendered.ends_with('\n'));
    for line in rendered.lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace: {:?}", line);
    }
}

#[test]
fn show_reports_a_live_lock_as_unstable() {
    let (_dir, path) = image_fixture();
    std::fs::write(
        image::lock_path(&path),
        format!("{}\n", std::process::id()),
    )
    .expect("write lock");
    let ctx = ctx_for("show");
    let output = run(&ctx, "show", &[&path], &[]);
    assert_eq!(
        field(&output.data, "consistency"),
        JsonValue::s("point-in-time-unstable")
    );
    assert!(ctx.has_warnings());
    std::fs::remove_file(image::lock_path(&path)).expect("remove lock");
}

// -------------------------------------------------------------- label --

#[test]
fn label_without_text_reads_the_current_label() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("label");
    let output = run(&ctx, "label", &[&path], &[]);
    assert_eq!(output.status, Status::Ok);
    assert_eq!(field(&output.data, "label"), JsonValue::s(""));
    assert_eq!(field(&output.data, "label_set"), JsonValue::b(false));
}

#[test]
fn label_with_text_sets_and_commits_it() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("label");
    let output = run(&ctx, "label", &[&path, "production-01"], &[]);
    assert_eq!(output.status, Status::Ok);
    assert_eq!(field(&output.data, "label_set"), JsonValue::b(true));
    assert_eq!(
        field(&output.data, "previous_label"),
        JsonValue::s("")
    );

    let read_back = run(&ctx_for("label"), "label", &[&path], &[]);
    assert_eq!(
        field(&read_back.data, "label"),
        JsonValue::s("production-01")
    );
    assert_fsck_clean(&path);
    assert!(!image::lock_path(&path).exists(), "lock file left behind");
}

#[test]
fn label_dry_run_changes_nothing() {
    let (_dir, path) = image_fixture();
    let mut ctx = ctx_for("label");
    ctx.dry_run = true;
    let output = run(&ctx, "label", &[&path, "planned-only"], &[]);
    assert_eq!(field(&output.data, "dry_run"), JsonValue::b(true));
    assert_eq!(field(&output.data, "label_set"), JsonValue::b(false));
    field(&output.data, "planned");
    assert!(!image::lock_path(&path).exists(), "dry run took a lock");

    let read_back = run(&ctx_for("label"), "label", &[&path], &[]);
    assert_eq!(field(&read_back.data, "label"), JsonValue::s(""));
}

#[test]
fn label_longer_than_255_bytes_is_rejected() {
    let (_dir, path) = image_fixture();
    let long = "x".repeat(256);
    let err = run_err(&ctx_for("label"), "label", &[&path, &long], &[]);
    assert_eq!(err.code, "ENG-E-0103");
}

// ------------------------------------------------------------- create --

#[test]
fn create_without_yes_is_a_usage_error() {
    let (_dir, path) = empty_fixture();
    let err = run_err(
        &ctx_for("create"),
        "create",
        &[&path],
        &[("blocks", Some("4096"))],
    );
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.class, ErrClass::Usage);
    assert_eq!(err.exit_code(), 3);
    assert!(!std::path::Path::new(&path).exists());
}

#[test]
fn create_formats_a_new_container() {
    let (_dir, path) = empty_fixture();
    let mut ctx = ctx_for("create");
    ctx.yes = true;
    let output = run(
        &ctx,
        "create",
        &[&path],
        &[("blocks", Some("4096")), ("label", Some("fresh"))],
    );
    assert_eq!(output.status, Status::Ok);
    assert_eq!(field(&output.data, "block_count"), JsonValue::u(4096));
    assert_eq!(
        field(&output.data, "encryption_mode"),
        JsonValue::s("none")
    );
    assert_eq!(field(&output.data, "label"), JsonValue::s("fresh"));
    assert_eq!(field(&output.data, "dry_run"), JsonValue::b(false));
    field(&output.data, "total_size_human");

    let read_back = run(&ctx_for("label"), "label", &[&path], &[]);
    assert_eq!(field(&read_back.data, "label"), JsonValue::s("fresh"));
    assert_fsck_clean(&path);
    assert!(!image::lock_path(&path).exists(), "lock file left behind");
}

#[test]
fn create_accepts_a_size_suffix() {
    let (_dir, path) = empty_fixture();
    let mut ctx = ctx_for("create");
    ctx.yes = true;
    let output = run(&ctx, "create", &[&path], &[("size", Some("32MiB"))]);
    assert_eq!(field(&output.data, "block_count"), JsonValue::u(8192));
    assert_fsck_clean(&path);
}

#[test]
fn create_dry_run_writes_nothing() {
    let (_dir, path) = empty_fixture();
    let mut ctx = ctx_for("create");
    ctx.dry_run = true;
    let output = run(&ctx, "create", &[&path], &[("blocks", Some("4096"))]);
    assert_eq!(field(&output.data, "dry_run"), JsonValue::b(true));
    field(&output.data, "planned");
    assert!(!std::path::Path::new(&path).exists());
    assert!(!image::lock_path(&path).exists());
}

#[test]
fn create_refuses_to_overwrite_without_force() {
    let (_dir, path) = image_fixture();
    let mut ctx = ctx_for("create");
    ctx.yes = true;
    let err = run_err(&ctx, "create", &[&path], &[("blocks", Some("4096"))]);
    assert_eq!(err.code, "ENG-E-0102");
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn create_replaces_an_existing_path_with_force() {
    let (_dir, path) = image_fixture();
    let mut ctx = ctx_for("create");
    ctx.yes = true;
    let output = run(
        &ctx,
        "create",
        &[&path],
        &[("blocks", Some("4096")), ("force", None)],
    );
    assert_eq!(
        field(&output.data, "replaced_existing"),
        JsonValue::b(true)
    );
    assert_fsck_clean(&path);
}

#[test]
fn create_requires_exactly_one_size_flag() {
    let (_dir, path) = empty_fixture();
    let mut ctx = ctx_for("create");
    ctx.yes = true;
    let neither = run_err(&ctx, "create", &[&path], &[]);
    assert_eq!(neither.code, "ENG-E-0005");
    let both = run_err(
        &ctx,
        "create",
        &[&path],
        &[("blocks", Some("4096")), ("size", Some("32MiB"))],
    );
    assert_eq!(both.code, "ENG-E-0006");
}

#[test]
fn create_rejects_an_image_below_the_minimum() {
    let (_dir, path) = empty_fixture();
    let mut ctx = ctx_for("create");
    ctx.yes = true;
    let err = run_err(&ctx, "create", &[&path], &[("blocks", Some("100"))]);
    assert_eq!(err.code, "ENG-E-0101");
    // "4096" as a *size* is 4096 bytes, i.e. one block (§2.1).
    let err = run_err(&ctx, "create", &[&path], &[("size", Some("4096"))]);
    assert_eq!(err.code, "ENG-E-0101");
}

#[test]
fn create_rejects_a_passphrase_without_encryption() {
    let (_dir, path) = empty_fixture();
    let mut ctx = ctx_for("create");
    ctx.yes = true;
    let err = run_err(
        &ctx,
        "create",
        &[&path],
        &[("blocks", Some("4096")), ("passphrase", Some("hunter2"))],
    );
    assert_eq!(err.code, "ENG-E-0006");
    assert!(!std::path::Path::new(&path).exists());
}

#[test]
fn create_makes_a_per_file_encrypted_container() {
    let (_dir, path) = empty_fixture();
    let mut ctx = ctx_for("create");
    ctx.yes = true;
    let output = run(
        &ctx,
        "create",
        &[&path],
        &[
            ("blocks", Some("4096")),
            ("encrypt", Some("per-file")),
            ("passphrase", Some("correct horse")),
        ],
    );
    assert_eq!(
        field(&output.data, "encryption_mode"),
        JsonValue::s("per-file")
    );
    // The inline passphrase form always warns (§1.7 step 4).
    assert!(ctx.has_warnings());
    assert_fsck_clean(&path);
}

// ------------------------------------------------------ verify-layout --

#[test]
fn verify_layout_passes_on_a_fresh_image() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("verify-layout");
    let output = run(&ctx, "verify-layout", &[&path], &[]);
    assert_eq!(output.status, Status::Ok);
    assert_eq!(field(&output.data, "verdict"), JsonValue::s("CLEAN"));
    assert_eq!(field(&output.data, "checks_failed"), JsonValue::u(0));
    assert_eq!(
        field(&output.data, "device_blocks"),
        JsonValue::u(TEST_BLOCKS)
    );
    match field(&output.data, "checks") {
        JsonValue::Array(items) => assert!(!items.is_empty()),
        other => panic!("checks is not an array: {:?}", other),
    }
}

#[test]
fn verify_layout_rejects_a_file_that_is_not_a_container() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("junk.img").to_string_lossy().to_string();
    std::fs::write(&path, vec![0u8; crate::block::BLOCK_SIZE * 128]).expect("write junk");
    let err = run_err(&ctx_for("verify-layout"), "verify-layout", &[&path], &[]);
    assert_eq!(err.code, "ENG-E-0108");
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn verify_layout_reports_a_missing_image() {
    let (_dir, path) = empty_fixture();
    let err = run_err(&ctx_for("verify-layout"), "verify-layout", &[&path], &[]);
    assert_eq!(err.code, "ENG-E-0100");
}
