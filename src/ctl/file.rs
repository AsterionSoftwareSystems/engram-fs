//! Object `file` — objects inside a volume (§2.7).
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.7 (command registry), §3.2 (field
//! naming), §3.4 (text rendering), §4.5/§4.6 (library API), §5.9 (uniform
//! module contract), §8 (`ENG-*-06xx` code range).
//!
//! Contracts honoured here:
//!   * `info` and `list` never write and never take a lock (§7.1); they carry
//!     the `data.consistency` caveat of §7.2.
//!   * `clone` and `move` mutate in-process. Because a volume record lives in
//!     the catalog (§4.2), the per-volume omap is flushed **before** the
//!     catalog record is rewritten, and only then does [`Image::commit`] run
//!     the §4.7 tail. Skipping the catalog update would silently drop the
//!     mutation on a multi-volume image.
//!   * `compress` and `decompress` delegate to the path-based
//!     `fuse_fs::compress_file` / `decompress_file`; per §4.6 the local handle
//!     is closed first and `<image>.lock` is held across the call.
//!   * A volume-wide-encrypted volume is refused by every action whose grammar
//!     carries no passphrase flag, rather than reading ciphertext as if it
//!     were plaintext.
//!   * No `unwrap`, `expect` or `panic!` appears anywhere in this file.

use crate::clone::{clone_directory_with_omap, clone_file_with_omap};
use crate::compress::{self, BlockTable, COMPRESSION_XATTR_NAME};
use crate::inode::{Inode, InodeType};
use crate::omap::ObjectMap;
use crate::volume::{move_file_cross_volume, Volume, VolumeCatalog, VolumeRecord};

use super::args::{Ctx, Invocation};
use super::diag::{lib, CtlError};
use super::image::{self, Image, LockGuard, LockState};
use super::json::JsonValue;
use super::secret::{self, Passphrase};
use super::table::{human_bytes, rfc3339_from_ns, Column, Table};
use super::CmdOutput;

/// Rows rendered in text mode before a listing is truncated (§7.4). JSON is
/// never truncated.
const MAX_TEXT_ROWS: usize = 200;

/// zstd accepts levels from `-7` (fastest) to `22` (smallest) (§2.7).
const MIN_ZSTD_LEVEL: i32 = -7;
const MAX_ZSTD_LEVEL: i32 = 22;

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "info" => info(ctx, inv),
        "list" => list(ctx, inv),
        "clone" => clone(ctx, inv),
        "move" => move_across(ctx, inv),
        "compress" => compress_action(ctx, inv),
        "decompress" => decompress_action(ctx, inv),
        other => Err(CtlError::usage(
            "ENG-E-0003",
            format!("unknown action 'file {}'", other),
        )
        .ctx("object", JsonValue::s("file"))
        .ctx("action", JsonValue::s(other))),
    }
}

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    match action {
        "info" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            (
                "consistency",
                JsonValue::s("enum:stable|point-in-time-unstable"),
            ),
            ("volume", JsonValue::s("string")),
            ("path", JsonValue::s("string")),
            ("inode_id", JsonValue::s("u64")),
            ("inode_type", JsonValue::s("enum:file|directory|symlink")),
            ("size_bytes", JsonValue::s("u64")),
            ("size_human", JsonValue::s("string")),
            ("logical_blocks", JsonValue::s("u64")),
            ("physical_blocks", JsonValue::s("u64")),
            ("extent_count", JsonValue::s("u64")),
            ("hole_count", JsonValue::s("u64")),
            ("shared_blocks", JsonValue::s("u64")),
            ("sparse", JsonValue::s("bool")),
            ("compressed", JsonValue::s("bool")),
            ("encrypted", JsonValue::s("bool")),
            ("link_count", JsonValue::s("u64")),
            ("mode", JsonValue::s("string")),
            ("uid", JsonValue::s("u64")),
            ("gid", JsonValue::s("u64")),
            ("created_at", JsonValue::s("rfc3339")),
            ("created_at_ns", JsonValue::s("u64")),
            ("modified_at", JsonValue::s("rfc3339")),
            ("modified_at_ns", JsonValue::s("u64")),
            ("changed_at", JsonValue::s("rfc3339")),
            ("changed_at_ns", JsonValue::s("u64")),
            ("accessed_at", JsonValue::s("rfc3339")),
            ("accessed_at_ns", JsonValue::s("u64")),
            ("xattrs", JsonValue::arr(vec![JsonValue::s("string")])),
            (
                "compression",
                JsonValue::obj(vec![
                    ("algo", JsonValue::s("string")),
                    ("table_mode", JsonValue::s("enum:inline|external")),
                    ("chunk_count", JsonValue::s("u64")),
                    ("uncompressed_size_bytes", JsonValue::s("u64")),
                    ("uncompressed_size_human", JsonValue::s("string")),
                    ("compressed_size_bytes", JsonValue::s("u64")),
                    ("compressed_size_human", JsonValue::s("string")),
                    ("ratio", JsonValue::s("f64")),
                ]),
            ),
        ])),
        "list" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            (
                "consistency",
                JsonValue::s("enum:stable|point-in-time-unstable"),
            ),
            ("volume", JsonValue::s("string")),
            ("path", JsonValue::s("string")),
            ("entry_count", JsonValue::s("u64")),
            (
                "entries",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("name", JsonValue::s("string")),
                    ("inode_id", JsonValue::s("u64")),
                    ("inode_type", JsonValue::s("enum:file|directory|symlink")),
                    ("size_bytes", JsonValue::s("u64")),
                    ("size_human", JsonValue::s("string")),
                    ("logical_blocks", JsonValue::s("u64")),
                    ("physical_blocks", JsonValue::s("u64")),
                    ("sparse", JsonValue::s("bool")),
                    ("compressed", JsonValue::s("bool")),
                    ("encrypted", JsonValue::s("bool")),
                ])]),
            ),
        ])),
        "clone" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("planned", JsonValue::s("object")),
            ("source_path", JsonValue::s("string")),
            ("dest_path", JsonValue::s("string")),
            ("source_inode_id", JsonValue::s("u64")),
            ("clone_inode_id", JsonValue::s("u64")),
            ("inode_type", JsonValue::s("enum:file|directory|symlink")),
            ("blocks_shared", JsonValue::s("u64")),
            ("data_blocks_allocated", JsonValue::s("u64")),
        ])),
        "move" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("planned", JsonValue::s("object")),
            ("source_volume", JsonValue::s("string")),
            ("source_path", JsonValue::s("string")),
            ("dest_volume", JsonValue::s("string")),
            ("dest_path", JsonValue::s("string")),
            ("source_inode_id", JsonValue::s("u64")),
            ("dest_inode_id", JsonValue::s("u64")),
            ("size_bytes", JsonValue::s("u64")),
            ("size_human", JsonValue::s("string")),
        ])),
        "compress" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("path", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("planned", JsonValue::s("object")),
            ("level", JsonValue::s("i64")),
            ("compressed", JsonValue::s("bool")),
            ("original_size_bytes", JsonValue::s("u64")),
            ("original_size_human", JsonValue::s("string")),
            ("compressed_size_bytes", JsonValue::s("u64")),
            ("compressed_size_human", JsonValue::s("string")),
            ("blocks_before", JsonValue::s("u64")),
            ("blocks_after", JsonValue::s("u64")),
            ("blocks_saved", JsonValue::s("u64")),
            ("ratio", JsonValue::s("f64")),
        ])),
        "decompress" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("path", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("planned", JsonValue::s("object")),
            ("inode_id", JsonValue::s("u64")),
            ("size_bytes", JsonValue::s("u64")),
            ("size_human", JsonValue::s("string")),
            ("blocks_before", JsonValue::s("u64")),
            ("blocks_after", JsonValue::s("u64")),
        ])),
        _ => None,
    }
}

