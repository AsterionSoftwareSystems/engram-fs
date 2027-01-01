# EnFS — Engram File System

EnFS (Engram File System) is an experimental copy-on-write filesystem developed by combining container-based storage, shared space allocation, transactional metadata, snapshots, and block-level integrity verification.

A single EnFS container, backed by either an image file or a block device, can accommodate multiple independent volumes. Each volume maintains its own quota and space reservation while sharing a common pool of available storage.

The filesystem uses copy-on-write B-trees and atomic checkpoints to advance its on-disk state. Modified blocks are written to new locations rather than overwritten in place, providing the architectural foundation for efficient snapshots, file cloning, and crash recovery.

The primary filesystem implementation is written in Rust and operates in userspace through FUSE. A separate native Linux kernel module provides experimental read-only access.

EnFS is designed around the following principles:

- Data integrity and recoverability.
- Transactional metadata management.
- Efficient storage allocation and sharing.
- Explicit and documented on-disk structures.
- Memory-safe filesystem development.
- Long-term portability across operating systems.

## Development status

**Development stage: Pre-1.0**

**EnFS is experimental software. Do not use it to store irreplaceable or production data. Maintain independent backups.**

The filesystem is undergoing active development, architectural validation, and correctness testing. Although its copy-on-write architecture is designed to preserve consistent on-disk states, known implementation defects currently prevent EnFS from providing production-grade data integrity guarantees.

### January 2027 internal audit

An internal audit of the Rust filesystem core identified several outstanding correctness and data integrity issues.

These findings remain open and are being addressed. Individual GitHub issues will be created to track their resolution.

| Finding | Description |
|---|---|
| Directory entry loss | Creating or renaming an entry with a name too large for a directory node can cause unrelated entries to disappear. File contents survive, but recovery through `fsck --repair` may relocate them to `lost+found` without their original names. Until corrected, limit filenames to 255 bytes. |
| Failed commit retry | Retrying a failed checkpoint commit may release blocks still referenced by the last durable checkpoint, allowing subsequent writes to overwrite live data. |
| Object map flush failure | An error during object map flushing may discard pending metadata mappings and render recently written files unreachable. |
| Unsafe repair operations | `fsck --repair` may release snapshot-owned blocks when extent chains are damaged. Orphan recovery may also release blocks belonging to live files whose extent chains cannot be read. |
| Multi-volume checkpoint retention | Checkpoint-retention and rollback safety checks currently cover only the first volume. Recovery or rollback may release blocks referenced by other volumes. |
| Non-transactional truncate failure | Truncation may release blocks before all potentially failing operations have completed, leaving a file referencing freed storage. |

Additional findings include:

- Copy-on-write operations on shared blocks are not consistently charged against volume quotas.
- A crash during a particular stage of the commit sequence may prevent subsequent read-write mounts until `fsck --repair` is performed.
- The scrub utility may report a clean filesystem despite encountering unreadable metadata.

These issues affect both normal filesystem operations and exceptional recovery paths.

### Untrusted filesystem images

EnFS does not currently provide sufficient protection against maliciously constructed filesystem images.

Do not mount, inspect, repair, or recover images obtained from untrusted sources using `mount`, `fsck`, `rescue`, or the experimental kernel driver.

### Current implementation limits

- The native Linux kernel driver is read-only.
- The kernel driver does not support encrypted volumes, compressed files, snapshot mounting, or data checksum verification.
- Offline snapshot creation is not currently supported on encrypted volumes.
- The on-disk format is version 8, revision `8l`.
- On-disk compatibility is not guaranteed before the 1.0 release.

## Features

### Storage architecture

- Copy-on-write B-trees.
- Object-based metadata mapping.
- A 64-slot atomic checkpoint ring.
- Checkpoint enumeration and rollback.
- Multiple independent volumes within a single container.
- Shared free-space allocation.
- Per-volume quotas and space reservations.

### Snapshots

EnFS provides snapshot-based filesystem state management, including:

- Snapshot creation, enumeration, and deletion.
- Snapshot locking and unlocking.
- Read-only snapshot mounting.
- Snapshot comparison and history inspection.
- Snapshot restoration.
- Exclusive snapshot space accounting.
- Automatic snapshots during mount and unmount operations.

### File and directory cloning

