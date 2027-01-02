//! Cross-cutting integration test for `engramctl` (spec §11.2).
//!
//! This is the anti-drift test: for **every** entry in `args::COMMANDS` it
//! asserts that `--help` and `--json-schema` parse and succeed, that the
//! object module answers `schema(action)` with `Some`, and that the rendered
//! help page obeys the determinism rules of §0.5 (ASCII, LF, no trailing
//! whitespace, exactly one closing newline).
//!
//! It never touches an image, never writes a file and never mutates anything,
//! so it is safe to run anywhere (§11.3).

use engram_core::ctl::args::{self, Format, Parsed};
use engram_core::ctl::{schema_for, SPEC_VERSION};

fn argv(items: &[&str]) -> Vec<String> {
    let mut out = vec!["engramctl".to_string()];
    out.extend(items.iter().map(|s| s.to_string()));
    out
}

#[test]
fn every_command_supports_help() {
    for spec in args::COMMANDS {
        let parsed = args::parse(&argv(&[spec.object, spec.action, "--help"]));
        match parsed {
            Ok(Parsed::Help(object, action)) => {
                assert_eq!(object.as_deref(), Some(spec.object));
                assert_eq!(action.as_deref(), Some(spec.action));
            }
            Ok(_) => panic!("{} {}: --help did not short-circuit", spec.object, spec.action),
            Err(e) => panic!("{} {}: --help failed: {}", spec.object, spec.action, e),
        }
    }
}

#[test]
fn every_command_supports_json_schema() {
    for spec in args::COMMANDS {
        let parsed = args::parse(&argv(&["--json-schema", spec.object, spec.action]));
        match parsed {
            Ok(Parsed::Schema(object, action)) => {
                assert_eq!(object.as_deref(), Some(spec.object));
                assert_eq!(action.as_deref(), Some(spec.action));
            }
            Ok(_) => panic!(
                "{} {}: --json-schema did not short-circuit",
                spec.object, spec.action
            ),
            Err(e) => panic!(
                "{} {}: --json-schema failed: {}",
                spec.object, spec.action, e
            ),
        }
    }
}

#[test]
fn every_command_has_a_data_schema() {
    for spec in args::COMMANDS {
        assert!(
            schema_for(spec.object, spec.action).is_some(),
            "{} {}: object module returned no schema",
            spec.object,
            spec.action
        );
    }
}

#[test]
fn unknown_pairs_have_no_schema() {
    assert!(schema_for("volume", "explode").is_none());
    assert!(schema_for("nope", "list").is_none());
}

#[test]
fn help_pages_are_deterministic_ascii() {
    let mut pages = vec![args::help_text(None, None)];
    for object in args::object_names() {
        pages.push(args::help_text(Some(object), None));
    }
    for spec in args::COMMANDS {
        pages.push(args::help_text(Some(spec.object), Some(spec.action)));
    }
    for page in &pages {
        assert!(page.ends_with('\n'), "help page must end with one newline");
        assert!(!page.ends_with("\n\n"), "help page ends with a blank line");
        assert!(!page.contains('\r'), "help page must use LF endings");
        assert!(page.is_ascii(), "help page must be ASCII");
        for line in page.lines() {
            assert_eq!(line, line.trim_end(), "trailing whitespace: {:?}", line);
        }
    }
    // Rendering is a pure function of its inputs.
    assert_eq!(args::help_text(None, None), args::help_text(None, None));
}

#[test]
fn every_object_is_reachable_from_the_registry() {
    for object in args::object_names() {
        assert!(args::is_object(object));
        assert!(!args::action_names(object).is_empty());
        for action in args::action_names(object) {
            assert!(args::find_command(object, action).is_some());
        }
    }
}

#[test]
fn spec_version_is_the_documented_one() {
    assert_eq!(SPEC_VERSION, "1.0.0");
}

#[test]
fn mode_flags_short_circuit_without_an_image() {
    assert!(matches!(args::parse(&argv(&["--version"])), Ok(Parsed::Version)));
    assert!(matches!(args::parse(&argv(&["--help"])), Ok(Parsed::Help(_, _))));
    assert_eq!(
        args::scan_output_format(&argv(&["--format", "json", "--compact"])),
        (Format::Json, true)
    );
}

