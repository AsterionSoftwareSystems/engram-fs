//! Object `diag` — support data and the diagnostic registry (§2.11).
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.11 (registry), §3.1 (envelope), §5.9
//! (uniform object-module contract), §8 (`ENG-*-10xx` codes).
//!
//! `diag collect` is the one command whose `data` is a composition of other
//! commands' `data` objects, keyed by `"<object>_<action>"`. It gets there by
//! dispatching those commands for real, each with its own context, so a
//! section can never drift from the command it mirrors. A section that fails
//! is reported in place and in `sections_failed` — collecting support data
//! must not stop at the first unreadable structure.
//!
//! `diag bundle` writes the same content to a plain directory: one JSON
//! envelope per section, a `manifest.json`, and the concatenated text
//! rendering in `report.txt`. There is no archive format — the crate has no
//! tar dependency and will not grow one (§0.1).

use std::path::{Path, PathBuf};

use super::args::{Ctx, Flags, Format, Invocation};
use super::diag::{lib, CodeEntry, CtlError, Diagnostic, Severity, Status, REGISTRY};
use super::json::{self, JsonValue};
use super::secret;
use super::table::{rfc3339_now, Column, Table};
use super::{CmdOutput, ENVELOPE_VERSION, SPEC_VERSION};

/// Sub-version letter index this build writes (`Superblock::new`): 8 ⇒ `"8h"`.
use crate::superblock::CURRENT_SUB_VERSION;
/// The `report.txt` section separator.
const RULE: &str = "--------------------------------------------------------------";

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "bundle" => bundle(ctx, inv),
        "codes" => codes(ctx, inv),
        "collect" => collect(ctx, inv),
        "version" => version(ctx, inv),
        other => Err(
            CtlError::usage("ENG-E-0003", format!("unknown action 'diag {}'", other))
                .ctx("action", JsonValue::s(other)),
        ),
    }
}

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    match action {
        "bundle" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("output", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("include_scrub", JsonValue::s("bool")),
            ("section_count", JsonValue::s("u64")),
            ("sections_ok", JsonValue::s("u64")),
            (
                "sections_failed",
                JsonValue::arr(vec![JsonValue::s("string")]),
            ),
            ("files", JsonValue::arr(vec![JsonValue::s("string")])),
        ])),
        "codes" => Some(JsonValue::obj(vec![
            ("code_count", JsonValue::s("u64")),
            (
                "codes",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("code", JsonValue::s("string")),
                    ("severity", JsonValue::s("enum:info|warning|error")),
                    ("subsystem", JsonValue::s("string")),
                    ("title", JsonValue::s("string")),
                    ("hint", JsonValue::s("string")),
                ])]),
            ),
        ])),
        "collect" => {
            let mut pairs: Vec<(&str, JsonValue)> = vec![
                ("image", JsonValue::s("string")),
                ("collected_at", JsonValue::s("rfc3339")),
                ("include_scrub", JsonValue::s("bool")),
                ("section_count", JsonValue::s("u64")),
                ("sections_ok", JsonValue::s("u64")),
                (
                    "sections_failed",
                    JsonValue::arr(vec![JsonValue::s("string")]),
                ),
            ];
            for section in section_plan(true) {
                pairs.push((section.key, JsonValue::s("object")));
            }
            Some(JsonValue::obj(pairs))
        }
        "version" => Some(JsonValue::obj(vec![
            ("spec_version", JsonValue::s("string")),
            ("envelope_version", JsonValue::s("string")),
            ("crate_version", JsonValue::s("string")),
            ("superblock_version", JsonValue::s("u64")),
            ("sub_version", JsonValue::s("string")),
            ("stream_format_version", JsonValue::s("u64")),
        ])),
        _ => None,
    }
}

// ── the section plan ───────────────────────────────────────────────

/// One collected section: the command it mirrors and where it lands.
struct SectionSpec {
    object: &'static str,
    action: &'static str,
    /// `data` key and file stem, `"<object>_<action>"` (§2.11).
    key: &'static str,
    /// Extra command flags this section needs.
    flags: &'static [(&'static str, &'static str)],
    /// Whether the section accepts the invocation's passphrase source.
    wants_pass: bool,
}