// ── Actions ────────────────────────────────────────────────────────

/// `file info <IMAGE> <PATH>` — inode, extents, flags and timestamps.
fn info(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let path = absolute(inv.target(1)?)?;
    let volume_name = volume_of(inv);

    let img = image::open_ro(ctx, image_path)?;
    let (record, omap) = img.volume(volume_name)?;
    let volume = open_volume(&img, ctx, inv, record)?;
    let inode_id = resolve(&img, &volume, &omap, path)?;
    let inode = read_inode(&img, &volume, &omap, inode_id)?;

    let physical_blocks = inode.total_blocks();
    let logical_blocks = inode.logical_blocks();
    let hole_count = inode.extents.iter().filter(|e| e.is_hole()).count() as u64;
    let shared_blocks = count_shared_blocks(&img, &inode);
    let mut xattr_names = volume
        .list_xattrs_with_omap(&img.dev, &omap, inode_id)
        .unwrap_or_default();
    xattr_names.sort();

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(&img.path)),
        ("consistency".to_string(), JsonValue::s(img.consistency())),
        ("volume".to_string(), JsonValue::s(volume_name)),
        ("path".to_string(), JsonValue::s(path)),
        ("inode_id".to_string(), JsonValue::u(inode_id)),
        (
            "inode_type".to_string(),
            JsonValue::s(type_name(inode.inode_type)),
        ),
    ];
    JsonValue::push_bytes(&mut pairs, "size", inode.size);
    pairs.push(("logical_blocks".to_string(), JsonValue::u(logical_blocks)));
    pairs.push(("physical_blocks".to_string(), JsonValue::u(physical_blocks)));
    pairs.push((
        "extent_count".to_string(),
        JsonValue::u(inode.extents.len() as u64),
    ));
    pairs.push(("hole_count".to_string(), JsonValue::u(hole_count)));
    pairs.push(("shared_blocks".to_string(), JsonValue::u(shared_blocks)));
    pairs.push(("sparse".to_string(), JsonValue::b(is_sparse(&inode))));
    pairs.push(("compressed".to_string(), JsonValue::b(is_compressed(&inode))));
    pairs.push(("encrypted".to_string(), JsonValue::b(is_encrypted(&inode))));
    pairs.push((
        "link_count".to_string(),
        JsonValue::u(inode.link_count as u64),
    ));
    pairs.push(("mode".to_string(), JsonValue::s(mode_string(inode.mode))));
    pairs.push(("uid".to_string(), JsonValue::u(inode.uid as u64)));
    pairs.push(("gid".to_string(), JsonValue::u(inode.gid as u64)));
    JsonValue::push_time(&mut pairs, "created", inode.created);
    JsonValue::push_time(&mut pairs, "modified", inode.modified);
    JsonValue::push_time(&mut pairs, "changed", inode.changed);
    JsonValue::push_time(&mut pairs, "accessed", inode.accessed);
    pairs.push((
        "xattrs".to_string(),
        JsonValue::arr(xattr_names.iter().map(JsonValue::s).collect()),
    ));

    let block_table = read_block_table(&img, &volume, &omap, inode_id, &inode);
    if let Some(table) = &block_table {
        pairs.push(("compression".to_string(), compression_json(table)));
    }
    let data = JsonValue::Object(pairs);

    let mut table = Table::kv(Some(&format!("File: {}", path)));
    table.pair("image", img.path.clone());
    table.pair("volume", volume_name);
    table.pair("inode_id", format!("{}", inode_id));
    table.pair("inode_type", type_name(inode.inode_type));
    table.pair("size", human_bytes(inode.size));
    table.pair("logical_blocks", format!("{}", logical_blocks));
    table.pair("physical_blocks", format!("{}", physical_blocks));
    table.pair("extent_count", format!("{}", inode.extents.len()));
    table.pair("hole_count", format!("{}", hole_count));
    table.pair("shared_blocks", format!("{}", shared_blocks));
    table.pair("flags", flag_summary(&inode));
    table.pair("link_count", format!("{}", inode.link_count));
    table.pair("mode", mode_string(inode.mode));
    table.pair("uid", format!("{}", inode.uid));
    table.pair("gid", format!("{}", inode.gid));
    table.pair("created_at", rfc3339_from_ns(inode.created));
    table.pair("modified_at", rfc3339_from_ns(inode.modified));
    table.pair("changed_at", rfc3339_from_ns(inode.changed));
    table.pair("accessed_at", rfc3339_from_ns(inode.accessed));
    if let Some(block) = &block_table {
        let packed = compressed_size(block);
        table.pair("compression_algo", algo_name(block.header.algo));
        table.pair("compression_chunks", format!("{}", block.header.chunk_count));
        table.pair(
            "uncompressed_size",
            human_bytes(block.header.uncompressed_size),
        );
        table.pair("compressed_size", human_bytes(packed));
        table.pair(
            "compression_ratio",
            ratio_string(packed, block.header.uncompressed_size),
        );
    }
    if !xattr_names.is_empty() {
        table.pair("xattrs", xattr_names.join(", "));
    }
    table.pair("consistency", img.consistency());
    Ok(CmdOutput::new(data, table))
}

