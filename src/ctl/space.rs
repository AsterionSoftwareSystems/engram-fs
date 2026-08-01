//! Object `space` — capacity, fragmentation, defragmentation and trim.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.6 (command registry), §3 (output
//! contracts), §4.6 (`trim_image`, `defrag_analyze`, `defrag_run`), §5.9 (the
//! uniform object-module contract), §6 (exit codes), §8 (`ENG-*-05xx` codes),
//! §10.4 (normative `space trim --dry-run` shape).
//!
//! Rules honoured here:
//!   * `space usage` and `space defrag --analyze` are read-only: they open the
//!     image with [`image::open_ro`], take no lock and never commit (§7.1).
//!   * `defrag_run` persists and commits internally (§4.6) — no competing
//!     commit is built around it, and the `Image` is dropped without one.
//!   * Every `FragReport`, `DefragVolumeReport` and `TrimReport` field reaches
//!     `data`, including the per-file `results` and `top_fragmented` rows.
//!   * When the backing filesystem has no `PUNCH_HOLE`, `space trim` reports
//!     `reclaimed_bytes: 0` regardless of the block count and warns with
//!     `ENG-W-0502` (§2.6).

use crate::block::BLOCK_SIZE;
use crate::defrag::{DefragVolumeReport, FragReport, DEFAULT_THRESHOLD};
use crate::fuse_fs::{self, TrimReport};
use crate::snapshot;
use crate::volume::VolumeRecord;

use super::args::{Ctx, Invocation};
use super::diag::{lib, CtlError, Status};
use super::image::{self, Image};
use super::json::JsonValue;
use super::secret;
use super::table::{human_bytes, rfc3339_from_ns, Column, Table};
use super::CmdOutput;

/// Text output caps list-style payloads at this many rows (§7.4); JSON is
/// never truncated.
const TEXT_ROW_CAP: usize = 200;

/// Free space below this share of the container raises `ENG-W-0500` (§8).
const LOW_SPACE_PCT: f64 = 10.0;

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "usage" => usage(ctx, inv),
        "defrag" => defrag(ctx, inv),
        "trim" => trim(ctx, inv),
        // Unreachable by construction: the parser validated the action against
        // COMMANDS before dispatch. Reported rather than panicked (§0.3).
        other => Err(CtlError::usage(
            "ENG-E-0003",
            format!("unknown action '{}' for object 'space'", other),
        )
        .ctx("object", JsonValue::s("space"))
        .ctx("action", JsonValue::s(other))),
    }
}

// ── space usage ────────────────────────────────────────────────────

/// `space usage <IMAGE> [--by container|volume|snapshot]` (§2.6).
fn usage(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let by = inv
        .flags
        .choice("by", &["container", "volume", "snapshot"])?
        .unwrap_or("container")
        .to_string();
    let img = image::open_ro(ctx, path)?;

    let block_size = img.sb.block_size as u64;
    let total_blocks = img.sb.block_count;
    let free_blocks = img.alloc.free_count();
    let used_blocks = total_blocks.saturating_sub(free_blocks);
    if low_on_space(free_blocks, total_blocks) {
        ctx.warn(
            "ENG-W-0500",
            format!(
                "free space is {}% of the container",
                super::table::pct_string(free_blocks, total_blocks)
            ),
            None,
        );
    }

    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("image".to_string(), JsonValue::s(img.path.clone())));
    pairs.push(("consistency".to_string(), JsonValue::s(img.consistency())));
    pairs.push(("by".to_string(), JsonValue::s(by.clone())));
    pairs.push((
        "legacy_single_volume".to_string(),
        JsonValue::b(img.legacy_single_volume()),
    ));
    pairs.push(("block_size_bytes".to_string(), JsonValue::u(block_size)));
    pairs.push(("total_blocks".to_string(), JsonValue::u(total_blocks)));
    pairs.push(("used_blocks".to_string(), JsonValue::u(used_blocks)));
    pairs.push(("free_blocks".to_string(), JsonValue::u(free_blocks)));
    pairs.push((
        "used_pct".to_string(),
        JsonValue::pct(used_blocks, total_blocks),
    ));
    pairs.push((
        "free_pct".to_string(),
        JsonValue::pct(free_blocks, total_blocks),
    ));
    JsonValue::push_bytes(&mut pairs, "total_size", bytes_of(total_blocks, block_size));
    JsonValue::push_bytes(&mut pairs, "used_size", bytes_of(used_blocks, block_size));
    JsonValue::push_bytes(&mut pairs, "free_size", bytes_of(free_blocks, block_size));
    pairs.push((
        "shared_block_count".to_string(),
        JsonValue::u(img.alloc.cache_entries() as u64),
    ));
    pairs.push((
        "trim_queue_length".to_string(),
        JsonValue::u(img.alloc.trim_queue_len() as u64),
    ));
    pairs.push((
        "punch_hole_supported".to_string(),
        JsonValue::b(img.dev.trim_supported()),
    ));

    let summary = container_block(&img, total_blocks, used_blocks, free_blocks, block_size);
    match by.as_str() {
        "volume" => {
            let volumes = img.volumes()?;
            if img.legacy_single_volume() {
                ctx.info("ENG-I-0003", "legacy single-volume image");
            }
            pairs.push((
                "volume_count".to_string(),
                JsonValue::u(volumes.len() as u64),
            ));
            pairs.push((
                "volumes".to_string(),
                JsonValue::arr(volumes.iter().map(|r| volume_json(r, block_size)).collect()),
            ));
            let table = volume_table(ctx, path, &summary, &volumes, block_size);
            Ok(CmdOutput::new(JsonValue::Object(pairs), table))
        }
        "snapshot" => {
            let rows = snapshot_rows(ctx, &img)?;
            pairs.push(("snapshot_count".to_string(), JsonValue::u(rows.len() as u64)));
            pairs.push((
                "snapshots".to_string(),
                JsonValue::arr(rows.iter().map(|row| row.to_json(block_size)).collect()),
            ));
            let table = snapshot_table(ctx, path, &summary, &rows);
            Ok(CmdOutput::new(JsonValue::Object(pairs), table))
        }
        _ => {
            let mut table = summary;
            table.title = Some(format!("Space usage: {}", path));
            Ok(CmdOutput::new(JsonValue::Object(pairs), table))
        }
    }
}