/// The fixed, ordered section list of §2.11. `include_scrub` appends the
/// sampled scrub.
fn section_plan(include_scrub: bool) -> Vec<SectionSpec> {
    let mut plan = vec![
        SectionSpec {
            object: "container",
            action: "show",
            key: "container_show",
            flags: &[],
            wants_pass: true,
        },
        SectionSpec {
            object: "volume",
            action: "list",
            key: "volume_list",
            flags: &[],
            wants_pass: false,
        },
        SectionSpec {
            object: "snapshot",
            action: "list",
            key: "snapshot_list",
            flags: &[],
            wants_pass: false,
        },
        SectionSpec {
            object: "space",
            action: "usage",
            key: "space_usage",
            flags: &[("by", "volume")],
            wants_pass: false,
        },
        SectionSpec {
            object: "health",
            action: "check",
            key: "health_check",
            flags: &[],
            wants_pass: true,
        },
        SectionSpec {
            object: "key",
            action: "status",
            key: "key_status",
            flags: &[],
            wants_pass: false,
        },
        SectionSpec {
            object: "checkpoint",
            action: "list",
            key: "checkpoint_list",
            flags: &[],
            wants_pass: false,
        },
    ];
    if include_scrub {
        plan.push(SectionSpec {
            object: "health",
            action: "scrub",
            key: "health_scrub",
            flags: &[],
            wants_pass: true,
        });
    }
    plan
}

/// The outcome of running one section.
struct SectionResult {
    key: &'static str,
    command: String,
    status: Status,
    data: JsonValue,
    text: String,
    failure: Option<CtlError>,
}

impl SectionResult {
    /// True when the section was collected.
    fn collected(&self) -> bool {
        self.failure.is_none()
    }

    /// The `data` value this section contributes.
    fn value(&self) -> JsonValue {
        match &self.failure {
            None => self.data.clone(),
            Some(err) => JsonValue::obj(vec![
                ("failed", JsonValue::b(true)),
                ("code", JsonValue::s(err.code)),
                ("message", JsonValue::s(err.message.clone())),
            ]),
        }
    }
}

/// Run one section by dispatching the command it mirrors.
fn run_section(
    ctx: &Ctx,
    spec: &SectionSpec,
    image: &str,
    pass: &[(String, Option<String>)],
) -> SectionResult {
    let command = format!("{} {}", spec.object, spec.action);
    let mut entries: Vec<(String, Option<String>)> = spec
        .flags
        .iter()
        .map(|(name, value)| (name.to_string(), Some(value.to_string())))
        .collect();
    if spec.wants_pass {
        entries.extend(pass.iter().cloned());
    }
    let invocation = match Invocation::new(
        spec.object,
        spec.action,
        vec![image.to_string()],
        Flags::from_pairs(entries),
    ) {
        Some(invocation) => invocation,
        None => {
            return SectionResult {
                key: spec.key,
                command: command.clone(),
                status: Status::Error,
                data: JsonValue::Object(Vec::new()),
                text: String::new(),
                failure: Some(CtlError::new(
                    "ENG-E-0002",
                    format!("'{}' is not a known command", command),
                )),
            };
        }
    };

    // Each section gets its own context: its diagnostics belong to it, not to
    // the collection, and JSON keeps every listing untruncated (§7.4).
    let mut section_ctx = Ctx::new(&command, Format::Json);
    section_ctx.quiet = true;
    match super::dispatch(&section_ctx, &invocation) {
        Ok(output) => {
            let diagnostics = section_ctx.take_diagnostics();
            let status = if has_warning(&diagnostics) {
                Status::worst(output.status, Status::Warning)
            } else {
                output.status
            };
            let text = output.table.render(false);
            SectionResult {
                key: spec.key,
                command,
                status,
                data: output.data,
                text,
                failure: None,
            }
        }
        Err(err) => {
            ctx.trace(&format!("section '{}' failed: {}", command, err.message));
            SectionResult {
                key: spec.key,
                command,
                status: Status::Error,
                data: JsonValue::Object(Vec::new()),
                text: String::new(),
                failure: Some(err),
            }
        }
    }
}

