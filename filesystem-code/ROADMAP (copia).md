# ENGRAM-fs — Development Roadmap
# Updated: 2026-02-10 (post Sprint 13.3)

---

## Current State

| Metric | Value |
|--------|-------|
| Tests | 517 (498 unit + 19 smoke) |
| Warnings | 0 |
| SUPERBLOCK_VERSION | 8 |
| CLI commands | 26 |
| FUSE operations | 29 |
| TODO/FIXME in code | 0 |
| Dead code | 0 |

---

## Gap Analysis

Full codebase audit: every sprint handoff, all plan files, source search for TODO/FIXME/HACK (zero), error handling review, dead code analysis (zero), FUSE/CLI/fsck completeness check.

### A — Deferred Features (Planned, Never Delivered)

| # | Feature | Why Deferred | Effort | Impact |
|---|---------|--------------|--------|--------|
| A1 | Per-file encryption | Per-volume covers 95% of cases | ~600 LOC | Low |
| A2 | Send/receive stream | omap_diff foundation built; serialization deferred | ~800 LOC | Medium |

### B — Robustness Gaps (Found in Audit)

| # | Gap | Location | Severity | Effort |
|---|-----|----------|----------|--------|
| B1 | 3 `expect()` crash points | inode.rs:389, volume.rs:1291, volume.rs:1887 | Medium | ~30 LOC |
| B2 | B-tree key ordering not validated by fsck | fsck.rs (walk assumes sorted) | Low | ~80 LOC |
| B3 | `#[allow(dead_code)]` on InodeInfo::inode_type | snapshot.rs:805 | Cosmetic | ~5 LOC |

### C — Missing Hardening (Never Planned, Should Exist)

| # | Gap | Rationale | Effort |
|---|-----|-----------|--------|
| C1 | FUSE EIO escalation | Read/write CRC errors should escalate integrity state + trigger checkpoint | ~100 LOC |
| C2 | Snapshot auto-pruning | Auto-snapshots accumulate indefinitely; no max count or age-based pruning | ~150 LOC |
| C3 | Concurrent mount lock file | Two processes can mount same image RW simultaneously | ~50 LOC |
| C4 | Graceful SIGTERM/SIGINT | destroy() runs on clean unmount but not on signal; auto-snapshot + checkpoint lost | ~60 LOC |
| C5 | fsck --repair mode | fsck detects but can't fix (orphan reclamation only in checkpoint recovery) | ~300 LOC |
| C6 | Online defrag | Current defrag is offline-only | ~400 LOC |

### D — Performance Opportunities

| # | Feature | Rationale | Effort |
|---|---------|-----------|--------|
| D1 | Readahead / prefetch | Sequential reads don't benefit from prefetch | ~200 LOC |
| D2 | Write coalescing | Small writes each trigger separate block allocation | ~250 LOC |
| D3 | Inode LRU cache | Every FUSE lookup traverses B-tree | ~200 LOC |
| D4 | Parallel fsck | Single-threaded; volume-level parallelism possible | ~400 LOC |

### E — APFS Parity (Minor)

| # | Feature | Gap |
|---|---------|-----|
| E1 | Per-file shared block count | Only have snapshot-level space report |
| E2 | Container label | Volumes have names, container doesn't |
| E3 | Creation timestamp (btime) | Only mtime/ctime/atime; would need inode v4 |

---

## Sprint 14 — Hardening + Send/Receive

Priority: **risk reduction x user impact**.

### 14.0 — Defensive Hardening (~300 LOC, ~5 tests)

1. **Fix 3 expect() crash points** — proper Result<> propagation (B1)
2. **Concurrent mount lock file** — `.lock` sidecar with PID (C3)
3. **Signal handling** — SIGTERM/SIGINT trigger checkpoint + auto-snapshot (C4)
4. **Snapshot auto-pruning** — `--max-auto-snapshots N`, prune oldest on mount (C2)
5. **FUSE EIO escalation** — CRC errors escalate integrity state (C1)