/// `blocks * block_size`, saturating rather than wrapping.
fn bytes_of(blocks: u64, block_size: u64) -> u64 {
    blocks.saturating_mul(block_size)
}

/// True when free space is under [`LOW_SPACE_PCT`] of the container.
fn low_on_space(free_blocks: u64, total_blocks: u64) -> bool {
    if total_blocks == 0 {
        return false;
    }
    (free_blocks as f64) * 100.0 / (total_blocks as f64) < LOW_SPACE_PCT
}

/// The container-level key/value block, reused as the subtitle of the volume
/// and snapshot tables.
fn container_block(
    img: &Image,
    total_blocks: u64,
    used_blocks: u64,
    free_blocks: u64,
    block_size: u64,
) -> Table {
    let mut table = Table::kv(None);
    table.pair("block_size_bytes", format!("{}", block_size));
    table.pair("total_blocks", format!("{}", total_blocks));
    table.pair_bytes("total_size", bytes_of(total_blocks, block_size));
    table.pair_pct("used_blocks", used_blocks, total_blocks);
    table.pair_bytes("used_size", bytes_of(used_blocks, block_size));
    table.pair_pct("free_blocks", free_blocks, total_blocks);
    table.pair_bytes("free_size", bytes_of(free_blocks, block_size));
    table.pair(
        "shared_block_count",
        format!("{}", img.alloc.cache_entries()),
    );
    table.pair(
        "trim_queue_length",
        format!("{}", img.alloc.trim_queue_len()),
    );
    table.pair(
        "punch_hole_supported",
        if img.dev.trim_supported() { "yes" } else { "no" },
    );
    table
}

/// Encryption mode as its wire enumeration (§3.2).
fn encryption_mode(record: &VolumeRecord) -> &'static str {
    match record.encryption_mode {
        1 => "volume",
        2 => "per-file",
        _ => "none",
    }
}

/// Blocks still available inside a volume's quota; `None` when unlimited.
fn free_in_quota(record: &VolumeRecord) -> Option<u64> {
    if record.quota_blocks == 0 {
        None
    } else {
        Some(record.quota_blocks.saturating_sub(record.used_blocks))
    }
}

/// One volume row of `--by volume`.
fn volume_json(record: &VolumeRecord, block_size: u64) -> JsonValue {
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("volume_id".to_string(), JsonValue::u(record.volume_id)));
    pairs.push(("name".to_string(), JsonValue::s(record.name.clone())));
    pairs.push(("used_blocks".to_string(), JsonValue::u(record.used_blocks)));
    JsonValue::push_bytes(
        &mut pairs,
        "used_size",
        bytes_of(record.used_blocks, block_size),
    );
    pairs.push(("quota_blocks".to_string(), JsonValue::u(record.quota_blocks)));
    pairs.push((
        "quota_unlimited".to_string(),
        JsonValue::b(record.quota_blocks == 0),
    ));
    pairs.push((
        "reserve_blocks".to_string(),
        JsonValue::u(record.reserve_blocks),
    ));
    pairs.push((
        "free_in_quota_blocks".to_string(),
        JsonValue::u(free_in_quota(record).unwrap_or(0)),
    ));
    pairs.push((
        "quota_used_pct".to_string(),
        JsonValue::pct(record.used_blocks, record.quota_blocks),
    ));
    pairs.push(("encrypted".to_string(), JsonValue::b(record.encrypted)));
    pairs.push((
        "encryption_mode".to_string(),
        JsonValue::s(encryption_mode(record)),
    ));
    JsonValue::Object(pairs)
}