// ── End-to-end coverage against a real image (spec §11.2, §6) ──────
//
// These tests drive the built binary so that the assertions cover the whole
// path an operator sees: process exit code, stdout payload, stderr narration.
// Everything happens inside a `TempDir`; nothing is written next to the source
// tree and no `.lock` or scrub sidecar survives a test (§11.3).

use std::path::Path;
use std::process::{Command, Output};

/// Minimal JSON reader — the crate has no `serde` (§0.1), so envelope validity
/// is asserted by actually parsing the bytes we emitted.
mod mini_json {
    #[derive(Debug, Clone, PartialEq)]
    pub enum Json {
        Null,
        Bool(bool),
        Num(f64),
        Str(String),
        Arr(Vec<Json>),
        Obj(Vec<(String, Json)>),
    }

    impl Json {
        pub fn get(&self, key: &str) -> Option<&Json> {
            match self {
                Json::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            }
        }
        pub fn as_str(&self) -> Option<&str> {
            match self {
                Json::Str(s) => Some(s.as_str()),
                _ => None,
            }
        }
        pub fn as_u64(&self) -> Option<u64> {
            match self {
                Json::Num(n) => Some(*n as u64),
                _ => None,
            }
        }
        pub fn as_arr(&self) -> Option<&[Json]> {
            match self {
                Json::Arr(items) => Some(items),
                _ => None,
            }
        }
        pub fn keys(&self) -> Vec<&str> {
            match self {
                Json::Obj(pairs) => pairs.iter().map(|(k, _)| k.as_str()).collect(),
                _ => Vec::new(),
            }
        }
    }

    struct Parser<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    /// Parse a complete JSON document; `Err` carries the byte offset.
    pub fn parse(input: &str) -> Result<Json, String> {
        let mut p = Parser {
            bytes: input.as_bytes(),
            pos: 0,
        };
        p.ws();
        let value = p.value()?;
        p.ws();
        if p.pos != p.bytes.len() {
            return Err(format!("trailing bytes at offset {}", p.pos));
        }
        Ok(value)
    }

