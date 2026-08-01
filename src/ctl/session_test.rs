//! Tests for `ctl::session` (§11.1).
//!
//! The xattr control interface needs a live FUSE mount, which a unit test may
//! not assume, so the tests here cover everything that does not: the status
//! grammar of §6.4, the `<mountpoint>/.` addressing rule of §9.2, the
//! `/proc/self/mounts` parser, `session list` against lock sidecars in a
//! `TempDir`, and the error codes returned when a path is not a mountpoint.
//!
//! Every test stays inside its own `TempDir` (§11.3).

use super::*;
use crate::ctl::args::{Flags, Format};
use tempfile::TempDir;

/// `Result::expect_err` needs `T: Debug`; `CmdOutput` has none.
fn expect_err<T>(result: Result<T, CtlError>, what: &str) -> CtlError {
    match result {
        Ok(_) => panic!("expected an error: {}", what),
        Err(e) => e,
    }
}

fn ctx_for(action: &str) -> Ctx {
    Ctx::new(&format!("session {}", action), Format::Json)
}

fn invocation(action: &str, targets: Vec<String>, flags: Vec<(&str, Option<&str>)>) -> Invocation {
    let entries = flags
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.map(|v| v.to_string())))
        .collect();
    Invocation::new("session", action, targets, Flags::from_pairs(entries))
        .expect("the command exists in COMMANDS")
}

fn field<'a>(data: &'a JsonValue, key: &str) -> &'a JsonValue {
    data.get(key)
        .unwrap_or_else(|| panic!("data.{} is missing", key))
}

// ------------------------------------------------ status-string grammar --

#[test]
fn idle_and_running_states_are_ok() {
    for state in ["idle", "verifying: phase 3", "running: 4/9", "analyzing"] {
        let outcome = classify(state);
        assert_eq!(outcome.status, Status::Ok, "state {:?}", state);
        assert_eq!(outcome.errors, 0);
        assert_eq!(outcome.warnings, 0);
    }
}

#[test]
fn complete_clean_is_ok() {
    let outcome = classify("complete: CLEAN");
    assert_eq!(outcome.status, Status::Ok);
    assert_eq!(outcome.summary, "CLEAN");
}

#[test]
fn complete_with_warnings_only_is_a_warning() {
    let outcome = classify("complete: 0 error(s), 3 warning(s)");
    assert_eq!(outcome.status, Status::Warning);
    assert_eq!(outcome.errors, 0);
    assert_eq!(outcome.warnings, 3);
}

#[test]
fn complete_with_errors_is_an_error() {
    let outcome = classify("complete: 2 error(s), 1 warning(s)");
    assert_eq!(outcome.status, Status::Error);
    assert_eq!(outcome.errors, 2);
    assert_eq!(outcome.warnings, 1);
}

#[test]
fn an_error_state_is_an_error_and_keeps_its_message() {
    let outcome = classify("error: snapshot failed");
    assert_eq!(outcome.status, Status::Error);
    assert_eq!(outcome.summary, "snapshot failed");
}

#[test]
fn terminal_and_running_predicates_agree_with_the_grammar() {
    assert!(is_terminal("complete: CLEAN"));
    assert!(is_terminal("error: broken"));
    assert!(!is_terminal("idle"));
    assert!(!is_terminal("running: 1/2"));

    assert!(is_running("running: 1/2"));
    assert!(is_running("verifying: phase 1"));
    assert!(!is_running("idle"));
    assert!(!is_running("complete: CLEAN"));
    assert!(!is_running(""));
}

// ---------------------------------------------------------- path rules --

#[test]
fn the_control_path_is_the_mount_root() {
    let plain = control_path("/mnt/engram").expect("cstring");
    assert_eq!(plain.to_string_lossy(), "/mnt/engram/.");
    let trailing = control_path("/mnt/engram/").expect("cstring");
    assert_eq!(trailing.to_string_lossy(), "/mnt/engram/.");
}

