//! JSON value model and emitter for `engramctl`.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §3.1 (envelope), §3.2 (field naming),
//! §3.3 (emission mechanics), §5.4 (frozen signatures).
//!
//! Hand-rolled: the crate has no `serde` dependency and never will.
//!
//! Emission rules honoured here:
//!   * `Object` is an ordered `Vec<(String, JsonValue)>` — insertion order is
//!     the wire order, never sorted, never a `HashMap`.
//!   * Escaping covers `"`, `\` and every control character below `0x20`;
//!     `/` and non-ASCII are passed through verbatim (UTF-8 out).
//!   * Pretty output is 2-space indented, one element per line, `": "` after a
//!     key. `--compact` output carries no whitespace at all.
//!   * No trailing newline is produced by `to_string`; the caller adds exactly
//!     one (§0.5).

use std::fmt::Write as _;

use super::diag::{CtlError, Diagnostic, Status};
use super::table::{human_bytes, rfc3339_from_ns, rfc3339_now};

/// A JSON document node.
///
/// `Object` keeps insertion order because the envelope and every `data` block
/// have a specified key order (§3.1, §3.3).
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    UInt(u64),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    /// Build an object from borrowed keys, preserving the given order.
    pub fn obj(pairs: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    /// Build an array.
    pub fn arr(items: Vec<JsonValue>) -> JsonValue {
        JsonValue::Array(items)
    }

    /// Build a string.
    pub fn s(v: impl Into<String>) -> JsonValue {
        JsonValue::Str(v.into())
    }

    /// Build an unsigned integer. Values above 2^53 are still emitted as
    /// numbers (§3.3); consumers needing exactness parse as u64.
    pub fn u(v: u64) -> JsonValue {
        JsonValue::UInt(v)
    }

    /// Build a signed integer.
    pub fn i(v: i64) -> JsonValue {
        JsonValue::Int(v)
    }

    /// Build a boolean.
    pub fn b(v: bool) -> JsonValue {
        JsonValue::Bool(v)
    }

    /// Two-decimal percentage in `[0, 100]`. A zero denominator yields `0.00`
    /// (§3.2); a non-finite quotient yields `Null`.
    pub fn pct(part: u64, whole: u64) -> JsonValue {
        if whole == 0 {
            return JsonValue::Float(0.0);
        }
        let v = (part as f64) * 100.0 / (whole as f64);
        if !v.is_finite() {
            return JsonValue::Null;
        }
        JsonValue::Float(round_to(v, 100.0))
    }

    /// Four-decimal ratio (compression). Non-finite yields `Null`.
    pub fn ratio(v: f64) -> JsonValue {
        if !v.is_finite() {
            return JsonValue::Null;
        }
        JsonValue::Float(round_to(v, 10_000.0))
    }

    /// Append the `_bytes` + `_human` pair required by §3.2 for every byte
    /// quantity. `push_bytes(&mut pairs, "total_size", n)` appends
    /// `("total_size_bytes", UInt(n))` then `("total_size_human", Str(..))`.
    pub fn push_bytes(pairs: &mut Vec<(String, JsonValue)>, base: &str, bytes: u64) {
        pairs.push((format!("{}_bytes", base), JsonValue::UInt(bytes)));
        pairs.push((format!("{}_human", base), JsonValue::Str(human_bytes(bytes))));
    }

    /// Append the `_at` + `_at_ns` pair required by §3.2 for every timestamp.
    /// `push_time(&mut pairs, "created", ns)` appends `("created_at", Str(..))`
    /// then `("created_at_ns", UInt(ns))`. A raw `0` renders as the epoch; a
    /// missing timestamp is never `null`.
    pub fn push_time(pairs: &mut Vec<(String, JsonValue)>, base: &str, ns: u64) {
        pairs.push((format!("{}_at", base), JsonValue::Str(rfc3339_from_ns(ns))));
        pairs.push((format!("{}_at_ns", base), JsonValue::UInt(ns)));
    }

    /// Set a key on an object. Replaces in place when the key already exists
    /// (order preserved), appends otherwise. No-op on a non-object.
    pub fn insert(&mut self, key: &str, value: JsonValue) {
        if let JsonValue::Object(pairs) = self {
            for pair in pairs.iter_mut() {
                if pair.0 == key {
                    pair.1 = value;
                    return;
                }
            }
            pairs.push((key.to_string(), value));
        }
    }

    /// Look up a key on an object. `None` for any other node.
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(pairs) => pairs.iter().find(|p| p.0 == key).map(|p| &p.1),
            _ => None,
        }
    }

    /// True for `Object` with no keys. False for every other node, including
    /// an empty array.
    pub fn is_empty_object(&self) -> bool {
        matches!(self, JsonValue::Object(pairs) if pairs.is_empty())
    }
}

/// Round `v` so that `v * scale` is integral (2 decimals for `scale = 100`).
fn round_to(v: f64, scale: f64) -> f64 {
    let scaled = v * scale;
    if !scaled.is_finite() {
        return v;
    }
    scaled.round() / scale
}

/// Append `s` to `out` with JSON string escaping applied (§3.3).
///
/// Escapes `"`, `\`, the five short forms (`\n \r \t \b \f`) and every other
/// control character below `0x20` as `\u00xx`. `/` is not escaped and
/// non-ASCII passes through as UTF-8. The quotes themselves are not written.
pub fn escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

