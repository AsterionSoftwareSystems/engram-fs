//! Text rendering for `engramctl`: key/value blocks, column tables, and the
//! unit / timestamp / colour helpers every object module shares.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §1.4 (colour policy), §3.4 (text rendering),
//! §5.5 (frozen signatures).
//!
//! Determinism rules honoured here (§0.5): ASCII only, LF line endings, no
//! trailing whitespace on any emitted line, no locale, no thousands
//! separators. A non-empty rendering always ends with exactly one `\n`;
//! `Table::empty()` renders as the empty string.

use crate::fuse_fs::civil_from_days;

const ANSI_RESET: &str = "\x1b[0m";
const ANSI_RED: &str = "\x1b[31m";
const ANSI_YELLOW: &str = "\x1b[33m";
const ANSI_GREEN: &str = "\x1b[32m";

/// Cell alignment. Numeric columns are `Right`, string columns are `Left`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Align {
    Left,
    Right,
}

/// One column of a list-style table.
#[derive(Clone, Debug)]
pub struct Column {
    pub header: String,
    pub align: Align,
}

impl Column {
    /// Left-aligned column (strings, enumerations, names).
    pub fn left(header: &str) -> Column {
        Column {
            header: header.to_string(),
            align: Align::Left,
        }
    }

    /// Right-aligned column (counts, block numbers, sizes).
    pub fn right(header: &str) -> Column {
        Column {
            header: header.to_string(),
            align: Align::Right,
        }
    }
}

/// A rendered result in text form. Two shapes only (§3.4): a key/value block
/// when `columns` is empty, otherwise a column table.
#[derive(Clone, Debug)]
pub struct Table {
    pub title: Option<String>,
    /// Count line for list output, e.g. `"3 volumes"`.
    pub subtitle: Option<String>,
    /// Empty ⇒ key/value block.
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<String>>,
    pub notes: Vec<String>,
    /// Printed instead of the table when `rows` is empty, e.g. `"No volumes."`.
    pub empty_message: Option<String>,
}

impl Table {
    /// A table that renders to nothing at all.
    pub fn empty() -> Table {
        Table {
            title: None,
            subtitle: None,
            columns: Vec::new(),
            rows: Vec::new(),
            notes: Vec::new(),
            empty_message: None,
        }
    }

    /// A key/value block, for `show`-style commands. `title` is the whole
    /// title line, e.g. `"Container: /srv/main.img"`.
    pub fn kv(title: Option<&str>) -> Table {
        let mut t = Table::empty();
        t.title = title.map(|s| s.to_string());
        t
    }

    /// A column table, for `list`-style commands.
    pub fn columns(title: Option<&str>, columns: Vec<Column>) -> Table {
        let mut t = Table::empty();
        t.title = title.map(|s| s.to_string());
        t.columns = columns;
        t
    }

    /// Append one `key  value` line to a key/value block.
    pub fn pair(&mut self, key: &str, value: impl Into<String>) {
        self.rows
            .push(vec![one_line(key.to_string()), one_line(value.into())]);
    }

    /// Append a byte quantity rendered in IEC units, e.g. `"1.0 GiB"`.
    /// The field name carries no `_bytes` / `_human` suffix in text mode.
    pub fn pair_bytes(&mut self, key: &str, bytes: u64) {
        self.pair(key, human_bytes(bytes));
    }

    /// Append a count with its share of a whole, e.g. `"118233 (45.10%)"`.
    pub fn pair_pct(&mut self, key: &str, part: u64, whole: u64) {
        self.pair(key, format!("{} ({}%)", part, pct_string(part, whole)));
    }

