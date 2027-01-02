//! Object `snapshot` — point-in-time volume state.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.4 (command registry), §3 (output
//! contracts), §4.4 (library API), §5.9 (uniform object-module contract),
//! §8 `ENG-*-03xx` (diagnostic codes).
//!
//! Contracts honoured here:
//!   * Read-only actions never take the lock and never write (§7.1); they
//!     report `data.consistency` from the image handle (§7.2).
//!   * Mutating actions check `ctx.dry_run` before taking the lock; destructive
//!     actions check `ctx.yes` first of all (§5.9).
//!   * `snapshot_create` reads the *legacy* superblock fields (`volume_root`,
//!     `next_inode_id`, `used_blocks`) to build the frozen record, so the
//!     target volume's state is installed into a scratch copy of those fields
//!     around the call and restored before the commit — a snapshot of volume
//!     `archive` must not repoint the container's legacy fields.
//!   * Names beginning with `_` are reserved for internal use: `create`
//!     refuses them (`ENG-E-0301`), `list` shows them and marks them.

use crate::block::BLOCK_SIZE;
use crate::clone::{restore_dir_from_snapshot, restore_file_from_snapshot};
use crate::inode::{InodeType, ROOT_INODE};
use crate::omap::ObjectMap;
use crate::snapshot::{
    snapshot_create, snapshot_delete, snapshot_diff, snapshot_exclusive_space, snapshot_open,
    ChangeType, SnapshotCatalog, SnapshotRecord,
};
use crate::volume::{Volume, VolumeCatalog, VolumeRecord};

use super::args::{Ctx, Invocation};
use super::diag::CtlError;
use super::image::{self, Image};
use super::json::JsonValue;
use super::secret;
use super::table::{addr_string, human_bytes, rfc3339_from_ns, Column, Table};
use super::CmdOutput;

/// Bytes per block; every `*_blocks` count converts through this (§3.2).
const BLOCK_BYTES: u64 = BLOCK_SIZE as u64;

/// Default auto-snapshot retention of `session mount --max-auto-snapshots`.
/// Above it, `snapshot list` raises `ENG-W-0302` (§2.10, §6).
const AUTO_PRUNE_LIMIT: usize = 10;

/// Text rendering caps list output at this many rows and adds a note (§7.4).
/// JSON is never truncated.
const TEXT_ROW_CAP: usize = 200;

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "create" => create(ctx, inv),
        "delete" => delete(ctx, inv),
        "diff" => diff(ctx, inv),
        "history" => history(ctx, inv),
        "list" => list(ctx, inv),
        "restore" => restore(ctx, inv),
        "show" => show(ctx, inv),
        "space" => space(ctx, inv),
        other => Err(
            CtlError::usage("ENG-E-0003", format!("unknown action 'snapshot {}'", other))
                .ctx("object", JsonValue::s("snapshot"))
                .ctx("action", JsonValue::s(other)),
        ),
    }
}

// ── snapshot list ──────────────────────────────────────────────────

