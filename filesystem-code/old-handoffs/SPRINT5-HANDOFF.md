# ENGRAM-fs Sprint 5 — Handoff Document
## Clones + Scale
### Generated: 2026-02-09

---

## Estado actual (post Sprint 4)

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.7.0                         |
| Tests               | 178 passing, 0 failing         |
| Source lines         | 12,504 (33 files in src/)      |
| Modules             | 17 public modules              |
| fsck                | CLEAN en todas las imagenes    |
| Bug conocido        | Ninguno (stale CoW fix mergeado) |

### Sprints completados

| Sprint | Scope                         | Tests al cierre |
|--------|-------------------------------|-----------------|
| 1      | Hardening (CRC, pre-alloc, crash recovery, fsck) | 79 |
| 2      | Checkpoint v2 (64-slot ring, rollback)            | 110 |
| 3      | Object Map (omap-aware B-tree, FUSE, fsck)        | 146 |
| 4      | Snapshots (create/delete/mount/space/fsck)         | 177 |
| 4+     | Stale CoW fix + fsck UX rewrite                   | 178 |

### Cambios post-Sprint 4 (ya mergeados)

1. **Stale CoW block leak fix** - `omap.rs`, `btree.rs`
   - `ObjectMap` acumula stale blocks en `Vec<BlockAddress>`
   - `omap.update()` registra `old_phys` automáticamente
   - `BTree::write_node` con `always_cow=true` registra old addr en `stale_blocks`
   - `omap.flush()` drena ambas fuentes, deduplica, y `unref_block()` post durability barrier
   - Test: `fsck_clean_after_omap_cow_churn` (30 inserts + 15 updates + 10 deletes)

2. **fsck report UX** - `fsck.rs`, `main.rs`
   - Verdict-first layout, secciones (Filesystem/Allocator/Snapshots)
   - Details truncados a 10 con `(+N more)`
   - Image path en CLI output

---

## Sprint 5 Scope

Del ROADMAP.md:
```
Sprint 5 (Clones+Scale): 10.1 -> 10.2 -> 11.1
```

**Tres fases:**

| Fase | Nombre                           | Estimación | Dependencias   |
|------|----------------------------------|------------|----------------|
| 10.1 | FUSE clone (`copy_file_range`)   | ~150 LOC   | clone.rs existe |
| 10.2 | Directory clone (recursivo)      | ~200 LOC   | 10.1            |
| 11.1 | Extent Reference B-tree          | ~500 LOC   | Ninguna         |

---

## Fase 10.1 — FUSE Clone via `copy_file_range`

### Objetivo
Exponer `clone_file()` (ya implementado en `clone.rs`) a través de FUSE.
El usuario final debe poder hacer:
```bash
cp --reflink=always original.txt clone.txt
```
Y que no se dupliquen datos (solo metadata + refcount increment).

### Estado actual

**Lo que ya existe:**
- `clone.rs:clone_file()` — crea inode nuevo, comparte extents, incrementa refcounts
- `clone.rs:release_file_blocks()` — decrementa refcounts al borrar
- 5 tests de clone (share, survive delete, reclaim, multiple clones, dir fails)
- `fuser 0.15` tiene `fn copy_file_range()` en el trait `Filesystem`

**Lo que falta:**
1. `clone_file()` usa path no-omap (`vol.get_inode`, `vol.create_inode`, `vol.update_inode`)
2. Necesita variante omap-aware: `clone_file_with_omap()`
3. Implementar `copy_file_range` en `fuse_fs.rs`
4. Registrar entry en directorio destino (clone_file solo crea inode, no dir entry)
5. Tests: clone via FUSE, fsck clean post-clone, clone + snapshot interaction

### Plan de implementación

#### Paso 1: `clone_file_with_omap()` en `clone.rs`

```
clone_file_with_omap(dev, alloc, vol, omap, source_id) -> Result<Inode>
```

Igual que `clone_file()` pero usando:
- `vol.get_inode_with_omap()` para leer source
- `vol.create_inode_with_omap()` para crear clone
- `vol.update_inode_with_omap()` para persistir extents

Los `cow::clone_block()` (refcount increment) no cambian — operan sobre direcciones físicas.

