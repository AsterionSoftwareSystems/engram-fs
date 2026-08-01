//! Object `container` — the image as a whole.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.1 (command registry), §3.4 (text
//! rendering), §5.9 (uniform object-module contract), §8 (`ENG-*-01xx`).
//!
//! Actions: `create` (M, D), `show` (RO), `label` (RO without `TEXT`, M with
//! it), `verify-layout` (RO).
//!
//! Rules honoured here:
//!   * `create` is destructive: it refuses without `--yes` (§1.6) and refuses
//!     to replace an existing path without `--force` (§2.1). It takes the
//!     `<image>.lock` sidecar around `mkfs` so a mounted image is never
//!     overwritten (§9.1).
//!   * `verify-layout` is the cheap "is this even an ENGRAM image" probe: it
//!     opens the block device directly and never loads the allocator, so it
//!     still answers on an image whose allocator will not load. It takes no
//!     lock and writes nothing.
//!   * Nothing here prints; every action returns a [`CmdOutput`] (§5.9).

use std::path::Path;

use crate::block::{BlockDevice, BLOCK_SIZE};
use crate::checkpoint::{checkpoint_list, checkpoint_recover, CHECKPOINT_AREA_BLOCKS};
use crate::fuse_fs;
use crate::superblock::Superblock;

use super::args::{Ctx, Invocation};
use super::diag::{lib, CtlError, Status};
use super::image::{self, Image, LockState};
use super::json::JsonValue;
use super::secret;
use super::table::{addr_string, Table};
use super::CmdOutput;

