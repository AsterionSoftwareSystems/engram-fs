//! Object `health` — verification and repair.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.5 (command registry), §3 (output
//! contracts), §4.3 (fsck/scrub API), §5.9 (the uniform object-module
//! contract), §6 (exit codes), §8 (`ENG-*-04xx` codes), §10.3 (normative
//! text rendering).
//!
//! Rules honoured here:
//!   * `health check` and `health scrub` are read-only: they open the image
//!     with [`image::open_ro`], never take the lock and never commit. The one
//!     file `health scrub` may write is its own `<image>.scrub` sidecar, whose
//!     path is reported in `data.sidecar_path` (§7.1).
//!   * Every `FsckReport`, `FsckRepairReport` and `ScrubReport` field reaches
//!     `data`; nothing the library computed is dropped on the floor.
//!   * fsck's four severities survive verbatim in `data.findings` (§3.2); the
//!     envelope's own diagnostics use the three-level scale, with `critical`
//!     folded into `error` and the original level kept in
//!     `context.fsck_severity`.
//!   * Status derivation (§2.5, §6): any Error/Critical finding — or any
//!     checksum/CIB error — is `error` (exit 2); warnings alone are `warning`
//!     (exit 1); a clean report is `ok`.

use crate::fsck::Severity as FsckSeverity;
use crate::fsck::{self, FsckRepairReport, FsckReport, ScrubReport, ScrubState};

use super::args::{Ctx, Invocation};
use super::diag::{lib, CtlError, Diagnostic, Severity, Status};
use super::image::{self, Image};
use super::json::JsonValue;
use super::secret;
use super::table::{Column, Table};
use super::CmdOutput;

/// Findings reported when `--findings` is not given (§2.5). `0` means "all".
const DEFAULT_FINDINGS: usize = 50;

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "check" => check(ctx, inv),
        "repair" => repair(ctx, inv),
        "scrub" => scrub(ctx, inv),
        "status" => status(ctx, inv),
        // Unreachable by construction: the parser validated the action against
        // COMMANDS before dispatch. Reported rather than panicked (§0.3).
        other => Err(CtlError::usage(
            "ENG-E-0003",
            format!("unknown action '{}' for object 'health'", other),
        )
        .ctx("object", JsonValue::s("health"))
        .ctx("action", JsonValue::s(other))),
    }
}

// ── health check ───────────────────────────────────────────────────

/// `health check <IMAGE>` — the full offline verification pass (§2.5).
fn check(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let limit = inv.flags.usize("findings")?.unwrap_or(DEFAULT_FINDINGS);
    let mut img = image::open_ro(ctx, path)?;
    unlock_all(ctx, &img, inv)?;
    ctx.trace("health check: running offline fsck");
    // Disjoint field borrows: fsck takes the device mutably and the allocator
    // and superblock immutably.
    let report = fsck::fsck(&mut img.dev, &img.alloc, &img.sb);

    let status = report_status(ctx, &report);
    let (findings, truncated) = findings_json(&report, limit);
    let reported = match &findings {
        JsonValue::Array(items) => items.len() as u64,
        _ => 0,
    };
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("image".to_string(), JsonValue::s(img.path.clone())));
    pairs.push(("consistency".to_string(), JsonValue::s(img.consistency())));
    push_report(&mut pairs, &report);
    pairs.push(("findings_truncated".to_string(), JsonValue::b(truncated)));
    pairs.push(("findings_reported".to_string(), JsonValue::u(reported)));
    pairs.push(("findings".to_string(), findings));

    let table = check_table(ctx, path, &report, limit, truncated);
    Ok(CmdOutput::with_status(
        JsonValue::Object(pairs),
        table,
        status,
    ))
}

/// Emit the check diagnostics and derive the envelope status (§2.5, §6).
fn report_status(ctx: &Ctx, report: &FsckReport) -> Status {
    if report.inode_checksums_missing > 0 {
        ctx.warn(
            "ENG-W-0402",
            format!(
                "{} inode(s) carry no per-inode checksum (pre-v4 format)",
                report.inode_checksums_missing
            ),
            None,
        );
    }
    let use_after_free = use_after_free_count(report);
    if use_after_free > 0 {
        ctx.warn(
            "ENG-W-0401",
            format!(
                "{} block(s) are reachable but free in the bitmap (use-after-free)",
                use_after_free
            ),
            None,
        );
    }
    let errors = report.count(FsckSeverity::Error);
    let criticals = report.count(FsckSeverity::Critical);
    let warnings = report.count(FsckSeverity::Warning);
    if !report.is_clean() {
        ctx.diag(
            Diagnostic::new(
                "ENG-E-0400",
                Severity::Error,
                format!("filesystem check found errors: {}", report.summary()),
            )
            .ctx("error_count", JsonValue::u(errors as u64))
            .ctx("critical_count", JsonValue::u(criticals as u64))
            .ctx("warning_count", JsonValue::u(warnings as u64))
            .ctx("fsck_severity", JsonValue::s(worst_fsck_severity(report))),
        );
        return Status::Error;
    }
    if warnings > 0 {
        ctx.warn(
            "ENG-W-0400",
            format!("filesystem check found {} warning(s)", warnings),
            None,
        );
        return Status::Warning;
    }
    ctx.info("ENG-I-0401", "check clean");
    Status::Ok
}

