//! Tests for `ctl::bundle` — the `diag` object (§11.1).
//!
//! `diag collect` and `diag bundle` compose the other object modules, so these
//! tests assert the composition itself: the section plan, the file set, the
//! failure accounting and the refusal rules. They stay inside a `TempDir`
//! (§11.3) and never depend on which sections a given build can satisfy.

use super::*;
use crate::ctl::args::Flags;
use tempfile::TempDir;

/// Blocks for a test image: the documented minimum (16 MiB).
const TEST_BLOCKS: u64 = 4096;

/// `Result::expect_err` needs `T: Debug`; `CmdOutput` has none.
fn expect_err<T>(result: Result<T, CtlError>, what: &str) -> CtlError {
    match result {
        Ok(_) => panic!("expected an error: {}", what),
        Err(e) => e,
    }
}

fn image_fixture() -> (TempDir, String) {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("diag.img").to_string_lossy().to_string();
    crate::fuse_fs::mkfs(&path, TEST_BLOCKS).expect("mkfs");
    (dir, path)
}

fn ctx_for(action: &str) -> Ctx {
    Ctx::new(&format!("diag {}", action), Format::Json)
}

fn invocation(action: &str, targets: Vec<String>, flags: Vec<(&str, Option<&str>)>) -> Invocation {
    let entries = flags
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.map(|v| v.to_string())))
        .collect();
    Invocation::new("diag", action, targets, Flags::from_pairs(entries))
        .expect("the command exists in COMMANDS")
}

fn field<'a>(data: &'a JsonValue, key: &str) -> &'a JsonValue {
    data.get(key)
        .unwrap_or_else(|| panic!("data.{} is missing", key))
}

// ----------------------------------------------------------- version --

#[test]
fn version_reports_every_documented_field() {
    let ctx = ctx_for("version");
    let output = dispatch(&ctx, &invocation("version", vec![], vec![])).expect("diag version");
    assert_eq!(output.status, Status::Ok);
    for key in [
        "spec_version",
        "envelope_version",
        "crate_version",
        "superblock_version",
        "sub_version",
        "stream_format_version",
    ] {
        assert!(output.data.get(key).is_some(), "missing {}", key);
    }
    assert_eq!(
        field(&output.data, "superblock_version"),
        &JsonValue::u(crate::superblock::SUPERBLOCK_VERSION as u64)
    );
    assert_eq!(
        field(&output.data, "spec_version"),
        &JsonValue::s(SPEC_VERSION)
    );
}

#[test]
fn the_sub_version_is_the_letter_form() {
    // Derived from the format constant, not pinned to a letter: the assertion
    // is the ENCODING (version + letter), not which version this build writes.
    let expected_letter =
        (b'a' + crate::superblock::CURRENT_SUB_VERSION - 1) as char;
    assert_eq!(
        sub_version_display(),
        format!("{}{}", crate::superblock::SUPERBLOCK_VERSION, expected_letter)
    );
}

// ------------------------------------------------------------- codes --

#[test]
fn codes_lists_the_whole_registry() {
    let ctx = ctx_for("codes");
    let output = dispatch(&ctx, &invocation("codes", vec![], vec![])).expect("diag codes");
    assert_eq!(
        field(&output.data, "code_count"),
        &JsonValue::u(REGISTRY.len() as u64)
    );
    let rows = match field(&output.data, "codes") {
        JsonValue::Array(items) => items.clone(),
        other => panic!("codes is not an array: {:?}", other),
    };
    assert_eq!(rows.len(), REGISTRY.len());
    let text = output.table.render(false);
    assert!(text.contains("ENG-E-0001"), "{}", text);
    for line in text.lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace: {:?}", line);
    }
}

#[test]
fn codes_with_a_known_code_prints_one_entry() {
    let ctx = ctx_for("codes");
    let output = dispatch(
        &ctx,
        &invocation("codes", vec![], vec![("code", Some("ENG-E-0902"))]),
    )
    .expect("diag codes --code");
    assert_eq!(field(&output.data, "code_count"), &JsonValue::u(1));
    let rows = match field(&output.data, "codes") {
        JsonValue::Array(items) => items.clone(),
        other => panic!("codes is not an array: {:?}", other),
    };
    let first = rows.first().expect("one entry");
    assert_eq!(field(first, "code"), &JsonValue::s("ENG-E-0902"));
    assert_eq!(field(first, "severity"), &JsonValue::s("error"));
}

