//! Object `replication` — send and receive snapshot streams.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §2.8 (command registry), §4.6 (library API),
//! §5.9 (uniform object-module contract), §7.6 (binary payload mode),
//! §8 `ENG-*-07xx` (diagnostic codes).
//!
//! Contracts honoured here:
//!   * **The footer is verified before success is reported.** `receive` buffers
//!     the whole stream and checks the trailing SHA-256 footer *before* a
//!     single block is mutated; `sendrecv::receive_*` checks it a second time
//!     as it consumes the records. A stream that fails either check never
//!     reaches a commit, so the destination stays at its previous checkpoint.
//!   * `send` without `--output` writes the raw stream to stdout and reports
//!     `data.output == "stdout"`, which moves the envelope to stderr (§7.6).
//!     That is the one place an object module writes to stdout itself (§5.9).
//!   * `inspect` never opens an image and never mutates anything; it streams
//!     the input through a rolling window so a multi-gigabyte stream costs a
//!     64 KiB buffer, not a copy.

use std::io::{Read, Write};

use sha2::{Digest, Sha256};

use crate::inode::ROOT_INODE;
use crate::sendrecv::{
    receive_full, receive_incremental, send_full, send_incremental, SendRecvError, StreamHeader,
    StreamType,
};
use crate::snapshot::{snapshot_diff, snapshot_open, SnapshotCatalog, SnapshotRecord};
use crate::volume::{Volume, VolumeRecord};

use super::args::{Ctx, Invocation};
use super::diag::CtlError;
use super::image::{self, Image};
use super::json::JsonValue;
use super::secret;
use super::snapshot::persist_volume;
use super::table::{rfc3339_from_ns, Table};
use super::CmdOutput;

/// Size of the trailing FOOTER record: 1 type byte + 4 length bytes + the
/// 32-byte SHA-256 of everything before it (`sendrecv::send_full`).
const FOOTER_LEN: usize = 37;
/// `sendrecv::RecordType::Footer`.
const FOOTER_TYPE: u8 = 0xFF;
/// SHA-256 digest length, the FOOTER record's payload length.
const DIGEST_LEN: usize = 32;
/// Read granularity for the streaming footer check.
const READ_CHUNK: usize = 64 * 1024;

/// Execute one action of this object (§5.9).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    match inv.action.as_str() {
        "inspect" => inspect(ctx, inv),
        "receive" => receive(ctx, inv),
        "send" => send(ctx, inv),
        other => Err(
            CtlError::usage(
                "ENG-E-0003",
                format!("unknown action 'replication {}'", other),
            )
            .ctx("object", JsonValue::s("replication"))
            .ctx("action", JsonValue::s(other)),
        ),
    }
}

// ── replication inspect ────────────────────────────────────────────