/// True when a section produced at least one warning.
fn has_warning(diagnostics: &[Diagnostic]) -> bool {
    diagnostics.iter().any(|d| d.severity == Severity::Warning)
}

/// Forward the invocation's passphrase source to the sections that need one.
///
/// A file, an environment variable or an inline value is forwarded as-is. A
/// descriptor can be read only once, so it is materialised here and handed to
/// each section in memory — it never reaches the process table.
fn passphrase_entries(
    ctx: &Ctx,
    inv: &Invocation,
) -> Result<Vec<(String, Option<String>)>, CtlError> {
    if let Some(value) = inv.flags.value("passphrase-file") {
        return Ok(vec![(
            "passphrase-file".to_string(),
            Some(value.to_string()),
        )]);
    }
    if inv.flags.present("passphrase-fd") {
        return match secret::resolve(ctx, &inv.flags, "", "Passphrase")? {
            Some(pass) => {
                let value = String::from_utf8_lossy(pass.as_bytes()).into_owned();
                Ok(vec![("passphrase".to_string(), Some(value))])
            }
            None => Ok(Vec::new()),
        };
    }
    if let Some(value) = inv.flags.value("passphrase-env") {
        return Ok(vec![(
            "passphrase-env".to_string(),
            Some(value.to_string()),
        )]);
    }
    if let Some(value) = inv.flags.value("passphrase") {
        return Ok(vec![("passphrase".to_string(), Some(value.to_string()))]);
    }
    Ok(Vec::new())
}

// ── diag collect ───────────────────────────────────────────────────

/// `diag collect <IMAGE>` — every support section in one envelope (§2.11).
fn collect(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image = inv.target(0)?;
    let include_scrub = inv.flags.present("include-scrub");
    let pass = passphrase_entries(ctx, inv)?;
    let plan = section_plan(include_scrub);
    let results: Vec<SectionResult> = plan
        .iter()
        .map(|spec| run_section(ctx, spec, image, &pass))
        .collect();
    let failed: Vec<&SectionResult> = results.iter().filter(|r| !r.collected()).collect();

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(image)),
        ("collected_at".to_string(), JsonValue::s(rfc3339_now())),
        ("include_scrub".to_string(), JsonValue::b(include_scrub)),
        (
            "section_count".to_string(),
            JsonValue::u(results.len() as u64),
        ),
        (
            "sections_ok".to_string(),
            JsonValue::u(results.len().saturating_sub(failed.len()) as u64),
        ),
        (
            "sections_failed".to_string(),
            JsonValue::arr(failed.iter().map(|r| JsonValue::s(r.key)).collect()),
        ),
    ];
    for result in &results {
        pairs.push((result.key.to_string(), result.value()));
    }

    let mut table = Table::columns(
        Some(&format!("Diagnostic collection: {}", image)),
        vec![
            Column::left("SECTION"),
            Column::left("COMMAND"),
            Column::left("STATUS"),
        ],
    );
    table.subtitle = Some(count_line(results.len(), "section"));
    for result in &results {
        table.row(vec![
            result.key.to_string(),
            result.command.clone(),
            result.status.as_str().to_string(),
        ]);
    }
    warn_failures(ctx, &failed);

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

/// `ENG-W-1001` when at least one section could not be collected (§8).
fn warn_failures(ctx: &Ctx, failed: &[&SectionResult]) {
    if failed.is_empty() {
        return;
    }
    let names: Vec<&str> = failed.iter().map(|r| r.key).collect();
    ctx.warn(
        "ENG-W-1001",
        format!("{} section(s) could not be collected", failed.len()),
        Some(format!("missing sections: {}", names.join(", "))),
    );
}

// ── diag bundle ────────────────────────────────────────────────────

