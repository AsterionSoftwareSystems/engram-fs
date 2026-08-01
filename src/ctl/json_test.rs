//! Tests for `ctl::json`. Spec §11.1: escaping, pretty vs compact
//! byte-exactness, key-order preservation, `push_bytes` / `push_time` shapes,
//! envelope shape for ok / warning / error.

use super::*;
use crate::ctl::diag::{Diagnostic, Severity, Status};

fn esc(s: &str) -> String {
    let mut out = String::new();
    escape_into(&mut out, s);
    out
}

// ---------------------------------------------------------------- escaping --

#[test]
fn escapes_quote_and_backslash() {
    assert_eq!(esc(r#"a"b"#), r#"a\"b"#);
    assert_eq!(esc(r"a\b"), r"a\\b");
    assert_eq!(esc(r#"\"#), r"\\");
}

#[test]
fn escapes_short_form_control_characters() {
    assert_eq!(esc("\n"), "\\n");
    assert_eq!(esc("\r"), "\\r");
    assert_eq!(esc("\t"), "\\t");
    assert_eq!(esc("\u{0008}"), "\\b");
    assert_eq!(esc("\u{000c}"), "\\f");
}

#[test]
fn escapes_other_control_characters_as_u00xx() {
    assert_eq!(esc("\u{0000}"), "\\u0000");
    assert_eq!(esc("\u{0001}"), "\\u0001");
    assert_eq!(esc("\u{001f}"), "\\u001f");
    // 0x20 is a printable space and is never escaped.
    assert_eq!(esc(" "), " ");
}

#[test]
fn does_not_escape_slash_or_non_ascii() {
    assert_eq!(esc("/srv/engram/main.img"), "/srv/engram/main.img");
    assert_eq!(esc("caf\u{e9}"), "caf\u{e9}");
    assert_eq!(esc("\u{4e2d}\u{6587}"), "\u{4e2d}\u{6587}");
    // DEL is above 0x1f and is passed through per §3.3.
    assert_eq!(esc("\u{007f}"), "\u{007f}");
}

#[test]
fn escaping_is_applied_to_keys_too() {
    let v = JsonValue::Object(vec![("a\"b".to_string(), JsonValue::u(1))]);
    assert_eq!(to_string(&v, true), r#"{"a\"b":1}"#);
}

// -------------------------------------------------------- pretty / compact --

#[test]
fn pretty_output_is_byte_exact() {
    let v = JsonValue::obj(vec![
        ("name", JsonValue::s("root")),
        ("used_blocks", JsonValue::u(98234)),
        ("encrypted", JsonValue::b(false)),
        (
            "nested",
            JsonValue::obj(vec![("depth", JsonValue::u(2))]),
        ),
        (
            "list",
            JsonValue::arr(vec![JsonValue::u(1), JsonValue::u(2)]),
        ),
    ]);
    let expected = "{\n  \"name\": \"root\",\n  \"used_blocks\": 98234,\n  \"encrypted\": false,\n  \"nested\": {\n    \"depth\": 2\n  },\n  \"list\": [\n    1,\n    2\n  ]\n}";
    assert_eq!(to_string(&v, false), expected);
}

#[test]
fn compact_output_is_byte_exact() {
    let v = JsonValue::obj(vec![
        ("name", JsonValue::s("root")),
        (
            "list",
            JsonValue::arr(vec![JsonValue::u(1), JsonValue::u(2)]),
        ),
    ]);
    assert_eq!(to_string(&v, true), r#"{"name":"root","list":[1,2]}"#);
}

#[test]
fn compact_output_has_no_whitespace() {
    let v = JsonValue::obj(vec![(
        "a",
        JsonValue::obj(vec![("b", JsonValue::arr(vec![JsonValue::s("c")]))]),
    )]);
    let s = to_string(&v, true);
    assert!(!s.contains(' '), "compact output contained a space: {}", s);
    assert!(!s.contains('\n'));
}

#[test]
fn empty_containers_render_inline_in_both_modes() {
    let v = JsonValue::obj(vec![
        ("data", JsonValue::Object(Vec::new())),
        ("diagnostics", JsonValue::arr(Vec::new())),
    ]);
    assert_eq!(to_string(&v, true), r#"{"data":{},"diagnostics":[]}"#);
    assert_eq!(
        to_string(&v, false),
        "{\n  \"data\": {},\n  \"diagnostics\": []\n}"
    );
}

#[test]
fn output_never_ends_with_a_newline() {
    let v = JsonValue::obj(vec![("a", JsonValue::u(1))]);
    assert!(!to_string(&v, false).ends_with('\n'));
    assert!(!to_string(&v, true).ends_with('\n'));
}

#[test]
fn scalars_render_as_documents() {
    assert_eq!(to_string(&JsonValue::Null, true), "null");
    assert_eq!(to_string(&JsonValue::b(true), true), "true");
    assert_eq!(to_string(&JsonValue::i(-7), true), "-7");
    assert_eq!(to_string(&JsonValue::u(u64::MAX), true), "18446744073709551615");
}

#[test]
fn large_u64_is_not_quoted() {
    // Above 2^53 and still a JSON number (§3.3).
    let v = JsonValue::u(9_007_199_254_740_993);
    assert_eq!(to_string(&v, true), "9007199254740993");
}

// -------------------------------------------------------------- key order --

#[test]
fn key_order_is_insertion_order_not_sorted() {
    let v = JsonValue::obj(vec![
        ("zulu", JsonValue::u(1)),
        ("alpha", JsonValue::u(2)),
        ("mike", JsonValue::u(3)),
    ]);
    assert_eq!(to_string(&v, true), r#"{"zulu":1,"alpha":2,"mike":3}"#);
}

#[test]
fn insert_appends_new_keys_and_replaces_in_place() {
    let mut v = JsonValue::obj(vec![("a", JsonValue::u(1)), ("b", JsonValue::u(2))]);
    v.insert("c", JsonValue::u(3));
    v.insert("a", JsonValue::u(9));
    assert_eq!(to_string(&v, true), r#"{"a":9,"b":2,"c":3}"#);
}

#[test]
fn insert_on_non_object_is_a_no_op() {
    let mut v = JsonValue::arr(vec![JsonValue::u(1)]);
    v.insert("a", JsonValue::u(2));
    assert_eq!(to_string(&v, true), "[1]");
}

#[test]
fn get_and_is_empty_object() {
    let v = JsonValue::obj(vec![("a", JsonValue::u(1))]);
    assert_eq!(v.get("a"), Some(&JsonValue::UInt(1)));
    assert_eq!(v.get("missing"), None);
    assert!(!v.is_empty_object());
    assert!(JsonValue::Object(Vec::new()).is_empty_object());
    // An empty array is not an empty object.
    assert!(!JsonValue::arr(Vec::new()).is_empty_object());
    assert!(!JsonValue::Null.is_empty_object());
    assert_eq!(JsonValue::Null.get("a"), None);
}

// ------------------------------------------------------------ pct / ratio --

#[test]
fn pct_emits_exactly_two_decimals() {
    assert_eq!(to_string(&JsonValue::pct(118233, 262144), true), "45.10");
    assert_eq!(to_string(&JsonValue::pct(1, 3), true), "33.33");
    assert_eq!(to_string(&JsonValue::pct(1, 1), true), "100.00");
    assert_eq!(to_string(&JsonValue::pct(0, 100), true), "0.00");
}

#[test]
fn pct_with_zero_denominator_is_zero_not_null() {
    assert_eq!(to_string(&JsonValue::pct(5, 0), true), "0.00");
}

#[test]
fn ratio_emits_four_decimals_and_rejects_non_finite() {
    assert_eq!(to_string(&JsonValue::ratio(0.41323), true), "0.4132");
    assert_eq!(to_string(&JsonValue::ratio(1.23456789), true), "1.2346");
    assert_eq!(JsonValue::ratio(f64::NAN), JsonValue::Null);
    assert_eq!(JsonValue::ratio(f64::INFINITY), JsonValue::Null);
    assert_eq!(to_string(&JsonValue::ratio(f64::NAN), true), "null");
}

#[test]
fn non_finite_float_renders_as_null() {
    assert_eq!(to_string(&JsonValue::Float(f64::NAN), true), "null");
    assert_eq!(to_string(&JsonValue::Float(f64::NEG_INFINITY), true), "null");
    // Negative zero never carries a sign.
    assert_eq!(to_string(&JsonValue::Float(-0.0), true), "0.00");
}

// --------------------------------------------------- push_bytes/push_time --

#[test]
fn push_bytes_appends_the_raw_and_human_pair() {
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    JsonValue::push_bytes(&mut pairs, "total_size", 1_073_741_824);
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].0, "total_size_bytes");
    assert_eq!(pairs[0].1, JsonValue::UInt(1_073_741_824));
    assert_eq!(pairs[1].0, "total_size_human");
    assert_eq!(pairs[1].1, JsonValue::Str("1.0 GiB".to_string()));
}

#[test]
fn push_bytes_handles_zero() {
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    JsonValue::push_bytes(&mut pairs, "used", 0);
    assert_eq!(pairs[1].1, JsonValue::Str("0 B".to_string()));
}

#[test]
fn push_time_appends_the_rfc3339_and_ns_pair() {
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    JsonValue::push_time(&mut pairs, "created", 1_785_920_575_000_000_000);
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].0, "created_at");
    assert_eq!(
        pairs[0].1,
        // 1785920575 s since the epoch. Spec §10.2 prints "2026-08-01" for
        // this value; that is a typo in the hand-written example — the real
        // civil date is 2026-08-05 (`date -u -d @1785920575`).
        JsonValue::Str("2026-08-05T09:02:55Z".to_string())
    );
    assert_eq!(pairs[1].0, "created_at_ns");
    assert_eq!(pairs[1].1, JsonValue::UInt(1_785_920_575_000_000_000));
}

#[test]
fn push_time_zero_is_the_epoch_never_null() {
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    JsonValue::push_time(&mut pairs, "modified", 0);
    assert_eq!(
        pairs[0].1,
        JsonValue::Str("1970-01-01T00:00:00Z".to_string())
    );
    assert_eq!(pairs[1].1, JsonValue::UInt(0));
}

// -------------------------------------------------------------- envelope --

fn envelope_keys(v: &JsonValue) -> Vec<String> {
    match v {
        JsonValue::Object(pairs) => pairs.iter().map(|p| p.0.clone()).collect(),
        _ => Vec::new(),
    }
}

#[test]
fn envelope_has_the_specified_key_order() {
    let env = envelope(
        "volume list",
        Status::Ok,
        JsonValue::obj(vec![("volume_count", JsonValue::u(3))]),
        &[],
    );
    assert_eq!(
        envelope_keys(&env),
        vec![
            "engramctl".to_string(),
            "command".to_string(),
            "status".to_string(),
            "timestamp".to_string(),
            "data".to_string(),
            "diagnostics".to_string(),
        ]
    );
    assert_eq!(env.get("engramctl"), Some(&JsonValue::Str("1".to_string())));
    assert_eq!(
        env.get("command"),
        Some(&JsonValue::Str("volume list".to_string()))
    );
    assert_eq!(env.get("status"), Some(&JsonValue::Str("ok".to_string())));
    assert_eq!(env.get("diagnostics"), Some(&JsonValue::Array(Vec::new())));
}

#[test]
fn envelope_timestamp_is_rfc3339_utc_seconds() {
    let env = envelope("diag version", Status::Ok, JsonValue::Object(Vec::new()), &[]);
    let ts = match env.get("timestamp") {
        Some(JsonValue::Str(s)) => s.clone(),
        _ => String::new(),
    };
    assert_eq!(ts.len(), 20, "unexpected timestamp: {}", ts);
    assert!(ts.ends_with('Z'));
    assert!(ts.contains('T'));
}

#[test]
fn envelope_status_words_for_warning_and_error() {
    let warn = envelope("health check", Status::Warning, JsonValue::Object(Vec::new()), &[]);
    assert_eq!(warn.get("status"), Some(&JsonValue::Str("warning".to_string())));
    let err = envelope("health check", Status::Error, JsonValue::Object(Vec::new()), &[]);
    assert_eq!(err.get("status"), Some(&JsonValue::Str("error".to_string())));
}

#[test]
fn envelope_wraps_non_object_data_defensively() {
    let env = envelope("diag codes", Status::Ok, JsonValue::arr(vec![JsonValue::u(1)]), &[]);
    match env.get("data") {
        Some(JsonValue::Object(pairs)) => {
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].0, "value");
        }
        other => panic!("data was not wrapped: {:?}", other),
    }
}

#[test]
fn envelope_orders_diagnostics_errors_then_warnings_then_infos() {
    let diags = vec![
        Diagnostic::new("ENG-I-0004", Severity::Info, "info one"),
        Diagnostic::new("ENG-W-0301", Severity::Warning, "warning one"),
        Diagnostic::new("ENG-E-0400", Severity::Error, "error one"),
        Diagnostic::new("ENG-W-0302", Severity::Warning, "warning two"),
    ];
    let env = envelope("health check", Status::Error, JsonValue::Object(Vec::new()), &diags);
    let codes: Vec<String> = match env.get("diagnostics") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(|d| match d.get("code") {
                Some(JsonValue::Str(s)) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    assert_eq!(
        codes,
        vec![
            "ENG-E-0400".to_string(),
            // stable within a severity: emission order preserved
            "ENG-W-0301".to_string(),
            "ENG-W-0302".to_string(),
            "ENG-I-0004".to_string(),
        ]
    );
}

#[test]
fn error_envelope_has_empty_data_and_one_diagnostic() {
    let err = crate::ctl::diag::CtlError::new("ENG-E-0100", "cannot open image");
    let env = error_envelope("container show", &err);
    assert_eq!(env.get("status"), Some(&JsonValue::Str("error".to_string())));
    match env.get("data") {
        Some(v) => assert!(v.is_empty_object()),
        None => panic!("no data key"),
    }
    match env.get("diagnostics") {
        Some(JsonValue::Array(items)) => assert_eq!(items.len(), 1),
        other => panic!("unexpected diagnostics: {:?}", other),
    }
}

#[test]
fn schema_envelope_shape() {
    let schema = schema_envelope(
        "volume list",
        JsonValue::obj(vec![("volume_count", JsonValue::s("u64"))]),
    );
    assert_eq!(
        envelope_keys(&schema),
        vec![
            "command".to_string(),
            "envelope".to_string(),
            "data".to_string()
        ]
    );
    let env = schema.get("envelope").cloned().unwrap_or(JsonValue::Null);
    assert_eq!(
        env.get("status"),
        Some(&JsonValue::Str("enum:ok|warning|error".to_string()))
    );
    assert!(schema.get("data").is_some());
}
