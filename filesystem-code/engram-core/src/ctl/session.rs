//! Object `session` — the live mounted filesystem (§2.10).
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.10 (registry), §6.4 (status derivation for
//! the online commands), §9.1 (lock sidecar), §9.2 (virtual xattr control
//! interface), §8 (`ENG-*-09xx` codes).
//!
//! Rules honoured here:
//!   * The control interface is addressed as `<mountpoint>/.` — the trailing
//!     `/.` is what makes the FUSE layer resolve the root inode, exactly as
//!     `main.rs::run_defrag_online` does.
//!   * Only the two trigger xattrs are ever written, and only on the mount
//!     root. engramctl never writes to a mounted filesystem through normal
//!     file I/O.
//!   * Triggering is asynchronous. `--wait` polls the matching `*_status`
//!     xattr and never re-triggers; a run that is already in flight is
//!     reported with `ENG-W-0902` and left alone.
//!   * `session mount` does not take engramctl's `<image>.lock` — `fuse_fs`
//!     acquires its own inside `mount_readwrite_with_prune` (§9.1).

use std::ffi::CString;
use std::time::{Duration, Instant};

use super::args::{Ctx, Invocation};
use super::diag::{CtlError, Diagnostic, Severity, Status};
use super::image::{self, lock_path, lock_state, LockState};
use super::json::JsonValue;
use super::secret::{self, Passphrase};
use super::table::{human_bytes, Column, Table};
use super::CmdOutput;

/// Virtual xattr names of the control interface (§9.2).
const FSCK_TRIGGER: &str = "engram.fsck_trigger";
const FSCK_STATUS: &str = "engram.fsck_status";
const DEFRAG_TRIGGER: &str = "engram.defrag_trigger";
const DEFRAG_STATUS: &str = "engram.defrag_status";
const SHARED_BLOCKS: &str = "engram.shared_blocks";
/// `getxattr` buffer size mandated by §9.2.
const XATTR_BUF: usize = 4096;
/// Default poll period while `--wait`ing, in milliseconds (§2.10).
const DEFAULT_POLL_MS: u64 = 500;
/// Default auto-snapshot retention of `session mount` (§2.10).
const DEFAULT_MAX_AUTO_SNAPSHOTS: u64 = 10;

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "check" => check(ctx, inv),
        "defrag" => defrag(ctx, inv),
        "list" => list(ctx, inv),
        "mount" => mount(ctx, inv),
        "shared-blocks" => shared_blocks(ctx, inv),
        "status" => status(ctx, inv),
        "unmount" => unmount(ctx, inv),
        other => Err(
            CtlError::usage("ENG-E-0003", format!("unknown action 'session {}'", other))
                .ctx("action", JsonValue::s(other)),
        ),
    }
}

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    match action {
        "check" => Some(online_schema("fsck", "scrub")),
        "defrag" => Some(online_schema("defrag", "analyze")),
        "list" => Some(JsonValue::obj(vec![
            ("image_count", JsonValue::s("u64")),
            (
                "images",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("image", JsonValue::s("string")),
                    ("lock_path", JsonValue::s("string")),
                    ("lock_state", JsonValue::s("enum:unlocked|held|stale")),
                    ("pid", JsonValue::s("u64")),
                ])]),
            ),
            ("mount_count", JsonValue::s("u64")),
            (
                "mounts",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("mountpoint", JsonValue::s("string")),
                    ("fs_type", JsonValue::s("string")),
                    ("source", JsonValue::s("string")),
                    ("read_only", JsonValue::s("bool")),
                ])]),
            ),
        ])),
        "mount" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("mountpoint", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("read_only", JsonValue::s("bool")),
            ("snapshot", JsonValue::s("string")),
            ("auto_snapshot", JsonValue::s("bool")),
            ("max_auto_snapshots", JsonValue::s("u64")),
            ("dry_run", JsonValue::s("bool")),
            ("mounted_for_seconds", JsonValue::s("u64")),
        ])),
        "shared-blocks" => Some(JsonValue::obj(vec![
            ("mountpoint", JsonValue::s("string")),
            ("path", JsonValue::s("string")),
            ("shared_blocks", JsonValue::s("u64")),
            ("shared_size_bytes", JsonValue::s("u64")),
            ("shared_size_human", JsonValue::s("string")),
        ])),
        "status" => Some(JsonValue::obj(vec![
            ("mountpoint", JsonValue::s("string")),
            ("mounted", JsonValue::s("bool")),
            ("fs_type", JsonValue::s("string")),
            ("fsck_state", JsonValue::s("string")),
            ("fsck_summary", JsonValue::s("string")),
            ("defrag_state", JsonValue::s("string")),
            ("defrag_summary", JsonValue::s("string")),
        ])),
        "unmount" => Some(JsonValue::obj(vec![
            ("mountpoint", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("unmounted", JsonValue::s("bool")),
            ("helper", JsonValue::s("string")),
        ])),
        _ => None,
    }
}