/// `snapshot list <IMAGE> [--volume NAME]` — every snapshot record, optionally
/// filtered to one volume. An image with no catalog is an empty list, not an
/// error (§6.2).
fn list(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let image = image::open_ro(ctx, path)?;

    let filter = match inv.flags.value("volume") {
        Some(name) => {
            let (record, _) = image.volume(name)?;
            Some((name.to_string(), record.volume_id))
        }
        None => None,
    };

    let mut records = load_records(&image)?;
    records.sort_by(|a, b| a.name.cmp(&b.name));
    let records: Vec<SnapshotRecord> = records
        .into_iter()
        .filter(|r| filter.as_ref().map(|(_, id)| r.volume_id == *id).unwrap_or(true))
        .collect();

    let internal: Vec<&SnapshotRecord> = records.iter().filter(|r| is_internal(&r.name)).collect();
    for record in &internal {
        ctx.warn_ctx(
            "ENG-W-0301",
            format!(
                "snapshot '{}' is internal and was created by online fsck",
                record.name
            ),
            Some(format!(
                "delete it with 'engramctl snapshot delete {} {} --yes' if the run was interrupted",
                image.path, record.name
            )),
            JsonValue::obj(vec![
                ("snapshot", JsonValue::s(record.name.clone())),
                ("volume_id", JsonValue::u(record.volume_id)),
            ]),
        );
    }
    if records.len() > AUTO_PRUNE_LIMIT {
        ctx.warn(
            "ENG-W-0302",
            format!(
                "{} snapshots exceed the auto-prune limit of {}",
                records.len(),
                AUTO_PRUNE_LIMIT
            ),
            None,
        );
    }

    let mut pairs = base_pairs(&image);
    if let Some((name, id)) = &filter {
        push(&mut pairs, "volume", JsonValue::s(name.clone()));
        push(&mut pairs, "volume_id", JsonValue::u(*id));
    }
    push(&mut pairs, "snapshot_count", JsonValue::u(records.len() as u64));
    push(
        &mut pairs,
        "internal_count",
        JsonValue::u(internal.len() as u64),
    );
    push(
        &mut pairs,
        "snapshots",
        JsonValue::arr(records.iter().map(record_json).collect()),
    );

    let mut table = Table::columns(
        None,
        vec![
            Column::left("NAME"),
            Column::right("VOLUME_ID"),
            Column::left("CREATED"),
            Column::right("USED_BLOCKS"),
            Column::right("OMAP_ROOT"),
            Column::left("INTERNAL"),
        ],
    );
    table.subtitle = Some(count_line(records.len(), "snapshot", "snapshots"));
    table.set_empty_message("No snapshots.");
    for record in records.iter().take(TEXT_ROW_CAP) {
        table.row(vec![
            record.name.clone(),
            format!("{}", record.volume_id),
            rfc3339_from_ns(record.created),
            format!("{}", record.used_blocks),
            addr_string(record.omap_root),
            yes_no(is_internal(&record.name)),
        ]);
    }
    note_truncation(&mut table, records.len());

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── snapshot show ──────────────────────────────────────────────────

/// `snapshot show <IMAGE> <NAME>` — one record as a key/value block.
fn show(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let name = inv.target(1)?;
    let image = image::open_ro(ctx, path)?;
    let catalog = require_catalog(&image)?;
    let record = lookup(&image, &catalog, name)?;

    let mut pairs = base_pairs(&image);
    if let JsonValue::Object(record_pairs) = record_json(&record) {
        pairs.extend(record_pairs);
    }

    let mut table = Table::kv(Some(&format!("Snapshot: {}", record.name)));
    table.pair("volume_id", format!("{}", record.volume_id));
    table.pair("internal", yes_no(is_internal(&record.name)));
    table.pair("created_at", rfc3339_from_ns(record.created));
    table.pair("used_blocks", format!("{}", record.used_blocks));
    table.pair_bytes("used_size", record.used_blocks.saturating_mul(BLOCK_BYTES));
    table.pair("omap_root", addr_string(record.omap_root));
    table.pair("volume_root", addr_string(record.volume_root));
    table.pair("next_oid", format!("{}", record.next_oid));
    table.pair("next_inode_id", format!("{}", record.next_inode_id));

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── snapshot space ─────────────────────────────────────────────────

/// `snapshot space <IMAGE> <NAME>` — blocks referenced by this snapshot alone,
/// i.e. what deleting it would free (CONTRACT §9).
fn space(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let name = inv.target(1)?;
    let image = image::open_ro(ctx, path)?;
    let catalog = require_catalog(&image)?;
    let record = lookup(&image, &catalog, name)?;

    let (blocks, bytes) = snapshot_exclusive_space(
        &image.dev,
        &image.alloc,
        &catalog,
        &image.container_omap,
        name,
    )
    .map_err(|e| {
        CtlError::new("ENG-E-0300", format!("snapshot '{}': {}", name, e))
            .ctx("snapshot", JsonValue::s(name))
    })?;

    let mut pairs = base_pairs(&image);
    push(&mut pairs, "snapshot", JsonValue::s(record.name.clone()));
    push(&mut pairs, "volume_id", JsonValue::u(record.volume_id));
    push(&mut pairs, "used_blocks", JsonValue::u(record.used_blocks));
    push(&mut pairs, "exclusive_blocks", JsonValue::u(blocks));
    JsonValue::push_bytes(&mut pairs, "exclusive_size", bytes);
    push(
        &mut pairs,
        "exclusive_pct",
        JsonValue::pct(blocks, image.sb.block_count),
    );

    let mut table = Table::kv(Some(&format!("Snapshot space: {}", record.name)));
    table.pair("volume_id", format!("{}", record.volume_id));
    table.pair("used_blocks", format!("{}", record.used_blocks));
    table.pair_pct("exclusive_blocks", blocks, image.sb.block_count);
    table.pair_bytes("exclusive_size", bytes);
    table.note("exclusive space is what deleting this snapshot would free");

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── snapshot create ────────────────────────────────────────────────

/// `snapshot create <IMAGE> <NAME> [--volume NAME]` — freeze the current state
/// of one volume. Metadata-only: the cost is refcount bumps, not data copies.
fn create(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let name = inv.target(1)?;
    let volume_name = volume_of(inv);
    reject_reserved(name)?;

    if ctx.dry_run {
        let image = image::open_ro(ctx, path)?;
        let (record, _) = image.volume(volume_name)?;
        if let Some(catalog) = image.snapshot_catalog() {
            if lookup(&image, &catalog, name).is_ok() {
                return Err(already_exists(name));
            }
        }
        let planned = JsonValue::obj(vec![
            ("snapshot", JsonValue::s(name)),
            ("volume", JsonValue::s(record.name.clone())),
            ("volume_id", JsonValue::u(record.volume_id)),
            ("used_blocks", JsonValue::u(record.used_blocks)),
        ]);
        let mut pairs = base_pairs(&image);
        push(&mut pairs, "dry_run", JsonValue::b(true));
        push(&mut pairs, "planned", planned);
        let mut table = Table::kv(Some(&format!("Snapshot create (planned): {}", name)));
        table.pair("volume", record.name.clone());
        table.pair("volume_id", format!("{}", record.volume_id));
        table.pair("used_blocks", format!("{}", record.used_blocks));
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    let mut image = image::open_rw(ctx, path)?;
    let (record, volume_omap) = image.volume(volume_name)?;
    let mut catalog = match image.snapshot_catalog() {
        Some(catalog) => catalog,
        None => SnapshotCatalog::new(),
    };
    if lookup(&image, &catalog, name).is_ok() {
        return Err(already_exists(name));
    }

    // `snapshot_create` freezes whatever the legacy superblock fields point at.
    // Install this volume's state, take the snapshot, then put the container's
    // own fields back so an `archive` snapshot never repoints the container.
    let saved = LegacyFields::capture(&image);
    LegacyFields::install(&mut image, &record, &volume_omap);
    let created = snapshot_create(
        &image.dev,
        &mut image.alloc,
        &volume_omap,
        &image.sb,
        &mut catalog,
        &mut image.container_omap,
        name,
        record.volume_id,
    )
    .map_err(|e| {
        CtlError::new("ENG-E-0304", format!("create snapshot '{}': {}", name, e))
            .ctx("snapshot", JsonValue::s(name))
    });
    saved.restore(&mut image);
    let created = created?;

    image.sb.snapshot_catalog_root = catalog.root();
    image.commit(None)?;
    ctx.info("ENG-I-0301", "snapshot is metadata-only");

    let mut pairs = base_pairs(&image);
    push(&mut pairs, "dry_run", JsonValue::b(false));
    push(&mut pairs, "volume", JsonValue::s(record.name.clone()));
    if let JsonValue::Object(record_pairs) = record_json(&created) {
        pairs.extend(record_pairs);
    }

    let mut table = Table::kv(Some(&format!("Snapshot created: {}", created.name)));
    table.pair("volume", record.name.clone());
    table.pair("volume_id", format!("{}", created.volume_id));
    table.pair("created_at", rfc3339_from_ns(created.created));
    table.pair("used_blocks", format!("{}", created.used_blocks));
    table.pair("omap_root", addr_string(created.omap_root));

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── snapshot delete ────────────────────────────────────────────────

/// `snapshot delete <IMAGE> <NAME> --yes` — drop the record and unref every
/// block it held; blocks reaching rc 0 are freed immediately.
fn delete(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let name = inv.target(1)?;
    require_yes(ctx, "snapshot delete")?;

    if ctx.dry_run {
        let image = image::open_ro(ctx, path)?;
        let catalog = require_catalog(&image)?;
        let record = lookup(&image, &catalog, name)?;
        let (blocks, bytes) = snapshot_exclusive_space(
            &image.dev,
            &image.alloc,
            &catalog,
            &image.container_omap,
            name,
        )
        .map_err(|e| {
            CtlError::new("ENG-E-0305", format!("delete snapshot '{}': {}", name, e))
                .ctx("snapshot", JsonValue::s(name))
        })?;
        let mut planned: Vec<(String, JsonValue)> = Vec::new();
        push(&mut planned, "snapshot", JsonValue::s(record.name.clone()));
        push(&mut planned, "volume_id", JsonValue::u(record.volume_id));
        push(&mut planned, "total_blocks_freed", JsonValue::u(blocks));
        JsonValue::push_bytes(&mut planned, "freed_size", bytes);
        let mut pairs = base_pairs(&image);
        push(&mut pairs, "dry_run", JsonValue::b(true));
        push(&mut pairs, "planned", JsonValue::Object(planned));
        let mut table = Table::kv(Some(&format!("Snapshot delete (planned): {}", name)));
        table.pair("volume_id", format!("{}", record.volume_id));
        table.pair("total_blocks_freed", format!("{}", blocks));
        table.pair_bytes("freed_size", bytes);
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    let mut image = image::open_rw(ctx, path)?;
    let mut catalog = require_catalog(&image)?;
    let record = lookup(&image, &catalog, name)?;
    let report = {
        let Image {
            ref dev,
            ref mut alloc,
            ref mut container_omap,
            ..
        } = image;
        snapshot_delete(dev, alloc, &mut catalog, container_omap, name).map_err(|e| {
            CtlError::new("ENG-E-0305", format!("delete snapshot '{}': {}", name, e))
                .ctx("snapshot", JsonValue::s(name))
        })?
    };
    image.sb.snapshot_catalog_root = catalog.root();
    image.commit(None)?;

    let freed_bytes = report.total_blocks_freed.saturating_mul(BLOCK_BYTES);
    let mut pairs = base_pairs(&image);
    push(&mut pairs, "dry_run", JsonValue::b(false));
    push(&mut pairs, "snapshot", JsonValue::s(record.name.clone()));
    push(&mut pairs, "volume_id", JsonValue::u(record.volume_id));
    push(
        &mut pairs,
        "omap_nodes_freed",
        JsonValue::u(report.omap_nodes_freed),
    );
    push(
        &mut pairs,
        "data_blocks_freed",
        JsonValue::u(report.data_blocks_freed),
    );
    push(
        &mut pairs,
        "total_blocks_freed",
        JsonValue::u(report.total_blocks_freed),
    );
    JsonValue::push_bytes(&mut pairs, "freed_size", freed_bytes);

    let mut table = Table::kv(Some(&format!("Snapshot deleted: {}", record.name)));
    table.pair("volume_id", format!("{}", record.volume_id));
    table.pair("omap_nodes_freed", format!("{}", report.omap_nodes_freed));
    table.pair("data_blocks_freed", format!("{}", report.data_blocks_freed));
    table.pair("total_blocks_freed", format!("{}", report.total_blocks_freed));
    table.pair_bytes("freed_size", freed_bytes);

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── snapshot diff ──────────────────────────────────────────────────

/// `snapshot diff <IMAGE> --from A --to B|live` — inode-level changes between
/// two frozen states, or between a snapshot and the live volume.
fn diff(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let from = inv.flags.value_required("from")?.to_string();
    let to = inv.flags.value_required("to")?.to_string();
    let image = image::open_ro(ctx, path)?;
    let (record, _) = image.volume("root")?;
    unlock_if_encrypted(ctx, inv, &image, &record)?;

    let catalog = require_catalog(&image)?;
    let snap_a = lookup(&image, &catalog, &from)?;
    let snap_b = if to == "live" {
        live_record(&image, &record)
    } else {
        lookup(&image, &catalog, &to)?
    };

    let entries = snapshot_diff(&image.dev, &snap_a, &snap_b).map_err(|e| {
        CtlError::new("ENG-E-0306", format!("diff '{}' against '{}': {}", from, to, e))
            .ctx("from", JsonValue::s(from.clone()))
            .ctx("to", JsonValue::s(to.clone()))
    })?;

    let mut added = 0u64;
    let mut deleted = 0u64;
    let mut modified = 0u64;
    let mut changes: Vec<JsonValue> = Vec::with_capacity(entries.len());
    for entry in &entries {
        match entry.change {
            ChangeType::Added => added += 1,
            ChangeType::Deleted => deleted += 1,
            ChangeType::Modified => modified += 1,
        }
        let mut item: Vec<(String, JsonValue)> = Vec::new();
        push(&mut item, "inode_id", JsonValue::u(entry.inode_id));
        push(&mut item, "name", JsonValue::s(entry.name.clone()));
        push(&mut item, "change", JsonValue::s(change_str(entry.change)));
        push(
            &mut item,
            "inode_type",
            JsonValue::s(type_str(entry.inode_type)),
        );
        JsonValue::push_bytes(&mut item, "old_size", entry.old_size.unwrap_or(0));
        JsonValue::push_bytes(&mut item, "new_size", entry.new_size.unwrap_or(0));
        changes.push(JsonValue::Object(item));
    }

    let mut pairs = base_pairs(&image);
    push(&mut pairs, "from", JsonValue::s(from.clone()));
    push(&mut pairs, "to", JsonValue::s(to.clone()));
    push(&mut pairs, "change_count", JsonValue::u(entries.len() as u64));
    push(&mut pairs, "added_count", JsonValue::u(added));
    push(&mut pairs, "deleted_count", JsonValue::u(deleted));
    push(&mut pairs, "modified_count", JsonValue::u(modified));
    push(&mut pairs, "changes", JsonValue::arr(changes));

    let mut table = Table::columns(
        None,
        vec![
            Column::left("CHANGE"),
            Column::left("INODE_TYPE"),
            Column::left("NAME"),
            Column::right("INODE_ID"),
            Column::right("OLD_SIZE"),
            Column::right("NEW_SIZE"),
        ],
    );
    table.subtitle = Some(count_line(entries.len(), "change", "changes"));
    table.set_empty_message(format!("No changes between '{}' and '{}'.", from, to));
    for entry in entries.iter().take(TEXT_ROW_CAP) {
        table.row(vec![
            change_str(entry.change).to_string(),
            type_str(entry.inode_type).to_string(),
            entry.name.clone(),
            format!("{}", entry.inode_id),
            size_cell(entry.old_size),
            size_cell(entry.new_size),
        ]);
    }
    note_truncation(&mut table, entries.len());

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── snapshot history ───────────────────────────────────────────────

/// `snapshot history <IMAGE> [PATH]` — every snapshot oldest first, or the
/// snapshots in which one path exists, with its size in each.
fn history(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let target = inv.target_opt(1).map(|s| s.to_string());
    if let Some(path) = &target {
        require_absolute(path)?;
    }
    let image = image::open_ro(ctx, image_path)?;
    let (record, _) = image.volume("root")?;
    unlock_if_encrypted(ctx, inv, &image, &record)?;

    let mut records = load_records(&image)?;
    records.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.name.cmp(&b.name)));

    let mut pairs = base_pairs(&image);
    push(
        &mut pairs,
        "path",
        match &target {
            Some(path) => JsonValue::s(path.clone()),
            None => JsonValue::s(""),
        },
    );
    push(
        &mut pairs,
        "snapshots_searched",
        JsonValue::u(records.len() as u64),
    );

    let mut table;
    let mut items: Vec<JsonValue> = Vec::new();
    match &target {
        None => {
            table = Table::columns(
                None,
                vec![
                    Column::left("SNAPSHOT"),
                    Column::left("CREATED"),
                    Column::right("USED_BLOCKS"),
                    Column::right("VOLUME_ID"),
                ],
            );
            table.set_empty_message("No snapshots.");
            for snapshot in records.iter().take(TEXT_ROW_CAP) {
                table.row(vec![
                    snapshot.name.clone(),
                    rfc3339_from_ns(snapshot.created),
                    format!("{}", snapshot.used_blocks),
                    format!("{}", snapshot.volume_id),
                ]);
            }
            for snapshot in &records {
                items.push(record_json(snapshot));
            }
            table.subtitle = Some(count_line(records.len(), "snapshot", "snapshots"));
            note_truncation(&mut table, records.len());
        }
        Some(path) => {
            table = Table::columns(
                None,
                vec![
                    Column::left("SNAPSHOT"),
                    Column::left("CREATED"),
                    Column::right("INODE_ID"),
                    Column::right("SIZE"),
                ],
            );
            table.set_empty_message(format!("Path '{}' is in no snapshot.", path));
            let mut rows = 0usize;
            for snapshot in &records {
                let (snap_omap, snap_vol) = snapshot_open(snapshot, image.sb.sampling_factor);
                let inode_id = match snap_vol.resolve_path_with_omap(&image.dev, &snap_omap, path) {
                    Ok(id) => id,
                    Err(_) => continue,
                };
                let inode = match snap_vol.get_inode_with_omap(&image.dev, &snap_omap, inode_id) {
                    Ok(inode) => inode,
                    Err(_) => continue,
                };
                let mut item: Vec<(String, JsonValue)> = Vec::new();
                push(&mut item, "name", JsonValue::s(snapshot.name.clone()));
                JsonValue::push_time(&mut item, "created", snapshot.created);
                push(&mut item, "volume_id", JsonValue::u(snapshot.volume_id));
                push(&mut item, "inode_id", JsonValue::u(inode.id));
                push(
                    &mut item,
                    "inode_type",
                    JsonValue::s(type_str(inode.inode_type)),
                );
                JsonValue::push_bytes(&mut item, "size", inode.size);
                items.push(JsonValue::Object(item));
                if rows < TEXT_ROW_CAP {
                    table.row(vec![
                        snapshot.name.clone(),
                        rfc3339_from_ns(snapshot.created),
                        format!("{}", inode.id),
                        human_bytes(inode.size),
                    ]);
                }
                rows += 1;
            }
            table.subtitle = Some(count_line(items.len(), "snapshot", "snapshots"));
            note_truncation(&mut table, items.len());
        }
    }

    push(&mut pairs, "snapshot_count", JsonValue::u(items.len() as u64));
    push(&mut pairs, "snapshots", JsonValue::arr(items));
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── snapshot restore ───────────────────────────────────────────────

/// `snapshot restore <IMAGE> <SNAP_PATH> <DEST_PATH> --snapshot NAME` — copy a
/// frozen object back into the live volume by sharing its blocks.

/// The volume a snapshot belongs to, by name — a restore has to open THAT
/// volume, because the restore itself refuses to share blocks across volumes.
fn volume_of_snapshot(
    image: &image::Image,
    snap: &crate::snapshot::SnapshotRecord,
) -> Result<String, CtlError> {
    let id = if snap.volume_id == 0 { 1 } else { snap.volume_id };
    if image.sb.volume_catalog_root == 0 {
        return Ok("root".to_string());
    }
    let vc = crate::volume::VolumeCatalog::with_root(image.sb.volume_catalog_root);
    vc.list(&image.dev, &image.container_omap)
        .map_err(|e| CtlError::new("ENG-E-0602", format!("volume catalog: {}", e)))?
        .into_iter()
        .find(|r| r.volume_id == id)
        .map(|r| r.name)
        .ok_or_else(|| CtlError::usage("ENG-E-0602", format!(
            "snapshot '{}' belongs to volume {} which no longer exists", snap.name, id)))
}

fn restore(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let snap_path = inv.target(1)?.to_string();
    let dest_path = inv.target(2)?.to_string();
    let snapshot_name = inv.flags.value_required("snapshot")?.to_string();
    require_absolute(&snap_path)?;
    require_absolute(&dest_path)?;
    let (parent_path, dest_name) = split_dest(&dest_path);
    if dest_name.is_empty() {
        return Err(CtlError::usage(
            "ENG-E-0601",
            format!("destination '{}' has no final path component", dest_path),
        ));
    }

    if ctx.dry_run {
        let image = image::open_ro(ctx, image_path)?;
        let catalog = require_catalog(&image)?;
        let snap_record = lookup(&image, &catalog, &snapshot_name)?;
        let vol_name = volume_of_snapshot(&image, &snap_record)?;
        let (record, volume_omap) = image.volume(&vol_name)?;
        unlock_if_encrypted(ctx, inv, &image, &record)?;
        let live = Volume::open(record, image.sb.sampling_factor);
        let parent_id = resolve_parent(&image, &live, &volume_omap, parent_path)?;
        let (snap_omap, snap_vol) = snapshot_open(&snap_record, image.sb.sampling_factor);
        let source_id = snap_vol
            .resolve_path_with_omap(&image.dev, &snap_omap, &snap_path)
            .map_err(|e| {
                CtlError::new(
                    "ENG-E-0307",
                    format!("resolve '{}' in snapshot '{}': {}", snap_path, snapshot_name, e),
                )
                .ctx("path", JsonValue::s(snap_path.clone()))
            })?;
        let source = snap_vol
            .get_inode_with_omap(&image.dev, &snap_omap, source_id)
            .map_err(|e| {
                CtlError::new("ENG-E-0307", format!("read snapshot inode: {}", e))
                    .ctx("path", JsonValue::s(snap_path.clone()))
            })?;
        let planned = JsonValue::obj(vec![
            ("snapshot", JsonValue::s(snapshot_name.clone())),
            ("source_path", JsonValue::s(snap_path.clone())),
            ("source_inode_id", JsonValue::u(source_id)),
            ("inode_type", JsonValue::s(type_str(source.inode_type))),
            ("dest_path", JsonValue::s(dest_path.clone())),
            ("dest_parent_inode_id", JsonValue::u(parent_id)),
        ]);
        let mut pairs = base_pairs(&image);
        push(&mut pairs, "dry_run", JsonValue::b(true));
        push(&mut pairs, "planned", planned);
        let mut table = Table::kv(Some(&format!("Snapshot restore (planned): {}", dest_path)));
        table.pair("snapshot", snapshot_name.clone());
        table.pair("source_path", snap_path.clone());
        table.pair("inode_type", type_str(source.inode_type));
        table.pair("dest_parent_inode_id", format!("{}", parent_id));
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    let mut image = image::open_rw(ctx, image_path)?;
    let catalog = require_catalog(&image)?;
    let snap_record = lookup(&image, &catalog, &snapshot_name)?;
    let vol_name = volume_of_snapshot(&image, &snap_record)?;
    let (record, mut volume_omap) = image.volume(&vol_name)?;
    let vek = unlock_if_encrypted(ctx, inv, &image, &record)?;

    let mut live = Volume::open_versioned(record, image.sb.sampling_factor);
    if let Some(vek) = vek {
        live.set_per_file_vek(vek);
    }
    let parent_id = resolve_parent(&image, &live, &volume_omap, parent_path)?;

    let (snap_omap, snap_vol) = snapshot_open(&snap_record, image.sb.sampling_factor);
    let source_id = snap_vol
        .resolve_path_with_omap(&image.dev, &snap_omap, &snap_path)
        .map_err(|e| {
            CtlError::new(
                "ENG-E-0307",
                format!("resolve '{}' in snapshot '{}': {}", snap_path, snapshot_name, e),
            )
            .ctx("path", JsonValue::s(snap_path.clone()))
        })?;
    let source = snap_vol
        .get_inode_with_omap(&image.dev, &snap_omap, source_id)
        .map_err(|e| {
            CtlError::new("ENG-E-0307", format!("read snapshot inode: {}", e))
                .ctx("path", JsonValue::s(snap_path.clone()))
        })?;

    let restored = {
        let Image {
            ref dev,
            ref mut alloc,
            ..
        } = image;
        let result = match source.inode_type {
            InodeType::Directory => restore_dir_from_snapshot(
                dev,
                alloc,
                &mut live,
                &mut volume_omap,
                &snap_record,
                &snap_path,
                parent_id,
                dest_name,
            ),
            _ => restore_file_from_snapshot(
                dev,
                alloc,
                &mut live,
                &mut volume_omap,
                &snap_record,
                &snap_path,
                parent_id,
                dest_name,
            ),
        };
        result.map_err(|e| {
            CtlError::new("ENG-E-0307", format!("restore '{}': {}", snap_path, e))
                .ctx("path", JsonValue::s(snap_path.clone()))
                .ctx("snapshot", JsonValue::s(snapshot_name.clone()))
        })?
    };

    persist_volume(&mut image, &mut live, &mut volume_omap)?;

    let mut pairs = base_pairs(&image);
    push(&mut pairs, "dry_run", JsonValue::b(false));
    push(&mut pairs, "snapshot", JsonValue::s(snapshot_name.clone()));
    push(&mut pairs, "source_path", JsonValue::s(snap_path.clone()));
    push(&mut pairs, "source_inode_id", JsonValue::u(source_id));
    push(&mut pairs, "dest_path", JsonValue::s(dest_path.clone()));
    push(&mut pairs, "inode_id", JsonValue::u(restored.id));
    push(
        &mut pairs,
        "inode_type",
        JsonValue::s(type_str(restored.inode_type)),
    );
    JsonValue::push_bytes(&mut pairs, "size", restored.size);

    let mut table = Table::kv(Some(&format!("Snapshot restore: {}", dest_path)));
    table.pair("snapshot", snapshot_name);
    table.pair("source_path", snap_path);
    table.pair("inode_id", format!("{}", restored.id));
    table.pair("inode_type", type_str(restored.inode_type));
    table.pair_bytes("size", restored.size);

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── Shared helpers ─────────────────────────────────────────────────

/// Append one key to an ordered object under construction.
fn push(pairs: &mut Vec<(String, JsonValue)>, key: &str, value: JsonValue) {
    pairs.push((key.to_string(), value));
}

/// `image` + `consistency`, the two keys every `data` of this object carries.
fn base_pairs(image: &Image) -> Vec<(String, JsonValue)> {
    vec![
        ("image".to_string(), JsonValue::s(image.path.clone())),
        (
            "consistency".to_string(),
            JsonValue::s(image.consistency()),
        ),
    ]
}

/// `--volume`, defaulting to `root` (§2, flag group VOL).
fn volume_of(inv: &Invocation) -> &str {
    match inv.flags.value("volume") {
        Some(name) if !name.is_empty() => name,
        _ => "root",
    }
}

/// Names beginning with `_` are reserved for internal use (§2.4).
fn is_internal(name: &str) -> bool {
    name.starts_with('_')
}

/// `ENG-E-0301` for a reserved name.
fn reject_reserved(name: &str) -> Result<(), CtlError> {
    if is_internal(name) {
        return Err(CtlError::new(
            "ENG-E-0301",
            format!("snapshot name '{}' is reserved for internal use", name),
        )
        .ctx("snapshot", JsonValue::s(name)));
    }
    Ok(())
}

/// `ENG-E-0302` for a name already in the catalog.
fn already_exists(name: &str) -> CtlError {
    CtlError::new(
        "ENG-E-0302",
        format!("snapshot '{}' already exists", name),
    )
    .ctx("snapshot", JsonValue::s(name))
}

/// A destructive command without `--yes` is a usage error (§1.6, §6.3).
fn require_yes(ctx: &Ctx, command: &str) -> Result<(), CtlError> {
    if ctx.yes || ctx.dry_run {
        return Ok(());
    }
    Err(CtlError::usage(
        "ENG-E-0008",
        format!("'{}' is destructive and requires --yes", command),
    ))
}

/// The snapshot catalog, or `ENG-E-0303` when the image has none.
fn require_catalog(image: &Image) -> Result<SnapshotCatalog, CtlError> {
    image.snapshot_catalog().ok_or_else(|| {
        CtlError::new("ENG-E-0303", "this image has no snapshots")
            .ctx("image", JsonValue::s(image.path.clone()))
    })
}

/// Every record in the catalog; an image without a catalog yields none.
fn load_records(image: &Image) -> Result<Vec<SnapshotRecord>, CtlError> {
    let catalog = match image.snapshot_catalog() {
        Some(catalog) => catalog,
        None => return Ok(Vec::new()),
    };
    catalog
        .list(&image.dev, &image.container_omap)
        .map_err(|e| CtlError::new("ENG-E-0303", format!("list snapshots: {}", e)))
}

/// One record by name, or `ENG-E-0300`.
fn lookup(
    image: &Image,
    catalog: &SnapshotCatalog,
    name: &str,
) -> Result<SnapshotRecord, CtlError> {
    catalog
        .lookup(&image.dev, &image.container_omap, name)
        .map_err(|e| {
            CtlError::new("ENG-E-0300", format!("snapshot '{}': {}", name, e))
                .ctx("snapshot", JsonValue::s(name))
        })
}

/// The `--to live` pseudo-record, built as `main.rs::run_diff` does — except
/// that the omap comes from the volume record rather than the superblock's
/// legacy mirror, which is stale for any volume but the last one written.
fn live_record(image: &Image, record: &VolumeRecord) -> SnapshotRecord {
    let (omap_root, next_oid) = if record.omap_root != 0 {
        (record.omap_root, record.next_oid)
    } else {
        (image.sb.omap_root, image.sb.next_oid)
    };
    SnapshotRecord {
        name: "live".to_string(),
        created: 0,
        omap_root,
        volume_root: record.inode_tree_root,
        next_oid,
        next_inode_id: record.next_inode_id,
        used_blocks: record.used_blocks,
        volume_id: record.volume_id,
        locked: 0,
    }
}

/// One snapshot record as a `data` object (§3.2 naming rules).
fn record_json(record: &SnapshotRecord) -> JsonValue {
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    push(&mut pairs, "name", JsonValue::s(record.name.clone()));
    push(&mut pairs, "internal", JsonValue::b(is_internal(&record.name)));
    push(&mut pairs, "volume_id", JsonValue::u(record.volume_id));
    JsonValue::push_time(&mut pairs, "created", record.created);
    push(&mut pairs, "used_blocks", JsonValue::u(record.used_blocks));
    JsonValue::push_bytes(
        &mut pairs,
        "used_size",
        record.used_blocks.saturating_mul(BLOCK_BYTES),
    );
    push(&mut pairs, "omap_root", JsonValue::u(record.omap_root));
    push(&mut pairs, "volume_root", JsonValue::u(record.volume_root));
    push(&mut pairs, "next_oid", JsonValue::u(record.next_oid));
    push(
        &mut pairs,
        "next_inode_id",
        JsonValue::u(record.next_inode_id),
    );
    JsonValue::Object(pairs)
}

/// `"added" | "deleted" | "modified"` (§3.2 enumerations).
fn change_str(change: ChangeType) -> &'static str {
    match change {
        ChangeType::Added => "added",
        ChangeType::Deleted => "deleted",
        ChangeType::Modified => "modified",
    }
}

/// `"file" | "directory" | "symlink"` (§3.2 enumerations).
fn type_str(inode_type: InodeType) -> &'static str {
    match inode_type {
        InodeType::File => "file",
        InodeType::Directory => "directory",
        InodeType::Symlink => "symlink",
    }
}

/// A size cell: the human form, or `-` when the side does not exist (§3.4).
fn size_cell(size: Option<u64>) -> String {
    match size {
        Some(size) => human_bytes(size),
        None => "-".to_string(),
    }
}

/// `yes`/`no` for a boolean cell.
fn yes_no(value: bool) -> String {
    if value {
        "yes".to_string()
    } else {
        "no".to_string()
    }
}

/// `"1 snapshot"` / `"3 snapshots"` — the count line of §3.4.
fn count_line(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {}", singular)
    } else {
        format!("{} {}", count, plural)
    }
}

/// Add the §7.4 truncation note when text output was capped.
fn note_truncation(table: &mut Table, total: usize) {
    if total > TEXT_ROW_CAP {
        table.note(format!(
            "{} more rows; use --format json for the full set",
            total - TEXT_ROW_CAP
        ));
    }
}

/// Paths inside a volume are absolute (§2.7, `ENG-E-0601`).
fn require_absolute(path: &str) -> Result<(), CtlError> {
    if path.starts_with('/') {
        return Ok(());
    }
    Err(
        CtlError::usage("ENG-E-0601", format!("path '{}' must be absolute", path))
            .ctx("path", JsonValue::s(path)),
    )
}

/// Split `/a/b/c` into `("/a/b", "c")`, exactly as `main.rs::run_restore` does.
fn split_dest(dest: &str) -> (&str, &str) {
    let trimmed = dest.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => ("/", trimmed.get(1..).unwrap_or("")),
        Some(pos) => (
            trimmed.get(..pos).unwrap_or("/"),
            trimmed.get(pos + 1..).unwrap_or(""),
        ),
        None => ("/", trimmed),
    }
}

/// Resolve the destination parent directory, `ENG-E-0600` when it is missing.
fn resolve_parent(
    image: &Image,
    volume: &Volume,
    omap: &ObjectMap,
    parent_path: &str,
) -> Result<u64, CtlError> {
    if parent_path == "/" {
        return Ok(ROOT_INODE);
    }
    volume
        .resolve_path_with_omap(&image.dev, omap, parent_path)
        .map_err(|e| {
            CtlError::new(
                "ENG-E-0600",
                format!("destination parent '{}': {}", parent_path, e),
            )
            .ctx("path", JsonValue::s(parent_path))
        })
}

/// Unlock an encrypted volume, resolving the passphrase per §1.7. `Ok(None)`
/// for a plaintext volume or for volume-wide mode (the VEK goes into the
/// device); `Ok(Some(vek))` in per-file mode.
fn unlock_if_encrypted(
    ctx: &Ctx,
    inv: &Invocation,
    image: &Image,
    record: &VolumeRecord,
) -> Result<Option<crate::crypto::Vek>, CtlError> {
    if !record.encrypted {
        return Ok(None);
    }
    let pass = secret::resolve_required(ctx, &inv.flags, "", "Passphrase")?;
    image.unlock(record, Some(&pass))
}

/// The legacy single-volume superblock fields that `snapshot_create` reads.
struct LegacyFields {
    volume_root: u64,
    next_inode_id: u64,
    used_blocks: u64,
    omap_root: u64,
    next_oid: u64,
}

impl LegacyFields {
    /// Remember the container's own values before a snapshot is taken.
    fn capture(image: &Image) -> LegacyFields {
        LegacyFields {
            volume_root: image.sb.volume_root,
            next_inode_id: image.sb.next_inode_id,
            used_blocks: image.sb.used_blocks,
            omap_root: image.sb.omap_root,
            next_oid: image.sb.next_oid,
        }
    }

    /// Point the legacy fields at the volume being snapshotted.
    fn install(image: &mut Image, record: &VolumeRecord, omap: &ObjectMap) {
        image.sb.volume_root = record.inode_tree_root;
        image.sb.next_inode_id = record.next_inode_id;
        image.sb.used_blocks = record.used_blocks;
        image.sb.omap_root = omap.root();
        image.sb.next_oid = omap.next_oid();
    }

    /// Put the container's own values back before the commit.
    fn restore(self, image: &mut Image) {
        image.sb.volume_root = self.volume_root;
        image.sb.next_inode_id = self.next_inode_id;
        image.sb.used_blocks = self.used_blocks;
        image.sb.omap_root = self.omap_root;
        image.sb.next_oid = self.next_oid;
    }
}

/// Flush a mutated volume and commit: volume omap first, then the catalog
/// record (which mutates the container omap), then the §4.7 sequence. This is
/// the same order `fuse_fs::EngramFs::checkpoint_body` uses.
pub(super) fn persist_volume(
    image: &mut Image,
    volume: &mut Volume,
    omap: &mut ObjectMap,
) -> Result<(), CtlError> {
    volume.sync_record();
    {
        let Image {
            ref dev,
            ref mut alloc,
            ..
        } = image;
        omap.flush(dev, alloc)
            .map_err(|e| CtlError::new("ENG-E-0106", format!("flush volume omap: {}", e)))?;
    }
    volume.record.omap_root = omap.root();
    volume.record.next_oid = omap.next_oid();
    volume.record.inode_tree_root = volume.inode_tree_root();

    if image.sb.volume_catalog_root != 0 {
        let mut catalog = VolumeCatalog::with_root(image.sb.volume_catalog_root);
        {
            let Image {
                ref dev,
                ref mut alloc,
                ref mut container_omap,
                ..
            } = image;
            catalog
                .update(dev, alloc, container_omap, &volume.record)
                .map_err(|e| {
                    CtlError::new("ENG-E-0204", format!("update volume catalog: {}", e))
                })?;
        }
        image.sb.volume_catalog_root = catalog.root();
    }
    // The legacy single-volume fields are mirrored unconditionally, exactly as
    // `fuse_fs::EngramFs::checkpoint_body` does: `scrub` and the legacy fsck
    // path still read them, and a stale mirror points at a freed tree.
    image.sb.volume_root = volume.inode_tree_root();
    image.sb.next_inode_id = volume.record.next_inode_id;
    image.sb.used_blocks = volume.used_blocks();
    image.sb.omap_root = omap.root();
    image.sb.next_oid = omap.next_oid();
    image.commit(None)
}

// ── Schemas ────────────────────────────────────────────────────────

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    let record = JsonValue::obj(vec![
        ("name", JsonValue::s("string")),
        ("internal", JsonValue::s("bool")),
        ("volume_id", JsonValue::s("u64")),
        ("created_at", JsonValue::s("rfc3339")),
        ("created_at_ns", JsonValue::s("u64")),
        ("used_blocks", JsonValue::s("u64")),
        ("used_size_bytes", JsonValue::s("u64")),
        ("used_size_human", JsonValue::s("string")),
        ("omap_root", JsonValue::s("u64")),
        ("volume_root", JsonValue::s("u64")),
        ("next_oid", JsonValue::s("u64")),
        ("next_inode_id", JsonValue::s("u64")),
    ]);
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    push(&mut pairs, "image", JsonValue::s("string"));
    push(
        &mut pairs,
        "consistency",
        JsonValue::s("enum:stable|point-in-time-unstable"),
    );
    match action {
        "list" => {
            push(&mut pairs, "snapshot_count", JsonValue::s("u64"));
            push(&mut pairs, "internal_count", JsonValue::s("u64"));
            push(&mut pairs, "snapshots", JsonValue::arr(vec![record]));
        }
        "show" => {
            if let JsonValue::Object(record_pairs) = record {
                pairs.extend(record_pairs);
            }
        }
        "space" => {
            push(&mut pairs, "snapshot", JsonValue::s("string"));
            push(&mut pairs, "volume_id", JsonValue::s("u64"));
            push(&mut pairs, "used_blocks", JsonValue::s("u64"));
            push(&mut pairs, "exclusive_blocks", JsonValue::s("u64"));
            push(&mut pairs, "exclusive_size_bytes", JsonValue::s("u64"));
            push(&mut pairs, "exclusive_size_human", JsonValue::s("string"));
            push(&mut pairs, "exclusive_pct", JsonValue::s("f64"));
        }
        "create" => {
            push(&mut pairs, "dry_run", JsonValue::s("bool"));
            push(&mut pairs, "volume", JsonValue::s("string"));
            push(&mut pairs, "planned", JsonValue::s("object"));
            push(&mut pairs, "name", JsonValue::s("string"));
            push(&mut pairs, "created_at", JsonValue::s("rfc3339"));
            push(&mut pairs, "used_blocks", JsonValue::s("u64"));
        }
        "delete" => {
            push(&mut pairs, "dry_run", JsonValue::s("bool"));
            push(&mut pairs, "snapshot", JsonValue::s("string"));
            push(&mut pairs, "planned", JsonValue::s("object"));
            push(&mut pairs, "omap_nodes_freed", JsonValue::s("u64"));
            push(&mut pairs, "data_blocks_freed", JsonValue::s("u64"));
            push(&mut pairs, "total_blocks_freed", JsonValue::s("u64"));
            push(&mut pairs, "freed_size_bytes", JsonValue::s("u64"));
            push(&mut pairs, "freed_size_human", JsonValue::s("string"));
        }
        "diff" => {
            push(&mut pairs, "from", JsonValue::s("string"));
            push(&mut pairs, "to", JsonValue::s("string"));
            push(&mut pairs, "change_count", JsonValue::s("u64"));
            push(&mut pairs, "added_count", JsonValue::s("u64"));
            push(&mut pairs, "deleted_count", JsonValue::s("u64"));
            push(&mut pairs, "modified_count", JsonValue::s("u64"));
            push(
                &mut pairs,
                "changes",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("inode_id", JsonValue::s("u64")),
                    ("name", JsonValue::s("string")),
                    ("change", JsonValue::s("enum:added|deleted|modified")),
                    ("inode_type", JsonValue::s("enum:file|directory|symlink")),
                    ("old_size_bytes", JsonValue::s("u64")),
                    ("old_size_human", JsonValue::s("string")),
                    ("new_size_bytes", JsonValue::s("u64")),
                    ("new_size_human", JsonValue::s("string")),
                ])]),
            );
        }
        "history" => {
            push(&mut pairs, "path", JsonValue::s("string"));
            push(&mut pairs, "snapshots_searched", JsonValue::s("u64"));
            push(&mut pairs, "snapshot_count", JsonValue::s("u64"));
            push(&mut pairs, "snapshots", JsonValue::arr(vec![record]));
        }
        "restore" => {
            push(&mut pairs, "dry_run", JsonValue::s("bool"));
            push(&mut pairs, "snapshot", JsonValue::s("string"));
            push(&mut pairs, "planned", JsonValue::s("object"));
            push(&mut pairs, "source_path", JsonValue::s("string"));
            push(&mut pairs, "source_inode_id", JsonValue::s("u64"));
            push(&mut pairs, "dest_path", JsonValue::s("string"));
            push(&mut pairs, "inode_id", JsonValue::s("u64"));
            push(
                &mut pairs,
                "inode_type",
                JsonValue::s("enum:file|directory|symlink"),
            );
            push(&mut pairs, "size_bytes", JsonValue::s("u64"));
            push(&mut pairs, "size_human", JsonValue::s("string"));
        }
        _ => return None,
    }
    Some(JsonValue::Object(pairs))
}

#[cfg(test)]
#[path = "snapshot_test.rs"]
mod tests;