/// `file list <IMAGE> <PATH>` — the entries of one directory.
fn list(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let path = absolute(inv.target(1)?)?;
    let volume_name = volume_of(inv);

    let img = image::open_ro(ctx, image_path)?;
    let (record, omap) = img.volume(volume_name)?;
    let volume = open_volume(&img, ctx, inv, record)?;
    let inode_id = resolve(&img, &volume, &omap, path)?;
    let parent = read_inode(&img, &volume, &omap, inode_id)?;
    if parent.inode_type != InodeType::Directory {
        return Err(
            CtlError::new("ENG-E-0600", format!("'{}' is not a directory", path))
                .ctx("path", JsonValue::s(path))
                .ctx("inode_id", JsonValue::u(inode_id)),
        );
    }
    let mut entries = volume
        .list_dir_entries_with_omap(&img.dev, &omap, inode_id)
        .map_err(|e| lib("ENG-E-0600", "list directory", e).ctx("path", JsonValue::s(path)))?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    let mut rows: Vec<JsonValue> = Vec::with_capacity(entries.len());
    let mut cells: Vec<Vec<String>> = Vec::with_capacity(entries.len());
    for entry in &entries {
        let child = read_inode(&img, &volume, &omap, entry.inode_id).ok();
        let size = child.as_ref().map(|i| i.size).unwrap_or(0);
        let logical = child.as_ref().map(|i| i.logical_blocks()).unwrap_or(0);
        let physical = child.as_ref().map(|i| i.total_blocks()).unwrap_or(0);
        let sparse = child.as_ref().map(is_sparse).unwrap_or(false);
        let compressed = child.as_ref().map(is_compressed).unwrap_or(false);
        let encrypted = child.as_ref().map(is_encrypted).unwrap_or(false);

        let mut pairs: Vec<(String, JsonValue)> = vec![
            ("name".to_string(), JsonValue::s(&entry.name)),
            ("inode_id".to_string(), JsonValue::u(entry.inode_id)),
            (
                "inode_type".to_string(),
                JsonValue::s(type_name(entry.entry_type)),
            ),
        ];
        JsonValue::push_bytes(&mut pairs, "size", size);
        pairs.push(("logical_blocks".to_string(), JsonValue::u(logical)));
        pairs.push(("physical_blocks".to_string(), JsonValue::u(physical)));
        pairs.push(("sparse".to_string(), JsonValue::b(sparse)));
        pairs.push(("compressed".to_string(), JsonValue::b(compressed)));
        pairs.push(("encrypted".to_string(), JsonValue::b(encrypted)));
        rows.push(JsonValue::Object(pairs));

        cells.push(vec![
            format!("{}", entry.inode_id),
            type_name(entry.entry_type).to_string(),
            human_bytes(size),
            format!("{}", physical),
            child
                .as_ref()
                .map(flag_summary)
                .unwrap_or_else(|| "-".to_string()),
            entry.name.clone(),
        ]);
    }

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&img.path)),
        ("consistency", JsonValue::s(img.consistency())),
        ("volume", JsonValue::s(volume_name)),
        ("path", JsonValue::s(path)),
        ("entry_count", JsonValue::u(entries.len() as u64)),
        ("entries", JsonValue::arr(rows)),
    ]);

    let mut table = Table::columns(
        None,
        vec![
            Column::right("INODE_ID"),
            Column::left("TYPE"),
            Column::right("SIZE"),
            Column::right("BLOCKS"),
            Column::left("FLAGS"),
            Column::left("NAME"),
        ],
    );
    table.subtitle = Some(count_line(entries.len(), "entry", "entries"));
    for row in cells.into_iter().take(MAX_TEXT_ROWS) {
        table.row(row);
    }
    if entries.len() > MAX_TEXT_ROWS {
        table.note(format!(
            "{} more rows; use --format json for the full set",
            entries.len() - MAX_TEXT_ROWS
        ));
    }
    table.set_empty_message("No entries.");
    Ok(CmdOutput::new(data, table))
}