/// `--by volume`: the container block as subtitle, then one row per volume.
fn volume_table(
    ctx: &Ctx,
    path: &str,
    summary: &Table,
    volumes: &[VolumeRecord],
    block_size: u64,
) -> Table {
    let mut table = Table::columns(
        Some(&format!("Space usage: {}", path)),
        vec![
            Column::right("ID"),
            Column::left("NAME"),
            Column::right("USED_BLOCKS"),
            Column::right("USED_SIZE"),
            Column::right("QUOTA_BLOCKS"),
            Column::right("RESERVE_BLOCKS"),
            Column::right("FREE_IN_QUOTA"),
            Column::left("ENCRYPTION"),
        ],
    );
    table.subtitle = Some(subtitle_with_count(
        summary,
        ctx,
        volumes.len(),
        "volume",
        "volumes",
    ));
    for record in volumes.iter().take(TEXT_ROW_CAP) {
        table.row(vec![
            format!("{}", record.volume_id),
            record.name.clone(),
            format!("{}", record.used_blocks),
            human_bytes(bytes_of(record.used_blocks, block_size)),
            format!("{}", record.quota_blocks),
            format!("{}", record.reserve_blocks),
            match free_in_quota(record) {
                Some(free) => format!("{}", free),
                None => "-".to_string(),
            },
            encryption_mode(record).to_string(),
        ]);
    }
    note_truncated(&mut table, volumes.len());
    table.set_empty_message("No volumes.");
    table
}

/// One snapshot's space accounting.
struct SnapshotUsage {
    name: String,
    volume_id: u64,
    created_ns: u64,
    used_blocks: u64,
    exclusive_blocks: u64,
    exclusive_bytes: u64,
}

impl SnapshotUsage {
    fn to_json(&self, block_size: u64) -> JsonValue {
        let mut pairs: Vec<(String, JsonValue)> = Vec::new();
        pairs.push(("name".to_string(), JsonValue::s(self.name.clone())));
        pairs.push(("volume_id".to_string(), JsonValue::u(self.volume_id)));
        pairs.push((
            "internal".to_string(),
            JsonValue::b(self.name.starts_with('_')),
        ));
        JsonValue::push_time(&mut pairs, "created", self.created_ns);
        pairs.push(("used_blocks".to_string(), JsonValue::u(self.used_blocks)));
        JsonValue::push_bytes(
            &mut pairs,
            "used_size",
            bytes_of(self.used_blocks, block_size),
        );
        pairs.push((
            "exclusive_blocks".to_string(),
            JsonValue::u(self.exclusive_blocks),
        ));
        JsonValue::push_bytes(&mut pairs, "exclusive_size", self.exclusive_bytes);
        JsonValue::Object(pairs)
    }
}

/// Exclusive space per snapshot (CONTRACT §9). O(snapshots × blocks).
fn snapshot_rows(ctx: &Ctx, img: &Image) -> Result<Vec<SnapshotUsage>, CtlError> {
    let catalog = match img.snapshot_catalog() {
        Some(catalog) => catalog,
        None => return Ok(Vec::new()),
    };
    let records = catalog
        .list(&img.dev, &img.container_omap)
        .map_err(|e| lib("ENG-E-0303", "list snapshots", e))?;
    let mut rows = Vec::with_capacity(records.len());
    for record in records {
        ctx.trace(&format!(
            "space usage: computing exclusive space for snapshot '{}'",
            record.name
        ));
        let (blocks, bytes) = snapshot::snapshot_exclusive_space(
            &img.dev,
            &img.alloc,
            &catalog,
            &img.container_omap,
            &record.name,
        )
        .map_err(|e| {
            lib("ENG-E-0300", "compute exclusive snapshot space", e)
                .ctx("snapshot", JsonValue::s(record.name.clone()))
        })?;
        rows.push(SnapshotUsage {
            name: record.name,
            volume_id: record.volume_id,
            created_ns: record.created,
            used_blocks: record.used_blocks,
            exclusive_blocks: blocks,
            exclusive_bytes: bytes,
        });
    }
    Ok(rows)
}