#[test]
fn a_nul_in_the_path_is_0900() {
    let err = expect_err(control_path("/mnt/eng\0ram"), "NUL byte in path");
    assert_eq!(err.code, "ENG-E-0900");
}

#[test]
fn paths_join_with_exactly_one_separator() {
    assert_eq!(join_path("/mnt/x", "/dir/file"), "/mnt/x/dir/file");
    assert_eq!(join_path("/mnt/x/", "dir/file"), "/mnt/x/dir/file");
    assert_eq!(join_path("/mnt/x", "/"), "/mnt/x/.");
}

// ------------------------------------------------- /proc/self/mounts ----

#[test]
fn mount_fields_are_unescaped() {
    assert_eq!(unescape_mount("/mnt/with\\040space"), "/mnt/with space");
    assert_eq!(unescape_mount("/mnt/plain"), "/mnt/plain");
    // A lone backslash is passed through rather than swallowed.
    assert_eq!(unescape_mount("/mnt/back\\"), "/mnt/back\\");
}

#[test]
fn reading_the_mount_table_never_panics() {
    // The table may legitimately contain no FUSE mount at all; the contract is
    // only that parsing succeeds and reports FUSE entries when present.
    for entry in read_mounts() {
        assert!(entry.fs_type.starts_with("fuse"), "{}", entry.fs_type);
        assert!(!entry.mountpoint.is_empty());
        assert!(!entry.source.is_empty());
    }
}

#[test]
fn an_unmounted_path_has_no_mount_entry() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().to_string_lossy().to_string();
    assert!(mount_entry(&path).is_none());
}

// -------------------------------------------------------- session list --

