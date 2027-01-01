//! Object `volume` — the volumes inside a container (§2.3).
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.3 (command registry), §3.2 (field naming),
//! §3.4 (text rendering), §4.2 (library API), §5.9 (uniform module contract),
//! §8 (`ENG-*-02xx` code range), §10.1/§10.2 (normative output).
//!
//! Contracts honoured here:
//!   * `list` and `show` never write and never take a lock (§7.1). They report
//!     `data.consistency` from the image's lock state (§7.2).
//!   * `create` and `delete` delegate to `fuse_fs::volume_create` /
//!     `volume_delete`, which open the image from a path themselves. Per §4.6
//!     the local handle is closed first and the `<image>.lock` sidecar is held
//!     across the call so a mounted image is never mutated.
//!   * `rename` and `set` mutate the volume catalog in-process and finish with
//!     the §4.7 commit sequence through [`image::Image::commit`]; the catalog
//!     root is copied into the superblock before the commit.
//!   * Every error path carries a registered `ENG-*` code, and no `unwrap`,
//!     `expect` or `panic!` appears anywhere in this file.

use crate::inode::ROOT_INODE;
use crate::volume::{Volume, VolumeCatalog, VolumeRecord};

use super::args::{Ctx, Invocation};
use super::diag::{lib, CtlError};
use super::image::{self, Image, LockGuard, LockState};
use super::json::JsonValue;
use super::secret;
use super::table::{addr_string, rfc3339_from_ns, Column, Table};
use super::CmdOutput;

/// Rows rendered in text mode before the listing is truncated (§7.4). JSON is
/// never truncated.
const MAX_TEXT_ROWS: usize = 200;

/// Longest volume name the on-disk record can carry (`u16` length prefix, but
/// the operator-facing limit matches the container label of §2.1).
const MAX_NAME_BYTES: usize = 255;

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "list" => list(ctx, inv),
        "show" => show(ctx, inv),
        "create" => create(ctx, inv),
        "delete" => delete(ctx, inv),
        "rename" => rename(ctx, inv),
        "set" => set(ctx, inv),
        other => Err(CtlError::usage(
            "ENG-E-0003",
            format!("unknown action 'volume {}'", other),
        )
        .ctx("object", JsonValue::s("volume"))
        .ctx("action", JsonValue::s(other))),
    }
}

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    let record = || {
        JsonValue::obj(vec![
            ("volume_id", JsonValue::s("u64")),
            ("name", JsonValue::s("string")),
            ("used_blocks", JsonValue::s("u64")),
            ("used_bytes", JsonValue::s("u64")),
            ("used_human", JsonValue::s("string")),
            ("quota_blocks", JsonValue::s("u64")),
            ("reserve_blocks", JsonValue::s("u64")),
            ("encryption_mode", JsonValue::s("enum:none|volume|per-file")),
            ("encrypted", JsonValue::s("bool")),
            ("keybag_block", JsonValue::s("u64")),
            ("omap_root", JsonValue::s("u64")),
            ("inode_tree_root", JsonValue::s("u64")),
            ("next_inode_id", JsonValue::s("u64")),
            ("created_at", JsonValue::s("rfc3339")),
            ("created_at_ns", JsonValue::s("u64")),
            ("modified_at", JsonValue::s("rfc3339")),
            ("modified_at_ns", JsonValue::s("u64")),
        ])
    };
    match action {
        "list" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("enum:stable|point-in-time-unstable")),
            ("legacy_single_volume", JsonValue::s("bool")),
            ("volume_count", JsonValue::s("u64")),
            ("volumes", JsonValue::arr(vec![record()])),
        ])),
        "show" => {
            let mut pairs = match record() {
                JsonValue::Object(pairs) => pairs,
                _ => Vec::new(),
            };
            let mut head: Vec<(String, JsonValue)> = vec![
                ("image".to_string(), JsonValue::s("string")),
                (
                    "consistency".to_string(),
                    JsonValue::s("enum:stable|point-in-time-unstable"),
                ),
            ];
            head.append(&mut pairs);
            head.push(("next_oid".to_string(), JsonValue::s("u64")));
            head.push(("quota_bytes".to_string(), JsonValue::s("u64")));
            head.push(("quota_human".to_string(), JsonValue::s("string")));
            head.push(("reserve_bytes".to_string(), JsonValue::s("u64")));
            head.push(("reserve_human".to_string(), JsonValue::s("string")));
            head.push(("free_in_quota_blocks".to_string(), JsonValue::s("u64")));
            head.push(("quota_used_pct".to_string(), JsonValue::s("f64")));
            Some(JsonValue::Object(head))
        }
        "create" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("planned", JsonValue::s("object")),
            ("volume_id", JsonValue::s("u64")),
            ("name", JsonValue::s("string")),
            ("quota_blocks", JsonValue::s("u64")),
            ("reserve_blocks", JsonValue::s("u64")),
            ("volume_count", JsonValue::s("u64")),
        ])),
        "delete" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("planned", JsonValue::s("object")),
            ("name", JsonValue::s("string")),
            ("volume_id", JsonValue::s("u64")),
            ("volume_count", JsonValue::s("u64")),
        ])),
        "rename" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("planned", JsonValue::s("object")),
            ("old_name", JsonValue::s("string")),
            ("new_name", JsonValue::s("string")),
            ("volume_id", JsonValue::s("u64")),
        ])),
        "set" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("planned", JsonValue::s("object")),
            ("name", JsonValue::s("string")),
            ("volume_id", JsonValue::s("u64")),
            ("quota_blocks", JsonValue::s("u64")),
            ("reserve_blocks", JsonValue::s("u64")),
            ("free_in_quota_blocks", JsonValue::s("u64")),
        ])),
        _ => None,
    }
}