/// Blocks reported as reachable-but-free. `fsck_repair` counts these but never
/// fixes them — marking a possibly-live block allocated is more dangerous than
/// the leak (§4.3).
fn use_after_free_count(report: &FsckReport) -> usize {
    report
        .findings
        .iter()
        .filter(|f| f.category == "bitmap" && f.message.contains("use-after-free"))
        .count()
}

/// The most severe fsck level present, verbatim (§3.2).
fn worst_fsck_severity(report: &FsckReport) -> &'static str {
    if report.count(FsckSeverity::Critical) > 0 {
        "critical"
    } else if report.count(FsckSeverity::Error) > 0 {
        "error"
    } else if report.count(FsckSeverity::Warning) > 0 {
        "warning"
    } else {
        "info"
    }
}

/// `CLEAN` / `WARNING` / `ERROR` — the verdict word of §10.3.
fn verdict(report: &FsckReport) -> &'static str {
    if !report.is_clean() {
        "ERROR"
    } else if report.count(FsckSeverity::Warning) > 0 {
        "WARNING"
    } else {
        "CLEAN"
    }
}

/// fsck severity as its wire string; all four levels are preserved (§3.2).
fn fsck_severity_str(severity: FsckSeverity) -> &'static str {
    match severity {
        FsckSeverity::Info => "info",
        FsckSeverity::Warning => "warning",
        FsckSeverity::Error => "error",
        FsckSeverity::Critical => "critical",
    }
}

/// Every counter of `FsckReport`, in a stable order.
fn push_report(pairs: &mut Vec<(String, JsonValue)>, report: &FsckReport) {
    let criticals = report.count(FsckSeverity::Critical) as u64;
    let errors = report.count(FsckSeverity::Error) as u64;
    let warnings = report.count(FsckSeverity::Warning) as u64;
    let infos = report.count(FsckSeverity::Info) as u64;
    pairs.push(("verdict".to_string(), JsonValue::s(verdict(report))));
    pairs.push(("is_clean".to_string(), JsonValue::b(report.is_clean())));
    pairs.push(("summary".to_string(), JsonValue::s(report.summary())));
    pairs.push((
        "superblock_ok".to_string(),
        JsonValue::b(report.superblock_ok),
    ));
    pairs.push(("has_omap".to_string(), JsonValue::b(report.has_omap)));
    pairs.push(("volume_count".to_string(), JsonValue::u(report.volume_count)));
    pairs.push((
        "volumes_checked".to_string(),
        JsonValue::u(report.volumes_checked),
    ));
    pairs.push((
        "snapshot_count".to_string(),
        JsonValue::u(report.snapshot_count),
    ));
    pairs.push((
        "nodes_checked".to_string(),
        JsonValue::u(report.nodes_checked),
    ));
    pairs.push((
        "inodes_checked".to_string(),
        JsonValue::u(report.inodes_checked),
    ));
    pairs.push((
        "data_blocks_counted".to_string(),
        JsonValue::u(report.data_blocks_counted),
    ));
    pairs.push((
        "total_file_extents".to_string(),
        JsonValue::u(report.total_file_extents),
    ));
    pairs.push((
        "fragmented_file_count".to_string(),
        JsonValue::u(report.fragmented_file_count),
    ));
    pairs.push((
        "refcount_mismatches".to_string(),
        JsonValue::u(report.refcount_mismatches),
    ));
    pairs.push((
        "bitmap_errors".to_string(),
        JsonValue::u(report.bitmap_errors),
    ));
    pairs.push((
        "data_checksum_errors".to_string(),
        JsonValue::u(report.data_checksum_errors),
    ));
    pairs.push((
        "root_checksum_errors".to_string(),
        JsonValue::u(report.root_checksum_errors),
    ));
    pairs.push(("cib_errors".to_string(), JsonValue::u(report.cib_errors)));
    pairs.push((
        "metadata_nodes_verified".to_string(),
        JsonValue::u(report.metadata_nodes_verified),
    ));
    pairs.push((
        "inode_checksums_verified".to_string(),
        JsonValue::u(report.inode_checksums_verified),
    ));
    pairs.push((
        "inode_checksums_missing".to_string(),
        JsonValue::u(report.inode_checksums_missing),
    ));
    pairs.push((
        "finding_count".to_string(),
        JsonValue::u(report.findings.len() as u64),
    ));
    pairs.push(("critical_count".to_string(), JsonValue::u(criticals)));
    pairs.push(("error_count".to_string(), JsonValue::u(errors)));
    pairs.push(("warning_count".to_string(), JsonValue::u(warnings)));
    pairs.push(("info_count".to_string(), JsonValue::u(infos)));
    pairs.push((
        "use_after_free_count".to_string(),
        JsonValue::u(use_after_free_count(report) as u64),
    ));
}

