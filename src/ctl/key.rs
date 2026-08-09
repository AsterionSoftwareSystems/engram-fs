//! Object `key` — encryption administration (§2.9).
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.9 (registry), §4.2 (volume + keybag API),
//! §5.9 (uniform object-module contract), §8 (`ENG-*-08xx` codes).
//!
//! Rules honoured here:
//!   * Key material never reaches `data`, a diagnostic `context` or a message:
//!     `key status` reports the KDF *parameters* only — never the salt, never
//!     the wrapped VEK, never the verification hash.
//!   * `key verify` reports success or failure and nothing else: a rejected
//!     passphrase is `ENG-E-0803` with no partial information.
//!   * `key rekey` follows `main.rs::run_rekey` — read the keybag block,
//!     `Keybag::rekey`, write the block back, commit. The VEK is unchanged, so
//!     no data block is rewritten (`ENG-I-0801`). v2 volumes (mode >= 3) rekey
//!     the slot hierarchy instead and write BOTH keybag copies plus the CKB
//!     watermark (FINDING 3) — see `rekey_v2`/`write_vkb_pair`.

use crate::block::{zero_block, BlockDevice};
use crate::crypto::{CryptoError, Keybag, VolumeKeybag, SLOT_STATE_ACTIVE};
use crate::fuse_fs;
use crate::volume::VolumeRecord;

use super::args::{Ctx, Invocation};
use super::diag::{lib, CtlError, Diagnostic, Severity, Status};
use super::image::{self, Image};
use super::json::JsonValue;
use super::secret::{self, Passphrase};
use super::table::{Column, Table};
use super::CmdOutput;

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "status" => status(ctx, inv),
        "verify" => verify(ctx, inv),
        "rekey" => rekey(ctx, inv),
        "slots" => slots(ctx, inv),
        "slot-add" => slot_add(ctx, inv),
        "slot-remove" => slot_remove(ctx, inv),
        "recovery" => recovery(ctx, inv),
        "export-header" => export_header(ctx, inv),
        "import-header" => import_header(ctx, inv),
        other => Err(
            CtlError::usage("ENG-E-0003", format!("unknown action 'key {}'", other))
                .ctx("action", JsonValue::s(other)),
        ),
    }
}

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    match action {
        "status" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            (
                "consistency",
                JsonValue::s("enum:stable|point-in-time-unstable"),
            ),
            ("volume_count", JsonValue::s("u64")),
            ("encrypted_volume_count", JsonValue::s("u64")),
            (
                "volumes",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("volume_id", JsonValue::s("u64")),
                    ("name", JsonValue::s("string")),
                    ("encrypted", JsonValue::s("bool")),
                    ("encryption_mode", JsonValue::s("enum:none|volume|per-file")),
                    ("keybag_block", JsonValue::s("u64")),
                    ("keybag_readable", JsonValue::s("bool")),
                    ("keybag_version", JsonValue::s("u64")),
                    ("argon2_time", JsonValue::s("u64")),
                    ("argon2_memory_kib", JsonValue::s("u64")),
                    ("argon2_parallelism", JsonValue::s("u64")),
                ])]),
            ),
        ])),
        "verify" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            (
                "consistency",
                JsonValue::s("enum:stable|point-in-time-unstable"),
            ),
            ("volume", JsonValue::s("string")),
            ("volume_id", JsonValue::s("u64")),
            ("encrypted", JsonValue::s("bool")),
            ("encryption_mode", JsonValue::s("enum:none|volume|per-file")),
            ("keybag_block", JsonValue::s("u64")),
            ("passphrase_valid", JsonValue::s("bool")),
        ])),
        "rekey" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("volume_id", JsonValue::s("u64")),
            ("encryption_mode", JsonValue::s("enum:none|volume|per-file")),
            ("keybag_block", JsonValue::s("u64")),
            ("dry_run", JsonValue::s("bool")),
            ("rekeyed", JsonValue::s("bool")),
            (
                "planned",
                JsonValue::obj(vec![
                    ("action", JsonValue::s("string")),
                    ("keybag_block", JsonValue::s("u64")),
                ]),
            ),
            ("note", JsonValue::s("string")),
        ])),
        "slots" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("generation", JsonValue::s("u64")),
            ("active", JsonValue::s("u64")),
            ("capacity", JsonValue::s("u64")),
            (
                "slots",
                JsonValue::arr(vec![JsonValue::obj(vec![
                    ("slot", JsonValue::s("u64")),
                    ("state", JsonValue::s("enum:active|empty")),
                    ("kind", JsonValue::s("enum:passphrase|recovery|keyfile|-")),
                    ("label", JsonValue::s("string")),
                    ("created", JsonValue::s("string")),
                ])]),
            ),
        ])),
        "slot-add" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("slot", JsonValue::s("u64")),
            ("kind", JsonValue::s("enum:passphrase")),
            ("generation", JsonValue::s("u64")),
            ("dry_run", JsonValue::s("bool")),
            ("added", JsonValue::s("bool")),
            ("note", JsonValue::s("string")),
        ])),
        "slot-remove" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("slot", JsonValue::s("u64")),
            ("kind", JsonValue::s("enum:passphrase|recovery|keyfile|unknown")),
            ("label", JsonValue::s("string")),
            ("removed_own_slot", JsonValue::s("bool")),
            ("remaining_active", JsonValue::s("u64")),
            ("dry_run", JsonValue::s("bool")),
            ("removed", JsonValue::s("bool")),
        ])),
        "recovery" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("slot", JsonValue::s("u64")),
            ("kind", JsonValue::s("enum:recovery")),
            ("generation", JsonValue::s("u64")),
            ("dry_run", JsonValue::s("bool")),
            ("added", JsonValue::s("bool")),
            ("recovery_key", JsonValue::s("string (present only when added)")),
        ])),
        "export-header" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("output", JsonValue::s("string")),
            ("generation", JsonValue::s("u64")),
            ("bytes", JsonValue::s("u64")),
        ])),
        "import-header" => Some(JsonValue::obj(vec![
            ("image", JsonValue::s("string")),
            ("volume", JsonValue::s("string")),
            ("input", JsonValue::s("string")),
            ("generation", JsonValue::s("u64")),
            ("rolled_back_watermark", JsonValue::s("bool")),
            ("dry_run", JsonValue::s("bool")),
            ("imported", JsonValue::s("bool")),
        ])),
        _ => None,
    }
}

