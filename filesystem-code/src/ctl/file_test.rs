//! Tests for `ctl::file` (§11.1): one end-to-end exercise per action against
//! an image built with `fuse_fs::mkfs` inside a `TempDir`, asserting the
//! status, the documented `data` keys, and that `fsck` stays clean after every
//! mutating action.
//!
//! Every test stays inside its own `TempDir`; the lock sidecar is released
//! before a test ends (§11.3).

use super::*;
use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::checkpoint::{checkpoint_commit, checkpoint_recover};
use crate::ctl::args::{Flags, Format};
use crate::ctl::diag::{ErrClass, Status};
use crate::inode::ROOT_INODE;

use tempfile::TempDir;

/// Blocks for a test image: the documented minimum (16 MiB).
const TEST_BLOCKS: u64 = 4096;

/// A highly compressible payload, large enough to span several 64 KiB
/// compression chunks and to stay above the defrag/compression floor.
fn payload(len: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(len);
    while data.len() < len {
        data.extend_from_slice(b"engram-fs compresses repeated text extremely well. ");
    }
    data.truncate(len);
    data
}

/// A formatted image with `/hello.txt` in the root volume.
fn fixture() -> (TempDir, String) {
    let dir = match TempDir::new() {
        Ok(dir) => dir,
        Err(e) => panic!("temp dir: {}", e),
    };
    let path = dir.path().join("file.img").to_string_lossy().to_string();
    if let Err(e) = crate::fuse_fs::mkfs(&path, TEST_BLOCKS) {
        panic!("mkfs: {}", e);
    }
    seed(&path, "root", "hello.txt", &payload(96 * 1024));
    (dir, path)
}

/// Create one file in a volume's root directory and commit it (§4.7).
fn seed(image: &str, volume_name: &str, name: &str, data: &[u8]) {
    use crate::inode::InodeType;
    use crate::volume::{Volume, VolumeCatalog};

    let mut dev = match BlockDevice::open(std::path::Path::new(image)) {
        Ok(dev) => dev,
        Err(e) => panic!("open image: {}", e),
    };
    let mut sb = match checkpoint_recover(&mut dev) {
        Ok(sb) => sb,
        Err(e) => panic!("recover checkpoint: {}", e),
    };
    let mut alloc = match Allocator::load(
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

    let (record, mut omap) = match crate::fuse_fs::load_volume(&dev, &sb, volume_name, true) {
        Ok(pair) => pair,
        Err(e) => panic!("load volume '{}': {}", volume_name, e),
    };
    let mut vol = Volume::open_versioned(record, 0);
    let inode = match vol.create_inode_with_omap(&dev, &mut alloc, &mut omap, InodeType::File) {
        Ok(inode) => inode,
        Err(e) => panic!("create inode: {}", e),
    };
    if let Err(e) = vol.write_file_with_omap(&dev, &mut alloc, &mut omap, inode.id, data) {
        panic!("write file: {}", e);
    }
    if let Err(e) = vol.add_dir_entry_with_omap(
        &dev,
        &mut alloc,
        &mut omap,
        ROOT_INODE,
        name,
        inode.id,
        InodeType::File,
    ) {
        panic!("add dir entry: {}", e);
    }

    vol.sync_record();
    if let Err(e) = omap.flush(&dev, &mut alloc) {
        panic!("flush omap: {}", e);
    }
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    vol.record.omap_root = omap.root();
    vol.record.next_oid = omap.next_oid();

    let mut container_omap = crate::fuse_fs::load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    if let Err(e) = catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record) {
        panic!("update catalog: {}", e);
    }
    if let Err(e) = container_omap.flush(&dev, &mut alloc) {
        panic!("flush container omap: {}", e);
    }
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    if let Err(e) = alloc.flush(&mut dev) {
        panic!("flush allocator: {}", e);
    }
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    if let Err(e) = checkpoint_commit(&mut dev, &mut sb, &mut alloc) {
        panic!("commit: {}", e);
    }
    if let Err(e) = dev.sync() {
        panic!("sync: {}", e);
    }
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
    let inv = match Invocation::new("file", action, targets, Flags::from_pairs(entries)) {
        Some(inv) => inv,
        None => panic!("'file {}' is not in COMMANDS", action),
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

fn err_of(result: Result<CmdOutput, CtlError>, what: &str) -> CtlError {
    match result {
        Ok(_) => panic!("expected an error: {}", what),
        Err(e) => e,
    }
}

fn ok_of(result: Result<CmdOutput, CtlError>, what: &str) -> CmdOutput {
    match result {
        Ok(output) => output,
        Err(e) => panic!("{} failed: {} {}", what, e.code, e.message),
    }
}

/// Read a `u64` from a `data` key.
fn uint(data: &JsonValue, name: &str) -> u64 {
    match key(data, name) {
        JsonValue::UInt(n) => *n,
        other => panic!("{} is not an unsigned integer: {:?}", name, other),
    }
}

/// Run a full offline `fsck` and assert it found no errors (§11.1c).
fn assert_fsck_clean(path: &str) {
    let mut dev = match BlockDevice::open(std::path::Path::new(path)) {
        Ok(dev) => dev,
        Err(e) => panic!("open image: {}", e),
    };
    let sb = match checkpoint_recover(&mut dev) {
        Ok(sb) => sb,
        Err(e) => panic!("recover checkpoint: {}", e),
    };
    let mut alloc = match Allocator::load(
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
    for action in ["info", "list", "clone", "move", "compress", "decompress"] {
        assert!(schema(action).is_some(), "no schema for 'file {}'", action);
    }
}

#[test]
fn schema_rejects_an_unknown_action() {
    assert!(schema("teleport").is_none());
    assert!(schema("").is_none());
}

// -------------------------------------------------------------------- info --

#[test]
fn info_reports_the_documented_keys() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file info");
    let output = ok_of(run(&ctx, "info", &[&path, "/hello.txt"], &[]), "file info");
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "consistency",
            "volume",
            "path",
            "inode_id",
            "inode_type",
            "size_bytes",
            "size_human",
            "logical_blocks",
            "physical_blocks",
            "extent_count",
            "hole_count",
            "shared_blocks",
            "sparse",
            "compressed",
            "encrypted",
            "link_count",
            "mode",
            "uid",
            "gid",
            "created_at",
            "created_at_ns",
            "modified_at",
            "modified_at_ns",
            "changed_at",
            "changed_at_ns",
            "accessed_at",
            "accessed_at_ns",
            "xattrs",
        ],
    );
    assert_eq!(key(&output.data, "inode_type"), &JsonValue::s("file"));
    assert_eq!(key(&output.data, "volume"), &JsonValue::s("root"));
    assert_eq!(uint(&output.data, "size_bytes"), 96 * 1024);
    assert_eq!(uint(&output.data, "shared_blocks"), 0);
    assert!(output.data.get("compression").is_none());
}