/// `replication inspect [--input PATH]` — header plus integrity of a stream,
/// without touching an image.
fn inspect(_ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let source = inv.flags.value("input");
    let (header, stats) = match source {
        Some(path) => {
            let file = std::fs::File::open(path).map_err(|e| {
                CtlError::new("ENG-E-0700", format!("open stream '{}': {}", path, e))
                    .ctx("input", JsonValue::s(path))
            })?;
            let mut reader = std::io::BufReader::new(file);
            let header = read_header(&mut reader)?;
            // Re-open for the integrity pass: the header read consumed bytes
            // the footer covers, and the footer is over the whole stream.
            let file = std::fs::File::open(path).map_err(|e| {
                CtlError::new("ENG-E-0700", format!("open stream '{}': {}", path, e))
                    .ctx("input", JsonValue::s(path))
            })?;
            let stats = scan_stream(std::io::BufReader::new(file))?;
            (header, stats)
        }
        None => {
            let mut buf = Vec::new();
            std::io::stdin()
                .lock()
                .read_to_end(&mut buf)
                .map_err(|e| CtlError::new("ENG-E-0700", format!("read stdin: {}", e)))?;
            let header = read_header(&mut buf.as_slice())?;
            let stats = scan_stream(buf.as_slice())?;
            (header, stats)
        }
    };

    let input_label = source.unwrap_or("stdin").to_string();
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    push(&mut pairs, "input", JsonValue::s(input_label.clone()));
    header_pairs(&mut pairs, &header);
    JsonValue::push_bytes(&mut pairs, "stream_size", stats.bytes);
    push(
        &mut pairs,
        "checksum_verified",
        JsonValue::b(stats.footer_ok),
    );

    let mut table = Table::kv(Some(&format!("Stream: {}", input_label)));
    table.pair("stream_type", stream_type_str(header.stream_type));
    table.pair("volume_id", format!("{}", header.volume_id));
    table.pair("snapshot", header.snap_name.clone());
    table.pair("parent", parent_cell(&header.parent_name));
    table.pair("created_at", rfc3339_from_ns(header.timestamp));
    table.pair_bytes("stream_size", stats.bytes);
    table.pair("checksum_verified", yes_no(stats.footer_ok));

    if !stats.footer_ok {
        return Err(checksum_error(&input_label));
    }
    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── replication send ───────────────────────────────────────────────

/// `replication send <IMAGE> <SNAPSHOT> [--base SNAPSHOT] [--output PATH]` —
/// serialise a frozen snapshot into a portable stream.
fn send(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let snap_name = inv.target(1)?.to_string();
    let base_name = inv.flags.value("base").map(|s| s.to_string());
    let output = inv.flags.value("output").map(|s| s.to_string());
    let volume_name = volume_of(inv);

    let image = image::open_ro(ctx, image_path)?;
    let (record, _) = image.volume(volume_name)?;
    unlock_if_encrypted(ctx, inv, &image, &record)?;

    let catalog = require_catalog(&image)?;
    let snap_record = lookup(&image, &catalog, &snap_name, "ENG-E-0300")?;
    let base_record = match &base_name {
        Some(name) => Some(lookup(&image, &catalog, name, "ENG-E-0705")?),
        None => None,
    };
    let (snap_omap, snap_vol) = snapshot_open(&snap_record, image.sb.sampling_factor);

    let mut sink = Sink::open(output.as_deref())?;
    let (bytes, change_count) = match (&base_name, &base_record) {
        (Some(base_name), Some(base_record)) => {
            let diff = snapshot_diff(&image.dev, base_record, &snap_record).map_err(|e| {
                CtlError::new(
                    "ENG-E-0703",
                    format!("diff '{}' against '{}': {}", base_name, snap_name, e),
                )
            })?;
            let bytes = send_incremental(
                &image.dev,
                &image.alloc,
                &snap_vol,
                &snap_omap,
                base_name,
                &snap_name,
                record.volume_id,
                &diff,
                &mut sink,
            )
            .map_err(|e| send_error(&snap_name, e))?;
            (bytes, Some(diff.len() as u64))
        }
        _ => {
            let bytes = send_full(
                &image.dev,
                &image.alloc,
                &snap_vol,
                &snap_omap,
                &snap_name,
                record.volume_id,
                &mut sink,
            )
            .map_err(|e| send_error(&snap_name, e))?;
            (bytes, None)
        }
    };
    sink.finish()?;

    let to_stdout = output.is_none();
    if to_stdout {
        ctx.info("ENG-I-0701", "stream written to stdout");
    }

    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    push(&mut pairs, "image", JsonValue::s(image.path.clone()));
    push(
        &mut pairs,
        "consistency",
        JsonValue::s(image.consistency()),
    );
    push(&mut pairs, "volume", JsonValue::s(record.name.clone()));
    push(&mut pairs, "volume_id", JsonValue::u(record.volume_id));
    push(&mut pairs, "snapshot", JsonValue::s(snap_name.clone()));
    push(
        &mut pairs,
        "base",
        JsonValue::s(base_name.clone().unwrap_or_default()),
    );
    push(
        &mut pairs,
        "stream_type",
        JsonValue::s(if base_name.is_some() {
            "incremental"
        } else {
            "full"
        }),
    );
    // `output` is the §7.6 switch: the value "stdout" moves the envelope to
    // stderr so it never corrupts the binary payload.
    push(
        &mut pairs,
        "output",
        JsonValue::s(output.clone().unwrap_or_else(|| "stdout".to_string())),
    );
    JsonValue::push_bytes(&mut pairs, "stream_size", bytes);
    if let Some(count) = change_count {
        push(&mut pairs, "change_count", JsonValue::u(count));
    }

    let mut table = Table::kv(Some(&format!("Stream sent: {}", snap_name)));
    table.pair("volume", record.name.clone());
    table.pair("volume_id", format!("{}", record.volume_id));
    table.pair(
        "stream_type",
        if base_name.is_some() {
            "incremental"
        } else {
            "full"
        },
    );
    table.pair("base", parent_cell(&base_name.unwrap_or_default()));
    table.pair(
        "output",
        output.unwrap_or_else(|| "stdout".to_string()),
    );
    if let Some(count) = change_count {
        table.pair("change_count", format!("{}", count));
    }
    table.pair_bytes("stream_size", bytes);

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── replication receive ────────────────────────────────────────────

/// `replication receive <IMAGE> --yes [--input PATH]` — apply a stream to a
/// volume. The footer is verified twice: once over the buffered bytes before
/// anything is written, and once by the library as it consumes the records.
fn receive(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError> {
    let image_path = inv.target(0)?;
    let source = inv.flags.value("input").map(|s| s.to_string());
    let volume_name = volume_of(inv).to_string();
    require_yes(ctx, "replication receive")?;

    // Buffer first: the stream may be a pipe, and the plan below needs both
    // the header and the whole-stream checksum before any mutation.
    let buf = read_input(source.as_deref())?;
    let header = read_header(&mut buf.as_slice())?;
    let stats = scan_stream(buf.as_slice())?;
    let input_label = source.clone().unwrap_or_else(|| "stdin".to_string());
    if !stats.footer_ok {
        return Err(checksum_error(&input_label));
    }

    if ctx.dry_run {
        let image = image::open_ro(ctx, image_path)?;
        let (record, _) = image.volume(&volume_name)?;
        let mut planned: Vec<(String, JsonValue)> = Vec::new();
        push(&mut planned, "volume", JsonValue::s(record.name.clone()));
        push(&mut planned, "volume_id", JsonValue::u(record.volume_id));
        header_pairs(&mut planned, &header);
        JsonValue::push_bytes(&mut planned, "stream_size", stats.bytes);
        let mut pairs: Vec<(String, JsonValue)> = Vec::new();
        push(&mut pairs, "image", JsonValue::s(image.path.clone()));
        push(&mut pairs, "consistency", JsonValue::s(image.consistency()));
        push(&mut pairs, "input", JsonValue::s(input_label.clone()));
        push(&mut pairs, "dry_run", JsonValue::b(true));
        push(&mut pairs, "checksum_verified", JsonValue::b(true));
        push(&mut pairs, "planned", JsonValue::Object(planned));
        let mut table = Table::kv(Some(&format!("Stream receive (planned): {}", input_label)));
        table.pair("volume", record.name.clone());
        table.pair("stream_type", stream_type_str(header.stream_type));
        table.pair("snapshot", header.snap_name.clone());
        table.pair("parent", parent_cell(&header.parent_name));
        table.pair_bytes("stream_size", stats.bytes);
        table.pair("checksum_verified", yes_no(true));
        return Ok(CmdOutput::new(JsonValue::Object(pairs), table));
    }

    let mut image = image::open_rw(ctx, image_path)?;
    let (record, mut volume_omap) = image.volume(&volume_name)?;
    let vek = unlock_if_encrypted(ctx, inv, &image, &record)?;
    let volume_label = record.name.clone();
    let volume_id = record.volume_id;
    let mut volume = Volume::open_versioned(record, image.sb.sampling_factor);
    if let Some(vek) = vek {
        volume.set_per_file_vek(vek);
    }

    if header.stream_type == StreamType::Full && !volume_is_empty(&image, &volume, &volume_omap) {
        ctx.warn(
            "ENG-W-0701",
            format!("volume '{}' is not empty", volume_label),
            None,
        );
    }

    // An incremental stream may only delete what its own base snapshot held.
    // Resolve that base here; a stream naming a base this image does not have
    // gets no delete authority at all (ENG-W-0706).
    let base_view = if header.stream_type == StreamType::Incremental {
        let found = image
            .snapshot_catalog()
            .and_then(|cat| cat.lookup(&image.dev, &image.container_omap, &header.parent_name).ok())
            .map(|rec| snapshot_open(&rec, image.sb.sampling_factor));
        if found.is_none() {
            ctx.warn(
                "ENG-W-0706",
                format!(
                    "base snapshot '{}' is not in this image — delete records \
                     in the stream will be refused",
                    header.parent_name
                ),
                None,
            );
        }
        found
    } else {
        None
    };

    let report = {
        let Image {
            ref dev,
            ref mut alloc,
            ..
        } = image;
        let cursor = std::io::Cursor::new(&buf);
        let result = match header.stream_type {
            StreamType::Full => receive_full(dev, alloc, &mut volume, &mut volume_omap, cursor),
            StreamType::Incremental => receive_incremental(
                dev, alloc, &mut volume, &mut volume_omap, cursor,
                base_view.as_ref().map(|(o, v)| (v, o)),
            ),
        };
        // No commit happens on this path, so the image stays at its previous
        // checkpoint when the stream turns out to be bad (§7.3).
        result.map_err(|e| receive_error(&input_label, e))?
    };

    persist_volume(&mut image, &mut volume, &mut volume_omap)?;

    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    push(&mut pairs, "image", JsonValue::s(image.path.clone()));
    push(&mut pairs, "consistency", JsonValue::s(image.consistency()));
    push(&mut pairs, "input", JsonValue::s(input_label));
    push(&mut pairs, "dry_run", JsonValue::b(false));
    push(&mut pairs, "volume", JsonValue::s(volume_label.clone()));
    push(&mut pairs, "volume_id", JsonValue::u(volume_id));
    header_pairs(&mut pairs, &header);
    JsonValue::push_bytes(&mut pairs, "stream_size", stats.bytes);
    push(&mut pairs, "checksum_verified", JsonValue::b(true));
    push(
        &mut pairs,
        "inodes_created",
        JsonValue::u(report.inodes_created),
    );
    push(
        &mut pairs,
        "inodes_deleted",
        JsonValue::u(report.inodes_deleted),
    );
    push(
        &mut pairs,
        "inodes_modified",
        JsonValue::u(report.inodes_modified),
    );
    push(
        &mut pairs,
        "deletes_refused",
        JsonValue::u(report.deletes_refused),
    );
    JsonValue::push_bytes(&mut pairs, "written", report.bytes_written);

    let mut table = Table::kv(Some(&format!("Stream received: {}", header.snap_name)));
    table.pair("volume", volume_label);
    table.pair("stream_type", stream_type_str(header.stream_type));
    table.pair("parent", parent_cell(&header.parent_name));
    table.pair("checksum_verified", yes_no(true));
    table.pair("inodes_created", format!("{}", report.inodes_created));
    table.pair("inodes_deleted", format!("{}", report.inodes_deleted));
    table.pair("inodes_modified", format!("{}", report.inodes_modified));
    table.pair("deletes_refused", format!("{}", report.deletes_refused));
    table.pair_bytes("written", report.bytes_written);

    Ok(CmdOutput::new(JsonValue::Object(pairs), table))
}

// ── Stream plumbing ────────────────────────────────────────────────

/// What a whole-stream scan learned.
struct StreamStats {
    /// Total bytes in the stream, footer included.
    bytes: u64,
    /// True when the trailing FOOTER record matches the SHA-256 of everything
    /// before it.
    footer_ok: bool,
}

/// Stream the input through a rolling `FOOTER_LEN` window, hashing every byte
/// that leaves it, and compare the trailing footer against that hash.
///
/// This is the same invariant `sendrecv::ChecksumWriter` establishes on send:
/// the footer holds the SHA-256 of all bytes *before* the footer record.
fn scan_stream<R: Read>(mut reader: R) -> Result<StreamStats, CtlError> {
    let mut hasher = Sha256::new();
    let mut carry: Vec<u8> = Vec::with_capacity(FOOTER_LEN * 2);
    let mut chunk = vec![0u8; READ_CHUNK];
    let mut total: u64 = 0;
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(CtlError::new(
                    "ENG-E-0700",
                    format!("read stream: {}", e),
                ))
            }
        };
        total = total.saturating_add(read as u64);
        carry.extend_from_slice(chunk.get(..read).unwrap_or(&[]));
        if carry.len() > FOOTER_LEN {
            let keep = carry.len() - FOOTER_LEN;
            hasher.update(carry.get(..keep).unwrap_or(&[]));
            carry.drain(..keep);
        }
    }
    if carry.len() < FOOTER_LEN {
        return Err(CtlError::new(
            "ENG-E-0700",
            format!("stream is {} bytes: too short to hold a footer", total),
        ));
    }
    let type_ok = carry.first().copied() == Some(FOOTER_TYPE);
    let len_ok = carry
        .get(1..5)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map(|b| u32::from_le_bytes(b) as usize)
        == Some(DIGEST_LEN);
    let declared = carry.get(5..FOOTER_LEN).unwrap_or(&[]);
    let computed: [u8; DIGEST_LEN] = hasher.finalize().into();
    Ok(StreamStats {
        bytes: total,
        footer_ok: type_ok && len_ok && declared == computed,
    })
}