// ── key status ─────────────────────────────────────────────────────

/// `key status <IMAGE>` — encryption mode and KDF parameters, per volume.
fn status(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let image = image::open_ro(ctx, path)?;
    let volumes = image.volumes()?;

    let mut rows: Vec<JsonValue> = Vec::new();
    let mut table = Table::columns(
        Some(&format!("Key status: {}", path)),
        vec![
            Column::right("VOLUME_ID"),
            Column::left("NAME"),
            Column::left("ENCRYPTION_MODE"),
            Column::right("KEYBAG_BLOCK"),
            Column::right("ARGON2_TIME"),
            Column::right("ARGON2_MEMORY_KIB"),
            Column::right("ARGON2_PARALLELISM"),
        ],
    );
    table.subtitle = Some(count_line(volumes.len(), "volume"));
    table.set_empty_message("No volumes.");

    let mut encrypted_count = 0u64;
    let mut keybag_errors = false;
    for record in &volumes {
        let mode = encryption_mode(record);
        if record.encrypted {
            encrypted_count += 1;
        }
        // A missing or corrupt keybag is reported as unreadable rather than
        // failing the whole listing: `key status` is a diagnosis command.
        //
        // v2 volumes (mode >= 3) report from the slot hierarchy: keybag
        // version 2 and the first active slot's real KDF parameters, read
        // mirror-resilient. For them `keybag_readable` is the v2 parse ALONE:
        // the v1 parser's legacy bare-parse fallback returns Ok(garbage) for
        // ANY block, so it cannot vouch for a v2 keybag — a destroyed VKB
        // must report unreadable, or ENG-E-0801 never fires.
        let v1 = if record.encrypted && record.keybag_block != 0 {
            read_keybag(&image.dev, record.keybag_block).ok()
        } else {
            None
        };
        let v2 = if record.encrypted && record.keybag_block != 0
            && record.encryption_mode >= 3
        {
            read_vkb_status(&image.dev, record).ok()
        } else {
            None
        };
        let keybag_readable = if record.encryption_mode >= 3 {
            v2.is_some()
        } else {
            v1.is_some()
        };
        if record.encrypted && !keybag_readable {
            keybag_errors = true;
            ctx.diag(
                Diagnostic::new(
                    "ENG-E-0801",
                    Severity::Error,
                    format!("keybag of volume '{}' is unreadable", record.name),
                )
                .ctx("volume", JsonValue::s(record.name.clone()))
                .ctx("keybag_block", JsonValue::u(record.keybag_block)),
            );
        }
        let (version, time, memory, parallel) = if record.encryption_mode >= 3 {
            match &v2 {
                Some((t, m, p)) => (2, *t, *m, *p),
                None => (0, 0, 0, 0),
            }
        } else {
            match &v1 {
                Some(kb) => (
                    kb.version as u64,
                    kb.argon2_time as u64,
                    kb.argon2_mem as u64,
                    kb.argon2_par as u64,
                ),
                None => (0, 0, 0, 0),
            }
        };

        rows.push(JsonValue::obj(vec![
            ("volume_id", JsonValue::u(record.volume_id)),
            ("name", JsonValue::s(record.name.clone())),
            ("encrypted", JsonValue::b(record.encrypted)),
            ("encryption_mode", JsonValue::s(mode)),
            ("keybag_block", JsonValue::u(record.keybag_block)),
            ("keybag_readable", JsonValue::b(keybag_readable)),
            ("keybag_version", JsonValue::u(version)),
            ("argon2_time", JsonValue::u(time)),
            ("argon2_memory_kib", JsonValue::u(memory)),
            ("argon2_parallelism", JsonValue::u(parallel)),
        ]));
        table.row(vec![
            format!("{}", record.volume_id),
            record.name.clone(),
            mode.to_string(),
            dash_zero(record.keybag_block),
            dash_zero(time),
            dash_zero(memory),
            dash_zero(parallel),
        ]);
    }

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(path)),
        ("consistency", JsonValue::s(image.consistency())),
        ("volume_count", JsonValue::u(volumes.len() as u64)),
        ("encrypted_volume_count", JsonValue::u(encrypted_count)),
        ("volumes", JsonValue::arr(rows)),
    ]);
    let status = if keybag_errors {
        Status::Error
    } else {
        Status::Ok
    };
    Ok(CmdOutput::with_status(data, table, status))
}

// ── key verify ─────────────────────────────────────────────────────

/// `key verify <IMAGE>` — attempt an unlock and report success or failure.
fn verify(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let image = image::open_ro(ctx, path)?;
    let name = volume_name(inv);
    let (record, _omap) = image.volume(name)?;
    require_encrypted(&record)?;

    let pass = secret::resolve_required(
        ctx,
        &inv.flags,
        "",
        &format!("Passphrase for volume '{}'", record.name),
    )?;
    // The result is deliberately discarded: a per-file VEK is key material.
    image.unlock(&record, Some(&pass))?;
    drop(pass);

    let mode = encryption_mode(&record);
    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(path)),
        ("consistency", JsonValue::s(image.consistency())),
        ("volume", JsonValue::s(record.name.clone())),
        ("volume_id", JsonValue::u(record.volume_id)),
        ("encrypted", JsonValue::b(true)),
        ("encryption_mode", JsonValue::s(mode)),
        ("keybag_block", JsonValue::u(record.keybag_block)),
        ("passphrase_valid", JsonValue::b(true)),
    ]);

    let mut table = Table::kv(Some(&format!("Key verify: {}", path)));
    table.pair("volume", record.name.clone());
    table.pair("encryption_mode", mode);
    table.pair("keybag_block", dash_zero(record.keybag_block));
    table.pair("passphrase_valid", "yes");
    Ok(CmdOutput::new(data, table))
}

// ── key rekey ──────────────────────────────────────────────────────