/// `file clone <IMAGE> <SRC> <DEST>` — reflink clone inside one volume.
fn clone(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let source_path = absolute(inv.target(1)?)?;
    let dest_path = absolute(inv.target(2)?)?;
    let volume_name = volume_of(inv);
    let (dest_parent_path, dest_name) = split_parent(dest_path)?;

    let mut img = image::open_rw(ctx, image_path)?;
    let (record, mut omap) = img.volume(volume_name)?;
    refuse_volume_encryption(&record)?;
    let mut volume = Volume::open_versioned(record, img.sb.sampling_factor);

    let source_id = resolve(&img, &volume, &omap, source_path)?;
    let source = read_inode(&img, &volume, &omap, source_id)?;
    let dest_parent = resolve(&img, &volume, &omap, dest_parent_path)?;
    if volume
        .lookup_dir_entry_with_omap(&img.dev, &omap, dest_parent, dest_name)
        .map_err(|e| lib("ENG-E-0602", "inspect destination", e))?
        .is_some()
    {
        return Err(CtlError::new(
            "ENG-E-0603",
            format!("destination '{}' already exists", dest_path),
        )
        .ctx("path", JsonValue::s(dest_path)));
    }
    let shared = source.total_blocks();

    if ctx.dry_run {
        let planned = JsonValue::obj(vec![
            ("source_inode_id", JsonValue::u(source_id)),
            ("inode_type", JsonValue::s(type_name(source.inode_type))),
            ("blocks_shared", JsonValue::u(shared)),
            ("data_blocks_allocated", JsonValue::u(0)),
        ]);
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(&img.path)),
            ("volume", JsonValue::s(volume_name)),
            ("dry_run", JsonValue::b(true)),
            ("source_path", JsonValue::s(source_path)),
            ("dest_path", JsonValue::s(dest_path)),
            ("planned", planned),
        ]);
        let mut table = Table::kv(Some(&format!("Clone: {} (planned)", dest_path)));
        table.pair("image", img.path.clone());
        table.pair("volume", volume_name);
        table.pair("source_path", source_path);
        table.pair("dest_path", dest_path);
        table.pair("source_inode_id", format!("{}", source_id));
        table.pair("inode_type", type_name(source.inode_type));
        table.pair("blocks_shared", format!("{}", shared));
        table.pair("data_blocks_allocated", "0");
        return Ok(CmdOutput::new(data, table));
    }

    let clone_id = match source.inode_type {
        InodeType::File | InodeType::Symlink => {
            let cloned = clone_file_with_omap(
                &mut img.dev,
                &mut img.alloc,
                &mut volume,
                &mut omap,
                source_id,
            )
            .map_err(|e| {
                lib("ENG-E-0602", "clone file", e).ctx("path", JsonValue::s(source_path))
            })?;
            volume
                .add_dir_entry_with_omap(
                    &img.dev,
                    &mut img.alloc,
                    &mut omap,
                    dest_parent,
                    dest_name,
                    cloned.id,
                    source.inode_type,
                )
                .map_err(|e| {
                    lib("ENG-E-0602", "link clone into directory", e)
                        .ctx("path", JsonValue::s(dest_path))
                })?;
            cloned.id
        }
        InodeType::Directory => {
            let cloned = clone_directory_with_omap(
                &mut img.dev,
                &mut img.alloc,
                &mut volume,
                &mut omap,
                source_id,
                dest_parent,
                dest_name,
            )
            .map_err(|e| {
                lib("ENG-E-0602", "clone directory", e).ctx("path", JsonValue::s(source_path))
            })?;
            cloned.id
        }
    };

    commit_volume(&mut img, &mut volume, &mut omap)?;

    if shared == 0 {
        ctx.info("ENG-I-0601", "clone consumed no data blocks");
    } else if img.snapshot_catalog().is_some() {
        ctx.warn(
            "ENG-W-0602",
            format!("{} cloned blocks are also referenced by snapshots", shared),
            None,
        );
    }

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&img.path)),
        ("volume", JsonValue::s(volume_name)),
        ("dry_run", JsonValue::b(false)),
        ("source_path", JsonValue::s(source_path)),
        ("dest_path", JsonValue::s(dest_path)),
        ("source_inode_id", JsonValue::u(source_id)),
        ("clone_inode_id", JsonValue::u(clone_id)),
        ("inode_type", JsonValue::s(type_name(source.inode_type))),
        ("blocks_shared", JsonValue::u(shared)),
        ("data_blocks_allocated", JsonValue::u(0)),
    ]);
    let mut table = Table::kv(Some(&format!("Clone: {}", dest_path)));
    table.pair("image", img.path.clone());
    table.pair("volume", volume_name);
    table.pair("source_path", source_path);
    table.pair("dest_path", dest_path);
    table.pair("source_inode_id", format!("{}", source_id));
    table.pair("clone_inode_id", format!("{}", clone_id));
    table.pair("inode_type", type_name(source.inode_type));
    table.pair("blocks_shared", format!("{}", shared));
    table.pair("data_blocks_allocated", "0");
    Ok(CmdOutput::new(data, table))
}