/// `diag bundle <IMAGE> --output <DIR>` — the same content as separate files
/// in a plain directory (§2.11).
fn bundle(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image = inv.target(0)?;
    let output = inv.flags.value_required("output")?.to_string();
    let include_scrub = inv.flags.present("include-scrub");
    let directory = PathBuf::from(&output);
    check_output_dir(ctx, &directory)?;

    let plan = section_plan(include_scrub);
    let mut files: Vec<String> = plan
        .iter()
        .map(|spec| format!("{}.json", spec.key))
        .collect();
    files.push("manifest.json".to_string());
    files.push("report.txt".to_string());
    files.sort();

    if ctx.dry_run {
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(image)),
            ("output", JsonValue::s(output.clone())),
            ("dry_run", JsonValue::b(true)),
            ("include_scrub", JsonValue::b(include_scrub)),
            ("section_count", JsonValue::u(plan.len() as u64)),
            ("sections_ok", JsonValue::u(0)),
            ("sections_failed", JsonValue::arr(Vec::new())),
            (
                "files",
                JsonValue::arr(files.iter().map(JsonValue::s).collect()),
            ),
            (
                "planned",
                JsonValue::obj(vec![
                    ("action", JsonValue::s("write support bundle")),
                    ("output", JsonValue::s(output.clone())),
                ]),
            ),
        ]);
        let mut table = Table::kv(Some(&format!("Diagnostic bundle: {}", image)));
        table.pair("output", output);
        table.pair("section_count", format!("{}", plan.len()));
        table.pair("file_count", format!("{}", files.len()));
        return Ok(CmdOutput::new(data, table));
    }

    let pass = passphrase_entries(ctx, inv)?;
    let results: Vec<SectionResult> = plan
        .iter()
        .map(|spec| run_section(ctx, spec, image, &pass))
        .collect();
    let failed: Vec<&SectionResult> = results.iter().filter(|r| !r.collected()).collect();

    std::fs::create_dir_all(&directory).map_err(|e| {
        lib("ENG-E-1000", "create bundle directory", e)
            .ctx("output", JsonValue::s(output.clone()))
    })?;

    for result in &results {
        let envelope = json::envelope(&result.command, result.status, result.value(), &[]);
        let mut text = json::to_string(&envelope, false);
        text.push('\n');
        write_file(&directory, &format!("{}.json", result.key), &text)?;
    }
    write_file(&directory, "report.txt", &report_text(image, &results))?;
    let manifest = manifest_json(image, include_scrub, &results, &files);
    let mut manifest_text = json::to_string(&manifest, false);
    manifest_text.push('\n');
    write_file(&directory, "manifest.json", &manifest_text)?;

    warn_failures(ctx, &failed);
    ctx.info("ENG-I-1001", format!("bundle written to {}", output));

    let collected = results.len().saturating_sub(failed.len());
    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(image)),
        ("output", JsonValue::s(output.clone())),
        ("dry_run", JsonValue::b(false)),
        ("include_scrub", JsonValue::b(include_scrub)),
        ("section_count", JsonValue::u(results.len() as u64)),
        ("sections_ok", JsonValue::u(collected as u64)),
        (
            "sections_failed",
            JsonValue::arr(failed.iter().map(|r| JsonValue::s(r.key)).collect()),
        ),
        (
            "files",
            JsonValue::arr(files.iter().map(JsonValue::s).collect()),
        ),
    ]);
    let mut table = Table::kv(Some(&format!("Diagnostic bundle: {}", image)));
    table.pair("output", output);
    table.pair("section_count", format!("{}", results.len()));
    table.pair("sections_ok", format!("{}", collected));
    table.pair("file_count", format!("{}", files.len()));
    Ok(CmdOutput::new(data, table))
}