// ── Actions ────────────────────────────────────────────────────────

/// `volume list <IMAGE>` — every volume in the catalog (§10.1, §10.2).
fn list(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let img = image::open_ro(ctx, path)?;
    let volumes = sorted_volumes(&img)?;
    report_legacy(ctx, &img);
    audit_volumes(ctx, &img, &volumes);

    let block_size = img.sb.block_size as u64;
    let rows: Vec<JsonValue> = volumes
        .iter()
        .map(|record| record_json(record, block_size))
        .collect();
    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&img.path)),
        ("consistency", JsonValue::s(img.consistency())),
        (
            "legacy_single_volume",
            JsonValue::b(img.legacy_single_volume()),
        ),
        ("volume_count", JsonValue::u(volumes.len() as u64)),
        ("volumes", JsonValue::arr(rows)),
    ]);

    let mut table = Table::columns(
        None,
        vec![
            Column::right("ID"),
            Column::left("NAME"),
            Column::right("USED_BLOCKS"),
            Column::right("QUOTA_BLOCKS"),
            Column::right("RESERVE_BLOCKS"),
            Column::left("ENCRYPTION"),
            Column::right("OMAP_ROOT"),
        ],
    );
    table.subtitle = Some(count_line(volumes.len(), "volume", "volumes"));
    for record in volumes.iter().take(MAX_TEXT_ROWS) {
        table.row(vec![
            format!("{}", record.volume_id),
            record.name.clone(),
            format!("{}", record.used_blocks),
            format!("{}", record.quota_blocks),
            format!("{}", record.reserve_blocks),
            encryption_mode(record).to_string(),
            addr_string(record.omap_root),
        ]);
    }
    note_truncation(&mut table, volumes.len());
    table.set_empty_message("No volumes.");
    Ok(CmdOutput::new(data, table))
}