/// The findings array, capped by `--findings` in both formats (§7.4).
/// `limit == 0` means "all". Returns the array and whether it was truncated.
fn findings_json(report: &FsckReport, limit: usize) -> (JsonValue, bool) {
    let total = report.findings.len();
    let take = findings_take(total, limit);
    let items: Vec<JsonValue> = report
        .findings
        .iter()
        .take(take)
        .map(|f| {
            JsonValue::obj(vec![
                ("severity", JsonValue::s(fsck_severity_str(f.severity))),
                ("category", JsonValue::s(f.category)),
                ("message", JsonValue::s(f.message.clone())),
            ])
        })
        .collect();
    (JsonValue::arr(items), take < total)
}

/// How many findings to report given `--findings` (`0` = all).
fn findings_take(total: usize, limit: usize) -> usize {
    if limit == 0 {
        total
    } else {
        limit.min(total)
    }
}

/// A one-line breakdown, e.g. `"3 (2 error, 1 warning)"`.
fn findings_line(report: &FsckReport) -> String {
    let total = report.findings.len();
    let mut parts: Vec<String> = Vec::new();
    for (severity, label) in [
        (FsckSeverity::Critical, "critical"),
        (FsckSeverity::Error, "error"),
        (FsckSeverity::Warning, "warning"),
        (FsckSeverity::Info, "info"),
    ] {
        let count = report.count(severity);
        if count > 0 {
            parts.push(format!("{} {}", count, label));
        }
    }
    if parts.is_empty() {
        format!("{}", total)
    } else {
        format!("{} ({})", total, parts.join(", "))
    }
}

/// The key/value summary block of §10.3, without a title line.
fn summary_block(report: &FsckReport) -> Table {
    let mut table = Table::kv(None);
    table.pair("verdict", verdict(report));
    table.pair("volumes_checked", format!("{}", report.volumes_checked));
    table.pair("inodes_checked", format!("{}", report.inodes_checked));
    table.pair("nodes_checked", format!("{}", report.nodes_checked));
    table.pair(
        "data_blocks_counted",
        format!("{}", report.data_blocks_counted),
    );
    table.pair(
        "refcount_mismatches",
        format!("{}", report.refcount_mismatches),
    );
    table.pair("bitmap_errors", format!("{}", report.bitmap_errors));
    table.pair(
        "data_checksum_errors",
        format!("{}", report.data_checksum_errors),
    );
    table.pair(
        "root_checksum_errors",
        format!("{}", report.root_checksum_errors),
    );
    table.pair("cib_errors", format!("{}", report.cib_errors));
    table.pair(
        "metadata_nodes_verified",
        format!("{}", report.metadata_nodes_verified),
    );
    table.pair(
        "inode_checksums_verified",
        format!("{}", report.inode_checksums_verified),
    );
    table.pair(
        "inode_checksums_missing",
        format!("{}", report.inode_checksums_missing),
    );
    table.pair("findings", findings_line(report));
    table
}

/// §10.3: the summary block, then the findings table. With no findings the
/// summary alone is the payload. The summary is rendered into the table's
/// subtitle so that both shapes appear in one `Table` (§3.4).
fn check_table(ctx: &Ctx, path: &str, report: &FsckReport, limit: usize, truncated: bool) -> Table {
    let title = format!("Health check: {}", path);
    if report.findings.is_empty() {
        let mut table = summary_block(report);
        table.title = Some(title);
        return table;
    }
    let body = summary_block(report).render(ctx.color);
    let mut table = Table::columns(
        Some(&title),
        vec![
            Column::left("SEVERITY"),
            Column::left("CATEGORY"),
            Column::left("MESSAGE"),
        ],
    );
    table.subtitle = Some(body.trim_end_matches('\n').to_string());
    let total = report.findings.len();
    let take = findings_take(total, limit);
    for finding in report.findings.iter().take(take) {
        table.row(vec![
            fsck_severity_str(finding.severity).to_string(),
            finding.category.to_string(),
            finding.message.clone(),
        ]);
    }
    if truncated {
        table.note(format!(
            "{} more finding(s); use --findings 0 or --format json for the full set",
            total.saturating_sub(take)
        ));
    }
    table
}