/// Shared `data` schema of the two online (trigger + poll) commands.
fn online_schema(operation: &str, mode_flag: &str) -> JsonValue {
    JsonValue::obj(vec![
        ("mountpoint", JsonValue::s("string")),
        ("operation", JsonValue::s(operation)),
        (mode_flag, JsonValue::s("bool")),
        ("dry_run", JsonValue::s("bool")),
        ("triggered", JsonValue::s("bool")),
        ("waited", JsonValue::s("bool")),
        ("trigger_command", JsonValue::s("string")),
        ("state", JsonValue::s("string")),
        ("summary", JsonValue::s("string")),
        ("error_count", JsonValue::s("u64")),
        ("warning_count", JsonValue::s("u64")),
    ])
}

// ── session check / session defrag ─────────────────────────────────

/// `session check <MOUNT>` — trigger the online fsck of §9.2.
fn check(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let scrub = inv.flags.present("scrub");
    let command = if scrub { "verify --scrub" } else { "verify" };
    online(
        ctx,
        inv,
        OnlineOp {
            operation: "fsck",
            mode_key: "scrub",
            mode_value: scrub,
            trigger: FSCK_TRIGGER,
            status: FSCK_STATUS,
            command: command.to_string(),
            title: "Online check",
        },
    )
}

/// `session defrag <MOUNT>` — trigger the online defragmentation of §9.2.
fn defrag(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let analyze = inv.flags.present("analyze");
    let threshold = inv.flags.usize("threshold")?;
    let command = match (analyze, threshold) {
        (true, _) => "analyze".to_string(),
        (false, Some(n)) => format!("run --threshold {}", n),
        (false, None) => "run".to_string(),
    };
    online(
        ctx,
        inv,
        OnlineOp {
            operation: "defrag",
            mode_key: "analyze",
            mode_value: analyze,
            trigger: DEFRAG_TRIGGER,
            status: DEFRAG_STATUS,
            command,
            title: "Online defrag",
        },
    )
}

/// One online operation: which xattrs it uses and what it triggers.
struct OnlineOp {
    operation: &'static str,
    mode_key: &'static str,
    mode_value: bool,
    trigger: &'static str,
    status: &'static str,
    command: String,
    title: &'static str,
}