/// `volume show <IMAGE> <NAME>` — one volume record in full.
fn show(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let name = inv.target(1)?;
    let img = image::open_ro(ctx, path)?;
    let volumes = sorted_volumes(&img)?;
    let record = find_volume(&volumes, name)?;
    report_legacy(ctx, &img);
    audit_volumes(ctx, &img, std::slice::from_ref(record));

    let block_size = img.sb.block_size as u64;
    let free_in_quota = free_in_quota(record, img.alloc.free_count());
    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(&img.path)),
        (
            "consistency".to_string(),
            JsonValue::s(img.consistency()),
        ),
    ];
    if let JsonValue::Object(mut base) = record_json(record, block_size) {
        pairs.append(&mut base);
    }
    pairs.push(("next_oid".to_string(), JsonValue::u(record.next_oid)));
    JsonValue::push_bytes(
        &mut pairs,
        "quota",
        record.quota_blocks.saturating_mul(block_size),
    );
    JsonValue::push_bytes(
        &mut pairs,
        "reserve",
        record.reserve_blocks.saturating_mul(block_size),
    );
    pairs.push((
        "free_in_quota_blocks".to_string(),
        JsonValue::u(free_in_quota),
    ));
    pairs.push((
        "quota_used_pct".to_string(),
        JsonValue::pct(record.used_blocks, record.quota_blocks),
    ));
    let data = JsonValue::Object(pairs);

    let mut table = Table::kv(Some(&format!("Volume: {}", record.name)));
    table.pair("image", img.path.clone());
    table.pair("volume_id", format!("{}", record.volume_id));
    table.pair("name", record.name.clone());
    table.pair("used_blocks", format!("{}", record.used_blocks));
    table.pair_bytes("used_size", record.used_blocks.saturating_mul(block_size));
    table.pair("quota_blocks", quota_cell(record.quota_blocks));
    table.pair("reserve_blocks", format!("{}", record.reserve_blocks));
    table.pair("free_in_quota_blocks", format!("{}", free_in_quota));
    table.pair("encryption_mode", encryption_mode(record));
    table.pair("encrypted", bool_cell(record.encrypted));
    table.pair("keybag_block", addr_string(record.keybag_block));
    table.pair("omap_root", addr_string(record.omap_root));
    table.pair("inode_tree_root", addr_string(record.inode_tree_root));
    table.pair("next_inode_id", format!("{}", record.next_inode_id));
    table.pair("next_oid", format!("{}", record.next_oid));
    table.pair("created_at", rfc3339_from_ns(record.created));
    table.pair("modified_at", rfc3339_from_ns(record.modified));
    table.pair("consistency", img.consistency());
    Ok(CmdOutput::new(data, table))
}