#[test]
fn info_refuses_a_relative_path() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file info");
    let err = err_of(run(&ctx, "info", &[&path, "hello.txt"], &[]), "relative path");
    assert_eq!(err.code, "ENG-E-0601");
}

#[test]
fn info_reports_a_missing_path_as_eng_e_0600() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file info");
    let err = err_of(run(&ctx, "info", &[&path, "/absent"], &[]), "missing path");
    assert_eq!(err.code, "ENG-E-0600");
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn info_reports_an_unknown_volume_as_eng_e_0200() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file info");
    let err = err_of(
        run(&ctx, "info", &[&path, "/hello.txt"], &[("volume", Some("absent"))]),
        "unknown volume",
    );
    assert_eq!(err.code, "ENG-E-0200");
}

// -------------------------------------------------------------------- list --

#[test]
fn list_reports_the_root_directory() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file list");
    let output = ok_of(run(&ctx, "list", &[&path, "/"], &[]), "file list");
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "consistency",
            "volume",
            "path",
            "entry_count",
            "entries",
        ],
    );
    assert_eq!(uint(&output.data, "entry_count"), 1);
    let rendered = output.table.render(false);
    assert!(rendered.starts_with("1 entry\n"), "{}", rendered);
    assert!(rendered.contains("hello.txt"), "{}", rendered);
}

#[test]
fn list_refuses_a_path_that_is_not_a_directory() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file list");
    let err = err_of(run(&ctx, "list", &[&path, "/hello.txt"], &[]), "not a dir");
    assert_eq!(err.code, "ENG-E-0600");
}