**Archivo:** `src/clone.rs`
**Estimación:** ~30 LOC

#### Paso 2: `copy_file_range` en `fuse_fs.rs`

Firma del trait en fuser 0.15:
```rust
fn copy_file_range(
    &mut self, req: &Request,
    src_ino: u64, src_fh: u64, src_offset: i64,
    dest_ino: u64, dest_fh: u64, dest_offset: i64,
    len: u64, flags: u32,
    reply: ReplyWrite,
)
```

Semántica para reflink clone:
- Si `src_offset == 0` y `dest_offset == 0` y `len >= src_size`: clone completo
- Caso parcial (range clone): NO implementar en Sprint 5, devolver ENOSYS
- El clone completo:
  1. Lock state
  2. Leer source inode
  3. Verificar que dest inode existe y está vacío (o truncar)
  4. Compartir extents + incrementar refcounts
  5. Actualizar dest inode con extents/size del source
  6. Reply con bytes "copiados"

**Decisión importante:** `cp --reflink` llama `copy_file_range` DESPUÉS de crear el archivo destino (via `create`). El archivo destino ya existe cuando llega `copy_file_range`. No necesitamos crear inode ni dir entry — solo compartir los bloques.

Esto simplifica mucho: `copy_file_range` = leer source extents → `clone_block()` cada bloque → copiar extents al dest inode → update dest.

**Archivo:** `src/fuse_fs.rs`
**Estimación:** ~60 LOC

#### Paso 3: Tests

| Test | Qué verifica |
|------|-------------|
| `clone_file_with_omap_basic` | Clone omap-aware comparte bloques |
| `clone_with_omap_survives_delete` | Delete original, clone lee OK |
| `fsck_clean_after_clone_with_omap` | fsck CLEAN post-clone omap-aware |
| `clone_and_cow_diverge` | Write al clone genera CoW, original intacto |

**Archivo:** `src/clone_test.rs`
**Estimación:** ~60 LOC

### Archivos a tocar
- `src/clone.rs` — agregar `clone_file_with_omap()`
- `src/clone_test.rs` — 4 tests nuevos
- `src/fuse_fs.rs` — implementar `copy_file_range`

### Riesgos
- **Range clone parcial**: `cp --reflink` en algunos kernels puede hacer ranges parciales. Sprint 5 solo soporta full-file clone; range parcial devuelve ENOSYS y `cp` hace fallback a copy normal.
- **Flags**: el argumento `flags` puede incluir `COPY_FILE_RANGE_DONT_COPY` u otros. Ignorar flags desconocidos, solo actuar en clone semántica.

---

## Fase 10.2 — Directory Clone (Recursivo)

### Objetivo
Clonar un directorio = clonar recursivamente todos sus archivos y subdirectorios.
Cada archivo se clona sin copiar datos (refcount increment).
La estructura de directorio sí se duplica (metadata).

### Estado actual

- `CloneError::NotAFile` ya existe — `clone_file()` rechaza directorios
- No hay ningún `clone_directory()` implementado
- CONTRACT S3: "Clones include directories"

### Plan de implementación

#### Paso 1: `clone_directory_with_omap()` en `clone.rs`

```
clone_directory_with_omap(
    dev, alloc, vol, omap,
    source_dir_id, dest_parent_id, dest_name
) -> Result<Inode>
```

Algoritmo:
1. Crear directorio destino en `dest_parent_id` con nombre `dest_name`
2. Listar entries del source dir
3. Para cada entry:
   - Si `File` → `clone_file_with_omap()` + `add_dir_entry_with_omap()` en dest dir
   - Si `Directory` → recursión: `clone_directory_with_omap()` con dest = nuevo dir
4. Retornar inode del directorio clonado

**Interrupción segura:** Si falla a mitad, el clon parcial es un directorio válido con un subconjunto de entries. fsck lo verá como CLEAN (todos los refcounts son correctos para lo que existe).

**Archivo:** `src/clone.rs`
**Estimación:** ~80 LOC

#### Paso 2: CLI `clone` command

```bash
engram-fs clone <image> <src_path> <dest_path>
```