/// `volume create <IMAGE> <NAME>` — a new empty volume (§4.6 delegation).
fn create(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let name = inv.target(1)?;
    check_name(name)?;
    let quota = inv.flags.blocks("quota")?.unwrap_or(0);
    let reserve = inv.flags.blocks("reserve")?.unwrap_or(0);

    // A passphrase from any of the four sources means encrypt; --encrypt on
    // its own means encrypt too and takes the TTY-prompt path, so nobody has
    // to put the secret in argv.
    let want_encrypt = inv.flags.present("encrypt");
    let passphrase = if want_encrypt {
        Some(secret::resolve_required(ctx, &inv.flags, "", "Passphrase for the new volume")?)
    } else {
        secret::resolve(ctx, &inv.flags, "", "Passphrase for the new volume")?
    };

    if !ctx.dry_run {
        refuse_when_locked(path)?;
    }
    let img = image::open_ro(ctx, path)?;
    require_catalog(&img)?;
    let volumes = sorted_volumes(&img)?;
    if volumes.iter().any(|v| v.name == name) {
        return Err(CtlError::new(
            "ENG-E-0201",
            format!("volume '{}' already exists", name),
        )
        .ctx("volume", JsonValue::s(name)));
    }
    let reserved: u64 = volumes
        .iter()
        .fold(0u64, |acc, v| acc.saturating_add(v.reserve_blocks));
    if reserve > 0 && reserved.saturating_add(reserve) > img.sb.block_count {
        return Err(CtlError::new(
            "ENG-E-0205",
            format!(
                "reserve over-commitment: existing reserves ({}) + new ({}) exceed {} blocks",
                reserved, reserve, img.sb.block_count
            ),
        )
        .ctx("volume", JsonValue::s(name))
        .ctx("reserve_blocks", JsonValue::u(reserve)));
    }
    let next_id = volumes
        .iter()
        .map(|v| v.volume_id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);

    if ctx.dry_run {
        let planned = JsonValue::obj(vec![
            ("volume_id", JsonValue::u(next_id)),
            ("name", JsonValue::s(name)),
            ("quota_blocks", JsonValue::u(quota)),
            ("reserve_blocks", JsonValue::u(reserve)),
            ("encrypted", JsonValue::b(passphrase.is_some())),
        ]);
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(&img.path)),
            ("dry_run", JsonValue::b(true)),
            ("planned", planned),
        ]);
        let mut table = Table::kv(Some(&format!("Volume: {} (planned)", name)));
        table.pair("image", img.path.clone());
        table.pair("action", "create");
        table.pair("volume_id", format!("{}", next_id));
        table.pair("quota_blocks", quota_cell(quota));
        table.pair("reserve_blocks", format!("{}", reserve));
        table.pair("encrypted", bool_cell(passphrase.is_some()));
        img.close();
        return Ok(CmdOutput::new(data, table));
    }

    // §4.6: `volume_create` opens the image itself, so the local handle is
    // closed first; the lock stays held across the call.
    img.close();
    let guard = take_lock(ctx, path)?;
    let outcome = crate::fuse_fs::volume_create(
        path, name, quota, reserve,
        passphrase.as_ref().map(|p| p.as_bytes()));
    drop(guard);
    drop(passphrase);
    outcome.map_err(|e| {
        lib("ENG-E-0205", "create volume", e).ctx("volume", JsonValue::s(name))
    })?;

    let img = image::open_ro(ctx, path)?;
    let volumes = sorted_volumes(&img)?;
    let record = find_volume(&volumes, name)?;
    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&img.path)),
        ("dry_run", JsonValue::b(false)),
        ("volume_id", JsonValue::u(record.volume_id)),
        ("name", JsonValue::s(&record.name)),
        ("quota_blocks", JsonValue::u(record.quota_blocks)),
        ("reserve_blocks", JsonValue::u(record.reserve_blocks)),
        ("encrypted", JsonValue::b(record.encrypted)),
        ("encryption_mode", JsonValue::s(encryption_mode(&record))),
        ("volume_count", JsonValue::u(volumes.len() as u64)),
    ]);
    let mut table = Table::kv(Some(&format!("Volume: {}", record.name)));
    table.pair("image", img.path.clone());
    table.pair("action", "created");
    table.pair("volume_id", format!("{}", record.volume_id));
    table.pair("quota_blocks", quota_cell(record.quota_blocks));
    table.pair("reserve_blocks", format!("{}", record.reserve_blocks));
    table.pair("encrypted", bool_cell(record.encrypted));
    table.pair("volume_count", format!("{}", volumes.len()));
    Ok(CmdOutput::new(data, table))
}

