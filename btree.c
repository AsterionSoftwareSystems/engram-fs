// SPDX-License-Identifier: GPL-2.0
/*
 * btree.c — B-tree read operations for Engram filesystem.
 *
 * Sprint 14.2: Read-only B-tree traversal.
 *
 * Design:
 *   - Iterative top-down traversal (kernel stack is 16KB max)
 *   - Fletcher-64 verified on every node read
 *   - Binary search within each node
 *   - Two variants: physical (omap tree) and virtual (payload trees via omap)
 *   - Iteration uses heap-allocated traversal stack
 */

#include <linux/buffer_head.h>
#include <linux/slab.h>
#include "btree.h"
#include "omap.h"
#include "checksum.h"

/* Maximum B-tree depth (prevents infinite loops on corrupt images) */
#define MAX_BTREE_DEPTH 32

/* ── Node reading ────────────────────────────────────────────────── */

int engram_btree_read_node(struct super_block *sb, u64 block_addr,
			   struct buffer_head **bhp,
			   struct engram_btree_header *hdr)
{
	struct buffer_head *bh;
	u64 stored, computed;
	const u8 *data;

	bh = sb_bread(sb, block_addr);
	if (!bh) {
		pr_err("engram: btree: cannot read block %llu\n", block_addr);
		return -EIO;
	}

	data = (const u8 *)bh->b_data;

	/* Verify Fletcher-64 */
	stored = le64_to_cpup((__le64 *)(data + ENGRAM_FLETCHER64_OFFSET));
	computed = engram_fletcher64(data, ENGRAM_FLETCHER64_OFFSET);
	if (stored != computed) {
		pr_err("engram: btree: Fletcher-64 mismatch at block %llu "
		       "(stored=%016llx computed=%016llx)\n",
		       block_addr, stored, computed);
		brelse(bh);
		return -EINVAL;
	}

	/* Parse header */
	if (engram_parse_btree_header(data, ENGRAM_BLOCK_SIZE, hdr) != 0) {
		pr_err("engram: btree: invalid header at block %llu\n", block_addr);
		brelse(bh);
		return -EINVAL;
	}

	*bhp = bh;
	return 0;
}

/* ── Binary search within a leaf node ────────────────────────────── */

/*
 * Compare two byte strings lexicographically.
 * Returns <0, 0, >0 like memcmp but handles different lengths.
 */
static int keycmp(const u8 *a, u16 alen, const u8 *b, u16 blen)
{
	u16 minlen = alen < blen ? alen : blen;
	int cmp = memcmp(a, b, minlen);

	if (cmp != 0)
		return cmp;
	if (alen < blen)
		return -1;
	if (alen > blen)
		return 1;
	return 0;
}

/*
 * Search a leaf node for a key.
 *
 * Returns the index of the matching entry, or -ENOENT if not found.
 * On success, sets *val_out and *vlen_out to point into the buffer.
 */
static int leaf_search(const u8 *data, const struct engram_btree_header *hdr,
		       const u8 *key, u16 klen,
		       const u8 **val_out, u16 *vlen_out)
{
	size_t pos = ENGRAM_BTREE_HEADER_SIZE;
	u32 i;

	for (i = 0; i < hdr->num_keys; i++) {
		u16 entry_klen, entry_vlen;

		if (pos + 4 > ENGRAM_FLETCHER64_OFFSET)
			return -EINVAL;

		entry_klen = engram_get_le16(data + pos);
		entry_vlen = engram_get_le16(data + pos + 2);
		pos += 4;

		if (pos + entry_klen + entry_vlen > ENGRAM_FLETCHER64_OFFSET)
			return -EINVAL;

		if (keycmp(data + pos, entry_klen, key, klen) == 0) {
			*val_out = data + pos + entry_klen;
			*vlen_out = entry_vlen;
			return 0;
		}

		pos += entry_klen + entry_vlen;
	}

	return -ENOENT;
}

/*
 * Find the child to descend into for an internal node.
 *
 * Internal node format after header:
 *   [leftmost_child: u64][key0_len: u16][key0_data][child1: u64]
 *   [key1_len: u16][key1_data][child2: u64] ...
 *
 * Binary search: find the first key > search_key, descend into its left child.
 * If key found exactly, descend into right child (children[idx+1]).
 */
