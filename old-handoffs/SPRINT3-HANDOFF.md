# ENGRAM-fs — Sprint 3 Phase 9.2 Handoff: Omap-Aware B-tree Refactor

## What is this document?

This is a continuation handoff for an active development session on ENGRAM-fs, a production-grade virtual filesystem implemented in Rust, inspired by APFS architecture. The project is at a critical inflection point: we need to make the B-tree implementation "omap-aware" so that every node mutation goes through the Object Map indirection layer, enabling proper checkpoint rollback and future snapshots.

---

## Project Location & Key Files

**Root**: `/home/neindev8/Documentos/engram-fs`
**Image**: `/home/neindev8/engram.img` (8GB sparse, ENFS magic)
**Mountpoint**: `/mnt/engram` (FUSE, may or may not be mounted)
**Binary**: `./target/release/engram-fs`

### Architecture Documents (READ THESE FIRST)
| File | Purpose |
|---|---|
| `CONTRACT.md` | Non-negotiable filesystem invariants (refcounting, CoW, crash safety, space discipline) |
| `DESIGN.md` | Architecture principles, engineering standards, what we adopt/avoid from APFS |
| `ROADMAP.md` | 8 sprints, 15 phases. We are in Sprint 3, Phase 9.2 |
| `CHANGELOG.md` | Complete implementation log with per-phase details |
| `SPRINT_2_1_ERRATA.md` | Bug found during Sprint 2 QA (checkpoint_format slot bug, fixed) |

### Source Files (~11,300 lines total, 146 passing tests)