    /// Append one row to a column table. Missing cells render as `-`.
    pub fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells.into_iter().map(one_line).collect());
    }

    /// Append a trailing note line (rendered as `  note: <text>`).
    pub fn note(&mut self, note: impl Into<String>) {
        self.notes.push(one_line(note.into()));
    }

    /// Set the line printed in place of the table when there are no rows.
    pub fn set_empty_message(&mut self, msg: impl Into<String>) {
        self.empty_message = Some(one_line(msg.into()));
    }

    /// True when nothing at all would be rendered.
    fn is_blank(&self) -> bool {
        self.title.is_none()
            && self.subtitle.is_none()
            && self.columns.is_empty()
            && self.rows.is_empty()
            && self.notes.is_empty()
            && self.empty_message.is_none()
    }

    /// Render per §3.4. Ends with exactly one `\n`, or is empty for
    /// `Table::empty()`. No line carries trailing whitespace.
    pub fn render(&self, color: bool) -> String {
        if self.is_blank() {
            return String::new();
        }
        let mut out = String::new();
        if self.rows.is_empty() {
            if let Some(msg) = &self.empty_message {
                push_line(&mut out, msg);
                self.render_notes(&mut out);
                return out;
            }
        }
        if self.columns.is_empty() {
            self.render_kv(&mut out, color);
        } else {
            self.render_columns(&mut out, color);
        }
        self.render_notes(&mut out);
        out
    }

    fn render_notes(&self, out: &mut String) {
        for note in &self.notes {
            push_line(out, &format!("  note: {}", note));
        }
    }

    fn render_kv(&self, out: &mut String, color: bool) {
        if let Some(title) = &self.title {
            push_line(out, title);
        }
        if let Some(subtitle) = &self.subtitle {
            push_line(out, subtitle);
        }
        // Field-name column: the longest name in the block plus two spaces.
        let mut width = 0usize;
        for row in &self.rows {
            if let Some(key) = row.first() {
                width = width.max(display_width(key));
            }
        }
        width += 2;
        for row in &self.rows {
            let key = row.first().map(|s| s.as_str()).unwrap_or("-");
            let value = row.get(1).map(|s| s.as_str()).unwrap_or("-");
            let mut line = String::from("  ");
            line.push_str(key);
            pad(&mut line, width.saturating_sub(display_width(key)));
            line.push_str(&paint(value, color));
            push_line(out, &line);
        }
    }

    fn render_columns(&self, out: &mut String, color: bool) {
        let mut header_written = false;
        if let Some(title) = &self.title {
            push_line(out, title);
            header_written = true;
        }
        if let Some(subtitle) = &self.subtitle {
            push_line(out, subtitle);
            header_written = true;
        }
        if header_written {
            out.push('\n');
        }
        // Column width is max(header, widest cell) — computed on plain text so
        // that colour escapes never disturb the layout.
        let mut widths: Vec<usize> = self
            .columns
            .iter()
            .map(|c| display_width(&c.header))
            .collect();
        for row in &self.rows {
            for (idx, width) in widths.iter_mut().enumerate() {
                let cell = row.get(idx).map(|s| s.as_str()).unwrap_or("-");
                *width = (*width).max(display_width(cell));
            }
        }

        let mut line = String::from("  ");
        for (idx, column) in self.columns.iter().enumerate() {
            let width = widths.get(idx).copied().unwrap_or(0);
            if idx > 0 {
                line.push_str("  ");
            }
            place(&mut line, &column.header, width, column.align, false);
        }
        push_line(out, &line);

        for row in &self.rows {
            let mut line = String::from("  ");
            for (idx, column) in self.columns.iter().enumerate() {
                let width = widths.get(idx).copied().unwrap_or(0);
                let cell = row.get(idx).map(|s| s.as_str()).unwrap_or("-");
                if idx > 0 {
                    line.push_str("  ");
                }
                place(&mut line, cell, width, column.align, color);
            }
            push_line(out, &line);
        }
    }
}

/// Push `text` with trailing whitespace stripped, plus one `\n`.
fn push_line(out: &mut String, text: &str) {
    out.push_str(text.trim_end());
    out.push('\n');
}

/// Append `n` spaces.
fn pad(out: &mut String, n: usize) {
    for _ in 0..n {
        out.push(' ');
    }
}

/// Place one padded cell. Padding is computed from the plain text so that the
/// optional colour escape does not shift the column.
fn place(out: &mut String, cell: &str, width: usize, align: Align, color: bool) {
    let fill = width.saturating_sub(display_width(cell));
    match align {
        Align::Left => {
            out.push_str(&paint(cell, color));
            pad(out, fill);
        }
        Align::Right => {
            pad(out, fill);
            out.push_str(&paint(cell, color));
        }
    }
}