/// `file move <IMAGE> <SRC_SPEC> <DEST_SPEC>` — the cross-volume move.
fn move_across(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let (src_volume, src_path) = parse_vol_path(inv.target(1)?)?;
    let (dst_volume, dst_path) = parse_vol_path(inv.target(2)?)?;
    let (src_parent_path, src_name) = split_parent(src_path)?;
    let (dst_parent_path, dst_name) = split_parent(dst_path)?;

    let mut img = image::open_rw(ctx, image_path)?;
    if img.legacy_single_volume() {
        return Err(CtlError::new(
            "ENG-E-0606",
            "cross-volume move needs a volume catalog; this image is legacy single-volume",
        )
        .ctx("image", JsonValue::s(&img.path)));
    }
    if src_volume == dst_volume {
        return Err(CtlError::new(
            "ENG-E-0606",
            format!(
                "source and destination are both on volume '{}'; this command moves across volumes",
                src_volume
            ),
        )
        .ctx("volume", JsonValue::s(src_volume)));
    }

    let (src_record, mut src_omap) = img.volume(src_volume)?;
    let (dst_record, mut dst_omap) = img.volume(dst_volume)?;
    // The move reads and rewrites file data, so no encryption mode is usable
    // without a passphrase source — and `file move` has none (§2.7).
    if src_record.encrypted {
        return Err(encrypted_refusal(&src_record.name));
    }
    if dst_record.encrypted {
        return Err(encrypted_refusal(&dst_record.name));
    }
    let mut src_vol = Volume::open_versioned(src_record, img.sb.sampling_factor);
    let mut dst_vol = Volume::open_versioned(dst_record, img.sb.sampling_factor);

    let source_id = resolve(&img, &src_vol, &src_omap, src_path)?;
    let source = read_inode(&img, &src_vol, &src_omap, source_id)?;
    let src_parent = resolve(&img, &src_vol, &src_omap, src_parent_path)?;
    let dst_parent = resolve(&img, &dst_vol, &dst_omap, dst_parent_path)?;
    if dst_vol
        .lookup_dir_entry_with_omap(&img.dev, &dst_omap, dst_parent, dst_name)
        .map_err(|e| lib("ENG-E-0606", "inspect destination", e))?
        .is_some()
    {
        return Err(CtlError::new(
            "ENG-E-0603",
            format!("destination '{}:{}' already exists", dst_volume, dst_path),
        )
        .ctx("path", JsonValue::s(dst_path)));
    }

    if ctx.dry_run {
        let mut planned: Vec<(String, JsonValue)> = vec![
            ("source_inode_id".to_string(), JsonValue::u(source_id)),
            (
                "inode_type".to_string(),
                JsonValue::s(type_name(source.inode_type)),
            ),
        ];
        JsonValue::push_bytes(&mut planned, "size", source.size);
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(&img.path)),
            ("dry_run", JsonValue::b(true)),
            ("source_volume", JsonValue::s(src_volume)),
            ("source_path", JsonValue::s(src_path)),
            ("dest_volume", JsonValue::s(dst_volume)),
            ("dest_path", JsonValue::s(dst_path)),
            ("planned", JsonValue::Object(planned)),
        ]);
        let mut table = Table::kv(Some(&format!(
            "Move: {}:{} (planned)",
            src_volume, src_path
        )));
        table.pair("image", img.path.clone());
        table.pair("source_volume", src_volume);
        table.pair("source_path", src_path);
        table.pair("dest_volume", dst_volume);
        table.pair("dest_path", dst_path);
        table.pair("source_inode_id", format!("{}", source_id));
        table.pair("inode_type", type_name(source.inode_type));
        table.pair("size", human_bytes(source.size));
        return Ok(CmdOutput::new(data, table));
    }

    let dest_id = move_file_cross_volume(
        &img.dev,
        &mut img.alloc,
        &mut src_vol,
        &mut src_omap,
        &mut dst_vol,
        &mut dst_omap,
        src_parent,
        src_name,
        dst_parent,
        dst_name,
    )
    .map_err(|e| {
        lib("ENG-E-0606", "cross-volume move", e)
            .ctx("source", JsonValue::s(src_path))
            .ctx("destination", JsonValue::s(dst_path))
    })?;

    src_vol.sync_record();
    dst_vol.sync_record();
    src_omap
        .flush(&img.dev, &mut img.alloc)
        .map_err(|e| lib("ENG-E-0106", "flush source volume omap", e))?;
    dst_omap
        .flush(&img.dev, &mut img.alloc)
        .map_err(|e| lib("ENG-E-0106", "flush destination volume omap", e))?;
    src_vol.record.omap_root = src_omap.root();
    src_vol.record.next_oid = src_omap.next_oid();
    dst_vol.record.omap_root = dst_omap.root();
    dst_vol.record.next_oid = dst_omap.next_oid();

    let mut catalog = VolumeCatalog::with_root(img.sb.volume_catalog_root);
    catalog
        .update(
            &img.dev,
            &mut img.alloc,
            &mut img.container_omap,
            &src_vol.record,
        )
        .map_err(|e| lib("ENG-E-0106", "update source volume record", e))?;
    catalog
        .update(
            &img.dev,
            &mut img.alloc,
            &mut img.container_omap,
            &dst_vol.record,
        )
        .map_err(|e| lib("ENG-E-0106", "update destination volume record", e))?;
    img.sb.volume_catalog_root = catalog.root();
    img.commit(None)?;

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(&img.path)),
        ("dry_run".to_string(), JsonValue::b(false)),
        ("source_volume".to_string(), JsonValue::s(src_volume)),
        ("source_path".to_string(), JsonValue::s(src_path)),
        ("dest_volume".to_string(), JsonValue::s(dst_volume)),
        ("dest_path".to_string(), JsonValue::s(dst_path)),
        ("source_inode_id".to_string(), JsonValue::u(source_id)),
        ("dest_inode_id".to_string(), JsonValue::u(dest_id)),
    ];
    JsonValue::push_bytes(&mut pairs, "size", source.size);
    let data = JsonValue::Object(pairs);

    let mut table = Table::kv(Some(&format!("Move: {}:{}", dst_volume, dst_path)));
    table.pair("image", img.path.clone());
    table.pair("source_volume", src_volume);
    table.pair("source_path", src_path);
    table.pair("dest_volume", dst_volume);
    table.pair("dest_path", dst_path);
    table.pair("source_inode_id", format!("{}", source_id));
    table.pair("dest_inode_id", format!("{}", dest_id));
    table.pair("size", human_bytes(source.size));
    Ok(CmdOutput::new(data, table))
}

/// `file compress <IMAGE> <PATH>` — offline zstd compression (§4.6).
fn compress_action(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let path = absolute(inv.target(1)?)?;
    let volume_name = volume_of(inv);
    let level = inv
        .flags
        .i32("level")?
        .unwrap_or(compress::DEFAULT_ZSTD_LEVEL);
    if !(MIN_ZSTD_LEVEL..=MAX_ZSTD_LEVEL).contains(&level) {
        return Err(CtlError::usage(
            "ENG-E-0004",
            format!(
                "--level: {} is outside the supported range {}..={}",
                level, MIN_ZSTD_LEVEL, MAX_ZSTD_LEVEL
            ),
        )
        .ctx("flag", JsonValue::s("level")));
    }
    require_root_volume(volume_name, "ENG-E-0604", "compression")?;

    if !ctx.dry_run {
        refuse_when_locked(image_path)?;
    }
    let img = image::open_ro(ctx, image_path)?;
    let (record, omap) = img.volume(volume_name)?;
    if record.encrypted {
        return Err(encrypted_refusal(&record.name));
    }
    let volume = Volume::open_versioned(record, img.sb.sampling_factor);
    let inode_id = resolve(&img, &volume, &omap, path)?;
    let inode = read_inode(&img, &volume, &omap, inode_id)?;
    if inode.inode_type != InodeType::File {
        return Err(
            CtlError::new("ENG-E-0604", format!("'{}' is not a regular file", path))
                .ctx("path", JsonValue::s(path)),
        );
    }
    if is_compressed(&inode) {
        return Err(
            CtlError::new("ENG-E-0604", format!("'{}' is already compressed", path))
                .ctx("path", JsonValue::s(path)),
        );
    }
    let blocks_before = inode.total_blocks();
    let size_before = inode.size;

    if ctx.dry_run {
        let mut planned: Vec<(String, JsonValue)> = vec![
            ("inode_id".to_string(), JsonValue::u(inode_id)),
            ("level".to_string(), JsonValue::i(level as i64)),
            ("blocks_before".to_string(), JsonValue::u(blocks_before)),
        ];
        JsonValue::push_bytes(&mut planned, "original_size", size_before);
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(&img.path)),
            ("volume", JsonValue::s(volume_name)),
            ("path", JsonValue::s(path)),
            ("dry_run", JsonValue::b(true)),
            ("planned", JsonValue::Object(planned)),
        ]);
        let mut table = Table::kv(Some(&format!("Compress: {} (planned)", path)));
        table.pair("image", img.path.clone());
        table.pair("volume", volume_name);
        table.pair("inode_id", format!("{}", inode_id));
        table.pair("level", format!("{}", level));
        table.pair("original_size", human_bytes(size_before));
        table.pair("blocks_before", format!("{}", blocks_before));
        img.close();
        return Ok(CmdOutput::new(data, table));
    }

    // §4.6: `compress_file` opens the image itself from a path, so the local
    // handle is closed while the lock sidecar stays held.
    img.close();
    let guard = take_lock(ctx, image_path)?;
    let outcome = crate::fuse_fs::compress_file(image_path, path, level);
    drop(guard);
    let stats = outcome
        .map_err(|e| lib("ENG-E-0604", "compress file", e).ctx("path", JsonValue::s(path)))?;

    let saved = stats.blocks_before.saturating_sub(stats.blocks_after);
    let compressed = stats.blocks_after < stats.blocks_before;
    if !compressed && stats.original_size > 0 {
        ctx.warn(
            "ENG-W-0601",
            format!("'{}' did not shrink and was left uncompressed", path),
            None,
        );
    }
    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(image_path)),
        ("volume".to_string(), JsonValue::s(volume_name)),
        ("path".to_string(), JsonValue::s(path)),
        ("dry_run".to_string(), JsonValue::b(false)),
        ("level".to_string(), JsonValue::i(level as i64)),
        ("compressed".to_string(), JsonValue::b(compressed)),
    ];
    JsonValue::push_bytes(&mut pairs, "original_size", stats.original_size);
    JsonValue::push_bytes(&mut pairs, "compressed_size", stats.compressed_size);
    pairs.push((
        "blocks_before".to_string(),
        JsonValue::u(stats.blocks_before),
    ));
    pairs.push(("blocks_after".to_string(), JsonValue::u(stats.blocks_after)));
    pairs.push(("blocks_saved".to_string(), JsonValue::u(saved)));
    pairs.push(("ratio".to_string(), JsonValue::ratio(stats.ratio)));
    let data = JsonValue::Object(pairs);

    let mut table = Table::kv(Some(&format!("Compress: {}", path)));
    table.pair("image", image_path);
    table.pair("volume", volume_name);
    table.pair("level", format!("{}", level));
    table.pair("compressed", bool_cell(compressed));
    table.pair("original_size", human_bytes(stats.original_size));
    table.pair("compressed_size", human_bytes(stats.compressed_size));
    table.pair("blocks_before", format!("{}", stats.blocks_before));
    table.pair("blocks_after", format!("{}", stats.blocks_after));
    table.pair("blocks_saved", format!("{}", saved));
    table.pair(
        "ratio",
        ratio_string(stats.compressed_size, stats.original_size),
    );
    Ok(CmdOutput::new(data, table))
}

