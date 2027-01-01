//! Tests for the grammar registry and the parser (§11.1).
//!
//! Coverage: every parse error path, the `--help` / `--version` /
//! `--json-schema` short-circuits, the `--`/`=` forms, and the block/byte
//! suffix parser including overflow.

use super::*;

fn argv(items: &[&str]) -> Vec<String> {
    let mut out = vec!["engramctl".to_string()];
    out.extend(items.iter().map(|s| s.to_string()));
    out
}

fn parse_ok(items: &[&str]) -> (Ctx, Invocation) {
    match parse(&argv(items)) {
        Ok(Parsed::Command(ctx, inv)) => (ctx, inv),
        Ok(_) => panic!("expected a command, got a short-circuit"),
        Err(e) => panic!("expected a command, got {}", e),
    }
}

fn parse_err(items: &[&str]) -> CtlError {
    match parse(&argv(items)) {
        Err(e) => e,
        Ok(_) => panic!("expected an error"),
    }
}

// ── Registry shape ─────────────────────────────────────────────────

#[test]
fn registry_is_sorted_and_unique() {
    let mut previous: Option<(&str, &str)> = None;
    for spec in COMMANDS {
        let key = (spec.object, spec.action);
        if let Some(prev) = previous {
            assert!(prev < key, "COMMANDS not sorted at {:?}", key);
        }
        previous = Some(key);
    }
}

#[test]
fn registry_names_are_lowercase_ascii() {
    for spec in COMMANDS {
        assert!(spec
            .object
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == '-'));
        assert!(spec
            .action
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == '-'));
        assert!(!spec.summary.is_empty());
        for flag in spec.flags {
            assert!(!flag.help.is_empty(), "{} {}", spec.object, flag.name);
        }
    }
}

#[test]
fn every_command_has_an_image_or_mount_target_where_expected() {
    for spec in COMMANDS {
        // Only these commands touch nothing on disk by target.
        let targetless = matches!(
            (spec.object, spec.action),
            ("diag", "codes") | ("diag", "version") | ("replication", "inspect")
        );
        assert_eq!(spec.targets.is_empty(), targetless, "{:?}", spec.action);
    }
}

#[test]
fn destructive_commands_match_the_spec_set() {
    let expected = [
        ("checkpoint", "rollback"),
        ("container", "create"),
        ("file", "decompress"),
        ("health", "repair"),
        ("key", "import-header"),
        ("key", "rekey"),
        ("key", "slot-remove"),
        ("replication", "receive"),
        ("session", "unmount"),
        ("snapshot", "delete"),
        ("space", "defrag"),
        ("space", "trim"),
        ("volume", "delete"),
    ];
    let mut actual: Vec<(&str, &str)> = COMMANDS
        .iter()
        .filter(|c| c.destructive)
        .map(|c| (c.object, c.action))
        .collect();
    actual.sort();
    assert_eq!(actual, expected);
}

#[test]
fn destructive_implies_mutating() {
    for spec in COMMANDS {
        assert!(!spec.destructive || spec.mutating, "{}", spec.action);
    }
}

// ── Short-circuits ─────────────────────────────────────────────────

#[test]
fn help_forms() {
    assert!(matches!(parse(&argv(&["--help"])), Ok(Parsed::Help(None, None))));
    assert!(matches!(parse(&argv(&["-h"])), Ok(Parsed::Help(None, None))));
    match parse(&argv(&["help", "volume"])) {
        Ok(Parsed::Help(object, action)) => {
            assert_eq!(object.as_deref(), Some("volume"));
            assert_eq!(action, None);
        }
        _ => panic!("expected object help"),
    }
    match parse(&argv(&["volume", "show", "--help"])) {
        Ok(Parsed::Help(object, action)) => {
            assert_eq!(object.as_deref(), Some("volume"));
            assert_eq!(action.as_deref(), Some("show"));
        }
        _ => panic!("expected action help"),
    }
}

#[test]
fn help_wins_over_a_broken_invocation() {
    // Missing targets and an unknown flag must not defeat `--help`.
    assert!(matches!(
        parse(&argv(&["volume", "set", "--nonsense", "--help"])),
        Ok(Parsed::Help(_, _))
    ));
}