/// The shared body of `session check` and `session defrag`: read the current
/// state, trigger unless one is already running, then report or poll (§2.10).
fn online(ctx: &Ctx, inv: &Invocation, op: OnlineOp) -> Result<CmdOutput, CtlError> {
    let mountpoint = inv.target(0)?;
    let wait = inv.flags.present("wait");
    let poll_ms = inv.flags.u64("poll-interval")?.unwrap_or(DEFAULT_POLL_MS);
    let timeout_s = inv.flags.u64("timeout")?.unwrap_or(0);
    let root = control_path(mountpoint)?;

    // Reading the status first also proves this is an ENGRAM mountpoint.
    let initial = get_xattr(&root, mountpoint, op.status)?;

    if ctx.dry_run {
        let mut pairs = base_online_data(mountpoint, &op, true);
        pairs.push(("triggered".to_string(), JsonValue::b(false)));
        pairs.push(("waited".to_string(), JsonValue::b(false)));
        pairs.push((
            "trigger_command".to_string(),
            JsonValue::s(op.command.clone()),
        ));
        pairs.push(("state".to_string(), JsonValue::s(initial.clone())));
        pairs.push(("summary".to_string(), JsonValue::s("")));
        pairs.push(("error_count".to_string(), JsonValue::u(0)));
        pairs.push(("warning_count".to_string(), JsonValue::u(0)));
        pairs.push((
            "planned".to_string(),
            JsonValue::obj(vec![
                ("xattr", JsonValue::s(op.trigger)),
                ("value", JsonValue::s(op.command.clone())),
            ]),
        ));
        let mut table = Table::kv(Some(&format!("{}: {}", op.title, mountpoint)));
        table.pair("planned_trigger", format!("{}={}", op.trigger, op.command));
        table.pair("state", initial);
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    let triggered = if is_running(&initial) {
        ctx.warn(
            "ENG-W-0902",
            format!("an online {} run is already in progress", op.operation),
            Some("wait for it to finish, or poll with `engramctl session status`".to_string()),
        );
        false
    } else {
        set_xattr(&root, mountpoint, op.trigger, &op.command)?;
        ctx.info("ENG-I-0901", format!("online {} triggered", op.operation));
        true
    };

    let state = if wait {
        wait_for_completion(&root, mountpoint, op.status, poll_ms, timeout_s)?
    } else {
        get_xattr(&root, mountpoint, op.status)?
    };

    let outcome = classify(&state);
    if outcome.status == Status::Error {
        ctx.diag(
            Diagnostic::new(
                "ENG-E-0906",
                Severity::Error,
                format!("online {} reported: {}", op.operation, state),
            )
            .ctx("mountpoint", JsonValue::s(mountpoint))
            .ctx("state", JsonValue::s(state.clone())),
        );
    }

    let mut pairs = base_online_data(mountpoint, &op, false);
    pairs.push(("triggered".to_string(), JsonValue::b(triggered)));
    pairs.push(("waited".to_string(), JsonValue::b(wait)));
    pairs.push((
        "trigger_command".to_string(),
        JsonValue::s(op.command.clone()),
    ));
    pairs.push(("state".to_string(), JsonValue::s(state.clone())));
    pairs.push(("summary".to_string(), JsonValue::s(outcome.summary.clone())));
    pairs.push(("error_count".to_string(), JsonValue::u(outcome.errors)));
    pairs.push(("warning_count".to_string(), JsonValue::u(outcome.warnings)));

    let mut table = Table::kv(Some(&format!("{}: {}", op.title, mountpoint)));
    table.pair("operation", op.operation);
    table.pair(op.mode_key, yes_no(op.mode_value));
    table.pair("triggered", yes_no(triggered));
    table.pair("state", state);
    if !outcome.summary.is_empty() {
        table.pair("summary", outcome.summary.clone());
    }
    Ok(CmdOutput::with_status(
        JsonValue::Object(pairs),
        table,
        outcome.status,
    ))
}

/// The identity fields both online commands emit before their outcome.
fn base_online_data(mountpoint: &str, op: &OnlineOp, dry_run: bool) -> Vec<(String, JsonValue)> {
    vec![
        ("mountpoint".to_string(), JsonValue::s(mountpoint)),
        ("operation".to_string(), JsonValue::s(op.operation)),
        (op.mode_key.to_string(), JsonValue::b(op.mode_value)),
        ("dry_run".to_string(), JsonValue::b(dry_run)),
    ]
}

/// Poll `status` until the run finishes, or fail with `ENG-E-0905` (§2.10).
fn wait_for_completion(
    root: &CString,
    mountpoint: &str,
    status: &str,
    poll_ms: u64,
    timeout_s: u64,
) -> Result<String, CtlError> {
    let started = Instant::now();
    let interval = Duration::from_millis(poll_ms.max(1));
    let deadline = Duration::from_secs(timeout_s);
    loop {
        let state = get_xattr(root, mountpoint, status)?;
        if is_terminal(&state) {
            return Ok(state);
        }
        if timeout_s > 0 && started.elapsed() >= deadline {
            return Err(CtlError::new(
                "ENG-E-0905",
                format!(
                    "timed out after {}s waiting for the online operation (last state: {})",
                    timeout_s, state
                ),
            )
            .ctx("mountpoint", JsonValue::s(mountpoint))
            .ctx("state", JsonValue::s(state)));
        }
        std::thread::sleep(interval);
    }
}

// ── session status ─────────────────────────────────────────────────

/// `session status <MOUNT>` — both control statuses plus mount liveness.
fn status(_ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let mountpoint = inv.target(0)?;
    let root = control_path(mountpoint)?;
    let fsck_state = get_xattr(&root, mountpoint, FSCK_STATUS)?;
    let defrag_state = get_xattr(&root, mountpoint, DEFRAG_STATUS)?;
    let entry = mount_entry(mountpoint);
    let fs_type = entry
        .as_ref()
        .map(|m| m.fs_type.clone())
        .unwrap_or_else(|| "-".to_string());

    let fsck = classify(&fsck_state);
    let defrag = classify(&defrag_state);

    let data = JsonValue::obj(vec![
        ("mountpoint", JsonValue::s(mountpoint)),
        ("mounted", JsonValue::b(entry.is_some())),
        ("fs_type", JsonValue::s(fs_type.clone())),
        ("fsck_state", JsonValue::s(fsck_state.clone())),
        ("fsck_summary", JsonValue::s(fsck.summary.clone())),
        ("defrag_state", JsonValue::s(defrag_state.clone())),
        ("defrag_summary", JsonValue::s(defrag.summary.clone())),
    ]);

    let mut table = Table::kv(Some(&format!("Session: {}", mountpoint)));
    table.pair("mounted", yes_no(entry.is_some()));
    table.pair("fs_type", fs_type);
    table.pair("fsck_state", fsck_state);
    table.pair("defrag_state", defrag_state);
    Ok(CmdOutput::with_status(
        data,
        table,
        Status::worst(fsck.status, defrag.status),
    ))
}

// ── session shared-blocks ──────────────────────────────────────────

/// `session shared-blocks <MOUNT> <PATH>` — the `engram.shared_blocks` xattr.
fn shared_blocks(_ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let mountpoint = inv.target(0)?;
    let path = inv.target(1)?;
    let target = join_path(mountpoint, path);
    let c_target = cstring(&target)?;
    let raw = get_xattr(&c_target, &target, SHARED_BLOCKS)?;
    let blocks: u64 = raw.trim().parse().map_err(|_| {
        CtlError::new(
            "ENG-E-0901",
            format!("'{}' did not return a block count: {}", SHARED_BLOCKS, raw),
        )
        .ctx("path", JsonValue::s(target.clone()))
    })?;
    let bytes = blocks.saturating_mul(crate::block::BLOCK_SIZE as u64);

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("mountpoint".to_string(), JsonValue::s(mountpoint)),
        ("path".to_string(), JsonValue::s(path)),
        ("shared_blocks".to_string(), JsonValue::u(blocks)),
    ];
    JsonValue::push_bytes(&mut pairs, "shared_size", bytes);

    let mut table = Table::kv(Some(&format!("Shared blocks: {}", target)));
    table.pair("shared_blocks", format!("{}", blocks));
    table.pair("shared_size", human_bytes(bytes));
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── session list ───────────────────────────────────────────────────

/// `session list [IMAGE...]` — lock state per image, plus the ENGRAM mounts
/// this kernel reports (§2.10).
fn list(_ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let images = if inv.targets.is_empty() {
        locked_images_here()
    } else {
        inv.targets.clone()
    };

    let mut rows: Vec<JsonValue> = Vec::new();
    let mut table = Table::columns(
        None,
        vec![
            Column::left("IMAGE"),
            Column::left("LOCK_STATE"),
            Column::right("PID"),
        ],
    );
    table.subtitle = Some(count_line(images.len(), "image"));
    table.set_empty_message("No images.");

    for path in &images {
        let (state, pid) = match lock_state(path) {
            LockState::Unlocked => ("unlocked", 0u64),
            LockState::Held(pid) => ("held", pid as u64),
            LockState::Stale(pid) => ("stale", pid as u64),
        };
        rows.push(JsonValue::obj(vec![
            ("image", JsonValue::s(path.clone())),
            (
                "lock_path",
                JsonValue::s(lock_path(path).to_string_lossy().to_string()),
            ),
            ("lock_state", JsonValue::s(state)),
            ("pid", JsonValue::u(pid)),
        ]));
        table.row(vec![
            path.clone(),
            state.to_string(),
            if pid == 0 {
                "-".to_string()
            } else {
                format!("{}", pid)
            },
        ]);
    }

    let mounts = engram_mounts();
    let mount_json: Vec<JsonValue> = mounts
        .iter()
        .map(|m| {
            JsonValue::obj(vec![
                ("mountpoint", JsonValue::s(m.mountpoint.clone())),
                ("fs_type", JsonValue::s(m.fs_type.clone())),
                ("source", JsonValue::s(m.source.clone())),
                ("read_only", JsonValue::b(m.read_only)),
            ])
        })
        .collect();
    for entry in &mounts {
        table.note(format!(
            "mounted engram filesystem at {} ({})",
            entry.mountpoint,
            if entry.read_only { "ro" } else { "rw" }
        ));
    }

    let data = JsonValue::obj(vec![
        ("image_count", JsonValue::u(images.len() as u64)),
        ("images", JsonValue::arr(rows)),
        ("mount_count", JsonValue::u(mounts.len() as u64)),
        ("mounts", JsonValue::arr(mount_json)),
    ]);
    Ok(CmdOutput::new(data, table))
}

/// Every `*.lock` sidecar in the current directory, as image paths, sorted so
/// that the listing is deterministic (§0.5).
fn locked_images_here() -> Vec<String> {
    let mut images: Vec<String> = Vec::new();
    let entries = match std::fs::read_dir(".") {
        Ok(entries) => entries,
        Err(_) => return images,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(stem) = name.strip_suffix(".lock") {
            if !stem.is_empty() {
                images.push(stem.to_string());
            }
        }
    }
    images.sort();
    images
}

// ── session mount / session unmount ────────────────────────────────

/// The actual mount implementation, supplied by whichever binary links it
/// (t-2149 stage B): `engram-core` has no `fuser` dependency, so it cannot
/// implement `session mount` itself — `engramctl`'s `main()` registers the
/// real (fuser-backed) implementation from the `engram-fs` frontend crate
/// here once at startup. This is the one seam the workspace split could not
/// make a pure file move: today's monolith let `engramctl` call straight
/// into `fuse_fs::mount_*`, and splitting fuser out of this crate without
/// changing that behaviour needs exactly one indirection.
pub trait MountBackend: Sync {
    fn mount_snapshot(&self, image_path: &str, mountpoint: &str, snapshot_name: &str)
        -> Result<(), String>;
    fn mount_readonly_volume_with_passphrase(
        &self, image_path: &str, mountpoint: &str, volume_name: &str,
        passphrase: Option<&[u8]>,
    ) -> Result<(), String>;
    fn mount_readwrite_with_prune(
        &self, image_path: &str, mountpoint: &str, volume_name: &str,
        passphrase: Option<&[u8]>, auto_snapshot: bool, max_auto_snapshots: usize,
    ) -> Result<(), String>;
}

static MOUNT_BACKEND: std::sync::OnceLock<&'static dyn MountBackend> = std::sync::OnceLock::new();

/// Register the real mount backend. Must be called once, before the first
/// `session mount` dispatch — `engramctl::main` does this before parsing argv.
pub fn set_mount_backend(backend: &'static dyn MountBackend) {
    MOUNT_BACKEND.set(backend).ok().expect("mount backend already set");
}

fn mount_backend() -> &'static dyn MountBackend {
    *MOUNT_BACKEND.get().expect(
        "mount backend not set — the binary must call ctl::session::set_mount_backend at startup")
}