/// `--by snapshot`: the container block as subtitle, then one row per snapshot.
fn snapshot_table(ctx: &Ctx, path: &str, summary: &Table, rows: &[SnapshotUsage]) -> Table {
    let mut table = Table::columns(
        Some(&format!("Space usage: {}", path)),
        vec![
            Column::left("NAME"),
            Column::right("VOLUME_ID"),
            Column::right("USED_BLOCKS"),
            Column::right("EXCLUSIVE_BLOCKS"),
            Column::right("EXCLUSIVE_SIZE"),
            Column::left("CREATED_AT"),
        ],
    );
    table.subtitle = Some(subtitle_with_count(
        summary,
        ctx,
        rows.len(),
        "snapshot",
        "snapshots",
    ));
    for row in rows.iter().take(TEXT_ROW_CAP) {
        table.row(vec![
            row.name.clone(),
            format!("{}", row.volume_id),
            format!("{}", row.used_blocks),
            format!("{}", row.exclusive_blocks),
            human_bytes(row.exclusive_bytes),
            rfc3339_from_ns(row.created_ns),
        ]);
    }
    note_truncated(&mut table, rows.len());
    table.note("exclusive space is O(snapshots x blocks); large images take time");
    table.set_empty_message("No snapshots.");
    table
}

/// The container block plus a `N <noun>` count line, as one subtitle string.
fn subtitle_with_count(
    summary: &Table,
    ctx: &Ctx,
    count: usize,
    singular: &str,
    plural: &str,
) -> String {
    let body = summary.render(ctx.color);
    let noun = if count == 1 { singular } else { plural };
    format!("{}\n{} {}", body.trim_end_matches('\n'), count, noun)
}

/// Append the §7.4 truncation note when a text table was capped.
fn note_truncated(table: &mut Table, total: usize) {
    if total > TEXT_ROW_CAP {
        table.note(format!(
            "{} more rows; use --format json for the full set",
            total - TEXT_ROW_CAP
        ));
    }
}

// ── space defrag ───────────────────────────────────────────────────

/// `space defrag <IMAGE>` — analysis (read-only) or a defragmentation run.
fn defrag(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let volume = inv.flags.value("volume").unwrap_or("root").to_string();
    let threshold = inv.flags.usize("threshold")?.unwrap_or(DEFAULT_THRESHOLD);
    if threshold == 0 {
        return Err(
            CtlError::usage("ENG-E-0004", "--threshold: '0' is not an extent count")
                .hint("the smallest useful threshold is 1")
                .ctx("flag", JsonValue::s("threshold")),
        );
    }
    if inv.flags.present("analyze") {
        return defrag_analyze(ctx, inv, path, &volume, threshold);
    }
    require_yes(ctx, "space defrag")?;
    defrag_run(ctx, inv, path, &volume, threshold)
}

/// `space defrag --analyze` — never mutates, therefore never needs `--yes`.
fn defrag_analyze(
    ctx: &Ctx,
    inv: &Invocation,
    path: &str,
    volume: &str,
    threshold: usize,
) -> Result<CmdOutput, CtlError> {
    let img = image::open_ro(ctx, path)?;
    let record = unlock_volume(ctx, &img, inv, volume)?;
    ctx.trace("space defrag: analysing fragmentation");
    let report = fuse_fs::defrag_analyze(&img.dev, &img.sb, &record.name, threshold)
        .map_err(|e| lib("ENG-E-0501", "analyze fragmentation", e))?;

    let status = analyze_status(ctx, &report, threshold);
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("image".to_string(), JsonValue::s(img.path.clone())));
    pairs.push(("consistency".to_string(), JsonValue::s(img.consistency())));
    pairs.push(("volume".to_string(), JsonValue::s(record.name.clone())));
    pairs.push(("volume_id".to_string(), JsonValue::u(record.volume_id)));
    pairs.push(("threshold".to_string(), JsonValue::u(threshold as u64)));
    pairs.push(("analyze".to_string(), JsonValue::b(true)));
    pairs.push(("total_files".to_string(), JsonValue::u(report.total_files)));
    pairs.push((
        "fragmented_files".to_string(),
        JsonValue::u(report.fragmented_files),
    ));
    pairs.push((
        "fragmented_pct".to_string(),
        JsonValue::pct(report.fragmented_files, report.total_files),
    ));
    pairs.push((
        "total_extents".to_string(),
        JsonValue::u(report.total_extents),
    ));
    pairs.push((
        "ideal_extents".to_string(),
        JsonValue::u(report.ideal_extents),
    ));
    pairs.push((
        "excess_extents".to_string(),
        JsonValue::u(report.total_extents.saturating_sub(report.ideal_extents)),
    ));
    pairs.push((
        "compressed_skipped".to_string(),
        JsonValue::u(report.compressed_skipped),
    ));
    pairs.push((
        "top_fragmented_count".to_string(),
        JsonValue::u(report.top_fragmented.len() as u64),
    ));
    pairs.push((
        "top_fragmented".to_string(),
        JsonValue::arr(
            report
                .top_fragmented
                .iter()
                .map(|info| {
                    JsonValue::obj(vec![
                        ("inode_id", JsonValue::u(info.inode_id)),
                        ("total_blocks", JsonValue::u(info.total_blocks)),
                        ("extent_count", JsonValue::u(info.extent_count as u64)),
                        ("is_compressed", JsonValue::b(info.is_compressed)),
                    ])
                })
                .collect(),
        ),
    ));

    let table = analyze_table(ctx, path, &record.name, threshold, &report);
    Ok(CmdOutput::with_status(
        JsonValue::Object(pairs),
        table,
        status,
    ))
}