/// `key rekey <IMAGE>` — replace the passphrase that wraps the volume key.
/// The VEK is untouched, so no data block is rewritten (§2.9).
fn rekey(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let mut image = image::open_rw(ctx, path)?;
    let name = volume_name(inv);
    let (record, _omap) = image.volume(name)?;
    require_encrypted(&record)?;
    let keybag_block = record.keybag_block;
    let mode = encryption_mode(&record);

    let old = secret::resolve_required(ctx, &inv.flags, "old-", "Old passphrase")?;
    let new = secret::resolve_required(ctx, &inv.flags, "", "New passphrase")?;
    // Computing the new keybag validates the old passphrase, which is why a
    // dry run does it too — the plan is verified, nothing is written.
    //
    // v2 volumes (mode >= 3) rekey the slot hierarchy; the write phase then
    // has to move BOTH keybag copies and the CKB watermark, or the revoked
    // passphrase keeps opening the volume through the stale mirror
    // (FINDING 3).
    let v2_keybag = if record.encryption_mode >= 3 {
        Some(rekey_v2(&image.dev, &record, &old, &new)?)
    } else {
        None
    };
    let v1_keybag = if v2_keybag.is_none() {
        let keybag = read_keybag(&image.dev, keybag_block)?;
        Some(rekey_keybag(&keybag, &old, &new)?)
    } else {
        None
    };
    drop(old);
    drop(new);

    let mut pairs: Vec<(String, JsonValue)> = vec![
        ("image".to_string(), JsonValue::s(path)),
        ("volume".to_string(), JsonValue::s(record.name.clone())),
        ("volume_id".to_string(), JsonValue::u(record.volume_id)),
        ("encryption_mode".to_string(), JsonValue::s(mode)),
        ("keybag_block".to_string(), JsonValue::u(keybag_block)),
        ("dry_run".to_string(), JsonValue::b(ctx.dry_run)),
    ];
    let mut table = Table::kv(Some(&format!("Key rekey: {}", path)));
    table.pair("volume", record.name.clone());
    table.pair("encryption_mode", mode);
    table.pair("keybag_block", dash_zero(keybag_block));

    let planned = JsonValue::obj(vec![
        (
            "action",
            JsonValue::s("rewrite keybag with the new passphrase"),
        ),
        ("keybag_block", JsonValue::u(keybag_block)),
    ]);

    if ctx.dry_run {
        pairs.push(("rekeyed".to_string(), JsonValue::b(false)));
        pairs.push(("planned".to_string(), planned));
        pairs.push(("note".to_string(), JsonValue::s(NOTE_SAME_VEK)));
        table.pair("planned", "rewrite keybag with the new passphrase");
        table.pair("rekeyed", "no");
        table.note(NOTE_SAME_VEK);
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    match (&v2_keybag, &v1_keybag) {
        (Some(vkb), _) => write_vkb_pair(&mut image, &record, vkb)?,
        (None, Some(kb)) => write_keybag(&image.dev, keybag_block, kb)?,
        (None, None) => unreachable!("one of the two rekey paths always runs"),
    }
    commit_rekey(&mut image)?;
    ctx.info("ENG-I-0801", "data unchanged by rekey; same VEK");

    pairs.push(("rekeyed".to_string(), JsonValue::b(true)));
    pairs.push(("planned".to_string(), planned));
    pairs.push(("note".to_string(), JsonValue::s(NOTE_SAME_VEK)));
    table.pair("rekeyed", "yes");
    table.note(NOTE_SAME_VEK);
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

/// The invariant `key rekey` states in `data.note` (§2.9).
const NOTE_SAME_VEK: &str = "the volume encryption key is unchanged; no data block was rewritten";

/// Commit the rewritten keybag. A failure here leaves the image at the previous
/// checkpoint (§7.3) — the keybag block write is not visible without it.
fn commit_rekey(image: &mut Image) -> Result<(), CtlError> {
    image.commit(None).map_err(|e| {
        CtlError::new("ENG-E-0012", format!("aborted before commit: {}", e.message))
            .hint("the image is unchanged at the last checkpoint")
    })
}

// ── helpers ────────────────────────────────────────────────────────

/// `--volume`, defaulting to `root` (§2 flag group VOL).
fn volume_name(inv: &Invocation) -> &str {
    inv.flags.value("volume").unwrap_or("root")
}

/// The `encryption_mode` enumeration of §3.2: both per-file modes (v1 mode 2
/// and v2 mode 4) report "per-file"; every other encrypted volume is
/// "volume", including volume-wide v2 (mode 3).
fn encryption_mode(record: &VolumeRecord) -> &'static str {
    match (record.encrypted, record.encryption_mode) {
        (false, _) => "none",
        (true, 2) | (true, 4) => "per-file",
        (true, _) => "volume",
    }
}

/// Reject an unencrypted volume with `ENG-E-0800` (§8).
fn require_encrypted(record: &VolumeRecord) -> Result<(), CtlError> {
    if !record.encrypted || record.keybag_block == 0 {
        return Err(CtlError::new(
            "ENG-E-0800",
            format!("volume '{}' is not encrypted", record.name),
        )
        .ctx("volume", JsonValue::s(record.name.clone())));
    }
    Ok(())
}

/// Read and parse the keybag block. Both failures are `ENG-E-0801`: the
/// operator's remedy is the same and the distinction leaks nothing useful.
fn read_keybag(dev: &BlockDevice, addr: u64) -> Result<Keybag, CtlError> {
    let mut block = zero_block();
    dev.read_block_plain(addr, &mut block)
        .map_err(|e| lib("ENG-E-0801", "read keybag", e).ctx("keybag_block", JsonValue::u(addr)))?;
    Keybag::from_block(&block)
        .map_err(|e| lib("ENG-E-0801", "parse keybag", e).ctx("keybag_block", JsonValue::u(addr)))
}

/// Write the rewritten keybag back to its own block (`main.rs::run_rekey`).
fn write_keybag(dev: &BlockDevice, addr: u64, keybag: &Keybag) -> Result<(), CtlError> {
    let block = keybag.to_block();
    dev.write_block_plain(addr, &block)
        .map_err(|e| lib("ENG-E-0804", "write keybag", e).ctx("keybag_block", JsonValue::u(addr)))
}

/// `Keybag::rekey`, with a rejected old passphrase reported as `ENG-E-0803`
/// and every other failure as `ENG-E-0804`.
fn rekey_keybag(keybag: &Keybag, old: &Passphrase, new: &Passphrase) -> Result<Keybag, CtlError> {
    keybag
        .rekey(old.as_bytes(), new.as_bytes())
        .map_err(|e| match e {
            CryptoError::InvalidPassphrase => {
                CtlError::new("ENG-E-0803", "the old passphrase was rejected")
            }
            other => lib("ENG-E-0804", "rekey keybag", other),
        })
}

/// Read a mode >= 3 volume's keybag (mirror-resilient) and report the first
/// active slot's KDF parameters `(time, memory KiB, parallelism)` — never the
/// salt, the wrapped keys or the VEK receipt.
fn read_vkb_status(
    dev: &BlockDevice,
    record: &VolumeRecord,
) -> Result<(u64, u64, u64), CtlError> {
    let vkb = fuse_fs::read_volume_keybag(dev, record.keybag_block, record.vkb_mirror)
        .map_err(|e| {
            lib("ENG-E-0801", "parse keybag", e).ctx("keybag_block", JsonValue::u(record.keybag_block))
        })?;
    let slot = vkb
        .slots()
        .iter()
        .find(|s| s.state == SLOT_STATE_ACTIVE)
        .ok_or_else(|| {
            CtlError::new("ENG-E-0801", format!(
                "keybag of volume '{}' has no active slot", record.name))
        })?;
    Ok((slot.argon2_t as u64, slot.argon2_m as u64, slot.argon2_p as u64))
}

/// The v2 half of `key rekey`: read the volume keybag (mirror-resilient),
/// prove the old passphrase by opening a slot, bump the generation, and
/// refill that slot under the new passphrase — keeping the slot's kind,
/// label and creation time, since a re-filled slot is a new wrap of the same
/// credential, not a new credential. Returns the keybag to write; nothing is
/// written here, so a dry run validates the plan for free.
fn rekey_v2(
    dev: &BlockDevice,
    record: &VolumeRecord,
    old: &Passphrase,
    new: &Passphrase,
) -> Result<VolumeKeybag, CtlError> {
    let mut vkb = fuse_fs::read_volume_keybag(dev, record.keybag_block, record.vkb_mirror)
        .map_err(|e| {
            lib("ENG-E-0801", "parse keybag", e).ctx("keybag_block", JsonValue::u(record.keybag_block))
        })?;
    // The mount path's rule (fuse_fs.rs `unlock_v2`): a record whose
    // volume_uuid is known and disagrees with the keybag's means the locator
    // points at ANOTHER volume's keybag — rekeying it would re-wrap that
    // volume's VEK under this volume's new passphrase.
    if record.volume_uuid != [0; 16] && vkb.volume_uuid != record.volume_uuid {
        return Err(CtlError::new("ENG-E-0801", format!(
            "keybag at block {} belongs to a different volume",
            record.keybag_block))
            .ctx("keybag_block", JsonValue::u(record.keybag_block)));
    }
    let (slot_idx, vek) = vkb.unlock(old.as_bytes()).map_err(|e| match e {
        CryptoError::InvalidPassphrase => {
            CtlError::new("ENG-E-0803", "the old passphrase was rejected")
        }
        other => lib("ENG-E-0804", "rekey keybag", other),
    })?;
    vkb.set_generation(vkb.generation() + 1);
    let uuid = vkb.volume_uuid;
    let old_slot = &vkb.slots()[slot_idx];
    let kind = old_slot.kind;
    let created = old_slot.created;
    let label = old_slot.label;
    let label_len = label.iter().position(|&b| b == 0).unwrap_or(label.len());
    vkb.slots_mut()[slot_idx]
        .fill(&uuid, &vek, new.as_bytes(), kind, &label[..label_len], created)
        .map_err(|e| lib("ENG-E-0804", "rekey keybag", e))?;
    Ok(vkb)
}

/// Write a rekeyed v2 volume keybag to BOTH of its blocks and advance the
/// CKB watermark with it (FINDING 3): the entry's `vkb_generation` moves to
/// the new generation and the CKB itself is bumped, rewritten to its primary
/// and mirror, and the superblock's `ckb_generation`/`ckb_crc32c` follow.
/// Anything less leaves a stale copy the revoked passphrase still opens.
///
/// Crash semantics, stated honestly. The writes are TWO-PHASE, with a
/// `dev.sync()` barrier between them: VKB pair → sync → CKB pair → sync, and
/// only then does the caller commit. The CKB writes only ENTER the dirty
/// cache after both VKB copies are durable, and one flush walks its HashMap
/// in any order — without the phase barrier a crash could persist "CKB at
/// gen N+1, VKB still at gen N", and the watermark check in `unlock_v2`
/// would then refuse BOTH passphrases on a coherent pre-rekey image (nothing
/// was actually revoked, yet the volume would stay closed). The possible
/// crash states are now exactly:
///
/// (a) before the VKB barrier: any SUBSET of the VKB pair durable, the CKB
///     still at the old watermark. Highest-generation-wins in the readers
///     picks a coherent keybag out of whatever survived, and the watermark
///     never exceeds it — one of the two passphrases opens the volume.
/// (b) after the VKB barrier: both VKB copies are durable, so the OLD
///     passphrase surviving a later crash is impossible — but the NEW
///     passphrase can be in effect although rekey reported failure. That
///     direction is accepted: no credential is ever resurrected, and the
///     operator's remedy is to try the new passphrase or rekey again.
/// (c) after the CKB barrier but before the slot write: a durable CKB newer
///     than the checkpoint that names it — fsck's torn-rekey warning
///     applies, and any commit re-vouches it.
fn write_vkb_pair(
    image: &mut Image,
    record: &VolumeRecord,
    vkb: &VolumeKeybag,
) -> Result<(), CtlError> {
    // A corrupt record must not turn into a write to block 0 (the
    // superblock): both keybag blocks are overwritten unconditionally, so a
    // missing mirror locator refuses before anything is written.
    if record.vkb_mirror == 0 || record.vkb_mirror == crate::block::BLOCK_ADDR_INVALID {
        return Err(CtlError::new("ENG-E-0804", format!(
            "volume record has no valid keybag mirror (vkb_mirror = {}) — \
             refusing to rekey: both copies must move together",
            record.vkb_mirror))
            .ctx("volume", JsonValue::s(record.name.clone())));
    }

    let data = vkb.to_block();
    for addr in [record.keybag_block, record.vkb_mirror] {
        image.dev.write_block_plain(addr, &data)
            .map_err(|e| lib("ENG-E-0804", "write keybag", e)
                .ctx("keybag_block", JsonValue::u(addr)))?;
    }
    // Phase-1 barrier: both VKB copies durable BEFORE the CKB write enters
    // the cache, or a crash can strand a watermark above every durable VKB
    // generation and lock the volume out of both passphrases (see above).
    image.dev.sync()
        .map_err(|e| lib("ENG-E-0804", "sync keybags", e))?;

    let mut ckb = fuse_fs::read_container_keybag(&image.dev, &image.sb)
        .map_err(|e| lib("ENG-E-0804", "read container keybag", e))?;
    let mut entry = match ckb.find(&record.volume_uuid) {
        Some((_, e)) => e.clone(),
        None => {
            // The record is the other authoritative locator: rebuild the
            // entry from it rather than dropping the watermark on the floor.
            let mut e = crate::crypto::CkbEntry::empty();
            e.volume_uuid = record.volume_uuid;
            e.vkb_block = record.keybag_block;
            e.vkb_mirror = record.vkb_mirror;
            e
        }
    };
    entry.vkb_generation = vkb.generation();
    // The VEK did not change, so the receipt is the same value — set it
    // anyway: the entry rewrite costs nothing and keeps the receipt honest
    // by construction rather than by assumption.
    entry.vek_id = vkb.vek_id;
    ckb.upsert(entry);
    ckb.set_generation(ckb.generation() + 1);
    let ckb_data = ckb.to_block();
    for addr in [image.sb.ckb_block, image.sb.ckb_mirror] {
        image.dev.write_block_plain(addr, &ckb_data)
            .map_err(|e| lib("ENG-E-0804", "write container keybag", e)
                .ctx("ckb_block", JsonValue::u(addr)))?;
    }
    image.sb.ckb_generation = ckb.generation();
    image.sb.ckb_crc32c = crate::checksum::crc32c(&ckb_data);
    // Phase-2 barrier: the CKB pair durable before the commit that points at
    // it (the slot write). A crash here is case (c) above.
    image.dev.sync()
        .map_err(|e| lib("ENG-E-0804", "sync keybags", e))?;
    Ok(())
}

/// `"3 volumes"` / `"1 volume"` for the count line of §3.4.
fn count_line(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{} {}", count, noun)
    } else {
        format!("{} {}s", count, noun)
    }
}