static int internal_find_child(const u8 *data,
			       const struct engram_btree_header *hdr,
			       const u8 *key, u16 klen,
			       u64 *child_addr)
{
	size_t pos = ENGRAM_BTREE_HEADER_SIZE;
	u64 leftmost;
	u64 prev_child;
	u32 i;

	if (pos + 8 > ENGRAM_FLETCHER64_OFFSET)
		return -EINVAL;

	/* Leftmost child */
	leftmost = engram_get_le64(data + pos);
	pos += 8;

	prev_child = leftmost;

	for (i = 0; i < hdr->num_keys; i++) {
		u16 entry_klen;
		int cmp;

		if (pos + 2 > ENGRAM_FLETCHER64_OFFSET)
			return -EINVAL;

		entry_klen = engram_get_le16(data + pos);
		pos += 2;

		if (pos + entry_klen + 8 > ENGRAM_FLETCHER64_OFFSET)
			return -EINVAL;

		cmp = keycmp(key, klen, data + pos, entry_klen);
		pos += entry_klen;

		if (cmp < 0) {
			/* key < this separator → descend into prev_child */
			*child_addr = prev_child;
			return 0;
		}

		/* Read the right child of this key */
		prev_child = engram_get_le64(data + pos);
		pos += 8;

		if (cmp == 0) {
			/* key == separator → descend into right child */
			*child_addr = prev_child;
			return 0;
		}
	}

	/* key > all separators → descend into last child */
	*child_addr = prev_child;
	return 0;
}

/* ── Physical B-tree search (iterative) ──────────────────────────── */

int engram_btree_search(struct super_block *sb,
			struct engram_btree *tree,
			const u8 *key, u16 klen,
			u8 **val, u16 *vlen)
{
	u64 addr;
	int depth = 0;

	if (tree->root == 0)
		return -ENOENT;

	addr = tree->root;

	while (depth < MAX_BTREE_DEPTH) {
		struct buffer_head *bh;
		struct engram_btree_header hdr;
		const u8 *data;
		int err;

		err = engram_btree_read_node(sb, addr, &bh, &hdr);
		if (err)
			return err;

		data = (const u8 *)bh->b_data;

		if (hdr.flags & ENGRAM_BTREE_FLAG_LEAF) {
			const u8 *found_val;
			u16 found_vlen;

			err = leaf_search(data, &hdr, key, klen,
					  &found_val, &found_vlen);
			if (err == 0) {
				/* Copy value out (buffer will be released) */
				*val = kmalloc(found_vlen, GFP_KERNEL);
				if (!*val) {
					brelse(bh);
					return -ENOMEM;
				}
				memcpy(*val, found_val, found_vlen);
				*vlen = found_vlen;
			}
			brelse(bh);
			return err;
		}

		/* Internal node: find child to descend into */
		err = internal_find_child(data, &hdr, key, klen, &addr);
		brelse(bh);

		if (err)
			return err;

		depth++;
	}

	pr_err("engram: btree: max depth exceeded\n");
	return -EINVAL;
}

/* ── Virtual B-tree search (OID-addressed, via omap) ─────────────── */

int engram_btree_search_omap(struct super_block *sb,
			     struct engram_btree *tree,
			     struct engram_omap *omap,
			     const u8 *key, u16 klen,
			     u8 **val, u16 *vlen)
{
	u64 oid;
	int depth = 0;

	if (tree->root == 0)
		return -ENOENT;

	oid = tree->root;

	while (depth < MAX_BTREE_DEPTH) {
		struct buffer_head *bh;
		struct engram_btree_header hdr;
		const u8 *data;
		u64 phys;
		int err;

		/* Resolve OID → physical */
		err = engram_omap_lookup(sb, omap, oid, &phys);
		if (err)
			return err;

		err = engram_btree_read_node(sb, phys, &bh, &hdr);
		if (err)
			return err;

		data = (const u8 *)bh->b_data;

		if (hdr.flags & ENGRAM_BTREE_FLAG_LEAF) {
			const u8 *found_val;
			u16 found_vlen;

			err = leaf_search(data, &hdr, key, klen,
					  &found_val, &found_vlen);
			if (err == 0) {
				*val = kmalloc(found_vlen, GFP_KERNEL);
				if (!*val) {
					brelse(bh);
					return -ENOMEM;
				}
				memcpy(*val, found_val, found_vlen);
				*vlen = found_vlen;
			}
			brelse(bh);
			return err;
		}

		/* Internal node: children are OIDs */
		err = internal_find_child(data, &hdr, key, klen, &oid);
		brelse(bh);

		if (err)
			return err;

		depth++;
	}

	pr_err("engram: btree: max depth exceeded (omap)\n");
	return -EINVAL;
}

/* ── Iteration: heap-allocated traversal stack ───────────────────── */

struct btree_stack_entry {
	u64 addr;       /* physical block address or OID */
};

/*
 * Iterative in-order traversal of all leaves.
 *
 * Uses a heap-allocated stack to avoid kernel stack overflow on deep trees.
 * For each leaf, calls func() on every key-value pair.
 *
 * @use_omap: if true, resolve each addr through omap before reading.
 */