    impl<'a> Parser<'a> {
        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }
        fn ws(&mut self) {
            while matches!(self.peek(), Some(b' ') | Some(b'\n') | Some(b'\t') | Some(b'\r')) {
                self.pos += 1;
            }
        }
        fn expect(&mut self, c: u8) -> Result<(), String> {
            if self.peek() == Some(c) {
                self.pos += 1;
                Ok(())
            } else {
                Err(format!("expected '{}' at offset {}", c as char, self.pos))
            }
        }
        fn literal(&mut self, word: &str, value: Json) -> Result<Json, String> {
            if self.bytes[self.pos..].starts_with(word.as_bytes()) {
                self.pos += word.len();
                Ok(value)
            } else {
                Err(format!("bad literal at offset {}", self.pos))
            }
        }
        fn value(&mut self) -> Result<Json, String> {
            match self.peek() {
                Some(b'{') => self.object(),
                Some(b'[') => self.array(),
                Some(b'"') => self.string().map(Json::Str),
                Some(b't') => self.literal("true", Json::Bool(true)),
                Some(b'f') => self.literal("false", Json::Bool(false)),
                Some(b'n') => self.literal("null", Json::Null),
                Some(_) => self.number(),
                None => Err("unexpected end of input".to_string()),
            }
        }
        fn object(&mut self) -> Result<Json, String> {
            self.expect(b'{')?;
            let mut pairs = Vec::new();
            self.ws();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(Json::Obj(pairs));
            }
            loop {
                self.ws();
                let key = self.string()?;
                self.ws();
                self.expect(b':')?;
                self.ws();
                let value = self.value()?;
                pairs.push((key, value));
                self.ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok(Json::Obj(pairs));
                    }
                    _ => return Err(format!("bad object at offset {}", self.pos)),
                }
            }
        }
        fn array(&mut self) -> Result<Json, String> {
            self.expect(b'[')?;
            let mut items = Vec::new();
            self.ws();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(Json::Arr(items));
            }
            loop {
                self.ws();
                items.push(self.value()?);
                self.ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(Json::Arr(items));
                    }
                    _ => return Err(format!("bad array at offset {}", self.pos)),
                }
            }
        }
        fn string(&mut self) -> Result<String, String> {
            self.expect(b'"')?;
            let mut out = String::new();
            loop {
                let c = self.peek().ok_or("unterminated string".to_string())?;
                self.pos += 1;
                match c {
                    b'"' => return Ok(out),
                    b'\\' => {
                        let esc = self.peek().ok_or("unterminated escape".to_string())?;
                        self.pos += 1;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'b' => out.push('\u{8}'),
                            b'f' => out.push('\u{c}'),
                            b'u' => {
                                let hex = self
                                    .bytes
                                    .get(self.pos..self.pos + 4)
                                    .ok_or("short \\u escape".to_string())?;
                                let hex = std::str::from_utf8(hex).map_err(|e| e.to_string())?;
                                let code =
                                    u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                                self.pos += 4;
                            }
                            other => return Err(format!("bad escape '{}'", other as char)),
                        }
                    }
                    other if other < 0x20 => {
                        return Err(format!("raw control byte {:#04x} in string", other))
                    }
                    _ => {
                        // Re-decode the UTF-8 sequence starting at this byte.
                        let start = self.pos - 1;
                        while self.bytes.get(self.pos).map(|b| b & 0xc0) == Some(0x80) {
                            self.pos += 1;
                        }
                        let slice = &self.bytes[start..self.pos];
                        out.push_str(std::str::from_utf8(slice).map_err(|e| e.to_string())?);
                    }
                }
            }
        }
        fn number(&mut self) -> Result<Json, String> {
            let start = self.pos;
            while matches!(self.peek(),
                Some(b'-') | Some(b'+') | Some(b'.') | Some(b'e') | Some(b'E') | Some(b'0'..=b'9'))
            {
                self.pos += 1;
            }
            let text =
                std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|e| e.to_string())?;
            text.parse::<f64>()
                .map(Json::Num)
                .map_err(|e| format!("bad number '{}': {}", text, e))
        }
    }
}

use mini_json::Json;

