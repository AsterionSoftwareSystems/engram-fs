//! Tests for `ctl::table`. Spec §11.1: column width and alignment, empty
//! table message, `human_bytes` boundaries, `pct_string` with a zero
//! denominator, `rfc3339_from_ns` against known epochs, and the invariant that
//! no rendered line carries trailing whitespace.

use super::*;

/// Every line of a rendering must be free of trailing whitespace and the
/// document must end with exactly one newline (§0.5).
fn assert_well_formed(rendered: &str) {
    if rendered.is_empty() {
        return;
    }
    assert!(rendered.ends_with('\n'), "rendering must end with a newline");
    assert!(
        !rendered.ends_with("\n\n"),
        "rendering must end with exactly one newline"
    );
    for line in rendered.split('\n') {
        assert_eq!(
            line,
            line.trim_end(),
            "line has trailing whitespace: {:?}",
            line
        );
        assert!(!line.contains('\r'), "CR in output: {:?}", line);
    }
}

// ------------------------------------------------------------ empty table --

#[test]
fn empty_table_renders_to_nothing() {
    assert_eq!(Table::empty().render(false), "");
    assert_eq!(Table::empty().render(true), "");
}

#[test]
fn empty_message_replaces_the_table() {
    let mut t = Table::columns(None, vec![Column::right("ID"), Column::left("NAME")]);
    t.subtitle = Some("0 volumes".to_string());
    t.set_empty_message("No volumes.");
    let out = t.render(false);
    assert_eq!(out, "No volumes.\n");
    assert_well_formed(&out);
}

#[test]
fn empty_message_is_ignored_when_rows_exist() {
    let mut t = Table::columns(None, vec![Column::left("NAME")]);
    t.set_empty_message("No volumes.");
    t.row(vec!["root".to_string()]);
    let out = t.render(false);
    assert_eq!(out, "  NAME\n  root\n");
}

#[test]
fn column_table_without_rows_or_message_still_prints_headers() {
    let t = Table::columns(None, vec![Column::left("NAME")]);
    assert_eq!(t.render(false), "  NAME\n");
}

// ------------------------------------------------------- key/value blocks --

#[test]
fn kv_block_pads_names_to_longest_plus_two() {
    let mut t = Table::kv(Some("Container: /srv/main.img"));
    t.pair("label", "production-01");
    t.pair("version", "8g");
    t.pair("block_size_bytes", "4096");
    let out = t.render(false);
    // "block_size_bytes" is 16 chars, so values start at column 2 + 16 + 2 = 20.
    let expected = concat!(
        "Container: /srv/main.img\n",
        "  label             production-01\n",
        "  version           8g\n",
        "  block_size_bytes  4096\n",
    );
    assert_eq!(out, expected);
    assert_well_formed(&out);
    for line in out.lines().skip(1) {
        assert!(line.starts_with("  "));
        let value_col = line.find(|c: char| c != ' ');
        assert_eq!(value_col, Some(2));
    }
}

#[test]
fn kv_values_all_start_in_the_same_column() {
    let mut t = Table::kv(None);
    t.pair("a", "1");
    t.pair("checkpoint_seq", "4471");
    let out = t.render(false);
    let starts: Vec<usize> = out
        .lines()
        .filter_map(|l| l.rfind("  ").map(|i| i + 2))
        .collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0], starts[1]);
    assert_well_formed(&out);
}

#[test]
fn kv_helpers_format_bytes_and_percentages() {
    let mut t = Table::kv(None);
    t.pair_bytes("total_size", 1_073_741_824);
    t.pair_pct("used_blocks", 118_233, 262_144);
    let out = t.render(false);
    assert!(out.contains("1.0 GiB"), "{}", out);
    assert!(out.contains("118233 (45.10%)"), "{}", out);
    assert_well_formed(&out);
}

#[test]
fn notes_render_after_the_payload() {
    let mut t = Table::kv(Some("Space usage: /srv/main.img"));
    t.pair("free_blocks", "143911");
    t.note("812 more rows; use --format json for the full set");
    let out = t.render(false);
    assert!(out.ends_with("  note: 812 more rows; use --format json for the full set\n"));
    assert_well_formed(&out);
}

// --------------------------------------------------------- column tables --