Files and directories can be cloned through reflink operations. Shared storage blocks are reference-counted, allowing cloned objects to share existing data until modifications require independent copies.

### Data integrity

EnFS implements several integrity verification mechanisms:

- Fletcher-64 checksums for metadata nodes.
- CRC32C checksums for inodes.
- CRC32C data block checksums maintained in a dedicated checksum tree.
- Sampled data checksumming by default.
- Full data block checksumming through `--checksum-all`.
- Offline filesystem consistency checking.
- Filesystem scrubbing and recovery utilities.

These mechanisms are implemented but remain subject to the correctness limitations documented above.

### Encryption

Per-volume encryption is implemented using AES-256-XTS.

Encryption infrastructure includes:

- Argon2id-based passphrase derivation.
- Recovery keys.
- Keyfile-based authentication.
- Wrapped encryption keys and keyslots.
- Mirrored keybags.
- Keybag rollback protection.

### Compression

Offline, per-file compression using Zstandard (zstd).

### Replication

Full and incremental snapshot replication through `send` and `receive` operations.

### Maintenance

- Online and offline defragmentation.
- Backing-file trim operations.
- Volume and filesystem labeling.
- Filesystem inspection and diagnostics.
- Offline consistency checking and recovery.

## Implementation architecture

| Component | Language | Purpose |
|---|---|---|
| EnFS Core | Rust | Filesystem engine, allocation, metadata, checkpoints, snapshots, encryption, and integrity verification. |
| EnFS FUSE | Rust | Userspace filesystem access on Linux. |
| `enfs` | Rust | Container administration and filesystem management. |
| `enfsctl` | Rust | Operator interface, diagnostics, and administrative operations. |
| EnFS Linux Driver | C | Experimental native read-only Linux kernel implementation. |
| EnFS Windows | Planned | Windows filesystem integration through WinFsp. |

## Repository structure

```text
filesystem-code/
  src/                    Rust filesystem implementation
  tests/                  Integration tests
  tools/                  Validation and testing utilities
  docs/                   Technical documentation
  CONTRACT.md             Filesystem correctness invariants
  DESIGN.md               Architecture and design
  CHANGELOG.md            Development history
  ROADMAP.md              Development roadmap

enfs-driver/
  tests/                  Format validation and mount tests
  LICENSE                 Linux kernel driver license

.github/
  workflows/              Continuous integration

LICENSE                   Rust filesystem implementation license
README.md                 Project overview
```

The validation infrastructure includes encryption compatibility tests, FUSE stress testing, crash recovery loops, rescue fixtures, and on-disk format verification.

Continuous integration covers Rust compilation and testing, encryption testing, FUSE stress testing, Linux kernel module compilation, and filesystem format validation.

## Building EnFS

### Linux requirements

- Stable Rust toolchain.
- FUSE 3.
- Access to `/dev/fuse`.
- `fusermount3`.
- A compatible Linux development environment.

For the native kernel module:

- `build-essential`.
- Linux kernel headers matching the running kernel.

### Build the userspace implementation

```sh
cd filesystem-code

cargo build --release
cargo test --release
```

The release binaries are generated under:

```text
target/release/enfs
target/release/enfsctl
```

### Extended validation

```sh
bash tools/encryption-matrix.sh /tmp/enfs-matrix
bash tools/stress.sh /tmp/enfs-stress
```

Both validation suites require FUSE. The stress test runs eight concurrent workers for 25 seconds.

### Build the Linux kernel module

```sh
cd enfs-driver

make all
make format-test
```

The kernel module is compiled against the headers located at:

```text
/lib/modules/$(uname -r)/build
```

The resulting module is `enfs.ko`.

The `format-test` target requires a release build of the EnFS userspace implementation.

Module signing and loading are available through:

```sh
make sign
make test
```

These operations require root privileges and, where Secure Boot is enabled, an appropriately enrolled Machine Owner Key (MOK).

A MOK can be generated using:

```sh
signing/gen-mok.sh
```

No signing keys are distributed with this repository.

## Getting started

The following examples are intended exclusively for development and testing.

EnFS uses 4096-byte blocks. Mount operations remain in the foreground unless explicitly backgrounded.

### Create and mount a filesystem

Create a 256 MiB filesystem image:

```sh
B=filesystem-code/target/release

$B/enfs mkfs demo.img 65536

mkdir -p mnt

$B/enfs mount demo.img mnt &
```

