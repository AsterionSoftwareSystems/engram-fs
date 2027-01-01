# ENGRAMCTL — Operator Interface Specification

**Status:** BINDING. Every implementation agent follows this document literally.
**Spec version:** 1.0.0
**Target crate:** `engram-fs` 0.7.0, Rust 2021, stable toolchain, **zero warnings**.
**Deliverable:** second binary `engramctl` + library module tree `src/ctl/`.

> This document is the contract between 8 implementation agents. Where this
> document and your intuition disagree, this document wins. Where this document
> and the actual library API disagree, **stop and report** — do not invent a
> signature. Every library signature quoted below was read from source on
> 2026-08-01 and is accurate.

---

## 0. Ground rules (read first)

0.1 **No new dependencies.** Allowed: `fuser`, `libc`, `log`, `env_logger`,
`zstd`, `aes`, `xts-mode`, `argon2`, `sha2`, `rand`, `ctrlc`, `rayon`; dev:
`tempfile`. **No** `clap`, **no** `serde`, **no** `serde_json`, **no** `chrono`,
**no** `anyhow`, **no** `thiserror`. Arg parsing, JSON emission, table
rendering, RFC3339 formatting, TTY detection and terminal echo control are
hand-rolled in `src/ctl/`.

0.2 **Zero warnings.** `cargo build --release` and `cargo test` must emit no
warnings. No `#[allow(dead_code)]` sprinkling to hide unfinished work: if you
declare a helper, use it or delete it.

0.3 **Never panic in front of an operator.** No `unwrap()`, `expect()`,
`panic!()`, `unreachable!()`, `todo!()`, slice indexing on operator-controlled
data, or integer division by an operator-controlled value anywhere in
`src/ctl/`. The only permitted `unwrap()` is on a `Mutex`/`RwLock` you own
inside the same function and on `write!` into a `String`. `ctl::main` installs
a silent panic hook and a `catch_unwind` barrier as a last-resort net; hitting
it is a defect, not a design.

0.4 **A mounted image is never mutated by an offline path.** Every mutating
offline command acquires the `<image>.lock` sidecar (§9). Read-only commands
inspect the lock and, when it is live, degrade to a warning
(`ENG-W-0901`) plus consistency caveat — they do not refuse.

0.5 **Determinism.** Same image + same command ⇒ byte-identical output. No
HashMap iteration order in output, no wall-clock in `data` except explicitly
specified timestamp fields, no locale, no thousands separators, no emoji, no
Unicode box drawing. ASCII only. LF line endings. No trailing whitespace on any
emitted line. Every emitted document ends with exactly one `\n`.

0.6 **stdout is the payload, stderr is the narration.** The rendered result
(text table or JSON envelope) goes to **stdout**. Progress lines, `--verbose`
tracing and log output go to **stderr**. `--quiet` silences stderr narration
only; it never changes stdout. Binary payloads (`replication send`) go to
stdout raw, in which case the envelope goes to stderr (§7.6).

0.7 **The existing `engram-fs` binary is not modified.** `src/main.rs` stays as
is. The only edit outside `src/ctl/` and `src/bin/` is a single line added to
`src/lib.rs` (§5.1), owned by Agent 1.

---

## 1. Binary, invocation, grammar

### 1.1 Binary wiring

```
src/bin/engramctl.rs      // 6-line shim, Agent 1
src/ctl/...               // all logic, part of the library crate
```

`src/bin/engramctl.rs` is exactly:

```rust
//! engramctl — ENGRAM-fs operator interface. See docs/ENGRAMCTL-SPEC.md.
fn main() {
    let argv: Vec<String> = std::env::args().collect();
    std::process::exit(engram_fs::ctl::main(argv));
}
```

Cargo auto-discovers `src/bin/*.rs`; **no `[[bin]]` section is added to
Cargo.toml.** The library gains `pub mod ctl;` (§5.1).

### 1.2 Grammar

```
engramctl [global-flags] <object> <action> [targets...] [command-flags]
engramctl --help | -h | --version | --json-schema [<object> [<action>]]
engramctl help [<object> [<action>]]
```

* Objects and actions are lowercase ASCII, `[a-z][a-z-]*`. Actions may contain
  a hyphen (`set-quota` is **not** used; `set` is — hyphens appear only in
  `diag collect-support` style names listed in §2).
* Targets are positional and typed by the command spec (§2). Order is fixed.
* Flags may appear anywhere after the object/action pair and may be written
  `--flag value` or `--flag=value`. Short flags exist only for `-h`.
* `--` terminates flag parsing; everything after it is a positional target.
* An unknown object, action or flag is a **usage error** (exit 3), never a
  silent ignore.
* No abbreviation, no prefix matching, no aliases. One spelling per concept.

### 1.3 Global flags (valid on every command)

| Flag | Arg | Default | Meaning |
|---|---|---|---|
| `--format` | `text\|json` | `text` | Output rendering. |
| `--compact` | — | off | JSON on one line (only with `--format json`). |
| `--no-color` | — | off | Disable ANSI colour unconditionally. |
| `--quiet` | — | off | Suppress stderr narration. |
| `--verbose` | — | off | Extra stderr narration; adds `ENG-I-*` diagnostics. |
| `--json-schema` | — | off | Print the JSON schema for this command and exit 0. |
| `--yes` | — | off | Confirm a destructive command (§1.6). |
| `--dry-run` | — | off | Plan only, mutate nothing (§1.5). |
| `--help`, `-h` | — | — | Command help, exit 0. |
| `--version` | — | — | Version envelope, exit 0. |

`--quiet` and `--verbose` together is a usage error (`ENG-E-0006`).
`--compact` without `--format json` is a usage error (`ENG-E-0006`).
`--dry-run` on a non-mutating command is a usage error (`ENG-E-0007`).
`--yes` on a non-destructive command is accepted and ignored (no diagnostic) —
it makes wrapper scripts writable.

### 1.4 Colour policy

Colour is enabled **iff** all hold: `--format text`, no `--no-color`,
`isatty(STDOUT_FILENO) == 1` (via `libc::isatty`), `TERM` is set and is not
`dumb`, and `NO_COLOR` is unset in the environment. Colour is applied **only**
to the severity token of a diagnostic line and to the verdict word
(`CLEAN` / `WARNING` / `ERROR`) — never to data cells, never to headers.
Palette: error `\x1b[31m`, warning `\x1b[33m`, ok `\x1b[32m`, reset `\x1b[0m`.

### 1.5 `--dry-run`

Every mutating command supports `--dry-run`. Under `--dry-run`:
* no block is written, no checkpoint committed, no lock file created;
* the command still opens the image read-only and computes the full plan;
* `data.dry_run` is `true` and `data.planned` describes the intended change;
* status is `ok` and exit code is 0 (a plan is not a warning);
* an `ENG-I-0004` diagnostic is emitted: `"dry run — no changes were written"`.

### 1.6 `--yes` and destructive commands

A command marked **destructive** in §2 refuses to act without `--yes`:
error `ENG-E-0008`, class *usage*, exit **3**, hint naming the exact flag.
`--dry-run` overrides the requirement (planning is never destructive).
Destructive set: `container create` (overwrites an existing path),
`volume delete`, `snapshot delete`, `health repair`, `checkpoint rollback`,
`key rekey`, `key slot-remove`, `key import-header`, `replication receive`,
`file decompress`, `space defrag` (non-`--analyze`), `space trim`
(non-dry-run), `session unmount`.

### 1.7 Passphrases

Order of resolution (first match wins):

1. `--passphrase-file <path>` — read file, strip one trailing `\n`.
2. `--passphrase-fd <n>` — read to EOF from that file descriptor.
3. `--passphrase-env <VAR>` — read environment variable.
4. `--passphrase <value>` — accepted for compatibility, emits `ENG-W-0801`
   (`"passphrase on the command line is visible in the process table"`).
5. If none given, the volume is encrypted, and stdin is a TTY: prompt on
   **stderr** with `Passphrase: `, echo disabled via `libc::tcgetattr` /
   `tcsetattr` (`ECHO` cleared, restored on every exit path including error).
6. Otherwise: error `ENG-E-0802` (`passphrase required`), exit 2.

The resolved passphrase lives in `secret::Passphrase`, which zeroes its buffer
in `Drop` and has no `Debug`/`Display` impl. A passphrase is never placed in
`data`, in a diagnostic `context`, in a log line, or in an error message.

---

## 2. Command registry (complete)

Notation: `<x>` required target, `[x]` optional target. `M` = mutating,
`D` = destructive, `RO` = read-only. `IMAGE` is a filesystem path to a
container image; `MOUNT` is a path to a live mountpoint.

Flags shown per command are **in addition** to the global flags of §1.3.
Common flag groups referenced below:

* **PASS** = `--passphrase-file`, `--passphrase-fd`, `--passphrase-env`,
  `--passphrase` (§1.7).
* **VOL** = `--volume <name>` (default `root`).

### 2.1 `container` — the image as a whole

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `container create` | `<IMAGE>` | `--blocks <n>` \| `--size <size>`, `--encrypt {none,volume,per-file}` (default `none`), PASS, `--label <text>`, `--force` | M, D |
| `container show` | `<IMAGE>` | PASS | RO |
| `container label` | `<IMAGE>` `[TEXT]` | — | M when `TEXT` given, else RO |
| `container verify-layout` | `<IMAGE>` | — | RO |

* `--size` accepts `<int>[KMGT]i?B?` case-insensitively (`1G`, `512MiB`,
  `4096`), converted to blocks by `size / 4096`, rounded **down**, minimum
  4096 blocks; a value that rounds to fewer than 4096 blocks is
  `ENG-E-0101`. Exactly one of `--blocks` / `--size` must be given
  (`ENG-E-0005` otherwise).
* `container create` refuses to overwrite an existing path unless `--force`
  is present (`ENG-E-0102`, exit 2); `--yes` is additionally required (§1.6).
* Encryption modes map to `fuse_fs::mkfs`, `mkfs_encrypted`,
  `mkfs_per_file_encrypted` (§4.1). `--encrypt` other than `none` requires a
  passphrase source; `--encrypt none` with a passphrase source is `ENG-E-0006`.
* `container label` with no `TEXT` prints the current label (RO). With `TEXT`
  (max 255 bytes, `ENG-E-0103` when longer) it sets and commits it.
* `container verify-layout` checks superblock geometry only (block_size 4096,
  bitmap/CIB/CAB/refcount ranges inside `block_count`, checkpoint ring intact)
  without a full tree walk — the cheap "is this even an ENGRAM image" probe.

### 2.2 `checkpoint` — transaction boundary control

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `checkpoint list` | `<IMAGE>` | — | RO |
| `checkpoint show` | `<IMAGE>` | — | RO |
| `checkpoint rollback` | `<IMAGE>` `<SEQ>` | — | M, D |

`checkpoint show` reports the checkpoint the image would recover to.
`checkpoint rollback` follows the exact sequence in `main.rs::run_checkpoint_rollback`
(§4.7), including the `max(current_max)` sequence-number bump and orphan
recovery, and reports `orphans_reclaimed`.

### 2.3 `volume` — volumes inside the container

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `volume list` | `<IMAGE>` | — | RO |
| `volume show` | `<IMAGE>` `<NAME>` | — | RO |
| `volume create` | `<IMAGE>` `<NAME>` | `--quota <blocks\|size>`, `--reserve <blocks\|size>`, `--encrypt`, PASS | M |
| `volume delete` | `<IMAGE>` `<NAME>` | PASS | M, D |
| `volume rename` | `<IMAGE>` `<OLD>` `<NEW>` | — | M |
| `volume set` | `<IMAGE>` `<NAME>` | `--quota <blocks\|size>`, `--reserve <blocks\|size>` | M |

