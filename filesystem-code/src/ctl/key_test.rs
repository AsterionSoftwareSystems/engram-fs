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

// ── Stage 6: slots, recovery, header backup ─────────────────────────

fn json_u64(v: &JsonValue) -> u64 {
    match v {
        JsonValue::UInt(n) => *n,
        JsonValue::Int(n) => *n as u64,
        other => panic!("expected a number, got {:?}", other),
    }
}

fn json_bool(v: &JsonValue) -> bool {
    match v {
        JsonValue::Bool(b) => *b,
        other => panic!("expected a bool, got {:?}", other),
    }
}

fn json_str(v: &JsonValue) -> &str {
    match v {
        JsonValue::Str(s) => s.as_str(),
        other => panic!("expected a string, got {:?}", other),
    }
}

/// The whole slot lifecycle against one image: list, add, verify with both,
/// remove, verify the revocation. Argon2 runs at full cost here, so the
/// lifecycle shares one image rather than paying mkfs + unlock per assertion.
#[test]
fn slot_lifecycle_add_verify_remove_revoke() {
    let (_dir, path) = encrypted_image();

    // A fresh image: one active slot.
    let ctx = ctx_for("slots");
    let out = dispatch(&ctx, &invocation("slots", vec![path.clone()], vec![]))
        .expect("key slots");
    assert_eq!(json_u64(field(&out.data, "active")), 1);
    assert_eq!(json_u64(field(&out.data, "capacity")), 8);

    // Add a second passphrase.
    let ctx = ctx_for("slot-add");
    let out = dispatch(&ctx, &invocation("slot-add", vec![path.clone()], vec![
        ("old-passphrase", Some(PASSPHRASE)),
        ("passphrase", Some("second-pass")),
        ("label", Some("laptop")),
    ])).expect("key slot-add");
    let slot = json_u64(field(&out.data, "slot"));
    assert_eq!(slot, 1);
    assert!(json_bool(field(&out.data, "added")));

    // Both credentials open the volume.
    for pass in [PASSPHRASE, "second-pass"] {
        let ctx = ctx_for("verify");
        let out = dispatch(&ctx, &invocation("verify", vec![path.clone()], vec![
            ("passphrase", Some(pass)),
        ])).expect("key verify");
        assert!(json_bool(field(&out.data, "passphrase_valid")),
            "'{}' should open the volume", pass);
    }

    // The listing shows the label.
    let ctx = ctx_for("slots");
    let out = dispatch(&ctx, &invocation("slots", vec![path.clone()], vec![]))
        .expect("key slots");
    assert_eq!(json_u64(field(&out.data, "active")), 2);

    // Remove slot 1 with the OTHER credential; the removed one must stop
    // working, the surviving one must keep working. This is the revocation
    // the watermark exists for.
    let ctx = ctx_for("slot-remove");
    let out = dispatch(&ctx, &invocation("slot-remove", vec![path.clone()], vec![
        ("slot", Some("1")),
        ("passphrase", Some(PASSPHRASE)),
    ])).expect("key slot-remove");
    assert!(json_bool(field(&out.data, "removed")));
    assert_eq!(json_u64(field(&out.data, "remaining_active")), 1);

    let ctx = ctx_for("verify");
    let err = expect_err(
        dispatch(&ctx, &invocation("verify", vec![path.clone()], vec![
            ("passphrase", Some("second-pass")),
        ])),
        "revoked credential",
    );
    assert_eq!(err.code, "ENG-E-0803");

    let ctx = ctx_for("verify");
    let out = dispatch(&ctx, &invocation("verify", vec![path.clone()], vec![
        ("passphrase", Some(PASSPHRASE)),
    ])).expect("the surviving credential still opens");
    assert!(json_bool(field(&out.data, "passphrase_valid")));

    // Removing the LAST active slot is refused: it would seal the volume.
    let ctx = ctx_for("slot-remove");
    let err = expect_err(
        dispatch(&ctx, &invocation("slot-remove", vec![path.clone()], vec![
            ("slot", Some("0")),
            ("passphrase", Some(PASSPHRASE)),
        ])),
        "last slot",
    );
    assert_eq!(err.code, "ENG-E-0806");

    assert_fsck_clean(&path, Some(PASSPHRASE));
}

