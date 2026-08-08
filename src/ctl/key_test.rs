//! Tests for `ctl::key` (§11.1: one end-to-end test per action, documented
//! `data` keys present, `fsck` clean after every mutating action).
//!
//! Every test builds its image inside its own `TempDir`; no lock file and no
//! sidecar survives a test (§11.3).
//!
//! Argon2id is deliberately expensive, so the encrypted fixtures are shared
//! within a test rather than spread over one image per assertion: each
//! `mkfs_encrypted` and each unlock costs a full key derivation.

use super::*;
use crate::ctl::args::{Flags, Format};
use crate::fsck;
use tempfile::TempDir;

/// Blocks for a test image: the documented minimum (16 MiB).
const TEST_BLOCKS: u64 = 4096;
const PASSPHRASE: &str = "correct horse battery staple";

/// `Result::expect_err` needs `T: Debug`; `CmdOutput` has none.
fn expect_err<T>(result: Result<T, CtlError>, what: &str) -> CtlError {
    match result {
        Ok(_) => panic!("expected an error: {}", what),
        Err(e) => e,
    }
}

/// A plain, unencrypted image.
fn plain_image() -> (TempDir, String) {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("plain.img").to_string_lossy().to_string();
    crate::fuse_fs::mkfs(&path, TEST_BLOCKS).expect("mkfs");
    (dir, path)
}

/// A volume-wide encrypted image.
fn encrypted_image() -> (TempDir, String) {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("crypt.img").to_string_lossy().to_string();
    crate::fuse_fs::mkfs_encrypted(&path, TEST_BLOCKS, PASSPHRASE.as_bytes()).expect("mkfs");
    (dir, path)
}

/// A passphrase file inside the same `TempDir`.
fn passphrase_file(dir: &TempDir, name: &str, value: &str) -> String {
    let path = dir.path().join(name);
    std::fs::write(&path, format!("{}\n", value)).expect("write passphrase file");
    path.to_string_lossy().to_string()
}

fn ctx_for(action: &str) -> Ctx {
    Ctx::new(&format!("key {}", action), Format::Json)
}

fn invocation(action: &str, targets: Vec<String>, flags: Vec<(&str, Option<&str>)>) -> Invocation {
    let entries = flags
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.map(|v| v.to_string())))
        .collect();
    Invocation::new("key", action, targets, Flags::from_pairs(entries))
        .expect("the command exists in COMMANDS")
}

/// The image is structurally clean. An encrypted image must be unlocked first
/// — its metadata is ciphertext until the VEK is installed in the device.
fn assert_fsck_clean(path: &str, passphrase: Option<&str>) {
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(path)).expect("open");
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).expect("recover");
    if let Some(pass) = passphrase {
        let (record, _omap) =
            crate::fuse_fs::load_volume(&dev, &sb, "root", false).expect("load volume");
        crate::fuse_fs::unlock_volume(&dev, &record, pass.as_bytes()).expect("unlock volume");
    }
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
    let report = fsck::fsck(&mut dev, &alloc, &sb);
    assert!(
        report.count(fsck::Severity::Error) == 0 && report.count(fsck::Severity::Critical) == 0,
        "fsck reported errors: {}",
        report.summary()
    );
}

fn field<'a>(data: &'a JsonValue, key: &str) -> &'a JsonValue {
    data.get(key)
        .unwrap_or_else(|| panic!("data.{} is missing", key))
}

/// The `volumes` array of a `key status` result.
fn volumes(data: &JsonValue) -> Vec<JsonValue> {
    match field(data, "volumes") {
        JsonValue::Array(items) => items.clone(),
        other => panic!("volumes is not an array: {:?}", other),
    }
}

// ------------------------------------------------------------ status --