#[test]
fn list_of_an_empty_directory_is_not_a_warning() {
    let (_dir, path) = fixture();
    // A fresh second volume has an empty root directory.
    if let Err(e) = crate::fuse_fs::volume_create(&path, "empty", 0, 0, None) {
        panic!("volume_create: {}", e);
    }
    let ctx = mkctx("file list");
    let output = ok_of(
        run(&ctx, "list", &[&path, "/"], &[("volume", Some("empty"))]),
        "file list",
    );
    assert_eq!(output.status, Status::Ok);
    assert_eq!(uint(&output.data, "entry_count"), 0);
    assert_eq!(output.table.render(false), "No entries.\n");
}

// ------------------------------------------------------------------- clone --

#[test]
fn clone_shares_every_block_and_leaves_fsck_clean() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file clone");
    let output = ok_of(
        run(&ctx, "clone", &[&path, "/hello.txt", "/copy.txt"], &[]),
        "file clone",
    );
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "volume",
            "dry_run",
            "source_path",
            "dest_path",
            "source_inode_id",
            "clone_inode_id",
            "inode_type",
            "blocks_shared",
            "data_blocks_allocated",
        ],
    );
    assert!(uint(&output.data, "blocks_shared") > 0);
    assert_eq!(uint(&output.data, "data_blocks_allocated"), 0);
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);
    assert_fsck_clean(&path);

    // The clone is visible and its blocks now report as shared.
    let info_ctx = mkctx("file info");
    let info = ok_of(
        run(&info_ctx, "info", &[&path, "/copy.txt"], &[]),
        "file info",
    );
    assert_eq!(uint(&info.data, "size_bytes"), 96 * 1024);
    assert!(uint(&info.data, "shared_blocks") > 0);
}

#[test]
fn clone_refuses_an_existing_destination() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file clone");
    let err = err_of(
        run(&ctx, "clone", &[&path, "/hello.txt", "/hello.txt"], &[]),
        "existing destination",
    );
    assert_eq!(err.code, "ENG-E-0603");
}

#[test]
fn clone_reports_a_missing_source_as_eng_e_0600() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file clone");
    let err = err_of(
        run(&ctx, "clone", &[&path, "/absent", "/copy.txt"], &[]),
        "missing source",
    );
    assert_eq!(err.code, "ENG-E-0600");
}

#[test]
fn clone_under_dry_run_writes_nothing() {
    let (_dir, path) = fixture();
    let mut ctx = mkctx("file clone");
    ctx.dry_run = true;
    let output = ok_of(
        run(&ctx, "clone", &[&path, "/hello.txt", "/copy.txt"], &[]),
        "file clone --dry-run",
    );
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(true));
    let _ = key(&output.data, "planned");
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);

    let list_ctx = mkctx("file list");
    let list = ok_of(run(&list_ctx, "list", &[&path, "/"], &[]), "file list");
    assert_eq!(uint(&list.data, "entry_count"), 1);
}

// -------------------------------------------------------------------- move --

#[test]
fn move_relocates_a_file_across_volumes_and_leaves_fsck_clean() {
    let (_dir, path) = fixture();
    if let Err(e) = crate::fuse_fs::volume_create(&path, "archive", 0, 0, None) {
        panic!("volume_create: {}", e);
    }
    let ctx = mkctx("file move");
    let output = ok_of(
        run(
            &ctx,
            "move",
            &[&path, "root:/hello.txt", "archive:/moved.txt"],
            &[],
        ),
        "file move",
    );
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "dry_run",
            "source_volume",
            "source_path",
            "dest_volume",
            "dest_path",
            "source_inode_id",
            "dest_inode_id",
            "size_bytes",
            "size_human",
        ],
    );
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);
    assert_fsck_clean(&path);

    let list_ctx = mkctx("file list");
    let source = ok_of(run(&list_ctx, "list", &[&path, "/"], &[]), "file list");
    assert_eq!(uint(&source.data, "entry_count"), 0);
    let dest = ok_of(
        run(&list_ctx, "list", &[&path, "/"], &[("volume", Some("archive"))]),
        "file list",
    );
    assert_eq!(uint(&dest.data, "entry_count"), 1);
}

#[test]
fn move_rejects_a_malformed_specification() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file move");
    let err = err_of(
        run(&ctx, "move", &[&path, "/hello.txt", "archive:/moved.txt"], &[]),
        "malformed spec",
    );
    assert_eq!(err.code, "ENG-E-0607");
}

#[test]
fn move_rejects_a_relative_path_inside_a_specification() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file move");
    let err = err_of(
        run(&ctx, "move", &[&path, "root:hello.txt", "archive:/m"], &[]),
        "relative path in spec",
    );
    assert_eq!(err.code, "ENG-E-0607");
}