#[test]
fn version_and_schema_short_circuit() {
    assert!(matches!(parse(&argv(&["--version"])), Ok(Parsed::Version)));
    match parse(&argv(&["--json-schema", "snapshot", "list"])) {
        Ok(Parsed::Schema(object, action)) => {
            assert_eq!(object.as_deref(), Some("snapshot"));
            assert_eq!(action.as_deref(), Some("list"));
        }
        _ => panic!("expected a schema request"),
    }
}

#[test]
fn format_value_is_not_mistaken_for_the_object() {
    match parse(&argv(&["--format", "json", "volume", "list", "--help"])) {
        Ok(Parsed::Help(object, action)) => {
            assert_eq!(object.as_deref(), Some("volume"));
            assert_eq!(action.as_deref(), Some("list"));
        }
        _ => panic!("expected action help"),
    }
    assert_eq!(
        scan_output_format(&argv(&["--format=json", "volume", "list"])),
        (Format::Json, false)
    );
}

// ── Error paths ────────────────────────────────────────────────────

#[test]
fn no_command_is_eng_e_0001() {
    let err = parse_err(&[]);
    assert_eq!(err.code, "ENG-E-0001");
    assert_eq!(err.exit_code(), 3);
}

#[test]
fn unknown_object_and_action() {
    assert_eq!(parse_err(&["nope", "list"]).code, "ENG-E-0003");
    assert_eq!(parse_err(&["volume", "explode"]).code, "ENG-E-0003");
    assert_eq!(parse_err(&["volume"]).code, "ENG-E-0003");
}

#[test]
fn unknown_flag_hints_the_valid_set() {
    let err = parse_err(&["volume", "list", "/img", "--wat"]);
    assert_eq!(err.code, "ENG-E-0004");
    let hint = err.hint.unwrap_or_default();
    assert!(hint.contains("--format"), "{}", hint);
}

#[test]
fn flag_value_missing_at_end_of_argv() {
    let err = parse_err(&["volume", "set", "/img", "vol", "--quota"]);
    assert_eq!(err.code, "ENG-E-0005");
}

#[test]
fn switch_with_a_value_is_rejected() {
    let err = parse_err(&["volume", "list", "/img", "--verbose=yes"]);
    assert_eq!(err.code, "ENG-E-0006");
}

#[test]
fn duplicate_flag_is_rejected() {
    let err = parse_err(&["volume", "set", "/img", "v", "--quota", "1", "--quota", "2"]);
    assert_eq!(err.code, "ENG-E-0006");
    let err = parse_err(&["volume", "list", "/img", "--verbose", "--verbose"]);
    assert_eq!(err.code, "ENG-E-0006");
}

#[test]
fn extra_positional_is_eng_e_0010() {
    let err = parse_err(&["volume", "list", "/img", "extra"]);
    assert_eq!(err.code, "ENG-E-0010");
}

#[test]
fn missing_target_is_eng_e_0005() {
    let err = parse_err(&["volume", "show", "/img"]);
    assert_eq!(err.code, "ENG-E-0005");
}

#[test]
fn quiet_and_verbose_conflict() {
    let err = parse_err(&["volume", "list", "/img", "--quiet", "--verbose"]);
    assert_eq!(err.code, "ENG-E-0006");
}

#[test]
fn compact_requires_json() {
    let err = parse_err(&["volume", "list", "/img", "--compact"]);
    assert_eq!(err.code, "ENG-E-0006");
    let (ctx, _) = parse_ok(&["volume", "list", "/img", "--compact", "--format", "json"]);
    assert!(ctx.compact && ctx.is_json());
}

#[test]
fn dry_run_on_a_read_only_command_is_eng_e_0007() {
    let err = parse_err(&["volume", "list", "/img", "--dry-run"]);
    assert_eq!(err.code, "ENG-E-0007");
}

#[test]
fn bad_format_value() {
    let err = parse_err(&["volume", "list", "/img", "--format", "yaml"]);
    assert_eq!(err.code, "ENG-E-0004");
}

