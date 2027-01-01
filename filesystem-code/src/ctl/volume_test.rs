//! Tests for `ctl::volume` (§11.1): one end-to-end exercise per action against
//! an image built with `fuse_fs::mkfs` inside a `TempDir`, asserting the
//! status, the documented `data` keys, and that `fsck` stays clean after every
//! mutating action.
//!
//! Every test stays inside its own `TempDir`; the lock sidecar is released
//! before a test ends (§11.3).

use super::*;
use crate::ctl::args::{Flags, Format};
use crate::ctl::diag::{ErrClass, Status};

use tempfile::TempDir;

/// Blocks for a test image: the documented minimum (16 MiB).
const TEST_BLOCKS: u64 = 4096;

/// A formatted multi-volume image inside a fresh `TempDir`.
fn fixture() -> (TempDir, String) {
    let dir = match TempDir::new() {
        Ok(dir) => dir,
        Err(e) => panic!("temp dir: {}", e),
    };
    let path = dir.path().join("volume.img").to_string_lossy().to_string();
    if let Err(e) = crate::fuse_fs::mkfs(&path, TEST_BLOCKS) {
        panic!("mkfs: {}", e);
    }
    (dir, path)
}

/// A context for one command, in text mode with colour off.
fn mkctx(command: &str) -> Ctx {
    Ctx::new(command, Format::Text)
}

/// Build and run one invocation of this object.
fn run(
    ctx: &Ctx,
    action: &str,
    targets: &[&str],
    flags: &[(&str, Option<&str>)],
) -> Result<CmdOutput, CtlError> {
    let entries: Vec<(String, Option<String>)> = flags
        .iter()
        .map(|(name, value)| (name.to_string(), value.map(|v| v.to_string())))
        .collect();
    let targets: Vec<String> = targets.iter().map(|t| t.to_string()).collect();
    let inv = match Invocation::new("volume", action, targets, Flags::from_pairs(entries)) {
        Some(inv) => inv,
        None => panic!("'volume {}' is not in COMMANDS", action),
    };
    dispatch(ctx, &inv)
}

/// The value of a top-level `data` key, or a panic naming the missing key.
fn key<'a>(data: &'a JsonValue, name: &str) -> &'a JsonValue {
    match data.get(name) {
        Some(value) => value,
        None => panic!("data is missing the key '{}'", name),
    }
}

/// Assert that every listed key is present in `data`.
fn has_keys(data: &JsonValue, names: &[&str]) {
    for name in names {
        let _ = key(data, name);
    }
}

/// The error of a `Result`, or a panic — `CmdOutput` has no `Debug`.
fn err_of(result: Result<CmdOutput, CtlError>, what: &str) -> CtlError {
    match result {
        Ok(_) => panic!("expected an error: {}", what),
        Err(e) => e,
    }
}

/// The output of a `Result`, or a panic naming the failing command.
fn ok_of(result: Result<CmdOutput, CtlError>, what: &str) -> CmdOutput {
    match result {
        Ok(output) => output,
        Err(e) => panic!("{} failed: {} {}", what, e.code, e.message),
    }
}

/// The volume count reported by `volume list`.
fn volume_count(path: &str) -> u64 {
    let ctx = mkctx("volume list");
    let output = ok_of(run(&ctx, "list", &[path], &[]), "volume list");
    match key(&output.data, "volume_count") {
        JsonValue::UInt(n) => *n,
        other => panic!("volume_count is not an integer: {:?}", other),
    }
}