/// Fragmentation diagnostics and status (§8, `ENG-W-0501` / `ENG-I-0501`).
fn analyze_status(ctx: &Ctx, report: &FragReport, threshold: usize) -> Status {
    if report.compressed_skipped > 0 {
        ctx.warn(
            "ENG-W-0503",
            format!(
                "{} compressed file(s) are excluded from defragmentation",
                report.compressed_skipped
            ),
            None,
        );
    }
    if report.fragmented_files == 0 {
        ctx.info("ENG-I-0501", "no fragmented files found");
        return Status::Ok;
    }
    ctx.warn(
        "ENG-W-0501",
        format!(
            "{} file(s) have {} or more extents",
            report.fragmented_files, threshold
        ),
        None,
    );
    Status::Warning
}

/// The analysis summary block plus the per-file table.
fn analyze_table(
    ctx: &Ctx,
    path: &str,
    volume: &str,
    threshold: usize,
    report: &FragReport,
) -> Table {
    let mut summary = Table::kv(None);
    summary.pair("volume", volume.to_string());
    summary.pair("threshold", format!("{}", threshold));
    summary.pair("total_files", format!("{}", report.total_files));
    summary.pair("fragmented_files", format!("{}", report.fragmented_files));
    summary.pair("total_extents", format!("{}", report.total_extents));
    summary.pair("ideal_extents", format!("{}", report.ideal_extents));
    summary.pair(
        "excess_extents",
        format!("{}", report.total_extents.saturating_sub(report.ideal_extents)),
    );
    summary.pair("compressed_skipped", format!("{}", report.compressed_skipped));

    let title = format!("Fragmentation: {}", path);
    if report.top_fragmented.is_empty() {
        summary.title = Some(title);
        return summary;
    }
    let mut table = Table::columns(
        Some(&title),
        vec![
            Column::right("INODE_ID"),
            Column::right("EXTENT_COUNT"),
            Column::right("TOTAL_BLOCKS"),
            Column::left("COMPRESSED"),
        ],
    );
    table.subtitle = Some(
        summary
            .render(ctx.color)
            .trim_end_matches('\n')
            .to_string(),
    );
    for info in report.top_fragmented.iter().take(TEXT_ROW_CAP) {
        table.row(vec![
            format!("{}", info.inode_id),
            format!("{}", info.extent_count),
            format!("{}", info.total_blocks),
            if info.is_compressed { "yes" } else { "no" }.to_string(),
        ]);
    }
    note_truncated(&mut table, report.top_fragmented.len());
    table
}