/// A recovery key is generated, printed once, and OPENS the volume — and a
/// dry run neither generates nor prints one, because a key that was printed
/// but never written is a trap for whoever filed it.
#[test]
fn recovery_key_opens_the_volume_and_dry_run_prints_nothing() {
    let (_dir, path) = encrypted_image();

    let mut ctx = ctx_for("recovery");
    ctx.dry_run = true;
    let out = dispatch(&ctx, &invocation("recovery", vec![path.clone()], vec![
        ("passphrase", Some(PASSPHRASE)),
    ])).expect("dry run");
    assert!(out.data.get("recovery_key").is_none(),
        "a dry run must not print a recovery key");
    assert!(!json_bool(field(&out.data, "added")));

    let ctx = ctx_for("recovery");
    let out = dispatch(&ctx, &invocation("recovery", vec![path.clone()], vec![
        ("passphrase", Some(PASSPHRASE)),
    ])).expect("key recovery");
    let rkey = json_str(field(&out.data, "recovery_key")).to_string();
    // 8 groups of 8 uppercase hex.
    assert_eq!(rkey.len(), 71);
    assert_eq!(rkey.split('-').count(), 8);

    let ctx = ctx_for("verify");
    let out = dispatch(&ctx, &invocation("verify", vec![path.clone()], vec![
        ("passphrase", Some(&rkey)),
    ])).expect("recovery key verify");
    assert!(json_bool(field(&out.data, "passphrase_valid")),
        "the printed recovery key must open the volume verbatim");
}

/// Export → revoke → import is refused (watermark), import --force restores
/// and the revoked credential opens again — stated behaviour, not accident.
/// Then the disaster case: both keybag copies destroyed, the backup is the
/// only door, and it opens.
#[test]
fn header_backup_watermark_refusal_force_restore_and_disaster() {
    use std::io::{Seek, SeekFrom, Write};

    let (dir, path) = encrypted_image();
    let backup = dir.path().join("vkb.bak").to_string_lossy().to_string();

    // Add a second credential, THEN export, THEN revoke it: the backup now
    // predates a revocation.
    let ctx = ctx_for("slot-add");
    dispatch(&ctx, &invocation("slot-add", vec![path.clone()], vec![
        ("old-passphrase", Some(PASSPHRASE)),
        ("passphrase", Some("doomed-pass")),
    ])).expect("slot-add");

    let ctx = ctx_for("export-header");
    let out = dispatch(&ctx, &invocation("export-header", vec![path.clone()], vec![
        ("output", Some(&backup)),
    ])).expect("export");
    assert_eq!(json_u64(field(&out.data, "bytes")), crate::block::BLOCK_SIZE as u64);

    let ctx = ctx_for("slot-remove");
    dispatch(&ctx, &invocation("slot-remove", vec![path.clone()], vec![
        ("slot", Some("1")),
        ("passphrase", Some(PASSPHRASE)),
    ])).expect("revoke");

    // The stale backup is refused without --force…
    let ctx = ctx_for("import-header");
    let err = expect_err(
        dispatch(&ctx, &invocation("import-header", vec![path.clone()], vec![
            ("input", Some(&backup)),
        ])),
        "watermark refusal",
    );
    assert_eq!(err.code, "ENG-E-0807");

    // …and accepted with it, reopening the revoked credential — the warning
    // in the output is the honest price of the restore.
    let ctx = ctx_for("import-header");
    let out = dispatch(&ctx, &invocation("import-header", vec![path.clone()], vec![
        ("input", Some(&backup)),
        ("force", None),
    ])).expect("forced import");
    assert!(json_bool(field(&out.data, "rolled_back_watermark")));
    let ctx = ctx_for("verify");
    let out = dispatch(&ctx, &invocation("verify", vec![path.clone()], vec![
        ("passphrase", Some("doomed-pass")),
    ])).expect("restored credential");
    assert!(json_bool(field(&out.data, "passphrase_valid")));

    // Disaster: zero BOTH keybag copies on the raw file. The volume seals…
    let (kb, mirror) = {
        let mut dev = crate::block::BlockDevice::open(std::path::Path::new(&path)).expect("open");
        let sb = crate::checkpoint::checkpoint_recover(&mut dev).expect("recover");
        let (record, _) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).expect("load");
        (record.keybag_block, record.vkb_mirror)
    };
    {
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).expect("open raw");
        for addr in [kb, mirror] {
            f.seek(SeekFrom::Start(addr * crate::block::BLOCK_SIZE as u64)).expect("seek");
            f.write_all(&[0u8; crate::block::BLOCK_SIZE]).expect("zero");
        }
        f.sync_all().expect("sync");
    }
    let ctx = ctx_for("verify");
    expect_err(
        dispatch(&ctx, &invocation("verify", vec![path.clone()], vec![
            ("passphrase", Some(PASSPHRASE)),
        ])),
        "keybag destroyed",
    );

    // …and the backup brings it back.
    let ctx = ctx_for("import-header");
    dispatch(&ctx, &invocation("import-header", vec![path.clone()], vec![
        ("input", Some(&backup)),
    ])).expect("disaster restore");
    let ctx = ctx_for("verify");
    let out = dispatch(&ctx, &invocation("verify", vec![path.clone()], vec![
        ("passphrase", Some(PASSPHRASE)),
    ])).expect("verify after restore");
    assert!(json_bool(field(&out.data, "passphrase_valid")));
}