// ── health repair ──────────────────────────────────────────────────

/// `health repair <IMAGE>` — plan under `--dry-run`, repair with `--yes`.
fn repair(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    require_yes(ctx, "health repair")?;
    if ctx.dry_run {
        return repair_plan(ctx, inv, path);
    }
    let mut img = image::open_rw(ctx, path)?;
    unlock_all(ctx, &img, inv)?;
    ctx.trace("health repair: running fsck and applying repairs");
    // `fsck_repair` flushes the allocator and commits the checkpoint itself
    // (§4.3): no competing commit is built around it.
    let report = fsck::fsck_repair(&mut img.dev, &mut img.alloc, &mut img.sb)
        .map_err(|e| lib("ENG-E-0402", "repair filesystem", e).ctx("image", JsonValue::s(path)))?;
    let post = fsck::fsck(&mut img.dev, &img.alloc, &img.sb);

    let status = repair_status(ctx, &report, &post);
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("image".to_string(), JsonValue::s(img.path.clone())));
    pairs.push(("consistency".to_string(), JsonValue::s(img.consistency())));
    pairs.push(("dry_run".to_string(), JsonValue::b(false)));
    pairs.push((
        "orphans_freed".to_string(),
        JsonValue::u(report.orphans_freed),
    ));
    pairs.push((
        "refcounts_fixed".to_string(),
        JsonValue::u(report.refcounts_fixed),
    ));
    pairs.push((
        "use_after_free_blocks".to_string(),
        JsonValue::u(report.bitmap_fixes),
    ));
    pairs.push((
        "post_repair_clean".to_string(),
        JsonValue::b(report.post_repair_clean),
    ));
    pairs.push((
        "initial_check".to_string(),
        nested_report(&report.initial_report),
    ));
    pairs.push(("post_check".to_string(), nested_report(&post)));

    let mut table = Table::kv(Some(&format!("Health repair: {}", path)));
    table.pair("verdict", verdict(&post));
    table.pair("orphans_freed", format!("{}", report.orphans_freed));
    table.pair("refcounts_fixed", format!("{}", report.refcounts_fixed));
    table.pair("use_after_free_blocks", format!("{}", report.bitmap_fixes));
    table.pair(
        "post_repair_clean",
        if report.post_repair_clean { "yes" } else { "no" },
    );
    table.pair("findings_before", findings_line(&report.initial_report));
    table.pair("findings_after", findings_line(&post));
    Ok(CmdOutput::with_status(
        JsonValue::Object(pairs),
        table,
        status,
    ))
}

/// `health repair --dry-run`: `fsck_repair_plan`, nothing written (§1.5).
fn repair_plan(ctx: &Ctx, inv: &Invocation, path: &str) -> Result<CmdOutput, CtlError> {
    let mut img = image::open_ro(ctx, path)?;
    unlock_all(ctx, &img, inv)?;
    ctx.trace("health repair: computing the repair plan");
    let plan = fsck::fsck_repair_plan(&mut img.dev, &img.alloc, &img.sb);
    if plan.bitmap_fixes > 0 {
        ctx.warn(
            "ENG-W-0401",
            format!(
                "{} block(s) are reachable but free in the bitmap; repair does not fix these",
                plan.bitmap_fixes
            ),
            None,
        );
    }

    let planned = JsonValue::obj(vec![
        ("orphans_freed", JsonValue::u(plan.orphans_freed)),
        ("refcounts_fixed", JsonValue::u(plan.refcounts_fixed)),
        ("use_after_free_blocks", JsonValue::u(plan.bitmap_fixes)),
    ]);
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("image".to_string(), JsonValue::s(img.path.clone())));
    pairs.push(("consistency".to_string(), JsonValue::s(img.consistency())));
    pairs.push(("dry_run".to_string(), JsonValue::b(true)));
    pairs.push(("planned".to_string(), planned));
    pairs.push((
        "initial_check".to_string(),
        nested_report(&plan.initial_report),
    ));

    let mut table = Table::kv(Some(&format!("Health repair (plan): {}", path)));
    table.pair("verdict", verdict(&plan.initial_report));
    table.pair("orphans_freed", format!("{}", plan.orphans_freed));
    table.pair("refcounts_fixed", format!("{}", plan.refcounts_fixed));
    table.pair("use_after_free_blocks", format!("{}", plan.bitmap_fixes));
    table.pair("findings", findings_line(&plan.initial_report));
    // A plan is never a warning (§1.5): the status stays `ok`.
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