/// `-` for an absent value, the decimal otherwise (§3.4).
fn dash_zero(value: u64) -> String {
    if value == 0 {
        "-".to_string()
    } else {
        format!("{}", value)
    }
}

#[cfg(test)]
#[path = "key_test.rs"]
mod tests;

// ── Key slots (§2.9, stage 6) ───────────────────────────────────────

/// Gate: slot operations exist only in the v2 hierarchy. v1 keybags hold one
/// wrapped VEK per block with no slot table — there is nothing to add to or
/// revoke from, and pretending otherwise would invent semantics the on-disk
/// format cannot keep.
fn require_v2(record: &VolumeRecord) -> Result<(), CtlError> {
    require_encrypted(record)?;
    if record.encryption_mode < 3 {
        return Err(CtlError::new("ENG-E-0806", format!(
            "volume '{}' uses the v1 key hierarchy (mode {}); run \
             `engram-fs migrate` first", record.name, record.encryption_mode))
            .ctx("volume", JsonValue::s(record.name.clone())));
    }
    Ok(())
}

/// Read the volume's v2 keybag with the same two checks every mutating path
/// performs: coherent copy out of the pair (highest generation wins), and the
/// record's UUID agreeing with the keybag's — a disagreement means the
/// locator points at ANOTHER volume's keybag, and any write through it would
/// operate on that volume's credentials.
fn open_vkb(dev: &BlockDevice, record: &VolumeRecord) -> Result<VolumeKeybag, CtlError> {
    let vkb = fuse_fs::read_volume_keybag(dev, record.keybag_block, record.vkb_mirror)
        .map_err(|e| {
            lib("ENG-E-0801", "parse keybag", e)
                .ctx("keybag_block", JsonValue::u(record.keybag_block))
        })?;
    if record.volume_uuid != [0; 16] && vkb.volume_uuid != record.volume_uuid {
        return Err(CtlError::new("ENG-E-0801", format!(
            "keybag at block {} belongs to a different volume",
            record.keybag_block))
            .ctx("keybag_block", JsonValue::u(record.keybag_block)));
    }
    Ok(vkb)
}