Necesita:
- Resolver paths a inode IDs (walk directorio desde root)
- Llamar `clone_file_with_omap` o `clone_directory_with_omap` según tipo
- Commit checkpoint post-clone

**Archivo:** `src/main.rs`
**Estimación:** ~50 LOC

#### Paso 3: Tests

| Test | Qué verifica |
|------|-------------|
| `clone_directory_basic` | Dir clone tiene mismos archivos |
| `clone_directory_nested` | Subdirectorios clonados recursivamente |
| `clone_directory_cow_independent` | Write en archivo clonado no afecta original |
| `fsck_clean_after_dir_clone` | fsck CLEAN post-clone recursivo |
| `clone_directory_space_efficiency` | Bloques de datos compartidos (free_count ~igual) |

**Archivo:** `src/clone_test.rs`
**Estimación:** ~120 LOC

### Archivos a tocar
- `src/clone.rs` — `clone_directory_with_omap()`
- `src/clone_test.rs` — 5 tests nuevos
- `src/main.rs` — CLI `clone` command
- `src/volume.rs` — posiblemente necesite `resolve_path()` helper (walk path → inode id)

### Riesgos
- **Stack depth en recursión:** Directorios muy anidados podrían stackoverflow. Mitigación: iterativo con stack explícito si depth > 100.
- **Atomicidad:** Un clone de directorio grande no es atómico. Si falla a mitad, queda un clon parcial. CONTRACT permite esto ("partial clone is valid, just incomplete").

---

## Fase 11.1 — Extent Reference B-tree

### Objetivo
Reemplazar el flat refcount array (`RefcountTable` en `refcount.rs`) por un B-tree
que solo almacena entries para bloques con `refcount >= 2`.

**Motivación:** El array plano usa 4 bytes por bloque. Para un container de 1TB
(262M bloques a 4K) = 1GB de metadata de refcount. Con B-tree, solo los bloques
compartidos (por clone o snapshot) tienen entries. En un workload típico sin clones,
el B-tree está vacío.

### Estado actual

**Lo que existe:**
- `refcount.rs` — `RefcountTable`: array plano en memoria, flush/load a disco
  - `get(addr) -> u32`, `set(addr, val)`, `increment(addr)`, `decrement(addr)`
  - `is_shared(addr) -> bool` (rc > 1)
  - Almacena 1024 refcounts por bloque (4096 / 4 bytes)
- `allocator.rs` — `Allocator` usa `RefcountTable` internamente
  - `alloc()`: bitmap + refcount = 1
  - `ref_block()`: refcount++
  - `unref_block()`: refcount--; if 0 → bitmap free
  - `refcount(addr)`: lectura directa
  - `is_shared(addr)`: delegado a refcount table
- Todos los callers acceden refcounts vía `Allocator`, nunca directamente

**Invariante CONTRACT S1:**
> Refcount = 0 → block is free (bitmap marks free immediately).
> Refcount = 1 → sole owner (implicit, no entry needed in B-tree).
> Refcount > 1 → shared (B-tree entry exists).

### Plan de implementación

#### Paso 1: Diseño del B-tree de refcounts

**Key:** `BlockAddress` (u64, 8 bytes) — dirección física del bloque
**Value:** `u32` (4 bytes) — refcount (solo almacenado cuando >= 2)

**Semántica:**
- No entry en B-tree → refcount implícito = 1 (si bitmap dice "used") o 0 (si bitmap dice "free")
- Entry con value >= 2 → refcount explícito
- Nunca almacenar entry con value 0 o 1 (borrar al decrementar a 1, nunca insertar para 1)

**Esto usa el B-tree existente** (`BTree` en `btree.rs`) con CoW normal (no omap, no versioned).
El root del B-tree se almacena en el superblock (nuevo campo).

#### Paso 2: `RefcountBTree` struct

```rust
pub struct RefcountBTree {
    tree: BTree,
}

impl RefcountBTree {
    fn get(&self, dev, addr) -> Result<u32>     // lookup; NotFound → 1
    fn set(&mut self, dev, alloc, addr, val)     // insert/update/delete
    fn increment(&mut self, dev, alloc, addr)    // get + set(rc+1)
    fn decrement(&mut self, dev, alloc, addr)    // get + set(rc-1); if 1 → delete
    fn is_shared(&self, dev, addr) -> bool       // lookup; NotFound → false
}
```

