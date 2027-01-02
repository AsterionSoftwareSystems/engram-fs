//! Diagnostics, statuses, errors and the `ENG-*` code registry.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §3.1 (envelope diagnostics), §3.4 (text
//! rendering), §5.6 (frozen signatures), §6 (exit codes), §8 (the registry).
//!
//! Every `Diagnostic` and every `CtlError` built anywhere in `src/ctl/` carries
//! a code that exists in [`REGISTRY`]. A code is permanent: numbers are never
//! reused and never re-meaned.
//!
//! Ordering rules honoured here:
//!   * [`Severity`] is `Ord` in emission order — errors, then warnings, then
//!     infos (§3.1 rule 6); `json::envelope` sorts by it with a stable sort so
//!     emission order is preserved inside a severity.
//!   * [`REGISTRY`] is sorted by the code string ascending (`E` < `I` < `W`),
//!     which is what `diag codes` renders and what the unit test asserts.

use std::fmt::Write as _;

use super::json::JsonValue;

const ANSI_RESET: &str = "\x1b[0m";
const ANSI_RED: &str = "\x1b[31m";
const ANSI_YELLOW: &str = "\x1b[33m";

/// Width of the code column in text rendering (§3.4).
const CODE_WIDTH: usize = 12;
/// Width of the severity column in text rendering (§3.4).
const SEVERITY_WIDTH: usize = 9;

// ── Severity ───────────────────────────────────────────────────────

/// Diagnostic severity. The declaration order **is** the emission order:
/// errors first, then warnings, then infos (§3.1 rule 6).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    /// Wire form used in JSON and in text rendering.
    pub fn as_str(&self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        }
    }
}

// ── Status ─────────────────────────────────────────────────────────

/// Envelope status (§3.1 rule 3). Maps one-to-one onto the exit code (§6.1).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Ok,
    Warning,
    Error,
}

impl Status {
    /// Wire form used in the envelope.
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warning => "warning",
            Status::Error => "error",
        }
    }

    /// The more severe of two statuses (`error` > `warning` > `ok`).
    pub fn worst(a: Status, b: Status) -> Status {
        match (a, b) {
            (Status::Error, _) | (_, Status::Error) => Status::Error,
            (Status::Warning, _) | (_, Status::Warning) => Status::Warning,
            _ => Status::Ok,
        }
    }

    /// Exit code for this status: `0`, `1` or `2` (§6).
    pub fn exit_code(&self) -> i32 {
        match self {
            Status::Ok => 0,
            Status::Warning => 1,
            Status::Error => 2,
        }
    }
}

// ── Diagnostic ─────────────────────────────────────────────────────

/// One entry of the envelope's `diagnostics` array (§3.1).
///
/// All five keys are always emitted. `hint` may be `null`; `context` is always
/// an object, possibly empty.
#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub code: &'static str,
    pub severity: Severity,
    pub message: String,
    pub hint: Option<String>,
    /// Always a `JsonValue::Object`, possibly empty.
    pub context: JsonValue,
}

impl Diagnostic {
    /// Build a diagnostic. The hint defaults to the registry's remediation for
    /// `code` (empty registry hints stay `None`); [`Diagnostic::hint`]
    /// overrides it with a command-specific one.
    pub fn new(code: &'static str, severity: Severity, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            code,
            severity,
            message: sanitise(message.into()),
            hint: default_hint(code),
            context: JsonValue::Object(Vec::new()),
        }
    }

    /// Replace the hint.
    pub fn hint(mut self, hint: impl Into<String>) -> Diagnostic {
        self.hint = Some(sanitise(hint.into()));
        self
    }

    /// Add one key to `context`.
    pub fn ctx(mut self, key: &str, value: JsonValue) -> Diagnostic {
        self.context.insert(key, value);
        self
    }

    /// JSON form, keys in the §3.1 order.
    pub fn to_json(&self) -> JsonValue {
        let hint = match &self.hint {
            Some(h) => JsonValue::s(h.clone()),
            None => JsonValue::Null,
        };
        let context = match &self.context {
            JsonValue::Object(_) => self.context.clone(),
            _ => JsonValue::Object(Vec::new()),
        };
        JsonValue::obj(vec![
            ("code", JsonValue::s(self.code)),
            ("severity", JsonValue::s(self.severity.as_str())),
            ("message", JsonValue::s(self.message.clone())),
            ("hint", hint),
            ("context", context),
        ])
    }

    /// Text form (§3.4): code column 12, severity column 9, then the message;
    /// the hint continues on the next line indented 12 spaces. Context is
    /// JSON-only. Ends with exactly one `\n`.
    pub fn render_text(&self, color: bool) -> String {
        render_line(self.code, self.severity, &self.message, &self.hint, color)
    }
}

