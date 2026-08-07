//! Object `checkpoint` — transaction boundary control.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.2 (command registry), §4.7 (commit and
//! rollback sequence), §5.9 (uniform object-module contract), §8
//! (`ENG-*-01xx`).
//!
//! Actions: `list` (RO), `show` (RO), `rollback` (M, D).
//!
//! Rules honoured here:
//!   * `list` and `show` open the block device directly and never load the
//!     allocator. `ENG-E-0104`'s remediation hint points at `checkpoint list`,
//!     so the two forensic readers must still answer on an image whose
//!     allocator will not load. They take no lock and write nothing.
//!   * `rollback` reproduces `main.rs::run_checkpoint_rollback` exactly: keep
//!     the current maximum sequence, roll back, bump the sequence so the
//!     rollback outbids every forward checkpoint, reload the allocator (with
//!     CAB and the checksum tree root) from the rolled-back superblock, run
//!     orphan recovery, then commit through the §4.7 sequence.
//!   * `rollback` is destructive: no `--yes`, no action (§1.6). Under
//!     `--dry-run` it verifies the target sequence exists and plans only.

use std::path::Path;

use crate::allocator::Allocator;
use crate::block::{BlockDevice, BLOCK_SIZE};
use crate::checkpoint::{
    checkpoint_list, checkpoint_recover, checkpoint_rollback, recover_orphans,
    CHECKPOINT_AREA_BLOCKS,
};
use crate::fuse_fs;

use super::args::{Ctx, Invocation};
use super::diag::{lib, CtlError};
use super::image::{self, LockState};
use super::json::JsonValue;
use super::table::{addr_string, human_bytes, Column, Table};
use super::CmdOutput;

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "list" => list(ctx, inv),
        "rollback" => rollback(ctx, inv),
        "show" => show(ctx, inv),
        other => Err(CtlError::usage(
            "ENG-E-0003",
            format!("unknown action 'checkpoint {}'", other),
        )
        .ctx("object", JsonValue::s("checkpoint"))
        .ctx("action", JsonValue::s(other))),
    }
}

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    match action {
        "list" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("ring_slots", JsonValue::s("u64")),
            ("checkpoint_count", JsonValue::s("u64")),
            ("active_seq", JsonValue::s("u64")),
            (
                "checkpoints",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("slot", JsonValue::s("u64")),
                    ("seq", JsonValue::s("u64")),
                    ("active", JsonValue::s("bool")),
                ])]),
            ),
        ])),
        "show" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("checkpoint_seq", JsonValue::s("u64")),
            ("slot", JsonValue::s("u64")),
            ("ring_slots", JsonValue::s("u64")),
            ("valid_slot_count", JsonValue::s("u64")),
            ("oldest_seq", JsonValue::s("u64")),
            ("newest_seq", JsonValue::s("u64")),
            ("label", JsonValue::s("string")),
            ("version", JsonValue::s("string")),
            ("block_size_bytes", JsonValue::s("u64")),
            ("block_count", JsonValue::s("u64")),
            ("total_size_bytes", JsonValue::s("u64")),
            ("total_size_human", JsonValue::s("string")),
            ("sampling_factor", JsonValue::s("u64")),
            ("integrity_level_raw", JsonValue::s("u64")),
            ("omap_root", JsonValue::s("u64")),
            ("container_omap_root", JsonValue::s("u64")),
            ("volume_catalog_root", JsonValue::s("u64")),
            ("snapshot_catalog_root", JsonValue::s("u64")),
            ("refcount_tree_root", JsonValue::s("u64")),
            ("checksum_tree_root", JsonValue::s("u64")),
        ])),
        "rollback" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("target_seq", JsonValue::s("u64")),
            ("target_slot", JsonValue::s("u64")),
            ("previous_seq", JsonValue::s("u64")),
            ("new_seq", JsonValue::s("u64")),
            ("orphans_reclaimed", JsonValue::s("u64")),
            ("reclaimed_bytes", JsonValue::s("u64")),
            ("reclaimed_human", JsonValue::s("string")),
            (
                "planned",
                JsonValue::obj(vec![
                    ("target_seq", JsonValue::s("u64")),
                    ("target_slot", JsonValue::s("u64")),
                    ("new_seq", JsonValue::s("u64")),
                ]),
            ),
        ])),
        _ => None,
    }
}