/// A whole `FsckReport` as a nested object, findings included in full.
fn nested_report(report: &FsckReport) -> JsonValue {
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    push_report(&mut pairs, report);
    let (findings, _) = findings_json(report, 0);
    pairs.push(("findings".to_string(), findings));
    JsonValue::Object(pairs)
}

/// Exit derivation for `health repair` (§2.5): clean ⇒ 0, warnings only ⇒ 1,
/// errors left behind ⇒ 2.
fn repair_status(ctx: &Ctx, report: &FsckRepairReport, post: &FsckReport) -> Status {
    if report.bitmap_fixes > 0 {
        ctx.warn(
            "ENG-W-0401",
            format!(
                "{} block(s) are reachable but free in the bitmap; not auto-repairable",
                report.bitmap_fixes
            ),
            None,
        );
    }
    if !post.is_clean() {
        ctx.diag(
            Diagnostic::new(
                "ENG-E-0404",
                Severity::Error,
                format!("repair left errors behind: {}", post.summary()),
            )
            .ctx("fsck_severity", JsonValue::s(worst_fsck_severity(post))),
        );
        return Status::Error;
    }
    let warnings = post.count(FsckSeverity::Warning);
    if warnings > 0 {
        ctx.warn(
            "ENG-W-0400",
            format!("{} warning(s) remain after repair", warnings),
            None,
        );
        return Status::Warning;
    }
    ctx.info("ENG-I-0401", "check clean");
    Status::Ok
}

// ── health scrub ───────────────────────────────────────────────────

/// `health scrub <IMAGE>` — data checksum verification (§2.5). The only file
/// written is the `<image>.scrub` sidecar.
fn scrub(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let full = inv.flags.present("full");
    let resume = inv.flags.present("resume");
    let reset = inv.flags.present("reset");
    if full && resume {
        return Err(CtlError::usage(
            "ENG-E-0006",
            "--full and --resume are mutually exclusive",
        ));
    }
    let sidecar = ScrubState::sidecar_for(path);
    let sidecar_display = sidecar.display().to_string();
    if reset {
        match std::fs::remove_file(&sidecar) {
            Ok(()) => ctx.trace("health scrub: removed the scrub sidecar"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(lib("ENG-E-0403", "remove scrub sidecar", e)
                    .ctx("sidecar_path", JsonValue::s(sidecar_display)))
            }
        }
    }
    let state = if resume {
        ScrubState::load(&sidecar).map_err(|e| {
            lib("ENG-E-0403", "load scrub state", e)
                .ctx("sidecar_path", JsonValue::s(sidecar_display.clone()))
        })?
    } else {
        None
    };
    let resumed = state.is_some();
    if resumed {
        ctx.info("ENG-I-0402", "scrub resumed from saved state");
    }

    let mut img = image::open_ro(ctx, path)?;
    unlock_all(ctx, &img, inv)?;
    ctx.trace("health scrub: verifying data checksums");
    let report = fsck::scrub_resumable(&mut img.dev, &img.sb, full, state, Some(sidecar.as_path()));

    let status = scrub_status(ctx, &report);
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("image".to_string(), JsonValue::s(img.path.clone())));
    pairs.push(("consistency".to_string(), JsonValue::s(img.consistency())));
    pairs.push(("full".to_string(), JsonValue::b(full)));
    pairs.push(("resumed".to_string(), JsonValue::b(resumed)));
    pairs.push((
        "sampling_factor".to_string(),
        JsonValue::u(img.sb.sampling_factor),
    ));
    pairs.push((
        "sidecar_path".to_string(),
        JsonValue::s(sidecar_display.clone()),
    ));
    push_scrub(&mut pairs, &report);

    let mut table = Table::kv(Some(&format!("Health scrub: {}", path)));
    table.pair("verdict", scrub_verdict(&report));
    table.pair("full", if full { "yes" } else { "no" });
    table.pair("resumed", if resumed { "yes" } else { "no" });
    table.pair("sampling_factor", format!("{}", img.sb.sampling_factor));
    table.pair("blocks_scanned", format!("{}", report.blocks_scanned));
    table.pair("blocks_verified", format!("{}", report.blocks_verified));
    table.pair("checksum_errors", format!("{}", report.checksum_errors));
    table.pair("affected_inodes", format!("{}", report.affected_inodes));
    table.pair(
        "root_checksum_errors",
        format!("{}", report.root_checksum_errors),
    );
    table.pair("transient_retries", format!("{}", report.transient_retries));
    table.pair(
        "compressed_chunks_verified",
        format!("{}", report.compressed_chunks_verified),
    );
    table.pair(
        "compressed_chunk_errors",
        format!("{}", report.compressed_chunk_errors),
    );
    table.pair(
        "checksum_lookup_errors",
        format!("{}", report.checksum_lookup_errors),
    );
    table.pair("sidecar_path", sidecar_display);
    Ok(CmdOutput::with_status(
        JsonValue::Object(pairs),
        table,
        status,
    ))
}