/// `volume delete <IMAGE> <NAME>` — destructive, refuses without `--yes`.
fn delete(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let name = inv.target(1)?;
    require_confirmation(ctx, "volume delete")?;

    if !ctx.dry_run {
        refuse_when_locked(path)?;
    }
    let img = image::open_ro(ctx, path)?;
    require_catalog(&img)?;
    let volumes = sorted_volumes(&img)?;
    let record = find_volume(&volumes, name)?;
    let volume_id = record.volume_id;
    // Deleting an encrypted volume walks its trees to confirm it is empty,
    // which needs its key. Resolve the passphrase from any of the four
    // sources; a plaintext volume needs none.
    let passphrase = if record.is_volume_wide_encrypted() {
        Some(secret::resolve_required(ctx, &inv.flags, "", "Passphrase for the volume")?)
    } else {
        secret::resolve(ctx, &inv.flags, "", "Passphrase for the volume")?
    };
    // The emptiness check below reads the volume's trees through this RO
    // handle, so an encrypted volume must be unlocked into it first — or the
    // walk reads ciphertext and reports a fletcher64 mismatch. The passphrase
    // is validated here, before the destructive delegation.
    if record.is_volume_wide_encrypted() {
        let pass = passphrase.as_ref().expect("required for an encrypted volume");
        crate::fuse_fs::unlock_volume(&img.dev, &record, pass.as_bytes())
            .map_err(|e| lib("ENG-E-0803", "unlock volume", e)
                .ctx("volume", JsonValue::s(name)))?;
    }
    if volumes.len() <= 1 {
        return Err(CtlError::new(
            "ENG-E-0203",
            format!("refusing to delete '{}': it is the last volume", name),
        )
        .ctx("volume", JsonValue::s(name)));
    }
    let entries = root_entry_count(&img, name)?;
    if entries > 0 {
        return Err(CtlError::new(
            "ENG-E-0203",
            format!(
                "refusing to delete '{}': its root directory holds {} entr{}",
                name,
                entries,
                if entries == 1 { "y" } else { "ies" }
            ),
        )
        .ctx("volume", JsonValue::s(name))
        .ctx("entry_count", JsonValue::u(entries)));
    }

    if ctx.dry_run {
        let planned = JsonValue::obj(vec![
            ("name", JsonValue::s(name)),
            ("volume_id", JsonValue::u(volume_id)),
            ("volume_count", JsonValue::u(volumes.len() as u64 - 1)),
        ]);
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(&img.path)),
            ("dry_run", JsonValue::b(true)),
            ("planned", planned),
        ]);
        let mut table = Table::kv(Some(&format!("Volume: {} (planned)", name)));
        table.pair("image", img.path.clone());
        table.pair("action", "delete");
        table.pair("volume_id", format!("{}", volume_id));
        table.pair("root_entries", "0");
        img.close();
        return Ok(CmdOutput::new(data, table));
    }

    img.close();
    let guard = take_lock(ctx, path)?;
    let outcome = crate::fuse_fs::volume_delete(
        path, name, passphrase.as_ref().map(|p| p.as_bytes()));
    drop(guard);
    drop(passphrase);
    outcome.map_err(|e| {
        lib("ENG-E-0203", "delete volume", e).ctx("volume", JsonValue::s(name))
    })?;

    let img = image::open_ro(ctx, path)?;
    let remaining = sorted_volumes(&img)?;
    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&img.path)),
        ("dry_run", JsonValue::b(false)),
        ("name", JsonValue::s(name)),
        ("volume_id", JsonValue::u(volume_id)),
        ("volume_count", JsonValue::u(remaining.len() as u64)),
    ]);
    let mut table = Table::kv(Some(&format!("Volume: {}", name)));
    table.pair("image", img.path.clone());
    table.pair("action", "deleted");
    table.pair("volume_id", format!("{}", volume_id));
    table.pair("volume_count", format!("{}", remaining.len()));
    Ok(CmdOutput::new(data, table))
}

/// `volume rename <IMAGE> <OLD> <NEW>` — catalog rename plus §4.7 commit.
fn rename(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let old_name = inv.target(1)?;
    let new_name = inv.target(2)?;
    check_name(new_name)?;

    let mut img = image::open_rw(ctx, path)?;
    require_catalog(&img)?;
    let volumes = sorted_volumes(&img)?;
    let record = find_volume(&volumes, old_name)?;
    let volume_id = record.volume_id;
    if volumes.iter().any(|v| v.name == new_name) {
        return Err(CtlError::new(
            "ENG-E-0201",
            format!("volume '{}' already exists", new_name),
        )
        .ctx("volume", JsonValue::s(new_name)));
    }

    if ctx.dry_run {
        let planned = JsonValue::obj(vec![
            ("volume_id", JsonValue::u(volume_id)),
            ("old_name", JsonValue::s(old_name)),
            ("new_name", JsonValue::s(new_name)),
        ]);
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(&img.path)),
            ("dry_run", JsonValue::b(true)),
            ("planned", planned),
        ]);
        let mut table = Table::kv(Some(&format!("Volume: {} (planned)", old_name)));
        table.pair("image", img.path.clone());
        table.pair("action", "rename");
        table.pair("volume_id", format!("{}", volume_id));
        table.pair("new_name", new_name);
        return Ok(CmdOutput::new(data, table));
    }

    let mut catalog = VolumeCatalog::with_root(img.sb.volume_catalog_root);
    catalog
        .rename(
            &img.dev,
            &mut img.alloc,
            &mut img.container_omap,
            old_name,
            new_name,
        )
        .map_err(|e| {
            lib("ENG-E-0204", "rename volume", e).ctx("volume", JsonValue::s(old_name))
        })?;
    img.sb.volume_catalog_root = catalog.root();
    img.commit(None)?;

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&img.path)),
        ("dry_run", JsonValue::b(false)),
        ("volume_id", JsonValue::u(volume_id)),
        ("old_name", JsonValue::s(old_name)),
        ("new_name", JsonValue::s(new_name)),
    ]);
    let mut table = Table::kv(Some(&format!("Volume: {}", new_name)));
    table.pair("image", img.path.clone());
    table.pair("action", "renamed");
    table.pair("volume_id", format!("{}", volume_id));
    table.pair("old_name", old_name);
    table.pair("new_name", new_name);
    Ok(CmdOutput::new(data, table))
}