`--quota`/`--reserve` accept a bare integer (blocks) or a size suffix
(`--quota 1G` ⇒ blocks = bytes / 4096). `0` means "unlimited" for quota and
"no reserve" for reserve. `volume set` with neither flag is `ENG-E-0005`.
`volume delete` refuses the last remaining volume and non-empty volumes — the
library enforces this; surface its message as `ENG-E-0203`.

`volume create --encrypt` (or any `--passphrase*` source, which implies it)
gives the new volume its own VEK under a fresh keybag: mode-3 volume-wide v2.
Two volumes created with the same passphrase get different VEKs — the
credential opens a keyslot, not a volume. `--encrypt` with no passphrase
source prompts on a TTY and fails non-interactively (`ENG-E-0802`); the
`data`/`planned` object reports `encrypted`. `volume delete` of an encrypted
volume needs its passphrase to walk the volume for emptiness — resolved from
any of the four sources, `ENG-E-0802` if absent, `ENG-E-0803` if wrong.

### 2.4 `snapshot`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `snapshot list` | `<IMAGE>` | VOL (optional filter) | RO |
| `snapshot show` | `<IMAGE>` `<NAME>` | — | RO |
| `snapshot create` | `<IMAGE>` `<NAME>` | VOL | M |
| `snapshot delete` | `<IMAGE>` `<NAME>` | — | M, D |
| `snapshot space` | `<IMAGE>` `<NAME>` | — | RO |
| `snapshot diff` | `<IMAGE>` | `--from <NAME>` (req), `--to <NAME\|live>` (req), PASS | RO |
| `snapshot history` | `<IMAGE>` `[PATH]` | PASS | RO |
| `snapshot restore` | `<IMAGE>` `<SNAP_PATH>` `<DEST_PATH>` | `--snapshot <NAME>` (req), PASS | M |

Snapshot names: 1–255 bytes UTF-8; names beginning with `_` are reserved for
internal use (`_fsck-*`, auto-snapshots) — `snapshot create` refuses them with
`ENG-E-0301`; `snapshot list` shows them and marks `"internal": true`.

### 2.5 `health` — verification and repair

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `health check` | `<IMAGE>` | PASS, `--findings <n>` (default 50, `0` = all) | RO |
| `health repair` | `<IMAGE>` | PASS | M, D |
| `health scrub` | `<IMAGE>` | PASS, `--full`, `--resume`, `--reset` | RO (writes only the scrub sidecar) |
| `health status` | `<IMAGE>` | — | RO |

* `health check` is `fsck::fsck` (§4.3). Findings of severity Error/Critical ⇒
  status `error`, exit **2**. Findings of severity Warning only ⇒ status
  `warning`, exit **1**. Clean ⇒ exit 0.
* `health repair` without `--yes` is a usage error; with `--dry-run` it runs
  `fsck_repair_plan` and reports the plan; with `--yes` it runs `fsck_repair`.
  Exit 0 if `post_repair_clean`, else 1 if only warnings remain, else 2.
* `health scrub --resume` loads `ScrubState::sidecar_for(image)`; `--reset`
  deletes the sidecar first; `--full` and `--resume` together is `ENG-E-0006`.
  Checksum errors ⇒ status `error`, exit 2.
* `health status` reports the persisted integrity level
  (`sb.integrity_level`: 0 Normal, 1 Elevated, 2 Full, 3 ScrubRecommended),
  `sampling_factor`, sub-version, and whether a scrub sidecar exists with its
  progress. Level 3 ⇒ status `warning`, exit 1, `ENG-W-0403`.

### 2.6 `space` — capacity and layout

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `space usage` | `<IMAGE>` | `--by {container,volume,snapshot}` (default `container`) | RO |
| `space defrag` | `<IMAGE>` | VOL, `--analyze`, `--threshold <n>` (default 4), PASS | M unless `--analyze` |
| `space trim` | `<IMAGE>` | PASS | M, D |

* `space usage --by container` reports total/used/free blocks and bytes,
  refcount-cache entries (shared blocks), trim queue length.
* `--by volume` adds one row per volume: used, quota, reserve, free-in-quota.
* `--by snapshot` adds one row per snapshot with its **exclusive** space
  (CONTRACT §9) via `snapshot_exclusive_space` — note in text output that this
  is O(snapshots × blocks) and may take time.
* `space defrag --analyze` never mutates and is therefore RO (no `--yes`).
* `space trim` is destructive in the "irreversible host-level punch" sense —
  requires `--yes`; `--dry-run` reports the plan. When
  `dev.trim_supported() == false`, emit `ENG-W-0502` and report
  `bytes_reclaimed: 0` regardless of block count.

### 2.7 `file` — objects inside a volume

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `file info` | `<IMAGE>` `<PATH>` | VOL, PASS | RO |
| `file list` | `<IMAGE>` `<PATH>` | VOL, PASS | RO |
| `file clone` | `<IMAGE>` `<SRC>` `<DEST>` | VOL | M |
| `file move` | `<IMAGE>` `<SRC_SPEC>` `<DEST_SPEC>` | — | M |
| `file compress` | `<IMAGE>` `<PATH>` | VOL, `--level <n>` (default 3, range −7..=22) | M |
| `file decompress` | `<IMAGE>` `<PATH>` | VOL | M, D |

* `PATH` is absolute inside the volume (`/dir/file`); a relative path is
  `ENG-E-0601`.
* `file move` targets are `volume:/path` specs (both required, parsed exactly
  like `main.rs::parse_vol_path`); it is the cross-volume move
  (copy-then-unlink, files and symlinks only).
* `file info` reports: inode id, type, size, logical/physical blocks, extent
  count, hole count, flags (`sparse`, `compressed`, `encrypted`), link count,
  timestamps (RFC3339 + raw ns), shared-block count (blocks with refcount > 1),
  and, when compressed, the compression header summary.
* `file clone` inside one volume uses `clone_file_with_omap` /
  `clone_directory_with_omap` (§4.5); it reports blocks shared, i.e. the clone
  cost, which must be 0 data blocks (CONTRACT §3).

### 2.8 `replication`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `replication send` | `<IMAGE>` `<SNAPSHOT>` | `--base <SNAPSHOT>`, VOL, PASS, `--output <path>` | RO |
| `replication receive` | `<IMAGE>` | VOL, PASS, `--input <path>` | M, D |
| `replication inspect` | — | `--input <path>` (default stdin) | RO |

* `send` writes the stream to `--output` when given, otherwise to **stdout**;
  when it writes to stdout the envelope/table goes to **stderr** (§7.6).
* `receive` reads from `--input` when given, otherwise stdin. It must buffer
  the stream, parse `StreamHeader::from_reader` to select
  `receive_full` / `receive_incremental` (exactly as `main.rs::run_receive`).
* `inspect` parses only the header and reports stream type, volume id,
  snapshot name, parent name, timestamp, byte length — without touching an image.

### 2.9 `key` — encryption administration

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `key status` | `<IMAGE>` | — | RO |
| `key verify` | `<IMAGE>` | VOL, PASS | RO |
| `key rekey` | `<IMAGE>` | VOL, `--old-passphrase-file <p>`, `--old-passphrase-fd <n>`, `--old-passphrase-env <V>`, `--old-passphrase <v>`, PASS (= new) | M, D |
| `key slots` | `<IMAGE>` | VOL | RO |
| `key slot-add` | `<IMAGE>` | VOL, OLD_PASS (= existing), PASS (= new), `--label <TEXT>` | M |
| `key slot-remove` | `<IMAGE>` | VOL, PASS (= any unlocking credential), `--slot <N>` | M, D |
| `key recovery` | `<IMAGE>` | VOL, PASS (= existing), `--label <TEXT>` | M |
| `key export-header` | `<IMAGE>` | VOL, `--output <PATH>`, `--force` | RO |
| `key import-header` | `<IMAGE>` | VOL, `--input <PATH>`, `--force` | M, D |

* `key status` reports, per volume: `encrypted`, `encryption_mode`
  (`none|volume|per-file`), `keybag_block`, and the keybag's KDF parameters
  when readable. Never reports key material, never a salt.
* `key verify` attempts `unlock_volume` and reports success/failure only —
  wrong passphrase is `ENG-E-0803`, exit 2, no partial information leaked.
* `key rekey` follows `main.rs::run_rekey` (`Keybag::from_block` → `rekey` →
  write block → commit) and states in `data.note` that the VEK and therefore
  all data are unchanged.
* The slot family (`slots`, `slot-add`, `slot-remove`, `recovery`) exists only
  in the v2 hierarchy (`encryption_mode >= 3`); a v1 volume is refused with
  `ENG-E-0806` and pointed at `engram-fs migrate`. Every mutation proves an
  existing credential first, advances the keybag generation, rewrites BOTH
  keybag copies, and moves the CKB watermark — a removal that skipped the
  watermark would not be a revocation.
* `key slots` lists metadata only: index, state, kind, label, created. Never
  a salt, never a wrapped key.
* `key slot-remove` refuses the last active slot (`ENG-E-0806` — it would
  seal the volume forever) and warns when the removed slot is the one the
  supplied credential opened.
* `key recovery` generates 32 bytes from the OS RNG, formatted as 8 dash-
  separated groups of 8 uppercase hex. The printed string IS the credential,
  verbatim; it is shown exactly once (`ENG-W-0803`) and never stored. A dry
  run generates nothing and prints nothing.
* `key export-header` writes the coherent parse of the keybag pair (one
  block) to a file; `key import-header` restores it after three checks:
  volume UUID, `vek_id` receipt against the container keybag (a backup
  wrapping a different VEK would make the volume unreadable), and the
  generation watermark. Only the watermark check yields to `--force`
  (`ENG-W-0804`) — it is the disaster path for a destroyed keybag pair, and
  the warning says revoked credentials open the volume again.

### 2.10 `session` — live mounted filesystem

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `session mount` | `<IMAGE>` `<MOUNT>` | VOL, PASS, `--read-only`, `--snapshot <NAME>`, `--no-auto-snapshot`, `--max-auto-snapshots <n>` (default 10) | M (blocks) |
| `session unmount` | `<MOUNT>` | — | M, D |
| `session status` | `<MOUNT>` | — | RO |
| `session list` | `[IMAGE...]` | — | RO |
| `session check` | `<MOUNT>` | `--scrub`, `--wait`, `--poll-interval <ms>` (default 500), `--timeout <s>` (default 0 = forever) | M (online fsck) |
| `session defrag` | `<MOUNT>` | `--analyze`, `--threshold <n>`, `--wait`, `--poll-interval <ms>`, `--timeout <s>` | M (online defrag) |
| `session shared-blocks` | `<MOUNT>` `<PATH>` | — | RO |

* `session mount` blocks in the FUSE event loop like `engram-fs mount`. It
  prints its envelope **after** the loop returns (unmount), with
  `data.mounted_for_seconds`. `--snapshot` implies read-only and uses
  `fuse_fs::mount_snapshot`. `--read-only` + `--no-auto-snapshot` is accepted
  (the latter is a no-op there, emit `ENG-I-0902`).
* `session unmount` execs nothing: it calls `fusermount3 -u <MOUNT>` via
  `std::process::Command`, falling back to `fusermount -u`. Absence of both
  binaries is `ENG-E-0904` with the remediation hint naming the manual command.
* `session status` reads `engram.fsck_status` and `engram.defrag_status` from
  `<MOUNT>/.` (§9.2) and reports both plus mountpoint liveness.
* `session list` reports, for each image path given (or every `*.lock` in the
  current directory when no target is given), the lock state: `unlocked`,
  `held` with PID, or `stale` with PID.