/// Run a full offline `fsck` and assert it found no errors (§11.1c).
fn assert_fsck_clean(path: &str) {
    let mut dev = match crate::block::BlockDevice::open(std::path::Path::new(path)) {
        Ok(dev) => dev,
        Err(e) => panic!("open image: {}", e),
    };
    let sb = match crate::checkpoint::checkpoint_recover(&mut dev) {
        Ok(sb) => sb,
        Err(e) => panic!("recover checkpoint: {}", e),
    };
    let mut alloc = match crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start,
        sb.refcount_tree_root,
        sb.block_count,
        sb.cib_start,
    ) {
        Ok(alloc) => alloc,
        Err(e) => panic!("load allocator: {}", e),
    };
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        if let Err(e) = alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count) {
            panic!("load CAB: {}", e);
        }
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    let report = crate::fsck::fsck(&mut dev, &alloc, &sb);
    let errors = report.count(crate::fsck::Severity::Error)
        + report.count(crate::fsck::Severity::Critical);
    assert_eq!(errors, 0, "fsck reported: {}", report.summary());
}

// ------------------------------------------------------------------ schema --

#[test]
fn schema_covers_every_action() {
    for action in ["list", "show", "create", "delete", "rename", "set"] {
        assert!(schema(action).is_some(), "no schema for 'volume {}'", action);
    }
}

#[test]
fn schema_rejects_an_unknown_action() {
    assert!(schema("teleport").is_none());
    assert!(schema("").is_none());
}

// -------------------------------------------------------------------- list --

#[test]
fn list_reports_the_root_volume_of_a_fresh_image() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume list");
    let output = ok_of(run(&ctx, "list", &[&path], &[]), "volume list");
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "consistency",
            "legacy_single_volume",
            "volume_count",
            "volumes",
        ],
    );
    assert_eq!(key(&output.data, "volume_count"), &JsonValue::u(1));
    assert_eq!(key(&output.data, "consistency"), &JsonValue::s("stable"));
    let rendered = output.table.render(false);
    assert!(rendered.starts_with("1 volume\n"), "{}", rendered);
    assert!(rendered.contains("root"), "{}", rendered);
}

#[test]
fn list_emits_the_documented_record_shape() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume list");
    let output = ok_of(run(&ctx, "list", &[&path], &[]), "volume list");
    let volumes = match key(&output.data, "volumes") {
        JsonValue::Array(items) => items.clone(),
        other => panic!("volumes is not an array: {:?}", other),
    };
    let first = match volumes.first() {
        Some(value) => value.clone(),
        None => panic!("no volumes in a fresh image"),
    };
    has_keys(
        &first,
        &[
            "volume_id",
            "name",
            "used_blocks",
            "used_bytes",
            "used_human",
            "quota_blocks",
            "reserve_blocks",
            "encryption_mode",
            "encrypted",
            "keybag_block",
            "omap_root",
            "inode_tree_root",
            "next_inode_id",
            "created_at",
            "created_at_ns",
            "modified_at",
            "modified_at_ns",
        ],
    );
    assert_eq!(key(&first, "encryption_mode"), &JsonValue::s("none"));
    assert_eq!(key(&first, "encrypted"), &JsonValue::b(false));
}

// -------------------------------------------------------------------- show --

#[test]
fn show_reports_one_volume() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume show");
    let output = ok_of(run(&ctx, "show", &[&path, "root"], &[]), "volume show");
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "consistency",
            "volume_id",
            "name",
            "used_blocks",
            "quota_blocks",
            "reserve_blocks",
            "free_in_quota_blocks",
            "quota_used_pct",
            "next_oid",
        ],
    );
    assert_eq!(key(&output.data, "name"), &JsonValue::s("root"));
}

#[test]
fn show_reports_an_unknown_volume_as_eng_e_0200() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume show");
    let err = err_of(run(&ctx, "show", &[&path, "absent"], &[]), "unknown volume");
    assert_eq!(err.code, "ENG-E-0200");
    assert_eq!(err.exit_code(), 2);
}

// ------------------------------------------------------------------ create --

#[test]
fn create_adds_a_volume_and_leaves_fsck_clean() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume create");
    let output = ok_of(
        run(
            &ctx,
            "create",
            &[&path, "archive"],
            &[("quota", Some("1024")), ("reserve", Some("64"))],
        ),
        "volume create",
    );
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "dry_run",
            "volume_id",
            "name",
            "quota_blocks",
            "reserve_blocks",
            "volume_count",
        ],
    );
    assert_eq!(key(&output.data, "quota_blocks"), &JsonValue::u(1024));
    assert_eq!(key(&output.data, "volume_count"), &JsonValue::u(2));
    assert_eq!(
        image::lock_state(&path),
        image::LockState::Unlocked,
        "the lock sidecar outlived the command"
    );
    assert_fsck_clean(&path);
}