/// `session mount <IMAGE> <MOUNT>` — run the FUSE event loop until unmount.
fn mount(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let mountpoint = inv.target(1)?;
    let volume = inv.flags.value("volume").unwrap_or("root");
    let snapshot = inv.flags.value("snapshot");
    // `--snapshot` implies read-only (§2.10).
    let read_only = inv.flags.present("read-only") || snapshot.is_some();
    let no_auto = inv.flags.present("no-auto-snapshot");
    let max_auto = inv
        .flags
        .u64("max-auto-snapshots")?
        .unwrap_or(DEFAULT_MAX_AUTO_SNAPSHOTS);
    let auto_snapshot = !read_only && !no_auto;

    if read_only && no_auto {
        ctx.info(
            "ENG-I-0902",
            "--no-auto-snapshot has no effect on a read-only mount",
        );
    }
    if mount_entry(mountpoint).is_some() {
        return Err(CtlError::busy(
            "ENG-E-0902",
            format!("'{}' is already a mountpoint", mountpoint),
        )
        .ctx("mountpoint", JsonValue::s(mountpoint)));
    }

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(image_path)),
        ("mountpoint".to_string(), JsonValue::s(mountpoint)),
        ("volume".to_string(), JsonValue::s(volume)),
        ("read_only".to_string(), JsonValue::b(read_only)),
        ("snapshot".to_string(), JsonValue::s(snapshot.unwrap_or(""))),
        ("auto_snapshot".to_string(), JsonValue::b(auto_snapshot)),
        ("max_auto_snapshots".to_string(), JsonValue::u(max_auto)),
        ("dry_run".to_string(), JsonValue::b(ctx.dry_run)),
    ];
    let mut table = Table::kv(Some(&format!("Session mount: {}", mountpoint)));
    table.pair("image", image_path);
    table.pair("volume", volume);
    table.pair("read_only", yes_no(read_only));
    table.pair("snapshot", snapshot.unwrap_or("-"));
    table.pair("auto_snapshot", yes_no(auto_snapshot));

    if ctx.dry_run {
        pairs.push(("mounted_for_seconds".to_string(), JsonValue::u(0)));
        pairs.push((
            "planned".to_string(),
            JsonValue::obj(vec![
                ("action", JsonValue::s(mount_kind(read_only, snapshot))),
                ("mountpoint", JsonValue::s(mountpoint)),
            ]),
        ));
        table.pair("planned", mount_kind(read_only, snapshot));
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    // The passphrase is resolved before the event loop so that a TTY prompt
    // happens while the terminal is still ours (§1.7).
    let passphrase = match snapshot {
        // `mount_snapshot` reads a frozen view and takes no passphrase.
        Some(_) => None,
        None => resolve_mount_passphrase(ctx, inv, image_path, volume)?,
    };

    let started = Instant::now();
    let backend = mount_backend();
    let result = match snapshot {
        Some(name) => backend.mount_snapshot(image_path, mountpoint, name),
        None if read_only => backend.mount_readonly_volume_with_passphrase(
            image_path,
            mountpoint,
            volume,
            passphrase.as_ref().map(|p| p.as_bytes()),
        ),
        None => backend.mount_readwrite_with_prune(
            image_path,
            mountpoint,
            volume,
            passphrase.as_ref().map(|p| p.as_bytes()),
            auto_snapshot,
            max_auto as usize,
        ),
    };
    drop(passphrase);
    result.map_err(|e| {
        CtlError::new("ENG-E-0903", format!("mount failed: {}", e))
            .ctx("image", JsonValue::s(image_path))
            .ctx("mountpoint", JsonValue::s(mountpoint))
    })?;

    let seconds = started.elapsed().as_secs();
    pairs.push(("mounted_for_seconds".to_string(), JsonValue::u(seconds)));
    table.pair("mounted_for_seconds", format!("{}", seconds));
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

/// Which of the three mount modes an invocation selected.
fn mount_kind(read_only: bool, snapshot: Option<&str>) -> &'static str {
    if snapshot.is_some() {
        "mount snapshot read-only"
    } else if read_only {
        "mount read-only"
    } else {
        "mount read-write"
    }
}