* `session check` / `session defrag` are the virtual-xattr control interface
  (§9.2). Without `--wait` they trigger and report the immediate status.
  With `--wait` they poll `*_status` every `--poll-interval` ms until the
  status string starts with `complete` or `error`, or `--timeout` elapses
  (`ENG-E-0905`, exit 2). A completed run whose summary is not `CLEAN` ⇒
  status `warning`/`error` per §6.4.

### 2.11 `diag` — support data

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `diag collect` | `<IMAGE>` | PASS, `--include-scrub` | RO |
| `diag bundle` | `<IMAGE>` | PASS, `--output <dir>` (req), `--include-scrub` | M (writes outside the image only) |
| `diag codes` | — | `--code <ENG-X-NNNN>` | RO |
| `diag version` | — | — | RO |

* `diag collect` emits one envelope whose `data` contains the union of
  `container show`, `volume list`, `snapshot list`, `space usage --by volume`,
  `health check`, `key status`, `checkpoint list` and (with `--include-scrub`)
  a sampled scrub. It is the one command whose `data` is a composition of other
  commands' `data` objects, keyed by `"<object>_<action>"`.
* `diag bundle` writes that same content to `<dir>/` as separate files:
  `manifest.json`, `container_show.json`, `volume_list.json`,
  `snapshot_list.json`, `space_usage.json`, `health_check.json`,
  `key_status.json`, `checkpoint_list.json`, `report.txt` (the text rendering
  of all of the above concatenated). It creates `<dir>` if absent, refuses a
  non-empty existing directory without `--yes` (`ENG-E-1001`). **No archive
  format** — a plain directory (no tar crate available).
* `diag codes` prints the whole registry of §8 as a table / JSON array; with
  `--code` prints one entry and exits 0, or `ENG-E-0009` if unknown.
* `diag version` reports engramctl spec version, crate version,
  `SUPERBLOCK_VERSION`, supported sub-version letter, and stream format version.

---

## 3. Output contracts

### 3.1 The JSON envelope

Exactly this shape, keys in exactly this order:

```json
{
  "engramctl": "1",
  "command": "snapshot list",
  "status": "ok",
  "timestamp": "2026-08-01T14:22:31Z",
  "data": { },
  "diagnostics": [
    {
      "code": "ENG-W-0301",
      "severity": "warning",
      "message": "snapshot '_fsck-1754049751' is internal and was created by online fsck",
      "hint": "delete it with 'engramctl snapshot delete <image> _fsck-1754049751 --yes' if the run was interrupted",
      "context": { "snapshot": "_fsck-1754049751", "volume_id": 1 }
    }
  ]
}
```

Rules:

1. `engramctl` is the **envelope version**, the string `"1"`. It changes only
   on a breaking envelope change. Not the crate version.
2. `command` is `"<object> <action>"`, space-separated, exactly as dispatched.
3. `status` ∈ `"ok" | "warning" | "error"` (§6.4).
4. `timestamp` is the emission time, RFC3339 UTC, second precision, `Z` suffix:
   `YYYY-MM-DDTHH:MM:SSZ`. It is the only wall-clock field outside `data`.
5. `data` is always an object (never null, never an array — wrap arrays in a
   named key). On `status: "error"` it is `{}` unless partial data is
   meaningful, in which case it carries whatever was computed.
6. `diagnostics` is always present, possibly `[]`, ordered: errors first, then
   warnings, then infos; within a severity, emission order is preserved.
7. Every diagnostic has all five keys. `hint` may be `null`; `context` is
   always an object, possibly `{}`.
8. Unknown keys are never emitted. Consumers may assume the key set is closed
   for the envelope; `data` may gain keys in a minor version (additive only).

### 3.2 Field naming rules (binding for `data`)

* `snake_case`, ASCII, no leading underscore, no abbreviations beyond the
  domain's own (`omap`, `oid`, `crc32c`, `cib`, `cab`, `rc`).
* Booleans read as predicates: `encrypted`, `is_clean`, `dry_run`, `sparse`.
* Counts end in `_count` when they count things (`volume_count`), or are plain
  plurals for enumerated collections (`volumes`, `snapshots`, `findings`).
* Blocks: `*_blocks` (raw u64 block counts, 4096 B each).
* Bytes: every byte quantity is emitted as a **pair**: `X_bytes` (raw integer,
  no unit suffix, no float) and `X_human` (string, IEC units, one decimal
  place, e.g. `"1.5 GiB"`, `"512 B"`, `"0 B"`). Never emit a byte count only as
  a human string. Never emit a size as a float.
* Percentages: `*_pct`, a float with **exactly two decimals**, 0–100.
  Denominator 0 ⇒ `0.00`.
* Timestamps: `*_at` for RFC3339 UTC strings, `*_at_ns` for the raw
  nanoseconds-since-epoch integer from the on-disk record. Both are emitted
  when the raw value exists; `0` ns ⇒ `"1970-01-01T00:00:00Z"` and a `null`
  is never used for a missing timestamp — emit the raw `0` pair and let the
  consumer decide.
* Block addresses: raw u64. The sentinel `u64::MAX`
  (`block::BLOCK_ADDR_INVALID`) and `0` (superblock / "none") are emitted as
  integers as-is; text rendering shows `-` for both.
* Enumerations are lowercase strings, never integers:
  `encryption_mode`: `"none" | "volume" | "per-file"`;
  `inode_type`: `"file" | "directory" | "symlink"`;
  `change`: `"added" | "deleted" | "modified"`;
  `severity`: `"info" | "warning" | "error" | "critical"` (fsck's four levels
  are preserved verbatim in `data`; the diagnostics array uses only
  `info|warning|error`, mapping fsck `critical` → `error` with the original
  level kept in `context.fsck_severity`).
* Floats appear only for `*_pct` and `*_ratio` (compression), formatted with
  two and four decimals respectively. Non-finite ⇒ emitted as `null`.

### 3.3 JSON emission mechanics

* UTF-8 out. Escape `"` `\` and control characters `< 0x20` as `\u00XX`,
  plus the short forms `\n \r \t \b \f`. Do **not** escape `/` or non-ASCII.
* Invalid UTF-8 coming from disk (a corrupt name) is sanitised with
  `String::from_utf8_lossy` and the affected record gets
  `"name_lossy": true`.
* Integers are emitted as JSON numbers. u64 values above 2^53 are still emitted
  as numbers (they are exact in the wire format); consumers needing exactness
  are documented to parse as u64. Never quote an integer.
* Pretty by default: 2-space indent, one key per line, `": "` separator, no
  trailing commas, arrays of scalars still one element per line (determinism
  beats compactness). `--compact` emits a single line with no spaces.
* Key order is the insertion order of the builder — never sorted, never a
  HashMap. This is why `JsonValue::Object` is a `Vec<(String, JsonValue)>`.

### 3.4 Text rendering

Two shapes only.

**Key–value block** (`Table::kv`), for `show`-style commands:

```
Container: /srv/engram/main.img
  label                 production-01
  version               8g
  block_size_bytes      4096
  block_count           262144
  total_size            1.0 GiB
  used_blocks           118233 (45.10%)
  free_blocks           143911
  checkpoint_seq        4471
```

* Title line: `<Noun>: <target>`, no indent, no trailing colon-space padding.
* Fields: two-space indent, field name left-aligned in a column sized to the
  longest field name in the block + 2 spaces, then the value.
* Field names in the text block match the JSON key names exactly, minus the
  `_bytes`/`_human` split (text shows the human form and names the field
  without the suffix, e.g. `total_size`).

**Column table**, for `list`-style commands:

```
3 volumes

  ID  NAME        USED_BLOCKS  QUOTA_BLOCKS  RESERVE_BLOCKS  ENCRYPTION
   1  root              98234             0               0  none
   2  archive           20001        131072            4096  per-file
   3  scratch               0         65536               0  none
```

* Optional count line (`N <plural noun>`), blank line, then the table.
* Two-space leading indent, two spaces between columns.
* Headers are `UPPER_SNAKE_CASE` of the JSON key.
* Numeric columns right-aligned, string columns left-aligned; column width is
  `max(header.len(), max cell len)`.
* Empty result: print `No <plural noun>.` and nothing else (still exit 0,
  still a valid empty array in JSON).
* Missing/not-applicable cell: `-`.
* Notes (`Table::notes`) print after the table, one per line, two-space
  indented, prefixed `note: `.

**Diagnostics in text mode** print after the payload, to **stderr**, one per
line:

```
ENG-W-0502  warning  backing filesystem does not support PUNCH_HOLE
            hint: no space is reclaimed; trim is a no-op on this filesystem
```

Code column width 12, severity column width 9, then the message; the hint
continues on the next line indented 12 spaces with the `hint: ` prefix. Context
is not rendered in text mode (it is JSON-only).

---

## 4. Library API facts the builders must use

Every signature below was verified against the current source. **Do not invent
variants.** All paths are relative to the crate root (`engram_fs::`).

### 4.1 Opening an image (canonical sequence — `ctl::image`)

```rust
let mut dev = block::BlockDevice::open(std::path::Path::new(path))?;         // -> BlockDevice
let mut sb  = checkpoint::checkpoint_recover(&mut dev)?;                     // -> Superblock
let mut alloc = allocator::Allocator::load(
    &mut dev, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start)?;
if sb.cab_start != 0 && sb.cab_block_count > 0 {
    alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)?;
}
alloc.set_checksum_tree_root(sb.checksum_tree_root);
```

**The CAB load and `set_checksum_tree_root` are mandatory on every write path.**
Omitting `load_cab` corrupts allocation on >2 TB images; omitting
`set_checksum_tree_root` drops the data-checksum tree on the next commit.

mkfs entry points:

```rust
fuse_fs::mkfs(image_path: &str, block_count: u64) -> Result<(), String>
fuse_fs::mkfs_encrypted(image_path: &str, block_count: u64, passphrase: &[u8]) -> Result<(), String>
fuse_fs::mkfs_per_file_encrypted(image_path: &str, block_count: u64, passphrase: &[u8]) -> Result<(), String>
```

### 4.2 Volumes, omaps, encryption

```rust
fuse_fs::load_container_omap(sb: &Superblock) -> ObjectMap
fuse_fs::load_volume(dev: &BlockDevice, sb: &Superblock, volume_name: &str, versioned: bool)
    -> Result<(VolumeRecord, ObjectMap), String>
fuse_fs::unlock_volume(dev: &BlockDevice, record: &VolumeRecord, passphrase: &[u8])
    -> Result<Option<crypto::Vek>, String>   // Some(vek) only in per-file mode
volume::Volume::open(record) / open_versioned(record)   // versioned = always-CoW, use for RW
volume::Volume::set_per_file_vek(&mut self, vek: crypto::Vek)
volume::VolumeCatalog::with_root(root) / .list(&dev, &omap) / .lookup_by_name(&dev, &omap, name)
    / .update(&dev, &mut alloc, &mut omap, &record) / .rename(...) 
    / .set_quota(&dev, &mut alloc, &mut omap, name, blocks)
    / .set_reserve(&dev, &mut alloc, &mut omap, name, blocks, sb.block_count)