/// Parse the stream header, mapping a version mismatch to its own code.
fn read_header<R: Read>(reader: &mut R) -> Result<StreamHeader, CtlError> {
    StreamHeader::from_reader(reader).map_err(|e| {
        let message = format!("{}", e);
        let code = if message.contains("unsupported stream version") {
            "ENG-E-0701"
        } else {
            "ENG-E-0700"
        };
        CtlError::new(code, format!("parse stream header: {}", message))
    })
}

/// Read the whole stream into memory: the receive path needs it twice, once
/// for the pre-flight footer check and once for the records themselves.
fn read_input(source: Option<&str>) -> Result<Vec<u8>, CtlError> {
    let mut buf = Vec::new();
    match source {
        Some(path) => {
            let file = std::fs::File::open(path).map_err(|e| {
                CtlError::new("ENG-E-0704", format!("open stream '{}': {}", path, e))
                    .ctx("input", JsonValue::s(path))
            })?;
            std::io::BufReader::new(file)
                .read_to_end(&mut buf)
                .map_err(|e| {
                    CtlError::new("ENG-E-0704", format!("read stream '{}': {}", path, e))
                        .ctx("input", JsonValue::s(path))
                })?;
        }
        None => {
            std::io::stdin()
                .lock()
                .read_to_end(&mut buf)
                .map_err(|e| CtlError::new("ENG-E-0704", format!("read stdin: {}", e)))?;
        }
    }
    Ok(buf)
}