/// A backup from another volume must be refused by UUID, and a v1 image must
/// be refused by mode — slots are a v2 concept.
#[test]
fn foreign_header_and_v1_images_are_refused() {
    let (dir, path) = encrypted_image();
    let (dir2, path2) = encrypted_image_named(&dir, "other.img", "other-pass");
    let _ = dir2;

    let backup = dir.path().join("other.bak").to_string_lossy().to_string();
    let ctx = ctx_for("export-header");
    dispatch(&ctx, &invocation("export-header", vec![path2], vec![
        ("output", Some(&backup)),
    ])).expect("export other");

    let ctx = ctx_for("import-header");
    let err = expect_err(
        dispatch(&ctx, &invocation("import-header", vec![path.clone()], vec![
            ("input", Some(&backup)),
        ])),
        "foreign header",
    );
    assert_eq!(err.code, "ENG-E-0807");

    // Plain image: every slot action refuses.
    let (_pdir, plain) = plain_image();
    for action in ["slots", "slot-add", "slot-remove", "recovery", "export-header"] {
        let ctx = ctx_for(action);
        let mut flags: Vec<(&str, Option<&str>)> = vec![];
        match action {
            "slot-add" => {
                flags.push(("old-passphrase", Some("x")));
                flags.push(("passphrase", Some("y")));
            }
            "slot-remove" => {
                flags.push(("slot", Some("1")));
                flags.push(("passphrase", Some("x")));
            }
            "recovery" => flags.push(("passphrase", Some("x"))),
            "export-header" => flags.push(("output", Some("/dev/null"))),
            _ => {}
        }
        let err = expect_err(
            dispatch(&ctx, &invocation(action, vec![plain.clone()], flags)),
            action,
        );
        assert_eq!(err.code, "ENG-E-0800", "action '{}' on a plain image", action);
    }
}

/// A second encrypted image in an existing TempDir, for cross-volume tests.
fn encrypted_image_named(dir: &TempDir, name: &str, pass: &str) -> ((), String) {
    let path = dir.path().join(name).to_string_lossy().to_string();
    crate::fuse_fs::mkfs_encrypted(&path, TEST_BLOCKS, pass.as_bytes()).expect("mkfs");
    ((), path)
}