fn slot_kind_name(kind: u8) -> &'static str {
    match kind {
        crate::crypto::SLOT_KIND_PASSPHRASE => "passphrase",
        crate::crypto::SLOT_KIND_RECOVERY => "recovery",
        crate::crypto::SLOT_KIND_KEYFILE => "keyfile",
        _ => "unknown",
    }
}

fn slot_label(slot: &crate::crypto::KeySlot) -> String {
    let len = slot.label.iter().position(|&b| b == 0).unwrap_or(slot.label.len());
    String::from_utf8_lossy(&slot.label[..len]).into_owned()
}

/// `key slots` — the slot table, metadata only. No salt, no wrapped key, no
/// KDF output ever reaches a row.
fn slots(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    use super::table::rfc3339_from_ns;

    let path = inv.target(0)?;
    let image = image::open_ro(ctx, path)?;
    let name = volume_name(inv);
    let (record, _omap) = image.volume(name)?;
    require_v2(&record)?;
    let vkb = open_vkb(&image.dev, &record)?;

    let mut rows: Vec<JsonValue> = Vec::new();
    let mut table = Table::columns(
        Some(&format!("Key slots: {} (volume '{}')", path, record.name)),
        vec![
            Column::right("SLOT"),
            Column::left("STATE"),
            Column::left("KIND"),
            Column::left("LABEL"),
            Column::left("CREATED"),
        ],
    );

    let mut active = 0u64;
    for (i, slot) in vkb.slots().iter().enumerate() {
        let is_active = slot.state == SLOT_STATE_ACTIVE;
        if is_active { active += 1 }
        let (state, kind, label, created) = if is_active {
            (
                "active",
                slot_kind_name(slot.kind),
                slot_label(slot),
                rfc3339_from_ns(slot.created),
            )
        } else {
            ("empty", "-", String::new(), "-".to_string())
        };
        table.row(vec![
            i.to_string(), state.to_string(), kind.to_string(),
            label.clone(), created.clone(),
        ]);
        rows.push(JsonValue::obj(vec![
            ("slot", JsonValue::u(i as u64)),
            ("state", JsonValue::s(state)),
            ("kind", JsonValue::s(kind)),
            ("label", JsonValue::s(&label)),
            ("created", JsonValue::s(&created)),
        ]));
    }
    table.note(format!("{} of {} slots active; generation {}",
        active, crate::crypto::MAX_SLOTS as u64, vkb.generation()));

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(path)),
        ("volume", JsonValue::s(record.name.clone())),
        ("generation", JsonValue::u(vkb.generation())),
        ("active", JsonValue::u(active)),
        ("capacity", JsonValue::u(crate::crypto::MAX_SLOTS as u64)),
        ("slots", JsonValue::Array(rows)),
    ]);
    Ok(CmdOutput::new(data, table))
}