#[test]
fn column_widths_and_alignment() {
    let mut t = Table::columns(
        None,
        vec![
            Column::right("ID"),
            Column::left("NAME"),
            Column::right("USED_BLOCKS"),
            Column::left("ENCRYPTION"),
        ],
    );
    t.subtitle = Some("3 volumes".to_string());
    t.row(vec![
        "1".to_string(),
        "root".to_string(),
        "98234".to_string(),
        "none".to_string(),
    ]);
    t.row(vec![
        "2".to_string(),
        "archive".to_string(),
        "20001".to_string(),
        "per-file".to_string(),
    ]);
    t.row(vec![
        "3".to_string(),
        "scratch".to_string(),
        "0".to_string(),
        "none".to_string(),
    ]);
    let out = t.render(false);
    let expected = concat!(
        "3 volumes\n",
        "\n",
        "  ID  NAME     USED_BLOCKS  ENCRYPTION\n",
        "   1  root           98234  none\n",
        "   2  archive        20001  per-file\n",
        "   3  scratch            0  none\n",
    );
    assert_eq!(out, expected);
    assert_well_formed(&out);
}

#[test]
fn header_wider_than_every_cell_sets_the_width() {
    let mut t = Table::columns(None, vec![Column::right("RESERVE_BLOCKS")]);
    t.row(vec!["0".to_string()]);
    let out = t.render(false);
    assert_eq!(out, "  RESERVE_BLOCKS\n               0\n");
    assert_well_formed(&out);
}

#[test]
fn missing_cells_render_as_a_dash() {
    let mut t = Table::columns(None, vec![Column::left("A"), Column::left("B")]);
    t.row(vec!["x".to_string()]);
    let out = t.render(false);
    assert_eq!(out, "  A  B\n  x  -\n");
    assert_well_formed(&out);
}

#[test]
fn title_and_subtitle_are_followed_by_a_blank_line() {
    let mut t = Table::columns(Some("Snapshots: /srv/main.img"), vec![Column::left("NAME")]);
    t.subtitle = Some("1 snapshot".to_string());
    t.row(vec!["daily".to_string()]);
    let out = t.render(false);
    assert_eq!(
        out,
        "Snapshots: /srv/main.img\n1 snapshot\n\n  NAME\n  daily\n"
    );
    assert_well_formed(&out);
}

// ------------------------------------------------------------------ colour --

#[test]
fn colour_paints_only_the_verdict_words() {
    let mut t = Table::kv(None);
    t.pair("verdict", "ERROR");
    t.pair("volume", "root");
    let out = t.render(true);
    assert!(out.contains("\x1b[31mERROR\x1b[0m"), "{:?}", out);
    assert!(!out.contains("\x1b[31mroot"), "{:?}", out);
}

#[test]
fn colour_does_not_disturb_column_alignment() {
    let mut t = Table::columns(None, vec![Column::left("VERDICT"), Column::left("NOTE")]);
    t.row(vec!["CLEAN".to_string(), "ok".to_string()]);
    let plain = t.render(false);
    let painted = t.render(true);
    assert_eq!(plain, "  VERDICT  NOTE\n  CLEAN    ok\n");
    assert_eq!(
        painted,
        "  VERDICT  NOTE\n  \x1b[32mCLEAN\x1b[0m    ok\n"
    );
}

#[test]
fn headers_are_never_painted() {
    let mut t = Table::columns(None, vec![Column::left("ERROR")]);
    t.row(vec!["x".to_string()]);
    let out = t.render(true);
    assert!(!out.contains("\x1b[31mERROR"), "{:?}", out);
}

#[test]
fn warning_verdict_is_yellow() {
    let mut t = Table::kv(None);
    t.pair("verdict", "WARNING");
    assert!(t.render(true).contains("\x1b[33mWARNING\x1b[0m"));
}

// ------------------------------------------------------------ human_bytes --

#[test]
fn human_bytes_boundaries() {
    assert_eq!(human_bytes(0), "0 B");
    assert_eq!(human_bytes(1), "1 B");
    assert_eq!(human_bytes(512), "512 B");
    assert_eq!(human_bytes(1023), "1023 B");
    assert_eq!(human_bytes(1024), "1.0 KiB");
    assert_eq!(human_bytes(1536), "1.5 KiB");
    assert_eq!(human_bytes(1_048_576), "1.0 MiB");
    assert_eq!(human_bytes(1_073_741_824), "1.0 GiB");
    assert_eq!(human_bytes(402_446_336), "383.8 MiB");
    assert_eq!(human_bytes(589_459_456), "562.2 MiB");
    assert_eq!(human_bytes(u64::MAX), "16.0 EiB");
}

#[test]
fn human_bytes_promotes_instead_of_printing_1024_of_a_unit() {
    // 1048575 rounds to 1024.0 KiB at one decimal; it must promote to MiB.
    assert_eq!(human_bytes(1_048_575), "1.0 MiB");
    assert_eq!(human_bytes(1_073_741_823), "1.0 GiB");
}

