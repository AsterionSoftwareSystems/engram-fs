//! Tests for `ctl::health`. Spec §11.1: one end-to-end test per action
//! against an image built in a `TempDir`, asserting the exit-code-relevant
//! `Status`, the documented `data` keys, and that `fsck` stays clean after
//! every mutating action.
//!
//! Nothing is written outside the `TempDir` — the scrub sidecar and the lock
//! file both live next to the image (§11.3).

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
    let mut ctx = Ctx::new(&format!("health {}", action), Format::Json);
    ctx.yes = yes;
    ctx.dry_run = dry_run;
    ctx
}

/// An invocation of one `health` action.
fn invocation(
    action: &str,
    targets: Vec<String>,
    flags: Vec<(String, Option<String>)>,
) -> Invocation {
    Invocation::new("health", action, targets, Flags::from_pairs(flags))
        .expect("health action exists in COMMANDS")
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

/// A report carrying `count` synthetic findings of one severity.
fn report_with(severity: FsckSeverity, count: usize) -> FsckReport {
    let mut report = FsckReport::default();
    for index in 0..count {
        report.findings.push(crate::fsck::Finding {
            severity,
            category: "refcount",
            message: format!("synthetic finding {}", index),
        });
    }
    report
}

// ------------------------------------------------------------------ check --

#[test]
fn check_on_a_fresh_image_is_ok_and_clean() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("check", false, false);
    let output =
        dispatch(&ctx, &invocation("check", vec![path.clone()], Vec::new())).expect("health check");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "verdict"), &JsonValue::s("CLEAN"));
    assert_eq!(key(&output.data, "is_clean"), &JsonValue::b(true));
    assert_eq!(key(&output.data, "consistency"), &JsonValue::s("stable"));
    for name in [
        "image",
        "summary",
        "superblock_ok",
        "has_omap",
        "volume_count",
        "volumes_checked",
        "snapshot_count",
        "nodes_checked",
        "inodes_checked",
        "data_blocks_counted",
        "total_file_extents",
        "fragmented_file_count",
        "refcount_mismatches",
        "bitmap_errors",
        "data_checksum_errors",
        "root_checksum_errors",
        "cib_errors",
        "metadata_nodes_verified",
        "inode_checksums_verified",
        "inode_checksums_missing",
        "finding_count",
        "critical_count",
        "error_count",
        "warning_count",
        "info_count",
        "use_after_free_count",
        "findings_truncated",
        "findings_reported",
        "findings",
    ] {
        let _ = key(&output.data, name);
    }
    assert!(matches!(key(&output.data, "findings"), JsonValue::Array(_)));
    // A read-only command never takes the lock.
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    assert_fsck_clean(&path);
}

#[test]
fn check_renders_the_summary_block_in_text_mode() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("check", false, false);
    let output =
        dispatch(&ctx, &invocation("check", vec![path.clone()], Vec::new())).expect("health check");
    let text = output.table.render(false);
    assert!(
        text.starts_with(&format!("Health check: {}\n", path)),
        "{}",
        text
    );
    assert!(text.contains("verdict"), "{}", text);
    assert!(text.contains("CLEAN"), "{}", text);
    for line in text.lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace in: {:?}", line);
    }
}

#[test]
fn check_rejects_a_non_numeric_findings_value() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("check", false, false);
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation(
                "check",
                vec![path],
                vec![("findings".to_string(), Some("many".to_string()))],
            ),
        ),
        "non-numeric --findings",
    );
    assert_eq!(err.code, "ENG-E-0004");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn findings_are_capped_and_flagged_as_truncated() {
    let report = report_with(FsckSeverity::Error, 5);
    let (findings, truncated) = findings_json(&report, 2);
    match findings {
        JsonValue::Array(items) => assert_eq!(items.len(), 2),
        other => panic!("expected an array, got {:?}", other),
    }
    assert!(truncated);

    let (all, truncated) = findings_json(&report, 0);
    match all {
        JsonValue::Array(items) => assert_eq!(items.len(), 5),
        other => panic!("expected an array, got {:?}", other),
    }
    assert!(!truncated);
}

#[test]
fn verdict_follows_the_worst_finding() {
    assert_eq!(verdict(&FsckReport::default()), "CLEAN");
    assert_eq!(verdict(&report_with(FsckSeverity::Warning, 1)), "WARNING");
    assert_eq!(verdict(&report_with(FsckSeverity::Error, 1)), "ERROR");
    assert_eq!(verdict(&report_with(FsckSeverity::Critical, 1)), "ERROR");
}