/// Resolve the mount passphrase, prompting only when the volume really is
/// encrypted. The probe open is read-only and takes no lock (§9.1).
fn resolve_mount_passphrase(
    ctx: &Ctx,
    inv: &Invocation,
    image_path: &str,
    volume: &str,
) -> Result<Option<Passphrase>, CtlError> {
    if let Some(pass) = secret::resolve(ctx, &inv.flags, "", "Passphrase")? {
        return Ok(Some(pass));
    }
    let encrypted = {
        let probe = image::open_ro(ctx, image_path)?;
        let (record, _omap) = probe.volume(volume)?;
        record.encrypted
    };
    if !encrypted {
        return Ok(None);
    }
    secret::resolve_required(
        ctx,
        &inv.flags,
        "",
        &format!("Passphrase for volume '{}'", volume),
    )
    .map(Some)
}

/// `session unmount <MOUNT>` — `fusermount3 -u`, falling back to `fusermount`.
fn unmount(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let mountpoint = inv.target(0)?;

    if ctx.dry_run {
        let data = JsonValue::obj(vec![
            ("mountpoint", JsonValue::s(mountpoint)),
            ("dry_run", JsonValue::b(true)),
            ("unmounted", JsonValue::b(false)),
            ("helper", JsonValue::s("fusermount3")),
            (
                "planned",
                JsonValue::obj(vec![
                    ("action", JsonValue::s("fusermount3 -u")),
                    ("mountpoint", JsonValue::s(mountpoint)),
                ]),
            ),
        ]);
        let mut table = Table::kv(Some(&format!("Session unmount: {}", mountpoint)));
        table.pair("planned", format!("fusermount3 -u {}", mountpoint));
        return Ok(CmdOutput::new(data, table));
    }

    let helper = run_unmount(mountpoint)?;
    let data = JsonValue::obj(vec![
        ("mountpoint", JsonValue::s(mountpoint)),
        ("dry_run", JsonValue::b(false)),
        ("unmounted", JsonValue::b(true)),
        ("helper", JsonValue::s(helper)),
    ]);
    let mut table = Table::kv(Some(&format!("Session unmount: {}", mountpoint)));
    table.pair("unmounted", "yes");
    table.pair("helper", helper);
    Ok(CmdOutput::new(data, table))
}