#[test]
fn short_flags_other_than_h_are_rejected() {
    let err = parse_err(&["volume", "list", "/img", "-v"]);
    assert_eq!(err.code, "ENG-E-0004");
}

// ── Destructive gate (§1.6) ────────────────────────────────────────

#[test]
fn destructive_requires_yes() {
    let err = parse_err(&["volume", "delete", "/img", "scratch"]);
    assert_eq!(err.code, "ENG-E-0008");
    assert_eq!(err.exit_code(), 3);
    let (ctx, _) = parse_ok(&["volume", "delete", "/img", "scratch", "--yes"]);
    assert!(ctx.yes);
}

#[test]
fn dry_run_overrides_the_destructive_gate() {
    let (ctx, _) = parse_ok(&["snapshot", "delete", "/img", "s1", "--dry-run"]);
    assert!(ctx.dry_run && !ctx.yes);
}

#[test]
fn space_defrag_analyze_is_exempt() {
    let (_, inv) = parse_ok(&["space", "defrag", "/img", "--analyze"]);
    assert!(inv.flags.present("analyze"));
    assert_eq!(parse_err(&["space", "defrag", "/img"]).code, "ENG-E-0008");
}

#[test]
fn yes_on_a_safe_command_is_accepted_silently() {
    let (ctx, _) = parse_ok(&["volume", "list", "/img", "--yes"]);
    assert!(ctx.yes);
}

// ── Positional and flag forms ──────────────────────────────────────

#[test]
fn equals_form_and_space_form_agree() {
    let (_, a) = parse_ok(&["snapshot", "diff", "/img", "--from=a", "--to=b"]);
    let (_, b) = parse_ok(&["snapshot", "diff", "/img", "--from", "a", "--to", "b"]);
    assert_eq!(a.flags.value("from"), b.flags.value("from"));
    assert_eq!(a.flags.value("to"), Some("b"));
}

#[test]
fn double_dash_ends_flag_parsing() {
    let (_, inv) = parse_ok(&["file", "info", "/img", "--", "--weird-name"]);
    assert_eq!(inv.target_opt(1), Some("--weird-name"));
}

#[test]
fn global_flags_may_precede_the_object() {
    let (ctx, inv) = parse_ok(&["--format", "json", "--verbose", "volume", "list", "/img"]);
    assert!(ctx.is_json() && ctx.verbose);
    assert_eq!(inv.command(), "volume list");
    assert_eq!(inv.target_opt(0), Some("/img"));
}

#[test]
fn variadic_target_absorbs_every_positional() {
    let (_, inv) = parse_ok(&["session", "list", "/a.img", "/b.img", "/c.img"]);
    assert_eq!(inv.targets.len(), 3);
    let (_, inv) = parse_ok(&["session", "list"]);
    assert!(inv.targets.is_empty());
}

#[test]
fn optional_target_may_be_omitted() {
    let (_, inv) = parse_ok(&["container", "label", "/img"]);
    assert_eq!(inv.target_opt(1), None);
    assert_eq!(inv.target(0).unwrap_or(""), "/img");
    assert_eq!(
        inv.target(1).map(|_| ()).unwrap_err().code,
        "ENG-E-0005"
    );
}

// ── Flag accessors ─────────────────────────────────────────────────

fn flags_with(pairs: &[(&str, Option<&str>)]) -> Flags {
    Flags::from_pairs(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.map(|s| s.to_string())))
            .collect(),
    )
}

#[test]
fn integer_accessors() {
    let flags = flags_with(&[
        ("findings", Some("50")),
        ("level", Some("-7")),
        ("bad", Some("x")),
    ]);
    assert_eq!(flags.u64("findings").unwrap_or(None), Some(50));
    assert_eq!(flags.usize("findings").unwrap_or(None), Some(50));
    assert_eq!(flags.i32("level").unwrap_or(None), Some(-7));
    assert_eq!(flags.u64("absent").unwrap_or(Some(1)), None);
    assert_eq!(
        flags.u64("bad").map(|_| ()).unwrap_err().code,
        "ENG-E-0004"
    );
}