/// Where `replication send` puts its bytes: a file, or stdout (§7.6).
enum Sink {
    File(std::io::BufWriter<std::fs::File>, String),
    Stdout(std::io::Stdout),
}

impl Sink {
    /// Create the output file, or take stdout when no `--output` was given.
    fn open(path: Option<&str>) -> Result<Sink, CtlError> {
        match path {
            Some(path) => {
                let file = std::fs::File::create(path).map_err(|e| {
                    CtlError::new("ENG-E-0703", format!("create '{}': {}", path, e))
                        .ctx("output", JsonValue::s(path))
                })?;
                Ok(Sink::File(
                    std::io::BufWriter::new(file),
                    path.to_string(),
                ))
            }
            None => Ok(Sink::Stdout(std::io::stdout())),
        }
    }

    /// Flush every buffered byte, and fsync a file sink so the stream is
    /// durable before the envelope claims success.
    fn finish(self) -> Result<(), CtlError> {
        match self {
            Sink::File(writer, path) => {
                let file = writer.into_inner().map_err(|e| {
                    CtlError::new("ENG-E-0703", format!("flush '{}': {}", path, e))
                })?;
                file.sync_all().map_err(|e| {
                    CtlError::new("ENG-E-0703", format!("sync '{}': {}", path, e))
                })
            }
            Sink::Stdout(mut stdout) => stdout
                .flush()
                .map_err(|e| CtlError::new("ENG-E-0703", format!("flush stdout: {}", e))),
        }
    }
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Sink::File(writer, _) => writer.write(buf),
            Sink::Stdout(stdout) => stdout.lock().write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Sink::File(writer, _) => writer.flush(),
            Sink::Stdout(stdout) => stdout.lock().flush(),
        }
    }
}

