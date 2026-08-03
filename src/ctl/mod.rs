//! `engramctl` — the ENGRAM-fs operator interface.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md`. This module is the spine: process entry
//! point, dispatch table, help, version and `--json-schema` routing.
//!
//! Contracts honoured here:
//!   * stdout carries the payload, stderr carries the narration (§0.6). The one
//!     exception is binary payload mode: when a command reports
//!     `data.output == "stdout"` the envelope moves to stderr (§7.6).
//!   * The exit code is a pure function of the emitted envelope (§6.1):
//!     `ok` ⇒ 0, `warning` ⇒ 1, `error` ⇒ 2, usage ⇒ 3, busy ⇒ 4.
//!   * A panic never reaches the operator: [`main`] installs a silent panic
//!     hook and a `catch_unwind` barrier that reports `ENG-E-0002` (§0.3).

pub mod args;
pub mod bundle;
pub mod checkpoint;
pub mod container;
pub mod diag;
pub mod file;
pub mod health;
pub mod image;
pub mod json;
pub mod key;
pub mod replication;
pub mod secret;
pub mod session;
pub mod snapshot;
pub mod space;
pub mod table;
pub mod volume;

use args::{Ctx, Format, Invocation, Parsed};
use diag::{CtlError, Status};
use json::JsonValue;
use table::Table;

/// Envelope version. Bumped only on a breaking envelope change (§3.1 rule 1).
pub const ENVELOPE_VERSION: &str = "1";
/// Spec version this implementation follows.
pub const SPEC_VERSION: &str = "1.0.0";
/// Sub-version letter index this build writes (`Superblock::new`): 8 ⇒ `"8h"`.
use crate::superblock::CURRENT_SUB_VERSION;

/// The single value every command returns.
pub struct CmdOutput {
    pub data: JsonValue,
    pub table: Table,
    pub status: diag::Status,
}

impl CmdOutput {
    /// A successful result (`Status::Ok`).
    pub fn new(data: JsonValue, table: Table) -> Self {
        CmdOutput {
            data,
            table,
            status: Status::Ok,
        }
    }

    /// A result with an explicit status (§6.4).
    pub fn with_status(data: JsonValue, table: Table, status: Status) -> Self {
        CmdOutput {
            data,
            table,
            status,
        }
    }

    /// An empty object and an empty table.
    pub fn empty() -> Self {
        CmdOutput::new(JsonValue::Object(Vec::new()), Table::empty())
    }
}

/// Process entry point. Returns the exit code; never panics and never prints a
/// Rust panic message (§0.3, §5.2).
pub fn main(argv: Vec<String>) -> i32 {
    std::panic::set_hook(Box::new(|_| {}));
    let guarded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&argv)));
    match guarded {
        Ok(code) => code,
        Err(_) => {
            let err = CtlError::new("ENG-E-0002", "internal error");
            emit_fatal(&argv, &err);
            err.exit_code()
        }
    }
}

/// The whole run, inside the panic barrier.
fn run(argv: &[String]) -> i32 {
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = env_logger::try_init();
    }
    match args::parse(argv) {
        Ok(Parsed::Help(object, action)) => {
            print!("{}", args::help_text(object.as_deref(), action.as_deref()));
            0
        }
        Ok(Parsed::Version) => emit_version(argv),
        Ok(Parsed::Schema(object, action)) => emit_schema(argv, object.as_deref(), action.as_deref()),
        Ok(Parsed::Command(ctx, invocation)) => run_command(ctx, invocation),
        Err(err) => {
            // §5.3: no object at all prints the help page to stdout first.
            if err.code == "ENG-E-0001" && args::scan_output_format(argv).0 == Format::Text {
                print!("{}", args::help_text(None, None));
            }
            emit_fatal(argv, &err);
            err.exit_code()
        }
    }
}

/// Dispatch, render, and derive the exit code (§5.2 step 6).
fn run_command(ctx: Ctx, invocation: Invocation) -> i32 {
    if ctx.verbose {
        ctx.info("ENG-I-0002", "verbose tracing enabled");
    }
    match dispatch(&ctx, &invocation) {
        Ok(output) => {
            if ctx.dry_run {
                ctx.info("ENG-I-0004", "dry run - no changes were written");
            }
            // §5.9: modules set what they know; the context contributes the
            // warnings discovered along the way.
            let status = if ctx.has_warnings() {
                Status::worst(output.status, Status::Warning)
            } else {
                output.status
            };
            render(&ctx, output.data, output.table, status);
            status.exit_code()
        }
        Err(err) => {
            render_error(&ctx, &err);
            err.exit_code()
        }
    }
}

/// Route a parsed invocation to its object module. The object `diag` lives in
/// [`bundle`] because [`diag`] is the diagnostic registry (§5.1).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.object.as_str() {
        "checkpoint" => checkpoint::dispatch(ctx, inv),
        "container" => container::dispatch(ctx, inv),
        "diag" => bundle::dispatch(ctx, inv),
        "file" => file::dispatch(ctx, inv),
        "health" => health::dispatch(ctx, inv),
        "key" => key::dispatch(ctx, inv),
        "replication" => replication::dispatch(ctx, inv),
        "session" => session::dispatch(ctx, inv),
        "snapshot" => snapshot::dispatch(ctx, inv),
        "space" => space::dispatch(ctx, inv),
        "volume" => volume::dispatch(ctx, inv),
        other => Err(
            CtlError::usage("ENG-E-0003", format!("unknown object '{}'", other))
                .ctx("object", JsonValue::s(other)),
        ),
    }
}