**Core storage layer** (stable, don't touch unless necessary):
| File | Lines | What it does |
|---|---|---|
| `block.rs` / `block_test.rs` | 187/99 | 4096-byte block abstraction, file-backed BlockDevice |
| `bitmap.rs` / `bitmap_test.rs` | 290/122 | Bit-level allocation bitmap |
| `refcount.rs` / `refcount_test.rs` | 228/97 | Per-block reference count table |
| `allocator.rs` / `allocator_test.rs` | 252/148 | Unified allocator (bitmap + refcount combined) |
| `checksum.rs` | 62 | Shared CRC32 module (ISO 3309 polynomial) |

**B-tree — THIS IS THE FILE TO MODIFY**:
| File | Lines | What it does |
|---|---|---|
| `btree.rs` | 774 | CoW-aware B-tree. CRC32 footer per node. `always_cow` flag exists but incomplete |
| `btree_test.rs` | 318 | 15 tests including checksum verification |

**Metadata layer** (will need adaptation after B-tree changes):
| File | Lines | What it does |
|---|---|---|
| `superblock.rs` / `superblock_test.rs` | 217/49 | Superblock with `omap_root` and `next_oid` fields (already added) |
| `checkpoint.rs` / `checkpoint_test.rs` | 399/305 | 64-slot circular ring buffer. Commit, recover, list, rollback |
| `inode.rs` / `inode_test.rs` | 535/50 | Inode struct with extents, overflow chains, nanosecond timestamps |
| `directory.rs` / `directory_test.rs` | 245/154 | Directory B-tree (name → DirEntry) |

**High-level operations** (consumers of B-tree, will need adaptation):
| File | Lines | What it does |
|---|---|---|
| `volume.rs` / `volume_test.rs` | 957/727 | Volume layer: CRUD inodes, dir entries, read/write files, truncate, quota |
| `cow.rs` / `cow_test.rs` | 155/169 | CoW primitives (cow_write, cow_modify) |
| `clone.rs` / `clone_test.rs` | 109/143 | File cloning (refcount sharing, zero-copy) |
| `omap.rs` / `omap_test.rs` | 217/164 | Object Map — OID→physical B-tree wrapper. 8 tests. **Already implemented** |
| `fsck.rs` / `fsck_test.rs` | 440/156 | Offline verifier (superblock, B-tree CRC, refcount cross-check, bitmap) |
| `fuse_fs.rs` | 1109 | Full FUSE read-write implementation. Uses omap for inode tree root tracking |
| `main.rs` | 215 | CLI: mkfs, mount, mount-ro, fsck, checkpoint list/rollback |

---

## Current State: What Works and What's Broken

### What works perfectly
- Full read-write FUSE mount with files, directories, nested structures
- CRC32 on every B-tree node (hard error on corruption)
- 64-slot checkpoint ring buffer with commit/recover/list
- Object Map module (`omap.rs`) — standalone B-tree mapping OID→physical
- Offline fsck verification tool
- CLI diagnostics (`fsck`, `checkpoint list`, `checkpoint rollback`)
- Pre-allocation checks on all write paths (ENOSPC before mutation)
- Orphan block recovery on crash

### What's broken: Checkpoint Rollback
**Rollback does NOT restore filesystem state correctly.** Tested and confirmed broken.

**Root cause**: The omap currently only tracks the inode tree ROOT address (one OID → one physical address). But B-tree nodes are mutated in-place when `refcount == 1` (sole owner). When a new file is created:
1. The inode B-tree root node is modified → `always_cow` writes it to a new block ✓
2. The omap is updated to track the new root address ✓
3. BUT: child nodes of the inode tree (if splits occurred) are still written in-place
4. AND: directory B-trees are entirely physical — no omap involvement at all

**Result after rollback**: The superblock/omap restore the inode tree root to the old version, but the old root's child pointers lead to nodes that have been overwritten. Directory trees contain entries from the "future" state. Ghost entries appear (listed but empty/unreadable).

### The fix: Omap-Aware B-tree (THIS IS THE TASK)

Every B-tree node that belongs to a "virtual" tree must be tracked in the omap. When a node is modified:
1. Allocate a NEW physical block
2. Write modified node to the new block
3. Update omap: `node_OID → new_physical_address`
4. Old physical block stays intact for previous checkpoints/snapshots

This means:
- Each B-tree node gets an OID (assigned on first creation)
- Internal node `children` vector stores OIDs, not physical addresses
- `read_node` resolves OID → physical via omap, then reads from disk
- `write_node` allocates new physical block, updates omap, returns OID
- `alloc_node` gets a new OID from omap, allocates physical block, maps them
- The omap's own B-tree stays purely physical (no self-reference)

---

## Design for the Omap-Aware B-tree

### The Core Challenge

The B-tree (`btree.rs`) currently uses `BlockAddress` (u64) everywhere — root, children, read/write targets. For virtual trees, these need to become `ObjectId` (also u64) that are resolved through the omap. But:

1. **The omap itself is a B-tree.** Its own nodes cannot go through the omap (circular). So the B-tree must support TWO modes: physical (direct block addresses) and virtual (OID-based, resolved through omap).

2. **Borrow checker constraint.** If we pass `&mut ObjectMap` to B-tree methods, and `ObjectMap` internally uses a `BTree`, we hit recursive mutable borrow issues. The omap's internal tree calls `alloc_node` which would try to borrow the omap again.

3. **Children in internal nodes.** Currently `children: Vec<BlockAddress>`. In virtual mode, these are OIDs. The on-disk serialization doesn't change (both are u64 LE), but the interpretation does.

### Proposed Solution: NodeResolver Trait (or Closure-Based)

**Option A — Trait-based** (cleanest, most extensible):
```rust
trait NodeResolver {
    fn resolve(&self, id: u64) -> Result<BlockAddress, BTreeError>;
    fn allocate(&mut self, dev: &mut BlockDevice, alloc: &mut Allocator, node: &BTreeNode) -> Result<u64, BTreeError>;
    fn update(&mut self, dev: &mut BlockDevice, alloc: &mut Allocator, id: u64, node: &BTreeNode) -> Result<u64, BTreeError>;
}
```
- `PhysicalResolver` — identity mapping (id = block address). Used by omap's own tree.
- `OmapResolver` — wraps `&mut ObjectMap`. Resolve does omap lookup, allocate does omap.alloc_oid + write, update does omap.update + write to new block.
- B-tree methods take `&mut dyn NodeResolver` instead of raw alloc.

**Option B — Enum-based** (simpler, less abstraction):
```rust
enum TreeMode<'a> {
    Physical,
    Virtual(&'a mut ObjectMap),
}
```
B-tree methods take `mode: &mut TreeMode` alongside `dev` and `alloc`. Physical mode = current behavior. Virtual mode = resolve/allocate through omap.

**Option C — Pass omap optionally** (minimal change):
B-tree methods get `omap: Option<&mut ObjectMap>`. When `Some`, all node operations go through it. When `None`, direct physical addressing.

**Recommended: Option B** (or a simplified Option A). It's explicit about the two modes, avoids trait boilerplate, and keeps the borrow checker happy because the omap is only borrowed when the tree is in Virtual mode — the omap's own internal tree is always in Physical mode, so no circular borrow.

### Key Code Paths to Modify in btree.rs

1. **`read_node(dev, addr)`** → becomes `read_node(dev, id, mode)`:
   - Physical: `dev.read_block(id, &mut buf)` (current behavior)
   - Virtual: `let phys = omap.lookup(id)?; dev.read_block(phys, &mut buf)`

2. **`write_node(dev, alloc, addr, node)`** → becomes `write_node(dev, alloc, id, node, mode)`:
   - Physical + sole owner: write in place (current)
   - Physical + shared: CoW, alloc new block, unref old (current)
   - Virtual: ALWAYS allocate new physical block, write there, `omap.update(id, new_phys)`. Never in-place. Old block preserved.

3. **`alloc_node(dev, alloc, node)`** → becomes `alloc_node(dev, alloc, node, mode)`:
   - Physical: alloc block, write, return block addr (current)
   - Virtual: alloc block, write, `omap.alloc_oid(phys_addr)`, return OID

4. **`insert()` / `insert_recursive()`**:
   - All child addresses in internal nodes are IDs (physical or virtual depending on mode)
   - Split creates new nodes via `alloc_node` → gets proper IDs
   - Root address after insert = ID (physical addr or OID)

5. **`BTree.root`** field: In virtual mode, this is an OID. In physical mode, a BlockAddress. Both are u64. The interpretation depends on the mode. The B-tree struct doesn't need to know — callers manage the distinction.

### What Changes in Callers

After btree.rs is omap-aware:

- **`omap.rs`**: Uses `BTree` in Physical mode (no changes needed — it already uses plain B-tree)
- **`volume.rs`**: `inode_tree` switches to Virtual mode. Directory B-trees also switch to Virtual mode. Every tree operation passes the omap.
- **`directory.rs`**: `Directory.tree` operations need omap passed through.
- **`fuse_fs.rs`**: Checkpoint sync updates omap root + next_oid in superblock.
- **`fsck.rs`**: Verification must resolve OIDs through omap to find physical blocks.
- **`checkpoint.rs`**: `recover_orphans` must walk omap to find reachable blocks.

### What Does NOT Change
- On-disk B-tree node format (unchanged — same header, entries, CRC32 footer)
- On-disk serialization of children (u64 LE — whether physical addr or OID)
- Block allocation, bitmap, refcount mechanisms
- Superblock format (omap_root and next_oid fields already present)
- The omap module itself (its internal B-tree stays physical)

---

## Invariants That Must Hold After This Refactor

1. **146 existing tests must pass.** Zero regressions.
2. **Physical trees (omap's own B-tree) behave exactly as before.** No performance regression.
3. **Virtual trees never write in-place.** Every node mutation = new physical block + omap update.
4. **Old physical blocks survive after omap update.** This is what makes rollback work.
5. **After rollback, mounting produces the exact state from that checkpoint.** No ghost entries, no corrupted data.
6. **CRC32 verification still happens on every read.** The omap resolution layer is transparent to checksums.

---

## Rollback Test Protocol (Validation After Implementation)

```bash
# 1. Format fresh image
engram-fs mkfs /home/neindev8/engram.img 2097152

# 2. Mount, create STATE A (files + dirs), unmount
engram-fs mount /home/neindev8/engram.img /mnt/engram
echo "state_A" > /mnt/engram/file_a.txt
mkdir /mnt/engram/dir_a && echo "nested" > /mnt/engram/dir_a/inner.txt
fusermount -u /mnt/engram

# 3. Record checkpoint list (should show seq 1 = format, seq 2 = state A)
engram-fs checkpoint list /home/neindev8/engram.img

# 4. Mount, create STATE B (more files), unmount
engram-fs mount /home/neindev8/engram.img /mnt/engram
echo "state_B" > /mnt/engram/file_b.txt
mkdir /mnt/engram/dir_b && echo "nested_b" > /mnt/engram/dir_b/inner_b.txt
fusermount -u /mnt/engram

# 5. Rollback to seq 2 (STATE A)
engram-fs checkpoint rollback /home/neindev8/engram.img 2

# 6. Mount and verify: file_a.txt EXISTS, file_b.txt DOES NOT EXIST,
#    dir_a/ EXISTS, dir_b/ DOES NOT EXIST. No ghost entries.
engram-fs mount /home/neindev8/engram.img /mnt/engram
ls /mnt/engram/              # should show ONLY file_a.txt and dir_a/
cat /mnt/engram/file_a.txt   # should show "state_A"
cat /mnt/engram/file_b.txt   # should FAIL (not found)

# 7. fsck must report CLEAN after rollback
engram-fs fsck /home/neindev8/engram.img
```

---

## How to Continue

1. **Read** `CONTRACT.md` and `DESIGN.md` in the project files for invariants and standards.
2. **Read** `btree.rs` (774 lines) — understand `read_node`, `write_node`, `alloc_node`, `insert_recursive`, `delete`. Note the `always_cow` flag.
3. **Read** `omap.rs` (217 lines) — understand the ObjectMap API.
4. **Implement** the TreeMode enum or NodeResolver approach in `btree.rs`.
5. **Update** `volume.rs` and `directory.rs` to pass omap through to B-tree operations.
6. **Update** `fuse_fs.rs` checkpoint sync.
7. **Update** `fsck.rs` and `checkpoint.rs` orphan recovery to resolve through omap.
8. **Run** `cargo test --lib` — all 146 tests must pass.
9. **Run** the rollback test protocol above.
10. **Breaking format change** — image requires reformat after this.

The project uses a project-level system prompt that enforces zero-tolerance engineering standards. All changes must be minimal, surgical, and directly justified. No speculative refactors. Every delivered state must compile and run.
---

## Sprint 3 Completion: Validated Invariants (2026-02-08)

**Status: ✅ COMPLETE.** All objectives achieved, rollback verified, fsck clean.

### What is now guaranteed by design

1. **Virtual tree immutability.** Every B-tree node in virtual trees (inode tree,
   directory trees) is write-once. Mutations always allocate a new physical block
   and update the omap. Old blocks are never overwritten. This is enforced by
   `write_node_omap()` and `alloc_node_omap()` in `btree.rs`.

2. **Checkpoint rollback correctness.** Restoring a checkpoint's superblock
   restores its `omap_root` → which resolves to the physical blocks that existed
   at checkpoint time → which contain the exact directory/inode state from that
   moment. No ghost entries, no stale pointers, no partial state.

3. **Orphan reclamation after rollback.** Blocks allocated after the target
   checkpoint are unreachable from the restored tree. `recover_orphans()` walks
   the full reachable set (omap entries + inode tree + directory trees + data
   extents + overflow chains) and frees anything allocated-but-unreachable.
   Validated: 44 blocks reclaimed in the STATE A/B rollback test.

4. **Physical/virtual separation.** The omap's own B-tree operates in purely
   physical mode (no self-reference). All payload trees operate in virtual mode.
   No circular dependency. The borrow checker enforces this at compile time
   (physical methods take no `ObjectMap`; virtual methods require `&mut ObjectMap`).

5. **Zero-regression integration.** All 146 unit tests pass. Existing physical
   B-tree paths (`insert`, `delete`, `search`, `for_each`, `walk_all`) are
   unchanged — the `_with_omap` variants are additive, not replacement.

### Validated test evidence

```
# Unit tests
test result: ok. 146 passed; 0 failed; 0 ignored

# Rollback test
STATE A: file_a.txt + dir_a/inner.txt     ← created, checkpointed
STATE B: file_b.txt + dir_b/inner_b.txt   ← created, checkpointed
Rollback to STATE A:
  file_a.txt: EXISTS, content = "state_A"  ✓
  dir_a/inner.txt: EXISTS, content = "nested"  ✓
  file_b.txt: NOT FOUND                    ✓
  dir_b/: NOT FOUND                        ✓
  Orphan recovery: 44 blocks reclaimed     ✓
  fsck: CLEAN (0 refcount mismatches, 0 bitmap errors)  ✓
```

### What this unlocks for Sprint 4

The omap indirection layer is the prerequisite for snapshots:
- **Snapshot create** = copy omap root + refcount-increment shared nodes. O(1).
- **Snapshot mount** = read-only FUSE with frozen omap root. Existing code handles this.
- **Snapshot delete** = walk snapshot omap, decrement refcounts, free rc=0 blocks.
- **Snapshot space accounting** = diff two omap states to find exclusive blocks.

The mechanism is identical to checkpoint rollback but with named, user-visible
access points instead of ring-buffer slots.

---

## Prompt to Start New Chat

Copy-paste this into the new conversation:

---

Continuamos ENGRAM-fs Sprint 3 Phase 9.2. El proyecto está en `/home/neindev8/Documentos/engram-fs/`.

**Contexto rápido:** ENGRAM-fs es un filesystem virtual en Rust inspirado en APFS. Tiene FUSE read-write funcional, 146 tests pasando, checkpoint ring buffer de 64 slots, y un Object Map (omap.rs) que mapea OID→physical address. El problema actual: el checkpoint rollback NO funciona correctamente porque los B-trees (inode tree, directory trees) mutan nodos in-place cuando refcount=1. Al hacer rollback, el superblock apunta a nodos que ya fueron sobreescritos. Necesitamos que TODA mutación de B-tree en árboles "virtuales" pase por el omap — siempre allocar bloque nuevo, actualizar omap, nunca write-in-place.

**Archivos a leer antes de codear:**
1. `HANDOFF_SPRINT3.md` — Diseño completo del refactor, análisis de opciones, code paths a modificar, invariantes, protocolo de test
2. `CONTRACT.md` y `DESIGN.md` — Invariantes no-negociables del filesystem (en el contexto del proyecto, no hace falta leerlos con herramienta)
3. `src/btree.rs` (774 líneas) — El archivo principal a modificar
4. `src/omap.rs` (217 líneas) — El Object Map que ya existe

**La tarea:** Implementar un mecanismo (TreeMode enum o similar) en btree.rs para que los árboles virtuales resuelvan direcciones vía omap y nunca escriban in-place. Luego actualizar volume.rs, directory.rs, fuse_fs.rs, fsck.rs y checkpoint.rs para pasar el omap a las operaciones de B-tree. Al final, el rollback test (crear archivos → checkpoint → crear más archivos → checkpoint → rollback al primero → montar → solo los archivos originales deben existir) debe pasar limpio.

**IMPORTANTE sobre gestión de contexto:** Este refactor toca muchos archivos. Para evitar que la respuesta se corte por límite de longitud ("Claude no puede generar la respuesta"), trabaja en incrementos pequeños y verificables: un archivo a la vez, compilar después de cada cambio, no intentar modificar todo en una sola respuesta. Si ves que vas a necesitar más de ~3 archivos en una respuesta, para y pregunta antes de continuar. Prioriza siempre dejar el código en estado compilable entre cada paso.

---