fn engramctl(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_engramctl"))
        .args(args)
        .output()
        .expect("failed to spawn engramctl")
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn code_of(out: &Output) -> i32 {
    out.status.code().unwrap_or(-1)
}

/// Parse an envelope and assert the closed key set and shapes of §3.1.
fn envelope(out: &Output) -> Json {
    let text = stdout_of(out);
    let value = mini_json::parse(&text).unwrap_or_else(|e| panic!("invalid JSON ({}): {}", e, text));
    assert_eq!(
        value.keys(),
        vec![
            "engramctl",
            "command",
            "status",
            "timestamp",
            "data",
            "diagnostics"
        ],
        "envelope key set/order"
    );
    assert_eq!(value.get("engramctl").and_then(Json::as_str), Some("1"));
    let status = value
        .get("status")
        .and_then(Json::as_str)
        .expect("status is a string");
    assert!(
        matches!(status, "ok" | "warning" | "error"),
        "unexpected status {:?}",
        status
    );
    let timestamp = value
        .get("timestamp")
        .and_then(Json::as_str)
        .expect("timestamp is a string");
    assert_eq!(timestamp.len(), 20, "RFC3339 second precision: {}", timestamp);
    assert!(timestamp.ends_with('Z'), "timestamp must be UTC: {}", timestamp);
    assert!(
        matches!(value.get("data"), Some(Json::Obj(_))),
        "data must be an object"
    );
    let diagnostics = value
        .get("diagnostics")
        .and_then(Json::as_arr)
        .expect("diagnostics is an array");
    for diagnostic in diagnostics {
        assert_eq!(
            diagnostic.keys(),
            vec!["code", "severity", "message", "hint", "context"],
            "diagnostic key set"
        );
        let code = diagnostic
            .get("code")
            .and_then(Json::as_str)
            .expect("code is a string");
        assert!(code.starts_with("ENG-"), "unregistered code shape: {}", code);
    }
    value
}

/// A 4096-block image inside a `TempDir` — the smallest container the CLI
/// accepts (`ENG-E-0101` below that).
fn image(dir: &tempfile::TempDir, name: &str) -> String {
    let path = dir.path().join(name);
    let path = path.to_string_lossy().to_string();
    engram_core::fuse_fs::mkfs(&path, 4096).expect("mkfs");
    path
}

#[test]
fn health_check_on_a_fresh_image_is_clean_and_exits_zero() {
    let dir = tempfile::tempdir().expect("tempdir");
    let img = image(&dir, "health.img");

    let out = engramctl(&["health", "check", &img]);
    assert_eq!(code_of(&out), 0, "clean image must exit 0: {:?}", out);
    let text = stdout_of(&out);
    assert!(text.starts_with("Health check: "), "title line: {}", text);
    assert!(text.contains("verdict"), "verdict field missing: {}", text);
    assert!(text.contains("CLEAN"), "verdict value: {}", text);
    for line in text.lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace: {:?}", line);
    }

    let out = engramctl(&["health", "check", &img, "--format", "json"]);
    assert_eq!(code_of(&out), 0);
    let env_doc = envelope(&out);
    assert_eq!(
        env_doc.get("command").and_then(Json::as_str),
        Some("health check")
    );
    assert_eq!(env_doc.get("status").and_then(Json::as_str), Some("ok"));
    let data = env_doc.get("data").expect("data");
    for key in [
        "image",
        "is_clean",
        "verdict",
        "inodes_checked",
        "nodes_checked",
        "findings",
        "finding_count",
    ] {
        assert!(data.get(key).is_some(), "data.{} missing", key);
    }
    assert_eq!(data.get("verdict").and_then(Json::as_str), Some("CLEAN"));

    // §7.1: a read-only command writes nothing beside the image.
    let residue: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read_dir")
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
        .filter(|name| name != "health.img")
        .collect();
    assert!(residue.is_empty(), "read-only run left files: {:?}", residue);
}

#[test]
fn container_show_reports_the_geometry_in_both_formats() {
    let dir = tempfile::tempdir().expect("tempdir");
    let img = image(&dir, "container.img");

    let out = engramctl(&["container", "show", &img]);
    assert_eq!(code_of(&out), 0);
    let text = stdout_of(&out);
    assert!(text.contains("block_count"), "{}", text);
    assert!(text.contains("4096"), "{}", text);
    assert!(text.contains("consistency"), "{}", text);

    let out = engramctl(&["container", "show", &img, "--format", "json"]);
    let env_doc = envelope(&out);
    let data = env_doc.get("data").expect("data");
    assert_eq!(data.get("block_count").and_then(Json::as_u64), Some(4096));
    assert_eq!(data.get("block_size_bytes").and_then(Json::as_u64), Some(4096));
    assert_eq!(
        data.get("consistency").and_then(Json::as_str),
        Some("stable")
    );
    assert!(data.get("total_size_bytes").is_some(), "bytes pair missing");
    assert!(data.get("total_size_human").is_some(), "human pair missing");

    // --compact is a single line and parses to the same envelope shape.
    let out = engramctl(&["container", "show", &img, "--format", "json", "--compact"]);
    let compact = stdout_of(&out);
    assert_eq!(compact.lines().count(), 1, "compact must be one line");
    envelope(&out);
}