/// `space defrag` (without `--analyze`) — plan under `--dry-run`, otherwise
/// rewrite the fragmented files. `defrag_run` commits internally (§4.6).
fn defrag_run(
    ctx: &Ctx,
    inv: &Invocation,
    path: &str,
    volume: &str,
    threshold: usize,
) -> Result<CmdOutput, CtlError> {
    let mut img = image::open_rw(ctx, path)?;
    let record = unlock_volume(ctx, &img, inv, volume)?;
    ctx.trace("space defrag: rewriting fragmented files");
    let report = fuse_fs::defrag_run(
        &mut img.dev,
        &mut img.alloc,
        &mut img.sb,
        &record.name,
        threshold,
        ctx.dry_run,
    )
    .map_err(|e| lib("ENG-E-0501", "defragment volume", e))?;
    // `defrag_run` flushed the omap, updated the catalog and committed the
    // checkpoint itself: the image is dropped without a second commit.

    let status = defrag_status(ctx, &report);
    let moved_bytes = bytes_of(report.total_blocks_moved, BLOCK_SIZE as u64);
    let mut counts: Vec<(String, JsonValue)> = Vec::new();
    counts.push((
        "files_analyzed".to_string(),
        JsonValue::u(report.files_analyzed),
    ));
    counts.push((
        "files_defragged".to_string(),
        JsonValue::u(report.files_defragged),
    ));
    counts.push((
        "files_skipped".to_string(),
        JsonValue::u(report.files_skipped),
    ));
    counts.push((
        "blocks_moved".to_string(),
        JsonValue::u(report.total_blocks_moved),
    ));
    JsonValue::push_bytes(&mut counts, "moved", moved_bytes);
    counts.push((
        "extents_before".to_string(),
        JsonValue::u(report.total_old_extents),
    ));
    counts.push((
        "extents_after".to_string(),
        JsonValue::u(report.total_new_extents),
    ));

    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("image".to_string(), JsonValue::s(img.path.clone())));
    pairs.push(("consistency".to_string(), JsonValue::s(img.consistency())));
    pairs.push(("volume".to_string(), JsonValue::s(record.name.clone())));
    pairs.push(("volume_id".to_string(), JsonValue::u(record.volume_id)));
    pairs.push(("threshold".to_string(), JsonValue::u(threshold as u64)));
    pairs.push(("analyze".to_string(), JsonValue::b(false)));
    pairs.push(("dry_run".to_string(), JsonValue::b(ctx.dry_run)));
    if ctx.dry_run {
        pairs.push(("planned".to_string(), JsonValue::Object(counts)));
    } else {
        pairs.extend(counts);
    }
    pairs.push((
        "results".to_string(),
        JsonValue::arr(
            report
                .results
                .iter()
                .map(|result| {
                    JsonValue::obj(vec![
                        ("inode_id", JsonValue::u(result.inode_id)),
                        ("old_extents", JsonValue::u(result.old_extents as u64)),
                        ("new_extents", JsonValue::u(result.new_extents as u64)),
                        ("blocks_moved", JsonValue::u(result.blocks_moved)),
                        ("skipped", JsonValue::b(result.skipped)),
                        (
                            "reason",
                            match &result.reason {
                                Some(reason) => JsonValue::s(reason.clone()),
                                None => JsonValue::Null,
                            },
                        ),
                    ])
                })
                .collect(),
        ),
    ));

    let title = if ctx.dry_run {
        format!("Defrag (plan): {}", path)
    } else {
        format!("Defrag: {}", path)
    };
    let mut table = Table::kv(Some(&title));
    table.pair("volume", record.name.clone());
    table.pair("threshold", format!("{}", threshold));
    table.pair("files_analyzed", format!("{}", report.files_analyzed));
    table.pair("files_defragged", format!("{}", report.files_defragged));
    table.pair("files_skipped", format!("{}", report.files_skipped));
    table.pair("blocks_moved", format!("{}", report.total_blocks_moved));
    table.pair_bytes("moved_size", moved_bytes);
    table.pair("extents_before", format!("{}", report.total_old_extents));
    table.pair("extents_after", format!("{}", report.total_new_extents));
    Ok(CmdOutput::with_status(
        JsonValue::Object(pairs),
        table,
        status,
    ))
}

/// Defrag diagnostics: files left behind because they cannot be moved (§8).
fn defrag_status(ctx: &Ctx, report: &DefragVolumeReport) -> Status {
    let unmovable = report
        .results
        .iter()
        .filter(|result| {
            result.skipped
                && matches!(
                    result.reason.as_deref(),
                    Some("compressed") | Some("encrypted") | Some("sparse")
                )
        })
        .count();
    if unmovable > 0 {
        ctx.warn(
            "ENG-W-0503",
            format!(
                "{} file(s) were skipped: compressed, encrypted or sparse files are not moved",
                unmovable
            ),
            None,
        );
    }
    Status::Ok
}

// ── space trim ─────────────────────────────────────────────────────