**Archivo nuevo:** `src/refcount_btree.rs`
**Estimación:** ~150 LOC

#### Paso 3: Swap en `Allocator`

El `Allocator` hoy tiene:
```rust
pub struct Allocator {
    bitmap: Bitmap,
    refcounts: RefcountTable,  // ← reemplazar
    txn_blocks: HashSet<BlockAddress>,
}
```

Opciones:
- **A) Reemplazo directo:** `RefcountTable` → `RefcountBTree`. El array plano deja de existir.
- **B) Detrás de trait:** Trait `RefcountStore` con impls `RefcountTable` y `RefcountBTree`. Feature flag o config en mkfs.

**Recomendación:** Opción A para Sprint 5 (reemplazo directo). El array plano no tiene
usuarios fuera de `Allocator`. Si en el futuro se necesita fallback, se puede agregar el trait.

**Cambio en Allocator:**
- Constructor cambia: recibe root del B-tree en vez de `refcount_start`
- `flush()` ya no flushea refcount table (el B-tree se persiste via CoW automáticamente)
- `load()` carga desde root del B-tree
- Todos los métodos públicos mantienen la misma firma

**Estimación:** ~100 LOC de cambios en `allocator.rs`

#### Paso 4: Superblock + mkfs + checkpoint

- Nuevo campo en `Superblock`: `refcount_tree_root: BlockAddress`
- `refcount_start` y `refcount_block_count` pasan a ser 0 (no se usan)
- `mkfs()` no reserva bloques para refcount table; crea B-tree vacío
- `checkpoint_commit()` persiste `refcount_tree_root` en superblock

**Nota:** Esto es un **breaking change** en el formato on-disk. Las imágenes existentes
creadas con refcount array no serán compatibles. Se necesita version bump o tool de migración.

**Estimación:** ~50 LOC

#### Paso 5: Eliminar código viejo

- `refcount.rs` se puede mantener por backward compat o eliminar
- `refcount_test.rs` se reescribe para `RefcountBTree`
- `fsck.rs` necesita ajustar: hoy construye refcounts en un `HashMap<BlockAddress, u32>` y compara contra `alloc.refcount()`. La lógica no cambia — `alloc.refcount()` sigue existiendo, solo la implementación interna es diferente.

**Estimación:** ~100 LOC de cleanup

#### Paso 6: Tests

| Test | Qué verifica |
|------|-------------|
| `refcount_btree_default_is_one` | Bloque sin entry → rc=1 |
| `refcount_btree_increment_creates_entry` | rc 1→2 crea entry en B-tree |
| `refcount_btree_decrement_to_one_deletes` | rc 2→1 elimina entry |
| `refcount_btree_decrement_to_zero` | rc 1→0 confirma liberación |
| `refcount_btree_many_shared_blocks` | 1000 bloques compartidos |
| `clone_with_btree_refcounts` | Clone end-to-end con nuevo allocator |
| `snapshot_with_btree_refcounts` | Snapshot create/delete con nuevo allocator |
| `fsck_clean_with_btree_refcounts` | fsck CLEAN con refcount B-tree |
| `large_volume_refcount_btree` | 100K bloques, pocos shared → B-tree chico |

**Estimación:** ~200 LOC de tests

### Archivos a tocar
- `src/refcount_btree.rs` — **nuevo** (~150 LOC)
- `src/allocator.rs` — swap RefcountTable → RefcountBTree (~100 LOC)
- `src/superblock.rs` — nuevo campo `refcount_tree_root` (~20 LOC)
- `src/fuse_fs.rs` — actualizar mkfs/mount para nuevo allocator (~30 LOC)
- `src/checkpoint.rs` — persistir refcount_tree_root (~10 LOC)
- `src/fsck.rs` — sin cambios funcionales (usa `alloc.refcount()`)
- Tests: nuevo `refcount_btree_test.rs` + updates a existentes

### Riesgos