#[test]
fn status_reports_an_unencrypted_volume_as_none() {
    let (_dir, path) = plain_image();
    let ctx = ctx_for("status");
    let output =
        dispatch(&ctx, &invocation("status", vec![path.clone()], vec![])).expect("key status");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(field(&output.data, "image"), &JsonValue::s(path));
    assert_eq!(
        field(&output.data, "encrypted_volume_count"),
        &JsonValue::u(0)
    );
    let rows = volumes(&output.data);
    assert_eq!(rows.len(), 1);
    let first = rows.first().expect("one volume");
    assert_eq!(field(first, "encryption_mode"), &JsonValue::s("none"));
    assert_eq!(field(first, "encrypted"), &JsonValue::b(false));
    assert_eq!(field(first, "keybag_readable"), &JsonValue::b(false));

    // Text rendering is a column table and carries no trailing whitespace.
    let text = output.table.render(false);
    assert!(text.contains("ENCRYPTION_MODE"), "{}", text);
    for line in text.lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace: {:?}", line);
    }
}

#[test]
fn status_reports_kdf_parameters_but_no_key_material() {
    let (_dir, path) = encrypted_image();
    let ctx = ctx_for("status");
    let output = dispatch(&ctx, &invocation("status", vec![path], vec![])).expect("key status");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(
        field(&output.data, "encrypted_volume_count"),
        &JsonValue::u(1)
    );
    let rows = volumes(&output.data);
    let first = rows.first().expect("one volume");
    assert_eq!(field(first, "encryption_mode"), &JsonValue::s("volume"));
    assert_eq!(field(first, "keybag_readable"), &JsonValue::b(true));
    // mkfs --encrypt is on the v2 per-volume key hierarchy: version 2, and
    // the KDF parameters come from the first active slot of the VKB.
    assert_eq!(field(first, "keybag_version"), &JsonValue::u(2));
    assert!(matches!(field(first, "argon2_time"), JsonValue::UInt(n) if *n > 0));
    assert!(matches!(field(first, "argon2_memory_kib"), JsonValue::UInt(n) if *n > 0));
    // The rendered document must not carry salt, hash or wrapped key.
    let rendered = crate::ctl::json::to_string(&output.data, true);
    for forbidden in ["salt", "verify_hash", "encrypted_vek", "\"vek\""] {
        assert!(
            !rendered.contains(forbidden),
            "'{}' leaked into data: {}",
            forbidden,
            rendered
        );
    }
}

// ------------------------------------------------------------ verify --