/// Smallest container this tool will create: 4096 blocks = 16 MiB (§2.1).
const MIN_BLOCKS: u64 = 4096;
/// On-disk limit for the container label (`Superblock::container_label`).
const MAX_LABEL_BYTES: usize = 255;
/// The passphrase source flags of §1.7, for the `--encrypt none` conflict.
const PASSPHRASE_FLAGS: [&str; 4] = [
    "passphrase-file",
    "passphrase-fd",
    "passphrase-env",
    "passphrase",
];

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "create" => create(ctx, inv),
        "label" => label(ctx, inv),
        "show" => show(ctx, inv),
        "verify-layout" => verify_layout(ctx, inv),
        other => Err(CtlError::usage(
            "ENG-E-0003",
            format!("unknown action 'container {}'", other),
        )
        .ctx("object", JsonValue::s("container"))
        .ctx("action", JsonValue::s(other))),
    }
}

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    match action {
        "create" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            ("block_count", JsonValue::s("u64")),
            ("block_size_bytes", JsonValue::s("u64")),
            ("total_size_bytes", JsonValue::s("u64")),
            ("total_size_human", JsonValue::s("string")),
            (
                "encryption_mode",
                JsonValue::s("enum:none|volume|per-file"),
            ),
            ("label", JsonValue::s("string")),
            ("replaced_existing", JsonValue::s("bool")),
            (
                "planned",
                JsonValue::obj(vec![
                    ("block_count", JsonValue::s("u64")),
                    ("total_size_bytes", JsonValue::s("u64")),
                    ("total_size_human", JsonValue::s("string")),
                    (
                        "encryption_mode",
                        JsonValue::s("enum:none|volume|per-file"),
                    ),
                    ("label", JsonValue::s("string")),
                    ("replace_existing", JsonValue::s("bool")),
                ]),
            ),
        ])),
        "label" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("label", JsonValue::s("string")),
            ("label_set", JsonValue::s("bool")),
            ("previous_label", JsonValue::s("string")),
            ("dry_run", JsonValue::s("bool")),
            (
                "planned",
                JsonValue::obj(vec![("label", JsonValue::s("string"))]),
            ),
        ])),
        "show" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("label", JsonValue::s("string")),
            ("version", JsonValue::s("string")),
            ("block_size_bytes", JsonValue::s("u64")),
            ("block_count", JsonValue::s("u64")),
            ("total_size_bytes", JsonValue::s("u64")),
            ("total_size_human", JsonValue::s("string")),
            ("used_blocks", JsonValue::s("u64")),
            ("free_blocks", JsonValue::s("u64")),
            ("used_pct", JsonValue::s("f64")),
            ("checkpoint_seq", JsonValue::s("u64")),
            ("legacy_single_volume", JsonValue::s("bool")),
            ("volume_count", JsonValue::s("u64")),
            ("snapshot_count", JsonValue::s("u64")),
            (
                "integrity_level",
                JsonValue::s("enum:normal|elevated|full|scrub-recommended"),
            ),
            ("integrity_level_raw", JsonValue::s("u64")),
            ("sampling_factor", JsonValue::s("u64")),
            ("shared_block_count", JsonValue::s("u64")),
            ("trim_queue_length", JsonValue::s("u64")),
            ("punch_hole_supported", JsonValue::s("bool")),
            ("bitmap_start", JsonValue::s("u64")),
            ("bitmap_block_count", JsonValue::s("u64")),
            ("refcount_start", JsonValue::s("u64")),
            ("refcount_block_count", JsonValue::s("u64")),
            ("cib_start", JsonValue::s("u64")),
            ("cib_block_count", JsonValue::s("u64")),
            ("cab_start", JsonValue::s("u64")),
            ("cab_block_count", JsonValue::s("u64")),
            ("container_omap_root", JsonValue::s("u64")),
            ("volume_catalog_root", JsonValue::s("u64")),
            ("snapshot_catalog_root", JsonValue::s("u64")),
            ("refcount_tree_root", JsonValue::s("u64")),
            ("checksum_tree_root", JsonValue::s("u64")),
        ])),
        "verify-layout" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("consistency", JsonValue::s("string")),
            ("verdict", JsonValue::s("enum:CLEAN|ERROR")),
            ("block_size_bytes", JsonValue::s("u64")),
            ("block_count", JsonValue::s("u64")),
            ("device_blocks", JsonValue::s("u64")),
            ("checkpoint_ring_blocks", JsonValue::s("u64")),
            ("checkpoint_slots_valid", JsonValue::s("u64")),
            ("checkpoint_seq", JsonValue::s("u64")),
            ("bitmap_start", JsonValue::s("u64")),
            ("bitmap_block_count", JsonValue::s("u64")),
            ("refcount_start", JsonValue::s("u64")),
            ("refcount_block_count", JsonValue::s("u64")),
            ("cib_start", JsonValue::s("u64")),
            ("cib_block_count", JsonValue::s("u64")),
            ("cab_start", JsonValue::s("u64")),
            ("cab_block_count", JsonValue::s("u64")),
            ("check_count", JsonValue::s("u64")),
            ("checks_failed", JsonValue::s("u64")),
            (
                "checks",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("name", JsonValue::s("string")),
                    ("ok", JsonValue::s("bool")),
                    ("detail", JsonValue::s("string")),
                ])]),
            ),
        ])),
        _ => None,
    }
}

// ── container show ─────────────────────────────────────────────────

