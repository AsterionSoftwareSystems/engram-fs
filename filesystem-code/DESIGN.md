# System Design Guidelines — Filesystem with APFS-like Structure

This document defines the architecture, standards, and engineering principles for the project.
All contributors and all code — regardless of phase — must adhere to these guidelines.

---

## Project Scope

A virtual filesystem inspired by APFS architecture, adapted to run as a software layer on standard storage backends. Core concepts: copy-on-write, snapshots, clones, space sharing, checkpoint-based crash safety.

This is not an experimental research filesystem. It is designed to be reliable, predictable, and suitable for real data.

---

## Language and Toolchain

**Rust** is the primary language for all core components: storage engine, metadata management, B-tree indexing, snapshot logic, block allocator, CoW engine, integrity checks, and any performance-critical path.

**Python** is acceptable for auxiliary tooling, prototyping, scripting, analysis, and non-critical utilities. Never for core data paths.

**Additional toolchains** (C libraries, FUSE bindings, kernel interfaces, build systems) will be introduced as needed for Linux integration. When they are, the same quality standards apply.

---

## Architecture Principles

### Container → Volume Model

A single backing store (file or block device) acts as the container. Multiple volumes share the container's space pool. No fixed partitions — space is allocated on demand with optional per-volume reserve and quota.

### Copy-on-Write as Foundation

CoW is the central mechanism for data integrity, not an optimization. No write-in-place for data or metadata. Consistency derives from CoW + checkpoints, not from external journals.

### B-tree as Universal Index

All structural data (directory entries, extent maps, snapshot metadata, allocation state) is stored in B-trees or CoW-friendly B-tree variants. One well-implemented structure, not multiple ad-hoc formats.

### Checkpoint-based Consistency

Periodic atomic checkpoint writes capture the full consistent state. Crash recovery returns to the last valid checkpoint. No journal replay. No log-structured recovery.

### Timestamps

Nanosecond resolution. Four timestamps per inode: created, modified, changed, accessed. No ambiguity.

---

## What We Adopt from APFS

| Feature | Status |
|---|---|
| Container/Volume space sharing | Core — day one |
| Copy-on-Write | Core — day one |
| Snapshots (immutable, per-volume) | Core — day one |
| Clones (instant file/dir copy) | Core — day one |
| Block refcounting | Core — day one |
| Checkpoint-based crash safety | Core — day one |
| Metadata checksums | Core — day one |
| Data checksums (optional per volume) | Core — day one |
| Encryption (per-file, per-volume) | Deferred — design must accommodate it |
| Compression | Deferred — design must accommodate it |

## What We Do NOT Adopt

| Feature | Reason |
|---|---|
| Fusion Drive tiering | Apple-specific HDD/SSD management, not applicable |
| Sealed/signed system volumes | macOS hardening, not general-purpose filesystem |
| Effaceable storage | Hardware-bound crypto-erase, not applicable |

---

## Lessons from Previous Filesystems

**From ext2/ext3/ext4:** Allocation must be predictable and deterministic. Bitmaps, block groups, clear accounting. Our CoW layer sits above, but the allocator beneath must be equally transparent.

**From HFS+ (APFS predecessor):** The catalog structure was simple and auditable. You could walk the tree and reconstruct state. We maintain this property: superblock + B-trees = complete derivable state.

**From FFS/UFS:** A filesystem must support full offline verification from on-disk structures alone, without depending on logs or runtime state.

**From btrfs (what to avoid):** Feature creep without stability. RAID implementations shipped broken for years. Subvolume/snapshot space accounting was opaque. Space reclamation was unreliable. We do fewer things, but each one works completely before moving to the next.

**From ReFS (what to avoid):** Scope changes mid-development. Features removed after shipping. Opaque internals with no tooling for verification. We define the contract before writing code, and the contract does not shrink.

---

## Engineering Standards

### Modularity

Storage layer, metadata engine, B-tree implementation, allocator, snapshot manager, CoW engine, and any future UI/API surface must be independently testable and replaceable.

### Defensive Programming

Validate all inputs. Fail fast with meaningful errors. Guard against resource exhaustion: disk space, memory, file descriptors, block allocation limits. Every error path must leave the system in a consistent state.

### Structured Logging

Comprehensive, structured logging for traceability and post-incident analysis. Log format must support automated parsing. No printf debugging left in production paths.

### Resumable Operations

Long operations (large copies, migrations, integrity checks, snapshot pruning) must be resumable with checkpoint logic. Interruption must not require restarting from zero.

### Unsafe Rust

Permitted only when strictly necessary (FFI boundaries, specific performance-critical sections). Must be minimally scoped, documented with safety justification, and reviewed independently.

---

## Code Quality

- Clever solutions are welcome when they genuinely improve the design, but correctness and stability always take priority. No optimization or refactor may break existing working functionality. If something is already broken, improvements must fix or contain the issue without introducing new regressions.
- No invented APIs, no renamed symbols, no restructured modules unless explicitly instructed.
- Every delivered change must compile, run, and represent a finished state — never an intermediate one.
- Edge cases (full disk, concurrent access, corrupted metadata, power loss mid-operation) are first-class concerns, not afterthoughts.
- Leverage Rust's type system and ownership model as primary correctness guarantees — not as an afterthought bolted on with runtime checks.
- All changes to the codebase must be minimal, surgical, and directly justified by the requested behavior. No speculative refactors, no abstraction churn.

---

## Space Discipline

**This is a first-class design concern, not an optimization.**

- Block refcounting is strict. Refcount = 0 means immediate release. No deferred GC.
- No orphaned blocks tolerated. Crash recovery reclaims any allocated-but-unlinked blocks.
- Snapshot space cost must be visible and queryable per snapshot.
- Free space reporting must be honest: if N bytes are reported free, writing N bytes must succeed.
- Quota enforcement is hard. CoW-induced allocations count against the volume's quota.

See [CONTRACT.md](CONTRACT.md) for the full invariant specification.

---

## Growth Path

This project may expand into:

- FUSE integration for real mount/unmount on Linux.
- Desktop UI for volume management, snapshot browsing, space visualization.
- Distributed automation and backup pipelines.
- Media processing and file distribution workflows.
- AI-assisted workflows for filesystem analysis and optimization.
- Cross-platform support.

When new domains are introduced, the same engineering rigor applies. Components built now must integrate cleanly with future modules without requiring rewrites. Design for interfaces, not implementations.