fuse_fs::volume_create(image_path: &str, name: &str, quota_blocks: u64, reserve_blocks: u64) -> Result<(), String>
fuse_fs::volume_delete(image_path: &str, name: &str) -> Result<(), String>
```

`VolumeRecord` fields: `volume_id, name, inode_tree_root, next_inode_id,
quota_blocks, reserve_blocks, used_blocks, created, modified, omap_root,
next_oid, encrypted, keybag_block, encryption_mode`.

**Do not call `fuse_fs::volume_list`** — it prints to stderr and returns `()`.
Use `VolumeCatalog::with_root(sb.volume_catalog_root).list(&dev, &container_omap)`.
When `sb.volume_catalog_root == 0` the image is legacy single-volume: synthesise
one record exactly as `load_volume` does and set `data.legacy_single_volume: true`.

### 4.3 fsck / scrub

```rust
fsck::fsck(dev: &mut BlockDevice, alloc: &Allocator, sb: &Superblock) -> FsckReport
fsck::fsck_repair_plan(dev: &mut BlockDevice, alloc: &Allocator, sb: &Superblock) -> FsckRepairReport
fsck::fsck_repair(dev: &mut BlockDevice, alloc: &mut Allocator, sb: &mut Superblock)
    -> Result<FsckRepairReport, String>
fsck::scrub(dev: &mut BlockDevice, sb: &Superblock, full: bool) -> ScrubReport
fsck::scrub_resumable(dev: &mut BlockDevice, sb: &Superblock, full: bool,
    state: Option<ScrubState>, sidecar_path: Option<&Path>) -> ScrubReport