/// Colour the verdict words only (§1.4). Everything else is returned as-is.
fn paint(cell: &str, color: bool) -> String {
    if !color {
        return cell.to_string();
    }
    let code = match cell {
        "CLEAN" => ANSI_GREEN,
        "WARNING" => ANSI_YELLOW,
        "ERROR" => ANSI_RED,
        _ => return cell.to_string(),
    };
    format!("{}{}{}", code, cell, ANSI_RESET)
}

/// Character count, used as the display width. Output is ASCII by contract,
/// but names read from disk may not be.
fn display_width(s: &str) -> usize {
    s.chars().count()
}

/// Flatten a cell to a single line (§3.4: one field per line, no trailing
/// whitespace). Library-supplied strings — notably the online fsck/defrag
/// status summaries read from `engram.defrag_status` — are multi-line; left
/// as-is they would break column alignment and the "one field per line" rule.
/// Strings without a `\n`, `\r` or `\t` are returned byte-identical, so this is
/// invisible to every other caller.
fn one_line(value: String) -> String {
    if !value.contains(['\n', '\r', '\t']) {
        return value;
    }
    let mut out = String::with_capacity(value.len());
    let mut pending_space = false;
    for ch in value.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

const IEC_UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];

/// IEC units with one decimal; exact integers below 1024.
/// `0 => "0 B"`, `512 => "512 B"`, `1024 => "1.0 KiB"`, `u64::MAX => "16.0 EiB"`.
pub fn human_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{} B", bytes);
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < IEC_UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    // Promote when rounding to one decimal would print "1024.0" of a unit.
    if value >= 1023.95 && unit + 1 < IEC_UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{:.1} {}", value, IEC_UNITS.get(unit).copied().unwrap_or("B"))
}

/// Two-decimal percentage as a bare string, no `%` sign: `"45.10"`.
/// A zero denominator yields `"0.00"` (§3.2), as does a non-finite quotient.
pub fn pct_string(part: u64, whole: u64) -> String {
    if whole == 0 {
        return "0.00".to_string();
    }
    let value = (part as f64) * 100.0 / (whole as f64);
    if !value.is_finite() {
        return "0.00".to_string();
    }
    let value = if value == 0.0 { 0.0 } else { value };
    format!("{:.2}", value)
}

/// Block address for text output: `-` for `0` (superblock / "none") and for
/// `u64::MAX` (`block::BLOCK_ADDR_INVALID`), decimal otherwise (§3.2).
pub fn addr_string(addr: u64) -> String {
    if addr == 0 || addr == u64::MAX {
        "-".to_string()
    } else {
        format!("{}", addr)
    }
}

/// Nanoseconds since the Unix epoch to `"YYYY-MM-DDTHH:MM:SSZ"`.
/// Always UTC; `TZ` and locale are ignored (§7.9).
pub fn rfc3339_from_ns(ns: u64) -> String {
    rfc3339_from_secs(ns / 1_000_000_000)
}

/// Emission time for the envelope `timestamp` field. The only wall-clock read
/// in the whole tool outside `data`.
pub fn rfc3339_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    rfc3339_from_secs(secs)
}

/// Seconds since the Unix epoch to RFC3339 UTC, second precision.
fn rfc3339_from_secs(secs: u64) -> String {
    let days = secs / 86_400;
    let time_of_day = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        time_of_day / 3_600,
        (time_of_day % 3_600) / 60,
        time_of_day % 60
    )
}

/// Colour policy of §1.4: text format, no `--no-color`, stdout is a TTY,
/// `TERM` set and not `dumb`, `NO_COLOR` unset.
pub fn color_allowed(no_color_flag: bool, format_is_json: bool) -> bool {
    if no_color_flag || format_is_json {
        return false;
    }
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    match std::env::var("TERM") {
        Ok(term) if !term.is_empty() && term != "dumb" => {}
        _ => return false,
    }
    // SAFETY: isatty on a constant fd has no preconditions and no side effects.
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
}

#[cfg(test)]
#[path = "table_test.rs"]
mod tests;