### 14.1 — Send/Receive Stream (~800 LOC, ~8 tests)

1. **Stream serialization** — binary format encoding omap_diff output + file data
2. **Stream apply** — receive side: create inodes + write data
3. **CLI**: `engram-fs send <image> --from <snap_a> --to <snap_b> > stream.bin`
4. **CLI**: `engram-fs receive <image> < stream.bin`
5. **Smoke test**: snap, modify, snap, send, receive on new image, verify

### 14.2 — fsck Repair Mode (~300 LOC, ~4 tests)

1. **`--repair` flag** — fix orphan blocks, fix refcount mismatches
2. **Dry-run by default** — `--repair --yes` for destructive fixes
3. **Report** — structured output of repairs applied

### 14.3 — Performance (~400 LOC, ~4 tests)

1. **Inode LRU cache** in FsState (configurable, default 1024)
2. **Sequential readahead** in BlockDevice

---

## Not Planned (and Why)

| Item | Reason |
|------|--------|
| Per-file encryption | Per-volume covers real use cases |
| Full unified OID namespace | Allocator internals (refcount B-tree, CIB, CAB) are correctly physical |
| Online fsck | Offline fsck + resumable scrub sufficient |
| Multi-volume FUSE | Matches APFS: each volume = separate mount point |
| Creation timestamp | Would need inode v4 + SB version bump for marginal POSIX benefit |
| Online defrag | Offline defrag + allocation locality covers fragmentation |
| Kernel driver | FUSE model works; kernel driver is massive scope |

---

## APFS Feature Coverage

| Feature | Status |
|---------|--------|
| Container/Volume model | Full |
| Copy-on-Write | Full |
| Snapshots (create/delete/mount/space/restore/diff) | Full |
| Clones (file + dir, full + partial range) | Full |
| Block refcounting (sparse B-tree) | Full |
| Checkpoint crash safety (64-slot ring) | Full |
| Metadata checksums (Fletcher-64) | Full |
| Data integrity (adaptive CRC32C + escalation) | Full |
| Extended attributes (per-inode B-tree) | Full |
| Space herd (CIB + CAB two-level) | Full |
| Transparent compression (zstd, 64KB chunks) | Full |
| Multi-volume (per-volume snapshots, move, quota) | Full |
| Per-volume encryption (AES-256-XTS + Argon2id) | Full |
| Catalog virtualization (container omap) | Full |
| Allocation locality (file affinity + metadata zone) | Full |
| TRIM/discard (batched PUNCH_HOLE) | Full |
| Offline defragmentation | Full |
| Auto-snapshots + file history | Full |
| Crash-injection tests | Full (5 scenarios) |
| Resumable scrub | Full |
| Per-file encryption | Not planned |
| Fusion Drive tiering | Out of scope |
| Sealed/signed volumes | Out of scope |

---

## Intentional Divergences from APFS

| Area | APFS | engram-fs | Rationale |
|------|------|-----------|-----------|
| Data integrity | All-or-nothing per-block | Adaptive CRC32C sampling + escalation | Zero-overhead baseline, scales on anomaly |
| Compression | zlib/lzvn/lzfse/lzbitmap | zstd | Better ratio+speed, single algorithm |
| Encryption scope | Container + volume + file | Volume only | Sufficient for real use cases |
| Key derivation | Apple-proprietary + T2 | Argon2id | Open standard, no HW dependency |
| Catalog consistency | All objects through omap | Snapshot + volume catalogs through container omap; allocator internals physical | Allocator B-trees don't benefit from virtualization |

---

## Verification Invariants

1. `cargo build` — 0 warnings
2. `cargo test` — all pass (unit + smoke + crash)
3. `fsck` clean on all test images
4. No TODO/FIXME/HACK in production code
5. All error enum variants used
6. No dead code
7. MEMORY.md updated per sprint
8. Handoff file per sprint