#[test]
fn list_reports_lock_state_per_image() {
    let dir = TempDir::new().expect("temp dir");
    let held = dir.path().join("held.img").to_string_lossy().to_string();
    let stale = dir.path().join("stale.img").to_string_lossy().to_string();
    let free = dir.path().join("free.img").to_string_lossy().to_string();
    std::fs::write(format!("{}.lock", held), format!("{}\n", std::process::id()))
        .expect("write live lock");
    std::fs::write(format!("{}.lock", stale), "4000000000\n").expect("write stale lock");

    let ctx = ctx_for("list");
    let output = dispatch(
        &ctx,
        &invocation(
            "list",
            vec![held.clone(), stale.clone(), free.clone()],
            vec![],
        ),
    )
    .expect("session list");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(field(&output.data, "image_count"), &JsonValue::u(3));
    let images = match field(&output.data, "images") {
        JsonValue::Array(items) => items.clone(),
        other => panic!("images is not an array: {:?}", other),
    };
    let states: Vec<String> = images
        .iter()
        .map(|row| match row.get("lock_state") {
            Some(JsonValue::Str(s)) => s.clone(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(states, vec!["held", "stale", "unlocked"]);
    let text = output.table.render(false);
    assert!(text.contains("LOCK_STATE"), "{}", text);
}

#[test]
fn list_with_no_images_reports_an_empty_set() {
    let dir = TempDir::new().expect("temp dir");
    let absent = dir.path().join("absent.img").to_string_lossy().to_string();
    let ctx = ctx_for("list");
    let output = dispatch(&ctx, &invocation("list", vec![absent], vec![])).expect("session list");
    // An empty result is not a warning (§6.2).
    assert_eq!(output.status, Status::Ok);
    assert!(output.data.get("mounts").is_some());
}

// ------------------------------------------------- not-a-mountpoint -----

#[test]
fn status_on_a_plain_directory_is_a_session_error() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().to_string_lossy().to_string();
    let ctx = ctx_for("status");
    let err = expect_err(
        dispatch(&ctx, &invocation("status", vec![path], vec![])),
        "plain directory is not an ENGRAM mount",
    );
    // ENODATA/ENOTSUP ⇒ 0901, anything else ⇒ 0900. Both are session errors.
    assert!(
        err.code == "ENG-E-0901" || err.code == "ENG-E-0900",
        "unexpected code {}",
        err.code
    );
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn check_on_a_plain_directory_never_triggers() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().to_string_lossy().to_string();
    let ctx = ctx_for("check");
    let err = expect_err(
        dispatch(&ctx, &invocation("check", vec![path], vec![])),
        "plain directory is not an ENGRAM mount",
    );
    assert!(
        err.code == "ENG-E-0901" || err.code == "ENG-E-0900",
        "unexpected code {}",
        err.code
    );
}

// ------------------------------------------------------- unmount plan ---

#[test]
fn unmount_dry_run_plans_without_calling_the_helper() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().to_string_lossy().to_string();
    let mut ctx = ctx_for("unmount");
    ctx.dry_run = true;
    let output = dispatch(&ctx, &invocation("unmount", vec![path.clone()], vec![]))
        .expect("session unmount --dry-run");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(field(&output.data, "dry_run"), &JsonValue::b(true));
    assert_eq!(field(&output.data, "unmounted"), &JsonValue::b(false));
    assert_eq!(field(&output.data, "mountpoint"), &JsonValue::s(path));
}

// --------------------------------------------------------- mount plan ---

#[test]
fn mount_dry_run_reports_the_plan_and_mounts_nothing() {
    let dir = TempDir::new().expect("temp dir");
    let image = dir.path().join("m.img").to_string_lossy().to_string();
    let mountpoint = dir.path().join("mnt").to_string_lossy().to_string();
    std::fs::create_dir(&mountpoint).expect("create mountpoint");
    let mut ctx = ctx_for("mount");
    ctx.dry_run = true;
    let output = dispatch(
        &ctx,
        &invocation(
            "mount",
            vec![image.clone(), mountpoint.clone()],
            vec![("read-only", None)],
        ),
    )
    .expect("session mount --dry-run");
    assert_eq!(field(&output.data, "read_only"), &JsonValue::b(true));
    assert_eq!(field(&output.data, "auto_snapshot"), &JsonValue::b(false));
    assert_eq!(field(&output.data, "dry_run"), &JsonValue::b(true));
    assert_eq!(
        field(&output.data, "mounted_for_seconds"),
        &JsonValue::u(0)
    );
    // Nothing was mounted and no lock was taken.
    assert!(!std::path::Path::new(&format!("{}.lock", image)).exists());
}

#[test]
fn mount_with_a_snapshot_implies_read_only() {
    let dir = TempDir::new().expect("temp dir");
    let image = dir.path().join("s.img").to_string_lossy().to_string();
    let mountpoint = dir.path().join("mnt").to_string_lossy().to_string();
    std::fs::create_dir(&mountpoint).expect("create mountpoint");
    let mut ctx = ctx_for("mount");
    ctx.dry_run = true;
    let output = dispatch(
        &ctx,
        &invocation(
            "mount",
            vec![image, mountpoint],
            vec![("snapshot", Some("nightly"))],
        ),
    )
    .expect("session mount --dry-run");
    assert_eq!(field(&output.data, "read_only"), &JsonValue::b(true));
    assert_eq!(field(&output.data, "snapshot"), &JsonValue::s("nightly"));
}

// ------------------------------------------------------------ schema ----

#[test]
fn every_action_has_a_schema_and_an_unknown_one_has_none() {
    for action in [
        "check",
        "defrag",
        "list",
        "mount",
        "shared-blocks",
        "status",
        "unmount",
    ] {
        assert!(schema(action).is_some(), "missing schema for {}", action);
    }
    assert!(schema("nonsense").is_none());
}

#[test]
fn dispatch_rejects_an_unknown_action_as_usage() {
    let ctx = ctx_for("status");
    let inv = Invocation::new("session", "status", vec!["/mnt".to_string()], Flags::none())
        .expect("spec exists");
    let forged = Invocation {
        object: inv.object.clone(),
        action: "nonsense".to_string(),
        targets: inv.targets.clone(),
        flags: Flags::none(),
        spec: inv.spec,
    };
    let err = expect_err(dispatch(&ctx, &forged), "unknown action");
    assert_eq!(err.code, "ENG-E-0003");
    assert_eq!(err.exit_code(), 3);
}
