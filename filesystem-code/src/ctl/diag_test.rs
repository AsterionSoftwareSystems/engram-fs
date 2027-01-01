//! Tests for `ctl::diag`. Spec §11.1: `REGISTRY` sorted, unique, regex-shaped,
//! class letter matching severity; `CtlError` exit-code mapping for all three
//! classes; plus the §3.4 text rendering contract.

use super::*;
use crate::ctl::json::JsonValue;

/// `^ENG-[EWI]-\d{4}$`, hand-rolled — the crate has no regex dependency.
fn code_shape_ok(code: &str) -> bool {
    let bytes = code.as_bytes();
    if bytes.len() != 10 {
        return false;
    }
    if &bytes[0..4] != b"ENG-" {
        return false;
    }
    if !matches!(bytes[4], b'E' | b'W' | b'I') {
        return false;
    }
    if bytes[5] != b'-' {
        return false;
    }
    bytes[6..10].iter().all(|b| b.is_ascii_digit())
}

fn class_letter(severity: Severity) -> u8 {
    match severity {
        Severity::Error => b'E',
        Severity::Warning => b'W',
        Severity::Info => b'I',
    }
}

// ---------------------------------------------------------------- registry --

#[test]
fn registry_is_sorted_by_code() {
    for pair in REGISTRY.windows(2) {
        if let [a, b] = pair {
            assert!(
                a.code < b.code,
                "registry out of order: {} before {}",
                a.code,
                b.code
            );
        }
    }
}

#[test]
fn registry_codes_are_unique() {
    let mut seen: Vec<&str> = REGISTRY.iter().map(|e| e.code).collect();
    let total = seen.len();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), total, "duplicate code in REGISTRY");
}

#[test]
fn registry_codes_are_well_shaped() {
    for entry in REGISTRY {
        assert!(code_shape_ok(entry.code), "bad code shape: {}", entry.code);
    }
}

#[test]
fn registry_class_letter_matches_severity() {
    for entry in REGISTRY {
        let letter = entry.code.as_bytes().get(4).copied().unwrap_or(b'?');
        assert_eq!(
            letter,
            class_letter(entry.severity),
            "class letter of {} does not match its severity",
            entry.code
        );
    }
}

#[test]
fn registry_entries_carry_a_subsystem_and_title() {
    for entry in REGISTRY {
        assert!(!entry.subsystem.is_empty(), "{} has no subsystem", entry.code);
        assert!(!entry.title.is_empty(), "{} has no title", entry.code);
    }
}

#[test]
fn errors_and_warnings_carry_a_default_hint() {
    for entry in REGISTRY {
        if entry.severity != Severity::Info {
            assert!(
                !entry.hint.is_empty(),
                "{} needs a remediation hint",
                entry.code
            );
        }
    }
}

#[test]
fn registry_covers_every_subsystem_range() {
    for subsystem in [
        "global",
        "container",
        "volume",
        "snapshot",
        "health",
        "space",
        "file",
        "replication",
        "key",
        "session",
        "diag",
    ] {
        assert!(
            REGISTRY.iter().any(|e| e.subsystem == subsystem),
            "no codes for subsystem {}",
            subsystem
        );
    }
}

#[test]
fn lookup_finds_known_codes_and_rejects_others() {
    let entry = lookup("ENG-W-0502").expect("ENG-W-0502 is registered");
    assert_eq!(entry.severity, Severity::Warning);
    assert_eq!(entry.subsystem, "space");
    assert!(lookup("ENG-E-9999").is_none());
    assert!(lookup("").is_none());
    assert!(lookup("nonsense").is_none());
}

#[test]
fn lookup_agrees_with_a_linear_scan() {
    // Guards the binary search against a future ordering mistake.
    for entry in REGISTRY {
        let found = lookup(entry.code).expect("every registered code resolves");
        assert_eq!(found.code, entry.code);
    }
}

// ------------------------------------------------------------------ status --

#[test]
fn status_strings_and_exit_codes() {
    assert_eq!(Status::Ok.as_str(), "ok");
    assert_eq!(Status::Warning.as_str(), "warning");
    assert_eq!(Status::Error.as_str(), "error");
    assert_eq!(Status::Ok.exit_code(), 0);
    assert_eq!(Status::Warning.exit_code(), 1);
    assert_eq!(Status::Error.exit_code(), 2);
}

#[test]
fn status_worst_picks_the_more_severe() {
    assert_eq!(Status::worst(Status::Ok, Status::Ok), Status::Ok);
    assert_eq!(Status::worst(Status::Ok, Status::Warning), Status::Warning);
    assert_eq!(Status::worst(Status::Warning, Status::Ok), Status::Warning);
    assert_eq!(Status::worst(Status::Warning, Status::Error), Status::Error);
    assert_eq!(Status::worst(Status::Error, Status::Ok), Status::Error);
}

#[test]
fn severity_orders_errors_before_warnings_before_infos() {
    let mut severities = vec![Severity::Info, Severity::Error, Severity::Warning];
    severities.sort();
    assert_eq!(
        severities,
        vec![Severity::Error, Severity::Warning, Severity::Info]
    );
    assert_eq!(Severity::Error.as_str(), "error");
    assert_eq!(Severity::Warning.as_str(), "warning");
    assert_eq!(Severity::Info.as_str(), "info");
}

// -------------------------------------------------------------- diagnostic --

#[test]
fn diagnostic_defaults_its_hint_from_the_registry() {
    let d = Diagnostic::new(
        "ENG-W-0502",
        Severity::Warning,
        "backing filesystem does not support PUNCH_HOLE",
    );
    assert_eq!(
        d.hint.as_deref(),
        Some("trim is a no-op here; no space is reclaimed")
    );
}