// ── Errors ─────────────────────────────────────────────────────────

/// Error class. Determines the exit code when the command fails (§6).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ErrClass {
    /// The command failed or found errors — exit 2.
    Error,
    /// The invocation was wrong; nothing was attempted — exit 3.
    Usage,
    /// The resource is locked or in use — exit 4.
    Busy,
}

/// A fatal command failure. Rendered as a single-diagnostic envelope.
#[derive(Clone, Debug)]
pub struct CtlError {
    pub code: &'static str,
    pub class: ErrClass,
    pub message: String,
    pub hint: Option<String>,
    /// Always a `JsonValue::Object`, possibly empty.
    pub context: JsonValue,
}

impl CtlError {
    /// A failure of class [`ErrClass::Error`] (exit 2).
    pub fn new(code: &'static str, message: impl Into<String>) -> CtlError {
        CtlError::classed(code, ErrClass::Error, message)
    }

    /// A wrong invocation, class [`ErrClass::Usage`] (exit 3). Nothing on disk
    /// was read or written (§6.3).
    pub fn usage(code: &'static str, message: impl Into<String>) -> CtlError {
        CtlError::classed(code, ErrClass::Usage, message)
    }

    /// A locked or in-use resource, class [`ErrClass::Busy`] (exit 4).
    pub fn busy(code: &'static str, message: impl Into<String>) -> CtlError {
        CtlError::classed(code, ErrClass::Busy, message)
    }

    fn classed(code: &'static str, class: ErrClass, message: impl Into<String>) -> CtlError {
        CtlError {
            code,
            class,
            message: sanitise(message.into()),
            hint: default_hint(code),
            context: JsonValue::Object(Vec::new()),
        }
    }

    /// Replace the hint.
    pub fn hint(mut self, hint: impl Into<String>) -> CtlError {
        self.hint = Some(sanitise(hint.into()));
        self
    }

    /// Add one key to `context`.
    pub fn ctx(mut self, key: &str, value: JsonValue) -> CtlError {
        self.context.insert(key, value);
        self
    }

    /// Exit code for this failure: 2, 3 or 4 (§6.1).
    pub fn exit_code(&self) -> i32 {
        match self.class {
            ErrClass::Error => 2,
            ErrClass::Usage => 3,
            ErrClass::Busy => 4,
        }
    }

    /// The error as an envelope diagnostic (always severity `error`).
    pub fn to_diagnostic(&self) -> Diagnostic {
        Diagnostic {
            code: self.code,
            severity: Severity::Error,
            message: self.message.clone(),
            hint: self.hint.clone(),
            context: match &self.context {
                JsonValue::Object(_) => self.context.clone(),
                _ => JsonValue::Object(Vec::new()),
            },
        }
    }

    /// Text form, identical in shape to [`Diagnostic::render_text`].
    pub fn render_text(&self, color: bool) -> String {
        render_line(self.code, Severity::Error, &self.message, &self.hint, color)
    }
}

impl std::fmt::Display for CtlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Wrap a library error into a [`CtlError`] with a contextual prefix:
/// `lib("ENG-E-0500", "load allocator", e)` yields the message
/// `"load allocator: <e>"`. The hint comes from [`REGISTRY`].
pub fn lib<E: std::fmt::Display>(code: &'static str, what: &str, e: E) -> CtlError {
    CtlError::new(code, format!("{}: {}", what, e))
}

// ── Rendering helpers ──────────────────────────────────────────────

/// Collapse newlines and tabs so a library error never breaks the one-line
/// text contract of §3.4, and strip trailing whitespace (§0.5).
fn sanitise(s: String) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\r' | '\t' => out.push(' '),
            c => out.push(c),
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Colour the severity token only (§1.4). Padding is computed on the plain
/// token so the escape sequence never shifts the column.
fn severity_cell(severity: Severity, color: bool) -> String {
    let text = severity.as_str();
    let pad = SEVERITY_WIDTH.saturating_sub(text.chars().count());
    let painted = if color {
        match severity {
            Severity::Error => format!("{}{}{}", ANSI_RED, text, ANSI_RESET),
            Severity::Warning => format!("{}{}{}", ANSI_YELLOW, text, ANSI_RESET),
            Severity::Info => text.to_string(),
        }
    } else {
        text.to_string()
    };
    let mut cell = painted;
    for _ in 0..pad {
        cell.push(' ');
    }
    cell
}