#[test]
fn create_accepts_a_size_suffix_for_the_quota() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume create");
    let output = ok_of(
        run(&ctx, "create", &[&path, "sized"], &[("quota", Some("1MiB"))]),
        "volume create",
    );
    // 1 MiB / 4096 = 256 blocks (§2.3).
    assert_eq!(key(&output.data, "quota_blocks"), &JsonValue::u(256));
}

#[test]
fn create_refuses_a_duplicate_name() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume create");
    let err = err_of(run(&ctx, "create", &[&path, "root"], &[]), "duplicate name");
    assert_eq!(err.code, "ENG-E-0201");
}

#[test]
fn create_rejects_a_name_carrying_the_volume_path_separator() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume create");
    let err = err_of(run(&ctx, "create", &[&path, "a:b"], &[]), "bad name");
    assert_eq!(err.code, "ENG-E-0004");
    assert_eq!(err.class, ErrClass::Usage);
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn create_under_dry_run_writes_nothing() {
    let (_dir, path) = fixture();
    let mut ctx = mkctx("volume create");
    ctx.dry_run = true;
    let output = ok_of(
        run(&ctx, "create", &[&path, "planned"], &[]),
        "volume create --dry-run",
    );
    assert_eq!(output.status, Status::Ok);
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(true));
    let _ = key(&output.data, "planned");
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);
    assert_eq!(volume_count(&path), 1);
}

// ------------------------------------------------------------------ delete --

#[test]
fn delete_refuses_without_yes() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume delete");
    let err = err_of(run(&ctx, "delete", &[&path, "root"], &[]), "missing --yes");
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.class, ErrClass::Usage);
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn delete_refuses_the_last_volume() {
    let (_dir, path) = fixture();
    let mut ctx = mkctx("volume delete");
    ctx.yes = true;
    let err = err_of(run(&ctx, "delete", &[&path, "root"], &[]), "last volume");
    assert_eq!(err.code, "ENG-E-0203");
}

#[test]
fn delete_removes_an_empty_volume_and_leaves_fsck_clean() {
    let (_dir, path) = fixture();
    let create = mkctx("volume create");
    let _ = ok_of(run(&create, "create", &[&path, "scratch"], &[]), "create");

    let mut ctx = mkctx("volume delete");
    ctx.yes = true;
    let output = ok_of(run(&ctx, "delete", &[&path, "scratch"], &[]), "volume delete");
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &["image", "dry_run", "name", "volume_id", "volume_count"],
    );
    assert_eq!(key(&output.data, "volume_count"), &JsonValue::u(1));
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);
    assert_fsck_clean(&path);
}

#[test]
fn delete_under_dry_run_keeps_the_volume() {
    let (_dir, path) = fixture();
    let create = mkctx("volume create");
    let _ = ok_of(run(&create, "create", &[&path, "keepme"], &[]), "create");

    let mut ctx = mkctx("volume delete");
    ctx.dry_run = true;
    let output = ok_of(
        run(&ctx, "delete", &[&path, "keepme"], &[]),
        "volume delete --dry-run",
    );
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(true));
    assert_eq!(volume_count(&path), 2);
}

// ------------------------------------------------------------------ rename --

#[test]
fn rename_updates_the_catalog_and_leaves_fsck_clean() {
    let (_dir, path) = fixture();
    let create = mkctx("volume create");
    let _ = ok_of(run(&create, "create", &[&path, "before"], &[]), "create");

    let ctx = mkctx("volume rename");
    let output = ok_of(
        run(&ctx, "rename", &[&path, "before", "after"], &[]),
        "volume rename",
    );
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &["image", "dry_run", "volume_id", "old_name", "new_name"],
    );
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);

    let show_ctx = mkctx("volume show");
    let show = ok_of(
        run(&show_ctx, "show", &[&path, "after"], &[]),
        "volume show",
    );
    assert_eq!(key(&show.data, "name"), &JsonValue::s("after"));
    assert_fsck_clean(&path);
}