/// Refuse an unusable destination: a non-directory path is `ENG-E-1000`, a
/// non-empty directory without `--yes` is `ENG-E-1001` (§2.11).
fn check_output_dir(ctx: &Ctx, directory: &Path) -> Result<(), CtlError> {
    let display = directory.to_string_lossy().to_string();
    let metadata = match std::fs::metadata(directory) {
        Ok(metadata) => metadata,
        // An absent directory is created later; nothing to refuse here.
        Err(_) => return Ok(()),
    };
    if !metadata.is_dir() {
        return Err(CtlError::new(
            "ENG-E-1000",
            format!("'{}' exists and is not a directory", display),
        )
        .ctx("output", JsonValue::s(display)));
    }
    let empty = match std::fs::read_dir(directory) {
        Ok(mut entries) => entries.next().is_none(),
        Err(e) => {
            return Err(lib("ENG-E-1000", "read bundle directory", e)
                .ctx("output", JsonValue::s(display)))
        }
    };
    if !empty && !ctx.yes {
        // A refusal for safety is a usage error, never a failure (§6.3).
        return Err(
            CtlError::usage("ENG-E-1001", format!("'{}' is not empty", display))
                .ctx("output", JsonValue::s(display)),
        );
    }
    Ok(())
}

/// Write one bundle file; any failure is `ENG-E-1002` (§8).
fn write_file(directory: &Path, name: &str, contents: &str) -> Result<(), CtlError> {
    let path = directory.join(name);
    std::fs::write(&path, contents).map_err(|e| {
        lib("ENG-E-1002", "write bundle file", e)
            .ctx("file", JsonValue::s(path.to_string_lossy().to_string()))
    })
}

/// The concatenated text rendering of every section (`report.txt`).
fn report_text(image: &str, results: &[SectionResult]) -> String {
    let mut out = String::new();
    out.push_str(&format!("ENGRAM diagnostic bundle: {}\n", image));
    out.push_str(&format!("generated_at: {}\n", rfc3339_now()));
    out.push_str(&format!("spec_version: {}\n", SPEC_VERSION));
    for result in results {
        out.push('\n');
        out.push_str(RULE);
        out.push('\n');
        out.push_str(&format!(
            "{} [{}]\n",
            result.command,
            result.status.as_str()
        ));
        out.push_str(RULE);
        out.push('\n');
        match &result.failure {
            Some(err) => out.push_str(&format!("  {}  {}\n", err.code, err.message)),
            None if result.text.is_empty() => out.push_str("  (no text output)\n"),
            None => out.push_str(&result.text),
        }
    }
    out
}

/// `manifest.json`: what was collected, by which build, and from where.
fn manifest_json(
    image: &str,
    include_scrub: bool,
    results: &[SectionResult],
    files: &[String],
) -> JsonValue {
    let sections: Vec<JsonValue> = results
        .iter()
        .map(|result| {
            JsonValue::obj(vec![
                ("key", JsonValue::s(result.key)),
                ("command", JsonValue::s(result.command.clone())),
                ("status", JsonValue::s(result.status.as_str())),
                ("file", JsonValue::s(format!("{}.json", result.key))),
                ("collected", JsonValue::b(result.collected())),
            ])
        })
        .collect();
    JsonValue::obj(vec![
        ("engramctl", JsonValue::s(ENVELOPE_VERSION)),
        ("spec_version", JsonValue::s(SPEC_VERSION)),
        ("crate_version", JsonValue::s(env!("CARGO_PKG_VERSION"))),
        ("image", JsonValue::s(image)),
        ("generated_at", JsonValue::s(rfc3339_now())),
        ("include_scrub", JsonValue::b(include_scrub)),
        ("sections", JsonValue::arr(sections)),
        (
            "files",
            JsonValue::arr(files.iter().map(JsonValue::s).collect()),
        ),
    ])
}

// ── diag codes ─────────────────────────────────────────────────────