#[test]
fn fsck_severities_survive_verbatim() {
    assert_eq!(fsck_severity_str(FsckSeverity::Info), "info");
    assert_eq!(fsck_severity_str(FsckSeverity::Warning), "warning");
    assert_eq!(fsck_severity_str(FsckSeverity::Error), "error");
    assert_eq!(fsck_severity_str(FsckSeverity::Critical), "critical");
}

#[test]
fn status_is_error_for_errors_and_warning_for_warnings() {
    let ctx = ctx_for("check", false, false);
    assert_eq!(
        report_status(&ctx, &report_with(FsckSeverity::Error, 2)),
        Status::Error
    );
    let ctx = ctx_for("check", false, false);
    assert_eq!(
        report_status(&ctx, &report_with(FsckSeverity::Warning, 1)),
        Status::Warning
    );
    let ctx = ctx_for("check", false, false);
    assert_eq!(report_status(&ctx, &FsckReport::default()), Status::Ok);
}

#[test]
fn findings_line_breaks_down_by_severity() {
    let mut report = report_with(FsckSeverity::Error, 2);
    report.findings.push(crate::fsck::Finding {
        severity: FsckSeverity::Warning,
        category: "fragment",
        message: "inode 3312 has 41 extents".to_string(),
    });
    assert_eq!(findings_line(&report), "3 (2 error, 1 warning)");
    assert_eq!(findings_line(&FsckReport::default()), "0");
}

// ----------------------------------------------------------------- repair --

#[test]
fn repair_refuses_without_yes() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("repair", false, false);
    let err = expect_err(
        dispatch(&ctx, &invocation("repair", vec![path], Vec::new())),
        "repair without --yes",
    );
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn repair_dry_run_plans_without_writing() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("repair", false, true);
    let output = dispatch(&ctx, &invocation("repair", vec![path.clone()], Vec::new()))
        .expect("health repair --dry-run");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(true));
    let planned = key(&output.data, "planned");
    let _ = key(planned, "orphans_freed");
    let _ = key(planned, "refcounts_fixed");
    let _ = key(planned, "use_after_free_blocks");
    let _ = key(&output.data, "initial_check");
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    assert_fsck_clean(&path);
}

#[test]
fn repair_applies_and_leaves_the_image_clean() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("repair", true, false);
    let output = dispatch(&ctx, &invocation("repair", vec![path.clone()], Vec::new()))
        .expect("health repair --yes");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(false));
    assert_eq!(key(&output.data, "post_repair_clean"), &JsonValue::b(true));
    let _ = key(&output.data, "orphans_freed");
    let _ = key(&output.data, "refcounts_fixed");
    let _ = key(&output.data, "use_after_free_blocks");
    let _ = key(&output.data, "post_check");
    // The lock is released when the image is dropped.
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    assert_fsck_clean(&path);
}

// ------------------------------------------------------------------ scrub --

#[test]
fn scrub_reports_its_sidecar_and_stays_clean() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("scrub", false, false);
    let output =
        dispatch(&ctx, &invocation("scrub", vec![path.clone()], Vec::new())).expect("health scrub");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "verdict"), &JsonValue::s("CLEAN"));
    assert_eq!(key(&output.data, "full"), &JsonValue::b(false));
    assert_eq!(key(&output.data, "resumed"), &JsonValue::b(false));
    for name in [
        "sidecar_path",
        "sampling_factor",
        "is_clean",
        "blocks_scanned",
        "blocks_verified",
        "checksum_errors",
        "affected_inodes",
        "root_checksum_errors",
        "transient_retries",
        "compressed_chunks_verified",
        "compressed_chunk_errors",
        "checksum_lookup_errors",
    ] {
        let _ = key(&output.data, name);
    }
    assert_eq!(
        key(&output.data, "sidecar_path"),
        &JsonValue::s(format!("{}.scrub", path))
    );
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
    assert_fsck_clean(&path);
}