/// `container show <IMAGE>` — identity, geometry and occupancy (§2.1).
fn show(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    // §1.7 resolution runs even though container metadata is plaintext: it is
    // what reports ENG-W-0801 for the discouraged inline form. The secret is
    // dropped (and wiped) immediately — nothing here needs a key.
    drop(secret::resolve(ctx, &inv.flags, "", "Passphrase")?);

    let image = image::open_ro(ctx, path)?;
    if image.legacy_single_volume() {
        ctx.info("ENG-I-0003", "image has no volume catalog (legacy single-volume)");
    }
    let volume_count = image.volumes()?.len() as u64;
    let snapshot_count = count_snapshots(&image)?;
    let sb = &image.sb;

    let mut data = image.identity_json();
    data.insert("volume_count", JsonValue::u(volume_count));
    data.insert("snapshot_count", JsonValue::u(snapshot_count));
    data.insert(
        "integrity_level",
        JsonValue::s(integrity_level_name(sb.integrity_level)),
    );
    data.insert(
        "integrity_level_raw",
        JsonValue::u(sb.integrity_level as u64),
    );
    data.insert("sampling_factor", JsonValue::u(sb.sampling_factor));
    data.insert(
        "shared_block_count",
        JsonValue::u(image.alloc.cache_entries() as u64),
    );
    data.insert(
        "trim_queue_length",
        JsonValue::u(image.alloc.trim_queue_len() as u64),
    );
    data.insert(
        "punch_hole_supported",
        JsonValue::b(image.dev.trim_supported()),
    );
    for (key, value) in geometry_pairs(sb) {
        data.insert(key, JsonValue::u(value));
    }

    let mut table = Table::kv(Some(&format!("Container: {}", path)));
    table.pair("label", label_or_dash(&sb.container_label));
    table.pair("version", sb.version_display());
    table.pair("block_size_bytes", format!("{}", sb.block_size));
    table.pair("block_count", format!("{}", sb.block_count));
    table.pair("total_size", image.total_size_human());
    let free_blocks = image.alloc.free_count();
    let used_blocks = sb.block_count.saturating_sub(free_blocks);
    table.pair_pct("used_blocks", used_blocks, sb.block_count);
    table.pair("free_blocks", format!("{}", free_blocks));
    table.pair("checkpoint_seq", format!("{}", sb.checkpoint_seq));
    table.pair("volume_count", format!("{}", volume_count));
    table.pair("snapshot_count", format!("{}", snapshot_count));
    table.pair(
        "integrity_level",
        integrity_level_name(sb.integrity_level),
    );
    table.pair("sampling_factor", format!("{}", sb.sampling_factor));
    table.pair(
        "shared_block_count",
        format!("{}", image.alloc.cache_entries()),
    );
    table.pair(
        "trim_queue_length",
        format!("{}", image.alloc.trim_queue_len()),
    );
    table.pair(
        "punch_hole_supported",
        yes_no(image.dev.trim_supported()),
    );
    table.pair("consistency", image.consistency());
    for (key, value) in geometry_pairs(sb) {
        if key.ends_with("_root") {
            table.pair(key, addr_string(value));
        } else {
            table.pair(key, format!("{}", value));
        }
    }
    Ok(CmdOutput::new(data, table))
}

/// Region and root addresses, in a fixed order shared by `data` and the table.
fn geometry_pairs(sb: &Superblock) -> Vec<(&'static str, u64)> {
    vec![
        ("bitmap_start", sb.bitmap_start),
        ("bitmap_block_count", sb.bitmap_block_count),
        ("refcount_start", sb.refcount_start),
        ("refcount_block_count", sb.refcount_block_count),
        ("cib_start", sb.cib_start),
        ("cib_block_count", sb.cib_block_count),
        ("cab_start", sb.cab_start),
        ("cab_block_count", sb.cab_block_count),
        ("container_omap_root", sb.container_omap_root),
        ("volume_catalog_root", sb.volume_catalog_root),
        ("snapshot_catalog_root", sb.snapshot_catalog_root),
        ("refcount_tree_root", sb.refcount_tree_root),
        ("checksum_tree_root", sb.checksum_tree_root),
    ]
}

/// Number of snapshots across every volume; `0` when the image has none.
fn count_snapshots(image: &Image) -> Result<u64, CtlError> {
    match image.snapshot_catalog() {
        None => Ok(0),
        Some(catalog) => catalog
            .list(&image.dev, &image.container_omap)
            .map(|records| records.len() as u64)
            .map_err(|e| lib("ENG-E-0300", "list snapshots", e)),
    }
}

/// Persisted integrity escalation level as the lowercase enum of §3.2.
fn integrity_level_name(level: u8) -> &'static str {
    match level {
        0 => "normal",
        1 => "elevated",
        2 => "full",
        3 => "scrub-recommended",
        _ => "unknown",
    }
}

/// `-` for an unset label (§3.4: a not-applicable cell renders as `-`).
fn label_or_dash(label: &str) -> String {
    if label.is_empty() {
        "-".to_string()
    } else {
        label.to_string()
    }
}

/// ASCII boolean for text output.
fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

// ── container label ────────────────────────────────────────────────

/// `container label <IMAGE> [TEXT]` — read without `TEXT`, set with it (§2.1).
fn label(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    match inv.target_opt(1) {
        None => label_show(ctx, path),
        Some(text) => label_set(ctx, path, text),
    }
}