/// `file decompress <IMAGE> <PATH>` — destructive, refuses without `--yes`.
fn decompress_action(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let path = absolute(inv.target(1)?)?;
    let volume_name = volume_of(inv);
    require_confirmation(ctx, "file decompress")?;
    require_root_volume(volume_name, "ENG-E-0605", "decompression")?;

    if !ctx.dry_run {
        refuse_when_locked(image_path)?;
    }
    let img = image::open_ro(ctx, image_path)?;
    let (record, omap) = img.volume(volume_name)?;
    if record.encrypted {
        return Err(encrypted_refusal(&record.name));
    }
    let volume = Volume::open_versioned(record, img.sb.sampling_factor);
    let inode_id = resolve(&img, &volume, &omap, path)?;
    let inode = read_inode(&img, &volume, &omap, inode_id)?;
    if !is_compressed(&inode) {
        return Err(
            CtlError::new("ENG-E-0605", format!("'{}' is not compressed", path))
                .ctx("path", JsonValue::s(path)),
        );
    }
    let blocks_before = inode.total_blocks();
    let size = inode.size;

    if ctx.dry_run {
        let mut planned: Vec<(String, JsonValue)> = vec![
            ("inode_id".to_string(), JsonValue::u(inode_id)),
            ("blocks_before".to_string(), JsonValue::u(blocks_before)),
        ];
        JsonValue::push_bytes(&mut planned, "size", size);
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(&img.path)),
            ("volume", JsonValue::s(volume_name)),
            ("path", JsonValue::s(path)),
            ("dry_run", JsonValue::b(true)),
            ("planned", JsonValue::Object(planned)),
        ]);
        let mut table = Table::kv(Some(&format!("Decompress: {} (planned)", path)));
        table.pair("image", img.path.clone());
        table.pair("volume", volume_name);
        table.pair("inode_id", format!("{}", inode_id));
        table.pair("size", human_bytes(size));
        table.pair("blocks_before", format!("{}", blocks_before));
        img.close();
        return Ok(CmdOutput::new(data, table));
    }

    img.close();
    let guard = take_lock(ctx, image_path)?;
    let outcome = crate::fuse_fs::decompress_file(image_path, path);
    drop(guard);
    outcome
        .map_err(|e| lib("ENG-E-0605", "decompress file", e).ctx("path", JsonValue::s(path)))?;

    let img = image::open_ro(ctx, image_path)?;
    let (record, omap) = img.volume(volume_name)?;
    let volume = Volume::open_versioned(record, img.sb.sampling_factor);
    let after = read_inode(&img, &volume, &omap, inode_id)?;

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(&img.path)),
        ("volume".to_string(), JsonValue::s(volume_name)),
        ("path".to_string(), JsonValue::s(path)),
        ("dry_run".to_string(), JsonValue::b(false)),
        ("inode_id".to_string(), JsonValue::u(inode_id)),
    ];
    JsonValue::push_bytes(&mut pairs, "size", after.size);
    pairs.push(("blocks_before".to_string(), JsonValue::u(blocks_before)));
    pairs.push((
        "blocks_after".to_string(),
        JsonValue::u(after.total_blocks()),
    ));
    let data = JsonValue::Object(pairs);

    let mut table = Table::kv(Some(&format!("Decompress: {}", path)));
    table.pair("image", img.path.clone());
    table.pair("volume", volume_name);
    table.pair("inode_id", format!("{}", inode_id));
    table.pair("size", human_bytes(after.size));
    table.pair("blocks_before", format!("{}", blocks_before));
    table.pair("blocks_after", format!("{}", after.total_blocks()));
    Ok(CmdOutput::new(data, table))
}

// ── Shared helpers ─────────────────────────────────────────────────

/// `--volume`, defaulting to `root` (§2 flag group **VOL**).
fn volume_of(inv: &Invocation) -> &str {
    match inv.flags.value("volume") {
        Some(name) if !name.is_empty() => name,
        _ => "root",
    }
}