/// Write a float per §3.2: two decimals for percentages, four for ratios.
///
/// `pct` and `ratio` pre-round their values, so the stored number is a
/// multiple of `0.01` or `0.0001`. Four decimals are emitted and the trailing
/// pair is dropped when it is `00`, which yields `45.10` for a percentage and
/// `0.4132` for a ratio. Non-finite values are emitted as `null` (JSON has no
/// NaN or infinity).
fn write_float(out: &mut String, v: f64) {
    if !v.is_finite() {
        out.push_str("null");
        return;
    }
    // Normalise -0.0 so the output never carries a stray sign.
    let v = if v == 0.0 { 0.0 } else { v };
    let full = format!("{:.4}", v);
    match full.strip_suffix("00") {
        Some(trimmed) => out.push_str(trimmed),
        None => out.push_str(&full),
    }
}

/// Append `level * 2` spaces.
fn push_indent(out: &mut String, level: usize) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

/// Serialise `v` into `out`. `indent` is the current nesting level (0 at the
/// document root); `compact` selects the single-line form.
pub fn write_value(out: &mut String, v: &JsonValue, indent: usize, compact: bool) {
    match v {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::UInt(n) => {
            let _ = write!(out, "{}", n);
        }
        JsonValue::Int(n) => {
            let _ = write!(out, "{}", n);
        }
        JsonValue::Float(f) => write_float(out, *f),
        JsonValue::Str(s) => {
            out.push('"');
            escape_into(out, s);
            out.push('"');
        }
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if !compact {
                    out.push('\n');
                    push_indent(out, indent + 1);
                }
                write_value(out, item, indent + 1, compact);
            }
            if !compact {
                out.push('\n');
                push_indent(out, indent);
            }
            out.push(']');
        }
        JsonValue::Object(pairs) => {
            if pairs.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (idx, (key, value)) in pairs.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if !compact {
                    out.push('\n');
                    push_indent(out, indent + 1);
                }
                out.push('"');
                escape_into(out, key);
                out.push('"');
                out.push(':');
                if !compact {
                    out.push(' ');
                }
                write_value(out, value, indent + 1, compact);
            }
            if !compact {
                out.push('\n');
                push_indent(out, indent);
            }
            out.push('}');
        }
    }
}

/// Serialise a document. No trailing newline — the renderer adds exactly one.
pub fn to_string(v: &JsonValue, compact: bool) -> String {
    let mut out = String::new();
    write_value(&mut out, v, 0, compact);
    out
}

/// Build the §3.1 envelope.
///
/// Key order is fixed: `engramctl`, `command`, `status`, `timestamp`, `data`,
/// `diagnostics`. `data` must be an object; anything else is defensively
/// wrapped as `{ "value": <data> }`. Diagnostics are stably ordered errors →
/// warnings → infos, preserving emission order within a severity.
pub fn envelope(
    command: &str,
    status: Status,
    data: JsonValue,
    diagnostics: &[Diagnostic],
) -> JsonValue {
    let data = match data {
        JsonValue::Object(_) => data,
        other => JsonValue::obj(vec![("value", other)]),
    };
    let mut ordered: Vec<&Diagnostic> = diagnostics.iter().collect();
    ordered.sort_by_key(|d| d.severity);
    JsonValue::obj(vec![
        ("engramctl", JsonValue::s(super::ENVELOPE_VERSION)),
        ("command", JsonValue::s(command)),
        ("status", JsonValue::s(status.as_str())),
        ("timestamp", JsonValue::s(rfc3339_now())),
        ("data", data),
        (
            "diagnostics",
            JsonValue::arr(ordered.iter().map(|d| d.to_json()).collect()),
        ),
    ])
}

/// Envelope for a fatal `CtlError`: `status: "error"`, empty `data`, the error
/// itself as the single diagnostic.
pub fn error_envelope(command: &str, err: &CtlError) -> JsonValue {
    let diagnostic = err.to_diagnostic();
    envelope(
        command,
        Status::Error,
        JsonValue::Object(Vec::new()),
        &[diagnostic],
    )
}

/// Machine-readable description of the envelope itself, used by
/// `--json-schema`.
fn envelope_schema() -> JsonValue {
    JsonValue::obj(vec![
        ("engramctl", JsonValue::s("string")),
        ("command", JsonValue::s("string")),
        ("status", JsonValue::s("enum:ok|warning|error")),
        ("timestamp", JsonValue::s("rfc3339")),
        ("data", JsonValue::s("object")),
        (
            "diagnostics",
            JsonValue::arr(vec![JsonValue::obj(vec![
                ("code", JsonValue::s("string")),
                ("severity", JsonValue::s("enum:info|warning|error")),
                ("message", JsonValue::s("string")),
                ("hint", JsonValue::s("string|null")),
                ("context", JsonValue::s("object")),
            ])]),
        ),
    ])
}

/// Build the `--json-schema` document for one command (§7.7):
/// `{ "command": ..., "envelope": {...}, "data": <data_schema> }`.
pub fn schema_envelope(command: &str, data_schema: JsonValue) -> JsonValue {
    JsonValue::obj(vec![
        ("command", JsonValue::s(command)),
        ("envelope", envelope_schema()),
        ("data", data_schema),
    ])
}

#[cfg(test)]
#[path = "json_test.rs"]
mod tests;