#[test]
fn codes_with_an_unknown_code_is_0009() {
    let ctx = ctx_for("codes");
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation("codes", vec![], vec![("code", Some("ENG-E-9999"))]),
        ),
        "unknown code",
    );
    assert_eq!(err.code, "ENG-E-0009");
}

// ----------------------------------------------------------- collect --

#[test]
fn collect_emits_one_key_per_section() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("collect");
    let output =
        dispatch(&ctx, &invocation("collect", vec![path.clone()], vec![])).expect("diag collect");
    assert_eq!(field(&output.data, "image"), &JsonValue::s(path.clone()));
    let expected = section_plan(false);
    assert_eq!(
        field(&output.data, "section_count"),
        &JsonValue::u(expected.len() as u64)
    );
    for section in &expected {
        assert!(
            output.data.get(section.key).is_some(),
            "missing section key {}",
            section.key
        );
    }
    assert!(output.data.get("sections_failed").is_some());
    // Reading is idempotent: no lock and no sidecar is left behind (§7.1).
    assert!(!std::path::Path::new(&format!("{}.lock", path)).exists());
}

#[test]
fn collect_with_scrub_adds_the_scrub_section() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("collect");
    let output = dispatch(
        &ctx,
        &invocation("collect", vec![path], vec![("include-scrub", None)]),
    )
    .expect("diag collect --include-scrub");
    assert_eq!(field(&output.data, "include_scrub"), &JsonValue::b(true));
    assert!(output.data.get("health_scrub").is_some());
    assert_eq!(
        field(&output.data, "section_count"),
        &JsonValue::u(section_plan(true).len() as u64)
    );
}

#[test]
fn a_failed_section_is_reported_in_place_and_in_the_summary() {
    // A path that is not an image fails every section without stopping the
    // collection — that is the point of a support bundle.
    let dir = TempDir::new().expect("temp dir");
    let missing = dir.path().join("absent.img").to_string_lossy().to_string();
    let ctx = ctx_for("collect");
    let output =
        dispatch(&ctx, &invocation("collect", vec![missing], vec![])).expect("diag collect");
    let failed = match field(&output.data, "sections_failed") {
        JsonValue::Array(items) => items.clone(),
        other => panic!("sections_failed is not an array: {:?}", other),
    };
    assert!(!failed.is_empty(), "expected failed sections");
    let first_key = section_plan(false)
        .first()
        .map(|s| s.key)
        .expect("a section plan");
    let section = field(&output.data, first_key);
    assert_eq!(section.get("failed"), Some(&JsonValue::b(true)));
    assert!(section.get("code").is_some());
    // The failure is surfaced as ENG-W-1001 (§8).
    let diagnostics = ctx.take_diagnostics();
    assert!(
        diagnostics.iter().any(|d| d.code == "ENG-W-1001"),
        "missing ENG-W-1001"
    );
}

// ------------------------------------------------------------ bundle --

#[test]
fn bundle_writes_one_file_per_section_plus_manifest_and_report() {
    let (dir, path) = image_fixture();
    let output_dir = dir.path().join("bundle");
    let output_arg = output_dir.to_string_lossy().to_string();
    let ctx = ctx_for("bundle");
    let output = dispatch(
        &ctx,
        &invocation("bundle", vec![path], vec![("output", Some(&output_arg))]),
    )
    .expect("diag bundle");
    assert_eq!(
        field(&output.data, "output"),
        &JsonValue::s(output_arg.clone())
    );
    assert_eq!(field(&output.data, "dry_run"), &JsonValue::b(false));

    for section in section_plan(false) {
        let file = output_dir.join(format!("{}.json", section.key));
        assert!(file.exists(), "missing {}", file.display());
        let contents = std::fs::read_to_string(&file).expect("read section file");
        assert!(
            contents.ends_with('\n'),
            "no trailing newline in {}",
            file.display()
        );
        assert!(contents.contains("\"engramctl\": \"1\""), "{}", contents);
    }
    let manifest = output_dir.join("manifest.json");
    assert!(manifest.exists());
    let manifest_text = std::fs::read_to_string(&manifest).expect("read manifest");
    assert!(manifest_text.contains("\"sections\""), "{}", manifest_text);
    let report = output_dir.join("report.txt");
    assert!(report.exists());
    let report_text = std::fs::read_to_string(&report).expect("read report");
    assert!(
        report_text.contains("ENGRAM diagnostic bundle"),
        "{}",
        report_text
    );
}