/// Shared rendering for diagnostics and errors (§3.4).
fn render_line(
    code: &str,
    severity: Severity,
    message: &str,
    hint: &Option<String>,
    color: bool,
) -> String {
    let mut out = String::new();
    let mut line = String::new();
    line.push_str(code);
    for _ in 0..CODE_WIDTH.saturating_sub(code.chars().count()) {
        line.push(' ');
    }
    line.push_str(&severity_cell(severity, color));
    line.push_str(message);
    let _ = writeln!(out, "{}", line.trim_end());
    if let Some(hint) = hint {
        if !hint.is_empty() {
            let mut hint_line = String::new();
            for _ in 0..CODE_WIDTH {
                hint_line.push(' ');
            }
            hint_line.push_str("hint: ");
            hint_line.push_str(hint);
            let _ = writeln!(out, "{}", hint_line.trim_end());
        }
    }
    out
}

// ── Code registry ──────────────────────────────────────────────────

/// One row of the diagnostic registry (§8).
#[derive(Clone, Copy, Debug)]
pub struct CodeEntry {
    pub code: &'static str,
    pub severity: Severity,
    pub subsystem: &'static str,
    pub title: &'static str,
    /// Default remediation; `""` when the code needs none.
    pub hint: &'static str,
}

/// Registry default hint for `code`, or `None` when the code is unknown or
/// carries no remediation.
fn default_hint(code: &str) -> Option<String> {
    match lookup(code) {
        Some(entry) if !entry.hint.is_empty() => Some(entry.hint.to_string()),
        _ => None,
    }
}

/// Look up one registry entry by code.
pub fn lookup(code: &str) -> Option<&'static CodeEntry> {
    REGISTRY
        .binary_search_by(|entry| entry.code.cmp(code))
        .ok()
        .and_then(|idx| REGISTRY.get(idx))
}