/// Validate and copy a `--label` into a fresh buffer. 48 bytes on disk; a
/// longer label is refused rather than silently truncated to a different
/// string than the operator asked for.
fn parse_label(inv: &Invocation) -> Result<Vec<u8>, CtlError> {
    match inv.flags.value("label") {
        None => Ok(Vec::new()),
        Some(l) => {
            if l.len() > 48 {
                return Err(CtlError::usage("ENG-E-0806", format!(
                    "label is {} bytes; the slot stores at most 48", l.len())));
            }
            Ok(l.as_bytes().to_vec())
        }
    }
}

/// The shared body of `slot-add` and `recovery`: prove an existing credential
/// unwraps the VEK, fill a FREE slot with the new credential, advance the
/// generation, write both keybag copies and the watermark, commit.
fn add_slot_with(
    ctx: &Ctx,
    inv: &Invocation,
    existing: &Passphrase,
    new_credential: &[u8],
    kind: u8,
    label: &[u8],
) -> Result<(VolumeRecord, usize, u64), CtlError> {
    let path = inv.target(0)?;
    let mut image = image::open_rw(ctx, path)?;
    let name = volume_name(inv);
    let (record, _omap) = image.volume(name)?;
    require_v2(&record)?;
    let mut vkb = open_vkb(&image.dev, &record)?;

    let (_idx, vek) = vkb.unlock(existing.as_bytes()).map_err(|e| match e {
        CryptoError::InvalidPassphrase => {
            CtlError::new("ENG-E-0803", "the existing passphrase was rejected")
        }
        other => lib("ENG-E-0804", "unlock keybag", other),
    })?;

    let free = vkb.slots().iter().position(|s| s.state != SLOT_STATE_ACTIVE)
        .ok_or_else(|| CtlError::new("ENG-E-0806", format!(
            "no free key slot: all {} are active; revoke one first",
            crate::crypto::MAX_SLOTS)))?;

    if ctx.dry_run {
        return Ok((record, free, vkb.generation() + 1));
    }

    let uuid = vkb.volume_uuid;
    let created = crate::inode::now_ns();
    vkb.slots_mut()[free]
        .fill(&uuid, &vek, new_credential, kind, label, created)
        .map_err(|e| lib("ENG-E-0804", "fill key slot", e))?;
    vkb.set_generation(vkb.generation() + 1);
    let generation = vkb.generation();

    write_vkb_pair(&mut image, &record, &vkb)?;
    commit_rekey(&mut image)?;
    Ok((record, free, generation))
}

/// `key slot-add` — a second passphrase for the same VEK. Sharing the VOLUME
/// is not sharing the CREDENTIAL: each slot wraps the VEK under its own KEK
/// under its own salt, so revoking one later says nothing about the others.
fn slot_add(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?.to_string();
    let existing = secret::resolve_required(ctx, &inv.flags, "old-", "Existing passphrase")?;
    let new = secret::resolve_required(ctx, &inv.flags, "", "New passphrase")?;
    let label = parse_label(inv)?;

    let (record, slot, generation) = add_slot_with(
        ctx, inv, &existing, new.as_bytes(),
        crate::crypto::SLOT_KIND_PASSPHRASE, &label)?;
    drop(existing);
    drop(new);

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&path)),
        ("volume", JsonValue::s(record.name.clone())),
        ("slot", JsonValue::u(slot as u64)),
        ("kind", JsonValue::s("passphrase")),
        ("generation", JsonValue::u(generation)),
        ("dry_run", JsonValue::b(ctx.dry_run)),
        ("added", JsonValue::b(!ctx.dry_run)),
        ("note", JsonValue::s(NOTE_SAME_VEK)),
    ]);
    let mut table = Table::kv(Some(&format!("Key slot add: {}", path)));
    table.pair("volume", record.name);
    table.pair("slot", slot.to_string());
    table.pair("added", if ctx.dry_run { "no (dry run)" } else { "yes" });
    table.note(NOTE_SAME_VEK);
    if !ctx.dry_run {
        ctx.info("ENG-I-0801", "data unchanged by slot add; same VEK");
    }
    Ok(CmdOutput::new(data, table))
}