- **Breaking change on-disk:** Imágenes v0.7 incompatibles con v0.8. Necesita version check en superblock o migración tool.
- **Performance regression:** El B-tree tiene overhead por-lookup vs array O(1). Para workloads sin clones/snapshots (rc siempre 1), nunca se hace lookup (bitmap es suficiente). Para workloads con sharing, el B-tree es más eficiente en espacio pero O(log N) por lookup. Benchmarks obligatorios post-implementación.
- **fsck refcount walk:** Hoy fsck puede leer todos los refcounts en O(N) secuencial. Con B-tree, necesita `for_each()` del B-tree, que ya existe. Sin cambio funcional pero distinto pattern de I/O.

---

## Secuencia de ejecución recomendada

```
Semana 1:  10.1a  clone_file_with_omap()              [clone.rs]
           10.1b  copy_file_range en FUSE              [fuse_fs.rs]
           10.1c  Tests clone omap-aware               [clone_test.rs]
           ---    Checkpoint: cp --reflink funciona     [manual test]

Semana 2:  10.2a  clone_directory_with_omap()          [clone.rs]
           10.2b  CLI `clone` command                   [main.rs]
           10.2c  resolve_path() helper                 [volume.rs]
           10.2d  Tests dir clone                       [clone_test.rs]
           ---    Checkpoint: dir clone end-to-end      [manual test]

Semana 3:  11.1a  RefcountBTree struct + ops            [refcount_btree.rs NEW]
           11.1b  Tests unitarios RefcountBTree         [refcount_btree_test.rs]
           11.1c  Swap en Allocator                     [allocator.rs]
           11.1d  Superblock + mkfs + checkpoint        [superblock.rs, fuse_fs.rs]
           ---    Checkpoint: `cargo test` all green    [178+ tests]

Semana 4:  11.1e  Cleanup refcount.rs viejo             [refcount.rs]
           11.1f  Integration tests (clone+snap+fsck)   [fsck_test.rs, clone_test.rs]
           11.1g  Performance comparison                [bench script]
           ---    Checkpoint: Sprint 5 DONE
```

---

## Precondiciones para Sprint 5

### Ya resueltas
- [x] Clone básico funciona (`clone.rs`, 5 tests)
- [x] Object Map estable (Sprint 3)
- [x] Todas las operaciones `*_with_omap` existen en `volume.rs`
- [x] Stale CoW block leak corregido (deferred free en `omap.flush()`)
- [x] fsck snapshot-aware y omap-aware
- [x] `fuser 0.15` tiene `copy_file_range` en el trait
- [x] B-tree CoW funciona con `always_cow` y sin (requerido para refcount B-tree)

### A validar antes de empezar
- [ ] `cp --reflink=always` en Linux con FUSE: verificar que el kernel envía `FUSE_COPY_FILE_RANGE` cuando el FS lo soporta (requiere `FUSE_CAP_COPY_FILE_RANGE` flag o que fuser lo habilite automáticamente)
- [ ] `fuser 0.15` trait: confirmar firma exacta de `copy_file_range` y qué reply type usa
- [ ] Decidir si 11.1 (refcount B-tree) es breaking change aceptable o necesita migration path

---

## Métricas de éxito del Sprint

| Criterio | Condición |
|----------|-----------|
| Clone FUSE | `cp --reflink=always f1 f2` no duplica bloques |
| Dir clone | `engram-fs clone img /dir /dir_copy` funciona recursivo |
| Refcount scale | Container de 1M bloques usa < 1 bloque de refcount metadata (sin clones) |
| fsck CLEAN | Todas las operaciones nuevas dejan fsck limpio |
| Tests | >= 200 tests, 0 failing |
| Regresión | Todos los 178 tests actuales siguen pasando |

---

## Inventario de archivos (estado actual)

### Core (sin cambios previstos en Sprint 5)
| Archivo | LOC | Nota |
|---------|-----|------|
| `btree.rs` | 1,101 | Estable. stale_blocks ya integrado |
| `omap.rs` | 369 | Estable. Deferred free integrado |
| `snapshot.rs` | 620 | Estable. Sprint 4 completo |
| `fsck.rs` | 749 | Estable. Solo si cambia allocator internals |
| `checkpoint.rs` | 555 | Minor: persistir refcount_tree_root |
| `cow.rs` | 155 | Sin cambios |
| `block.rs` | 304 | Sin cambios |
| `bitmap.rs` | 319 | Sin cambios |
| `inode.rs` | 535 | Sin cambios |
| `directory.rs` | 375 | Sin cambios |