/// Every `ScrubReport` field.
fn push_scrub(pairs: &mut Vec<(String, JsonValue)>, report: &ScrubReport) {
    pairs.push(("verdict".to_string(), JsonValue::s(scrub_verdict(report))));
    pairs.push(("is_clean".to_string(), JsonValue::b(report.is_clean())));
    pairs.push((
        "blocks_scanned".to_string(),
        JsonValue::u(report.blocks_scanned),
    ));
    pairs.push((
        "blocks_verified".to_string(),
        JsonValue::u(report.blocks_verified),
    ));
    pairs.push((
        "checksum_errors".to_string(),
        JsonValue::u(report.checksum_errors),
    ));
    pairs.push((
        "affected_inodes".to_string(),
        JsonValue::u(report.affected_inodes),
    ));
    pairs.push((
        "root_checksum_errors".to_string(),
        JsonValue::u(report.root_checksum_errors),
    ));
    pairs.push((
        "transient_retries".to_string(),
        JsonValue::u(report.transient_retries),
    ));
    pairs.push((
        "compressed_chunks_verified".to_string(),
        JsonValue::u(report.compressed_chunks_verified),
    ));
    pairs.push((
        "compressed_chunk_errors".to_string(),
        JsonValue::u(report.compressed_chunk_errors),
    ));
    pairs.push((
        "checksum_lookup_errors".to_string(),
        JsonValue::u(report.checksum_lookup_errors),
    ));
}

/// `CLEAN` / `WARNING` / `ERROR` for a scrub run.
fn scrub_verdict(report: &ScrubReport) -> &'static str {
    if !report.is_clean() {
        "ERROR"
    } else if report.transient_retries > 0 {
        "WARNING"
    } else {
        "CLEAN"
    }
}

/// Scrub status derivation (§2.5, §6): checksum errors ⇒ error, transient
/// retries alone ⇒ warning.
fn scrub_status(ctx: &Ctx, report: &ScrubReport) -> Status {
    if !report.is_clean() {
        ctx.diag(
            Diagnostic::new(
                "ENG-E-0401",
                Severity::Error,
                format!(
                    "scrub found {} checksum error(s) on {} inode(s)",
                    report.checksum_errors, report.affected_inodes
                ),
            )
            .ctx("checksum_errors", JsonValue::u(report.checksum_errors))
            .ctx(
                "root_checksum_errors",
                JsonValue::u(report.root_checksum_errors),
            )
            .ctx(
                "compressed_chunk_errors",
                JsonValue::u(report.compressed_chunk_errors),
            )
            .ctx(
                "checksum_lookup_errors",
                JsonValue::u(report.checksum_lookup_errors),
            ),
        );
        return Status::Error;
    }
    if report.transient_retries > 0 {
        ctx.warn(
            "ENG-W-0404",
            format!(
                "{} block(s) needed a re-read to verify",
                report.transient_retries
            ),
            None,
        );
        return Status::Warning;
    }
    Status::Ok
}

// ── health status ──────────────────────────────────────────────────