/// The read-only half of `container label`.
fn label_show(ctx: &Ctx, path: &str) -> Result<CmdOutput, CtlError> {
    let image = image::open_ro(ctx, path)?;
    let current = image.sb.container_label.clone();
    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(path)),
        ("consistency", JsonValue::s(image.consistency())),
        ("label", JsonValue::s(current.clone())),
        ("label_set", JsonValue::b(false)),
    ]);
    let mut table = Table::kv(Some(&format!("Container label: {}", path)));
    table.pair("label", label_or_dash(&current));
    Ok(CmdOutput::new(data, table))
}

/// The mutating half of `container label`. Under `--dry-run` the image is
/// opened read-only, no lock is taken and nothing is committed (§1.5).
fn label_set(ctx: &Ctx, path: &str, text: &str) -> Result<CmdOutput, CtlError> {
    check_label(text)?;
    let mut image = image::open_rw(ctx, path)?;
    let previous = image.sb.container_label.clone();

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(path)),
        (
            "consistency".to_string(),
            JsonValue::s(image.consistency()),
        ),
        ("dry_run".to_string(), JsonValue::b(ctx.dry_run)),
        ("label_set".to_string(), JsonValue::b(!ctx.dry_run)),
        ("previous_label".to_string(), JsonValue::s(previous.clone())),
        ("label".to_string(), JsonValue::s(text)),
    ];

    let mut table = Table::kv(Some(&format!("Container label: {}", path)));
    table.pair("previous_label", label_or_dash(&previous));
    table.pair("label", label_or_dash(text));

    if ctx.dry_run {
        pairs.push((
            "planned".to_string(),
            JsonValue::obj(vec![("label", JsonValue::s(text))]),
        ));
        table.pair("dry_run", "yes");
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    image.sb.container_label = text.to_string();
    image.commit(None)?;
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

/// `ENG-E-0103` when the label exceeds the on-disk maximum (§2.1).
fn check_label(text: &str) -> Result<(), CtlError> {
    let len = text.as_bytes().len();
    if len > MAX_LABEL_BYTES {
        return Err(CtlError::new(
            "ENG-E-0103",
            format!("label is {} bytes; the maximum is {}", len, MAX_LABEL_BYTES),
        )
        .ctx("label_bytes", JsonValue::u(len as u64)));
    }
    Ok(())
}

// ── container create ───────────────────────────────────────────────

/// `container create <IMAGE>` — format a new container (§2.1). Destructive:
/// it requires `--yes`, and `--force` on top of it to replace an existing path.
fn create(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    if !ctx.yes && !ctx.dry_run {
        return Err(CtlError::usage(
            "ENG-E-0008",
            "container create writes a new filesystem over the target path",
        )
        .hint("rerun with --yes, or with --dry-run to preview")
        .ctx("image", JsonValue::s(path)));
    }

    let block_count = requested_blocks(inv)?;
    let mode = inv
        .flags
        .choice("encrypt", &["none", "volume", "per-file"])?
        .unwrap_or("none");
    let new_label = inv.flags.value("label").unwrap_or("");
    check_label(new_label)?;

    let passphrase_given = PASSPHRASE_FLAGS.iter().any(|f| inv.flags.present(f));
    if mode == "none" && passphrase_given {
        return Err(CtlError::usage(
            "ENG-E-0006",
            "a passphrase was given but --encrypt is 'none'",
        )
        .hint("pass --encrypt volume or --encrypt per-file, or drop the passphrase flag"));
    }

    let exists = Path::new(path).exists();
    let force = inv.flags.present("force");
    if exists && !force {
        return Err(CtlError::new(
            "ENG-E-0102",
            format!("'{}' already exists", path),
        )
        .ctx("image", JsonValue::s(path)));
    }

    let total_bytes = block_count.saturating_mul(BLOCK_SIZE as u64);
    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(path)),
        ("dry_run".to_string(), JsonValue::b(ctx.dry_run)),
        ("block_count".to_string(), JsonValue::u(block_count)),
        (
            "block_size_bytes".to_string(),
            JsonValue::u(BLOCK_SIZE as u64),
        ),
    ];
    JsonValue::push_bytes(&mut pairs, "total_size", total_bytes);
    pairs.push(("encryption_mode".to_string(), JsonValue::s(mode)));
    pairs.push(("label".to_string(), JsonValue::s(new_label)));
    pairs.push((
        "replaced_existing".to_string(),
        JsonValue::b(exists && !ctx.dry_run),
    ));

    let mut table = Table::kv(Some(&format!("Container: {}", path)));
    table.pair("block_count", format!("{}", block_count));
    table.pair_bytes("total_size", total_bytes);
    table.pair("encryption_mode", mode);
    table.pair("label", label_or_dash(new_label));
    table.pair("replace_existing", yes_no(exists));

    if ctx.dry_run {
        let mut planned: Vec<(String, JsonValue)> = vec![
            ("block_count".to_string(), JsonValue::u(block_count)),
        ];
        JsonValue::push_bytes(&mut planned, "total_size", total_bytes);
        planned.push(("encryption_mode".to_string(), JsonValue::s(mode)));
        planned.push(("label".to_string(), JsonValue::s(new_label)));
        planned.push(("replace_existing".to_string(), JsonValue::b(exists)));
        pairs.push(("planned".to_string(), JsonValue::Object(planned)));
        table.pair("dry_run", "yes");
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    // The passphrase is resolved before the lock so a failed prompt costs
    // nothing. It lives no longer than this function.
    let passphrase = if mode == "none" {
        None
    } else {
        Some(secret::resolve_required(
            ctx,
            &inv.flags,
            "",
            "Passphrase",
        )?)
    };

    // Scope the lock: `mkfs` opens the path itself (§4.6), and the label pass
    // below needs `open_rw` to take the very same sidecar.
    {
        let _guard = image::acquire_lock(path)?;
        if exists {
            std::fs::remove_file(path)
                .map_err(|e| lib("ENG-E-0102", "replace the existing path", e))?;
        }
        let secret_bytes = passphrase.as_ref().map(|p| p.as_bytes()).unwrap_or(&[]);
        let result = match mode {
            "volume" => fuse_fs::mkfs_encrypted(path, block_count, secret_bytes),
            "per-file" => fuse_fs::mkfs_per_file_encrypted(path, block_count, secret_bytes),
            _ => fuse_fs::mkfs(path, block_count),
        };
        result.map_err(|e| {
            CtlError::new("ENG-E-0107", format!("mkfs: {}", e)).ctx("image", JsonValue::s(path))
        })?;
    }
    drop(passphrase);

    if !new_label.is_empty() {
        let mut image = image::open_rw(ctx, path)?;
        image.sb.container_label = new_label.to_string();
        image.commit(None)?;
    }
    ctx.info("ENG-I-0101", format!("created container '{}'", path));
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

/// Exactly one of `--blocks` / `--size`, converted to a block count and
/// checked against the 4096-block minimum (§2.1).
fn requested_blocks(inv: &Invocation) -> Result<u64, CtlError> {
    let blocks = inv.flags.u64("blocks")?;
    let size_bytes = inv.flags.bytes("size")?;
    let block_count = match (blocks, size_bytes) {
        (Some(_), Some(_)) => {
            return Err(CtlError::usage(
                "ENG-E-0006",
                "--blocks and --size are mutually exclusive",
            ))
        }
        (None, None) => {
            return Err(CtlError::usage(
                "ENG-E-0005",
                "one of --blocks or --size is required",
            ))
        }
        (Some(blocks), None) => blocks,
        (None, Some(bytes)) => bytes / BLOCK_SIZE as u64,
    };
    if block_count < MIN_BLOCKS {
        return Err(CtlError::new(
            "ENG-E-0101",
            format!(
                "{} blocks is below the {}-block minimum",
                block_count, MIN_BLOCKS
            ),
        )
        .ctx("block_count", JsonValue::u(block_count)));
    }
    Ok(block_count)
}

// ── container verify-layout ────────────────────────────────────────

/// One geometry assertion and its outcome.
struct Check {
    name: &'static str,
    ok: bool,
    detail: String,
}

/// `container verify-layout <IMAGE>` — superblock geometry only, no tree walk
/// and no allocator load (§2.1).
fn verify_layout(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let consistency = probe_consistency(ctx, path);

    let mut dev = BlockDevice::open(Path::new(path))
        .map_err(|e| lib("ENG-E-0100", "open image", e).ctx("image", JsonValue::s(path)))?;
    let device_blocks = dev.block_count();
    let slots = checkpoint_list(&mut dev)
        .map_err(|e| lib("ENG-E-0104", "read the checkpoint ring", e))?;
    if slots.is_empty() {
        return Err(CtlError::new(
            "ENG-E-0108",
            "no valid checkpoint slot: not an ENGRAM container, or the ring is destroyed",
        )
        .ctx("image", JsonValue::s(path)));
    }
    let sb = checkpoint_recover(&mut dev)
        .map_err(|e| lib("ENG-E-0104", "recover the checkpoint", e))?;

    let checks = layout_checks(&sb, device_blocks, slots.len());
    let failed = checks.iter().filter(|c| !c.ok).count() as u64;
    let verdict = if failed == 0 { "CLEAN" } else { "ERROR" };

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(path)),
        ("consistency".to_string(), JsonValue::s(consistency)),
        ("verdict".to_string(), JsonValue::s(verdict)),
        (
            "block_size_bytes".to_string(),
            JsonValue::u(sb.block_size as u64),
        ),
        ("block_count".to_string(), JsonValue::u(sb.block_count)),
        ("device_blocks".to_string(), JsonValue::u(device_blocks)),
        (
            "checkpoint_ring_blocks".to_string(),
            JsonValue::u(CHECKPOINT_AREA_BLOCKS),
        ),
        (
            "checkpoint_slots_valid".to_string(),
            JsonValue::u(slots.len() as u64),
        ),
        (
            "checkpoint_seq".to_string(),
            JsonValue::u(sb.checkpoint_seq),
        ),
    ];
    for (key, value) in region_pairs(&sb) {
        pairs.push((key.to_string(), JsonValue::u(value)));
    }
    pairs.push(("check_count".to_string(), JsonValue::u(checks.len() as u64)));
    pairs.push(("checks_failed".to_string(), JsonValue::u(failed)));
    pairs.push((
        "checks".to_string(),
        JsonValue::arr(
            checks
                .iter()
                .map(|c| {
                    JsonValue::obj(vec![
                        ("name", JsonValue::s(c.name)),
                        ("ok", JsonValue::b(c.ok)),
                        ("detail", JsonValue::s(c.detail.clone())),
                    ])
                })
                .collect(),
        ),
    ));

    let mut table = Table::kv(Some(&format!("Layout: {}", path)));
    table.pair("verdict", verdict);
    table.pair("block_size_bytes", format!("{}", sb.block_size));
    table.pair("block_count", format!("{}", sb.block_count));
    table.pair("device_blocks", format!("{}", device_blocks));
    table.pair(
        "checkpoint_ring_blocks",
        format!("{}", CHECKPOINT_AREA_BLOCKS),
    );
    table.pair("checkpoint_slots_valid", format!("{}", slots.len()));
    table.pair("checkpoint_seq", format!("{}", sb.checkpoint_seq));
    for (key, value) in region_pairs(&sb) {
        table.pair(key, format!("{}", value));
    }
    table.pair(
        "checks_passed",
        format!("{}/{}", checks.len() as u64 - failed, checks.len()),
    );
    for check in checks.iter().filter(|c| !c.ok) {
        table.note(format!("{}: {}", check.name, check.detail));
    }

    let status = if failed == 0 {
        Status::Ok
    } else {
        Status::Error
    };
    if failed > 0 {
        ctx.diag(
            super::diag::Diagnostic::new(
                "ENG-E-0108",
                super::diag::Severity::Error,
                format!("{} layout check(s) failed", failed),
            )
            .hint("the image is not an ENGRAM container, or its superblock is corrupt"),
        );
    }
    Ok(CmdOutput::with_status(
        JsonValue::Object(pairs),
        table,
        status,
    ))
}

