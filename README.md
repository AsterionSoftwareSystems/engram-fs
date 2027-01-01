# engram-fs

engram-fs is a copy-on-write filesystem with an APFS-like structure, written in Rust. A single container (an image file or a block device) holds several volumes. Each volume has its own quota and reserve, and all of them share one pool of free space. Every write goes to a new location, and the on-disk state advances by atomic checkpoints. Snapshots and file clones are therefore cheap, and a crash can leave unreferenced blocks behind but never a half-written tree. Userspace access is through FUSE, with an `engram-fs` command for image administration and an `engramctl` operator interface. A separate Linux kernel module can mount images read-only.

## Status

**Pre-1.0. Do not store data here that you cannot afford to lose, and keep backups.**

An internal audit of the Rust core (January 2027) found the bugs below. They are open, and fixes are in progress. Each will get a GitHub issue. Most are on error or repair paths rather than the normal write path, but all of them can lose or damage data:

- **Long file names can delete directory entries.** If creating or renaming an entry fails because the name is too long for one directory node, other entries in that directory can disappear. Their files survive, and `fsck --repair` moves them to `lost+found` without their names. This can be hit through a normal mount with names of about 1 KB. Until it is fixed, keep names to 255 bytes.
- **Retrying a failed commit** (for example after an I/O error or a full disk during a checkpoint) can release blocks that the last durable checkpoint still uses. A later write may then overwrite a file's data.
- **An error while the object map is flushed** can drop pending metadata mappings. Files written just before it can become unreachable.
- **`fsck --repair` can free blocks still in use:** snapshot data when a file's extent chain is damaged. Orphan recovery can also free a live file whose extent chain cannot be read.
- **The checkpoint-retention and rollback safety checks cover only the first volume.** On containers with several volumes, recovery and `checkpoint rollback` can free blocks that another volume still references.
- **Truncate frees blocks before the steps that can still fail.** A failed truncate can leave the file pointing at freed blocks.
- **Lesser issues:**
  - copy-on-write of shared (cloned or snapshotted) blocks is not charged against the volume quota;
  - a crash at one point in the commit sequence leaves an image that refuses read-write mounts until `fsck --repair` is run;
  - `scrub` can report clean over metadata it could not read.

Do not run the tools (`fsck`, `rescue`, `mount`) on images from untrusted sources. Hostile images are not yet handled safely.

Other limits:
- The kernel driver (`engram-driver/`) is **read-only**. It refuses encrypted volumes, does not read compressed files, does not verify data checksums and does not mount snapshots.
- The on-disk format is version 8 (sub-version `8l`). It may still change before 1.0.

**License:** the filesystem (`filesystem-code/`) is GPL-3.0-only; see [`LICENSE`](LICENSE). The kernel driver (`engram-driver/`) is GPL-2.0; see [`engram-driver/LICENSE`](engram-driver/LICENSE).

## Features

- **Copy-on-write** B-trees with object maps, and a 64-slot ring of atomic checkpoints. `checkpoint list` and `checkpoint rollback` can return to an earlier state.
- **Volumes** in one container, each with its own quota and reserve, sharing one free-space pool.
- **Snapshots:** create, list, delete, lock or unlock, mount read-only, diff, history, restore, and show the space only that snapshot holds. Automatic snapshots are taken on mount and on unmount.
- **Clones** (reflinks) of files and directories. Shared blocks are refcounted.
- **Integrity:** Fletcher-64 on every metadata node, CRC32C on inodes, and CRC32C on data blocks in a separate checksum tree. Data checksums are sampled by default, or cover every block with `--checksum-all`. Offline `fsck`, `scrub` and `rescue` are available.
- **Encryption** per volume with AES-256-XTS. Keys are wrapped in keyslots (Argon2id passphrase, recovery key or keyfile), with mirrored keybags and rollback protection.
- **Compression:** offline per-file zstd.
- **Replication:** `send` and `receive` of full and incremental snapshot streams.
- **Maintenance:** offline and online defrag, trim of the backing file, and label.

## Repository layout

```
filesystem-code/    Rust crate: FUSE filesystem, engram-fs and engramctl binaries
  src/              core (checkpoint, allocator, B-tree, omap, volume, snapshot, crypto, fsck…)
  tests/            integration tests
  tools/            encryption matrix, FUSE stress, crash loop, rescue fixtures, format checker
  docs/             on-disk format spec, ENGRAMCTL.md, ENGRAMCTL-SPEC.md, SECURITY.md, DATA-LOSS-REPORT.md
  CONTRACT.md       invariants every change must keep
  DESIGN.md, CHANGELOG.md, ROADMAP.md, handoff notes (historical)
engram-driver/      read-only Linux kernel module (C, GPL-2.0)
  tests/            userspace format test and mount test
  LICENSE           GPL-2.0 text (engram-driver/)
LICENSE             GPL-3.0 text (filesystem-code/)
.github/workflows/  CI: Rust build and test, encryption matrix, FUSE stress, module build, format-test
```