/// `health status <IMAGE>` — the persisted integrity level (§2.5).
fn status(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let img = image::open_ro(ctx, path)?;
    let level = img.sb.integrity_level;
    let level_name = integrity_level_name(level);
    let sidecar = ScrubState::sidecar_for(path);
    let sidecar_display = sidecar.display().to_string();
    let state = ScrubState::load(&sidecar).map_err(|e| {
        lib("ENG-E-0403", "load scrub state", e)
            .ctx("sidecar_path", JsonValue::s(sidecar_display.clone()))
    })?;

    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("image".to_string(), JsonValue::s(img.path.clone())));
    pairs.push(("consistency".to_string(), JsonValue::s(img.consistency())));
    pairs.push(("version".to_string(), JsonValue::s(img.sb.version_display())));
    pairs.push(("integrity_level".to_string(), JsonValue::u(level as u64)));
    pairs.push((
        "integrity_level_name".to_string(),
        JsonValue::s(level_name),
    ));
    pairs.push((
        "sampling_factor".to_string(),
        JsonValue::u(img.sb.sampling_factor),
    ));
    pairs.push((
        "scrub_sidecar_present".to_string(),
        JsonValue::b(state.is_some()),
    ));
    pairs.push((
        "sidecar_path".to_string(),
        JsonValue::s(sidecar_display.clone()),
    ));
    pairs.push(("scrub".to_string(), scrub_state_json(state.as_ref())));

    let mut table = Table::kv(Some(&format!("Health status: {}", path)));
    table.pair("version", img.sb.version_display());
    table.pair("integrity_level", format!("{} ({})", level, level_name));
    table.pair("sampling_factor", format!("{}", img.sb.sampling_factor));
    match state.as_ref() {
        Some(state) => {
            table.pair("scrub_sidecar", "present");
            table.pair("scrub_complete", if state.complete { "yes" } else { "no" });
            table.pair("scrub_last_inode_id", format!("{}", state.last_inode_id));
            table.pair("scrub_inodes_verified", format!("{}", state.inodes_verified));
            table.pair("scrub_blocks_scanned", format!("{}", state.blocks_scanned));
            table.pair("scrub_blocks_verified", format!("{}", state.blocks_verified));
            table.pair("scrub_checksum_errors", format!("{}", state.checksum_errors));
        }
        None => table.pair("scrub_sidecar", "absent"),
    }

    let status = if level >= 3 {
        ctx.warn(
            "ENG-W-0403",
            "integrity level is ScrubRecommended",
            Some(format!("run `engramctl health scrub {} --full`", path)),
        );
        Status::Warning
    } else {
        Status::Ok
    };
    Ok(CmdOutput::with_status(
        JsonValue::Object(pairs),
        table,
        status,
    ))
}

/// The persisted `sb.integrity_level` as its name (§2.5).
fn integrity_level_name(level: u8) -> &'static str {
    match level {
        0 => "normal",
        1 => "elevated",
        2 => "full",
        3 => "scrub-recommended",
        _ => "unknown",
    }
}

/// The scrub sidecar's contents, or an empty object when there is none.
fn scrub_state_json(state: Option<&ScrubState>) -> JsonValue {
    let state = match state {
        Some(state) => state,
        None => return JsonValue::Object(Vec::new()),
    };
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    pairs.push(("complete".to_string(), JsonValue::b(state.complete)));
    pairs.push((
        "last_inode_id".to_string(),
        JsonValue::u(state.last_inode_id),
    ));
    pairs.push((
        "inodes_verified".to_string(),
        JsonValue::u(state.inodes_verified),
    ));
    pairs.push((
        "blocks_scanned".to_string(),
        JsonValue::u(state.blocks_scanned),
    ));
    pairs.push((
        "blocks_verified".to_string(),
        JsonValue::u(state.blocks_verified),
    ));
    pairs.push((
        "checksum_errors".to_string(),
        JsonValue::u(state.checksum_errors),
    ));
    pairs.push((
        "affected_inodes".to_string(),
        JsonValue::u(state.affected_inodes),
    ));
    JsonValue::push_time(&mut pairs, "started", state.started_ns);
    JsonValue::push_time(&mut pairs, "last_checkpoint", state.last_checkpoint_ns);
    JsonValue::Object(pairs)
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

/// Install the VEK of every encrypted volume so metadata and data read back as
/// plaintext (§4.2). An unencrypted image needs no passphrase and prompts for
/// none.
fn unlock_all(ctx: &Ctx, img: &Image, inv: &Invocation) -> Result<(), CtlError> {
    let volumes = img.volumes()?;
    if !volumes.iter().any(|record| record.encrypted) {
        return Ok(());
    }
    let pass = secret::resolve_required(ctx, &inv.flags, "", "Passphrase")?;
    for record in volumes.iter().filter(|record| record.encrypted) {
        // Volume-wide mode installs the VEK in the device; per-file mode hands
        // it back and the file layer derives per-file keys on read.
        let _ = img.unlock(record, Some(&pass))?;
    }
    Ok(())
}

// ── Schema (§7.7) ──────────────────────────────────────────────────

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    super::args::find_command("health", action)?;
    let value = match action {
        "check" => check_schema(),
        "repair" => JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            (
                "planned",
                JsonValue::obj(vec![
                    ("orphans_freed", JsonValue::s("u64")),
                    ("refcounts_fixed", JsonValue::s("u64")),
                    ("use_after_free_blocks", JsonValue::s("u64")),
                ]),
            ),
            ("orphans_freed", JsonValue::s("u64")),
            ("refcounts_fixed", JsonValue::s("u64")),
            ("use_after_free_blocks", JsonValue::s("u64")),
            ("post_repair_clean", JsonValue::s("bool")),
            ("initial_check", check_schema()),
            ("post_check", check_schema()),
        ]),
        "scrub" => JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("full", JsonValue::s("bool")),
            ("resumed", JsonValue::s("bool")),
            ("sampling_factor", JsonValue::s("u64")),
            ("sidecar_path", JsonValue::s("string")),
            ("verdict", JsonValue::s("enum:CLEAN|WARNING|ERROR")),
            ("is_clean", JsonValue::s("bool")),
            ("blocks_scanned", JsonValue::s("u64")),
            ("blocks_verified", JsonValue::s("u64")),
            ("checksum_errors", JsonValue::s("u64")),
            ("affected_inodes", JsonValue::s("u64")),
            ("root_checksum_errors", JsonValue::s("u64")),
            ("transient_retries", JsonValue::s("u64")),
            ("compressed_chunks_verified", JsonValue::s("u64")),
            ("compressed_chunk_errors", JsonValue::s("u64")),
            ("checksum_lookup_errors", JsonValue::s("u64")),
        ]),
        "status" => JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("version", JsonValue::s("string")),
            ("integrity_level", JsonValue::s("u64")),
            (
                "integrity_level_name",
                JsonValue::s("enum:normal|elevated|full|scrub-recommended"),
            ),
            ("sampling_factor", JsonValue::s("u64")),
            ("scrub_sidecar_present", JsonValue::s("bool")),
            ("sidecar_path", JsonValue::s("string")),
            (
                "scrub",
                JsonValue::obj(vec![
                    ("complete", JsonValue::s("bool")),
                    ("last_inode_id", JsonValue::s("u64")),
                    ("inodes_verified", JsonValue::s("u64")),
                    ("blocks_scanned", JsonValue::s("u64")),
                    ("blocks_verified", JsonValue::s("u64")),
                    ("checksum_errors", JsonValue::s("u64")),
                    ("affected_inodes", JsonValue::s("u64")),
                    ("started_at", JsonValue::s("rfc3339")),
                    ("started_at_ns", JsonValue::s("u64")),
                    ("last_checkpoint_at", JsonValue::s("rfc3339")),
                    ("last_checkpoint_at_ns", JsonValue::s("u64")),
                ]),
            ),
        ]),
        _ => return None,
    };
    Some(value)
}