#[test]
fn rename_refuses_a_name_already_in_use() {
    let (_dir, path) = fixture();
    let create = mkctx("volume create");
    let _ = ok_of(run(&create, "create", &[&path, "second"], &[]), "create");
    let ctx = mkctx("volume rename");
    let err = err_of(
        run(&ctx, "rename", &[&path, "second", "root"], &[]),
        "name in use",
    );
    assert_eq!(err.code, "ENG-E-0201");
}

// --------------------------------------------------------------------- set --

#[test]
fn set_requires_at_least_one_flag() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume set");
    let err = err_of(run(&ctx, "set", &[&path, "root"], &[]), "no flags");
    assert_eq!(err.code, "ENG-E-0005");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn set_applies_quota_and_reserve_and_leaves_fsck_clean() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume set");
    let output = ok_of(
        run(
            &ctx,
            "set",
            &[&path, "root"],
            &[("quota", Some("2048")), ("reserve", Some("128"))],
        ),
        "volume set",
    );
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "dry_run",
            "name",
            "volume_id",
            "quota_blocks",
            "reserve_blocks",
            "free_in_quota_blocks",
        ],
    );
    assert_eq!(key(&output.data, "quota_blocks"), &JsonValue::u(2048));
    assert_eq!(key(&output.data, "reserve_blocks"), &JsonValue::u(128));
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);

    let show_ctx = mkctx("volume show");
    let show = ok_of(run(&show_ctx, "show", &[&path, "root"], &[]), "volume show");
    assert_eq!(key(&show.data, "quota_blocks"), &JsonValue::u(2048));
    assert_fsck_clean(&path);
}

#[test]
fn set_refuses_a_reserve_larger_than_the_container() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume set");
    let err = err_of(
        run(
            &ctx,
            "set",
            &[&path, "root"],
            &[("reserve", Some("999999999"))],
        ),
        "over-commitment",
    );
    assert_eq!(err.code, "ENG-E-0204");
}

#[test]
fn set_under_dry_run_keeps_the_old_quota() {
    let (_dir, path) = fixture();
    let mut ctx = mkctx("volume set");
    ctx.dry_run = true;
    let output = ok_of(
        run(&ctx, "set", &[&path, "root"], &[("quota", Some("777"))]),
        "volume set --dry-run",
    );
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(true));

    let show_ctx = mkctx("volume show");
    let show = ok_of(run(&show_ctx, "show", &[&path, "root"], &[]), "volume show");
    assert_eq!(key(&show.data, "quota_blocks"), &JsonValue::u(0));
}

// ------------------------------------------------------------------- locks --

#[test]
fn create_refuses_a_live_lock_with_exit_four() {
    let (_dir, path) = fixture();
    let lock = image::lock_path(&path);
    if let Err(e) = std::fs::write(&lock, format!("{}\n", std::process::id())) {
        panic!("write lock: {}", e);
    }
    let ctx = mkctx("volume create");
    let err = err_of(run(&ctx, "create", &[&path, "busy"], &[]), "live lock");
    assert_eq!(err.code, "ENG-E-0902");
    assert_eq!(err.class, ErrClass::Busy);
    assert_eq!(err.exit_code(), 4);
    let _ = std::fs::remove_file(&lock);
}

// ------------------------------------------------------------------ format --

#[test]
fn text_output_never_carries_trailing_whitespace() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume list");
    let output = ok_of(run(&ctx, "list", &[&path], &[]), "volume list");
    for line in output.table.render(false).lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace in {:?}", line);
    }
}

// ------------------------------------------------------- create --encrypt --