#[test]
fn blocks_and_bytes_suffixes() {
    let flags = flags_with(&[
        ("plain", Some("4096")),
        ("gig", Some("1G")),
        ("mib", Some("512MiB")),
        ("kb", Some("2kb")),
        ("bytes", Some("4096B")),
        ("huge", Some("18446744073709551615T")),
        ("junk", Some("12x")),
    ]);
    assert_eq!(flags.blocks("plain").unwrap_or(None), Some(4096));
    assert_eq!(flags.bytes("plain").unwrap_or(None), Some(4096));
    assert_eq!(flags.blocks("gig").unwrap_or(None), Some(262_144));
    assert_eq!(flags.bytes("gig").unwrap_or(None), Some(1 << 30));
    assert_eq!(flags.blocks("mib").unwrap_or(None), Some(131_072));
    assert_eq!(flags.bytes("kb").unwrap_or(None), Some(2048));
    assert_eq!(flags.blocks("bytes").unwrap_or(None), Some(1));
    assert_eq!(
        flags.bytes("huge").map(|_| ()).unwrap_err().code,
        "ENG-E-0004"
    );
    assert_eq!(
        flags.blocks("junk").map(|_| ()).unwrap_err().code,
        "ENG-E-0004"
    );
}

#[test]
fn choice_and_value_required() {
    let flags = flags_with(&[("by", Some("volume")), ("bad", Some("nope"))]);
    assert_eq!(
        flags.choice("by", &["container", "volume", "snapshot"]).unwrap_or(None),
        Some("volume")
    );
    assert_eq!(
        flags
            .choice("bad", &["container"])
            .map(|_| ())
            .unwrap_err()
            .code,
        "ENG-E-0004"
    );
    assert_eq!(flags.value_required("by").unwrap_or(""), "volume");
    assert_eq!(
        flags.value_required("absent").map(|_| ()).unwrap_err().code,
        "ENG-E-0005"
    );
}

// ── Context ────────────────────────────────────────────────────────

#[test]
fn diagnostics_are_ordered_errors_warnings_infos() {
    let ctx = Ctx::new("volume list", Format::Json);
    ctx.info("ENG-I-0001", "no results");
    ctx.warn("ENG-W-0001", "truncated", None);
    ctx.warn_ctx(
        "ENG-W-0301",
        "internal snapshot",
        Some("delete it".to_string()),
        JsonValue::obj(vec![("snapshot", JsonValue::s("_fsck-1"))]),
    );
    ctx.diag(Diagnostic::new(
        "ENG-E-0400",
        Severity::Error,
        "check found errors",
    ));
    assert!(ctx.has_warnings());
    let taken = ctx.take_diagnostics();
    let codes: Vec<&str> = taken.iter().map(|d| d.code).collect();
    assert_eq!(
        codes,
        vec!["ENG-E-0400", "ENG-W-0001", "ENG-W-0301", "ENG-I-0001"]
    );
    assert!(ctx.take_diagnostics().is_empty(), "sink must drain");
}

// ── Help rendering ─────────────────────────────────────────────────

#[test]
fn help_pages_are_well_formed() {
    for text in [
        help_text(None, None),
        help_text(Some("volume"), None),
        help_text(Some("volume"), Some("set")),
        help_text(Some("nope"), None),
    ] {
        assert!(text.ends_with('\n'));
        assert!(!text.is_empty());
        for line in text.lines() {
            assert_eq!(line, line.trim_end(), "trailing whitespace: {:?}", line);
        }
    }
    assert!(help_text(Some("volume"), Some("set")).contains("--quota <BLOCKS|SIZE>"));
    assert!(help_text(Some("volume"), Some("delete")).contains("requires --yes"));
}

#[test]
fn every_command_has_a_help_page_naming_it() {
    for spec in COMMANDS {
        let text = help_text(Some(spec.object), Some(spec.action));
        assert!(
            text.starts_with(&format!("engramctl {} {}", spec.object, spec.action)),
            "{} {}",
            spec.object,
            spec.action
        );
    }
}