Create a test file:

```sh
echo hello > mnt/note.txt
```

Unmount the filesystem:

```sh
fusermount3 -u mnt
```

### Snapshots and clones

Perform these operations on an unmounted filesystem image:

```sh
$B/enfs snapshot create demo.img before-edit
$B/enfs snapshot list demo.img

$B/enfs clone demo.img /note.txt /note-copy.txt
```

Mount a snapshot in read-only mode:

```sh
$B/enfs mount-snap demo.img mnt before-edit &

fusermount3 -u mnt
```

### Volume management

Create a volume with an independent quota:

```sh
$B/enfs volume create demo.img work --quota 1000

$B/enfs volume list demo.img
```

Mount the volume:

```sh
$B/enfs mount demo.img mnt --volume work &

fusermount3 -u mnt
```

### Filesystem inspection

Unmount the filesystem before performing offline inspection or maintenance.

```sh
$B/enfs fsck demo.img
$B/enfs scrub demo.img
$B/enfs info demo.img

$B/enfsctl health check demo.img
```

Consult the current development status before attempting repair operations. Known defects may cause data loss during filesystem repair.

### Encrypted filesystems

Create an encrypted filesystem image:

```sh
$B/enfs mkfs --encrypt secret.img 16384 'a long passphrase'
```

Mount and inspect the encrypted filesystem:

```sh
$B/enfs mount secret.img mnt --passphrase 'a long passphrase' &

fusermount3 -u mnt

$B/enfs fsck secret.img --passphrase 'a long passphrase'
```

**Security notice:** Passing credentials directly on the command line may expose them through process listings and shell history. These examples are intended for testing only.

Keyslots and recovery keys are managed through `enfsctl key`.

Offline snapshot creation for encrypted volumes is not yet supported. Automatic snapshots are created during mount and unmount operations.

### Command reference

Run `enfs` without arguments to display the available filesystem administration commands.

For the operator interface, use:

```sh
enfsctl help <object>
```

## Platform support

| Platform | Implementation | Status |
|---|---|---|
| Linux | FUSE userspace | Experimental read-write |
| Linux | Native kernel module | Experimental read-only |
| Windows | WinFsp | Planned; development not started |

The intended Windows implementation will reuse the existing Rust filesystem core through a WinFsp frontend.

The filesystem engine is already structured as a userspace library behind the FUSE integration layer, providing a foundation for future platform-specific frontends.

## Documentation

- [Operator Guide](filesystem-code/docs/ENFSCTL.md) — Administrative operations and operator workflows.
- [Operator Interface Specification](filesystem-code/docs/ENFSCTL-SPEC.md) — Command contracts and structured JSON output.
- [Security Architecture](filesystem-code/docs/SECURITY.md) — Encryption design and threat model.
- [Data Loss Report](filesystem-code/docs/DATA-LOSS-REPORT.md) — Historical data loss incidents and corrective measures.
- [Filesystem Contract](filesystem-code/CONTRACT.md) — Required invariants governing copy-on-write ordering, deferred block release, reference counting, and quota accounting.
- [On-Disk Format Specification](filesystem-code/docs/ENFS-FORMAT-SPEC.md) — Draft technical specification covering field offsets, sizes, types, validation rules, compatibility requirements, and known discrepancies between implementations.
- [Architecture and Design](filesystem-code/DESIGN.md) — Filesystem design documentation.
- [Development Roadmap](filesystem-code/ROADMAP.md) — Planned development milestones.

## Licensing

EnFS consists of independently licensed components.

| Component | License |
|---|---|
| Rust filesystem implementation (`filesystem-code/`) | GPL-3.0-only |
| Linux kernel driver (`enfs-driver/`) | GPL-2.0 |

See the corresponding license files:

- [Filesystem implementation license](LICENSE)
- [Linux kernel driver license](enfs-driver/LICENSE)
- [`filesystem-code/tools/engram-format-check.py`](filesystem-code/tools/engram-format-check.py): a standard-library Python checker, written from the spec alone, that parses and verifies an image: `python3 filesystem-code/tools/engram-format-check.py demo.img`.

Parts of `DESIGN.md`, `ROADMAP.md`, the changelogs and the handoff notes are older than the code. Where they disagree, the code is authoritative.