/// `key recovery` — a generated credential nobody chose and nobody reuses.
/// 32 bytes from the OS RNG, printed exactly once; the KDF for recovery
/// slots is a single SHA-256 because the entropy is already in the key, not
/// in a human's memory.
fn recovery(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    use rand::RngCore;

    let path = inv.target(0)?.to_string();
    let existing = secret::resolve_required(ctx, &inv.flags, "", "Existing passphrase")?;
    let label_flag = parse_label(inv)?;
    let label: &[u8] = if label_flag.is_empty() { b"recovery" } else { &label_flag };

    // The key is generated AFTER the dry-run gate inside add_slot_with never
    // runs for real: a dry run must not print a key that was never written —
    // an operator would file it and trust it.
    let mut raw = [0u8; 32];
    if !ctx.dry_run {
        rand::rngs::OsRng.fill_bytes(&mut raw);
    }
    // 8 groups of 8 uppercase hex, dash-separated. The printed string IS the
    // credential, verbatim, dashes included — no normalization anywhere, so
    // what unlocks the volume is exactly what was written down.
    let recovery_key = raw.chunks(4)
        .map(|c| c.iter().map(|b| format!("{:02X}", b)).collect::<String>())
        .collect::<Vec<_>>()
        .join("-");

    let (record, slot, generation) = add_slot_with(
        ctx, inv, &existing, recovery_key.as_bytes(),
        crate::crypto::SLOT_KIND_RECOVERY, label)?;
    drop(existing);

    let mut pairs = vec![
        ("image".to_string(), JsonValue::s(&path)),
        ("volume".to_string(), JsonValue::s(record.name.clone())),
        ("slot".to_string(), JsonValue::u(slot as u64)),
        ("kind".to_string(), JsonValue::s("recovery")),
        ("generation".to_string(), JsonValue::u(generation)),
        ("dry_run".to_string(), JsonValue::b(ctx.dry_run)),
        ("added".to_string(), JsonValue::b(!ctx.dry_run)),
    ];
    let mut table = Table::kv(Some(&format!("Recovery key: {}", path)));
    table.pair("volume", record.name);
    table.pair("slot", slot.to_string());
    if ctx.dry_run {
        table.pair("added", "no (dry run)");
        table.note("dry run: no key was generated and nothing was written");
    } else {
        pairs.push(("recovery_key".to_string(), JsonValue::s(&recovery_key)));
        table.pair("recovery_key", recovery_key.clone());
        ctx.warn("ENG-W-0803",
            "recovery key shown once; it is not stored anywhere",
            Some("write it down now — losing it and every passphrase seals \
                  the volume".to_string()));
    }
    // Best-effort scrub of the raw key bytes; the formatted string went to
    // the operator, which is the whole point.
    for b in raw.iter_mut() { *b = 0 }
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

/// `key slot-remove` — revocation. The proof requirement is deliberate: the
/// caller must present a credential that STILL unwraps the VEK, or an
/// attacker with image access could quietly thin the slot table down to the
/// one credential they control... which they can already do with dd — the
/// real reason is the operator-facing one: you cannot revoke your way into a
/// volume nobody can open without noticing, because removing the LAST active
/// slot is refused outright, and removing the slot your own credential opened
/// is called out by name.
fn slot_remove(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?.to_string();
    let slot_str = inv.flags.value_required("slot")?;
    let slot_idx: usize = slot_str.parse().map_err(|_| {
        CtlError::usage("ENG-E-0806", format!("'--slot {}' is not a slot index", slot_str))
    })?;
    if slot_idx >= crate::crypto::MAX_SLOTS {
        return Err(CtlError::usage("ENG-E-0806", format!(
            "slot {} does not exist: indices run 0..{}",
            slot_idx, crate::crypto::MAX_SLOTS - 1)));
    }

    let cred = secret::resolve_required(ctx, &inv.flags, "", "Passphrase")?;

    let mut image = image::open_rw(ctx, &path)?;
    let name = volume_name(inv);
    let (record, _omap) = image.volume(name)?;
    require_v2(&record)?;
    let mut vkb = open_vkb(&image.dev, &record)?;

    let (opened_idx, _vek) = vkb.unlock(cred.as_bytes()).map_err(|e| match e {
        CryptoError::InvalidPassphrase => {
            CtlError::new("ENG-E-0803", "the passphrase was rejected")
        }
        other => lib("ENG-E-0804", "unlock keybag", other),
    })?;
    drop(cred);

    if vkb.slots()[slot_idx].state != SLOT_STATE_ACTIVE {
        return Err(CtlError::new("ENG-E-0806", format!(
            "slot {} is already empty", slot_idx)));
    }
    let active = vkb.slots().iter().filter(|s| s.state == SLOT_STATE_ACTIVE).count();
    if active == 1 {
        return Err(CtlError::new("ENG-E-0806", format!(
            "slot {} is the last active slot: removing it seals the volume \
             forever. Add another credential first", slot_idx)));
    }
    let removes_own = slot_idx == opened_idx;

    let kind = slot_kind_name(vkb.slots()[slot_idx].kind).to_string();
    let label = slot_label(&vkb.slots()[slot_idx]);

    if !ctx.dry_run {
        vkb.slots_mut()[slot_idx] = crate::crypto::KeySlot::empty();
        vkb.set_generation(vkb.generation() + 1);
        // The watermark move is the revocation: without it, a keybag copy
        // from before this write still opens the volume with the removed
        // credential, and nothing on disk says it should not.
        write_vkb_pair(&mut image, &record, &vkb)?;
        commit_rekey(&mut image)?;
        if removes_own {
            ctx.warn("ENG-W-0803",
                format!("slot {} was the slot your credential opened — that \
                         credential no longer opens '{}'", slot_idx, record.name),
                Some("keep the remaining credential safe".to_string()));
        }
    }

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&path)),
        ("volume", JsonValue::s(record.name.clone())),
        ("slot", JsonValue::u(slot_idx as u64)),
        ("kind", JsonValue::s(&kind)),
        ("label", JsonValue::s(&label)),
        ("removed_own_slot", JsonValue::b(removes_own)),
        ("remaining_active", JsonValue::u((active - 1) as u64)),
        ("dry_run", JsonValue::b(ctx.dry_run)),
        ("removed", JsonValue::b(!ctx.dry_run)),
    ]);
    let mut table = Table::kv(Some(&format!("Key slot remove: {}", path)));
    table.pair("volume", record.name);
    table.pair("slot", slot_idx.to_string());
    table.pair("kind", kind);
    table.pair("removed", if ctx.dry_run { "no (dry run)" } else { "yes" });
    table.pair("remaining_active", (active - 1).to_string());
    Ok(CmdOutput::new(data, table))
}