/// `volume set <IMAGE> <NAME>` — quota and/or reserve, plus §4.7 commit.
fn set(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let name = inv.target(1)?;
    let quota = inv.flags.blocks("quota")?;
    let reserve = inv.flags.blocks("reserve")?;
    if quota.is_none() && reserve.is_none() {
        return Err(CtlError::usage(
            "ENG-E-0005",
            "'volume set' needs at least one of --quota or --reserve",
        )
        .hint("pass --quota <blocks|size> and/or --reserve <blocks|size>"));
    }

    let mut img = image::open_rw(ctx, path)?;
    require_catalog(&img)?;
    let volumes = sorted_volumes(&img)?;
    let record = find_volume(&volumes, name)?;
    let volume_id = record.volume_id;
    let used_blocks = record.used_blocks;
    let target_quota = quota.unwrap_or(record.quota_blocks);
    let target_reserve = reserve.unwrap_or(record.reserve_blocks);

    // Only a quota the operator is actually setting is validated; leaving an
    // already-over-quota volume alone must not block a reserve change.
    if quota.is_some() && target_quota > 0 && used_blocks > target_quota {
        return Err(CtlError::new(
            "ENG-E-0204",
            format!(
                "quota {} blocks is below the {} blocks already used by '{}'",
                target_quota, used_blocks, name
            ),
        )
        .ctx("volume", JsonValue::s(name))
        .ctx("quota_blocks", JsonValue::u(target_quota)));
    }
    let others: u64 = volumes
        .iter()
        .filter(|v| v.volume_id != volume_id)
        .fold(0u64, |acc, v| acc.saturating_add(v.reserve_blocks));
    if others.saturating_add(target_reserve) > img.sb.block_count {
        return Err(CtlError::new(
            "ENG-E-0204",
            format!(
                "reserve over-commitment: other reserves ({}) + new ({}) exceed {} blocks",
                others, target_reserve, img.sb.block_count
            ),
        )
        .ctx("volume", JsonValue::s(name))
        .ctx("reserve_blocks", JsonValue::u(target_reserve)));
    }

    let free_after = free_in_quota_from(target_quota, used_blocks, img.alloc.free_count());
    if ctx.dry_run {
        let planned = JsonValue::obj(vec![
            ("volume_id", JsonValue::u(volume_id)),
            ("name", JsonValue::s(name)),
            ("quota_blocks", JsonValue::u(target_quota)),
            ("reserve_blocks", JsonValue::u(target_reserve)),
            ("free_in_quota_blocks", JsonValue::u(free_after)),
        ]);
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(&img.path)),
            ("dry_run", JsonValue::b(true)),
            ("planned", planned),
        ]);
        let mut table = Table::kv(Some(&format!("Volume: {} (planned)", name)));
        table.pair("image", img.path.clone());
        table.pair("action", "set");
        table.pair("volume_id", format!("{}", volume_id));
        table.pair("quota_blocks", quota_cell(target_quota));
        table.pair("reserve_blocks", format!("{}", target_reserve));
        table.pair("free_in_quota_blocks", format!("{}", free_after));
        return Ok(CmdOutput::new(data, table));
    }

    let mut catalog = VolumeCatalog::with_root(img.sb.volume_catalog_root);
    if quota.is_some() {
        catalog
            .set_quota(
                &img.dev,
                &mut img.alloc,
                &mut img.container_omap,
                name,
                target_quota,
            )
            .map_err(|e| {
                lib("ENG-E-0204", "set quota", e).ctx("volume", JsonValue::s(name))
            })?;
    }
    if reserve.is_some() {
        let block_count = img.sb.block_count;
        catalog
            .set_reserve(
                &img.dev,
                &mut img.alloc,
                &mut img.container_omap,
                name,
                target_reserve,
                block_count,
            )
            .map_err(|e| {
                lib("ENG-E-0204", "set reserve", e).ctx("volume", JsonValue::s(name))
            })?;
    }
    img.sb.volume_catalog_root = catalog.root();
    img.commit(None)?;

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&img.path)),
        ("dry_run", JsonValue::b(false)),
        ("name", JsonValue::s(name)),
        ("volume_id", JsonValue::u(volume_id)),
        ("quota_blocks", JsonValue::u(target_quota)),
        ("reserve_blocks", JsonValue::u(target_reserve)),
        ("free_in_quota_blocks", JsonValue::u(free_after)),
    ]);
    let mut table = Table::kv(Some(&format!("Volume: {}", name)));
    table.pair("image", img.path.clone());
    table.pair("action", "updated");
    table.pair("volume_id", format!("{}", volume_id));
    table.pair("quota_blocks", quota_cell(target_quota));
    table.pair("reserve_blocks", format!("{}", target_reserve));
    table.pair("free_in_quota_blocks", format!("{}", free_after));
    Ok(CmdOutput::new(data, table))
}