fsck::ScrubState::sidecar_for(image_path: &str) -> PathBuf
fsck::ScrubState::load(sidecar_path: &Path) -> Result<Option<ScrubState>, String>
```

`FsckReport` public fields (all `u64` unless noted): `findings: Vec<Finding>`,
`nodes_checked, inodes_checked, data_blocks_counted, refcount_mismatches,
bitmap_errors, snapshot_count, superblock_ok: bool, has_omap: bool,
data_checksum_errors, root_checksum_errors, cib_errors, volume_count,
volumes_checked, total_file_extents, fragmented_file_count,
metadata_nodes_verified, inode_checksums_verified, inode_checksums_missing`;
methods `is_clean()`, `count(Severity)`, `summary()`.
`Finding { severity: fsck::Severity, category: &'static str, message: String }`,
`Severity { Info, Warning, Error, Critical }`.

`ScrubReport` fields: `blocks_scanned, blocks_verified, checksum_errors,
affected_inodes, root_checksum_errors, transient_retries,
compressed_chunks_verified, compressed_chunk_errors, checksum_lookup_errors`;
method `is_clean()`.

`FsckRepairReport` fields: `orphans_freed, refcounts_fixed, bitmap_fixes,
post_repair_clean: bool, initial_report: FsckReport`.

### 4.4 Snapshots

```rust
snapshot::SnapshotCatalog::new() / ::with_root(root) / .root()
    / .list(&dev, &container_omap) -> Result<Vec<SnapshotRecord>, SnapshotError>
    / .lookup(&dev, &container_omap, name) -> Result<SnapshotRecord, SnapshotError>
snapshot::snapshot_create(&dev, &mut alloc, &omap, &sb, &mut catalog,
    &mut container_omap, name, volume_id) -> Result<SnapshotRecord, SnapshotError>
snapshot::snapshot_delete(&dev, &mut alloc, &mut catalog, &mut container_omap, name)
    -> Result<SnapshotDeleteReport, SnapshotError>
snapshot::snapshot_exclusive_space(&dev, &alloc, &catalog, &container_omap, name)
    -> Result<(u64 /*blocks*/, u64 /*bytes*/), SnapshotError>
snapshot::snapshot_diff(&dev, &snap_a, &snap_b) -> Result<Vec<SnapshotDiffEntry>, SnapshotError>
snapshot::snapshot_open(&record) -> (ObjectMap, volume::Volume)   // frozen, read-only
```

`SnapshotRecord`: `name, created (ns), omap_root, volume_root, next_oid,
next_inode_id, used_blocks, volume_id`.
`SnapshotDiffEntry`: `inode_id, name, change: ChangeType, old_size: Option<u64>,
new_size: Option<u64>, inode_type: InodeType`.
`SnapshotDeleteReport`: `omap_nodes_freed, data_blocks_freed, total_blocks_freed`.

The `--to live` pseudo-record is built exactly as `main.rs::run_diff` does
(fields from `sb` + the live `VolumeRecord`, `name: "live"`, `created: 0`).

### 4.5 Clone / restore / move

```rust
clone::clone_file_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap, source_id)
    -> Result<Inode, CloneError>
clone::clone_directory_with_omap(&mut dev, &mut alloc, &mut vol, &mut omap,
    source_id, parent_id, name) -> Result<Inode, CloneError>
clone::restore_file_from_snapshot(&mut dev, &mut alloc, &mut vol, &mut omap,
    &snap_record, snap_path, parent_id, dest_name) -> Result<Inode, CloneError>
clone::restore_dir_from_snapshot(...same...) -> Result<Inode, CloneError>
volume::move_file_cross_volume(&dev, &mut alloc, &mut src_vol, &mut src_omap,
    &mut dst_vol, &mut dst_omap, src_parent, src_name, dst_parent, dst_name)
    -> Result<InodeId, VolumeError>
```

After `clone_file_with_omap` the caller **must** add the directory entry itself
via `vol.add_dir_entry_with_omap(...)` (see `main.rs::run_clone`);
`clone_directory_with_omap` does it internally.

### 4.6 Compression, defrag, trim, send/receive

```rust
fuse_fs::compress_file(image_path, path, level: i32) -> Result<compress::CompressionStats, String>
fuse_fs::decompress_file(image_path, path) -> Result<(), String>
fuse_fs::trim_image(&dev, &alloc, dry_run: bool) -> Result<fuse_fs::TrimReport, String>
fuse_fs::defrag_analyze(&dev, &sb, volume_name, threshold) -> Result<defrag::FragReport, String>
fuse_fs::defrag_run(&mut dev, &mut alloc, &mut sb, volume_name, threshold, dry_run)
    -> Result<defrag::DefragVolumeReport, String>
sendrecv::send_full(&dev, &snap_vol, &snap_omap, snap_name, volume_id, &mut out) -> Result<u64, SendRecvError>
sendrecv::send_incremental(&dev, &snap_vol, &snap_omap, parent_name, snap_name,
    volume_id, &diff, &mut out) -> Result<u64, SendRecvError>
sendrecv::receive_full(&dev, &mut alloc, &mut vol, &mut omap, reader) -> Result<ReceiveReport, SendRecvError>
sendrecv::receive_incremental(...same...) -> Result<ReceiveReport, SendRecvError>
sendrecv::StreamHeader::from_reader(&mut r) -> Result<StreamHeader, SendRecvError>
```

`CompressionStats { original_size, compressed_size, blocks_before, blocks_after, ratio: f64 }`.
`TrimReport { blocks_trimmed, bytes_reclaimed, runs_punched }`.
`FragReport { total_files, fragmented_files, total_extents, ideal_extents,
compressed_skipped, top_fragmented: Vec<FragInfo> }`,
`FragInfo { inode_id, total_blocks, extent_count, is_compressed }`.
`DefragVolumeReport { files_analyzed, files_defragged, files_skipped,
total_blocks_moved, total_old_extents, total_new_extents, results: Vec<DefragResult> }`.
`ReceiveReport { inodes_created, inodes_deleted, inodes_modified, bytes_written }`.

**`defrag_run` persists and commits internally.** Do not commit again after it;
do not build a competing commit around it.
**`compress_file` / `decompress_file` / `volume_create` / `volume_delete` open
the image themselves from a path.** They must therefore be called *without* an
`Image` open — acquire the lock, drop your own handle, call them, re-open if
you need post-state for the report. This is the only place where the "one open
handle" rule is relaxed, and it is mandatory.

### 4.7 Checkpoints and the commit sequence

```rust
checkpoint::checkpoint_list(&mut dev) -> Result<Vec<(u64 /*slot*/, u64 /*seq*/)>, CheckpointError>
checkpoint::checkpoint_recover(&mut dev) -> Result<Superblock, CheckpointError>
checkpoint::checkpoint_rollback(&mut dev, target_seq) -> Result<Superblock, CheckpointError>
checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc) -> Result<(), CheckpointError>
checkpoint::recover_orphans(&mut dev, &mut alloc, &sb) -> Result<OrphanRecoveryReport, CheckpointError>
```

The canonical commit sequence for any command that mutates through an omap
(`Image::commit`), copied from the working paths in `main.rs`:

```rust
volume_omap.flush(&dev, &mut alloc)?;             // when a volume omap was mutated
container_omap.flush(&dev, &mut alloc)?;          // when catalogs were mutated
sb.container_omap_root    = container_omap.root();
sb.container_omap_next_oid = container_omap.next_oid();
alloc.flush(&mut dev)?;                            // AFTER all tree flushes
sb.refcount_tree_root = alloc.refcount_tree_root();
sb.checksum_tree_root = alloc.checksum_tree_root();
checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)?;
dev.sync()?;
```

Order is load-bearing: `alloc.flush` last among tree writers, roots copied into
`sb` *after* the flush, commit last, `sync` after commit.
`checkpoint rollback` additionally does: remember `current_max` seq before
rollback, `sb.checkpoint_seq = sb.checkpoint_seq.max(current_max)`, reload the
allocator (+CAB, +checksum root) from the rolled-back superblock, run
`recover_orphans`, then the sequence above.

### 4.8 Misc

```rust
block::BLOCK_SIZE: usize = 4096
block::BLOCK_ADDR_INVALID: u64 = u64::MAX
block::BlockDevice::sync(&self) / .trim_supported(&self) -> bool / .read_block(addr,&mut Block)
superblock::SUPERBLOCK_VERSION: u32 = 8
Superblock::version_display(&self) -> String       // "8g"
allocator::Allocator: free_count(), total_blocks(), cache_entries(),
    refcount(addr) -> Result<u32,_>, is_free(addr), is_used(addr), trim_queue_len()
fuse_fs::civil_from_days(z: i64) -> (i64, u32, u32)   // use for RFC3339 date math
crypto::Keybag::from_block(&Block) / .rekey(old, new) / .to_block()
defrag::DEFAULT_THRESHOLD: usize = 4
compress::DEFAULT_ZSTD_LEVEL: i32 = 3
```

---

## 5. Module layout — `src/ctl/`

### 5.1 Files and ownership

| File | Purpose | Agent |
|---|---|---|
| `src/lib.rs` (one line: `pub mod ctl;`) | crate wiring | 1 |
| `src/bin/engramctl.rs` | binary shim | 1 |
| `src/ctl/mod.rs` | entry, dispatch, help, version, schema routing | 1 |
| `src/ctl/args.rs` | grammar registry, parser, `Ctx`, `Invocation`, `Flags` | 1 |
| `src/ctl/json.rs` | `JsonValue`, writer, envelope | 2 |
| `src/ctl/table.rs` | `Table`, `Column`, formatting helpers, units, RFC3339 | 2 |
| `src/ctl/diag.rs` | `Severity`, `Status`, `Diagnostic`, `CtlError`, code registry | 3 |
| `src/ctl/image.rs` | image open/commit, lock guard, volume helpers | 3 |
| `src/ctl/secret.rs` | `Passphrase` resolution, TTY prompt, zeroing | 3 |
| `src/ctl/container.rs` | object `container` | 4 |
| `src/ctl/checkpoint.rs` | object `checkpoint` | 4 |
| `src/ctl/volume.rs` | object `volume` | 5 |
| `src/ctl/file.rs` | object `file` | 5 |
| `src/ctl/snapshot.rs` | object `snapshot` | 6 |
| `src/ctl/replication.rs` | object `replication` | 6 |
| `src/ctl/health.rs` | object `health` | 7 |
| `src/ctl/space.rs` | object `space` | 7 |
| `src/ctl/key.rs` | object `key` | 8 |
| `src/ctl/session.rs` | object `session` (mount + xattr control) | 8 |
| `src/ctl/bundle.rs` | object `diag` (bundle/collect/codes/version) | 8 |

Test files follow the crate convention — at the end of each module:

```rust
#[cfg(test)]
#[path = "container_test.rs"]
mod tests;
```

with the test file next to it (`src/ctl/container_test.rs`). Each agent owns
the tests for their own modules. Nobody edits a file they do not own; if you
need a change in someone else's module, it is a spec deviation — report it.

### 5.2 `src/ctl/mod.rs` (Agent 1)

```rust
//! engramctl — operator interface. Spec: docs/ENGRAMCTL-SPEC.md

pub mod args;
pub mod bundle;
pub mod checkpoint;
pub mod container;
pub mod diag;
pub mod file;
pub mod health;
pub mod image;
pub mod json;
pub mod key;
pub mod replication;
pub mod secret;
pub mod session;
pub mod snapshot;
pub mod space;
pub mod table;
pub mod volume;

/// Envelope version. Bumped only on a breaking envelope change.
pub const ENVELOPE_VERSION: &str = "1";
/// Spec version this implementation follows.
pub const SPEC_VERSION: &str = "1.0.0";

/// Process entry point. Returns the process exit code; never panics,
/// never prints a Rust panic message.
pub fn main(argv: Vec<String>) -> i32;

/// Route a parsed invocation to its object module.
/// Unknown object => CtlError::usage(ENG-E-0003).
pub fn dispatch(ctx: &args::Ctx, inv: &args::Invocation)
    -> Result<CmdOutput, diag::CtlError>;

/// Route a schema request to its object module.
pub fn schema_for(object: &str, action: &str) -> Option<json::JsonValue>;

/// The single value every command returns.
pub struct CmdOutput {
    pub data: json::JsonValue,
    pub table: table::Table,
    pub status: diag::Status,
}

impl CmdOutput {
    pub fn new(data: json::JsonValue, table: table::Table) -> Self;      // Status::Ok
    pub fn with_status(data: json::JsonValue, table: table::Table,
                       status: diag::Status) -> Self;
    pub fn empty() -> Self;                                              // {} + Table::empty()
}
```

`main` implementation order (binding):

1. `std::panic::set_hook(Box::new(|_| {}))` — silence default panic output.
2. `std::panic::catch_unwind(...)` around everything below; on `Err`, emit an
   envelope with `ENG-E-0002` (`"internal error"`, hint: rerun with
   `--verbose` and file a report) and return **2**.
3. `env_logger::init()` only when `RUST_LOG` is set (avoid stderr noise).
4. `args::parse(&argv)`; on `Err(e)` render the error envelope and return
   `e.exit_code()`.
5. `Parsed::Help` / `Version` / `Schema` short-circuit with exit 0.
6. `dispatch(&ctx, &inv)`; render; compute exit code (§6).
7. Rendering: stdout gets the payload, stderr gets diagnostics in text mode;
   in JSON mode diagnostics are inside the envelope and nothing extra goes to
   stderr (except `--verbose` narration).

### 5.3 `src/ctl/args.rs` (Agent 1)

```rust
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format { Text, Json }

pub enum FlagArg { None, Required(&'static str), Optional(&'static str) }

pub struct FlagSpec {
    pub name: &'static str,          // without leading "--"
    pub arg: FlagArg,
    pub help: &'static str,
}

pub struct TargetSpec {
    pub name: &'static str,          // e.g. "IMAGE"
    pub required: bool,
    pub help: &'static str,
}

pub struct CommandSpec {
    pub object: &'static str,
    pub action: &'static str,
    pub summary: &'static str,
    pub targets: &'static [TargetSpec],
    pub flags: &'static [FlagSpec],
    pub mutating: bool,
    pub destructive: bool,
}

/// The complete grammar of §2. Sorted by (object, action). The parser
/// validates every invocation against this table before any module runs.
pub const COMMANDS: &[CommandSpec];

/// Flags accepted on every command (§1.3).
pub const GLOBAL_FLAGS: &[FlagSpec];

pub struct Flags { /* private: Vec<(String, Option<String>)> */ }

impl Flags {
    pub fn present(&self, name: &str) -> bool;
    pub fn value(&self, name: &str) -> Option<&str>;
    pub fn value_required(&self, name: &str) -> Result<&str, CtlError>;   // ENG-E-0005
    pub fn u64(&self, name: &str) -> Result<Option<u64>, CtlError>;       // ENG-E-0004
    pub fn usize(&self, name: &str) -> Result<Option<usize>, CtlError>;
    pub fn i32(&self, name: &str) -> Result<Option<i32>, CtlError>;
    /// Bare integer = blocks; "1G"/"512MiB"/"4096B" = bytes -> blocks (floor).
    pub fn blocks(&self, name: &str) -> Result<Option<u64>, CtlError>;    // ENG-E-0004
    /// Bare integer or suffixed value, always returned as bytes.
    pub fn bytes(&self, name: &str) -> Result<Option<u64>, CtlError>;
    pub fn choice(&self, name: &str, allowed: &[&str]) -> Result<Option<&str>, CtlError>; // ENG-E-0004
}

pub struct Invocation {
    pub object: String,
    pub action: String,
    pub targets: Vec<String>,
    pub flags: Flags,
    pub spec: &'static CommandSpec,
}

impl Invocation {
    pub fn command(&self) -> String;                    // "object action"
    pub fn target(&self, index: usize) -> Result<&str, CtlError>;   // ENG-E-0005 if missing
    pub fn target_opt(&self, index: usize) -> Option<&str>;
}

pub struct Ctx {
    pub format: Format,
    pub color: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub compact: bool,
    pub yes: bool,
    pub dry_run: bool,
    pub command: String,
    /* private: RefCell<Vec<Diagnostic>> */
}

impl Ctx {
    pub fn diag(&self, d: Diagnostic);
    pub fn info(&self, code: &'static str, message: impl Into<String>);
    pub fn warn(&self, code: &'static str, message: impl Into<String>,
                hint: Option<String>);
    pub fn warn_ctx(&self, code: &'static str, message: impl Into<String>,
                    hint: Option<String>, context: JsonValue);
    pub fn take_diagnostics(&self) -> Vec<Diagnostic>;   // drains, sorted per §3.1(6)
    pub fn has_warnings(&self) -> bool;
    pub fn is_json(&self) -> bool;
    /// stderr narration; no-op when quiet.
    pub fn note(&self, msg: &str);
    /// stderr narration; only when verbose.
    pub fn trace(&self, msg: &str);
}

pub enum Parsed {
    Help(Option<String>, Option<String>),   // object, action
    Version,
    Schema(Option<String>, Option<String>),
    Command(Ctx, Invocation),
}

pub fn parse(argv: &[String]) -> Result<Parsed, CtlError>;

/// Rendered help text for the whole tool or one object/action. Deterministic.
pub fn help_text(object: Option<&str>, action: Option<&str>) -> String;
```

Parser rules (binding):

* `argv[0]` is the program name and is skipped.
* Global flags may appear before the object, between object and action, or
  after; they are stripped into `Ctx` wherever they appear.
* `--flag=value` and `--flag value` are equivalent. A `FlagArg::Required` flag
  at end of argv is `ENG-E-0005`. A `FlagArg::None` flag given a value with `=`
  is `ENG-E-0006`.
* A repeated flag is `ENG-E-0006` (`"flag specified more than once"`), except
  repeatable target lists (none currently).
* Positional count above the spec's target list is `ENG-E-0010`; a missing
  required target is `ENG-E-0005`.
* Unknown flag ⇒ `ENG-E-0004` with a hint listing the command's valid flags,
  sorted alphabetically.
* Unknown object ⇒ `ENG-E-0003` with a hint listing all objects.
  Unknown action for a known object ⇒ `ENG-E-0003` with a hint listing that
  object's actions.
* No object at all ⇒ print help to stdout, exit **3** (`ENG-E-0001`).

### 5.4 `src/ctl/json.rs` (Agent 2)

```rust
pub enum JsonValue {
    Null,
    Bool(bool),
    UInt(u64),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),   // ordered; never sorted
}

impl JsonValue {
    pub fn obj(pairs: Vec<(&str, JsonValue)>) -> JsonValue;
    pub fn arr(items: Vec<JsonValue>) -> JsonValue;
    pub fn s(v: impl Into<String>) -> JsonValue;
    pub fn u(v: u64) -> JsonValue;
    pub fn i(v: i64) -> JsonValue;
    pub fn b(v: bool) -> JsonValue;
    /// Two-decimal percentage; non-finite => Null.
    pub fn pct(part: u64, whole: u64) -> JsonValue;
    /// Four-decimal ratio; non-finite => Null.
    pub fn ratio(v: f64) -> JsonValue;
    /// Emits nothing by itself — helper for the `_bytes` + `_human` pair.
    /// push_bytes(&mut pairs, "total_size", n) appends
    /// ("total_size_bytes", UInt(n)) and ("total_size_human", Str("1.0 GiB")).
    pub fn push_bytes(pairs: &mut Vec<(String, JsonValue)>, base: &str, bytes: u64);
    /// push_time(&mut pairs, "created", ns) appends
    /// ("created_at", Str(rfc3339)) and ("created_at_ns", UInt(ns)).
    pub fn push_time(pairs: &mut Vec<(String, JsonValue)>, base: &str, ns: u64);
    pub fn insert(&mut self, key: &str, value: JsonValue);   // no-op if not Object
    pub fn get(&self, key: &str) -> Option<&JsonValue>;
    pub fn is_empty_object(&self) -> bool;
}

pub fn escape_into(out: &mut String, s: &str);
pub fn write_value(out: &mut String, v: &JsonValue, indent: usize, compact: bool);
pub fn to_string(v: &JsonValue, compact: bool) -> String;    // no trailing newline

/// Build the §3.1 envelope. `data` must be an Object; anything else is
/// wrapped as { "value": <data> } (defensive, must never happen).
pub fn envelope(command: &str, status: Status, data: JsonValue,
                diagnostics: &[Diagnostic]) -> JsonValue;

/// Render an envelope for a fatal CtlError (data = {}).
pub fn error_envelope(command: &str, err: &CtlError) -> JsonValue;

/// JSON-schema-ish description used by --json-schema. Shape:
/// { "command": "...", "envelope": {...}, "data": {...} }
pub fn schema_envelope(command: &str, data_schema: JsonValue) -> JsonValue;
```

Schema notation used by every module's `schema()`: a `data` schema is an object
whose values are type strings (`"u64"`, `"string"`, `"bool"`, `"f64"`,
`"rfc3339"`, `"bytes_pair"`, `"enum:none|volume|per-file"`) or nested
objects/arrays: an array is `JsonValue::arr(vec![<element schema>])`.

### 5.5 `src/ctl/table.rs` (Agent 2)

```rust
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Align { Left, Right }

pub struct Column { pub header: String, pub align: Align }

impl Column {
    pub fn left(header: &str) -> Column;
    pub fn right(header: &str) -> Column;
}

pub struct Table {
    pub title: Option<String>,
    pub subtitle: Option<String>,      // e.g. "3 volumes"
    pub columns: Vec<Column>,          // empty => key/value block
    pub rows: Vec<Vec<String>>,
    pub notes: Vec<String>,
    pub empty_message: Option<String>, // printed when rows.is_empty()
}

impl Table {
    pub fn empty() -> Table;
    pub fn kv(title: Option<&str>) -> Table;                 // columns = []
    pub fn columns(title: Option<&str>, columns: Vec<Column>) -> Table;
    pub fn pair(&mut self, key: &str, value: impl Into<String>);
    pub fn pair_bytes(&mut self, key: &str, bytes: u64);     // "1.0 GiB"
    pub fn pair_pct(&mut self, key: &str, part: u64, whole: u64); // "118233 (45.10%)"
    pub fn row(&mut self, cells: Vec<String>);
    pub fn note(&mut self, note: impl Into<String>);
    pub fn set_empty_message(&mut self, msg: impl Into<String>);
    /// Rendered per §3.4, no trailing whitespace, ends with '\n'
    /// (or "" when the table is Table::empty()).
    pub fn render(&self, color: bool) -> String;
}

/// IEC units, one decimal, exact bytes below 1024: "0 B", "512 B", "1.0 KiB".
pub fn human_bytes(bytes: u64) -> String;
/// Two-decimal percentage as a bare string: "45.10". whole == 0 => "0.00".
pub fn pct_string(part: u64, whole: u64) -> String;
/// "-" for u64::MAX and 0, decimal otherwise. For block addresses.
pub fn addr_string(addr: u64) -> String;
/// Nanoseconds since epoch -> "YYYY-MM-DDTHH:MM:SSZ" (uses fuse_fs::civil_from_days).
pub fn rfc3339_from_ns(ns: u64) -> String;
/// SystemTime::now() -> RFC3339 UTC string. Only used for the envelope timestamp.
pub fn rfc3339_now() -> String;
/// True when stdout is a TTY and colour is otherwise permitted (§1.4).
pub fn color_allowed(no_color_flag: bool, format_is_json: bool) -> bool;
```

### 5.6 `src/ctl/diag.rs` (Agent 3)

```rust
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity { Error, Warning, Info }   // Ord = emission order (§3.1(6))

impl Severity { pub fn as_str(&self) -> &'static str; }   // "error"|"warning"|"info"

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status { Ok, Warning, Error }

impl Status {
    pub fn as_str(&self) -> &'static str;     // "ok"|"warning"|"error"
    pub fn worst(a: Status, b: Status) -> Status;
    pub fn exit_code(&self) -> i32;           // 0 | 1 | 2
}

pub struct Diagnostic {
    pub code: &'static str,
    pub severity: Severity,
    pub message: String,
    pub hint: Option<String>,
    pub context: JsonValue,      // always an Object, possibly empty
}

impl Diagnostic {
    pub fn new(code: &'static str, severity: Severity, message: impl Into<String>) -> Diagnostic;
    pub fn hint(self, hint: impl Into<String>) -> Diagnostic;
    pub fn ctx(self, key: &str, value: JsonValue) -> Diagnostic;
    pub fn to_json(&self) -> JsonValue;
    pub fn render_text(&self, color: bool) -> String;    // per §3.4, ends with '\n'
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ErrClass { Error, Usage, Busy }     // exit 2 | 3 | 4

pub struct CtlError {
    pub code: &'static str,
    pub class: ErrClass,
    pub message: String,
    pub hint: Option<String>,
    pub context: JsonValue,
}

impl CtlError {
    pub fn new(code: &'static str, message: impl Into<String>) -> CtlError;   // ErrClass::Error
    pub fn usage(code: &'static str, message: impl Into<String>) -> CtlError;
    pub fn busy(code: &'static str, message: impl Into<String>) -> CtlError;
    pub fn hint(self, hint: impl Into<String>) -> CtlError;
    pub fn ctx(self, key: &str, value: JsonValue) -> CtlError;
    pub fn exit_code(&self) -> i32;
    pub fn to_diagnostic(&self) -> Diagnostic;
    pub fn render_text(&self, color: bool) -> String;
}

/// Wrap a library `Result<_, E: Display>` into a CtlError with a code and a
/// contextual prefix: lib(code, "load allocator", e) =>
/// message "load allocator: <e>". The default hint comes from REGISTRY.
pub fn lib<E: std::fmt::Display>(code: &'static str, what: &str, e: E) -> CtlError;

pub struct CodeEntry {
    pub code: &'static str,
    pub severity: Severity,
    pub subsystem: &'static str,
    pub title: &'static str,
    pub hint: &'static str,      // default remediation, "" when none
}

/// Every code of §8, in ascending code order. `diag codes` renders this.
pub const REGISTRY: &[CodeEntry];

pub fn lookup(code: &str) -> Option<&'static CodeEntry>;
```

Every `CtlError`/`Diagnostic` constructed anywhere in `src/ctl/` **must** use a
code that exists in `REGISTRY`. Agent 3 adds a unit test that walks every
constructor site is impossible — instead the test asserts `REGISTRY` is sorted,
has no duplicate codes, and that every code matches `^ENG-[EWI]-\d{4}$` with the
class letter matching its `severity`.

### 5.7 `src/ctl/image.rs` (Agent 3)

```rust
pub struct Image {
    pub path: String,
    pub dev: BlockDevice,
    pub alloc: Allocator,
    pub sb: Superblock,
    pub container_omap: ObjectMap,
    /* private: Option<LockGuard>, read_only: bool */
}

/// Open read-only: no lock is taken. If a live lock exists, emits ENG-W-0901.
pub fn open_ro(ctx: &Ctx, path: &str) -> Result<Image, CtlError>;

/// Open read-write: acquires <path>.lock first (ENG-E-0902 / ErrClass::Busy
/// when held by a live PID). Under ctx.dry_run this behaves like open_ro and
/// takes no lock.
pub fn open_rw(ctx: &Ctx, path: &str) -> Result<Image, CtlError>;

impl Image {
    pub fn is_read_only(&self) -> bool;
    /// VolumeRecord + its omap. name defaults to "root".
    pub fn volume(&self, name: &str) -> Result<(VolumeRecord, ObjectMap), CtlError>;
    /// All volumes, or a synthesised single record in legacy mode.
    pub fn volumes(&self) -> Result<Vec<VolumeRecord>, CtlError>;
    pub fn legacy_single_volume(&self) -> bool;     // sb.volume_catalog_root == 0
    pub fn snapshot_catalog(&self) -> Option<SnapshotCatalog>;   // None when root == 0
    /// Unlock: installs the VEK in the device (volume-wide) or returns it
    /// (per-file). Ok(None) when the volume is not encrypted.
    pub fn unlock(&self, record: &VolumeRecord, pass: Option<&Passphrase>)
        -> Result<Option<Vek>, CtlError>;
    /// The §4.7 commit sequence. `volume_omap` is flushed when Some.
    pub fn commit(&mut self, volume_omap: Option<&mut ObjectMap>) -> Result<(), CtlError>;
    /// Common identity fields for `data` (path, label, version, block geometry).
    pub fn identity_json(&self) -> JsonValue;
    /// Release the lock without committing (used before delegating to a
    /// path-based fuse_fs helper — see §4.6).
    pub fn close(self);
}

pub enum LockState { Unlocked, Held(u32), Stale(u32) }

pub fn lock_path(image_path: &str) -> PathBuf;              // "<image>.lock"
pub fn lock_state(image_path: &str) -> LockState;           // reads PID, kill(pid,0)
pub struct LockGuard { /* private */ }                      // Drop removes the file
pub fn acquire_lock(image_path: &str) -> Result<LockGuard, CtlError>;
```

Lock semantics must be byte-compatible with `fuse_fs::acquire_lock_file`:
file `<image>.lock`, content = decimal PID + `\n`; a lock whose PID no longer
answers `libc::kill(pid, 0)` is stale and may be replaced (emit `ENG-W-0903`).
`LockGuard::drop` removes the file best-effort and never panics. The guard is
also released on `SIGINT`/`SIGTERM`: `open_rw` installs a `ctrlc` handler that
removes the lock and exits **4** (`ENG-E-0011`, `"interrupted"`).

### 5.8 `src/ctl/secret.rs` (Agent 3)

```rust
pub struct Passphrase { /* private: Vec<u8>, zeroed on Drop */ }

impl Passphrase {
    pub fn as_bytes(&self) -> &[u8];
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
// No Debug, no Display, no Clone.

/// Resolve per §1.7 from the flags of this invocation.
/// `prefix` is "" for the normal flags and "old-" for `key rekey`'s old set.
pub fn resolve(ctx: &Ctx, flags: &Flags, prefix: &str, prompt_label: &str)
    -> Result<Option<Passphrase>, CtlError>;

/// Prompt on stderr with echo disabled; restores termios on every path.
pub fn prompt(label: &str) -> Result<Passphrase, CtlError>;

pub fn stdin_is_tty() -> bool;
```

### 5.9 Object modules — the uniform contract (Agents 4–8)

Every object module exposes **exactly** these two public functions and nothing
else public except its own result structs, if any:

```rust
/// Execute one action of this object. `inv.action` is guaranteed to be one of
/// this object's actions (the parser validated it against COMMANDS).
pub fn dispatch(ctx: &Ctx, inv: &Invocation) -> Result<CmdOutput, CtlError>;

/// JSON schema of `data` for one action; None for an unknown action.
pub fn schema(action: &str) -> Option<JsonValue>;
```

Internal per-action functions are private and named `fn <action>(ctx, inv) ->
Result<CmdOutput, CtlError>` (`fn list`, `fn show`, `fn create`, …). `dispatch`
is a `match` over `inv.action` ending in an unreachable-by-construction arm that
returns `CtlError::usage(ENG-E-0003, …)` rather than `unreachable!()`.

Rules every object module obeys:

* Open images only through `image::open_ro` / `open_rw`.
* Never `println!`/`eprintln!` directly — build `CmdOutput` and let `mod.rs`
  render. The single exception is `replication send` writing the raw stream to
  stdout, which uses `std::io::stdout().lock()` and writes bytes only.
* Every library `Err` is converted with `diag::lib(CODE, "what", e)` using the
  subsystem's code range (§8).
* Warnings discovered during execution go through `ctx.warn(...)`; the final
  `CmdOutput.status` is `Status::worst(computed, ctx-derived)` — `mod.rs`
  applies the ctx-derived part, modules set only what they know.
* Mutating actions check `ctx.dry_run` **before** taking the lock and produce
  a plan; destructive actions check `ctx.yes` first of all and return
  `ENG-E-0008` (usage class) when unset.

---

## 6. Exit codes

| Code | Name | Meaning | Emitted when |
|---|---|---|---|
| **0** | `OK` | Success, nothing of concern. | `status: "ok"`. Includes `--dry-run` plans, `--help`, `--version`, `--json-schema`, and empty result sets. |
| **1** | `WARNING` | Command completed; findings need attention. | `status: "warning"`: fsck warnings only, scrub with 0 errors but transient retries, `health status` level 3, `space trim` with unsupported PUNCH_HOLE, snapshot count above the auto-prune limit, online run whose summary is non-`CLEAN` but error-free. |
| **2** | `ERROR` | Command failed, or completed and found errors. | Any `CtlError` of class `Error`; `status: "error"`: fsck Error/Critical findings, scrub checksum errors, failed unlock, I/O failure, corrupt structure, receive failure. |
| **3** | `USAGE` | The invocation was wrong; nothing was attempted. | Unknown object/action/flag, missing/extra target, bad flag value, mutually exclusive flags, missing `--yes` on a destructive command. Nothing on disk was read or written. |
| **4** | `BUSY` | The resource is locked or in use. | `<image>.lock` held by a live PID and a mutating command was requested; a mountpoint already in use by `session mount`; interrupted by a signal while holding the lock. |

Additional binding rules:

6.1 Exit code is a pure function of the emitted envelope: `status: ok` ⇒ 0,
`warning` ⇒ 1, `error` ⇒ 2, unless the failure was a `CtlError` of class
`Usage` (3) or `Busy` (4). There is no other source of exit codes.

6.2 A command that produces no rows is **not** a warning (exit 0).

6.3 An operation refused for safety (destructive without `--yes`, mounted image)
is usage (3) or busy (4) respectively, **never** 2 — operators script on that
distinction.

6.4 Status derivation for the online (`session`) commands: parse the status
string returned by the virtual xattr. `complete: CLEAN` ⇒ ok;
`complete: N error(s), M warning(s)` ⇒ error when N > 0, warning when N == 0
and M > 0; `error: …` ⇒ error; anything else (`idle`, `running …`) ⇒ ok with
`data.state` reporting the raw string.

---

## 7. Behavioural requirements

7.1 **Idempotent reads.** Every RO command may be run against a mounted image;
it must never write, never take a lock, never create a scrub sidecar (except
`health scrub`, which documents its sidecar in `data.sidecar_path`).

7.2 **Consistency caveat.** When an RO command runs while the lock is live, it
adds `ENG-W-0901` and sets `data.consistency: "point-in-time-unstable"`;
otherwise `data.consistency: "stable"`.

7.3 **No partial commits.** A mutating command either completes its `commit()`
or leaves the image at the previous checkpoint. On an error after mutation but
before commit, drop the `Image` without committing and report `ENG-E-0012`
(`"aborted before commit; image unchanged at checkpoint <seq>"`).

7.4 **Large listings.** `snapshot list`, `volume list`, `snapshot diff`,
`space defrag --analyze` cap text output at 200 rows and add a note
(`note: 812 more rows; use --format json for the full set`). JSON is never
truncated. `health check` caps findings by `--findings` in **both** formats and
reports `findings_truncated: true` plus the total count.

7.5 **Progress.** Long operations (`health check`, `health scrub`,
`space defrag`, `space usage --by snapshot`, `replication send/receive`) print
progress to **stderr** only, only when `!quiet` and stderr is a TTY, as a single
rewritten line using `\r`, cleared with `\r\x1b[K` before the final output.
Never to stdout, never in `--quiet`, never when stderr is not a TTY.

7.6 **Binary payload mode.** When `replication send` writes to stdout (no
`--output`), the envelope/table is written to **stderr** instead, and
`data.output` is `"stdout"`. Exit codes are unaffected.

7.7 **`--json-schema`** prints `schema_envelope(command, module::schema(action))`
and exits 0 without touching the image. With no object/action it prints the
envelope schema plus the list of commands.

7.8 **Signals.** `SIGINT` during a mutating command: release the lock, print
`ENG-E-0011`, exit 4. During a read-only command: exit 4 with the same code.
`session mount` keeps `fuse_fs`'s own handling (it owns its lock).

7.9 **Locale/TZ independence.** All timestamps are UTC computed from the raw
nanosecond value via `fuse_fs::civil_from_days`; `TZ` and locale environment
variables are ignored.

---

## 8. Diagnostic code registry

Format: `ENG-<CLASS>-<NNNN>`, class ∈ `E` (error), `W` (warning), `I` (info),
`NNNN` a zero-padded 4-digit number. A code is permanent: numbers are never
reused or re-meaned; a retired code stays in `REGISTRY` marked `(retired)` in
its title. The number space is partitioned by subsystem:

| Range | Subsystem |
|---|---|
| 0000–0099 | global / CLI / usage / internal |
| 0100–0199 | container, superblock, checkpoint, image layout |
| 0200–0299 | volume, quota, reserve |
| 0300–0399 | snapshot |
| 0400–0499 | health: fsck, scrub, integrity |
| 0500–0599 | space: allocator, defrag, trim |
| 0600–0699 | file: path, clone, compression |
| 0700–0799 | replication: send/receive streams |
| 0800–0899 | key: crypto, keybag, passphrase |
| 0900–0999 | session: lock, mount, virtual xattr |
| 1000–1099 | diag: bundle, collect |

### 8.1 Initial registry (complete for v1.0.0)

**Global (0000–0099)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0001 | error | no command given | run `engramctl --help` for the command list |
| ENG-E-0002 | error | internal error | rerun with `--verbose` and report the output |
| ENG-E-0003 | error | unknown object or action | run `engramctl help` for valid objects |
| ENG-E-0004 | error | invalid flag or flag value | run `engramctl <object> <action> --help` |
| ENG-E-0005 | error | missing required argument | see the command's usage line |
| ENG-E-0006 | error | mutually exclusive or duplicated flags | remove one of the conflicting flags |
| ENG-E-0007 | error | flag not applicable to this command | drop the flag; it applies to mutating commands only |
| ENG-E-0008 | error | destructive command requires --yes | rerun with `--yes`, or with `--dry-run` to preview |
| ENG-E-0009 | error | unknown diagnostic code | run `engramctl diag codes` for the registry |
| ENG-E-0010 | error | too many positional arguments | check the target order in `--help` |
| ENG-E-0011 | error | interrupted | the image is unchanged; rerun when ready |
| ENG-E-0012 | error | aborted before commit | the image is unchanged at the last checkpoint |
| ENG-W-0001 | warning | output truncated for text rendering | use `--format json` for the full result |
| ENG-I-0001 | info | command completed with no results | — |
| ENG-I-0002 | info | verbose tracing enabled | — |
| ENG-I-0003 | info | legacy single-volume image | reformat with the current mkfs to gain multi-volume support |
| ENG-I-0004 | info | dry run — no changes were written | rerun without `--dry-run` to apply |

**Container / checkpoint (0100–0199)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0100 | error | cannot open image | check the path and permissions |
| ENG-E-0101 | error | invalid image size | minimum is 4096 blocks (16 MiB) |
| ENG-E-0102 | error | refusing to overwrite existing path | pass `--force --yes` to replace it |
| ENG-E-0103 | error | label too long | maximum 255 bytes |
| ENG-E-0104 | error | checkpoint recovery failed | run `engramctl checkpoint list` to inspect the ring |
| ENG-E-0105 | error | checkpoint sequence not found | pick a sequence from `engramctl checkpoint list` |
| ENG-E-0106 | error | checkpoint commit failed | the image is unchanged; check free space and permissions |
| ENG-E-0107 | error | mkfs failed | check free space on the backing filesystem |
| ENG-E-0108 | error | superblock layout invalid | image is not an ENGRAM container or is corrupt |
| ENG-W-0101 | warning | image sub-version newer than this build | upgrade engramctl before writing to this image |
| ENG-W-0102 | warning | rollback reclaimed orphan blocks | expected after a crash; run `health check` to confirm |
| ENG-I-0101 | info | container created | — |

**Volume (0200–0299)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0200 | error | volume not found | run `engramctl volume list <image>` |
| ENG-E-0201 | error | volume already exists | choose another name |
| ENG-E-0202 | error | image has no volume catalog | legacy single-volume image; reformat to use volumes |
| ENG-E-0203 | error | volume delete refused | the volume must be empty and must not be the last one |
| ENG-E-0204 | error | quota or reserve update failed | reserve total may not exceed the container size |
| ENG-E-0205 | error | volume create failed | check free space and the reserve budget |
| ENG-W-0201 | warning | volume is over quota | raise the quota or free space in the volume |
| ENG-W-0202 | warning | reserves exceed 90% of the container | lower a reserve to keep headroom |

**Snapshot (0300–0399)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0300 | error | snapshot not found | run `engramctl snapshot list <image>` |
| ENG-E-0301 | error | reserved snapshot name | names beginning with `_` are internal |
| ENG-E-0302 | error | snapshot already exists | choose another name |
| ENG-E-0303 | error | image has no snapshots | create one with `engramctl snapshot create` |
| ENG-E-0304 | error | snapshot create failed | check free space and run `health check` |
| ENG-E-0305 | error | snapshot delete failed | run `health check` before retrying |
| ENG-E-0306 | error | snapshot diff failed | one of the snapshots is unreadable |
| ENG-E-0307 | error | restore failed | check that the destination parent exists |
| ENG-W-0301 | warning | internal snapshot present | an online fsck may have been interrupted; delete it if idle |
| ENG-W-0302 | warning | snapshot count above the auto-prune limit | delete snapshots you no longer need |
| ENG-I-0301 | info | snapshot is metadata-only | creation cost is near zero by design |

**Health (0400–0499)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0400 | error | filesystem check found errors | run `engramctl health repair <image> --dry-run` |
| ENG-E-0401 | error | scrub found checksum errors | restore affected files from a snapshot or backup |
| ENG-E-0402 | error | repair failed | do not mount; capture `engramctl diag bundle` output |
| ENG-E-0403 | error | scrub state sidecar unreadable | rerun with `--reset` to start a fresh scrub |
| ENG-E-0404 | error | repair left errors behind | capture a diag bundle; manual recovery may be required |
| ENG-W-0400 | warning | filesystem check found warnings | review the findings list |
| ENG-W-0401 | warning | use-after-free detected; not auto-repairable | restore from a snapshot; structural corruption |
| ENG-W-0402 | warning | inodes without checksums (pre-v4 format) | rewriting the files migrates them |
| ENG-W-0403 | warning | integrity level is ScrubRecommended | run `engramctl health scrub <image> --full` |
| ENG-W-0404 | warning | scrub transient retries occurred | the backing device may be degrading |
| ENG-I-0401 | info | check clean | — |
| ENG-I-0402 | info | scrub resumed from saved state | — |

**Space (0500–0599)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0500 | error | allocator load failed | the bitmap or refcount tree is unreadable |
| ENG-E-0501 | error | defrag failed | run `health check` before retrying |
| ENG-E-0502 | error | trim failed | check backing filesystem support and permissions |
| ENG-W-0500 | warning | free space below 10% | delete snapshots or grow the container |
| ENG-W-0501 | warning | fragmentation above threshold | run `engramctl space defrag <image> --yes` |
| ENG-W-0502 | warning | backing filesystem does not support PUNCH_HOLE | trim is a no-op here; no space is reclaimed |
| ENG-W-0503 | warning | defrag skipped compressed or small files | expected: files under 16 blocks are not defragmented |
| ENG-I-0501 | info | no fragmented files found | — |

**File (0600–0699)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0600 | error | path not found in volume | check the path with `engramctl file list` |
| ENG-E-0601 | error | path must be absolute | prefix the path with `/` |
| ENG-E-0602 | error | clone failed | check free space for metadata |
| ENG-E-0603 | error | destination already exists | choose another destination name |
| ENG-E-0604 | error | compression failed | the file may already be compressed |
| ENG-E-0605 | error | decompression failed | run `health check`; the block table may be damaged |
| ENG-E-0606 | error | cross-volume move failed | files and symlinks only; directories are unsupported |
| ENG-E-0607 | error | invalid volume:path specification | use the form `volume:/path` |
| ENG-W-0601 | warning | file is not compressible | left uncompressed by design |
| ENG-W-0602 | warning | clone shares blocks with snapshots | deleting the source will not free space |
| ENG-I-0601 | info | clone consumed no data blocks | — |

**Replication (0700–0799)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0700 | error | stream header invalid | the input is not an ENGRAM send stream |
| ENG-E-0701 | error | unsupported stream version | upgrade engramctl on the receiving side |
| ENG-E-0702 | error | stream checksum mismatch | the stream is truncated or corrupted; resend |
| ENG-E-0703 | error | send failed | run `health check` on the source image |
| ENG-E-0704 | error | receive failed | the destination image is unchanged |
| ENG-E-0705 | error | base snapshot not found on the source | send a full stream instead |
| ENG-W-0701 | warning | receiving into a non-empty volume | incremental streams require the matching parent state |
| ENG-I-0701 | info | stream written to stdout | — |

**Key (0800–0899)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0800 | error | volume is not encrypted | nothing to do |
| ENG-E-0801 | error | keybag unreadable | the keybag block is corrupt; restore from backup |
| ENG-E-0802 | error | passphrase required | supply `--passphrase-file`, `--passphrase-fd` or `--passphrase-env` |
| ENG-E-0803 | error | passphrase rejected | verify the passphrase, or use a recovery key if one was added |
| ENG-E-0804 | error | rekey failed | the old keybag is intact; retry |
| ENG-E-0805 | error | passphrase source unreadable | check the file path, fd or variable name |
| ENG-E-0806 | error | key slot operation refused | run `key slots` to see slot states and indices |
| ENG-E-0807 | error | keybag header rejected | the on-disk keybag pair is unchanged |
| ENG-W-0801 | warning | passphrase given on the command line | use `--passphrase-file` or `--passphrase-fd` instead |
| ENG-W-0802 | warning | terminal echo could not be disabled | run non-interactively with `--passphrase-file` |
| ENG-W-0803 | warning | recovery key shown once; it is not stored anywhere | write it down now; losing it and every passphrase seals the volume |
| ENG-W-0804 | warning | keybag older than the container watermark was imported | credentials revoked after the backup open the volume again; rekey now |
| ENG-I-0801 | info | data unchanged by rekey; same VEK | — |

**Session (0900–0999)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-0900 | error | mountpoint not accessible | check the path and that the filesystem is mounted |
| ENG-E-0901 | error | not an ENGRAM mountpoint | the virtual control xattr is absent |
| ENG-E-0902 | error | image is mounted read-write | unmount first (`engramctl session unmount <mountpoint>`) |
| ENG-E-0903 | error | mount failed | check FUSE availability and the mountpoint |
| ENG-E-0904 | error | fusermount not found | unmount manually with `umount <mountpoint>` |
| ENG-E-0905 | error | timed out waiting for the online operation | poll with `engramctl session status <mountpoint>` |
| ENG-E-0906 | error | online operation reported an error | see `data.state` for the reported message |
| ENG-E-0907 | error | control xattr write rejected | the control interface exists on the mount root only |
| ENG-W-0901 | warning | image is mounted; results are point-in-time | unmount for a stable result |
| ENG-W-0902 | warning | an online operation is already running | wait for it to finish |
| ENG-W-0903 | warning | stale lock file removed | the previous holder is no longer running |
| ENG-I-0901 | info | online operation triggered | — |
| ENG-I-0902 | info | flag has no effect for read-only mounts | — |

**Diag (1000–1099)**

| Code | Sev | Title | Default hint |
|---|---|---|---|
| ENG-E-1000 | error | bundle output path unusable | choose an empty or new directory |
| ENG-E-1001 | error | bundle directory not empty | pass `--yes` to write into it anyway |
| ENG-E-1002 | error | bundle write failed | check free space and permissions on the target |
| ENG-W-1001 | warning | bundle collected with errors | some sections are missing; see `sections_failed` |
| ENG-I-1001 | info | bundle written | — |

---

## 9. Safety interfaces

### 9.1 The `<image>.lock` sidecar (offline paths)

* Path: `format!("{}.lock", image_path)` — identical to `fuse_fs`.
* Content: decimal PID + `\n`.
* `lock_state()`: file absent ⇒ `Unlocked`; PID parses and `libc::kill(pid, 0)
  == 0` ⇒ `Held(pid)`; otherwise ⇒ `Stale(pid)`.
* `open_rw`: `Held` ⇒ `CtlError::busy(ENG-E-0902, …)` exit **4**, with the PID
  in `context.pid`. `Stale` ⇒ remove, warn `ENG-W-0903`, take the lock.
* `open_ro`: `Held` ⇒ warn `ENG-W-0901`, continue; never removes a lock.
* The guard is dropped (file removed) on every exit path: success, error,
  signal. Under `--dry-run` no lock is created at all.
* `session mount` does **not** take engramctl's lock — `fuse_fs` acquires its
  own inside `mount_readwrite_with_prune`. Do not double-lock.

### 9.2 Virtual xattr control interface (live mounts)

Verified protocol (`src/fuse_fs.rs`):

| xattr | Direction | Values |
|---|---|---|
| `engram.fsck_trigger` | `setxattr` on **mount root only** | `"verify"`, `"verify --scrub"` |
| `engram.fsck_status` | `getxattr` on mount root | `idle`, `snapshotting`, `verifying: <phase>`, `scrubbing`, `complete: <summary>`, `error: <msg>` |
| `engram.defrag_trigger` | `setxattr` on mount root only | `"analyze"`, `"run"`, `"run --threshold N"` |
| `engram.defrag_status` | `getxattr` on mount root | `idle`, `analyzing`, `running: X/Y`, `complete: <summary>`, `error: <msg>` |
| `engram.shared_blocks` | `getxattr` on any file | decimal count of blocks with refcount > 1 |

Implementation rules:

* Address the root as `<mountpoint>/.` (append `/.`, or `.` when the path
  already ends in `/`) — exactly as `main.rs::run_defrag_online` does; the
  trailing `/.` is what makes the FUSE layer resolve the root inode.
* Use `libc::setxattr` / `libc::getxattr` with `CString` paths; a
  `NUL` inside the path is `ENG-E-0900`.
* `getxattr` buffer: 4096 bytes; a negative return is
  `std::io::Error::last_os_error()`; `ENODATA`/`ENOATTR` ⇒ `ENG-E-0901`
  (not an ENGRAM mountpoint); `EPERM` ⇒ `ENG-E-0907` (trigger on a non-root
  inode).
* Triggering is asynchronous: the FUSE handler starts the work and returns.
  `--wait` polls `*_status` and never re-triggers.
* Writing any `engram.*` xattr other than the two triggers is forbidden by the
  filesystem — engramctl must not attempt it.
* engramctl never writes to a mounted filesystem through normal file I/O.

---

## 10. Worked output examples (normative)

### 10.1 `engramctl volume list /srv/main.img`

```
3 volumes

  ID  NAME        USED_BLOCKS  QUOTA_BLOCKS  RESERVE_BLOCKS  ENCRYPTION  OMAP_ROOT
   1  root              98234             0               0  none               71
   2  archive           20001        131072            4096  per-file          904
   3  scratch               0         65536               0  none                -
```

### 10.2 `engramctl volume list /srv/main.img --format json`

```json
{
  "engramctl": "1",
  "command": "volume list",
  "status": "ok",
  "timestamp": "2026-08-01T14:22:31Z",
  "data": {
    "image": "/srv/main.img",
    "consistency": "stable",
    "legacy_single_volume": false,
    "volume_count": 3,
    "volumes": [
      {
        "volume_id": 1,
        "name": "root",
        "used_blocks": 98234,
        "used_bytes": 402446336,
        "used_human": "383.8 MiB",
        "quota_blocks": 0,
        "reserve_blocks": 0,
        "encryption_mode": "none",
        "encrypted": false,
        "keybag_block": 0,
        "omap_root": 71,
        "inode_tree_root": 88,
        "next_inode_id": 4412,
        "created_at": "2026-02-09T01:23:04Z",
        "created_at_ns": 1770600184000000000,
        "modified_at": "2026-08-01T09:02:55Z",
        "modified_at_ns": 1785920575000000000
      }
    ]
  },
  "diagnostics": []
}
```

### 10.3 `engramctl health check /srv/main.img` (with findings)

```
Health check: /srv/main.img
  verdict               ERROR
  inodes_checked        4411
  nodes_checked         1290
  data_blocks_counted   98234
  refcount_mismatches   2
  bitmap_errors         0
  metadata_nodes_verified 1290
  inode_checksums_verified 4411
  inode_checksums_missing  0
  findings              3 (2 error, 1 warning)

  SEVERITY  CATEGORY   MESSAGE
  error     refcount   block 88123: on-disk rc=1, computed rc=2
  error     refcount   block 88124: on-disk rc=1, computed rc=2
  warning   fragment   inode 3312 has 41 extents for 96 blocks
```

stderr:

```
ENG-E-0400  error    filesystem check found errors
            hint: run `engramctl health repair /srv/main.img --dry-run`
```

exit code: **2**.

### 10.4 `engramctl space trim /srv/main.img --dry-run --format json` (extract)

```json
  "data": {
    "image": "/srv/main.img",
    "dry_run": true,
    "planned": {
      "blocks_trimmed": 143911,
      "runs_punched": 88,
      "reclaimed_bytes": 589459456,
      "reclaimed_human": "562.2 MiB"
    },
    "punch_hole_supported": true
  }
```

---

## 11. Testing requirements

11.1 Each module ships `#[cfg(test)] #[path = "<module>_test.rs"] mod tests;`.
Minimum coverage per agent:

* **args.rs**: every parse error path (unknown object/action/flag, missing
  value, duplicate flag, `=` form, `--`, extra positional, quiet+verbose,
  compact without json, dry-run on RO command); `--help`/`--version`/schema
  short-circuits; blocks/bytes suffix parsing including overflow.
* **json.rs**: escaping (quotes, backslash, control chars, non-ASCII pass-through),
  pretty vs compact byte-exactness, key order preservation, `push_bytes` and
  `push_time` shapes, envelope shape for ok/warning/error.
* **table.rs**: column width and alignment, empty table message, `human_bytes`
  boundaries (0, 1023, 1024, 1048575, u64::MAX), `pct_string` with zero
  denominator, `rfc3339_from_ns` against known epochs (0, 1000000000,
  1785920575000000000), no trailing whitespace on any rendered line.
* **diag.rs**: `REGISTRY` sorted, unique, regex-shaped, class letter matches
  severity; `CtlError` exit-code mapping for all three classes.
* **image.rs**: lock acquire/release, stale-lock takeover (write a dead PID),
  busy detection with a live PID (use `std::process::id()`), guard removal on
  drop; open_ro on a `tempfile`-built image.
* **Object modules**: at least one end-to-end test per action against an image
  built in a `TempDir` with `fuse_fs::mkfs`, asserting (a) exit-code-relevant
  `Status`, (b) presence of the documented `data` keys, (c) `fsck` remains
  clean after every mutating action.

11.2 A cross-cutting integration test lives in `tests/engramctl.rs` (Agent 1):
for every entry in `args::COMMANDS`, assert `--help` and `--json-schema`
succeed, and that `mod::schema(action)` is `Some`. This is the anti-drift test.

11.3 No test may leave files outside its `TempDir`, including `.lock` and scrub
sidecars.

---

## 12. Work packages

| Agent | Files | Depends on |
|---|---|---|
| 1 | `src/lib.rs` line, `src/bin/engramctl.rs`, `ctl/mod.rs`, `ctl/args.rs`, `tests/engramctl.rs` | 2, 3 (types only) |
| 2 | `ctl/json.rs`, `ctl/table.rs` | — |
| 3 | `ctl/diag.rs`, `ctl/image.rs`, `ctl/secret.rs` | 2 |
| 4 | `ctl/container.rs`, `ctl/checkpoint.rs` | 1, 2, 3 |
| 5 | `ctl/volume.rs`, `ctl/file.rs` | 1, 2, 3 |
| 6 | `ctl/snapshot.rs`, `ctl/replication.rs` | 1, 2, 3 |
| 7 | `ctl/health.rs`, `ctl/space.rs` | 1, 2, 3 |
| 8 | `ctl/key.rs`, `ctl/session.rs`, `ctl/bundle.rs` | 1, 2, 3 |

Integration order: 2 → 3 → 1 → (4–8 in parallel). Agents 4–8 code against the
signatures in §5 without waiting for the implementations; the signatures are
frozen by this document.

**Definition of done for every agent:** `cargo build` and `cargo test` clean
with zero warnings; every command the agent owns supports `--format text`,
`--format json`, `--json-schema`, `--help`; every mutating command supports
`--dry-run`; every destructive command refuses without `--yes`; every error
path returns a registered `ENG-*` code with a hint; no `unwrap`/`expect`/
`panic!` in the agent's files.