#[test]
fn human_bytes_never_emits_a_unit_beyond_exbibytes() {
    let s = human_bytes(u64::MAX);
    assert!(s.ends_with(" EiB"), "{}", s);
}

// ------------------------------------------------------------- pct_string --

#[test]
fn pct_string_has_two_decimals() {
    assert_eq!(pct_string(118_233, 262_144), "45.10");
    assert_eq!(pct_string(1, 3), "33.33");
    assert_eq!(pct_string(0, 100), "0.00");
    assert_eq!(pct_string(100, 100), "100.00");
    assert_eq!(pct_string(3, 2), "150.00");
}

#[test]
fn pct_string_with_zero_denominator_is_zero() {
    assert_eq!(pct_string(0, 0), "0.00");
    assert_eq!(pct_string(42, 0), "0.00");
}

#[test]
fn pct_string_handles_huge_values_without_overflow() {
    assert_eq!(pct_string(u64::MAX, u64::MAX), "100.00");
    assert_eq!(pct_string(0, u64::MAX), "0.00");
}

// ------------------------------------------------------------ addr_string --

#[test]
fn addr_string_dashes_the_sentinels() {
    assert_eq!(addr_string(0), "-");
    assert_eq!(addr_string(u64::MAX), "-");
    assert_eq!(addr_string(1), "1");
    assert_eq!(addr_string(88123), "88123");
}

// ------------------------------------------------------------- timestamps --

#[test]
fn rfc3339_from_ns_known_epochs() {
    assert_eq!(rfc3339_from_ns(0), "1970-01-01T00:00:00Z");
    assert_eq!(rfc3339_from_ns(1_000_000_000), "1970-01-01T00:00:01Z");
    assert_eq!(rfc3339_from_ns(999_999_999), "1970-01-01T00:00:00Z");
    // 1785920575 s. Spec §10.2 prints "2026-08-01" for this value, which is a
    // typo in the hand-written example: `date -u -d @1785920575` is 2026-08-05.
    assert_eq!(
        rfc3339_from_ns(1_785_920_575_000_000_000),
        "2026-08-05T09:02:55Z"
    );
    // 1770600184 s — the §10.2 `created_at` example, which is correct there.
    assert_eq!(
        rfc3339_from_ns(1_770_600_184_000_000_000),
        "2026-02-09T01:23:04Z"
    );
}

#[test]
fn rfc3339_from_ns_handles_leap_years_and_day_rollover() {
    // 2024-02-29T00:00:00Z = 1709164800 s.
    assert_eq!(
        rfc3339_from_ns(1_709_164_800_000_000_000),
        "2024-02-29T00:00:00Z"
    );
    // 2000-03-01T00:00:00Z = 951868800 s (the 400-year leap rule).
    assert_eq!(
        rfc3339_from_ns(951_868_800_000_000_000),
        "2000-03-01T00:00:00Z"
    );
    // One second before the epoch day rolls over.
    assert_eq!(rfc3339_from_ns(86_399_000_000_000), "1970-01-01T23:59:59Z");
    assert_eq!(rfc3339_from_ns(86_400_000_000_000), "1970-01-02T00:00:00Z");
}

#[test]
fn rfc3339_now_is_well_shaped() {
    let now = rfc3339_now();
    assert_eq!(now.len(), 20, "{}", now);
    assert!(now.ends_with('Z'));
    assert_eq!(now.chars().filter(|c| *c == '-').count(), 2);
    assert_eq!(now.chars().filter(|c| *c == ':').count(), 2);
}

// ----------------------------------------------------------------- colour --

#[test]
fn color_is_never_allowed_for_json_or_with_the_flag() {
    assert!(!color_allowed(true, false));
    assert!(!color_allowed(false, true));
    assert!(!color_allowed(true, true));
}

// ------------------------------------------------------------ robustness --

#[test]
fn non_ascii_cells_are_measured_in_characters() {
    let mut t = Table::columns(None, vec![Column::left("NAME"), Column::left("KIND")]);
    t.row(vec!["caf\u{e9}".to_string(), "file".to_string()]);
    t.row(vec!["a".to_string(), "file".to_string()]);
    let out = t.render(false);
    assert_eq!(out, "  NAME  KIND\n  caf\u{e9}  file\n  a     file\n");
    assert_well_formed(&out);
}

#[test]
fn rendering_is_deterministic() {
    let mut t = Table::columns(None, vec![Column::left("NAME"), Column::right("N")]);
    t.subtitle = Some("2 rows".to_string());
    t.row(vec!["a".to_string(), "1".to_string()]);
    t.row(vec!["bb".to_string(), "22".to_string()]);
    t.note("a note");
    assert_eq!(t.render(false), t.render(false));
    assert_well_formed(&t.render(false));
}