// ── checkpoint list ────────────────────────────────────────────────

/// `checkpoint list <IMAGE>` — every valid slot of the ring, oldest first.
fn list(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let consistency = probe_consistency(ctx, path);
    let mut dev = open_device(path)?;
    let slots =
        checkpoint_list(&mut dev).map_err(|e| lib("ENG-E-0104", "read the checkpoint ring", e))?;
    // `checkpoint_recover` picks the highest valid sequence; the listing
    // already carries it, so naming the active checkpoint costs no extra I/O.
    let active_seq = slots.iter().map(|(_, seq)| *seq).max().unwrap_or(0);

    let entries: Vec<JsonValue> = slots
        .iter()
        .map(|(slot, seq)| {
            JsonValue::obj(vec![
                ("slot", JsonValue::u(*slot)),
                ("seq", JsonValue::u(*seq)),
                ("active", JsonValue::b(*seq == active_seq)),
            ])
        })
        .collect();
    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(path)),
        ("consistency", JsonValue::s(consistency)),
        ("ring_slots", JsonValue::u(CHECKPOINT_AREA_BLOCKS)),
        ("checkpoint_count", JsonValue::u(slots.len() as u64)),
        ("active_seq", JsonValue::u(active_seq)),
        ("checkpoints", JsonValue::arr(entries)),
    ]);

    let mut table = Table::columns(
        None,
        vec![
            Column::right("SLOT"),
            Column::right("SEQ"),
            Column::left("ACTIVE"),
        ],
    );
    table.subtitle = Some(format!("{} {}", slots.len(), plural(slots.len())));
    table.set_empty_message("No checkpoints.");
    for (slot, seq) in &slots {
        table.row(vec![
            format!("{}", slot),
            format!("{}", seq),
            if *seq == active_seq {
                "yes".to_string()
            } else {
                "-".to_string()
            },
        ]);
    }
    if slots.is_empty() {
        ctx.info("ENG-I-0001", "the checkpoint ring holds no valid slot");
    }
    Ok(CmdOutput::new(data, table))
}

/// `"checkpoint"` / `"checkpoints"` for the count line (§3.4).
fn plural(count: usize) -> &'static str {
    if count == 1 {
        "checkpoint"
    } else {
        "checkpoints"
    }
}

// ── checkpoint show ────────────────────────────────────────────────