#[test]
fn destructive_commands_refuse_without_yes_and_exit_three() {
    let dir = tempfile::tempdir().expect("tempdir");
    let img = image(&dir, "gate.img");
    let before = std::fs::metadata(&img).expect("metadata").len();

    for args in [
        vec!["volume", "delete", img.as_str(), "root"],
        vec!["space", "trim", img.as_str()],
        vec!["health", "repair", img.as_str()],
    ] {
        let out = engramctl(&args);
        assert_eq!(code_of(&out), 3, "{:?} must be a usage refusal", args);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(stderr.contains("ENG-E-0008"), "wrong code: {}", stderr);
        assert!(stdout_of(&out).is_empty(), "refusal must not print a payload");
    }

    // JSON mode reports the same refusal inside an envelope, still exit 3.
    let out = engramctl(&[
        "snapshot", "delete", &img, "nosuch", "--format", "json",
    ]);
    assert_eq!(code_of(&out), 3);
    let env_doc = envelope(&out);
    assert_eq!(env_doc.get("status").and_then(Json::as_str), Some("error"));
    let diagnostics = env_doc
        .get("diagnostics")
        .and_then(Json::as_arr)
        .expect("diagnostics");
    assert_eq!(
        diagnostics
            .first()
            .and_then(|d| d.get("code"))
            .and_then(Json::as_str),
        Some("ENG-E-0008")
    );

    assert_eq!(
        std::fs::metadata(&img).expect("metadata").len(),
        before,
        "a refused command must not touch the image"
    );
    assert!(
        !Path::new(&format!("{}.lock", img)).exists(),
        "a refused command must not leave a lock"
    );
}

#[test]
fn a_live_lock_blocks_mutation_but_not_inspection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let img = image(&dir, "locked.img");
    let lock = format!("{}.lock", img);
    // Our own PID always answers kill(pid, 0), so the lock reads as live.
    std::fs::write(&lock, format!("{}\n", std::process::id())).expect("write lock");

    let out = engramctl(&["volume", "create", &img, "extra"]);
    assert_eq!(code_of(&out), 4, "busy must exit 4: {:?}", out);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(stderr.contains("ENG-E-0902"), "wrong code: {}", stderr);

    // §7.2: read-only commands still answer, with the consistency caveat.
    let out = engramctl(&["volume", "list", &img, "--format", "json"]);
    assert_eq!(code_of(&out), 1, "warning status maps to exit 1");
    let env_doc = envelope(&out);
    assert_eq!(
        env_doc.get("status").and_then(Json::as_str),
        Some("warning")
    );
    assert_eq!(
        env_doc
            .get("data")
            .and_then(|d| d.get("consistency"))
            .and_then(Json::as_str),
        Some("point-in-time-unstable")
    );
    let codes: Vec<&str> = env_doc
        .get("diagnostics")
        .and_then(Json::as_arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|d| d.get("code").and_then(Json::as_str))
        .collect();
    assert!(codes.contains(&"ENG-W-0901"), "codes: {:?}", codes);

    std::fs::remove_file(&lock).expect("remove lock");

    // With the lock gone the same mutation succeeds and releases its own lock.
    let out = engramctl(&["volume", "create", &img, "extra"]);
    assert_eq!(code_of(&out), 0, "{:?}", out);
    assert!(!Path::new(&lock).exists(), "lock guard must drop the file");

    let out = engramctl(&["health", "check", &img]);
    assert_eq!(code_of(&out), 0, "image must stay clean after a mutation");
}

#[test]
fn usage_errors_never_touch_the_image_and_exit_three() {
    let dir = tempfile::tempdir().expect("tempdir");
    let img = image(&dir, "usage.img");

    for args in [
        vec!["volume", "list", img.as_str(), "--nope"],
        vec!["volume", "list", img.as_str(), "--dry-run"],
        vec!["volume", "list", img.as_str(), "--quiet", "--verbose"],
        vec!["volume", "list", img.as_str(), "--compact"],
        vec!["nosuchobject", "list", img.as_str()],
        vec!["volume", "nosuchaction", img.as_str()],
        vec!["volume", "list"],
        vec!["volume", "list", img.as_str(), "extra"],
    ] {
        let out = engramctl(&args);
        assert_eq!(code_of(&out), 3, "{:?} should be a usage error", args);
        assert!(
            stdout_of(&out).is_empty(),
            "{:?} must not print a payload",
            args
        );
    }
    assert!(!Path::new(&format!("{}.lock", img)).exists());
}