#[test]
fn move_rejects_a_same_volume_move() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file move");
    let err = err_of(
        run(&ctx, "move", &[&path, "root:/hello.txt", "root:/other"], &[]),
        "same volume",
    );
    assert_eq!(err.code, "ENG-E-0606");
}

#[test]
fn move_under_dry_run_writes_nothing() {
    let (_dir, path) = fixture();
    if let Err(e) = crate::fuse_fs::volume_create(&path, "archive", 0, 0, None) {
        panic!("volume_create: {}", e);
    }
    let mut ctx = mkctx("file move");
    ctx.dry_run = true;
    let output = ok_of(
        run(
            &ctx,
            "move",
            &[&path, "root:/hello.txt", "archive:/moved.txt"],
            &[],
        ),
        "file move --dry-run",
    );
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(true));

    let list_ctx = mkctx("file list");
    let source = ok_of(run(&list_ctx, "list", &[&path, "/"], &[]), "file list");
    assert_eq!(uint(&source.data, "entry_count"), 1);
}

// ---------------------------------------------------------------- compress --

#[test]
fn compress_shrinks_a_repetitive_file_and_leaves_fsck_clean() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file compress");
    let output = ok_of(
        run(&ctx, "compress", &[&path, "/hello.txt"], &[]),
        "file compress",
    );
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "volume",
            "path",
            "dry_run",
            "level",
            "compressed",
            "original_size_bytes",
            "original_size_human",
            "compressed_size_bytes",
            "compressed_size_human",
            "blocks_before",
            "blocks_after",
            "blocks_saved",
            "ratio",
        ],
    );
    assert_eq!(key(&output.data, "compressed"), &JsonValue::b(true));
    assert!(uint(&output.data, "blocks_after") < uint(&output.data, "blocks_before"));
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);
    assert_fsck_clean(&path);

    // `file info` now carries the compression summary.
    let info_ctx = mkctx("file info");
    let info = ok_of(
        run(&info_ctx, "info", &[&path, "/hello.txt"], &[]),
        "file info",
    );
    assert_eq!(key(&info.data, "compressed"), &JsonValue::b(true));
    let compression = match info.data.get("compression") {
        Some(value) => value.clone(),
        None => panic!("data.compression is missing for a compressed file"),
    };
    has_keys(
        &compression,
        &[
            "algo",
            "table_mode",
            "chunk_count",
            "uncompressed_size_bytes",
            "compressed_size_bytes",
            "ratio",
        ],
    );
    assert_eq!(key(&compression, "algo"), &JsonValue::s("zstd"));
}

#[test]
fn compress_rejects_a_level_outside_the_supported_range() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file compress");
    let err = err_of(
        run(&ctx, "compress", &[&path, "/hello.txt"], &[("level", Some("99"))]),
        "bad level",
    );
    assert_eq!(err.code, "ENG-E-0004");
    assert_eq!(err.class, ErrClass::Usage);
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn compress_refuses_a_non_root_volume() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file compress");
    let err = err_of(
        run(
            &ctx,
            "compress",
            &[&path, "/hello.txt"],
            &[("volume", Some("archive"))],
        ),
        "non-root volume",
    );
    assert_eq!(err.code, "ENG-E-0604");
}

#[test]
fn compress_refuses_an_already_compressed_file() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file compress");
    let _ = ok_of(
        run(&ctx, "compress", &[&path, "/hello.txt"], &[]),
        "file compress",
    );
    let err = err_of(
        run(&ctx, "compress", &[&path, "/hello.txt"], &[]),
        "already compressed",
    );
    assert_eq!(err.code, "ENG-E-0604");
}

#[test]
fn compress_under_dry_run_writes_nothing() {
    let (_dir, path) = fixture();
    let mut ctx = mkctx("file compress");
    ctx.dry_run = true;
    let output = ok_of(
        run(&ctx, "compress", &[&path, "/hello.txt"], &[]),
        "file compress --dry-run",
    );
    assert_eq!(key(&output.data, "dry_run"), &JsonValue::b(true));
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);

    let info_ctx = mkctx("file info");
    let info = ok_of(
        run(&info_ctx, "info", &[&path, "/hello.txt"], &[]),
        "file info",
    );
    assert_eq!(key(&info.data, "compressed"), &JsonValue::b(false));
}

// -------------------------------------------------------------- decompress --