/// A path inside a volume must be absolute (§2.7, `ENG-E-0601`).
fn absolute(path: &str) -> Result<&str, CtlError> {
    if path.starts_with('/') {
        Ok(path)
    } else {
        Err(
            CtlError::new("ENG-E-0601", format!("path '{}' must be absolute", path))
                .ctx("path", JsonValue::s(path)),
        )
    }
}

/// Split `/a/b/c` into `("/a/b", "c")`, exactly as `main.rs::run_clone` does.
fn split_parent(path: &str) -> Result<(&str, &str), CtlError> {
    let trimmed = path.trim_end_matches('/');
    let bad = || {
        CtlError::new(
            "ENG-E-0601",
            format!("path '{}' names no entry inside a parent directory", path),
        )
        .ctx("path", JsonValue::s(path))
    };
    let split = trimmed.rfind('/').ok_or_else(bad)?;
    let parent = if split == 0 {
        "/"
    } else {
        trimmed.get(..split).unwrap_or("/")
    };
    let name = trimmed.get(split + 1..).unwrap_or("");
    if name.is_empty() {
        return Err(bad());
    }
    Ok((parent, name))
}

/// Parse a `volume:/path` target (§2.7, `ENG-E-0607`).
fn parse_vol_path(spec: &str) -> Result<(&str, &str), CtlError> {
    let bad = |why: &str| {
        CtlError::new("ENG-E-0607", format!("'{}': {}", spec, why)).ctx("spec", JsonValue::s(spec))
    };
    let colon = spec.find(':').ok_or_else(|| bad("expected volume:/path"))?;
    let volume = spec.get(..colon).unwrap_or("");
    let path = spec.get(colon + 1..).unwrap_or("");
    if volume.is_empty() {
        return Err(bad("the volume name is empty"));
    }
    if !path.starts_with('/') {
        return Err(bad("the path must be absolute"));
    }
    Ok((volume, path))
}

/// Open a volume, unlocking it when the invocation carries a passphrase.
fn open_volume(
    img: &Image,
    ctx: &Ctx,
    inv: &Invocation,
    record: VolumeRecord,
) -> Result<Volume, CtlError> {
    let pass: Option<Passphrase> = if record.encrypted {
        Some(secret::resolve_required(ctx, &inv.flags, "", "Passphrase")?)
    } else {
        None
    };
    let vek = img.unlock(&record, pass.as_ref())?;
    let mut volume = Volume::open_versioned(record, img.sb.sampling_factor);
    if let Some(vek) = vek {
        volume.set_per_file_vek(vek);
    }
    Ok(volume)
}

/// Resolve a path inside a volume, or `ENG-E-0600`.
fn resolve(img: &Image, volume: &Volume, omap: &ObjectMap, path: &str) -> Result<u64, CtlError> {
    volume
        .resolve_path_with_omap(&img.dev, omap, path)
        .map_err(|_| {
            CtlError::new("ENG-E-0600", format!("path '{}' not found", path))
                .ctx("path", JsonValue::s(path))
        })
}

/// Read one inode, or `ENG-E-0600`.
fn read_inode(
    img: &Image,
    volume: &Volume,
    omap: &ObjectMap,
    inode_id: u64,
) -> Result<Inode, CtlError> {
    volume
        .get_inode_with_omap(&img.dev, omap, inode_id)
        .map_err(|e| lib("ENG-E-0600", "read inode", e).ctx("inode_id", JsonValue::u(inode_id)))
}

/// Flush the volume omap, rewrite its catalog record, then run the §4.7 tail.
///
/// Order matters: `omap_root` and `next_oid` are final only after the omap
/// flush, and the catalog record must carry them before the container omap is
/// flushed inside [`Image::commit`].
fn commit_volume(
    img: &mut Image,
    volume: &mut Volume,
    omap: &mut ObjectMap,
) -> Result<(), CtlError> {
    volume.sync_record();
    omap.flush(&img.dev, &mut img.alloc)
        .map_err(|e| lib("ENG-E-0106", "flush volume omap", e))?;
    img.sb.volume_root = volume.inode_tree_root();
    img.sb.next_inode_id = volume.record.next_inode_id;
    img.sb.used_blocks = volume.used_blocks();
    img.sb.omap_root = omap.root();
    img.sb.next_oid = omap.next_oid();
    if img.sb.volume_catalog_root != 0 {
        volume.record.omap_root = omap.root();
        volume.record.next_oid = omap.next_oid();
        let mut catalog = VolumeCatalog::with_root(img.sb.volume_catalog_root);
        catalog
            .update(
                &img.dev,
                &mut img.alloc,
                &mut img.container_omap,
                &volume.record,
            )
            .map_err(|e| lib("ENG-E-0106", "update volume record", e))?;
        img.sb.volume_catalog_root = catalog.root();
    }
    img.commit(None)
}

/// Blocks of this inode whose refcount is above one, i.e. blocks shared with a
/// clone or a snapshot (§2.7). Holes carry no physical block and are skipped.
fn count_shared_blocks(img: &Image, inode: &Inode) -> u64 {
    // A corrupt extent could claim more blocks than the container holds; the
    // walk is bounded by the container so a bad record cannot spin forever.
    let mut budget = img.sb.block_count;
    let mut shared = 0u64;
    for extent in &inode.extents {
        if extent.is_hole() {
            continue;
        }
        for offset in 0..extent.count.min(budget) {
            let addr = extent.start.saturating_add(offset);
            if let Ok(rc) = img.alloc.refcount(addr) {
                if rc > 1 {
                    shared = shared.saturating_add(1);
                }
            }
        }
        budget = budget.saturating_sub(extent.count);
        if budget == 0 {
            break;
        }
    }
    shared
}

/// Parse the `engram.compression` xattr into its block table, when present.
fn read_block_table(
    img: &Image,
    volume: &Volume,
    omap: &ObjectMap,
    inode_id: u64,
    inode: &Inode,
) -> Option<BlockTable> {
    if !is_compressed(inode) {
        return None;
    }
    let raw = volume
        .get_xattr_with_omap(&img.dev, omap, inode_id, COMPRESSION_XATTR_NAME)
        .ok()??;
    compress::block_table_from_bytes(&raw).ok()
}