// ── Shared helpers ─────────────────────────────────────────────────

/// Append one key to an ordered object under construction.
fn push(pairs: &mut Vec<(String, JsonValue)>, key: &str, value: JsonValue) {
    pairs.push((key.to_string(), value));
}

/// The five header fields, in a fixed order, for `data`.
fn header_pairs(pairs: &mut Vec<(String, JsonValue)>, header: &StreamHeader) {
    push(
        pairs,
        "stream_type",
        JsonValue::s(stream_type_str(header.stream_type)),
    );
    push(pairs, "stream_volume_id", JsonValue::u(header.volume_id));
    push(pairs, "snapshot", JsonValue::s(header.snap_name.clone()));
    push(pairs, "parent", JsonValue::s(header.parent_name.clone()));
    JsonValue::push_time(pairs, "stream_created", header.timestamp);
}

/// `"full" | "incremental"` (§3.2 enumerations).
fn stream_type_str(stream_type: StreamType) -> &'static str {
    match stream_type {
        StreamType::Full => "full",
        StreamType::Incremental => "incremental",
    }
}

/// A parent/base cell: `-` when the stream is a full send (§3.4).
fn parent_cell(name: &str) -> String {
    if name.is_empty() {
        "-".to_string()
    } else {
        name.to_string()
    }
}