/// `checkpoint show <IMAGE>` — the checkpoint the image would recover to.
fn show(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let consistency = probe_consistency(ctx, path);
    let mut dev = open_device(path)?;
    let slots =
        checkpoint_list(&mut dev).map_err(|e| lib("ENG-E-0104", "read the checkpoint ring", e))?;
    let sb = checkpoint_recover(&mut dev)
        .map_err(|e| lib("ENG-E-0104", "recover the checkpoint", e))?;

    let oldest = slots.iter().map(|(_, seq)| *seq).min().unwrap_or(0);
    let newest = slots.iter().map(|(_, seq)| *seq).max().unwrap_or(0);
    let slot = sb.checkpoint_seq % CHECKPOINT_AREA_BLOCKS;
    let total_bytes = sb.block_count.saturating_mul(BLOCK_SIZE as u64);

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(path)),
        ("consistency".to_string(), JsonValue::s(consistency)),
        (
            "checkpoint_seq".to_string(),
            JsonValue::u(sb.checkpoint_seq),
        ),
        ("slot".to_string(), JsonValue::u(slot)),
        (
            "ring_slots".to_string(),
            JsonValue::u(CHECKPOINT_AREA_BLOCKS),
        ),
        (
            "valid_slot_count".to_string(),
            JsonValue::u(slots.len() as u64),
        ),
        ("oldest_seq".to_string(), JsonValue::u(oldest)),
        ("newest_seq".to_string(), JsonValue::u(newest)),
        (
            "label".to_string(),
            JsonValue::s(sb.container_label.clone()),
        ),
        ("version".to_string(), JsonValue::s(sb.version_display())),
        (
            "block_size_bytes".to_string(),
            JsonValue::u(sb.block_size as u64),
        ),
        ("block_count".to_string(), JsonValue::u(sb.block_count)),
    ];
    JsonValue::push_bytes(&mut pairs, "total_size", total_bytes);
    pairs.push((
        "sampling_factor".to_string(),
        JsonValue::u(sb.sampling_factor),
    ));
    pairs.push((
        "integrity_level_raw".to_string(),
        JsonValue::u(sb.integrity_level as u64),
    ));
    let roots: [(&'static str, u64); 6] = [
        ("omap_root", sb.omap_root),
        ("container_omap_root", sb.container_omap_root),
        ("volume_catalog_root", sb.volume_catalog_root),
        ("snapshot_catalog_root", sb.snapshot_catalog_root),
        ("refcount_tree_root", sb.refcount_tree_root),
        ("checksum_tree_root", sb.checksum_tree_root),
    ];
    for (key, value) in roots {
        pairs.push((key.to_string(), JsonValue::u(value)));
    }

    let mut table = Table::kv(Some(&format!("Checkpoint: {}", path)));
    table.pair("checkpoint_seq", format!("{}", sb.checkpoint_seq));
    table.pair("slot", format!("{}", slot));
    table.pair("ring_slots", format!("{}", CHECKPOINT_AREA_BLOCKS));
    table.pair("valid_slot_count", format!("{}", slots.len()));
    table.pair("oldest_seq", format!("{}", oldest));
    table.pair("newest_seq", format!("{}", newest));
    table.pair(
        "label",
        if sb.container_label.is_empty() {
            "-".to_string()
        } else {
            sb.container_label.clone()
        },
    );
    table.pair("version", sb.version_display());
    table.pair("block_size_bytes", format!("{}", sb.block_size));
    table.pair("block_count", format!("{}", sb.block_count));
    table.pair("total_size", human_bytes(total_bytes));
    table.pair("sampling_factor", format!("{}", sb.sampling_factor));
    for (key, value) in roots {
        table.pair(key, addr_string(value));
    }
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── checkpoint rollback ────────────────────────────────────────────

/// `checkpoint rollback <IMAGE> <SEQ>` — restore a previous checkpoint and
/// commit it as the newest one (§2.2, §4.7). Destructive.
fn rollback(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let raw_seq = inv.target(1)?;
    let target_seq: u64 = raw_seq.trim().parse().map_err(|_| {
        CtlError::usage(
            "ENG-E-0004",
            format!("<SEQ>: '{}' is not an unsigned integer", raw_seq),
        )
        .ctx("seq", JsonValue::s(raw_seq))
    })?;
    if !ctx.yes && !ctx.dry_run {
        return Err(CtlError::usage(
            "ENG-E-0008",
            "checkpoint rollback discards every state newer than the target",
        )
        .hint("rerun with --yes, or with --dry-run to preview")
        .ctx("image", JsonValue::s(path)));
    }

    // Under --dry-run `open_rw` degrades to a read-only open and takes no
    // lock (§1.5, §9.1).
    let mut image = image::open_rw(ctx, path)?;
    let previous_seq = image.sb.checkpoint_seq;
    let target_slot = target_seq % CHECKPOINT_AREA_BLOCKS;
    let target_sb = checkpoint_rollback(&mut image.dev, target_seq).map_err(|e| {
        lib("ENG-E-0105", "select the target checkpoint", e).ctx("seq", JsonValue::u(target_seq))
    })?;
    // `checkpoint_commit` increments the sequence it is handed, and the
    // rollback must outbid every forward checkpoint (§4.7).
    let new_seq = target_sb.checkpoint_seq.max(previous_seq).saturating_add(1);

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(path)),
        ("dry_run".to_string(), JsonValue::b(ctx.dry_run)),
        ("target_seq".to_string(), JsonValue::u(target_seq)),
        ("target_slot".to_string(), JsonValue::u(target_slot)),
        ("previous_seq".to_string(), JsonValue::u(previous_seq)),
        ("new_seq".to_string(), JsonValue::u(new_seq)),
    ];

    if ctx.dry_run {
        pairs.push((
            "planned".to_string(),
            JsonValue::obj(vec![
                ("target_seq", JsonValue::u(target_seq)),
                ("target_slot", JsonValue::u(target_slot)),
                ("new_seq", JsonValue::u(new_seq)),
            ]),
        ));
        let mut table = rollback_table(path, target_seq, target_slot, previous_seq, new_seq);
        table.pair("dry_run", "yes");
        table.note("orphan recovery is not simulated; it runs on the real rollback");
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    // The bitmap still describes the pre-rollback state: reload the allocator
    // from the rolled-back superblock, then reclaim what the discarded state
    // had allocated (§4.7).
    let mut sb = target_sb;
    sb.checkpoint_seq = sb.checkpoint_seq.max(previous_seq);
    let mut alloc = Allocator::load(
        &mut image.dev,
        sb.checkpoint_seq,
        sb.bitmap_start,
        sb.refcount_tree_root,
        sb.block_count,
        sb.cib_start,
    )
    .map_err(|e| lib("ENG-E-0500", "load allocator", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc
            .load_cab(&mut image.dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| lib("ENG-E-0500", "load CAB", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    let recovery = recover_orphans(&mut image.dev, &mut alloc, &sb)
        .map_err(|e| lib("ENG-E-0104", "orphan recovery", e))?;
    for u in &recovery.unwalked {
        ctx.warn("ENG-W-0104", format!(
            "orphan recovery freed nothing: could not walk {} — its blocks stay allocated", u),
            None);
    }

    image.sb = sb;
    image.alloc = alloc;
    image.container_omap = fuse_fs::load_container_omap(&image.sb);
    image.commit(None)?;
    let committed_seq = image.sb.checkpoint_seq;

    if let Some(entry) = pairs.iter_mut().find(|p| p.0 == "new_seq") {
        entry.1 = JsonValue::u(committed_seq);
    }
    pairs.push((
        "orphans_reclaimed".to_string(),
        JsonValue::u(recovery.blocks_reclaimed),
    ));
    JsonValue::push_bytes(&mut pairs, "reclaimed", recovery.bytes_freed);

    let mut table = rollback_table(path, target_seq, target_slot, previous_seq, committed_seq);
    table.pair("orphans_reclaimed", format!("{}", recovery.blocks_reclaimed));
    table.pair("reclaimed", human_bytes(recovery.bytes_freed));

    if recovery.blocks_reclaimed > 0 {
        ctx.warn(
            "ENG-W-0102",
            format!(
                "rollback reclaimed {} orphan block(s)",
                recovery.blocks_reclaimed
            ),
            None,
        );
    }
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

/// The key/value block shared by the planned and the executed rollback.
fn rollback_table(
    path: &str,
    target_seq: u64,
    target_slot: u64,
    previous_seq: u64,
    new_seq: u64,
) -> Table {
    let mut table = Table::kv(Some(&format!("Checkpoint rollback: {}", path)));
    table.pair("target_seq", format!("{}", target_seq));
    table.pair("target_slot", format!("{}", target_slot));
    table.pair("previous_seq", format!("{}", previous_seq));
    table.pair("new_seq", format!("{}", new_seq));
    table
}

// ── shared helpers ─────────────────────────────────────────────────

/// Open the block device for a forensic reader: no checkpoint recovery, no
/// allocator, no lock (§2.2).
fn open_device(path: &str) -> Result<BlockDevice, CtlError> {
    BlockDevice::open(Path::new(path))
        .map_err(|e| lib("ENG-E-0100", "open image", e).ctx("image", JsonValue::s(path)))
}

/// Lock probe for the paths that open the block device directly: warns
/// `ENG-W-0901` when a live process holds the image, and reports the §7.2
/// consistency caveat.
fn probe_consistency(ctx: &Ctx, path: &str) -> &'static str {
    match image::lock_state(path) {
        LockState::Held(pid) => {
            ctx.warn(
                "ENG-W-0901",
                format!(
                    "image is locked by live PID {}; results are point-in-time",
                    pid
                ),
                None,
            );
            "point-in-time-unstable"
        }
        _ => "stable",
    }
}

#[cfg(test)]
#[path = "checkpoint_test.rs"]
mod tests;