/// The `data` schema of `health check`, reused by `health repair`.
fn check_schema() -> JsonValue {
    JsonValue::obj(vec![
        ("image", JsonValue::s("string")),
        ("consistency", JsonValue::s("string")),
        ("verdict", JsonValue::s("enum:CLEAN|WARNING|ERROR")),
        ("is_clean", JsonValue::s("bool")),
        ("summary", JsonValue::s("string")),
        ("superblock_ok", JsonValue::s("bool")),
        ("has_omap", JsonValue::s("bool")),
        ("volume_count", JsonValue::s("u64")),
        ("volumes_checked", JsonValue::s("u64")),
        ("snapshot_count", JsonValue::s("u64")),
        ("nodes_checked", JsonValue::s("u64")),
        ("inodes_checked", JsonValue::s("u64")),
        ("data_blocks_counted", JsonValue::s("u64")),
        ("total_file_extents", JsonValue::s("u64")),
        ("fragmented_file_count", JsonValue::s("u64")),
        ("refcount_mismatches", JsonValue::s("u64")),
        ("bitmap_errors", JsonValue::s("u64")),
        ("data_checksum_errors", JsonValue::s("u64")),
        ("root_checksum_errors", JsonValue::s("u64")),
        ("cib_errors", JsonValue::s("u64")),
        ("metadata_nodes_verified", JsonValue::s("u64")),
        ("inode_checksums_verified", JsonValue::s("u64")),
        ("inode_checksums_missing", JsonValue::s("u64")),
        ("finding_count", JsonValue::s("u64")),
        ("critical_count", JsonValue::s("u64")),
        ("error_count", JsonValue::s("u64")),
        ("warning_count", JsonValue::s("u64")),
        ("info_count", JsonValue::s("u64")),
        ("use_after_free_count", JsonValue::s("u64")),
        ("findings_truncated", JsonValue::s("bool")),
        ("findings_reported", JsonValue::s("u64")),
        (
            "findings",
            JsonValue::arr(vec![JsonValue::obj(vec![
                ("severity", JsonValue::s("enum:info|warning|error|critical")),
                ("category", JsonValue::s("string")),
                ("message", JsonValue::s("string")),
            ])]),
        ),
    ])
}

#[cfg(test)]
#[path = "health_test.rs"]
mod tests;