/// `yes`/`no` for a boolean cell.
fn yes_no(value: bool) -> String {
    if value {
        "yes".to_string()
    } else {
        "no".to_string()
    }
}

/// `--volume`, defaulting to `root` (§2, flag group VOL).
fn volume_of(inv: &Invocation) -> &str {
    match inv.flags.value("volume") {
        Some(name) if !name.is_empty() => name,
        _ => "root",
    }
}

/// A destructive command without `--yes` is a usage error (§1.6, §6.3).
fn require_yes(ctx: &Ctx, command: &str) -> Result<(), CtlError> {
    if ctx.yes || ctx.dry_run {
        return Ok(());
    }
    Err(CtlError::usage(
        "ENG-E-0008",
        format!("'{}' is destructive and requires --yes", command),
    ))
}

/// The snapshot catalog, or `ENG-E-0303` when the image has none.
fn require_catalog(image: &Image) -> Result<SnapshotCatalog, CtlError> {
    image.snapshot_catalog().ok_or_else(|| {
        CtlError::new("ENG-E-0303", "this image has no snapshots")
            .ctx("image", JsonValue::s(image.path.clone()))
    })
}

/// One snapshot by name. `code` distinguishes the sent snapshot
/// (`ENG-E-0300`) from a missing `--base` (`ENG-E-0705`).
fn lookup(
    image: &Image,
    catalog: &SnapshotCatalog,
    name: &str,
    code: &'static str,
) -> Result<SnapshotRecord, CtlError> {
    catalog
        .lookup(&image.dev, &image.container_omap, name)
        .map_err(|e| {
            CtlError::new(code, format!("snapshot '{}': {}", name, e))
                .ctx("snapshot", JsonValue::s(name))
        })
}

/// True when the volume's root directory has no entries. A failure to read it
/// counts as non-empty: the warning is cheap, a silent overwrite is not.
fn volume_is_empty(image: &Image, volume: &Volume, omap: &crate::omap::ObjectMap) -> bool {
    volume
        .list_dir_entries_with_omap(&image.dev, omap, ROOT_INODE)
        .map(|entries| entries.is_empty())
        .unwrap_or(false)
}

/// Unlock an encrypted volume, resolving the passphrase per §1.7.
fn unlock_if_encrypted(
    ctx: &Ctx,
    inv: &Invocation,
    image: &Image,
    record: &VolumeRecord,
) -> Result<Option<crate::crypto::Vek>, CtlError> {
    if !record.encrypted {
        return Ok(None);
    }
    let pass = secret::resolve_required(ctx, &inv.flags, "", "Passphrase")?;
    image.unlock(record, Some(&pass))
}

/// `ENG-E-0702` — the stream is truncated or corrupted.
fn checksum_error(input: &str) -> CtlError {
    CtlError::new(
        "ENG-E-0702",
        format!("stream '{}' failed its footer checksum", input),
    )
    .ctx("input", JsonValue::s(input))
}