/// `space trim <IMAGE>` — punch holes for the free blocks (§2.6, §10.4).
fn trim(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    require_yes(ctx, "space trim")?;
    let mut img = if ctx.dry_run {
        image::open_ro(ctx, path)?
    } else {
        image::open_rw(ctx, path)?
    };
    unlock_all(ctx, &img, inv)?;

    // Verify before destroying. TRIM punches every block the bitmap calls
    // free — including blocks that fsck classifies as use-after-free
    // (reachable from a live inode, yet marked free). Those are recoverable
    // today; once punched they read as zeroes with no error path anywhere,
    // and the damage is permanent. Refuse and point at `health repair`.
    if !ctx.dry_run {
        let mut probe = img;
        ctx.trace("space trim: verifying the image before punching holes");
        let check = crate::fsck::fsck(&mut probe.dev, &probe.alloc, &probe.sb);
        let uaf = check
            .findings
            .iter()
            .filter(|fi| fi.category == "bitmap" && fi.message.contains("use-after-free"))
            .count();
        img = probe;
        if uaf > 0 && !inv.flags.present("force") {
            return Err(CtlError::new(
                "ENG-E-0503",
                format!(
                    "image has {} block(s) reachable but marked free (use-after-free) — \
                     trimming would zero live data permanently",
                    uaf
                ),
            )
            .hint("run `engramctl health repair <IMAGE> --yes` first, or --force to trim anyway")
            .ctx("use_after_free_blocks", JsonValue::u(uaf as u64)));
        }
    }

    let supported = img.dev.trim_supported();
    ctx.trace("space trim: scanning the bitmap for free runs");
    let report: TrimReport = fuse_fs::trim_image(&img.dev, &img.alloc, ctx.dry_run)
        .map_err(|e| lib("ENG-E-0502", "trim image", e).ctx("image", JsonValue::s(path)))?;
    // No metadata changed: trim only punches holes in the backing file, so no
    // checkpoint is committed.

    // With no PUNCH_HOLE the block count is still reported, but nothing was
    // reclaimed (§2.6).
    let reclaimed = if supported { report.bytes_reclaimed } else { 0 };
    if !supported {
        ctx.warn(
            "ENG-W-0502",
            "backing filesystem does not support PUNCH_HOLE",
            None,
        );
    }

    let mut counts: Vec<(String, JsonValue)> = Vec::new();
    counts.push((
        "blocks_trimmed".to_string(),
        JsonValue::u(report.blocks_trimmed),
    ));
    counts.push((
        "runs_punched".to_string(),
        JsonValue::u(report.runs_punched),
    ));
    counts.push(("reclaimed_bytes".to_string(), JsonValue::u(reclaimed)));
    counts.push((
        "reclaimed_human".to_string(),
        JsonValue::s(human_bytes(reclaimed)),
    ));

    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("image".to_string(), JsonValue::s(img.path.clone())));
    pairs.push(("consistency".to_string(), JsonValue::s(img.consistency())));
    pairs.push(("dry_run".to_string(), JsonValue::b(ctx.dry_run)));
    if ctx.dry_run {
        pairs.push(("planned".to_string(), JsonValue::Object(counts)));
    } else {
        pairs.extend(counts);
    }
    pairs.push((
        "punch_hole_supported".to_string(),
        JsonValue::b(supported),
    ));

    let title = if ctx.dry_run {
        format!("Trim (plan): {}", path)
    } else {
        format!("Trim: {}", path)
    };
    let mut table = Table::kv(Some(&title));
    table.pair("blocks_trimmed", format!("{}", report.blocks_trimmed));
    table.pair("runs_punched", format!("{}", report.runs_punched));
    table.pair_bytes("reclaimed", reclaimed);
    table.pair("punch_hole_supported", if supported { "yes" } else { "no" });
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── Shared helpers ─────────────────────────────────────────────────

/// Re-check the destructive gate (§5.9). The parser rejects the invocation
/// first; this keeps the module correct when it is driven directly.
fn require_yes(ctx: &Ctx, command: &str) -> Result<(), CtlError> {
    if ctx.yes || ctx.dry_run {
        return Ok(());
    }
    Err(CtlError::usage(
        "ENG-E-0008",
        format!("'{}' is destructive and requires --yes", command),
    )
    .hint("rerun with --yes, or with --dry-run to preview"))
}

/// Resolve one volume by name and install its key when it is encrypted.
fn unlock_volume(
    ctx: &Ctx,
    img: &Image,
    inv: &Invocation,
    volume: &str,
) -> Result<VolumeRecord, CtlError> {
    let (record, _omap) = img.volume(volume)?;
    if record.encrypted {
        let pass = secret::resolve_required(ctx, &inv.flags, "", "Passphrase")?;
        let _ = img.unlock(&record, Some(&pass))?;
    }
    Ok(record)
}

/// Install the key of every encrypted volume; used by whole-image commands.
fn unlock_all(ctx: &Ctx, img: &Image, inv: &Invocation) -> Result<(), CtlError> {
    let volumes = img.volumes()?;
    if !volumes.iter().any(|record| record.encrypted) {
        return Ok(());
    }
    let pass = secret::resolve_required(ctx, &inv.flags, "", "Passphrase")?;
    for record in volumes.iter().filter(|record| record.encrypted) {
        let _ = img.unlock(record, Some(&pass))?;
    }
    Ok(())
}

