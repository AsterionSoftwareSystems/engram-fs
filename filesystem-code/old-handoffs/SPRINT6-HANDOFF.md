# ENGRAM-fs Sprint 6 — Handoff Document
## fsck Metadata Awareness + Sparse Cache
### Generated: 2026-02-09

---

## Estado actual (post Sprint 5)

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.7.1                         |
| Tests               | 213 passing, 0 failing         |
| Modules             | 18 public modules              |
| fsck                | CLEAN en todas las imagenes    |
| Bug conocido        | Ninguno                        |

### Sprints completados

| Sprint | Scope                                             | Tests al cierre |
|--------|---------------------------------------------------|-----------------|
| 1      | Hardening (CRC, pre-alloc, crash recovery, fsck)  | 79  |
| 2      | Checkpoint v2 (64-slot ring, rollback)             | 110 |
| 3      | Object Map (omap-aware B-tree, FUSE, fsck)         | 146 |
| 4      | Snapshots (create/delete/mount/space/fsck)          | 177 |
| 4+     | Stale CoW fix + fsck UX rewrite                    | 178 |
| 5      | Clones + Scale (reflink, copy_file_range, rc B-tree)| 213 |

---

## Sprint 6 Scope

Del ROADMAP.md — Sprint 6 scope was defined by two known limits from Sprint 5:
1. Refcount cache is full-volume RAM (`Vec<u32>` = 4 bytes/block) — needs sparse/paged approach
2. fsck false-positive warnings after snapshots — metadata blocks not tracked in `computed_refs`

Plus a bug discovered during Sprint 6 work:
3. `ref_all_blocks` double-counting directory B-tree nodes (omap entries + tree walk)

**Tres entregables:**

| Entregable | Nombre                           | Archivos       |
|------------|----------------------------------|----------------|
| 1          | Sparse HashMap refcount cache    | allocator.rs   |
| 2          | fsck metadata-aware computed_refs| fsck.rs        |
| 3          | ref_all_blocks double-counting fix| snapshot.rs   |

---

## Entregable 1 — Sparse HashMap Refcount Cache

### Problema
`Vec<u32>` con un slot por bloque del volumen. En un volumen de 1M bloques = 4 MB de RAM solo para refcounts, aunque solo ~100 bloques sean compartidos.

### Solucion
`HashMap<BlockAddress, u32>` — solo almacena bloques con rc no-default.

**Default derivado del bitmap:**
- Bitmap dice "usado" → rc = 1
- Bitmap dice "libre" → rc = 0
- Si hay entry en HashMap → usa ese valor

### Cambios en allocator.rs

1. **`cache: HashMap<BlockAddress, u32>`** reemplaza `refcounts: Vec<u32>`
2. **`cache_get(addr)`** — busca en HashMap, si no existe deriva del bitmap
3. **`load()`** — solo carga entries del B-tree (rc >= 2), no hace scan O(N) del bitmap
4. **`unref_block()` / `force_free()`** — eliminan entry del HashMap cuando rc llega a 0 (previene zombie entries)
5. **`cache_entries()`** — metodo diagnostico, retorna `cache.len()`

### Tests agregados (+3)

| Test | Que verifica |
|------|-------------|
| `sparse_cache_default_derivation` | rc=0 para libre, rc=1 para usado, rc=2 para compartido |
| `sparse_cache_memory_bounded` | 100K bloques, solo 2 compartidos → cache tiene 2 entries post-reload |
| `sparse_cache_reload_equivalence` | flush+reload preserva todos los refcounts correctamente |

---

## Entregable 2 — fsck Metadata-Aware computed_refs

### Problema
Despues de snapshot, fsck reportaba:
```
WARNING: block N: on-disk rc=2 but no data extent references it
```
Porque `computed_refs` solo contaba extents de datos de archivos, no bloques de metadata (nodos de B-tree de omap, inode tree, directory trees).

### Solucion
`computed_refs` ahora incrementa para **todas** las categorias de bloques:

| Categoria | Donde se incrementa |
|-----------|-------------------|
| Omap B-tree nodes | `verify_omap()` via `walk_all` |
| Inode tree nodes | `verify_volume()` via `walk_all_with_omap` |
| Directory B-tree nodes | `verify_directory()` — propagado via parametro `computed_refs` |
| File data extents | `verify_inode()` (ya existia) |
| Overflow chain blocks | `verify_inode()` (ya existia) |

Para snapshots: misma logica, `walk_all_with_omap` sobre el inode tree del snapshot recoge nodos fisicos.

### Tests agregados (+3)

| Test | Que verifica |
|------|-------------|
| `fsck_metadata_refs_counted` | omap + inode tree + directory nodes en computed_refs |
| `fsck_clean_after_snapshot_metadata` | fsck CLEAN post-snapshot (no false positives) |
| `fsck_snapshot_metadata_shared_blocks` | bloques compartidos entre live y snapshot tienen computed_refs correcto |

---

## Entregable 3 — ref_all_blocks Double-Counting Fix

### Problema
En `snapshot.rs`, `ref_all_blocks()` hacia:
1. Step 2: Iterar omap entries → `ref_block()` para cada physical address
2. Step 5: Walk directory B-trees → `ref_block()` para cada nodo fisico

**Pero los nodos fisicos del directory B-tree SON las mismas direcciones que las omap entries mapean.**
Resultado: directory B-tree nodes terminaban con rc=3 en vez de rc=2 despues de snapshot.

### Leccion clave
> **Omap entry targets == inode tree physical nodes.** `walk_all_with_omap` collects the same physical addresses as omap entries. Never count both — it double-counts.

### Fix
Cambiar `for_each_with_omap` a `walk_all_with_omap` para el inode tree. Esto recoge **todos** los nodos fisicos del arbol virtual (inode tree + directory trees) en una sola pasada. Eliminar el walk separado de omap entries.

Mismo fix aplicado a `collect_all_referenced_blocks()`.

---

## Sprint 6 — Final Status

| Metric              | Value                                     |
|---------------------|-------------------------------------------|
| Status              | **COMPLETE**                              |
| Version             | v0.7.2                                    |
| Tests               | 219 passing, 0 failing                    |
| Warnings            | 0                                         |
| Build               | clean (`cargo build`, `cargo test`)       |
| CLI smoke           | 3/3 CLEAN (mkfs+populate, clone, snapshot)|

### Features delivered

| Feature | Files | Tests |
|---------|-------|:-----:|
| Sparse HashMap cache (`Vec<u32>` → `HashMap`) | allocator.rs | +3 |
| fsck metadata-aware computed_refs (10 locations) | fsck.rs | +3 |
| `ref_all_blocks` double-counting fix | snapshot.rs | — |
| verify_directory computed_refs propagation | fsck.rs | — |
| **Total** | | **+6** |

### Architecture decisions

1. **Sparse HashMap over paged LRU**: `HashMap<BlockAddress, u32>` — zero API change, O(shared_blocks) memory. Default rc derived from bitmap (1 if used, 0 if free). Simpler than paged LRU which would require `dev` parameter on every `cache_get`.
2. **Omap entry targets == inode tree physical nodes**: `walk_all_with_omap` collects the same physical addresses as omap entries. Never count both — it double-counts. This principle applies to both `ref_all_blocks` (snapshot.rs) and fsck (fsck.rs).

### Known limits (not blockers)

- `refcount.rs` (flat table) still in tree — not used at runtime, can be removed.
- FUSE stubs: `mknod`, `symlink`, `link` still return ENOSYS.
- `setattr` only handles truncate; mode/uid/gid silently succeed.
- FUSE single-threaded (global mutex).
- `..` parent hardcoded in readdir.
