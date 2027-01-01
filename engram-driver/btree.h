/* SPDX-License-Identifier: GPL-2.0 */
/*
 * btree.h — B-tree read operations for Engram filesystem.
 *
 * Sprint 14.2: Read-only B-tree traversal with Fletcher-64 verification.
 *
 * Two modes:
 *   - Physical: node addresses are block addresses (used by omap tree)
 *   - Virtual:  node addresses are OIDs resolved through an omap
 */

#ifndef _ENGRAM_BTREE_H
#define _ENGRAM_BTREE_H

#include <linux/types.h>
#include "engram.h"
#include "engram_parse.h"

/* Forward declaration */
struct engram_omap;

/* ── In-memory B-tree handle ─────────────────────────────────────── */

struct engram_btree {
	u64 root;       /* root address (physical or OID depending on context) */
};

/* ── Search result ───────────────────────────────────────────────── */

struct engram_btree_val {
	const u8 *data;  /* pointer into node buffer (valid until brelse) */
	u16 len;
};

/*
 * engram_btree_read_node — Read and validate a B-tree node from disk.
 *
 * @sb:        VFS superblock
 * @block_addr: physical block address
 * @bhp:       output buffer_head (caller must brelse)
 * @hdr:       output parsed header
 *
 * Verifies Fletcher-64 checksum and B-tree magic.
 * Returns 0 on success, negative errno on failure.
 */
int engram_btree_read_node(struct super_block *sb, u64 block_addr,
			   struct buffer_head **bhp,
			   struct engram_btree_header *hdr);

/*
 * engram_btree_search — Search a physical B-tree for a key.
 *
 * @sb:   VFS superblock
 * @tree: B-tree handle (root is physical block address)
 * @key:  search key bytes
 * @klen: search key length
 * @val:  output value buffer (kmalloc'd, caller must kfree)
 * @vlen: output value length
 *
 * Returns 0 if found, -ENOENT if not found, negative errno on error.
 * On success, *val is allocated with kmalloc and must be freed by caller.
 */
int engram_btree_search(struct super_block *sb,
			struct engram_btree *tree,
			const u8 *key, u16 klen,
			u8 **val, u16 *vlen);

/*
 * engram_btree_search_omap — Search a virtual B-tree (OID-addressed nodes).
 *
 * Same as engram_btree_search but resolves each node OID through the omap.
 */
int engram_btree_search_omap(struct super_block *sb,
			     struct engram_btree *tree,
			     struct engram_omap *omap,
			     const u8 *key, u16 klen,
			     u8 **val, u16 *vlen);

/*
 * engram_btree_for_each — Iterate all leaf entries in a physical B-tree.
 *
 * @sb:   VFS superblock
 * @tree: B-tree handle (root is physical block address)
 * @func: callback for each key-value pair; return 0 to continue, non-zero to stop
 * @ctx:  opaque context passed to callback
 *
 * Returns 0 on success, negative errno on error.
 */
int engram_btree_for_each(struct super_block *sb,
			  struct engram_btree *tree,
			  int (*func)(const u8 *key, u16 klen,
				      const u8 *val, u16 vlen,
				      void *ctx),
			  void *ctx);

/*
 * engram_btree_for_each_omap — Iterate all leaf entries in a virtual B-tree.
 */
int engram_btree_for_each_omap(struct super_block *sb,
			       struct engram_btree *tree,
			       struct engram_omap *omap,
			       int (*func)(const u8 *key, u16 klen,
					   const u8 *val, u16 vlen,
					   void *ctx),
			       void *ctx);

#endif /* _ENGRAM_BTREE_H */