#[test]
fn decompress_refuses_without_yes() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file decompress");
    let err = err_of(
        run(&ctx, "decompress", &[&path, "/hello.txt"], &[]),
        "missing --yes",
    );
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.class, ErrClass::Usage);
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn decompress_refuses_a_plain_file() {
    let (_dir, path) = fixture();
    let mut ctx = mkctx("file decompress");
    ctx.yes = true;
    let err = err_of(
        run(&ctx, "decompress", &[&path, "/hello.txt"], &[]),
        "not compressed",
    );
    assert_eq!(err.code, "ENG-E-0605");
}

#[test]
fn decompress_restores_a_compressed_file_and_leaves_fsck_clean() {
    let (_dir, path) = fixture();
    let compress_ctx = mkctx("file compress");
    let _ = ok_of(
        run(&compress_ctx, "compress", &[&path, "/hello.txt"], &[]),
        "file compress",
    );

    let mut ctx = mkctx("file decompress");
    ctx.yes = true;
    let output = ok_of(
        run(&ctx, "decompress", &[&path, "/hello.txt"], &[]),
        "file decompress",
    );
    assert_eq!(output.status, Status::Ok);
    has_keys(
        &output.data,
        &[
            "image",
            "volume",
            "path",
            "dry_run",
            "inode_id",
            "size_bytes",
            "size_human",
            "blocks_before",
            "blocks_after",
        ],
    );
    assert_eq!(uint(&output.data, "size_bytes"), 96 * 1024);
    assert!(uint(&output.data, "blocks_after") > uint(&output.data, "blocks_before"));
    assert_eq!(image::lock_state(&path), image::LockState::Unlocked);
    assert_fsck_clean(&path);

    let info_ctx = mkctx("file info");
    let info = ok_of(
        run(&info_ctx, "info", &[&path, "/hello.txt"], &[]),
        "file info",
    );
    assert_eq!(key(&info.data, "compressed"), &JsonValue::b(false));
}

// ------------------------------------------------------------------- locks --

#[test]
fn compress_refuses_a_live_lock_with_exit_four() {
    let (_dir, path) = fixture();
    let lock = image::lock_path(&path);
    if let Err(e) = std::fs::write(&lock, format!("{}\n", std::process::id())) {
        panic!("write lock: {}", e);
    }
    let ctx = mkctx("file compress");
    let err = err_of(
        run(&ctx, "compress", &[&path, "/hello.txt"], &[]),
        "live lock",
    );
    assert_eq!(err.code, "ENG-E-0902");
    assert_eq!(err.class, ErrClass::Busy);
    assert_eq!(err.exit_code(), 4);
    let _ = std::fs::remove_file(&lock);
}

// ------------------------------------------------------------------ format --

#[test]
fn text_output_never_carries_trailing_whitespace() {
    let (_dir, path) = fixture();
    let ctx = mkctx("file info");
    let output = ok_of(run(&ctx, "info", &[&path, "/hello.txt"], &[]), "file info");
    for line in output.table.render(false).lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace in {:?}", line);
    }
}

// ----------------------------------------------------------------- parsing --

#[test]
fn split_parent_handles_root_level_and_nested_paths() {
    assert_eq!(split_parent("/a").ok(), Some(("/", "a")));
    assert_eq!(split_parent("/a/b/c").ok(), Some(("/a/b", "c")));
    assert_eq!(split_parent("/a/b/").ok(), Some(("/a", "b")));
    assert!(split_parent("/").is_err());
    assert!(split_parent("").is_err());
}

#[test]
fn parse_vol_path_accepts_only_the_documented_form() {
    assert_eq!(parse_vol_path("root:/x").ok(), Some(("root", "/x")));
    assert_eq!(parse_vol_path("a:/b/c").ok(), Some(("a", "/b/c")));
    assert!(parse_vol_path("root").is_err());
    assert!(parse_vol_path(":/x").is_err());
    assert!(parse_vol_path("root:x").is_err());
    assert!(parse_vol_path("root:").is_err());
}

#[test]
fn mode_and_flag_rendering_are_stable() {
    assert_eq!(mode_string(0o644), "0644");
    assert_eq!(mode_string(0o100_644), "0644");
    assert_eq!(ratio_string(1, 4), "0.2500");
    assert_eq!(ratio_string(1, 0), "-");
    assert_eq!(count_line(1, "entry", "entries"), "1 entry");
    assert_eq!(count_line(0, "entry", "entries"), "0 entries");
}