// ── Schema (§7.7) ──────────────────────────────────────────────────

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    super::args::find_command("space", action)?;
    let value = match action {
        "usage" => JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("by", JsonValue::s("enum:container|volume|snapshot")),
            ("legacy_single_volume", JsonValue::s("bool")),
            ("block_size_bytes", JsonValue::s("u64")),
            ("total_blocks", JsonValue::s("u64")),
            ("used_blocks", JsonValue::s("u64")),
            ("free_blocks", JsonValue::s("u64")),
            ("used_pct", JsonValue::s("f64")),
            ("free_pct", JsonValue::s("f64")),
            ("total_size", JsonValue::s("bytes_pair")),
            ("used_size", JsonValue::s("bytes_pair")),
            ("free_size", JsonValue::s("bytes_pair")),
            ("shared_block_count", JsonValue::s("u64")),
            ("trim_queue_length", JsonValue::s("u64")),
            ("punch_hole_supported", JsonValue::s("bool")),
            ("volume_count", JsonValue::s("u64")),
            (
                "volumes",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("volume_id", JsonValue::s("u64")),
                    ("name", JsonValue::s("string")),
                    ("used_blocks", JsonValue::s("u64")),
                    ("used_size", JsonValue::s("bytes_pair")),
                    ("quota_blocks", JsonValue::s("u64")),
                    ("quota_unlimited", JsonValue::s("bool")),
                    ("reserve_blocks", JsonValue::s("u64")),
                    ("free_in_quota_blocks", JsonValue::s("u64")),
                    ("quota_used_pct", JsonValue::s("f64")),
                    ("encrypted", JsonValue::s("bool")),
                    (
                        "encryption_mode",
                        JsonValue::s("enum:none|volume|per-file"),
                    ),
                ])]),
            ),
            ("snapshot_count", JsonValue::s("u64")),
            (
                "snapshots",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("name", JsonValue::s("string")),
                    ("volume_id", JsonValue::s("u64")),
                    ("internal", JsonValue::s("bool")),
                    ("created_at", JsonValue::s("rfc3339")),
                    ("created_at_ns", JsonValue::s("u64")),
                    ("used_blocks", JsonValue::s("u64")),
                    ("used_size", JsonValue::s("bytes_pair")),
                    ("exclusive_blocks", JsonValue::s("u64")),
                    ("exclusive_size", JsonValue::s("bytes_pair")),
                ])]),
            ),
        ]),
        "defrag" => JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("volume_id", JsonValue::s("u64")),
            ("threshold", JsonValue::s("u64")),
            ("analyze", JsonValue::s("bool")),
            ("dry_run", JsonValue::s("bool")),
            ("total_files", JsonValue::s("u64")),
            ("fragmented_files", JsonValue::s("u64")),
            ("fragmented_pct", JsonValue::s("f64")),
            ("total_extents", JsonValue::s("u64")),
            ("ideal_extents", JsonValue::s("u64")),
            ("excess_extents", JsonValue::s("u64")),
            ("compressed_skipped", JsonValue::s("u64")),
            ("top_fragmented_count", JsonValue::s("u64")),
            (
                "top_fragmented",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("inode_id", JsonValue::s("u64")),
                    ("total_blocks", JsonValue::s("u64")),
                    ("extent_count", JsonValue::s("u64")),
                    ("is_compressed", JsonValue::s("bool")),
                ])]),
            ),
            ("files_analyzed", JsonValue::s("u64")),
            ("files_defragged", JsonValue::s("u64")),
            ("files_skipped", JsonValue::s("u64")),
            ("blocks_moved", JsonValue::s("u64")),
            ("moved", JsonValue::s("bytes_pair")),
            ("extents_before", JsonValue::s("u64")),
            ("extents_after", JsonValue::s("u64")),
            (
                "planned",
                JsonValue::obj(vec![
                    ("files_analyzed", JsonValue::s("u64")),
                    ("files_defragged", JsonValue::s("u64")),
                    ("files_skipped", JsonValue::s("u64")),
                    ("blocks_moved", JsonValue::s("u64")),
                    ("moved", JsonValue::s("bytes_pair")),
                    ("extents_before", JsonValue::s("u64")),
                    ("extents_after", JsonValue::s("u64")),
                ]),
            ),
            (
                "results",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("inode_id", JsonValue::s("u64")),
                    ("old_extents", JsonValue::s("u64")),
                    ("new_extents", JsonValue::s("u64")),
                    ("blocks_moved", JsonValue::s("u64")),
                    ("skipped", JsonValue::s("bool")),
                    ("reason", JsonValue::s("string|null")),
                ])]),
            ),
        ]),
        "trim" => JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            (
                "planned",
                JsonValue::obj(vec![
                    ("blocks_trimmed", JsonValue::s("u64")),
                    ("runs_punched", JsonValue::s("u64")),
                    ("reclaimed_bytes", JsonValue::s("u64")),
                    ("reclaimed_human", JsonValue::s("string")),
                ]),
            ),
            ("blocks_trimmed", JsonValue::s("u64")),
            ("runs_punched", JsonValue::s("u64")),
            ("reclaimed_bytes", JsonValue::s("u64")),
            ("reclaimed_human", JsonValue::s("string")),
            ("punch_hole_supported", JsonValue::s("bool")),
        ]),
        _ => return None,
    };
    Some(value)
}

#[cfg(test)]
#[path = "space_test.rs"]
mod tests;