/// Route a schema request to its object module (§7.7).
pub fn schema_for(object: &str, action: &str) -> Option<JsonValue> {
    match object {
        "checkpoint" => checkpoint::schema(action),
        "container" => container::schema(action),
        "diag" => bundle::schema(action),
        "file" => file::schema(action),
        "health" => health::schema(action),
        "key" => key::schema(action),
        "replication" => replication::schema(action),
        "session" => session::schema(action),
        "snapshot" => snapshot::schema(action),
        "space" => space::schema(action),
        "volume" => volume::schema(action),
        _ => None,
    }
}

// ── Rendering ──────────────────────────────────────────────────────

/// True when the command wrote a binary payload to stdout, in which case the
/// envelope moves to stderr (§7.6).
fn payload_on_stdout(data: &JsonValue) -> bool {
    matches!(data.get("output"), Some(JsonValue::Str(s)) if s == "stdout")
}

/// Emit the payload and the diagnostics of a successful command.
fn render(ctx: &Ctx, data: JsonValue, table: Table, status: Status) {
    let diagnostics = ctx.take_diagnostics();
    let divert = payload_on_stdout(&data);
    if ctx.is_json() {
        let envelope = json::envelope(&ctx.command, status, data, &diagnostics);
        let text = json::to_string(&envelope, ctx.compact);
        if divert {
            eprintln!("{}", text);
        } else {
            println!("{}", text);
        }
        return;
    }
    let payload = table.render(ctx.color);
    if !payload.is_empty() {
        if divert {
            eprint!("{}", payload);
        } else {
            print!("{}", payload);
        }
    }
    for diagnostic in &diagnostics {
        eprint!("{}", diagnostic.render_text(ctx.color));
    }
}

/// Emit a failure that happened after the context was built: the error plus
/// every warning collected before it.
fn render_error(ctx: &Ctx, err: &CtlError) {
    let mut diagnostics = ctx.take_diagnostics();
    diagnostics.insert(0, err.to_diagnostic());
    if ctx.is_json() {
        let envelope = json::envelope(
            &ctx.command,
            Status::Error,
            JsonValue::Object(Vec::new()),
            &diagnostics,
        );
        println!("{}", json::to_string(&envelope, ctx.compact));
        return;
    }
    for diagnostic in &diagnostics {
        eprint!("{}", diagnostic.render_text(ctx.color));
    }
}

/// Emit a failure that happened before a context existed (parse errors, the
/// panic barrier). The format is recovered from argv by a pre-scan.
fn emit_fatal(argv: &[String], err: &CtlError) {
    let (format, compact) = args::scan_output_format(argv);
    let command = args::scan_command_name(argv);
    if format == Format::Json {
        let envelope = json::error_envelope(&command, err);
        println!("{}", json::to_string(&envelope, compact));
    } else {
        eprint!("{}", err.render_text(false));
    }
}

/// `--version`: the version envelope (§1.3), exit 0.
fn emit_version(argv: &[String]) -> i32 {
    let (format, compact) = args::scan_output_format(argv);
    let data = JsonValue::obj(vec![
        ("spec_version", JsonValue::s(SPEC_VERSION)),
        ("envelope_version", JsonValue::s(ENVELOPE_VERSION)),
        ("crate_version", JsonValue::s(env!("CARGO_PKG_VERSION"))),
        (
            "superblock_version",
            JsonValue::u(crate::superblock::SUPERBLOCK_VERSION as u64),
        ),
        ("sub_version", JsonValue::s(sub_version_display())),
        (
            "stream_format_version",
            JsonValue::u(crate::sendrecv::STREAM_VERSION as u64),
        ),
    ]);
    if format == Format::Json {
        let envelope = json::envelope("version", Status::Ok, data, &[]);
        println!("{}", json::to_string(&envelope, compact));
        return 0;
    }
    let mut table = Table::kv(Some("engramctl"));
    table.pair("spec_version", SPEC_VERSION);
    table.pair("envelope_version", ENVELOPE_VERSION);
    table.pair("crate_version", env!("CARGO_PKG_VERSION"));
    table.pair(
        "superblock_version",
        format!("{}", crate::superblock::SUPERBLOCK_VERSION),
    );
    table.pair("sub_version", sub_version_display());
    table.pair(
        "stream_format_version",
        format!("{}", crate::sendrecv::STREAM_VERSION),
    );
    print!("{}", table.render(false));
    0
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

/// `--json-schema [<object> [<action>]]` (§7.7), exit 0 — or a usage error for
/// an unknown pair.
fn emit_schema(argv: &[String], object: Option<&str>, action: Option<&str>) -> i32 {
    let (_, compact) = args::scan_output_format(argv);
    let document = match (object, action) {
        (Some(object), Some(action)) => match schema_for(object, action) {
            Some(data) => json::schema_envelope(&format!("{} {}", object, action), data),
            None => {
                let err = CtlError::usage(
                    "ENG-E-0003",
                    format!("unknown command '{} {}'", object, action),
                );
                emit_fatal(argv, &err);
                return err.exit_code();
            }
        },
        (Some(object), None) => {
            if !args::is_object(object) {
                let err =
                    CtlError::usage("ENG-E-0003", format!("unknown object '{}'", object));
                emit_fatal(argv, &err);
                return err.exit_code();
            }
            json::schema_envelope(object, command_list(Some(object)))
        }
        _ => json::schema_envelope("engramctl", command_list(None)),
    };
    println!("{}", json::to_string(&document, compact));
    0
}

/// `{ "commands": [ "<object> <action>", ... ] }` for the schema index.
fn command_list(object: Option<&str>) -> JsonValue {
    let commands: Vec<JsonValue> = args::COMMANDS
        .iter()
        .filter(|spec| object.map(|o| spec.object == o).unwrap_or(true))
        .map(|spec| JsonValue::s(format!("{} {}", spec.object, spec.action)))
        .collect();
    JsonValue::obj(vec![("commands", JsonValue::arr(commands))])
}
