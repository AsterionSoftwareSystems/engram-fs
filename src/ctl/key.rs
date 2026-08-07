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
//!     no data block is rewritten (`ENG-I-0801`).

use crate::block::{zero_block, BlockDevice};
use crate::crypto::{CryptoError, Keybag};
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
        let keybag = if record.encrypted && record.keybag_block != 0 {
            read_keybag(&image.dev, record.keybag_block).ok()
        } else {
            None
        };
        if record.encrypted && keybag.is_none() {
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
        let (version, time, memory, parallel) = match &keybag {
            Some(kb) => (
                kb.version as u64,
                kb.argon2_time as u64,
                kb.argon2_mem as u64,
                kb.argon2_par as u64,
            ),
            None => (0, 0, 0, 0),
        };

        rows.push(JsonValue::obj(vec![
            ("volume_id", JsonValue::u(record.volume_id)),
            ("name", JsonValue::s(record.name.clone())),
            ("encrypted", JsonValue::b(record.encrypted)),
            ("encryption_mode", JsonValue::s(mode)),
            ("keybag_block", JsonValue::u(record.keybag_block)),
            ("keybag_readable", JsonValue::b(keybag.is_some())),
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

    let keybag = read_keybag(&image.dev, keybag_block)?;
    let old = secret::resolve_required(ctx, &inv.flags, "old-", "Old passphrase")?;
    let new = secret::resolve_required(ctx, &inv.flags, "", "New passphrase")?;
    // Computing the new keybag validates the old passphrase, which is why a
    // dry run does it too — the plan is verified, nothing is written.
    let rekeyed = rekey_keybag(&keybag, &old, &new)?;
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

    write_keybag(&image.dev, keybag_block, &rekeyed)?;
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

/// The `encryption_mode` enumeration of §3.2.
fn encryption_mode(record: &VolumeRecord) -> &'static str {
    match (record.encrypted, record.encryption_mode) {
        (false, _) => "none",
        (true, 2) => "per-file",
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
