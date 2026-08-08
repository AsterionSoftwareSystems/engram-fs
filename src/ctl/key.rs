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