/// Map a send failure onto `ENG-E-0703`.
fn send_error(snapshot: &str, e: SendRecvError) -> CtlError {
    CtlError::new(
        "ENG-E-0703",
        format!("send snapshot '{}': {}", snapshot, e),
    )
    .ctx("snapshot", JsonValue::s(snapshot))
}

/// Map a receive failure onto its code: a checksum mismatch keeps
/// `ENG-E-0702`, everything else is `ENG-E-0704`.
fn receive_error(input: &str, e: SendRecvError) -> CtlError {
    if matches!(e, SendRecvError::Checksum { .. }) {
        return checksum_error(input);
    }
    CtlError::new("ENG-E-0704", format!("receive stream: {}", e))
        .ctx("input", JsonValue::s(input))
}

// ── Schemas ────────────────────────────────────────────────────────

/// JSON schema of `data` for one action; `None` for an unknown action (§5.9).
pub fn schema(action: &str) -> Option<JsonValue> {
    let mut pairs: Vec<(String, JsonValue)> = Vec::new();
    match action {
        "inspect" => {
            push(&mut pairs, "input", JsonValue::s("string"));
            schema_header(&mut pairs);
            push(&mut pairs, "stream_size_bytes", JsonValue::s("u64"));
            push(&mut pairs, "stream_size_human", JsonValue::s("string"));
            push(&mut pairs, "checksum_verified", JsonValue::s("bool"));
        }
        "send" => {
            push(&mut pairs, "image", JsonValue::s("string"));
            push(
                &mut pairs,
                "consistency",
                JsonValue::s("enum:stable|point-in-time-unstable"),
            );
            push(&mut pairs, "volume", JsonValue::s("string"));
            push(&mut pairs, "volume_id", JsonValue::s("u64"));
            push(&mut pairs, "snapshot", JsonValue::s("string"));
            push(&mut pairs, "base", JsonValue::s("string"));
            push(
                &mut pairs,
                "stream_type",
                JsonValue::s("enum:full|incremental"),
            );
            push(&mut pairs, "output", JsonValue::s("string"));
            push(&mut pairs, "stream_size_bytes", JsonValue::s("u64"));
            push(&mut pairs, "stream_size_human", JsonValue::s("string"));
            push(&mut pairs, "change_count", JsonValue::s("u64"));
        }
        "receive" => {
            push(&mut pairs, "image", JsonValue::s("string"));
            push(
                &mut pairs,
                "consistency",
                JsonValue::s("enum:stable|point-in-time-unstable"),
            );
            push(&mut pairs, "input", JsonValue::s("string"));
            push(&mut pairs, "dry_run", JsonValue::s("bool"));
            push(&mut pairs, "planned", JsonValue::s("object"));
            push(&mut pairs, "volume", JsonValue::s("string"));
            push(&mut pairs, "volume_id", JsonValue::s("u64"));
            schema_header(&mut pairs);
            push(&mut pairs, "stream_size_bytes", JsonValue::s("u64"));
            push(&mut pairs, "stream_size_human", JsonValue::s("string"));
            push(&mut pairs, "checksum_verified", JsonValue::s("bool"));
            push(&mut pairs, "inodes_created", JsonValue::s("u64"));
            push(&mut pairs, "inodes_deleted", JsonValue::s("u64"));
            push(&mut pairs, "inodes_modified", JsonValue::s("u64"));
            push(&mut pairs, "deletes_refused", JsonValue::s("u64"));
            push(&mut pairs, "written_bytes", JsonValue::s("u64"));
            push(&mut pairs, "written_human", JsonValue::s("string"));
        }
        _ => return None,
    }
    Some(JsonValue::Object(pairs))
}

/// The header fields, as schema entries.
fn schema_header(pairs: &mut Vec<(String, JsonValue)>) {
    push(pairs, "stream_type", JsonValue::s("enum:full|incremental"));
    push(pairs, "stream_volume_id", JsonValue::s("u64"));
    push(pairs, "snapshot", JsonValue::s("string"));
    push(pairs, "parent", JsonValue::s("string"));
    push(pairs, "stream_created_at", JsonValue::s("rfc3339"));
    push(pairs, "stream_created_at_ns", JsonValue::s("u64"));
}

#[cfg(test)]
#[path = "replication_test.rs"]
mod tests;