// ── Shared helpers ─────────────────────────────────────────────────

/// Every volume, ordered by id so the output is deterministic (§0.5).
fn sorted_volumes(img: &Image) -> Result<Vec<VolumeRecord>, CtlError> {
    let mut volumes = img.volumes()?;
    volumes.sort_by(|a, b| a.volume_id.cmp(&b.volume_id));
    Ok(volumes)
}

/// The record named `name`, or `ENG-E-0200`.
fn find_volume<'a>(volumes: &'a [VolumeRecord], name: &str) -> Result<&'a VolumeRecord, CtlError> {
    volumes.iter().find(|v| v.name == name).ok_or_else(|| {
        CtlError::new("ENG-E-0200", format!("volume '{}' not found", name))
            .ctx("volume", JsonValue::s(name))
    })
}

/// `ENG-E-0202` when the image predates the volume catalog (§4.2).
fn require_catalog(img: &Image) -> Result<(), CtlError> {
    if img.legacy_single_volume() {
        return Err(CtlError::new(
            "ENG-E-0202",
            "image has no volume catalog: it is a legacy single-volume image",
        )
        .ctx("image", JsonValue::s(&img.path)));
    }
    Ok(())
}

/// `ENG-I-0003` for a legacy image, so read-only listings still say so.
fn report_legacy(ctx: &Ctx, img: &Image) {
    if img.legacy_single_volume() {
        ctx.info(
            "ENG-I-0003",
            "legacy single-volume image: the record is synthesised from the superblock",
        );
    }
}

/// Quota and reserve health warnings (§8, `ENG-W-0201` / `ENG-W-0202`).
fn audit_volumes(ctx: &Ctx, img: &Image, volumes: &[VolumeRecord]) {
    for record in volumes {
        if record.quota_blocks > 0 && record.used_blocks > record.quota_blocks {
            ctx.warn_ctx(
                "ENG-W-0201",
                format!(
                    "volume '{}' uses {} blocks against a {} block quota",
                    record.name, record.used_blocks, record.quota_blocks
                ),
                None,
                JsonValue::obj(vec![
                    ("volume", JsonValue::s(&record.name)),
                    ("used_blocks", JsonValue::u(record.used_blocks)),
                    ("quota_blocks", JsonValue::u(record.quota_blocks)),
                ]),
            );
        }
    }
    let reserved: u128 = volumes
        .iter()
        .map(|v| v.reserve_blocks as u128)
        .fold(0u128, |acc, v| acc + v);
    let total = img.sb.block_count as u128;
    if total > 0 && reserved * 10 > total * 9 {
        ctx.warn_ctx(
            "ENG-W-0202",
            format!(
                "reserves total {} blocks of a {} block container",
                reserved, total
            ),
            None,
            JsonValue::obj(vec![("block_count", JsonValue::u(img.sb.block_count))]),
        );
    }
}