#[test]
fn bundle_dry_run_writes_nothing() {
    let (dir, path) = image_fixture();
    let output_dir = dir.path().join("planned");
    let output_arg = output_dir.to_string_lossy().to_string();
    let mut ctx = ctx_for("bundle");
    ctx.dry_run = true;
    let output = dispatch(
        &ctx,
        &invocation("bundle", vec![path], vec![("output", Some(&output_arg))]),
    )
    .expect("diag bundle --dry-run");
    assert_eq!(field(&output.data, "dry_run"), &JsonValue::b(true));
    assert!(output.data.get("files").is_some());
    assert!(
        !output_dir.exists(),
        "the directory was created by a dry run"
    );
}

#[test]
fn bundle_refuses_a_non_empty_directory_without_yes() {
    let (dir, path) = image_fixture();
    let output_dir = dir.path().join("used");
    std::fs::create_dir(&output_dir).expect("create dir");
    std::fs::write(output_dir.join("old.txt"), "stale\n").expect("write file");
    let output_arg = output_dir.to_string_lossy().to_string();
    let ctx = ctx_for("bundle");
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation(
                "bundle",
                vec![path.clone()],
                vec![("output", Some(&output_arg))],
            ),
        ),
        "non-empty output directory",
    );
    assert_eq!(err.code, "ENG-E-1001");
    // Refused for safety ⇒ usage (3), not failure (§6.3).
    assert_eq!(err.exit_code(), 3);

    // With --yes it proceeds.
    let mut yes_ctx = ctx_for("bundle");
    yes_ctx.yes = true;
    dispatch(
        &yes_ctx,
        &invocation("bundle", vec![path], vec![("output", Some(&output_arg))]),
    )
    .expect("diag bundle --yes");
    assert!(output_dir.join("manifest.json").exists());
}

#[test]
fn bundle_refuses_a_path_that_is_not_a_directory() {
    let (dir, path) = image_fixture();
    let file = dir.path().join("not-a-dir");
    std::fs::write(&file, "x").expect("write file");
    let output_arg = file.to_string_lossy().to_string();
    let ctx = ctx_for("bundle");
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation("bundle", vec![path], vec![("output", Some(&output_arg))]),
        ),
        "output path is a file",
    );
    assert_eq!(err.code, "ENG-E-1000");
}

#[test]
fn bundle_without_output_is_a_usage_error() {
    let (_dir, path) = image_fixture();
    let ctx = ctx_for("bundle");
    let err = expect_err(
        dispatch(&ctx, &invocation("bundle", vec![path], vec![])),
        "missing --output",
    );
    assert_eq!(err.code, "ENG-E-0005");
    assert_eq!(err.exit_code(), 3);
}

// ------------------------------------------------------------ schema --

#[test]
fn every_action_has_a_schema_and_an_unknown_one_has_none() {
    for action in ["bundle", "codes", "collect", "version"] {
        assert!(schema(action).is_some(), "missing schema for {}", action);
    }
    assert!(schema("nonsense").is_none());
}

#[test]
fn dispatch_rejects_an_unknown_action_as_usage() {
    let ctx = ctx_for("version");
    let inv = Invocation::new("diag", "version", vec![], Flags::none()).expect("spec exists");
    let forged = Invocation {
        object: inv.object.clone(),
        action: "nonsense".to_string(),
        targets: Vec::new(),
        flags: Flags::none(),
        spec: inv.spec,
    };
    let err = expect_err(dispatch(&ctx, &forged), "unknown action");
    assert_eq!(err.code, "ENG-E-0003");
    assert_eq!(err.exit_code(), 3);
}