#[test]
fn verify_accepts_the_right_passphrase_and_rejects_a_wrong_one() {
    let (dir, path) = encrypted_image();
    let good = passphrase_file(&dir, "good", PASSPHRASE);
    let bad = passphrase_file(&dir, "bad", "not the passphrase");
    let ctx = ctx_for("verify");

    let output = dispatch(
        &ctx,
        &invocation(
            "verify",
            vec![path.clone()],
            vec![("passphrase-file", Some(&good))],
        ),
    )
    .expect("key verify");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(field(&output.data, "passphrase_valid"), &JsonValue::b(true));
    assert_eq!(field(&output.data, "volume"), &JsonValue::s("root"));
    assert_eq!(
        field(&output.data, "encryption_mode"),
        &JsonValue::s("volume")
    );

    let err = expect_err(
        dispatch(
            &ctx,
            &invocation("verify", vec![path], vec![("passphrase-file", Some(&bad))]),
        ),
        "wrong passphrase",
    );
    assert_eq!(err.code, "ENG-E-0803");
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn verify_refuses_an_unencrypted_volume_with_0800() {
    let (_dir, path) = plain_image();
    let ctx = ctx_for("verify");
    let err = expect_err(
        dispatch(&ctx, &invocation("verify", vec![path], vec![])),
        "unencrypted volume",
    );
    assert_eq!(err.code, "ENG-E-0800");
}

// ------------------------------------------------------------- rekey --

/// The whole `key rekey` contract on one image: a wrong old passphrase is
/// refused, a dry run changes nothing, and the real run swaps the passphrase
/// while leaving the filesystem clean.
#[test]
fn rekey_refuses_wrong_input_plans_and_then_replaces_the_passphrase() {
    let (dir, path) = encrypted_image();
    let old_file = passphrase_file(&dir, "old", PASSPHRASE);
    let new_file = passphrase_file(&dir, "new", "a completely different phrase");
    let wrong_file = passphrase_file(&dir, "wrong", "definitely not it");
    let lock = format!("{}.lock", path);

    // A wrong old passphrase is ENG-E-0803 and writes nothing.
    let mut ctx = ctx_for("rekey");
    ctx.yes = true;
    let err = expect_err(
        dispatch(
            &ctx,
            &invocation(
                "rekey",
                vec![path.clone()],
                vec![
                    ("old-passphrase-file", Some(&wrong_file)),
                    ("passphrase-file", Some(&new_file)),
                ],
            ),
        ),
        "wrong old passphrase",
    );
    assert_eq!(err.code, "ENG-E-0803");
    assert!(!std::path::Path::new(&lock).exists(), "lock file survived");

    // A dry run validates the plan without touching the keybag.
    let mut dry_ctx = ctx_for("rekey");
    dry_ctx.dry_run = true;
    let planned = dispatch(
        &dry_ctx,
        &invocation(
            "rekey",
            vec![path.clone()],
            vec![
                ("old-passphrase-file", Some(&old_file)),
                ("passphrase-file", Some(&new_file)),
            ],
        ),
    )
    .expect("key rekey --dry-run");
    assert_eq!(planned.status, Status::Ok);
    assert_eq!(field(&planned.data, "dry_run"), &JsonValue::b(true));
    assert_eq!(field(&planned.data, "rekeyed"), &JsonValue::b(false));
    assert!(planned.data.get("planned").is_some());
    assert!(!std::path::Path::new(&lock).exists(), "lock file survived");

    // The real run swaps the passphrase and commits.
    let output = dispatch(
        &ctx,
        &invocation(
            "rekey",
            vec![path.clone()],
            vec![
                ("old-passphrase-file", Some(&old_file)),
                ("passphrase-file", Some(&new_file)),
            ],
        ),
    )
    .expect("key rekey");
    assert_eq!(output.status, Status::Ok);
    assert_eq!(field(&output.data, "rekeyed"), &JsonValue::b(true));
    assert_eq!(field(&output.data, "dry_run"), &JsonValue::b(false));
    assert!(output.data.get("note").is_some());
    assert!(!std::path::Path::new(&lock).exists(), "lock file survived");

    // The old passphrase no longer unlocks; the image stays consistent under
    // the new one (which also proves the VEK is unchanged).
    let verify_ctx = ctx_for("verify");
    let rejected = expect_err(
        dispatch(
            &verify_ctx,
            &invocation(
                "verify",
                vec![path.clone()],
                vec![("passphrase-file", Some(&old_file))],
            ),
        ),
        "old passphrase after rekey",
    );
    assert_eq!(rejected.code, "ENG-E-0803");
    assert_fsck_clean(&path, Some("a completely different phrase"));
}

#[test]
fn rekey_refuses_an_unencrypted_volume_with_0800() {
    let (_dir, path) = plain_image();
    let mut ctx = ctx_for("rekey");
    ctx.yes = true;
    let err = expect_err(
        dispatch(&ctx, &invocation("rekey", vec![path.clone()], vec![])),
        "unencrypted volume",
    );
    assert_eq!(err.code, "ENG-E-0800");
    assert_fsck_clean(&path, None);
}

// ------------------------------------------------------------ schema --

#[test]
fn every_action_has_a_schema_and_an_unknown_one_has_none() {
    for action in ["status", "verify", "rekey"] {
        assert!(schema(action).is_some(), "missing schema for {}", action);
    }
    assert!(schema("nonsense").is_none());
}

#[test]
fn dispatch_rejects_an_unknown_action_as_usage() {
    let ctx = ctx_for("status");
    // `Invocation::new` validates against COMMANDS, so the unknown-action arm
    // is reached through a hand-built invocation that borrows a real spec.
    let inv = Invocation::new("key", "status", vec!["x".to_string()], Flags::none())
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