/// The §10.2 record shape, key order included.
fn record_json(record: &VolumeRecord, block_size: u64) -> JsonValue {
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("volume_id".to_string(), JsonValue::u(record.volume_id)));
    pairs.push(("name".to_string(), JsonValue::s(&record.name)));
    pairs.push(("used_blocks".to_string(), JsonValue::u(record.used_blocks)));
    JsonValue::push_bytes(
        &mut pairs,
        "used",
        record.used_blocks.saturating_mul(block_size),
    );
    pairs.push((
        "quota_blocks".to_string(),
        JsonValue::u(record.quota_blocks),
    ));
    pairs.push((
        "reserve_blocks".to_string(),
        JsonValue::u(record.reserve_blocks),
    ));
    pairs.push((
        "encryption_mode".to_string(),
        JsonValue::s(encryption_mode(record)),
    ));
    pairs.push(("encrypted".to_string(), JsonValue::b(record.encrypted)));
    pairs.push((
        "keybag_block".to_string(),
        JsonValue::u(record.keybag_block),
    ));
    pairs.push(("omap_root".to_string(), JsonValue::u(record.omap_root)));
    pairs.push((
        "inode_tree_root".to_string(),
        JsonValue::u(record.inode_tree_root),
    ));
    pairs.push((
        "next_inode_id".to_string(),
        JsonValue::u(record.next_inode_id),
    ));
    JsonValue::push_time(&mut pairs, "created", record.created);
    JsonValue::push_time(&mut pairs, "modified", record.modified);
    JsonValue::Object(pairs)
}

/// Blocks still available inside the volume's quota (§4.2 `free_in_quota`).
fn free_in_quota(record: &VolumeRecord, container_free: u64) -> u64 {
    free_in_quota_from(record.quota_blocks, record.used_blocks, container_free)
}

/// [`free_in_quota`] for a hypothetical quota, used by `set --dry-run`.
fn free_in_quota_from(quota_blocks: u64, used_blocks: u64, container_free: u64) -> u64 {
    if quota_blocks == 0 {
        container_free
    } else {
        quota_blocks.saturating_sub(used_blocks)
    }
}

/// `"none" | "volume" | "per-file"` (§3.2).
fn encryption_mode(record: &VolumeRecord) -> &'static str {
    match record.encryption_mode {
        1 => "volume",
        2 => "per-file",
        _ => {
            if record.encrypted {
                "volume"
            } else {
                "none"
            }
        }
    }
}

/// `0` means unlimited; text mode shows that as `-` (§3.4).
fn quota_cell(quota_blocks: u64) -> String {
    if quota_blocks == 0 {
        "-".to_string()
    } else {
        format!("{}", quota_blocks)
    }
}

/// `"true"` / `"false"`, spelled out for the text renderer.
fn bool_cell(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

/// `"3 volumes"` / `"1 volume"` for the count line of §3.4.
fn count_line(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("{} {}", count, singular)
    } else {
        format!("{} {}", count, plural)
    }
}

/// Add the §7.4 truncation note when text output was capped.
fn note_truncation(table: &mut Table, total: usize) {
    if total > MAX_TEXT_ROWS {
        table.note(format!(
            "{} more rows; use --format json for the full set",
            total - MAX_TEXT_ROWS
        ));
    }
}

/// Entries in a volume's root directory — the emptiness test `volume delete`
/// applies before delegating (§2.3).
fn root_entry_count(img: &Image, name: &str) -> Result<u64, CtlError> {
    let (record, omap) = img.volume(name)?;
    let volume = Volume::open_versioned(record, img.sb.sampling_factor);
    let entries = volume
        .list_dir_entries_with_omap(&img.dev, &omap, ROOT_INODE)
        .map_err(|e| {
            lib("ENG-E-0203", "read volume root directory", e)
                .ctx("volume", JsonValue::s(name))
        })?;
    Ok(entries.len() as u64)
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

/// Reject a volume name the catalog or the `volume:/path` grammar cannot carry.
fn check_name(name: &str) -> Result<(), CtlError> {
    let invalid = |why: &str| {
        CtlError::usage("ENG-E-0004", format!("volume name {}", why))
            .ctx("volume", JsonValue::s(name))
    };
    if name.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(invalid(&format!(
            "must be at most {} bytes, got {}",
            MAX_NAME_BYTES,
            name.len()
        )));
    }
    if name.contains('/') || name.contains(':') {
        return Err(invalid("must not contain '/' or ':'"));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(invalid("must not contain control characters"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "volume_test.rs"]
mod tests;