### Modificados en Sprint 5
| Archivo | LOC actual | Cambios |
|---------|-----------|---------|
| `clone.rs` | 109 | +`clone_file_with_omap` +`clone_directory_with_omap` |
| `fuse_fs.rs` | 1,164 | +`copy_file_range` impl |
| `allocator.rs` | 273 | Swap `RefcountTable` → `RefcountBTree` |
| `superblock.rs` | 224 | +`refcount_tree_root` field |
| `volume.rs` | 1,481 | +`resolve_path()` helper |
| `main.rs` | 412 | +CLI `clone` command |

### Nuevos en Sprint 5
| Archivo | LOC estimado | Contenido |
|---------|-------------|-----------|
| `refcount_btree.rs` | ~150 | `RefcountBTree` struct + ops |
| `refcount_btree_test.rs` | ~200 | Tests unitarios + integración |

---

## Deuda técnica conocida (no bloquea Sprint 5)

1. **`refcount.rs` flat array** — se elimina o se mantiene como legacy en 11.1
2. **FUSE stubs** — `mknod`, `symlink`, `link` devuelven ENOSYS (Sprint 6: POSIX)
3. **`setattr` parcial** — solo maneja truncate; mode/uid/gid ignorados
4. **FUSE single-threaded** — global mutex (Sprint 6: 11.3)
5. **No data checksums** — metadata only (Sprint 7: Phase 13)
6. **`..` parent hardcoded** — readdir devuelve `..` apuntando a self
7. **Warnings existentes** — 3 warnings (unused import en snapshot_test, unused mut en omap_test)

---

## Sprint 5 — Final Status

| Metric              | Value                                     |
|---------------------|-------------------------------------------|
| Status              | **COMPLETE**                              |
| Tests               | 213 passing, 0 failing                    |
| Warnings            | 0                                         |
| Build               | clean (`cargo build`, `cargo test`)       |
| On-disk             | Superblock v2 (breaking vs v0.7.0)        |

### Features delivered

| Block | Phase | Feature                                         | Tests |
|-------|-------|------------------------------------------------|-------|
| 1     | 10.1a | `clone_file_with_omap()`                       | +4    |
| 2     | 10.1b | FUSE `copy_file_range` + `clone_blocks_to_existing` | +3 |
| 3     | 10.2  | Directory clone + `resolve_path_with_omap` + CLI | +8  |
| 4     | 11.1a | `RefcountBTree` struct + unit tests            | +9    |
| 5     | 11.1b | Allocator swap + superblock v2 + `insert_raw`/`delete_raw` | +2 |
| 6     | 11.1c | Integration tests + fsck B-tree awareness      | +8    |
| polish|       | EOPNOTSUPP + HashSet dirty + dirty_count test  | +1    |
| **Total** |   |                                                | **+35** |

### Architecture decisions

1. **Circular dependency** (Allocator↔BTree): resolved with `insert_raw(bitmap)`/`delete_raw(bitmap)` — B-tree node allocation goes through Bitmap directly, not Allocator.
2. **Hybrid cache**: `Vec<u32>` in-memory (fast O(1) random access) + B-tree on-disk (only rc≥2 entries). API unchanged.
3. **Dirty tracking**: `HashSet<BlockAddress>` instead of `Vec<bool>` — O(k) memory where k = modified blocks per checkpoint.
4. **copy_file_range**: full-file only. Partial → EOPNOTSUPP (userland fallback). Flags≠0 → EINVAL.

### Known limits (not blockers)

- Refcount cache is full-volume RAM (`Vec<u32>`) — paged/LRU cache is Sprint 6 scope.
- `refcount.rs` (flat table) kept for API compat — not used at runtime.
- Clone-inside-self not detected in CLI — depth guard (128) prevents infinite recursion but doesn't give a clean error.