## Build and test (Linux)

Requirements:
- a stable Rust toolchain;
- FUSE 3 (`fuse3` package, `/dev/fuse`, `fusermount3`) for mounting;
- for the kernel module, `build-essential` and the headers for the running kernel.

```sh
cd filesystem-code
cargo build --release          # target/release/engram-fs and target/release/engramctl
cargo test --release           # unit and integration tests
bash tools/encryption-matrix.sh /tmp/engram-matrix   # needs FUSE
bash tools/stress.sh /tmp/engram-stress              # FUSE stress: 8 workers, 25 s
```

Kernel module (build only; loading it needs root, and with Secure Boot a signed module):

```sh
cd engram-driver
make all            # builds engram.ko against /lib/modules/$(uname -r)/build
make format-test    # userspace parser test against a fresh image; needs the release engram-fs
```

`make sign` and `make test` sign and load the module. They need a Secure Boot MOK key (`signing/gen-mok.sh`) and root. No key is included in this repository.

## Quick start

Block counts are in 4096-byte blocks. `mount` stays in the foreground, so run it in a second terminal, or background it, and unmount with `fusermount3 -u`.

```sh
B=filesystem-code/target/release

# Create a 256 MiB image and mount it
$B/engram-fs mkfs demo.img 65536
mkdir -p mnt
$B/engram-fs mount demo.img mnt &
echo hello > mnt/note.txt
fusermount3 -u mnt

# Snapshots and clones (offline, on the unmounted image)
$B/engram-fs snapshot create demo.img before-edit
$B/engram-fs snapshot list demo.img
$B/engram-fs clone demo.img /note.txt /note-copy.txt
$B/engram-fs mount-snap demo.img mnt before-edit &     # read-only view
fusermount3 -u mnt

# Volumes
$B/engram-fs volume create demo.img work --quota 1000
$B/engram-fs volume list demo.img
$B/engram-fs mount demo.img mnt --volume work &
fusermount3 -u mnt

# Check and inspect (offline: unmount first)
$B/engram-fs fsck demo.img
$B/engram-fs scrub demo.img
$B/engram-fs info demo.img
$B/engramctl health check demo.img
```

Encrypted image:

```sh
$B/engram-fs mkfs --encrypt secret.img 16384 'a long passphrase'
$B/engram-fs mount secret.img mnt --passphrase 'a long passphrase' &
fusermount3 -u mnt
$B/engram-fs fsck secret.img --passphrase 'a long passphrase'
```

Passing a passphrase on the command line exposes it to the process list and to shell history. Use this form only for testing. `engramctl key` manages keyslots and recovery keys.

Run `engram-fs` with no arguments for the full command list, and `engramctl help <object>` for the operator interface.

Known limitation: offline `snapshot create` does not support encrypted volumes yet. Snapshots of encrypted volumes are taken by the mount (the automatic snapshots).

## Windows

Planned, **not started**. The intended route is a WinFsp front end over the same Rust core, which is already a userspace library behind the FUSE layer.

## Documentation

- [`filesystem-code/docs/ENGRAMCTL.md`](filesystem-code/docs/ENGRAMCTL.md): operator guide for `engramctl`.
- [`filesystem-code/docs/ENGRAMCTL-SPEC.md`](filesystem-code/docs/ENGRAMCTL-SPEC.md): `engramctl` interface specification, including JSON output.
- [`filesystem-code/docs/SECURITY.md`](filesystem-code/docs/SECURITY.md): encryption design and threat model.
- [`filesystem-code/docs/DATA-LOSS-REPORT.md`](filesystem-code/docs/DATA-LOSS-REPORT.md): past data-loss incidents and their fixes.
- [`filesystem-code/CONTRACT.md`](filesystem-code/CONTRACT.md): the invariants (copy-on-write ordering, deferred frees, refcounts, quotas).
- [`filesystem-code/docs/ENGRAM-FORMAT-SPEC.md`](filesystem-code/docs/ENGRAM-FORMAT-SPEC.md): on-disk format specification (draft, derived from the code). It gives each field's offset, size, type and validation rule, the compatibility rules, and where the Rust code, the kernel driver and older docs disagree.
- [`filesystem-code/tools/engram-format-check.py`](filesystem-code/tools/engram-format-check.py): a standard-library Python checker, written from the spec alone, that parses and verifies an image: `python3 filesystem-code/tools/engram-format-check.py demo.img`.

Parts of `DESIGN.md`, `ROADMAP.md`, the changelogs and the handoff notes are older than the code. Where they disagree, the code is authoritative.