static int btree_for_each_impl(struct super_block *sb,
				struct engram_btree *tree,
				struct engram_omap *omap,
				int use_omap,
				int (*func)(const u8 *key, u16 klen,
					    const u8 *val, u16 vlen,
					    void *ctx),
				void *ctx)
{
	struct btree_stack_entry *stack;
	int sp = 0;
	int err = 0;
	/* A child-pointer cycle keeps the stack SHALLOW (pop A, push B, pop B,
	 * push A ...) so the stack bound alone cannot terminate it. Cap total
	 * node visits: 4M nodes = 16 GB of pure B-tree — beyond any sane tree. */
	u32 visited = 0;

	if (tree->root == 0)
		return 0;

	stack = kmalloc_array(MAX_BTREE_DEPTH * 256, sizeof(*stack), GFP_KERNEL);
	if (!stack)
		return -ENOMEM;

	/* Push root */
	stack[sp++].addr = tree->root;

	while (sp > 0) {
		struct buffer_head *bh;
		struct engram_btree_header hdr;
		const u8 *data;
		u64 addr, phys;

		addr = stack[--sp].addr;

		if (++visited > (4u << 20)) {
			pr_err("engram: btree: node visit cap exceeded — cycle in child pointers?\n");
			err = -ELOOP;
			goto out;
		}

		if (use_omap) {
			err = engram_omap_lookup(sb, omap, addr, &phys);
			if (err)
				goto out;
		} else {
			phys = addr;
		}

		err = engram_btree_read_node(sb, phys, &bh, &hdr);
		if (err)
			goto out;

		data = (const u8 *)bh->b_data;

		if (hdr.flags & ENGRAM_BTREE_FLAG_LEAF) {
			/* Walk all entries in this leaf */
			size_t pos = ENGRAM_BTREE_HEADER_SIZE;
			u32 i;

			for (i = 0; i < hdr.num_keys; i++) {
				u16 entry_klen, entry_vlen;

				if (pos + 4 > ENGRAM_FLETCHER64_OFFSET)
					break;

				entry_klen = engram_get_le16(data + pos);
				entry_vlen = engram_get_le16(data + pos + 2);
				pos += 4;

				if (pos + entry_klen + entry_vlen > ENGRAM_FLETCHER64_OFFSET)
					break;

				err = func(data + pos, entry_klen,
					   data + pos + entry_klen, entry_vlen,
					   ctx);
				if (err) {
					brelse(bh);
					/* Positive return = early stop (not error) */
					if (err > 0)
						err = 0;
					goto out;
				}

				pos += entry_klen + entry_vlen;
			}
		} else {
			/*
			 * Internal node: collect children, push in reverse.
			 * Max children per node fits in the stack we already
			 * allocated (MAX_BTREE_DEPTH * 256 entries).
			 *
			 * We parse first, then push in reverse for correct
			 * left-to-right traversal. Use a small save_sp to
			 * mark where we start appending in the stack itself.
			 */
			size_t pos = ENGRAM_BTREE_HEADER_SIZE;
			int save_sp = sp;
			u32 i, nchildren;

			if (pos + 8 > ENGRAM_FLETCHER64_OFFSET) {
				brelse(bh);
				err = -EINVAL;
				goto out;
			}

			/* Leftmost child — append temporarily */
			if (sp >= MAX_BTREE_DEPTH * 256) {
				brelse(bh);
				err = -ENOMEM;
				goto out;
			}
			stack[sp++].addr = engram_get_le64(data + pos);
			pos += 8;

			for (i = 0; i < hdr.num_keys; i++) {
				u16 entry_klen;

				if (pos + 2 > ENGRAM_FLETCHER64_OFFSET)
					break;

				entry_klen = engram_get_le16(data + pos);
				pos += 2;

				if (pos + entry_klen + 8 > ENGRAM_FLETCHER64_OFFSET)
					break;

				pos += entry_klen;

				if (sp >= MAX_BTREE_DEPTH * 256) {
					brelse(bh);
					err = -ENOMEM;
					goto out;
				}
				stack[sp++].addr = engram_get_le64(data + pos);
				pos += 8;
			}

			/* Reverse the children we just pushed [save_sp..sp) */
			nchildren = sp - save_sp;
			for (i = 0; i < nchildren / 2; i++) {
				u64 tmp = stack[save_sp + i].addr;
				stack[save_sp + i].addr =
					stack[sp - 1 - i].addr;
				stack[sp - 1 - i].addr = tmp;
			}
		}

		brelse(bh);
	}

out:
	kfree(stack);
	return err;
}

int engram_btree_for_each(struct super_block *sb,
			  struct engram_btree *tree,
			  int (*func)(const u8 *key, u16 klen,
				      const u8 *val, u16 vlen,
				      void *ctx),
			  void *ctx)
{
	return btree_for_each_impl(sb, tree, NULL, 0, func, ctx);
}

int engram_btree_for_each_omap(struct super_block *sb,
			       struct engram_btree *tree,
			       struct engram_omap *omap,
			       int (*func)(const u8 *key, u16 klen,
					   const u8 *val, u16 vlen,
					   void *ctx),
			       void *ctx)
{
	return btree_for_each_impl(sb, tree, omap, 1, func, ctx);
}
