# ENGRAM-fs — Sprint 4 Pre-Handoff: Snapshots

## What is this document?

Entry point for Sprint 4 of ENGRAM-fs development. Sprint 3 delivered the
omap-aware B-tree refactor that makes checkpoint rollback work correctly.
Sprint 4 builds on that foundation to implement user-visible snapshots.

---

## Project Location & Key Files

**Root**: `/home/neindev8/Documentos/engram-fs`
**Image**: `/home/neindev8/engram.img` (8GB sparse, reformat with `mkfs`)
**Mountpoint**: `/mnt/engram`
**Binary**: `./target/release/engram-fs`

### Architecture Documents
| File | Purpose |
|---|---|
| `CONTRACT.md` | Non-negotiable invariants — especially §9 (Snapshot Discipline) |
| `DESIGN.md` | Architecture, engineering standards, APFS adoption table |
| `ROADMAP.md` | Sprint 4 = Phase 9.2 → 9.3 → 9.4 |
| `CHANGELOG.md` | Current: v0.7.0 (omap-aware rollback) |
| `HANDOFF_SPRINT3.md` | Closed — validated invariants, rollback evidence |

### Source Files (~13,000 lines, 146 passing tests)

| File | Lines | Status |
|---|---|---|
| `btree.rs` | 1097 | Stable — physical + omap-aware methods |
| `omap.rs` | 217 | Stable — OID→physical B-tree |
| `volume.rs` | 1482 | Stable — full `_with_omap` API |
| `directory.rs` | 376 | Stable — full `_with_omap` API |
| `fuse_fs.rs` | 1112 | Stable — all ops use omap |
| `checkpoint.rs` | 460 | Stable — 64-slot ring, orphan recovery |
| `fsck.rs` | 488 | Stable — omap-aware verification |
| `superblock.rs` | 217 | Has `omap_root`, `next_oid` fields |

---

## What Sprint 4 Must Deliver

### Phase 9.2 — Snapshot Create & Mount

**CONTRACT §9 requirements:**
- Snapshots are immutable, point-in-time captures of a volume.
- Creating a snapshot is a metadata operation. Near-zero cost.
- Each snapshot must expose its exclusive space cost.

**Design sketch:**
- Snapshot = save current `(volume_root OID, omap_root, next_oid)` as a named record
- Storage: snapshot metadata B-tree (per-volume, physical or dedicated omap)
- On create: record the current state, increment refcounts on omap tree nodes
- On mount: build a Volume with the snapshot's frozen omap root → read-only FUSE

**Key insight:** This is structurally identical to what checkpoint rollback
already does — restore an old `omap_root` and read through it. The difference
is that snapshots are named, user-controlled, and don't destroy newer state.

### Phase 9.3 — Snapshot Delete & Space Reclaim

- Walk snapshot's omap to find all referenced physical blocks
- Decrement refcounts. Free blocks where rc reaches 0.
- Compute exclusive space BEFORE delete (blocks only in this snapshot)
- CONTRACT §1: refcount=0 → immediate release. No deferred GC.

### Phase 9.4 — Snapshot-Aware FUSE & CLI

- `engram-fs snapshot create <image> <name>` — create named snapshot
- `engram-fs snapshot list <image>` — list with date + exclusive space
- `engram-fs snapshot delete <image> <name>` — reclaim space
- `engram-fs mount-snap <image> <mountpoint> <name>` — read-only FUSE

---

## What Already Works (Foundation)

1. **Omap indirection** — all trees resolve through OID→physical mapping
2. **Old blocks survive** — virtual tree mutations never overwrite
3. **Orphan recovery** — knows how to walk omap + trees to find reachable blocks
4. **fsck** — can verify omap-backed trees
5. **Checkpoint rollback** — proves the mechanism: restore old omap root → exact state

The gap is purely: snapshot metadata storage + CLI + refcount sharing on create.

---

## Parallel Tracks (Sprint 4)

### Crash-Injection Tests
- Fork the process, kill -9 mid-mutation, recover, verify fsck-clean
- Target operations: file create, write, mkdir, unlink, checkpoint commit
- Automated: script that runs N iterations, counts failures

### Performance Observation
- Profile checkpoint frequency vs write throughput
- Measure omap overhead: how many extra blocks per file operation
- Identify if omap B-tree depth becomes a bottleneck at scale

---

## Invariants from Sprint 3 That Must Hold

1. 146 tests pass — zero regressions
2. Physical trees unchanged — omap's own B-tree is purely physical
3. Virtual trees never write in-place
4. Rollback produces exact checkpoint state
5. fsck reports clean after any snapshot create/delete cycle

---

## Prompt to Start Sprint 4

```
Continuamos ENGRAM-fs Sprint 4 (Snapshots). Proyecto en `/home/neindev8/Documentos/engram-fs/`.

Contexto: ENGRAM-fs es un filesystem virtual en Rust inspirado en APFS. v0.7.0 tiene
omap-aware B-trees, checkpoint rollback funcional y verificado, 146 tests, FUSE read-write.
El omap ya provee la indirección OID→physical que hace posibles los snapshots.

Lee primero:
1. `HANDOFF_PRE4.md` — Diseño y scope de Sprint 4
2. `CONTRACT.md` §9 — Snapshot Discipline (invariantes no-negociables)
3. `ROADMAP.md` sección Sprint 4

La tarea: implementar snapshots (crear, montar read-only, eliminar con reclamación de
espacio, CLI). Un snapshot es conceptualmente congelar el omap_root actual como registro
nombrado. Montar un snapshot = read-only FUSE con el omap root congelado.
```