/// `key export-header` — the keybag pair, re-serialized from the COHERENT
/// parse rather than copied raw: an export taken while one copy is torn
/// still backs up a keybag that imports cleanly.
fn export_header(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?;
    let out_path = inv.flags.value_required("output")?;
    let image = image::open_ro(ctx, path)?;
    let name = volume_name(inv);
    let (record, _omap) = image.volume(name)?;
    require_v2(&record)?;
    let vkb = open_vkb(&image.dev, &record)?;

    if std::path::Path::new(out_path).exists() && !inv.flags.present("force") {
        return Err(CtlError::new("ENG-E-0807", format!(
            "'{}' already exists; pass --force to replace it", out_path)));
    }
    let block = vkb.to_block();
    std::fs::write(out_path, &block[..]).map_err(|e| {
        CtlError::new("ENG-E-0807", format!("write '{}': {}", out_path, e))
    })?;

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(path)),
        ("volume", JsonValue::s(record.name.clone())),
        ("output", JsonValue::s(out_path)),
        ("generation", JsonValue::u(vkb.generation())),
        ("bytes", JsonValue::u(block.len() as u64)),
    ]);
    let mut table = Table::kv(Some(&format!("Keybag export: {}", path)));
    table.pair("volume", record.name);
    table.pair("output", out_path.to_string());
    table.pair("generation", vkb.generation().to_string());
    table.note("the backup contains wrapped keys only; it opens nothing \
                without a credential, but guard it like the image itself");
    Ok(CmdOutput::new(data, table))
}

/// `key import-header` — restore the pair from a backup, with the three
/// refusals that keep this from being a bypass: wrong volume (UUID), wrong
/// key (vek_id receipt vs the container keybag), and rollback (generation
/// below the watermark — that one yields to `--force`, because when both
/// on-disk copies are gone an old backup is the only door left, and a
/// warned-about door beats a sealed volume).
fn import_header(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let path = inv.target(0)?.to_string();
    let in_path = inv.flags.value_required("input")?.to_string();
    let mut image = image::open_rw(ctx, &path)?;
    let name = volume_name(inv);
    let (record, _omap) = image.volume(name)?;
    require_v2(&record)?;

    let bytes = std::fs::read(&in_path).map_err(|e| {
        CtlError::new("ENG-E-0807", format!("read '{}': {}", in_path, e))
    })?;
    if bytes.len() != crate::block::BLOCK_SIZE {
        return Err(CtlError::new("ENG-E-0807", format!(
            "'{}' is {} bytes; a keybag backup is exactly one {}-byte block",
            in_path, bytes.len(), crate::block::BLOCK_SIZE)));
    }
    let mut block = zero_block();
    block.copy_from_slice(&bytes);
    let vkb = VolumeKeybag::from_block(&block).map_err(|e| {
        lib("ENG-E-0807", "parse keybag backup", e)
    })?;

    if record.volume_uuid != [0; 16] && vkb.volume_uuid != record.volume_uuid {
        return Err(CtlError::new("ENG-E-0807", format!(
            "the backup belongs to a different volume (UUID mismatch with '{}')",
            record.name)));
    }

    // The receipt check. An imported keybag whose slots wrap a DIFFERENT VEK
    // would parse, verify, and turn every read of the volume into AES noise
    // the moment it is trusted — the receipt refuses it without unwrapping
    // anything.
    let watermark = fuse_fs::read_container_keybag(&image.dev, &image.sb).ok()
        .and_then(|ckb| ckb.find(&vkb.volume_uuid).map(|(_, e)| e.clone()));
    match &watermark {
        Some(entry) => {
            if entry.vek_id != vkb.vek_id {
                return Err(CtlError::new("ENG-E-0807", format!(
                    "the backup wraps a different volume key than the container \
                     records for '{}' — importing it would make every block of \
                     the volume unreadable", record.name)));
            }
            if vkb.generation() < entry.vkb_generation && !inv.flags.present("force") {
                return Err(CtlError::new("ENG-E-0807", format!(
                    "the backup is generation {} but the container watermark is \
                     {}: credentials were changed or revoked after it was taken. \
                     Pass --force only if the on-disk keybag pair is lost",
                    vkb.generation(), entry.vkb_generation)));
            }
        }
        None => {
            ctx.warn("ENG-W-0804",
                "no container keybag entry for this volume: the backup's key \
                 and generation cannot be cross-checked",
                None);
        }
    }

    if ctx.dry_run {
        let data = JsonValue::obj(vec![
            ("image", JsonValue::s(&path)),
            ("volume", JsonValue::s(record.name.clone())),
            ("input", JsonValue::s(&in_path)),
            ("generation", JsonValue::u(vkb.generation())),
            ("dry_run", JsonValue::b(true)),
            ("imported", JsonValue::b(false)),
        ]);
        let mut table = Table::kv(Some(&format!("Keybag import: {}", path)));
        table.pair("volume", record.name);
        table.pair("imported", "no (dry run)");
        return Ok(CmdOutput::new(data, table));
    }

    let rolled_back = watermark.as_ref()
        .map(|e| vkb.generation() < e.vkb_generation)
        .unwrap_or(false);
    // write_vkb_pair moves the watermark to the imported generation — for a
    // --force restore that LOWERS it, which is the point: the restored
    // credentials must actually open the volume afterwards.
    write_vkb_pair(&mut image, &record, &vkb)?;
    commit_rekey(&mut image)?;
    if rolled_back {
        ctx.warn("ENG-W-0804",
            "keybag older than the container watermark was imported",
            Some("credentials revoked after the backup open the volume again; \
                  rekey now".to_string()));
    }

    let data = JsonValue::obj(vec![
        ("image", JsonValue::s(&path)),
        ("volume", JsonValue::s(record.name.clone())),
        ("input", JsonValue::s(&in_path)),
        ("generation", JsonValue::u(vkb.generation())),
        ("rolled_back_watermark", JsonValue::b(rolled_back)),
        ("dry_run", JsonValue::b(false)),
        ("imported", JsonValue::b(true)),
    ]);
    let mut table = Table::kv(Some(&format!("Keybag import: {}", path)));
    table.pair("volume", record.name);
    table.pair("generation", vkb.generation().to_string());
    table.pair("imported", "yes");
    Ok(CmdOutput::new(data, table))
}