#[test]
fn dry_run_plans_without_writing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let img = image(&dir, "dry.img");
    let before = std::fs::read(&img).expect("read image");

    let out = engramctl(&[
        "snapshot", "create", &img, "planned", "--dry-run", "--format", "json",
    ]);
    assert_eq!(code_of(&out), 0, "a plan is not a warning: {:?}", out);
    let env_doc = envelope(&out);
    let data = env_doc.get("data").expect("data");
    assert_eq!(data.get("dry_run"), Some(&Json::Bool(true)));
    assert!(data.get("planned").is_some(), "planned block missing");
    let codes: Vec<&str> = env_doc
        .get("diagnostics")
        .and_then(Json::as_arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|d| d.get("code").and_then(Json::as_str))
        .collect();
    assert!(codes.contains(&"ENG-I-0004"), "codes: {:?}", codes);

    assert_eq!(
        std::fs::read(&img).expect("read image"),
        before,
        "--dry-run must not write a byte"
    );
    assert!(!Path::new(&format!("{}.lock", img)).exists());

    let out = engramctl(&["snapshot", "list", &img, "--format", "json"]);
    let listing = envelope(&out);
    assert_eq!(
        listing
            .get("data")
            .and_then(|d| d.get("snapshot_count"))
            .and_then(Json::as_u64),
        Some(0),
        "the planned snapshot must not exist"
    );
}

#[test]
fn every_read_only_command_emits_a_parsable_envelope() {
    let dir = tempfile::tempdir().expect("tempdir");
    let img = image(&dir, "sweep.img");
    assert_eq!(code_of(&engramctl(&["volume", "create", &img, "data"])), 0);
    assert_eq!(code_of(&engramctl(&["snapshot", "create", &img, "s1"])), 0);

    let sweep: Vec<Vec<&str>> = vec![
        vec!["container", "show", &img],
        vec!["container", "verify-layout", &img],
        vec!["container", "label", &img],
        vec!["checkpoint", "list", &img],
        vec!["checkpoint", "show", &img],
        vec!["volume", "list", &img],
        vec!["volume", "show", &img, "root"],
        vec!["snapshot", "list", &img],
        vec!["snapshot", "show", &img, "s1"],
        vec!["snapshot", "space", &img, "s1"],
        vec!["snapshot", "diff", &img, "--from", "s1", "--to", "live"],
        vec!["health", "check", &img],
        vec!["health", "status", &img],
        vec!["space", "usage", &img],
        vec!["space", "usage", &img, "--by", "volume"],
        vec!["space", "usage", &img, "--by", "snapshot"],
        vec!["space", "defrag", &img, "--analyze"],
        vec!["file", "list", &img, "/"],
        vec!["key", "status", &img],
        vec!["diag", "codes"],
        vec!["diag", "version"],
        vec!["diag", "collect", &img],
        vec!["session", "list", &img],
    ];
    for args in sweep {
        let mut with_json = args.clone();
        with_json.extend(["--format", "json"]);
        let out = engramctl(&with_json);
        assert!(
            code_of(&out) <= 1,
            "{:?} failed with {}: {}",
            args,
            code_of(&out),
            String::from_utf8_lossy(&out.stderr)
        );
        let env_doc = envelope(&out);
        assert_eq!(
            env_doc.get("command").and_then(Json::as_str),
            Some(format!("{} {}", args[0], args[1]).as_str())
        );

        // The text rendering of the same command obeys §0.5.
        let out = engramctl(&args);
        for line in stdout_of(&out).lines() {
            assert_eq!(line, line.trim_end(), "trailing whitespace in {:?}", args);
            assert!(line.is_ascii(), "non-ASCII output in {:?}", args);
        }
    }

    let residue: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read_dir")
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
        .filter(|name| name != "sweep.img")
        .collect();
    assert!(residue.is_empty(), "sweep left files behind: {:?}", residue);
}

#[test]
fn the_diagnostic_registry_is_ascii_and_well_formed() {
    // §0.5: ASCII only in everything engramctl emits — the registry is printed
    // verbatim by `diag codes` and quoted in every diagnostic line.
    for entry in engram_core::ctl::diag::REGISTRY {
        assert!(entry.code.is_ascii(), "code {:?}", entry.code);
        assert!(entry.title.is_ascii(), "title of {}: {:?}", entry.code, entry.title);
        assert!(entry.hint.is_ascii(), "hint of {}: {:?}", entry.code, entry.hint);
        assert_eq!(entry.title, entry.title.trim(), "padded title: {}", entry.code);
    }
}