#[test]
fn scrub_rejects_full_together_with_resume() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("scrub", false, false);
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation(
                "scrub",
                vec![path],
                vec![("full".to_string(), None), ("resume".to_string(), None)],
            ),
        ),
        "--full with --resume",
    );
    assert_eq!(err.code, "ENG-E-0006");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn scrub_reset_removes_the_sidecar_first() {
    let (_dir, path) = image_fixture();
    let sidecar = format!("{}.scrub", path);
    std::fs::write(&sidecar, [0u8; 8]).expect("write a bogus sidecar");
    let ctx = ctx_for("scrub", false, false);
    let output = dispatch(
        &ctx,
        &invocation(
            "scrub",
            vec![path.clone()],
            vec![("reset".to_string(), None)],
        ),
    )
    .expect("health scrub --reset");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "resumed"), &JsonValue::b(false));
}

#[test]
fn scrub_resume_rejects_an_unreadable_sidecar() {
    let (_dir, path) = image_fixture();
    std::fs::write(format!("{}.scrub", path), [0u8; 8]).expect("write a short sidecar");
    let ctx = ctx_for("scrub", false, false);
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation("scrub", vec![path], vec![("resume".to_string(), None)]),
        ),
        "truncated scrub sidecar",
    );
    assert_eq!(err.code, "ENG-E-0403");
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn scrub_verdict_flags_transient_retries() {
    let mut report = ScrubReport::default();
    assert_eq!(scrub_verdict(&report), "CLEAN");
    report.transient_retries = 1;
    assert_eq!(scrub_verdict(&report), "WARNING");
    report.checksum_errors = 1;
    assert_eq!(scrub_verdict(&report), "ERROR");

    let ctx = ctx_for("scrub", false, false);
    assert_eq!(scrub_status(&ctx, &report), Status::Error);
}

// ----------------------------------------------------------------- status --

#[test]
fn status_reports_the_persisted_integrity_level() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("status", false, false);
    let output = dispatch(&ctx, &invocation("status", vec![path.clone()], Vec::new()))
        .expect("health status");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "integrity_level"), &JsonValue::u(0));
    assert_eq!(
        key(&output.data, "integrity_level_name"),
        &JsonValue::s("normal")
    );
    assert_eq!(
        key(&output.data, "scrub_sidecar_present"),
        &JsonValue::b(false)
    );
    let _ = key(&output.data, "sampling_factor");
    let _ = key(&output.data, "version");
    assert!(key(&output.data, "scrub").is_empty_object());
    assert!(!std::path::Path::new(&format!("{}.scrub", path)).exists());
}

#[test]
fn status_sees_a_scrub_sidecar_after_a_scrub() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("scrub", false, false);
    dispatch(&ctx, &invocation("scrub", vec![path.clone()], Vec::new())).expect("health scrub");
    let ctx = ctx_for("status", false, false);
    let output = dispatch(&ctx, &invocation("status", vec![path.clone()], Vec::new()))
        .expect("health status");
    assert_eq!(
        key(&output.data, "scrub_sidecar_present"),
        &JsonValue::b(true)
    );
    let scrub = key(&output.data, "scrub");
    let _ = key(scrub, "complete");
    let _ = key(scrub, "blocks_scanned");
    let _ = key(scrub, "started_at");
    let _ = key(scrub, "started_at_ns");
}

#[test]
fn integrity_level_names_cover_every_persisted_value() {
    assert_eq!(integrity_level_name(0), "normal");
    assert_eq!(integrity_level_name(1), "elevated");
    assert_eq!(integrity_level_name(2), "full");
    assert_eq!(integrity_level_name(3), "scrub-recommended");
    assert_eq!(integrity_level_name(9), "unknown");
}

// ----------------------------------------------------------------- schema --

#[test]
fn schema_exists_for_every_action() {
    for action in ["check", "repair", "scrub", "status"] {
        let value = schema(action).expect("schema for a known action");
        assert!(matches!(value, JsonValue::Object(_)));
    }
    assert!(schema("nonexistent").is_none());
}

#[test]
fn dispatch_rejects_an_unknown_action() {
    let ctx = ctx_for("check", false, false);
    let known = invocation("check", vec!["/nonexistent.img".to_string()], Vec::new());
    let forged = Invocation {
        object: known.object.clone(),
        action: "teleport".to_string(),
        targets: known.targets.clone(),
        flags: Flags::none(),
        spec: known.spec,
    };
    let err = expect_err(dispatch(&ctx, &forged), "unknown action");
    assert_eq!(err.code, "ENG-E-0003");
    assert_eq!(err.exit_code(), 3);
}