/// `diag codes` — the whole registry, or one entry with `--code` (§2.11).
fn codes(_ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    if let Some(wanted) = inv.flags.value("code") {
        let entry = super::diag::lookup(wanted).ok_or_else(|| {
            CtlError::new("ENG-E-0009", format!("unknown diagnostic code '{}'", wanted))
                .ctx("code", JsonValue::s(wanted))
        })?;
        let data = JsonValue::obj(vec![
            ("code_count", JsonValue::u(1)),
            ("codes", JsonValue::arr(vec![entry_json(entry)])),
        ]);
        let mut table = Table::kv(Some(&format!("Diagnostic code: {}", entry.code)));
        table.pair("severity", entry.severity.as_str());
        table.pair("subsystem", entry.subsystem);
        table.pair("title", entry.title);
        table.pair(
            "hint",
            if entry.hint.is_empty() {
                "-"
            } else {
                entry.hint
            },
        );
        return Ok(CmdOutput::new(data, table));
    }

    let mut table = Table::columns(
        None,
        vec![
            Column::left("CODE"),
            Column::left("SEVERITY"),
            Column::left("SUBSYSTEM"),
            Column::left("TITLE"),
        ],
    );
    table.subtitle = Some(count_line(REGISTRY.len(), "diagnostic code"));
    table.set_empty_message("No diagnostic codes.");
    let mut rows: Vec<JsonValue> = Vec::new();
    for entry in REGISTRY {
        rows.push(entry_json(entry));
        table.row(vec![
            entry.code.to_string(),
            entry.severity.as_str().to_string(),
            entry.subsystem.to_string(),
            entry.title.to_string(),
        ]);
    }
    let data = JsonValue::obj(vec![
        ("code_count", JsonValue::u(REGISTRY.len() as u64)),
        ("codes", JsonValue::arr(rows)),
    ]);
    Ok(CmdOutput::new(data, table))
}

/// One registry row as `data`.
fn entry_json(entry: &CodeEntry) -> JsonValue {
    JsonValue::obj(vec![
        ("code", JsonValue::s(entry.code)),
        ("severity", JsonValue::s(entry.severity.as_str())),
        ("subsystem", JsonValue::s(entry.subsystem)),
        ("title", JsonValue::s(entry.title)),
        ("hint", JsonValue::s(entry.hint)),
    ])
}

// ── diag version ───────────────────────────────────────────────────

/// `diag version` — spec, crate and on-disk format versions (§2.11).
fn version(_ctx: &Ctx, _inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let superblock_version = crate::superblock::SUPERBLOCK_VERSION as u64;
    let sub_version = sub_version_display();
    let stream_version = crate::sendrecv::STREAM_VERSION as u64;

    let data = JsonValue::obj(vec![
        ("spec_version", JsonValue::s(SPEC_VERSION)),
        ("envelope_version", JsonValue::s(ENVELOPE_VERSION)),
        ("crate_version", JsonValue::s(env!("CARGO_PKG_VERSION"))),
        ("superblock_version", JsonValue::u(superblock_version)),
        ("sub_version", JsonValue::s(sub_version.clone())),
        ("stream_format_version", JsonValue::u(stream_version)),
    ]);

    let mut table = Table::kv(Some("engramctl"));
    table.pair("spec_version", SPEC_VERSION);
    table.pair("envelope_version", ENVELOPE_VERSION);
    table.pair("crate_version", env!("CARGO_PKG_VERSION"));
    table.pair("superblock_version", format!("{}", superblock_version));
    table.pair("sub_version", sub_version);
    table.pair("stream_format_version", format!("{}", stream_version));
    Ok(CmdOutput::new(data, table))
}

/// The sub-version this build writes, e.g. `"8h"` (§4.8).
fn sub_version_display() -> String {
    let version = crate::superblock::SUPERBLOCK_VERSION;
    if CURRENT_SUB_VERSION == 0 {
        return format!("{}", version);
    }
    let letter = (b'a' + CURRENT_SUB_VERSION - 1) as char;
    format!("{}{}", version, letter)
}

// ── shared helpers ─────────────────────────────────────────────────

/// `"8 sections"` / `"1 section"` for the count line of §3.4.
fn count_line(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{} {}", count, noun)
    } else {
        format!("{} {}s", count, noun)
    }
}

#[cfg(test)]
#[path = "bundle_test.rs"]
mod tests;
