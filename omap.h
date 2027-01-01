/* SPDX-License-Identifier: GPL-2.0 */
/*
 * omap.h — Object Map for Engram filesystem.
 *
 * Sprint 14.2: Read-only OID → physical block address resolution.
 *
 * The omap is a PHYSICAL B-tree (nodes addressed by block address, not OIDs).
 * Payload trees (inode tree, directory trees) are VIRTUAL: their node
 * addresses are OIDs resolved through the omap.
 *
 * Key:   OID (u64 LE, 8 bytes)
 * Value: Physical block address (u64 LE, 8 bytes)
 */

#ifndef _ENGRAM_OMAP_H
#define _ENGRAM_OMAP_H

#include <linux/types.h>
#include "engram.h"
#include "btree.h"

/* ── In-memory omap handle ───────────────────────────────────────── */

struct engram_omap {
	struct engram_btree tree;  /* physical B-tree */
};

/*
 * engram_omap_init — Initialize an omap from a physical B-tree root.
 */
static inline void engram_omap_init(struct engram_omap *omap, u64 root)
{
	omap->tree.root = root;
}

/*
 * engram_omap_lookup — Resolve an OID to a physical block address.
 *
 * @sb:   VFS superblock
 * @omap: omap handle
 * @oid:  object ID to resolve
 * @phys: output physical block address
 *
 * Returns 0 on success, -ENOENT if OID not found, negative errno on error.
 */
int engram_omap_lookup(struct super_block *sb,
		       struct engram_omap *omap,
		       u64 oid, u64 *phys);

/* As engram_omap_lookup, also returning the transaction that last wrote the
 * OID (0 when the mapping predates versioned 16-byte omap values). */
int engram_omap_lookup_xid(struct super_block *sb,
			   struct engram_omap *omap,
			   u64 oid, u64 *phys, u64 *xid);

#endif /* _ENGRAM_OMAP_H */