/// The `data.compression` summary of §2.7.
fn compression_json(table: &BlockTable) -> JsonValue {
    let packed = compressed_size(table);
    let mut pairs: Vec<(String, JsonValue)> = vec![
        (
            "algo".to_string(),
            JsonValue::s(algo_name(table.header.algo)),
        ),
        (
            "table_mode".to_string(),
            JsonValue::s(if table.header.table_mode == compress::TABLE_EXTERNAL {
                "external"
            } else {
                "inline"
            }),
        ),
        (
            "chunk_count".to_string(),
            JsonValue::u(table.header.chunk_count as u64),
        ),
    ];
    JsonValue::push_bytes(
        &mut pairs,
        "uncompressed_size",
        table.header.uncompressed_size,
    );
    JsonValue::push_bytes(&mut pairs, "compressed_size", packed);
    pairs.push((
        "ratio".to_string(),
        if table.header.uncompressed_size == 0 {
            JsonValue::ratio(0.0)
        } else {
            JsonValue::ratio(packed as f64 / table.header.uncompressed_size as f64)
        },
    ));
    JsonValue::Object(pairs)
}

/// Sum of every chunk's compressed byte count.
fn compressed_size(table: &BlockTable) -> u64 {
    table
        .chunks
        .iter()
        .fold(0u64, |acc, c| acc.saturating_add(c.compressed_size as u64))
}

/// `"zstd"` for the one algorithm this build supports.
fn algo_name(algo: u8) -> &'static str {
    if algo == compress::ALGO_ZSTD {
        "zstd"
    } else {
        "unknown"
    }
}

/// Four-decimal ratio for the text renderer; a zero denominator is `-`.
fn ratio_string(part: u64, whole: u64) -> String {
    if whole == 0 {
        return "-".to_string();
    }
    format!("{:.4}", part as f64 / whole as f64)
}

/// `"file" | "directory" | "symlink"` (§3.2).
fn type_name(inode_type: InodeType) -> &'static str {
    match inode_type {
        InodeType::File => "file",
        InodeType::Directory => "directory",
        InodeType::Symlink => "symlink",
    }
}

fn is_sparse(inode: &Inode) -> bool {
    inode.flags & crate::inode::INODE_FLAG_SPARSE != 0
}

fn is_compressed(inode: &Inode) -> bool {
    inode.flags & crate::inode::INODE_FLAG_COMPRESSED != 0
}

fn is_encrypted(inode: &Inode) -> bool {
    inode.flags & crate::inode::INODE_FLAG_ENCRYPTED != 0
}

/// Comma-separated flag names for text mode; `-` when no flag is set (§3.4).
fn flag_summary(inode: &Inode) -> String {
    let mut names: Vec<&str> = Vec::new();
    if is_sparse(inode) {
        names.push("sparse");
    }
    if is_compressed(inode) {
        names.push("compressed");
    }
    if is_encrypted(inode) {
        names.push("encrypted");
    }
    if names.is_empty() {
        "-".to_string()
    } else {
        names.join(",")
    }
}

/// POSIX permission bits as four octal digits, e.g. `0644`.
fn mode_string(mode: u32) -> String {
    format!("{:04o}", mode & 0o7777)
}

fn bool_cell(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

/// `"3 entries"` / `"1 entry"` for the count line of §3.4.
fn count_line(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("{} {}", count, singular)
    } else {
        format!("{} {}", count, plural)
    }
}

/// A volume-wide-encrypted volume cannot be read by a command whose grammar
/// carries no passphrase flag (§2.7): every block would decode as noise.
/// Per-file mode is metadata-transparent, so a reflink clone is still safe.
fn refuse_volume_encryption(record: &VolumeRecord) -> Result<(), CtlError> {
    if record.encrypted && record.encryption_mode != 2 {
        return Err(encrypted_refusal(&record.name));
    }
    Ok(())
}

/// `ENG-E-0802` for an action with no passphrase source in its grammar.
fn encrypted_refusal(volume: &str) -> CtlError {
    CtlError::new(
        "ENG-E-0802",
        format!(
            "volume '{}' is encrypted and this command takes no passphrase",
            volume
        ),
    )
    .hint("mount the volume with `engramctl session mount` and work through the mountpoint")
    .ctx("volume", JsonValue::s(volume))
}

/// The offline compression path in `fuse_fs` operates on `root` only; naming
/// another volume would silently act on the wrong one.
fn require_root_volume(volume: &str, code: &'static str, what: &str) -> Result<(), CtlError> {
    if volume == "root" {
        return Ok(());
    }
    Err(CtlError::new(
        code,
        format!(
            "offline {} runs on the 'root' volume only, not '{}'",
            what, volume
        ),
    )
    .hint("drop --volume, or perform the operation on a mounted filesystem")
    .ctx("volume", JsonValue::s(volume)))
}

/// A destructive command without `--yes` is a usage error (§1.6, §6.3).
/// `--dry-run` overrides the requirement: planning is never destructive.
fn require_confirmation(ctx: &Ctx, command: &str) -> Result<(), CtlError> {
    if ctx.yes || ctx.dry_run {
        return Ok(());
    }
    Err(CtlError::usage(
        "ENG-E-0008",
        format!("'{}' is destructive and requires --yes", command),
    )
    .hint("rerun with --yes, or with --dry-run to preview"))
}

/// Refuse before opening when a live process holds `<image>.lock`, so the
/// caller never emits a consistency warning for a run that cannot proceed.
fn refuse_when_locked(path: &str) -> Result<(), CtlError> {
    if let LockState::Held(pid) = image::lock_state(path) {
        return Err(
            CtlError::busy("ENG-E-0902", format!("image is locked by live PID {}", pid))
                .ctx("image", JsonValue::s(path))
                .ctx("pid", JsonValue::u(pid as u64)),
        );
    }
    Ok(())
}

/// Take `<image>.lock`, reporting a stale takeover exactly as `open_rw` does.
fn take_lock(ctx: &Ctx, path: &str) -> Result<LockGuard, CtlError> {
    if let LockState::Stale(pid) = image::lock_state(path) {
        ctx.warn(
            "ENG-W-0903",
            format!("removed stale lock file for PID {}", pid),
            None,
        );
    }
    image::acquire_lock(path)
}

#[cfg(test)]
#[path = "file_test.rs"]
mod tests;