/// The four on-disk regions, in a fixed order.
fn region_pairs(sb: &Superblock) -> Vec<(&'static str, u64)> {
    vec![
        ("bitmap_start", sb.bitmap_start),
        ("bitmap_block_count", sb.bitmap_block_count),
        ("refcount_start", sb.refcount_start),
        ("refcount_block_count", sb.refcount_block_count),
        ("cib_start", sb.cib_start),
        ("cib_block_count", sb.cib_block_count),
        ("cab_start", sb.cab_start),
        ("cab_block_count", sb.cab_block_count),
    ]
}

/// Every geometry assertion of §2.1, in a deterministic order.
fn layout_checks(sb: &Superblock, device_blocks: u64, valid_slots: usize) -> Vec<Check> {
    let mut checks: Vec<Check> = Vec::new();
    checks.push(Check {
        name: "block_size",
        ok: sb.block_size as usize == BLOCK_SIZE,
        detail: format!("block_size is {}, expected {}", sb.block_size, BLOCK_SIZE),
    });
    checks.push(Check {
        name: "block_count",
        ok: sb.block_count != 0 && sb.block_count <= device_blocks,
        detail: format!(
            "block_count {} outside the device ({} blocks)",
            sb.block_count, device_blocks
        ),
    });

    let regions: [(&'static str, u64, u64); 4] = [
        ("bitmap_region", sb.bitmap_start, sb.bitmap_block_count),
        ("refcount_region", sb.refcount_start, sb.refcount_block_count),
        ("cib_region", sb.cib_start, sb.cib_block_count),
        ("cab_region", sb.cab_start, sb.cab_block_count),
    ];
    for (name, start, count) in regions {
        if count == 0 {
            checks.push(Check {
                name,
                ok: true,
                detail: "region absent".to_string(),
            });
            continue;
        }
        let past_ring = start >= CHECKPOINT_AREA_BLOCKS;
        let inside = start
            .checked_add(count)
            .map(|end| end <= sb.block_count)
            .unwrap_or(false);
        checks.push(Check {
            name,
            ok: past_ring && inside,
            detail: format!(
                "region {}+{} must sit past the {}-block ring and inside {} blocks",
                start, count, CHECKPOINT_AREA_BLOCKS, sb.block_count
            ),
        });
    }

    let mut overlap: Option<String> = None;
    for (index, (name_a, start_a, count_a)) in regions.iter().enumerate() {
        for (name_b, start_b, count_b) in regions.iter().skip(index + 1) {
            if *count_a == 0 || *count_b == 0 || overlap.is_some() {
                continue;
            }
            // Saturating: a corrupt superblock must not overflow into a panic.
            let end_a = start_a.saturating_add(*count_a);
            let end_b = start_b.saturating_add(*count_b);
            if *start_a < end_b && *start_b < end_a {
                overlap = Some(format!("{} overlaps {}", name_a, name_b));
            }
        }
    }
    checks.push(Check {
        name: "regions_disjoint",
        ok: overlap.is_none(),
        detail: overlap.unwrap_or_else(|| "regions overlap".to_string()),
    });

    checks.push(Check {
        name: "checkpoint_ring",
        ok: valid_slots > 0,
        detail: format!(
            "{} of {} ring slots carry a valid superblock",
            valid_slots, CHECKPOINT_AREA_BLOCKS
        ),
    });
    checks.push(Check {
        name: "superblock_validate",
        ok: sb.validate(device_blocks).is_ok(),
        detail: match sb.validate(device_blocks) {
            Ok(()) => "superblock is self-consistent".to_string(),
            Err(e) => format!("{}", e),
        },
    });
    checks
}

/// Lock probe for the paths that open the block device directly: warns
/// `ENG-W-0901` when a live process holds the image, and reports the §7.2
/// consistency caveat.
fn probe_consistency(ctx: &Ctx, path: &str) -> &'static str {
    match image::lock_state(path) {
        LockState::Held(pid) => {
            ctx.warn(
                "ENG-W-0901",
                format!(
                    "image is locked by live PID {}; results are point-in-time",
                    pid
                ),
                None,
            );
            "point-in-time-unstable"
        }
        _ => "stable",
    }
}

#[cfg(test)]
#[path = "container_test.rs"]
mod tests;