#[test]
fn diagnostic_hint_builder_overrides_the_registry_default() {
    let d = Diagnostic::new("ENG-W-0502", Severity::Warning, "message").hint("do this instead");
    assert_eq!(d.hint.as_deref(), Some("do this instead"));
}

#[test]
fn info_codes_without_remediation_have_no_hint() {
    let d = Diagnostic::new("ENG-I-0401", Severity::Info, "check clean");
    assert_eq!(d.hint, None);
}

#[test]
fn diagnostic_json_has_all_five_keys_in_order() {
    let d = Diagnostic::new("ENG-W-0301", Severity::Warning, "internal snapshot")
        .ctx("snapshot", JsonValue::s("_fsck-1"))
        .ctx("volume_id", JsonValue::u(1));
    let json = d.to_json();
    match &json {
        JsonValue::Object(pairs) => {
            let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(keys, vec!["code", "severity", "message", "hint", "context"]);
        }
        _ => panic!("diagnostic must serialise as an object"),
    }
    let context = json.get("context").expect("context key");
    assert_eq!(context.get("snapshot"), Some(&JsonValue::s("_fsck-1")));
    assert_eq!(context.get("volume_id"), Some(&JsonValue::u(1)));
}

#[test]
fn diagnostic_context_defaults_to_an_empty_object() {
    let d = Diagnostic::new("ENG-I-0401", Severity::Info, "check clean");
    assert!(d.context.is_empty_object());
    let json = d.to_json();
    assert_eq!(json.get("hint"), Some(&JsonValue::Null));
}

#[test]
fn message_newlines_are_collapsed_for_the_one_line_contract() {
    let d = Diagnostic::new("ENG-E-0100", Severity::Error, "open image:\nno such file\n");
    assert_eq!(d.message, "open image: no such file");
    assert!(!d.render_text(false).contains("\n\n"));
}

// ----------------------------------------------------------------- errors --

#[test]
fn error_classes_map_to_exit_codes() {
    assert_eq!(CtlError::new("ENG-E-0100", "boom").exit_code(), 2);
    assert_eq!(CtlError::usage("ENG-E-0004", "bad flag").exit_code(), 3);
    assert_eq!(CtlError::busy("ENG-E-0902", "locked").exit_code(), 4);
    assert_eq!(CtlError::new("ENG-E-0100", "boom").class, ErrClass::Error);
    assert_eq!(CtlError::usage("ENG-E-0004", "x").class, ErrClass::Usage);
    assert_eq!(CtlError::busy("ENG-E-0902", "x").class, ErrClass::Busy);
}

#[test]
fn error_becomes_an_error_severity_diagnostic() {
    let err = CtlError::busy("ENG-E-0902", "image is locked by live PID 42")
        .ctx("pid", JsonValue::u(42));
    let d = err.to_diagnostic();
    assert_eq!(d.severity, Severity::Error);
    assert_eq!(d.code, "ENG-E-0902");
    assert_eq!(d.context.get("pid"), Some(&JsonValue::u(42)));
    assert_eq!(d.message, "image is locked by live PID 42");
}

#[test]
fn lib_prefixes_the_library_message_and_keeps_the_registry_hint() {
    let err = lib("ENG-E-0500", "load allocator", "bitmap read failed");
    assert_eq!(err.message, "load allocator: bitmap read failed");
    assert_eq!(
        err.hint.as_deref(),
        Some("the bitmap or refcount tree is unreadable")
    );
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn error_display_is_code_and_message() {
    let err = CtlError::new("ENG-E-0100", "cannot open");
    assert_eq!(format!("{}", err), "ENG-E-0100: cannot open");
}

// ---------------------------------------------------------------- rendering --

#[test]
fn text_rendering_matches_the_spec_column_layout() {
    let d = Diagnostic::new(
        "ENG-W-0502",
        Severity::Warning,
        "backing filesystem does not support PUNCH_HOLE",
    )
    .hint("no space is reclaimed; trim is a no-op on this filesystem");
    let rendered = d.render_text(false);
    let expected = concat!(
        "ENG-W-0502  warning  backing filesystem does not support PUNCH_HOLE\n",
        "            hint: no space is reclaimed; trim is a no-op on this filesystem\n"
    );
    assert_eq!(rendered, expected);
}

#[test]
fn rendered_lines_have_no_trailing_whitespace_and_one_newline() {
    for entry in REGISTRY {
        let d = Diagnostic::new(entry.code, entry.severity, entry.title);
        let rendered = d.render_text(false);
        assert!(rendered.ends_with('\n'));
        assert!(!rendered.ends_with("\n\n"));
        for line in rendered.trim_end_matches('\n').split('\n') {
            assert_eq!(line, line.trim_end(), "trailing whitespace in {:?}", line);
        }
    }
}

#[test]
fn hintless_diagnostics_render_a_single_line() {
    let d = Diagnostic::new("ENG-I-0401", Severity::Info, "check clean");
    assert_eq!(d.render_text(false), "ENG-I-0401  info     check clean\n");
}

#[test]
fn colour_paints_the_severity_token_only() {
    let d = Diagnostic::new("ENG-E-0400", Severity::Error, "filesystem check found errors");
    let plain = d.render_text(false);
    let painted = d.render_text(true);
    assert!(painted.contains("\x1b[31merror\x1b[0m"));
    assert!(!plain.contains('\x1b'));
    // Colour must not shift the message column.
    let strip = painted.replace("\x1b[31m", "").replace("\x1b[0m", "");
    assert_eq!(strip, plain);
}

#[test]
fn error_and_diagnostic_render_identically() {
    let err = CtlError::new("ENG-E-0400", "filesystem check found errors");
    assert_eq!(err.render_text(false), err.to_diagnostic().render_text(false));
}
