// SPDX-License-Identifier: GPL-2.0
/*
 * omap.c — Object Map for Engram filesystem.
 *
 * Sprint 14.2: Read-only OID → physical block address resolution.
 *
 * The omap uses engram_btree_search() (physical addressing) since
 * the omap tree itself is physical — no circular dependency.
 */

#include <linux/slab.h>
#include "omap.h"

int engram_omap_lookup(struct super_block *sb,
		       struct engram_omap *omap,
		       u64 oid, u64 *phys)
{
	u8 key[8];
	u8 *val = NULL;
	u16 vlen = 0;
	int err;

	/* Key = OID as LE u64 */
	engram_put_le64(key, oid);

	err = engram_btree_search(sb, &omap->tree, key, 8, &val, &vlen);
	if (err)
		return err;

	if (vlen < 8) {
		pr_err("engram: omap: short value for OID %llu (len=%u)\n",
		       oid, vlen);
		kfree(val);
		return -EINVAL;
	}

	*phys = engram_get_le64(val);
	kfree(val);

	if (*phys == ENGRAM_BLOCK_ADDR_INVALID) {
		pr_err("engram: omap: invalid mapping for OID %llu\n", oid);
		return -EINVAL;
	}

	return 0;
}
