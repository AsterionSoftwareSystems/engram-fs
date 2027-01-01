# engramctl — operator manual

`engramctl` is the operator interface to an ENGRAM-fs container. It inspects,
verifies, repairs, snapshots, replicates and mounts images, and it renders every
result either as an aligned text block or as a stable JSON envelope suitable for
scripting.

This manual documents the shipped binary. The binding design document is
[`ENGRAMCTL-SPEC.md`](ENGRAMCTL-SPEC.md); where this manual and the spec differ,
the spec is the contract and this file is the field guide.

* Tool version: spec `1.0.0`, envelope `1`, crate `engram-fs` 0.7.0
* On-disk: superblock version 8, sub-version `8h`, stream format 1
* Every output example below was captured from the real binary.

---

## Contents

1. [Synopsis](#1-synopsis)
2. [Global flags](#2-global-flags)
3. [Exit codes](#3-exit-codes)
4. [Safety model](#4-safety-model)
5. [Command reference](#5-command-reference)
6. [JSON envelope schema](#6-json-envelope-schema)
7. [Diagnostic registry](#7-diagnostic-registry)
8. [Operational runbooks](#8-operational-runbooks)

---

## 1. Synopsis

```
engramctl [global-flags] <object> <action> [targets...] [command-flags]
engramctl --help | --version | --json-schema [<object> [<action>]]
engramctl help [<object> [<action>]]
```

```
$ engramctl --help
engramctl <object> <action> [targets] [flags]

ENGRAM-fs operator interface.

Objects:
  checkpoint   transaction boundary control
  container    the image as a whole
  diag         support data and the diagnostic registry
  file         objects inside a volume
  health       verification and repair
  key          encryption administration
  replication  send and receive snapshot streams
  session      live mounted filesystem
  snapshot     point-in-time volume state
  space        capacity and layout
  volume       volumes inside the container
```

Rules that hold everywhere:

* stdout carries the payload, stderr carries the narration and the diagnostics.
  In `--format json` the diagnostics move inside the envelope on stdout.
* There is no abbreviation and no prefix matching. One spelling per concept.
* `--flag value` and `--flag=value` are equivalent. `--` ends flag parsing.
* Output is ASCII, LF-terminated, free of trailing whitespace, locale- and
  TZ-independent. All timestamps are UTC, RFC3339, second precision.
* Same image plus same command produces byte-identical output.

---

## 2. Global flags

| Flag | Argument | Meaning |
|---|---|---|
| `--format` | `text` \| `json` | Output rendering. Default `text`. |
| `--compact` | — | JSON on one line. Requires `--format json`. |
| `--no-color` | — | Never emit ANSI colour. |
| `--quiet` | — | Suppress stderr narration. Never changes stdout. |
| `--verbose` | — | Extra stderr narration plus `ENG-I-*` diagnostics. |
| `--json-schema` | — | Print the schema of this command and exit 0. |
| `--yes` | — | Confirm a destructive command. |
| `--dry-run` | — | Plan only; mutate nothing. |
| `--help`, `-h` | — | Command help, exit 0. |
| `--version` | — | Version envelope, exit 0. |

Colour is used only for the severity token of a diagnostic and for the verdict
word, and only when stdout is a TTY, `TERM` is set and not `dumb`, `NO_COLOR` is
unset, and the format is text.

Mutually exclusive combinations are usage errors (exit 3):
`--quiet --verbose` (`ENG-E-0006`), `--compact` without `--format json`
(`ENG-E-0006`), `--dry-run` on a read-only command (`ENG-E-0007`).

### Passphrases

Resolution order, first match wins:

1. `--passphrase-file <path>` — file content, one trailing newline stripped.
2. `--passphrase-fd <n>` — read to EOF from that descriptor.
3. `--passphrase-env <VAR>` — environment variable.
4. `--passphrase <value>` — accepted, warns `ENG-W-0801` (visible in `ps`).
5. Interactive prompt on stderr with terminal echo disabled.
6. Otherwise `ENG-E-0802`, exit 2.

A passphrase never appears in `data`, in a diagnostic, in a log line or in an
error message.

---

## 3. Exit codes

| Code | Name | Meaning |
|---|---|---|
| 0 | `OK` | Success. Includes dry-run plans, empty result sets, `--help`. |
| 1 | `WARNING` | Completed, findings need attention (fsck warnings, `ScrubRecommended`, unsupported PUNCH_HOLE, results read from a mounted image). |
| 2 | `ERROR` | Failed, or completed and found errors (fsck errors, checksum errors, failed unlock, I/O failure). |
| 3 | `USAGE` | The invocation was wrong. **Nothing on disk was read or written.** Includes a destructive command without `--yes`. |
| 4 | `BUSY` | The image lock is held by a live process, or the run was interrupted while holding the lock. |

The exit code is a pure function of the emitted envelope: `status: ok` ⇒ 0,
`warning` ⇒ 1, `error` ⇒ 2 — unless the failure was a usage error (3) or a busy
error (4). Scripts can rely on the 3-vs-4-vs-2 distinction: 3 means "I typed it
wrong", 4 means "come back later", 2 means "the filesystem has a problem".

```
$ engramctl snapshot delete /srv/main.img nightly-01
ENG-E-0008  error    'snapshot delete' is destructive and requires --yes
            hint: rerun with --yes, or with --dry-run to preview: engramctl snapshot delete <IMAGE> <NAME> --yes
$ echo $?
3
```

---

## 4. Safety model

### The `<image>.lock` sidecar

A mounted or otherwise busy image is never mutated by an offline command. The
lock file is `<image>.lock` and contains the holder's decimal PID; it is
byte-compatible with the lock `engram-fs mount` takes.

* Mutating command, lock held by a live PID ⇒ `ENG-E-0902`, exit **4**.
* Mutating command, lock held by a dead PID ⇒ the stale lock is removed,
  `ENG-W-0903` is emitted, and the command proceeds.
* Read-only command, lock held ⇒ `ENG-W-0901`, `data.consistency` becomes
  `"point-in-time-unstable"`, the command still answers, exit 1.
* `--dry-run` never creates a lock.
* The guard is released on success, on error and on `SIGINT`/`SIGTERM`
  (`ENG-E-0011`, exit 4).

```
$ engramctl volume create /srv/main.img scratch          # image is mounted
ENG-E-0902  error    image is locked by live PID 1147167
            hint: unmount first (`engramctl session unmount <mountpoint>`)
$ echo $?
4
```

### Destructive commands

These refuse to act without `--yes`: `container create` (overwriting),
`volume delete`, `snapshot delete`, `health repair`, `checkpoint rollback`,
`key rekey`, `replication receive`, `file decompress`, `space defrag` (without
`--analyze`), `space trim`, `session unmount`.

`--dry-run` overrides the requirement — planning is never destructive.

### Read-only guarantees

Read-only commands never write to the image, never take a lock and never create
a sidecar. The single documented exception is `health scrub`, which maintains
`<image>.scrub` and reports its path in `data.sidecar_path`.

---

## 5. Command reference

Notation: `<x>` required, `[x]` optional. **RO** read-only, **M** mutating,
**D** destructive (requires `--yes`). `PASS` is the passphrase flag group,
`VOL` is `--volume <name>` (default `root`).

### 5.1 `container`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `container create` | `<IMAGE>` | `--blocks <n>` \| `--size <size>`, `--encrypt {none,volume,per-file}`, PASS, `--label <text>`, `--force` | M, D |
| `container show` | `<IMAGE>` | PASS | RO |
| `container label` | `<IMAGE>` `[TEXT]` | — | RO / M |
| `container verify-layout` | `<IMAGE>` | — | RO |

```
$ engramctl container create /srv/new.img --size 32MiB --yes
Container: /srv/new.img
  block_count       8192
  total_size        32.0 MiB
  encryption_mode   none
  label             -
  replace_existing  no
ENG-I-0101  info     created container '/srv/new.img'
```

`--size` accepts `4096`, `512MiB`, `1G` (case-insensitive, `i` and `B`
optional) and converts to blocks by flooring `size / 4096`; the minimum is 4096
blocks (16 MiB), below which the command reports `ENG-E-0101`. Exactly one of
`--blocks` / `--size` must be given. An existing path is only replaced with
`--force --yes` (`ENG-E-0102`).

```
$ engramctl container show /srv/main.img
Container: /srv/main.img
  label                  prod-01
  version                8h
  block_size_bytes       4096
  block_count            20000
  total_size             78.1 MiB
  used_blocks            104 (0.52%)
  free_blocks            19896
  checkpoint_seq         7
  volume_count           2
  snapshot_count         1
  integrity_level        normal
  sampling_factor        64
  shared_block_count     11
  trim_queue_length      0
  punch_hole_supported   yes
  consistency            stable
  bitmap_start           64
  bitmap_block_count     1
  refcount_start         66
  refcount_block_count   20
  cib_start              65
  cib_block_count        1
  cab_start              0
  cab_block_count        0
  container_omap_root    134
  volume_catalog_root    2
  snapshot_catalog_root  3
  refcount_tree_root     86
  checksum_tree_root     -
```

`container verify-layout` is the cheap "is this even an ENGRAM image" probe: it
validates superblock geometry and the checkpoint ring without walking a tree.

```
$ engramctl container verify-layout /srv/new.img
Layout: /srv/new.img
  verdict                 CLEAN
  block_size_bytes        4096
  block_count             8192
  device_blocks           8192
  checkpoint_ring_blocks  64
  checkpoint_slots_valid  1
  checkpoint_seq          1
  bitmap_start            64
  bitmap_block_count      1
  refcount_start          66
  refcount_block_count    8
  cib_start               65
  cib_block_count         1
  cab_start               0
  cab_block_count         0
  checks_passed           9/9
```

`container label` with no text prints the current label; with text (max 255
bytes, `ENG-E-0103` beyond) it sets and commits it.

### 5.2 `checkpoint`

| Command | Targets | Kind |
|---|---|---|
| `checkpoint list` | `<IMAGE>` | RO |
| `checkpoint show` | `<IMAGE>` | RO |
| `checkpoint rollback` | `<IMAGE>` `<SEQ>` | M, D |

```
$ engramctl checkpoint list /srv/main.img
7 checkpoints

  SLOT  SEQ  ACTIVE
     1    1  -
     2    2  -
     3    3  -
     4    4  -
     5    5  -
     6    6  -
     7    7  yes
```

`checkpoint show` reports the checkpoint the image would recover to, plus the
superblock roots it carries. `checkpoint rollback` rewinds to a sequence from
the ring, bumps the sequence number past the previous maximum, reloads the
allocator and runs orphan recovery:

```
$ engramctl checkpoint rollback /srv/main.img 20 --yes
Checkpoint rollback: /srv/main.img
  target_seq         20
  target_slot        20
  previous_seq       34
  new_seq            35
  orphans_reclaimed  14
  reclaimed          56.0 KiB
ENG-W-0102  warning  rollback reclaimed 14 orphan block(s)
            hint: expected after a crash; run `health check` to confirm
```

An unknown sequence is `ENG-E-0105`, exit 2. **Always run `health check` after a
rollback** — see [runbook 8.6](#86-disaster-recovery).

### 5.3 `volume`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `volume list` | `<IMAGE>` | — | RO |
| `volume show` | `<IMAGE>` `<NAME>` | — | RO |
| `volume create` | `<IMAGE>` `<NAME>` | `--quota`, `--reserve` | M |
| `volume delete` | `<IMAGE>` `<NAME>` | — | M, D |
| `volume rename` | `<IMAGE>` `<OLD>` `<NEW>` | — | M |
| `volume set` | `<IMAGE>` `<NAME>` | `--quota`, `--reserve` | M |

```
$ engramctl volume list /srv/main.img
2 volumes

  ID  NAME  USED_BLOCKS  QUOTA_BLOCKS  RESERVE_BLOCKS  ENCRYPTION  OMAP_ROOT
   1  root            6             0               0  none              124
   2  data            0             0               0  none              130
```

```
$ engramctl volume show /srv/main.img root
Volume: root
  image                 /srv/main.img
  volume_id             1
  name                  root
  used_blocks           6
  used_size             24.0 KiB
  quota_blocks          -
  reserve_blocks        0
  free_in_quota_blocks  19896
  encryption_mode       none
  encrypted             false
  keybag_block          -
  omap_root             124
  inode_tree_root       1
  next_inode_id         69
  next_oid              5
  created_at            2026-08-01T19:01:33Z
  modified_at           2026-08-01T19:01:33Z
  consistency           stable
```

`--quota` and `--reserve` accept a bare integer (blocks) or a size suffix
(`--quota 1G` ⇒ 262144 blocks). `0` means unlimited quota / no reserve.
`volume set` with neither flag is `ENG-E-0005`. `volume delete` refuses the last
remaining volume and any non-empty volume (`ENG-E-0203`).

### 5.4 `snapshot`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `snapshot list` | `<IMAGE>` | VOL | RO |
| `snapshot show` | `<IMAGE>` `<NAME>` | — | RO |
| `snapshot create` | `<IMAGE>` `<NAME>` | VOL | M |
| `snapshot delete` | `<IMAGE>` `<NAME>` | — | M, D |
| `snapshot space` | `<IMAGE>` `<NAME>` | — | RO |
| `snapshot diff` | `<IMAGE>` | `--from`, `--to`, PASS | RO |
| `snapshot history` | `<IMAGE>` `[PATH]` | PASS | RO |
| `snapshot restore` | `<IMAGE>` `<SNAP_PATH>` `<DEST_PATH>` | `--snapshot`, PASS | M |

```
$ engramctl snapshot create /srv/main.img nightly-01
Snapshot created: nightly-01
  volume       root
  volume_id    1
  created_at   2026-08-01T19:02:19Z
  used_blocks  6
  omap_root    124
ENG-I-0301  info     snapshot is metadata-only
```

```
$ engramctl snapshot list /srv/main.img
1 snapshot

  NAME        VOLUME_ID  CREATED               USED_BLOCKS  OMAP_ROOT  INTERNAL
  nightly-01          1  2026-08-01T19:01:33Z            6        124  no
```

Names beginning with `_` are reserved for internal use (`_fsck-*`); creating one
is `ENG-E-0301`. Existing internal snapshots are listed and marked
`INTERNAL yes`, with `ENG-W-0301` — an interrupted online fsck leaves one behind.

```
$ engramctl snapshot diff /srv/main.img --from nightly-01 --to live
2 changes

  CHANGE    INODE_TYPE  NAME           INODE_ID  OLD_SIZE  NEW_SIZE
  modified  directory   /docs                67       0 B       0 B
  added     file        /restored.txt        70         -      41 B
```

```
$ engramctl snapshot history /srv/main.img /docs/readme.txt
2 snapshots

  SNAPSHOT              CREATED               INODE_ID  SIZE
  nightly-01            2026-08-01T19:01:33Z        68  41 B
  auto-20260801-190421  2026-08-01T19:04:21Z        68  41 B
```

```
$ engramctl snapshot restore /srv/main.img /docs/readme.txt /restored.txt --snapshot nightly-01
Snapshot restore: /restored.txt
  snapshot     nightly-01
  source_path  /docs/readme.txt
  inode_id     70
  inode_type   file
  size         41 B
```

`snapshot space` reports a snapshot's **exclusive** space — the blocks that
would actually be freed by deleting it.

### 5.5 `health`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `health check` | `<IMAGE>` | PASS, `--findings <n>` | RO |
| `health repair` | `<IMAGE>` | PASS | M, D |
| `health scrub` | `<IMAGE>` | PASS, `--full`, `--resume`, `--reset` | RO (sidecar only) |
| `health status` | `<IMAGE>` | — | RO |

```
$ engramctl health check /srv/main.img
Health check: /srv/main.img
  verdict                   CLEAN
  volumes_checked           2
  inodes_checked            7
  nodes_checked             9
  data_blocks_counted       6
  refcount_mismatches       0
  bitmap_errors             0
  data_checksum_errors      0
  root_checksum_errors      0
  cib_errors                0
  metadata_nodes_verified   9
  inode_checksums_verified  7
  inode_checksums_missing   0
  findings                  2 (2 info)

  SEVERITY  CATEGORY  MESSAGE
  info      cib       1 chunk(s) verified OK
  info      snapshot  1 snapshot(s) in catalog
ENG-I-0401  info     check clean
$ echo $?
0
```

A damaged image (here: an image rolled back past a free) reports the findings
and exits 2:

```
$ engramctl health check /srv/rolled.img
Health check: /srv/rolled.img
  verdict                   ERROR
  ...
  refcount_mismatches       12
  bitmap_errors             4
  findings                  18 (4 critical, 12 error, 2 info)

  SEVERITY  CATEGORY  MESSAGE
  error     refcount  block 101: on-disk rc=1, computed rc=2
  critical  bitmap    block 129: reachable but NOT allocated in bitmap (use-after-free)
  ...
ENG-E-0400  error    filesystem check found errors: 16 error(s), 0 warning(s)
            hint: run `engramctl health repair <image> --dry-run`
ENG-W-0401  warning  4 block(s) are reachable but free in the bitmap (use-after-free)
            hint: restore from a snapshot; structural corruption
$ echo $?
2
```

`--findings <n>` caps the reported findings in both formats (default 50, `0` =
all); the remainder is reported as `findings_truncated` plus a note.

`health repair` plans with `--dry-run`, acts with `--yes`. It fixes refcount
mismatches and frees orphans; **use-after-free blocks are not auto-repairable**
and are reported with `ENG-W-0401`.

```
$ engramctl health repair /srv/rolled.img --yes
Health repair: /srv/rolled.img
  verdict                ERROR
  orphans_freed          0
  refcounts_fixed        12
  use_after_free_blocks  4
  post_repair_clean      no
  findings_before        18 (4 critical, 12 error, 2 info)
  findings_after         6 (4 critical, 2 info)
ENG-E-0404  error    repair left errors behind: 4 error(s), 0 warning(s)
            hint: capture a diag bundle; manual recovery may be required
$ echo $?
2
```

```
$ engramctl health scrub /srv/main.img --full
Health scrub: /srv/main.img
  verdict                     CLEAN
  full                        yes
  resumed                     no
  sampling_factor             64
  blocks_scanned              7
  blocks_verified             7
  checksum_errors             0
  affected_inodes             0
  root_checksum_errors        0
  transient_retries           0
  compressed_chunks_verified  0
  compressed_chunk_errors     0
  checksum_lookup_errors      0
  sidecar_path                /srv/main.img.scrub
```

`--resume` continues from the sidecar (`ENG-I-0402`), `--reset` deletes it
first, `--full` with `--resume` is `ENG-E-0006`. Checksum errors are
`ENG-E-0401`, exit 2.

```
$ engramctl health status /srv/main.img
Health status: /srv/main.img
  version          8h
  integrity_level  0 (normal)
  sampling_factor  64
  scrub_sidecar    absent
```

Integrity level 3 (`ScrubRecommended`) reports `ENG-W-0403` and exits 1.

### 5.6 `space`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `space usage` | `<IMAGE>` | `--by {container,volume,snapshot}` | RO |
| `space defrag` | `<IMAGE>` | VOL, `--analyze`, `--threshold <n>`, PASS | M unless `--analyze` |
| `space trim` | `<IMAGE>` | PASS | M, D |

```
$ engramctl space usage /srv/main.img
Space usage: /srv/main.img
  block_size_bytes      4096
  total_blocks          20000
  total_size            78.1 MiB
  used_blocks           104 (0.52%)
  used_size             416.0 KiB
  free_blocks           19896 (99.48%)
  free_size             77.7 MiB
  shared_block_count    11
  trim_queue_length     0
  punch_hole_supported  yes
```

```
$ engramctl space usage /srv/main.img --by volume
...
2 volumes

  ID  NAME  USED_BLOCKS  USED_SIZE  QUOTA_BLOCKS  RESERVE_BLOCKS  FREE_IN_QUOTA  ENCRYPTION
   1  root            6   24.0 KiB             0               0              -  none
   2  data            1    4.0 KiB             0               0              -  none
```

```
$ engramctl space usage /srv/main.img --by snapshot
...
2 snapshots

  NAME                  VOLUME_ID  USED_BLOCKS  EXCLUSIVE_BLOCKS  EXCLUSIVE_SIZE  CREATED_AT
  auto-20260801-190421          1            6                 0             0 B  2026-08-01T19:04:21Z
  nightly-01                    1            6                 7        28.0 KiB  2026-08-01T19:01:33Z
  note: exclusive space is O(snapshots x blocks); large images take time
```

`EXCLUSIVE_BLOCKS` is what deleting that snapshot would actually free.

```
$ engramctl space defrag /srv/main.img --analyze
Fragmentation: /srv/main.img
  volume              root
  threshold           4
  total_files         5
  fragmented_files    0
  total_extents       5
  ideal_extents       5
  excess_extents      0
  compressed_skipped  0
ENG-I-0501  info     no fragmented files found
```

```
$ engramctl space trim /srv/main.img --dry-run
Trim (plan): /srv/main.img
  blocks_trimmed        19889
  runs_punched          16
  reclaimed             77.7 MiB
  punch_hole_supported  yes
ENG-I-0004  info     dry run - no changes were written
            hint: rerun without `--dry-run` to apply
```

When the backing filesystem cannot punch holes, `space trim` emits `ENG-W-0502`,
reports `bytes_reclaimed: 0` and exits 1.

> **Trim verifies before it destroys.** Punching a block that fsck classifies as
> `use-after-free` (reachable from a live inode, yet marked free in the bitmap)
> turns recoverable corruption into zeroes. `space trim` therefore runs a check
> first and refuses with `ENG-E-0503`, exit 2:
>
> ```
> $ engramctl space trim /srv/main.img --yes
> ENG-E-0503  error    image has 3 block(s) reachable but marked free (use-after-free) - trimming would zero live data permanently
>             hint: run `engramctl health repair <IMAGE> --yes` first, or --force to trim anyway
> ```
>
> Repair first (`engramctl health repair <IMAGE> --yes`), verify clean, then
> trim. `--force` skips the check for an operator who has already written the
> data off. The guard lives in the library, so `engram-fs trim` refuses the
> same way; `--dry-run` never punches and is always allowed.

### 5.7 `file`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `file info` | `<IMAGE>` `<PATH>` | VOL, PASS | RO |
| `file list` | `<IMAGE>` `<PATH>` | VOL, PASS | RO |
| `file clone` | `<IMAGE>` `<SRC>` `<DEST>` | VOL | M |
| `file move` | `<IMAGE>` `<SRC_SPEC>` `<DEST_SPEC>` | — | M |
| `file compress` | `<IMAGE>` `<PATH>` | VOL, `--level <n>` | M |
| `file decompress` | `<IMAGE>` `<PATH>` | VOL | M, D |

Paths are absolute inside the volume; a relative path is `ENG-E-0601`.

```
$ engramctl file list /srv/main.img /
4 entries

  INODE_ID  TYPE          SIZE  BLOCKS  FLAGS  NAME
        67  directory      0 B       1  -      docs
        66  file       4.0 KiB       1  -      exact.bin
        64  file          22 B       1  -      hello.txt
        65  file       9.8 KiB       3  -      multiblock.bin
```

```
$ engramctl file info /srv/main.img /docs/readme.txt
File: /docs/readme.txt
  image            /srv/main.img
  volume           root
  inode_id         68
  inode_type       file
  size             41 B
  logical_blocks   1
  physical_blocks  1
  extent_count     1
  hole_count       0
  shared_blocks    1
  flags            -
  link_count       1
  mode             0644
  uid              1000
  gid              1000
  created_at       2026-08-01T19:01:33Z
  modified_at      2026-08-01T19:01:33Z
  changed_at       2026-08-01T19:01:33Z
  accessed_at      2026-08-01T19:01:33Z
  consistency      stable
```

```
$ engramctl file clone /srv/main.img /docs/readme.txt /docs/readme-copy.txt
Clone: /docs/readme-copy.txt
  image                  /srv/main.img
  volume                 root
  source_path            /docs/readme.txt
  dest_path              /docs/readme-copy.txt
  source_inode_id        68
  clone_inode_id         69
  inode_type             file
  blocks_shared          1
  data_blocks_allocated  0
```

A reflink clone always allocates **0 data blocks** — that is the contract. When
the shared blocks are also referenced by a snapshot the command adds
`ENG-W-0602` and exits 1, warning that deleting the source will not free space.

```
$ engramctl file compress /srv/main.img /multiblock.bin
Compress: /multiblock.bin
  image            /srv/main.img
  volume           root
  level            3
  compressed       true
  original_size    9.8 KiB
  compressed_size  276 B
  blocks_before    3
  blocks_after     1
  blocks_saved     2
  ratio            0.0276
```

`file move` takes `volume:/path` specs on both sides and performs the
cross-volume move (copy then unlink; files and symlinks only):

```
$ engramctl file move /srv/main.img root:/docs/readme-copy.txt data:/moved.txt
Move: data:/moved.txt
  image            /srv/main.img
  source_volume    root
  source_path      /docs/readme-copy.txt
  dest_volume      data
  dest_path        /moved.txt
  source_inode_id  69
  dest_inode_id    64
  size             41 B
```

### 5.8 `replication`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `replication send` | `<IMAGE>` `<SNAPSHOT>` | `--base`, VOL, PASS, `--output <path>` | RO |
| `replication receive` | `<IMAGE>` | VOL, PASS, `--input <path>` | M, D |
| `replication inspect` | — | `--input <path>` | RO |

```
$ engramctl replication send /srv/main.img nightly-01 --output /backup/nightly-01.stream
Stream sent: nightly-01
  volume       root
  volume_id    1
  stream_type  full
  base         -
  output       /backup/nightly-01.stream
  stream_size  14.6 KiB
```

Without `--output` the raw stream goes to **stdout** and the envelope moves to
**stderr** (`data.output` is `"stdout"`, `ENG-I-0701`), so
`engramctl replication send img snap | ssh host 'engramctl replication receive
/srv/dr.img --yes'` is safe.

```
$ engramctl replication send /srv/main.img nightly-02 --base nightly-01 --output /backup/inc.stream
Stream sent: nightly-02
  volume        root
  volume_id     1
  stream_type   incremental
  base          nightly-01
  output        /backup/inc.stream
  change_count  2
  stream_size   315 B
```

```
$ engramctl replication inspect --input /backup/inc.stream
Stream: /backup/inc.stream
  stream_type        incremental
  volume_id          1
  snapshot           nightly-02
  parent             nightly-01
  created_at         2026-08-01T19:07:36Z
  stream_size        315 B
  checksum_verified  yes
```

```
$ engramctl replication receive /srv/dr.img --input /backup/inc.stream --yes
Stream received: nightly-02
  volume             root
  stream_type        incremental
  parent             nightly-01
  checksum_verified  yes
  inodes_created     1
  inodes_deleted     0
  inodes_modified    1
  written            41 B
```

`receive` picks full vs incremental from the stream header itself. A truncated
or corrupted stream is `ENG-E-0702` and the destination image is left unchanged.
Streams are always plaintext: an encrypted source is decrypted on send and
re-encrypted on receive with the destination's key.

### 5.9 `key`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `key status` | `<IMAGE>` | — | RO |
| `key verify` | `<IMAGE>` | VOL, PASS | RO |
| `key rekey` | `<IMAGE>` | VOL, `--old-passphrase-*`, PASS (new) | M, D |

```
$ engramctl key status /srv/enc.img
Key status: /srv/enc.img
1 volume

  VOLUME_ID  NAME  ENCRYPTION_MODE  KEYBAG_BLOCK  ARGON2_TIME  ARGON2_MEMORY_KIB  ARGON2_PARALLELISM
          1  root  per-file                   86            3              65536                   4
```

```
$ engramctl key verify /srv/enc.img --passphrase-file /run/secrets/pass
Key verify: /srv/enc.img
  volume            root
  encryption_mode   per-file
  keybag_block      86
  passphrase_valid  yes
$ engramctl key verify /srv/enc.img --passphrase-file /run/secrets/wrong
ENG-E-0803  error    unlock volume 'root': unlock keybag: invalid passphrase
            hint: verify the passphrase; there is no recovery key
$ echo $?
2
```

```
$ engramctl key rekey /srv/enc.img --old-passphrase-file /run/secrets/old \
      --passphrase-file /run/secrets/new --yes
Key rekey: /srv/enc.img
  volume           root
  encryption_mode  per-file
  keybag_block     86
  rekeyed          yes
  note: the volume encryption key is unchanged; no data block was rewritten
ENG-I-0801  info     data unchanged by rekey; same VEK
```

Rekey rewraps the VEK under a new passphrase. No data block is rewritten, so it
is instantaneous — and it does **not** protect against an attacker who already
captured the VEK.

### 5.10 `session`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `session mount` | `<IMAGE>` `<MOUNT>` | VOL, PASS, `--read-only`, `--snapshot`, `--no-auto-snapshot`, `--max-auto-snapshots <n>` | M (blocks) |
| `session unmount` | `<MOUNT>` | — | M, D |
| `session status` | `<MOUNT>` | — | RO |
| `session list` | `[IMAGE...]` | — | RO |
| `session check` | `<MOUNT>` | `--scrub`, `--wait`, `--poll-interval <ms>`, `--timeout <s>` | M |
| `session defrag` | `<MOUNT>` | `--analyze`, `--threshold <n>`, `--wait`, … | M |
| `session shared-blocks` | `<MOUNT>` `<PATH>` | — | RO |

`session mount` blocks in the FUSE event loop and prints its envelope after the
loop returns:

```
$ engramctl session mount /srv/main.img /mnt/engram
  ... blocks until unmounted ...
Session mount: /mnt/engram
  image                /srv/main.img
  volume               root
  read_only            no
  snapshot             -
  auto_snapshot        yes
  mounted_for_seconds  11
```

```
$ engramctl session status /mnt/engram
Session: /mnt/engram
  mounted       yes
  fs_type       fuse
  fsck_state    idle
  defrag_state  idle
```

```
$ engramctl session list /srv/main.img
1 image

  IMAGE          LOCK_STATE      PID
  /srv/main.img  held        1147167
  note: mounted engram filesystem at /mnt/engram (rw)
```

`session check` and `session defrag` drive the live filesystem through its
virtual-xattr control interface; `--wait` polls until the run terminates:

```
$ engramctl session check /mnt/engram --scrub --wait --timeout 120
Online check: /mnt/engram
  operation  fsck
  scrub      yes
  triggered  yes
  state      complete: CLEAN, scrub CLEAN
  summary    CLEAN, scrub CLEAN
ENG-I-0901  info     online fsck triggered
```

```
$ engramctl session defrag /mnt/engram --analyze --wait --timeout 60
Online defrag: /mnt/engram
  operation  defrag
  analyze    yes
  triggered  yes
  state      complete: Fragmentation Report Total files: 5 Fragmented files: 0 (>4 extents) ...
```

A completed run whose summary is not `CLEAN` maps to exit 1 (warnings only) or
2 (errors). A `--wait` that runs past `--timeout` is `ENG-E-0905`, exit 2 — the
operation keeps running inside the mount; poll it with `session status`.

```
$ engramctl session shared-blocks /mnt/engram /docs/readme.txt
Shared blocks: /mnt/engram/docs/readme.txt
  shared_blocks  1
  shared_size    4.0 KiB
```

```
$ engramctl session unmount /mnt/engram --yes
Session unmount: /mnt/engram
  unmounted  yes
  helper     fusermount3
```

`session unmount` calls `fusermount3 -u`, falling back to `fusermount -u`;
neither present is `ENG-E-0904` with the manual command in the hint.

### 5.11 `diag`

| Command | Targets | Flags | Kind |
|---|---|---|---|
| `diag collect` | `<IMAGE>` | PASS, `--include-scrub` | RO |
| `diag bundle` | `<IMAGE>` | PASS, `--output <dir>`, `--include-scrub` | M (outside the image) |
| `diag codes` | — | `--code <ENG-X-NNNN>` | RO |
| `diag version` | — | — | RO |

`diag collect` emits one envelope whose `data` is the union of `container show`,
`volume list`, `snapshot list`, `space usage --by volume`, `health check`,
`key status` and `checkpoint list`, keyed `"<object>_<action>"`.

```
$ engramctl diag bundle /srv/main.img --output /tmp/bundle
Diagnostic bundle: /srv/main.img
  output         /tmp/bundle
  section_count  7
  sections_ok    7
  file_count     9
ENG-I-1001  info     bundle written to /tmp/bundle
$ ls /tmp/bundle
checkpoint_list.json  container_show.json  health_check.json  key_status.json
manifest.json  report.txt  snapshot_list.json  space_usage.json  volume_list.json
```

The bundle is a plain directory (no archive format). An existing non-empty
directory needs `--yes` (`ENG-E-1001`).

```
$ engramctl diag codes --code ENG-E-0008
Diagnostic code: ENG-E-0008
  severity   error
  subsystem  global
  title      destructive command requires --yes
  hint       rerun with `--yes`, or with `--dry-run` to preview
```

```
$ engramctl diag version
engramctl
  spec_version           1.0.0
  envelope_version       1
  crate_version          0.7.0
  superblock_version     8
  sub_version            8h
  stream_format_version  1
```

---

## 6. JSON envelope schema

Every command in `--format json` emits exactly this envelope, keys in this
order, on stdout, followed by one `\n`:

```json
{
  "engramctl": "1",
  "command": "volume list",
  "status": "ok",
  "timestamp": "2026-08-01T19:13:01Z",
  "data": { },
  "diagnostics": [ ]
}
```

| Key | Type | Meaning |
|---|---|---|
| `engramctl` | string | Envelope version, currently `"1"`. Not the crate version. |
| `command` | string | `"<object> <action>"` exactly as dispatched. |
| `status` | string | `"ok"` \| `"warning"` \| `"error"` — maps to exit 0/1/2. |
| `timestamp` | string | Emission time, RFC3339 UTC, second precision. The only wall-clock field outside `data`. |
| `data` | object | Command payload; always an object, `{}` on most errors. |
| `diagnostics` | array | Errors first, then warnings, then infos; possibly empty. |

Each diagnostic has all five keys — `code`, `severity`, `message`, `hint`
(may be `null`), `context` (always an object):

```json
{
  "code": "ENG-W-0901",
  "severity": "warning",
  "message": "image is locked by live PID 1147167; results are point-in-time",
  "hint": "unmount for a stable result",
  "context": { "pid": 1147167 }
}
```

### `data` field conventions

* `snake_case` ASCII keys; key order is the builder's insertion order, never
  sorted, so diffs between runs are meaningful.
* Booleans read as predicates: `encrypted`, `is_clean`, `dry_run`, `sparse`.
* Block counts end in `_blocks`; each byte quantity is a **pair**:
  `X_bytes` (integer) and `X_human` (`"78.1 MiB"`).
* Percentages are `*_pct` floats with two decimals; compression ratios are
  `*_ratio` with four. Non-finite values are `null`.
* Timestamps are pairs: `*_at` (RFC3339 UTC) and `*_at_ns` (raw nanoseconds).
  A missing timestamp is `0` ns / `"1970-01-01T00:00:00Z"`, never `null`.
* Block addresses are raw integers; `0` and `u64::MAX` both mean "none" and
  render as `-` in text.
* Enumerations are lowercase strings: `encryption_mode` is
  `none|volume|per-file`, `inode_type` is `file|directory|symlink`, `change` is
  `added|deleted|modified`, fsck `severity` is `info|warning|error|critical`.
* Read-only commands carry `consistency`: `"stable"` or
  `"point-in-time-unstable"` (the image was locked while reading).
* Integers above 2^53 are emitted unquoted; parse them as u64.

A real payload:

```json
{
  "engramctl": "1",
  "command": "volume list",
  "status": "ok",
  "timestamp": "2026-08-01T19:13:01Z",
  "data": {
    "image": "/srv/main.img",
    "consistency": "stable",
    "legacy_single_volume": false,
    "volume_count": 2,
    "volumes": [
      {
        "volume_id": 1,
        "name": "root",
        "used_blocks": 6,
        "used_bytes": 24576,
        "used_human": "24.0 KiB",
        "quota_blocks": 0,
        "reserve_blocks": 0,
        "encryption_mode": "none",
        "encrypted": false,
        "keybag_block": 0,
        "omap_root": 124,
        "inode_tree_root": 1,
        "next_inode_id": 69,
        "created_at": "2026-08-01T19:13:01Z",
        "created_at_ns": 1785611581605548953,
        "modified_at": "2026-08-01T19:13:01Z",
        "modified_at_ns": 1785611581620739924
      }
    ]
  },
  "diagnostics": []
}
```

`--compact` emits the same document on a single line. Per-command `data`
schemas are printed by `--json-schema`:

```
$ engramctl --json-schema health check | head -8
{
  "command": "health check",
  "envelope": {
    "engramctl": "string",
    "command": "string",
    "status": "enum:ok|warning|error",
    "timestamp": "rfc3339",
```

`engramctl --json-schema` with no arguments lists all 51 commands.

---

## 7. Diagnostic registry

Codes are `ENG-<E|W|I>-<NNNN>`. A number is permanent: it is never reused and
never re-meaned. Ranges: `0000` global, `0100` container/checkpoint, `0200`
volume, `0300` snapshot, `0400` health, `0500` space, `0600` file, `0700`
replication, `0800` key, `0900` session, `1000` diag.

`engramctl diag codes` prints the live registry (114 codes); `--code` shows one
entry with its default remediation hint. The full list:

```
  CODE        SEVERITY  SUBSYSTEM    TITLE
  ENG-E-0001  error     global       no command given
  ENG-E-0002  error     global       internal error
  ENG-E-0003  error     global       unknown object or action
  ENG-E-0004  error     global       invalid flag or flag value
  ENG-E-0005  error     global       missing required argument
  ENG-E-0006  error     global       mutually exclusive or duplicated flags
  ENG-E-0007  error     global       flag not applicable to this command
  ENG-E-0008  error     global       destructive command requires --yes
  ENG-E-0009  error     global       unknown diagnostic code
  ENG-E-0010  error     global       too many positional arguments
  ENG-E-0011  error     global       interrupted
  ENG-E-0012  error     global       aborted before commit
  ENG-E-0100  error     container    cannot open image
  ENG-E-0101  error     container    invalid image size
  ENG-E-0102  error     container    refusing to overwrite existing path
  ENG-E-0103  error     container    label too long
  ENG-E-0104  error     container    checkpoint recovery failed
  ENG-E-0105  error     container    checkpoint sequence not found
  ENG-E-0106  error     container    checkpoint commit failed
  ENG-E-0107  error     container    mkfs failed
  ENG-E-0108  error     container    superblock layout invalid
  ENG-E-0200  error     volume       volume not found
  ENG-E-0201  error     volume       volume already exists
  ENG-E-0202  error     volume       image has no volume catalog
  ENG-E-0203  error     volume       volume delete refused
  ENG-E-0204  error     volume       quota or reserve update failed
  ENG-E-0205  error     volume       volume create failed
  ENG-E-0300  error     snapshot     snapshot not found
  ENG-E-0301  error     snapshot     reserved snapshot name
  ENG-E-0302  error     snapshot     snapshot already exists
  ENG-E-0303  error     snapshot     image has no snapshots
  ENG-E-0304  error     snapshot     snapshot create failed
  ENG-E-0305  error     snapshot     snapshot delete failed
  ENG-E-0306  error     snapshot     snapshot diff failed
  ENG-E-0307  error     snapshot     restore failed
  ENG-E-0400  error     health       filesystem check found errors
  ENG-E-0401  error     health       scrub found checksum errors
  ENG-E-0402  error     health       repair failed
  ENG-E-0403  error     health       scrub state sidecar unreadable
  ENG-E-0404  error     health       repair left errors behind
  ENG-E-0500  error     space        allocator load failed
  ENG-E-0501  error     space        defrag failed
  ENG-E-0502  error     space        trim failed
  ENG-E-0600  error     file         path not found in volume
  ENG-E-0601  error     file         path must be absolute
  ENG-E-0602  error     file         clone failed
  ENG-E-0603  error     file         destination already exists
  ENG-E-0604  error     file         compression failed
  ENG-E-0605  error     file         decompression failed
  ENG-E-0606  error     file         cross-volume move failed
  ENG-E-0607  error     file         invalid volume:path specification
  ENG-E-0700  error     replication  stream header invalid
  ENG-E-0701  error     replication  unsupported stream version
  ENG-E-0702  error     replication  stream checksum mismatch
  ENG-E-0703  error     replication  send failed
  ENG-E-0704  error     replication  receive failed
  ENG-E-0705  error     replication  base snapshot not found on the source
  ENG-E-0800  error     key          volume is not encrypted
  ENG-E-0801  error     key          keybag unreadable
  ENG-E-0802  error     key          passphrase required
  ENG-E-0803  error     key          passphrase rejected
  ENG-E-0804  error     key          rekey failed
  ENG-E-0805  error     key          passphrase source unreadable
  ENG-E-0900  error     session      mountpoint not accessible
  ENG-E-0901  error     session      not an ENGRAM mountpoint
  ENG-E-0902  error     session      image is mounted read-write
  ENG-E-0903  error     session      mount failed
  ENG-E-0904  error     session      fusermount not found
  ENG-E-0905  error     session      timed out waiting for the online operation
  ENG-E-0906  error     session      online operation reported an error
  ENG-E-0907  error     session      control xattr write rejected
  ENG-E-1000  error     diag         bundle output path unusable
  ENG-E-1001  error     diag         bundle directory not empty
  ENG-E-1002  error     diag         bundle write failed
  ENG-I-0001  info      global       command completed with no results
  ENG-I-0002  info      global       verbose tracing enabled
  ENG-I-0003  info      global       legacy single-volume image
  ENG-I-0004  info      global       dry run - no changes were written
  ENG-I-0101  info      container    container created
  ENG-I-0301  info      snapshot     snapshot is metadata-only
  ENG-I-0401  info      health       check clean
  ENG-I-0402  info      health       scrub resumed from saved state
  ENG-I-0501  info      space        no fragmented files found
  ENG-I-0601  info      file         clone consumed no data blocks
  ENG-I-0701  info      replication  stream written to stdout
  ENG-I-0801  info      key          data unchanged by rekey; same VEK
  ENG-I-0901  info      session      online operation triggered
  ENG-I-0902  info      session      flag has no effect for read-only mounts
  ENG-I-1001  info      diag         bundle written
  ENG-W-0001  warning   global       output truncated for text rendering
  ENG-W-0101  warning   container    image sub-version newer than this build
  ENG-W-0102  warning   container    rollback reclaimed orphan blocks
  ENG-W-0201  warning   volume       volume is over quota
  ENG-W-0202  warning   volume       reserves exceed 90% of the container
  ENG-W-0301  warning   snapshot     internal snapshot present
  ENG-W-0302  warning   snapshot     snapshot count above the auto-prune limit
  ENG-W-0400  warning   health       filesystem check found warnings
  ENG-W-0401  warning   health       use-after-free detected; not auto-repairable
  ENG-W-0402  warning   health       inodes without checksums (pre-v4 format)
  ENG-W-0403  warning   health       integrity level is ScrubRecommended
  ENG-W-0404  warning   health       scrub transient retries occurred
  ENG-W-0500  warning   space        free space below 10%
  ENG-W-0501  warning   space        fragmentation above threshold
  ENG-W-0502  warning   space        backing filesystem does not support PUNCH_HOLE
  ENG-W-0503  warning   space        defrag skipped compressed or small files
  ENG-W-0601  warning   file         file is not compressible
  ENG-W-0602  warning   file         clone shares blocks with snapshots
  ENG-W-0701  warning   replication  receiving into a non-empty volume
  ENG-W-0801  warning   key          passphrase given on the command line
  ENG-W-0802  warning   key          terminal echo could not be disabled
  ENG-W-0901  warning   session      image is mounted; results are point-in-time
  ENG-W-0902  warning   session      an online operation is already running
  ENG-W-0903  warning   session      stale lock file removed
  ENG-W-1001  warning   diag         bundle collected with errors
```

---

## 8. Operational runbooks

### 8.1 Routine check (daily / weekly)

Offline, or online against a live mount. Both are cheap; the offline form is
authoritative.

```sh
IMG=/srv/engram/main.img

engramctl health status "$IMG"            # integrity level, scrub sidecar
engramctl health check  "$IMG"            # full offline verification
engramctl space  usage  "$IMG"            # capacity headroom
engramctl snapshot list "$IMG"            # retention sanity
```

Scripted form — the exit code is the whole signal:

```sh
if engramctl health check "$IMG" --format json --quiet > /var/log/engram-health.json; then
    logger -t engram "health: clean"
else
    case $? in
        1) logger -t engram "health: WARNINGS — review findings" ;;
        2) logger -t engram "health: ERRORS — escalate" ;;
        4) logger -t engram "health: image busy; retry later" ;;
    esac
fi
```

On a mounted filesystem use the online path instead; it snapshots first, so the
result is a consistent point in time:

```sh
engramctl session check /mnt/engram --wait --timeout 600
```

Weekly, add a data scrub. It is resumable, so a long scrub can be split:

```sh
engramctl health scrub "$IMG" --full          # or --resume to continue
```

### 8.2 Responding to a DEGRADED result

1. **Capture evidence before changing anything.**

   ```sh
   engramctl diag bundle "$IMG" --output /var/tmp/engram-$(date +%Y%m%dT%H%M%S)
   ```

2. **Classify.** Read the findings from `health check`:
   * `refcount` mismatches and orphans — auto-repairable.
   * `bitmap` *use-after-free* (`ENG-W-0401`) — **not** auto-repairable; data
     has already been overwritten or is about to be. Go to
     [disaster recovery](#86-disaster-recovery).
   * `data_checksum_errors` from a scrub (`ENG-E-0401`) — the listed inodes are
     bad; restore those files.

3. **Plan the repair, never blind-run it.**

   ```sh
   engramctl health repair "$IMG" --dry-run
   ```

4. **Repair, then re-verify.**

   ```sh
   engramctl health repair "$IMG" --yes
   engramctl health check  "$IMG"; echo "exit=$?"
   ```

   Exit 0 means clean. Exit 2 with `ENG-E-0404` means repair could not finish —
   stop, keep the bundle, restore from a snapshot or a replication stream.

5. **If the integrity level reads `ScrubRecommended` (`ENG-W-0403`)**, the
   filesystem escalated its own sampling after seeing suspicious reads. Run
   `health scrub --full` before trusting the image again.

Do **not** run `space trim` or `space defrag` on an image that is not clean.

### 8.3 Capacity pressure

```sh
engramctl space usage "$IMG"                    # container level
engramctl space usage "$IMG" --by volume        # who is consuming quota
engramctl space usage "$IMG" --by snapshot      # what a delete would free
```

`ENG-W-0500` (free space below 10%) is the trigger. In order of preference:

1. **Delete snapshots you no longer need.** Only `EXCLUSIVE_BLOCKS` is actually
   returned to the pool; a snapshot sharing everything frees nothing.

   ```sh
   engramctl snapshot space  "$IMG" nightly-07      # confirm the win first
   engramctl snapshot delete "$IMG" nightly-07 --yes
   ```

2. **Compress cold files** (offline, per file, zstd):

   ```sh
   engramctl file compress "$IMG" /archive/2024-logs.tar --level 9
   ```

3. **Return free space to the host** once the image is verified clean — this
   only helps on a sparse-file backing store:

   ```sh
   engramctl health check "$IMG" && engramctl space trim "$IMG" --dry-run
   engramctl space trim "$IMG" --yes
   ```

   `ENG-W-0502` means the backing filesystem cannot punch holes; nothing is
   reclaimed and the exit code is 1.

4. **Adjust quotas and reserves** so one volume cannot starve the rest:

   ```sh
   engramctl volume set "$IMG" scratch --quota 8G --reserve 1G
   ```

   Reserves above 90% of the container raise `ENG-W-0202`.

Fragmentation is a throughput problem, not a capacity problem, but the same
window is the right time:

```sh
engramctl space defrag "$IMG" --analyze            # never mutates
engramctl space defrag "$IMG" --yes                # offline compaction
engramctl session defrag /mnt/engram --wait        # or online, on a live mount
```

### 8.4 Pre- and post-upgrade verification

Before upgrading the binaries or the kernel driver:

```sh
engramctl diag version                                   # what this build speaks
engramctl container show "$IMG" | grep -E 'version|label'
engramctl health check "$IMG"                            # must be exit 0
engramctl snapshot create "$IMG" pre-upgrade-$(date +%Y%m%d)
engramctl diag bundle "$IMG" --output /var/tmp/pre-upgrade
```

`ENG-W-0101` ("image sub-version newer than this build") means the image was
written by a newer engram — do not mount it read-write with this build.

After the upgrade:

```sh
engramctl container verify-layout "$IMG"     # cheap structural probe
engramctl health check "$IMG"                # authoritative
engramctl health scrub "$IMG" --full         # data-level confirmation
engramctl diag version                       # confirm the new build is in use
```

Then mount read-only once before trusting it with writes:

```sh
engramctl session mount "$IMG" /mnt/verify --read-only &
engramctl session status /mnt/verify
engramctl session unmount /mnt/verify --yes
```

Keep `pre-upgrade-*` until the new build has run a full cycle; roll back with
`snapshot restore` or a `checkpoint rollback` if the upgrade misbehaves.

### 8.5 Replication

Seed the destination once with a full stream, then ship increments. Snapshots
are the replication unit; keep the last replicated snapshot on both sides.

**Seed:**

```sh
engramctl snapshot create "$IMG" repl-0001
engramctl replication send "$IMG" repl-0001 --output /backup/repl-0001.full
engramctl replication inspect --input /backup/repl-0001.full
engramctl replication receive /srv/dr.img --input /backup/repl-0001.full --yes
engramctl health check /srv/dr.img
```

**Incremental cycle** (the base must still exist on both sides):

```sh
PREV=repl-0001; NEXT=repl-0002
engramctl snapshot create "$IMG" "$NEXT"
engramctl replication send "$IMG" "$NEXT" --base "$PREV" --output /backup/$NEXT.inc
engramctl replication receive /srv/dr.img --input /backup/$NEXT.inc --yes
```

**Streaming over the network** — no `--output`, so the stream is stdout and the
envelope goes to stderr:

```sh
engramctl replication send "$IMG" "$NEXT" --base "$PREV" \
  | ssh dr-host 'engramctl replication receive /srv/dr.img --yes'
```

Rules that keep this reliable:

* `ENG-E-0705` means the base snapshot is missing on the source — send a full
  stream instead.
* `ENG-E-0702` (checksum mismatch) means the stream was truncated; the
  destination is unchanged, so simply resend.
* Streams are plaintext. Encrypt the transport (ssh) or the file at rest, and
  remember the destination re-encrypts with **its own** key on receive.
* Verify the destination after every cycle: `engramctl health check /srv/dr.img`.
* Prune replicated snapshots on both sides in the same order, oldest first.

### 8.6 Disaster recovery

**Symptom: the image will not open.**

```sh
engramctl container verify-layout "$IMG"     # is this an ENGRAM image at all?
engramctl checkpoint list "$IMG"             # which checkpoints survive?
```

If `verify-layout` fails (`ENG-E-0108`), the superblock or ring is destroyed —
recover from a replica or backup, not from this file.

**Symptom: the image opens but `health check` reports errors after a crash.**

```sh
engramctl diag bundle "$IMG" --output /var/tmp/incident
engramctl health repair "$IMG" --dry-run
engramctl health repair "$IMG" --yes
engramctl health check "$IMG"
```

**Symptom: repair leaves errors (`ENG-E-0404`), or use-after-free is reported.**

The structure is beyond automatic recovery. Rewind to a checkpoint that predates
the damage:

```sh
engramctl checkpoint list "$IMG"
cp --reflink=auto "$IMG" "$IMG.bak"          # keep the damaged state
engramctl checkpoint rollback "$IMG" <SEQ> --yes
engramctl health check "$IMG"
```

Rollback is not free: it reclaims orphans (`ENG-W-0102`) and it can itself
produce use-after-free findings if the target checkpoint predates blocks that
were later freed and reused. If the post-rollback check is not clean, discard
the image and restore from replication.

**Symptom: individual files are corrupt (scrub reported checksum errors).**

Restore just those paths from the newest good snapshot:

```sh
engramctl snapshot history "$IMG" /docs/readme.txt
engramctl snapshot restore "$IMG" /docs/readme.txt /docs/readme.txt.restored \
    --snapshot nightly-01
```

**Last resort: rebuild from a replica.**

```sh
engramctl container create /srv/rebuilt.img --size 1G --yes
engramctl replication receive /srv/rebuilt.img --input /backup/repl-0002.full --yes
engramctl health check /srv/rebuilt.img
```

**Always, before any recovery step:** take `engramctl diag bundle` and keep a
copy of the damaged image. The bundle is the only thing that explains afterwards
what actually happened.