/// The volume record after `volume create`, read straight from the catalog.
fn record_of(path: &str, name: &str) -> crate::volume::VolumeRecord {
    let mut dev = crate::block::BlockDevice::open(std::path::Path::new(path)).expect("open");
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).expect("recover");
    let (record, _omap) = crate::fuse_fs::load_volume(&dev, &sb, name, false).expect("load");
    record
}

#[test]
fn create_encrypt_gives_the_volume_its_own_key() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume create");
    let output = ok_of(
        run(&ctx, "create", &[&path, "vault"],
            &[("encrypt", None), ("passphrase", Some("vault-pass"))]),
        "volume create --encrypt",
    );
    assert_eq!(key(&output.data, "encrypted"), &JsonValue::b(true));
    assert_eq!(key(&output.data, "encryption_mode"), &JsonValue::s("volume"));

    // The record really is volume-wide v2, distinct from the plaintext root.
    let vault = record_of(&path, "vault");
    assert!(vault.is_volume_wide_encrypted());
    assert_eq!(vault.encryption_mode, 3);
    let root = record_of(&path, "root");
    assert!(!root.encrypted);
    assert_ne!(vault.volume_uuid, [0u8; 16]);

    // A mixed container is fsck-clean: the vault reports unverified (a
    // warning), never an error. assert_fsck_clean counts only errors.
    assert_fsck_clean(&path);
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);
}

#[test]
fn create_encrypt_dry_run_plans_encrypted_and_writes_nothing() {
    let (_dir, path) = fixture();
    let mut ctx = mkctx("volume create");
    ctx.dry_run = true;
    let output = ok_of(
        run(&ctx, "create", &[&path, "vault"],
            &[("encrypt", None), ("passphrase", Some("vault-pass"))]),
        "volume create --encrypt --dry-run",
    );
    let planned = key(&output.data, "planned");
    assert_eq!(planned.get("encrypted"), Some(&JsonValue::b(true)));
    assert_eq!(volume_count(&path), 1, "dry run created a volume");
}

#[test]
fn create_encrypt_without_a_passphrase_source_is_refused() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume create");
    // No passphrase flag, and the test harness has no TTY, so the required
    // resolver fails rather than silently creating a plaintext volume.
    let err = err_of(
        run(&ctx, "create", &[&path, "vault"], &[("encrypt", None)]),
        "encrypt without a passphrase",
    );
    assert_eq!(err.code, "ENG-E-0802");
    assert_eq!(volume_count(&path), 1);
}

// ------------------------------------------------- delete --passphrase --

#[test]
fn delete_encrypted_volume_needs_its_passphrase() {
    let (_dir, path) = fixture();
    let ctx = mkctx("volume create");
    ok_of(
        run(&ctx, "create", &[&path, "vault"],
            &[("encrypt", None), ("passphrase", Some("vault-pass"))]),
        "create vault",
    );

    // No passphrase: refused before the destructive delegation.
    let mut ctx = mkctx("volume delete");
    ctx.yes = true;
    let err = err_of(
        run(&ctx, "delete", &[&path, "vault"], &[]),
        "delete encrypted without passphrase",
    );
    assert_eq!(err.code, "ENG-E-0802");
    assert_eq!(volume_count(&path), 2, "the vault was removed without its key");

    // Wrong passphrase: refused at unlock, nothing deleted.
    let mut ctx = mkctx("volume delete");
    ctx.yes = true;
    let err = err_of(
        run(&ctx, "delete", &[&path, "vault"],
            &[("passphrase", Some("wrong"))]),
        "delete encrypted with wrong passphrase",
    );
    assert_eq!(err.code, "ENG-E-0803");
    assert_eq!(volume_count(&path), 2);

    // Right passphrase: gone.
    let mut ctx = mkctx("volume delete");
    ctx.yes = true;
    ok_of(
        run(&ctx, "delete", &[&path, "vault"],
            &[("passphrase", Some("vault-pass"))]),
        "delete encrypted with the right passphrase",
    );
    assert_eq!(volume_count(&path), 1);
    assert_fsck_clean(&path);
}