/// Every code of §8.1, in ascending code order (`E` codes, then `I`, then `W`).
/// `diag codes` renders this table verbatim.
pub const REGISTRY: &[CodeEntry] = &[
    // ── Global (0000–0099) ──
    CodeEntry {
        code: "ENG-E-0001",
        severity: Severity::Error,
        subsystem: "global",
        title: "no command given",
        hint: "run `engramctl --help` for the command list",
    },
    CodeEntry {
        code: "ENG-E-0002",
        severity: Severity::Error,
        subsystem: "global",
        title: "internal error",
        hint: "rerun with `--verbose` and report the output",
    },
    CodeEntry {
        code: "ENG-E-0003",
        severity: Severity::Error,
        subsystem: "global",
        title: "unknown object or action",
        hint: "run `engramctl help` for valid objects",
    },
    CodeEntry {
        code: "ENG-E-0004",
        severity: Severity::Error,
        subsystem: "global",
        title: "invalid flag or flag value",
        hint: "run `engramctl <object> <action> --help`",
    },
    CodeEntry {
        code: "ENG-E-0005",
        severity: Severity::Error,
        subsystem: "global",
        title: "missing required argument",
        hint: "see the command's usage line",
    },
    CodeEntry {
        code: "ENG-E-0006",
        severity: Severity::Error,
        subsystem: "global",
        title: "mutually exclusive or duplicated flags",
        hint: "remove one of the conflicting flags",
    },
    CodeEntry {
        code: "ENG-E-0007",
        severity: Severity::Error,
        subsystem: "global",
        title: "flag not applicable to this command",
        hint: "drop the flag; it applies to mutating commands only",
    },
    CodeEntry {
        code: "ENG-E-0008",
        severity: Severity::Error,
        subsystem: "global",
        title: "destructive command requires --yes",
        hint: "rerun with `--yes`, or with `--dry-run` to preview",
    },
    CodeEntry {
        code: "ENG-E-0009",
        severity: Severity::Error,
        subsystem: "global",
        title: "unknown diagnostic code",
        hint: "run `engramctl diag codes` for the registry",
    },
    CodeEntry {
        code: "ENG-E-0010",
        severity: Severity::Error,
        subsystem: "global",
        title: "too many positional arguments",
        hint: "check the target order in `--help`",
    },
    CodeEntry {
        code: "ENG-E-0011",
        severity: Severity::Error,
        subsystem: "global",
        title: "interrupted",
        hint: "the image is unchanged; rerun when ready",
    },
    CodeEntry {
        code: "ENG-E-0012",
        severity: Severity::Error,
        subsystem: "global",
        title: "aborted before commit",
        hint: "the image is unchanged at the last checkpoint",
    },
    // ── Container / checkpoint (0100–0199) ──
    CodeEntry {
        code: "ENG-E-0100",
        severity: Severity::Error,
        subsystem: "container",
        title: "cannot open image",
        hint: "check the path and permissions",
    },
    CodeEntry {
        code: "ENG-E-0101",
        severity: Severity::Error,
        subsystem: "container",
        title: "invalid image size",
        hint: "minimum is 4096 blocks (16 MiB)",
    },
    CodeEntry {
        code: "ENG-E-0102",
        severity: Severity::Error,
        subsystem: "container",
        title: "refusing to overwrite existing path",
        hint: "pass `--force --yes` to replace it",
    },
    CodeEntry {
        code: "ENG-E-0103",
        severity: Severity::Error,
        subsystem: "container",
        title: "label too long",
        hint: "maximum 255 bytes",
    },
    CodeEntry {
        code: "ENG-E-0104",
        severity: Severity::Error,
        subsystem: "container",
        title: "checkpoint recovery failed",
        hint: "run `engramctl checkpoint list` to inspect the ring",
    },
    CodeEntry {
        code: "ENG-E-0105",
        severity: Severity::Error,
        subsystem: "container",
        title: "checkpoint sequence not found",
        hint: "pick a sequence from `engramctl checkpoint list`",
    },
    CodeEntry {
        code: "ENG-E-0106",
        severity: Severity::Error,
        subsystem: "container",
        title: "checkpoint commit failed",
        hint: "the image is unchanged; check free space and permissions",
    },
    CodeEntry {
        code: "ENG-E-0107",
        severity: Severity::Error,
        subsystem: "container",
        title: "mkfs failed",
        hint: "check free space on the backing filesystem",
    },
    CodeEntry {
        code: "ENG-E-0108",
        severity: Severity::Error,
        subsystem: "container",
        title: "superblock layout invalid",
        hint: "image is not an ENGRAM container or is corrupt",
    },
    // ── Volume (0200–0299) ──
    CodeEntry {
        code: "ENG-E-0200",
        severity: Severity::Error,
        subsystem: "volume",
        title: "volume not found",
        hint: "run `engramctl volume list <image>`",
    },
    CodeEntry {
        code: "ENG-E-0201",
        severity: Severity::Error,
        subsystem: "volume",
        title: "volume already exists",
        hint: "choose another name",
    },
    CodeEntry {
        code: "ENG-E-0202",
        severity: Severity::Error,
        subsystem: "volume",
        title: "image has no volume catalog",
        hint: "legacy single-volume image; reformat to use volumes",
    },
    CodeEntry {
        code: "ENG-E-0203",
        severity: Severity::Error,
        subsystem: "volume",
        title: "volume delete refused",
        hint: "the volume must be empty and must not be the last one",
    },
    CodeEntry {
        code: "ENG-E-0204",
        severity: Severity::Error,
        subsystem: "volume",
        title: "quota or reserve update failed",
        hint: "reserve total may not exceed the container size",
    },
    CodeEntry {
        code: "ENG-E-0205",
        severity: Severity::Error,
        subsystem: "volume",
        title: "volume create failed",
        hint: "check free space and the reserve budget",
    },
    // ── Snapshot (0300–0399) ──
    CodeEntry {
        code: "ENG-E-0300",
        severity: Severity::Error,
        subsystem: "snapshot",
        title: "snapshot not found",
        hint: "run `engramctl snapshot list <image>`",
    },
    CodeEntry {
        code: "ENG-E-0301",
        severity: Severity::Error,
        subsystem: "snapshot",
        title: "reserved snapshot name",
        hint: "names beginning with `_` are internal",
    },
    CodeEntry {
        code: "ENG-E-0302",
        severity: Severity::Error,
        subsystem: "snapshot",
        title: "snapshot already exists",
        hint: "choose another name",
    },
    CodeEntry {
        code: "ENG-E-0303",
        severity: Severity::Error,
        subsystem: "snapshot",
        title: "image has no snapshots",
        hint: "create one with `engramctl snapshot create`",
    },
    CodeEntry {
        code: "ENG-E-0304",
        severity: Severity::Error,
        subsystem: "snapshot",
        title: "snapshot create failed",
        hint: "check free space and run `health check`",
    },
    CodeEntry {
        code: "ENG-E-0305",
        severity: Severity::Error,
        subsystem: "snapshot",
        title: "snapshot delete failed",
        hint: "run `health check` before retrying",
    },
    CodeEntry {
        code: "ENG-E-0306",
        severity: Severity::Error,
        subsystem: "snapshot",
        title: "snapshot diff failed",
        hint: "one of the snapshots is unreadable",
    },
    CodeEntry {
        code: "ENG-E-0307",
        severity: Severity::Error,
        subsystem: "snapshot",
        title: "restore failed",
        hint: "check that the destination parent exists",
    },
    // ── Health (0400–0499) ──
    CodeEntry {
        code: "ENG-E-0400",
        severity: Severity::Error,
        subsystem: "health",
        title: "filesystem check found errors",
        hint: "run `engramctl health repair <image> --dry-run`",
    },
    CodeEntry {
        code: "ENG-E-0401",
        severity: Severity::Error,
        subsystem: "health",
        title: "scrub found checksum errors",
        hint: "restore affected files from a snapshot or backup",
    },
    CodeEntry {
        code: "ENG-E-0402",
        severity: Severity::Error,
        subsystem: "health",
        title: "repair failed",
        hint: "do not mount; capture `engramctl diag bundle` output",
    },
    CodeEntry {
        code: "ENG-E-0403",
        severity: Severity::Error,
        subsystem: "health",
        title: "scrub state sidecar unreadable",
        hint: "rerun with `--reset` to start a fresh scrub",
    },
    CodeEntry {
        code: "ENG-E-0404",
        severity: Severity::Error,
        subsystem: "health",
        title: "repair left errors behind",
        hint: "capture a diag bundle; manual recovery may be required",
    },
    // ── Space (0500–0599) ──
    CodeEntry {
        code: "ENG-E-0500",
        severity: Severity::Error,
        subsystem: "space",
        title: "allocator load failed",
        hint: "the bitmap or refcount tree is unreadable",
    },
    CodeEntry {
        code: "ENG-E-0501",
        severity: Severity::Error,
        subsystem: "space",
        title: "defrag failed",
        hint: "run `health check` before retrying",
    },
    CodeEntry {
        code: "ENG-E-0502",
        severity: Severity::Error,
        subsystem: "space",
        title: "trim failed",
        hint: "check backing filesystem support and permissions",
    },
    // ── File (0600–0699) ──
    CodeEntry {
        code: "ENG-E-0600",
        severity: Severity::Error,
        subsystem: "file",
        title: "path not found in volume",
        hint: "check the path with `engramctl file list`",
    },
    CodeEntry {
        code: "ENG-E-0601",
        severity: Severity::Error,
        subsystem: "file",
        title: "path must be absolute",
        hint: "prefix the path with `/`",
    },
    CodeEntry {
        code: "ENG-E-0602",
        severity: Severity::Error,
        subsystem: "file",
        title: "clone failed",
        hint: "check free space for metadata",
    },
    CodeEntry {
        code: "ENG-E-0603",
        severity: Severity::Error,
        subsystem: "file",
        title: "destination already exists",
        hint: "choose another destination name",
    },
    CodeEntry {
        code: "ENG-E-0604",
        severity: Severity::Error,
        subsystem: "file",
        title: "compression failed",
        hint: "the file may already be compressed",
    },
    CodeEntry {
        code: "ENG-E-0605",
        severity: Severity::Error,
        subsystem: "file",
        title: "decompression failed",
        hint: "run `health check`; the block table may be damaged",
    },
    CodeEntry {
        code: "ENG-E-0606",
        severity: Severity::Error,
        subsystem: "file",
        title: "cross-volume move failed",
        hint: "files and symlinks only; directories are unsupported",
    },
    CodeEntry {
        code: "ENG-E-0607",
        severity: Severity::Error,
        subsystem: "file",
        title: "invalid volume:path specification",
        hint: "use the form `volume:/path`",
    },
    // ── Replication (0700–0799) ──
    CodeEntry {
        code: "ENG-E-0700",
        severity: Severity::Error,
        subsystem: "replication",
        title: "stream header invalid",
        hint: "the input is not an ENGRAM send stream",
    },
    CodeEntry {
        code: "ENG-E-0701",
        severity: Severity::Error,
        subsystem: "replication",
        title: "unsupported stream version",
        hint: "upgrade engramctl on the receiving side",
    },
    CodeEntry {
        code: "ENG-E-0702",
        severity: Severity::Error,
        subsystem: "replication",
        title: "stream checksum mismatch",
        hint: "the stream is truncated or corrupted; resend",
    },
    CodeEntry {
        code: "ENG-E-0703",
        severity: Severity::Error,
        subsystem: "replication",
        title: "send failed",
        hint: "run `health check` on the source image",
    },
    CodeEntry {
        code: "ENG-E-0704",
        severity: Severity::Error,
        subsystem: "replication",
        title: "receive failed",
        hint: "the destination image is unchanged",
    },
    CodeEntry {
        code: "ENG-E-0705",
        severity: Severity::Error,
        subsystem: "replication",
        title: "base snapshot not found on the source",
        hint: "send a full stream instead",
    },
    // ── Key (0800–0899) ──
    CodeEntry {
        code: "ENG-E-0800",
        severity: Severity::Error,
        subsystem: "key",
        title: "volume is not encrypted",
        hint: "nothing to do",
    },
    CodeEntry {
        code: "ENG-E-0801",
        severity: Severity::Error,
        subsystem: "key",
        title: "keybag unreadable",
        hint: "the keybag block is corrupt; restore from backup",
    },
    CodeEntry {
        code: "ENG-E-0802",
        severity: Severity::Error,
        subsystem: "key",
        title: "passphrase required",
        hint: "supply `--passphrase-file`, `--passphrase-fd` or `--passphrase-env`",
    },
    CodeEntry {
        code: "ENG-E-0803",
        severity: Severity::Error,
        subsystem: "key",
        title: "passphrase rejected",
        hint: "verify the passphrase, or use a recovery key if one was added",
    },
    CodeEntry {
        code: "ENG-E-0804",
        severity: Severity::Error,
        subsystem: "key",
        title: "rekey failed",
        hint: "the old keybag is intact; retry",
    },
    CodeEntry {
        code: "ENG-E-0805",
        severity: Severity::Error,
        subsystem: "key",
        title: "passphrase source unreadable",
        hint: "check the file path, fd or variable name",
    },
    CodeEntry {
        code: "ENG-E-0806",
        severity: Severity::Error,
        subsystem: "key",
        title: "key slot operation refused",
        hint: "run `key slots` to see slot states and indices",
    },
    CodeEntry {
        code: "ENG-E-0807",
        severity: Severity::Error,
        subsystem: "key",
        title: "keybag header rejected",
        hint: "the on-disk keybag pair is unchanged",
    },
    // ── Session (0900–0999) ──
    CodeEntry {
        code: "ENG-E-0900",
        severity: Severity::Error,
        subsystem: "session",
        title: "mountpoint not accessible",
        hint: "check the path and that the filesystem is mounted",
    },
    CodeEntry {
        code: "ENG-E-0901",
        severity: Severity::Error,
        subsystem: "session",
        title: "not an ENGRAM mountpoint",
        hint: "the virtual control xattr is absent",
    },
    CodeEntry {
        code: "ENG-E-0902",
        severity: Severity::Error,
        subsystem: "session",
        title: "image is mounted read-write",
        hint: "unmount first (`engramctl session unmount <mountpoint>`)",
    },
    CodeEntry {
        code: "ENG-E-0903",
        severity: Severity::Error,
        subsystem: "session",
        title: "mount failed",
        hint: "check FUSE availability and the mountpoint",
    },
    CodeEntry {
        code: "ENG-E-0904",
        severity: Severity::Error,
        subsystem: "session",
        title: "fusermount not found",
        hint: "unmount manually with `umount <mountpoint>`",
    },
    CodeEntry {
        code: "ENG-E-0905",
        severity: Severity::Error,
        subsystem: "session",
        title: "timed out waiting for the online operation",
        hint: "poll with `engramctl session status <mountpoint>`",
    },
    CodeEntry {
        code: "ENG-E-0906",
        severity: Severity::Error,
        subsystem: "session",
        title: "online operation reported an error",
        hint: "see `data.state` for the reported message",
    },
    CodeEntry {
        code: "ENG-E-0907",
        severity: Severity::Error,
        subsystem: "session",
        title: "control xattr write rejected",
        hint: "the control interface exists on the mount root only",
    },
    // ── Diag (1000–1099) ──
    CodeEntry {
        code: "ENG-E-1000",
        severity: Severity::Error,
        subsystem: "diag",
        title: "bundle output path unusable",
        hint: "choose an empty or new directory",
    },
    CodeEntry {
        code: "ENG-E-1001",
        severity: Severity::Error,
        subsystem: "diag",
        title: "bundle directory not empty",
        hint: "pass `--yes` to write into it anyway",
    },
    CodeEntry {
        code: "ENG-E-1002",
        severity: Severity::Error,
        subsystem: "diag",
        title: "bundle write failed",
        hint: "check free space and permissions on the target",
    },
    // ── Info codes ──
    CodeEntry {
        code: "ENG-I-0001",
        severity: Severity::Info,
        subsystem: "global",
        title: "command completed with no results",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0002",
        severity: Severity::Info,
        subsystem: "global",
        title: "verbose tracing enabled",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0003",
        severity: Severity::Info,
        subsystem: "global",
        title: "legacy single-volume image",
        hint: "reformat with the current mkfs to gain multi-volume support",
    },
    CodeEntry {
        code: "ENG-I-0004",
        severity: Severity::Info,
        subsystem: "global",
        title: "dry run - no changes were written",
        hint: "rerun without `--dry-run` to apply",
    },
    CodeEntry {
        code: "ENG-I-0101",
        severity: Severity::Info,
        subsystem: "container",
        title: "container created",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0301",
        severity: Severity::Info,
        subsystem: "snapshot",
        title: "snapshot is metadata-only",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0401",
        severity: Severity::Info,
        subsystem: "health",
        title: "check clean",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0402",
        severity: Severity::Info,
        subsystem: "health",
        title: "scrub resumed from saved state",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0501",
        severity: Severity::Info,
        subsystem: "space",
        title: "no fragmented files found",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0601",
        severity: Severity::Info,
        subsystem: "file",
        title: "clone consumed no data blocks",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0701",
        severity: Severity::Info,
        subsystem: "replication",
        title: "stream written to stdout",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0801",
        severity: Severity::Info,
        subsystem: "key",
        title: "data unchanged by rekey; same VEK",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0901",
        severity: Severity::Info,
        subsystem: "session",
        title: "online operation triggered",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-0902",
        severity: Severity::Info,
        subsystem: "session",
        title: "flag has no effect for read-only mounts",
        hint: "",
    },
    CodeEntry {
        code: "ENG-I-1001",
        severity: Severity::Info,
        subsystem: "diag",
        title: "bundle written",
        hint: "",
    },
    // ── Warning codes ──
    CodeEntry {
        code: "ENG-W-0001",
        severity: Severity::Warning,
        subsystem: "global",
        title: "output truncated for text rendering",
        hint: "use `--format json` for the full result",
    },
    CodeEntry {
        code: "ENG-W-0101",
        severity: Severity::Warning,
        subsystem: "container",
        title: "image sub-version newer than this build",
        hint: "upgrade engramctl before writing to this image",
    },
    CodeEntry {
        code: "ENG-W-0102",
        severity: Severity::Warning,
        subsystem: "container",
        title: "rollback reclaimed orphan blocks",
        hint: "expected after a crash; run `health check` to confirm",
    },
    CodeEntry {
        code: "ENG-W-0201",
        severity: Severity::Warning,
        subsystem: "volume",
        title: "volume is over quota",
        hint: "raise the quota or free space in the volume",
    },
    CodeEntry {
        code: "ENG-W-0202",
        severity: Severity::Warning,
        subsystem: "volume",
        title: "reserves exceed 90% of the container",
        hint: "lower a reserve to keep headroom",
    },
    CodeEntry {
        code: "ENG-W-0301",
        severity: Severity::Warning,
        subsystem: "snapshot",
        title: "internal snapshot present",
        hint: "an online fsck may have been interrupted; delete it if idle",
    },
    CodeEntry {
        code: "ENG-W-0302",
        severity: Severity::Warning,
        subsystem: "snapshot",
        title: "snapshot count above the auto-prune limit",
        hint: "delete snapshots you no longer need",
    },
    CodeEntry {
        code: "ENG-W-0400",
        severity: Severity::Warning,
        subsystem: "health",
        title: "filesystem check found warnings",
        hint: "review the findings list",
    },
    CodeEntry {
        code: "ENG-W-0401",
        severity: Severity::Warning,
        subsystem: "health",
        title: "use-after-free detected; not auto-repairable",
        hint: "restore from a snapshot; structural corruption",
    },
    CodeEntry {
        code: "ENG-W-0402",
        severity: Severity::Warning,
        subsystem: "health",
        title: "inodes without checksums (pre-v4 format)",
        hint: "rewriting the files migrates them",
    },
    CodeEntry {
        code: "ENG-W-0403",
        severity: Severity::Warning,
        subsystem: "health",
        title: "integrity level is ScrubRecommended",
        hint: "run `engramctl health scrub <image> --full`",
    },
    CodeEntry {
        code: "ENG-W-0404",
        severity: Severity::Warning,
        subsystem: "health",
        title: "scrub transient retries occurred",
        hint: "the backing device may be degrading",
    },
    CodeEntry {
        code: "ENG-W-0500",
        severity: Severity::Warning,
        subsystem: "space",
        title: "free space below 10%",
        hint: "delete snapshots or grow the container",
    },
    CodeEntry {
        code: "ENG-W-0501",
        severity: Severity::Warning,
        subsystem: "space",
        title: "fragmentation above threshold",
        hint: "run `engramctl space defrag <image> --yes`",
    },
    CodeEntry {
        code: "ENG-W-0502",
        severity: Severity::Warning,
        subsystem: "space",
        title: "backing filesystem does not support PUNCH_HOLE",
        hint: "trim is a no-op here; no space is reclaimed",
    },
    CodeEntry {
        code: "ENG-W-0503",
        severity: Severity::Warning,
        subsystem: "space",
        title: "defrag skipped compressed or small files",
        hint: "expected: files under 16 blocks are not defragmented",
    },
    CodeEntry {
        code: "ENG-W-0601",
        severity: Severity::Warning,
        subsystem: "file",
        title: "file is not compressible",
        hint: "left uncompressed by design",
    },
    CodeEntry {
        code: "ENG-W-0602",
        severity: Severity::Warning,
        subsystem: "file",
        title: "clone shares blocks with snapshots",
        hint: "deleting the source will not free space",
    },
    CodeEntry {
        code: "ENG-W-0701",
        severity: Severity::Warning,
        subsystem: "replication",
        title: "receiving into a non-empty volume",
        hint: "incremental streams require the matching parent state",
    },
    CodeEntry {
        code: "ENG-W-0801",
        severity: Severity::Warning,
        subsystem: "key",
        title: "passphrase given on the command line",
        hint: "use `--passphrase-file` or `--passphrase-fd` instead",
    },
    CodeEntry {
        code: "ENG-W-0802",
        severity: Severity::Warning,
        subsystem: "key",
        title: "terminal echo could not be disabled",
        hint: "run non-interactively with `--passphrase-file`",
    },
    CodeEntry {
        code: "ENG-W-0803",
        severity: Severity::Warning,
        subsystem: "key",
        title: "recovery key shown once; it is not stored anywhere",
        hint: "write it down now; losing it and every passphrase seals the volume",
    },
    CodeEntry {
        code: "ENG-W-0804",
        severity: Severity::Warning,
        subsystem: "key",
        title: "keybag older than the container watermark was imported",
        hint: "credentials revoked after the backup open the volume again; rekey now",
    },
    CodeEntry {
        code: "ENG-W-0901",
        severity: Severity::Warning,
        subsystem: "session",
        title: "image is mounted; results are point-in-time",
        hint: "unmount for a stable result",
    },
    CodeEntry {
        code: "ENG-W-0902",
        severity: Severity::Warning,
        subsystem: "session",
        title: "an online operation is already running",
        hint: "wait for it to finish",
    },
    CodeEntry {
        code: "ENG-W-0903",
        severity: Severity::Warning,
        subsystem: "session",
        title: "stale lock file removed",
        hint: "the previous holder is no longer running",
    },
    CodeEntry {
        code: "ENG-W-1001",
        severity: Severity::Warning,
        subsystem: "diag",
        title: "bundle collected with errors",
        hint: "some sections are missing; see `sections_failed`",
    },
];

#[cfg(test)]
#[path = "diag_test.rs"]
mod tests;