/// Try `fusermount3 -u`, then `fusermount -u`; report which one worked.
/// Neither binary present is `ENG-E-0904` with the manual remedy (§2.10).
fn run_unmount(mountpoint: &str) -> Result<&'static str, CtlError> {
    let mut missing = 0usize;
    let mut last_error: Option<String> = None;
    for helper in ["fusermount3", "fusermount"] {
        match std::process::Command::new(helper)
            .args(["-u", mountpoint])
            .output()
        {
            Ok(output) if output.status.success() => {
                return Ok(if helper == "fusermount3" {
                    "fusermount3"
                } else {
                    "fusermount"
                });
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                last_error = Some(if stderr.is_empty() {
                    format!("{} exited with {}", helper, output.status)
                } else {
                    format!("{}: {}", helper, stderr)
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing += 1,
            Err(e) => last_error = Some(format!("{}: {}", helper, e)),
        }
    }
    if missing == 2 {
        return Err(CtlError::new(
            "ENG-E-0904",
            "neither fusermount3 nor fusermount is installed",
        )
        .hint(format!("unmount manually with `umount {}`", mountpoint))
        .ctx("mountpoint", JsonValue::s(mountpoint)));
    }
    Err(CtlError::new(
        "ENG-E-0903",
        format!(
            "unmount failed: {}",
            last_error.unwrap_or_else(|| "unknown error".to_string())
        ),
    )
    .ctx("mountpoint", JsonValue::s(mountpoint)))
}

// ── virtual xattr plumbing (§9.2) ──────────────────────────────────

/// `<mountpoint>/.` — the trailing `/.` resolves the FUSE root inode.
fn control_path(mountpoint: &str) -> Result<CString, CtlError> {
    let joined = if mountpoint.ends_with('/') {
        format!("{}.", mountpoint)
    } else {
        format!("{}/.", mountpoint)
    };
    cstring(&joined)
}

/// `<mountpoint>/<path>`, with exactly one separator between them.
fn join_path(mountpoint: &str, path: &str) -> String {
    let base = mountpoint.trim_end_matches('/');
    let rest = path.trim_start_matches('/');
    if rest.is_empty() {
        format!("{}/.", base)
    } else {
        format!("{}/{}", base, rest)
    }
}

/// A `CString` for a filesystem path; an embedded NUL is `ENG-E-0900` (§9.2).
fn cstring(path: &str) -> Result<CString, CtlError> {
    CString::new(path).map_err(|_| {
        CtlError::new("ENG-E-0900", format!("path '{}' contains a NUL byte", path))
            .ctx("path", JsonValue::s(path))
    })
}

/// Read one virtual xattr from an already-validated path.
fn get_xattr(path: &CString, display: &str, name: &str) -> Result<String, CtlError> {
    let attr = cstring(name)?;
    let mut buf = vec![0u8; XATTR_BUF];
    // SAFETY: both pointers are valid NUL-terminated C strings and the buffer
    // really is `buf.len()` bytes long.
    let len = unsafe {
        libc::getxattr(
            path.as_ptr(),
            attr.as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
        )
    };
    if len < 0 {
        return Err(xattr_error("read", display, name));
    }
    let len = (len as usize).min(buf.len());
    let bytes = buf.get(..len).unwrap_or(&[]);
    Ok(String::from_utf8_lossy(bytes).trim().to_string())
}

/// Write one trigger xattr on the mount root.
fn set_xattr(path: &CString, display: &str, name: &str, value: &str) -> Result<(), CtlError> {
    let attr = cstring(name)?;
    // SAFETY: both pointers are valid NUL-terminated C strings and `value` is
    // borrowed for the whole call.
    let ret = unsafe {
        libc::setxattr(
            path.as_ptr(),
            attr.as_ptr(),
            value.as_ptr() as *const libc::c_void,
            value.len(),
            0,
        )
    };
    if ret != 0 {
        return Err(xattr_error("write", display, name));
    }
    Ok(())
}

/// Map `errno` onto the session code registry (§9.2).
fn xattr_error(what: &str, path: &str, name: &str) -> CtlError {
    let err = std::io::Error::last_os_error();
    let code = match err.raw_os_error() {
        Some(libc::ENODATA) | Some(libc::ENOTSUP) => "ENG-E-0901",
        Some(libc::EPERM) => "ENG-E-0907",
        _ => "ENG-E-0900",
    };
    CtlError::new(code, format!("{} '{}' on {}: {}", what, name, path, err))
        .ctx("mountpoint", JsonValue::s(path))
        .ctx("xattr", JsonValue::s(name))
}

// ── status-string derivation (§6.4) ────────────────────────────────

/// The parsed form of one `*_status` string.
struct Outcome {
    status: Status,
    summary: String,
    errors: u64,
    warnings: u64,
}

/// `complete: CLEAN` ⇒ ok; `complete: N error(s), M warning(s)` ⇒ error when
/// `N > 0`, warning when `N == 0 && M > 0`; `error: …` ⇒ error; anything else
/// (`idle`, `running …`) ⇒ ok (§6.4).
fn classify(state: &str) -> Outcome {
    let trimmed = state.trim();
    if let Some(rest) = trimmed.strip_prefix("complete:") {
        let summary = rest.trim().to_string();
        if summary == "CLEAN" {
            return Outcome {
                status: Status::Ok,
                summary,
                errors: 0,
                warnings: 0,
            };
        }
        let (errors, warnings) = parse_counts(&summary);
        let status = if errors > 0 {
            Status::Error
        } else if warnings > 0 {
            Status::Warning
        } else {
            Status::Ok
        };
        return Outcome {
            status,
            summary,
            errors,
            warnings,
        };
    }
    if trimmed.starts_with("error") {
        return Outcome {
            status: Status::Error,
            summary: trimmed
                .strip_prefix("error:")
                .unwrap_or(trimmed)
                .trim()
                .to_string(),
            errors: 1,
            warnings: 0,
        };
    }
    Outcome {
        status: Status::Ok,
        summary: String::new(),
        errors: 0,
        warnings: 0,
    }
}

/// Extract `(errors, warnings)` from `"2 error(s), 1 warning(s)"`.
fn parse_counts(summary: &str) -> (u64, u64) {
    let mut errors = 0u64;
    let mut warnings = 0u64;
    let mut pending: Option<u64> = None;
    for token in summary.split(|c: char| c.is_whitespace() || c == ',') {
        if token.is_empty() {
            continue;
        }
        if let Ok(value) = token.parse::<u64>() {
            pending = Some(value);
            continue;
        }
        if token.starts_with("error") {
            if let Some(value) = pending.take() {
                errors = value;
            }
        } else if token.starts_with("warning") {
            if let Some(value) = pending.take() {
                warnings = value;
            }
        }
    }
    (errors, warnings)
}

/// True once a run has finished, either way (`--wait` stops here).
fn is_terminal(state: &str) -> bool {
    let trimmed = state.trim();
    trimmed.starts_with("complete") || trimmed.starts_with("error")
}

/// True while a run is in flight — the case `ENG-W-0902` describes.
fn is_running(state: &str) -> bool {
    let trimmed = state.trim();
    !trimmed.is_empty() && !trimmed.starts_with("idle") && !is_terminal(trimmed)
}

// ── /proc/self/mounts ──────────────────────────────────────────────

/// One FUSE mount as the kernel reports it.
struct MountEntry {
    source: String,
    mountpoint: String,
    fs_type: String,
    read_only: bool,
}

/// The mount table entry for `mountpoint`, when it is a FUSE mount.
fn mount_entry(mountpoint: &str) -> Option<MountEntry> {
    let wanted = mountpoint.trim_end_matches('/');
    read_mounts()
        .into_iter()
        .find(|m| m.mountpoint.trim_end_matches('/') == wanted)
}

/// Every ENGRAM FUSE mount in `/proc/self/mounts`, in kernel order.
fn engram_mounts() -> Vec<MountEntry> {
    read_mounts()
        .into_iter()
        .filter(|m| m.source == "engram-fs" || m.fs_type == "fuse.engram-fs")
        .collect()
}

/// Parse `/proc/self/mounts`, keeping FUSE entries only. Octal escapes
/// (`\040` for a space) are decoded; an unreadable table yields no rows.
fn read_mounts() -> Vec<MountEntry> {
    let contents = match std::fs::read_to_string("/proc/self/mounts") {
        Ok(contents) => contents,
        Err(_) => return Vec::new(),
    };
    let mut entries = Vec::new();
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        let source = match fields.next() {
            Some(field) => unescape_mount(field),
            None => continue,
        };
        let mountpoint = match fields.next() {
            Some(field) => unescape_mount(field),
            None => continue,
        };
        let fs_type = match fields.next() {
            Some(field) => unescape_mount(field),
            None => continue,
        };
        if !fs_type.starts_with("fuse") {
            continue;
        }
        let options = fields.next().unwrap_or("");
        let read_only = options.split(',').any(|opt| opt == "ro");
        entries.push(MountEntry {
            source,
            mountpoint,
            fs_type,
            read_only,
        });
    }
    entries
}

/// Decode the `\NNN` octal escapes `/proc/self/mounts` uses for spaces, tabs,
/// newlines and backslashes.
fn unescape_mount(field: &str) -> String {
    if !field.contains('\\') {
        return field.to_string();
    }
    let chars: Vec<char> = field.chars().collect();
    let mut out = String::with_capacity(field.len());
    let mut idx = 0usize;
    while idx < chars.len() {
        let current = chars.get(idx).copied().unwrap_or('\\');
        if current == '\\' && idx + 3 < chars.len() {
            let digits: String = chars
                .get(idx + 1..idx + 4)
                .map(|slice| slice.iter().collect())
                .unwrap_or_default();
            if let Ok(value) = u32::from_str_radix(&digits, 8) {
                if let Some(decoded) = char::from_u32(value) {
                    out.push(decoded);
                    idx += 4;
                    continue;
                }
            }
        }
        out.push(current);
        idx += 1;
    }
    out
}

// ── small shared helpers ───────────────────────────────────────────

/// `"3 images"` / `"1 image"` for the count line of §3.4.
fn count_line(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{} {}", count, noun)
    } else {
        format!("{} {}s", count, noun)
    }
}

/// Boolean rendering for text mode.
fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

#[cfg(test)]
#[path = "session_test.rs"]
mod tests;
