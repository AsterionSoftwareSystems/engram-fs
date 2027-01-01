// SPDX-License-Identifier: GPL-2.0
/*
 * super.c — Engram filesystem kernel module: registration, mount, and superblock.
 *
 * Sprint 14.0: Module scaffolding — registration, mount, checkpoint recovery
 * Sprint 14.2: Omap verification on mount
 * Sprint 14.3: Real root inode via engram_iget()
 */

#include <linux/module.h>
#include <linux/fs.h>
#include <linux/fs_context.h>
#include <linux/fs_parser.h>
#include <linux/buffer_head.h>
#include <linux/blkdev.h>
#include <linux/slab.h>
#include <linux/statfs.h>
#include <linux/init.h>
#include "engram.h"
#include "engram_parse.h"
#include "checksum.h"
#include "btree.h"
#include "omap.h"
#include "inode.h"

/* ── Superblock parsing ────────────────────────────────────────────── */

/*
 * Parse raw block data into an in-memory engram_super_block structure.
 * Validates magic and version.
 */
int engram_parse_superblock(const u8 *data, struct engram_super_block *esb)
{
	u32 magic, version;

	magic = le32_to_cpup((__le32 *)(data + ENGRAM_SB_OFF_MAGIC));
	if (magic != ENGRAM_SUPER_MAGIC) {
		pr_err("engram: invalid magic 0x%08x (expected 0x%08x)\n",
		       magic, ENGRAM_SUPER_MAGIC);
		return -EINVAL;
	}

	version = le32_to_cpup((__le32 *)(data + ENGRAM_SB_OFF_VERSION));
	if (version != ENGRAM_VERSION) {
		pr_err("engram: unsupported version %u (expected %u)\n",
		       version, ENGRAM_VERSION);
		return -EINVAL;
	}

	esb->block_size          = le32_to_cpup((__le32 *)(data + ENGRAM_SB_OFF_BLOCK_SIZE));
	esb->block_count         = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_BLOCK_COUNT));
	esb->bitmap_start        = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_BITMAP_START));
	esb->bitmap_block_count  = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_BITMAP_COUNT));
	esb->refcount_start      = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_REFCOUNT_START));
	esb->refcount_block_count = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_REFCOUNT_COUNT));
	esb->checkpoint_seq      = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_CHECKPOINT_SEQ));
	esb->volume_root         = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_VOLUME_ROOT));
	esb->next_inode_id       = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_NEXT_INODE_ID));
	esb->used_blocks         = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_USED_BLOCKS));
	esb->omap_root           = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_OMAP_ROOT));
	esb->next_oid            = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_NEXT_OID));
	esb->snapshot_catalog_root = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_SNAP_CAT_ROOT));
	esb->refcount_tree_root  = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_REFCOUNT_TREE));
	esb->sampling_factor     = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_SAMPLING_FACTOR));
	esb->omap_root_crc32c    = le32_to_cpup((__le32 *)(data + ENGRAM_SB_OFF_OMAP_CRC32C));
	esb->refcount_root_crc32c = le32_to_cpup((__le32 *)(data + ENGRAM_SB_OFF_REFCOUNT_CRC32C));
	esb->snapshot_catalog_root_crc32c = le32_to_cpup((__le32 *)(data + ENGRAM_SB_OFF_SNAP_CAT_CRC32C));
	esb->cib_start           = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_CIB_START));
	esb->cib_block_count     = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_CIB_COUNT));
	esb->volume_catalog_root = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_VOLCAT_ROOT));
	esb->volume_catalog_root_crc32c = le32_to_cpup((__le32 *)(data + ENGRAM_SB_OFF_VOLCAT_CRC32C));
	esb->cab_start           = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_CAB_START));
	esb->cab_block_count     = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_CAB_COUNT));
	esb->container_omap_root = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_CONT_OMAP_ROOT));
	esb->container_omap_next_oid = le64_to_cpup((__le64 *)(data + ENGRAM_SB_OFF_CONT_OMAP_NEXT));
	esb->integrity_level     = data[ENGRAM_SB_OFF_INTEGRITY_LEVEL];
	esb->sub_version         = data[ENGRAM_SB_OFF_SUB_VERSION];

	/* Container label: length-prefixed UTF-8 */
	esb->container_label_len = data[ENGRAM_SB_OFF_LABEL_LEN];
	if (esb->container_label_len > 0 && esb->container_label_len <= 255) {
		memcpy(esb->container_label,
		       data + ENGRAM_SB_OFF_LABEL_DATA,
		       esb->container_label_len);
		esb->container_label[esb->container_label_len] = '\0';
	} else {
		esb->container_label[0] = '\0';
		esb->container_label_len = 0;
	}

	return 0;
}

/* ── Checkpoint ring recovery ──────────────────────────────────────── */

/*
 * Scan the checkpoint ring buffer (blocks 0..63) and recover the
 * superblock with the highest valid checkpoint_seq.
 *
 * Each slot contains superblock data at [0..4088) and Fletcher-64 at [4088..4096).
 * A slot is valid if Fletcher-64 matches AND superblock parses successfully.
 */

/* ── Superblock sanity validation ──────────────────────────────────── */

/*
 * Port of the Rust Superblock::validate(): Fletcher-64 proves a checkpoint
 * slot was written intact, not that its contents are sane. Every field below
 * feeds an allocation, a loop bound or a block address downstream — a
 * truncated, resized or crafted image must be rejected, not mounted.
 * Returns 0 if sane.
 */
static int engram_validate_super(const struct engram_super_block *esb,
				 u64 dev_blocks)
{
	static const char * const names[4] = { "bitmap", "refcount", "cib", "cab" };
	u64 starts[4], counts[4];
	u64 needed_bitmap;
	int i, j;

	if (esb->block_size != ENGRAM_BLOCK_SIZE)
		return -EINVAL;
	if (esb->block_count == 0 || esb->block_count > dev_blocks)
		return -EINVAL;

	needed_bitmap = DIV_ROUND_UP(esb->block_count, 32768ULL);
	if (esb->bitmap_block_count != needed_bitmap)
		return -EINVAL;

	if (esb->sub_version > 26)
		return -EINVAL;

	starts[0] = esb->bitmap_start;    counts[0] = esb->bitmap_block_count;
	starts[1] = esb->refcount_start;  counts[1] = esb->refcount_block_count;
	starts[2] = esb->cib_start;       counts[2] = esb->cib_block_count;
	starts[3] = esb->cab_start;       counts[3] = esb->cab_block_count;

	for (i = 0; i < 4; i++) {
		if (counts[i] == 0)
			continue; /* absent region (cab on small images) */
		/* must sit past the checkpoint ring and inside the container */
		if (starts[i] < ENGRAM_CHECKPOINT_SLOTS)
			return -EINVAL;
		if (counts[i] > esb->block_count ||
		    starts[i] > esb->block_count - counts[i])
			return -EINVAL;
		/* pairwise disjoint */
		for (j = 0; j < i; j++) {
			if (counts[j] == 0)
				continue;
			if (starts[i] < starts[j] + counts[j] &&
			    starts[j] < starts[i] + counts[i]) {
				pr_warn("engram: %s and %s regions overlap\n",
					names[j], names[i]);
				return -EINVAL;
			}
		}
	}
	return 0;
}

static int engram_checkpoint_recover(struct super_block *sb,
				     struct engram_super_block *esb)
{
	struct buffer_head *bh;
	u64 best_seq = 0;
	int best_slot = -1;
	u64 slot;

	for (slot = 0; slot < ENGRAM_CHECKPOINT_SLOTS; slot++) {
		u64 stored_cksum, computed_cksum;
		struct engram_super_block candidate;
		int err;

		bh = sb_bread(sb, slot);
		if (!bh)
			continue;

		/* Verify Fletcher-64 footer */
		stored_cksum = le64_to_cpup((__le64 *)(bh->b_data + ENGRAM_FLETCHER64_OFFSET));
		computed_cksum = engram_fletcher64((const u8 *)bh->b_data,
						  ENGRAM_FLETCHER64_OFFSET);

		if (stored_cksum != computed_cksum) {
			brelse(bh);
			continue;
		}

		/* Try to parse superblock */
		err = engram_parse_superblock((const u8 *)bh->b_data, &candidate);
		brelse(bh);

		if (err)
			continue;

		/* An insane-but-checksummed slot is treated like a corrupt
		 * one: recovery falls back to an older checkpoint instead of
		 * mounting garbage. */
		if (engram_validate_super(&candidate,
				bdev_nr_bytes(sb->s_bdev) / ENGRAM_BLOCK_SIZE)) {
			pr_warn("engram: checkpoint slot %llu rejected by validation\n", slot);
			continue;
		}

		/* Keep the highest checkpoint_seq */
		if (best_slot < 0 || candidate.checkpoint_seq > best_seq) {
			best_seq = candidate.checkpoint_seq;
			best_slot = (int)slot;
			*esb = candidate;
		}
	}

	if (best_slot < 0) {
		pr_err("engram: no valid checkpoint found in ring buffer\n");
		return -EINVAL;
	}

	pr_info("engram: recovered checkpoint seq=%llu from slot %d\n",
		best_seq, best_slot);
	return 0;
}

/* ── VFS super_operations ──────────────────────────────────────────── */

static int engram_statfs(struct dentry *dentry, struct kstatfs *buf)
{
	struct super_block *sb = dentry->d_sb;
	struct engram_sb_info *sbi = ENGRAM_SB(sb);
	struct engram_super_block *esb = &sbi->esb;

	buf->f_type = ENGRAM_SUPER_MAGIC;
	buf->f_bsize = ENGRAM_BLOCK_SIZE;
	buf->f_blocks = esb->block_count;
	/* used_blocks comes off disk: clamp rather than report ~2^64 free. */
	buf->f_bfree = esb->used_blocks < esb->block_count ?
		       esb->block_count - esb->used_blocks : 0;
	buf->f_bavail = buf->f_bfree;
	buf->f_files = esb->next_inode_id;
	buf->f_ffree = 0; /* no fixed inode limit */
	buf->f_namelen = 255;
	buf->f_frsize = ENGRAM_BLOCK_SIZE;
	return 0;
}

static void engram_put_super(struct super_block *sb)
{
	struct engram_sb_info *sbi = ENGRAM_SB(sb);

	if (sbi) {
		mutex_destroy(&sbi->fs_lock);
		kfree(sbi);
		sb->s_fs_info = NULL;
	}
	pr_info("engram: unmounted\n");
}

static const struct super_operations engram_sops = {
	.alloc_inode = engram_alloc_inode,
	.free_inode  = engram_free_inode,
	.statfs      = engram_statfs,
	.put_super   = engram_put_super,
};


/* ── Volume selection (Sprint 15.0) ────────────────────────────────── */

struct engram_volsel_ctx {
	const char *want;          /* requested volume name */
	struct engram_volume_record found;
	int hit;
};

static int engram_volsel_cb(const u8 *key, u16 klen,
			    const u8 *val, u16 vlen, void *ctx_v)
{
	struct engram_volsel_ctx *ctx = ctx_v;
	struct engram_volume_record vr;

	if (engram_parse_volume_record(val, vlen, &vr) != 0)
		return 0; /* skip unparseable record, keep scanning */

	if (vr.name_len == strlen(ctx->want) &&
	    memcmp(vr.name, ctx->want, vr.name_len) == 0) {
		ctx->found = vr;
		ctx->hit = 1;
		return 1; /* stop iteration */
	}
	return 0;
}

/*
 * Resolve the volume to mount. Multi-volume images carry a volume catalog
 * (B-tree of VolumeRecords, OID-routed through the CONTAINER omap); the
 * requested name is looked up there. Legacy single-volume images fall back
 * to the superblock's volume_root/omap_root fields — but only for "root".
 */
static int engram_resolve_volume(struct super_block *sb, const char *name)
{
	struct engram_sb_info *sbi = ENGRAM_SB(sb);
	struct engram_omap cont_omap;
	struct engram_btree volcat;
	struct engram_volsel_ctx ctx = { .want = name, .hit = 0 };
	int err;

	strscpy(sbi->vol_name, name, sizeof(sbi->vol_name));

	if (sbi->esb.volume_catalog_root == 0 ||
	    sbi->esb.container_omap_root == 0) {
		/* Legacy image: only the default volume exists. */
		if (strcmp(name, "root") != 0) {
			pr_err("engram: no volume catalog — cannot mount volume \"%s\"\n", name);
			return -ENOENT;
		}
		sbi->vol_inode_root = sbi->esb.volume_root;
		sbi->vol_omap_root  = sbi->esb.omap_root;
		return 0;
	}

	engram_omap_init(&cont_omap, sbi->esb.container_omap_root);
	volcat.root = sbi->esb.volume_catalog_root;

	err = engram_btree_for_each_omap(sb, &volcat, &cont_omap,
					 engram_volsel_cb, &ctx);
	if (err)
		return err;
	if (!ctx.hit) {
		pr_err("engram: volume \"%s\" not found in catalog\n", name);
		return -ENOENT;
	}
	if (ctx.found.encrypted || ctx.found.encryption_mode == 1) {
		pr_err("engram: volume \"%s\" is volume-wide encrypted — not readable by the kernel driver\n", name);
		return -EOPNOTSUPP;
	}

	sbi->vol_inode_root = ctx.found.inode_tree_root;
	sbi->vol_omap_root  = ctx.found.omap_root;
	pr_info("engram: volume \"%s\" (id=%llu): inode_root=%llu omap_root=%llu\n",
		name, ctx.found.volume_id,
		ctx.found.inode_tree_root, ctx.found.omap_root);
	return 0;
}

/* ── fill_super ────────────────────────────────────────────────────── */

static int engram_fill_super(struct super_block *sb, struct fs_context *fc)
{
	struct engram_sb_info *sbi;
	struct inode *root_inode;
	int err;

	/* Set block size to 4096 */
	if (!sb_set_blocksize(sb, ENGRAM_BLOCK_SIZE)) {
		pr_err("engram: unable to set block size %d\n", ENGRAM_BLOCK_SIZE);
		return -EINVAL;
	}

	/* Allocate private superblock info */
	sbi = kzalloc(sizeof(*sbi), GFP_KERNEL);
	if (!sbi)
		return -ENOMEM;

	mutex_init(&sbi->fs_lock);
	sb->s_fs_info = sbi;
	sb->s_op = &engram_sops;
	sb->s_xattr = engram_xattr_handlers;
	sb->s_magic = ENGRAM_SUPER_MAGIC;
	sb->s_maxbytes = MAX_LFS_FILESIZE;
	sb->s_time_gran = 1; /* nanosecond granularity */

	/* Recover superblock from checkpoint ring */
	err = engram_checkpoint_recover(sb, &sbi->esb);
	if (err) {
		pr_err("engram: checkpoint recovery failed\n");
		goto fail;
	}

	/* Log parsed superblock info */
	pr_info("engram: version %u%c, %llu blocks, seq=%llu, "
		"omap_root=%llu, volume_root=%llu\n",
		ENGRAM_VERSION,
		sbi->esb.sub_version ? ('a' + sbi->esb.sub_version - 1) : ' ',
		sbi->esb.block_count,
		sbi->esb.checkpoint_seq,
		sbi->esb.omap_root,
		sbi->esb.volume_root);

	if (sbi->esb.container_label_len > 0)
		pr_info("engram: label \"%s\"\n", sbi->esb.container_label);

	/* Resolve the requested volume (fc->fs_private carries -o volume=). */
	err = engram_resolve_volume(sb, fc->fs_private ?
				    (const char *)fc->fs_private : "root");
	if (err)
		goto fail;

	/* Verify the volume omap resolves the inode tree root OID. */
	if (sbi->vol_omap_root > 0 && sbi->vol_inode_root > 0) {
		struct engram_omap vol_omap;
		u64 vol_phys;

		engram_omap_init(&vol_omap, sbi->vol_omap_root);
		err = engram_omap_lookup(sb, &vol_omap, sbi->vol_inode_root,
					 &vol_phys);
		if (err) {
			pr_err("engram: omap: cannot resolve volume_root OID %llu\n",
			       sbi->vol_inode_root);
			goto fail;
		}
		pr_info("engram: omap: volume_root OID %llu → block %llu\n",
			sbi->vol_inode_root, vol_phys);
	}

	/* Load root inode from on-disk B-tree */
	root_inode = engram_iget(sb, ENGRAM_ROOT_INO);
	if (IS_ERR(root_inode)) {
		err = PTR_ERR(root_inode);
		pr_err("engram: failed to load root inode: %d\n", err);
		goto fail;
	}

	sb->s_root = d_make_root(root_inode);
	if (!sb->s_root) {
		err = -ENOMEM;
		goto fail;
	}

	/* Force read-only for Sprint 14.0 */
	sb->s_flags |= SB_RDONLY;

	pr_info("engram: mounted (read-only)\n");
	return 0;

fail:
	kfree(sbi);
	sb->s_fs_info = NULL;
	return err;
}

/* ── Mount/unmount ─────────────────────────────────────────────────── */

/*
 * get_tree_bdev() reuses a device's existing superblock without looking at
 * the options, so "-o volume=B" on a device whose volume A is mounted used to
 * hand back volume A. One superblock serves one volume: a different request
 * is refused, as a differing ro/rw state already is.
 */
static int engram_get_tree(struct fs_context *fc)
{
	const char *want = fc->fs_private ? (const char *)fc->fs_private : "root";
	struct super_block *sb;
	int err;

	err = get_tree_bdev(fc, engram_fill_super);
	if (err)
		return err;

	sb = fc->root->d_sb;
	if (strcmp(ENGRAM_SB(sb)->vol_name, want) != 0) {
		pr_err("engram: device already mounted with volume \"%s\"; cannot also mount \"%s\"\n",
		       ENGRAM_SB(sb)->vol_name, want);
		dput(fc->root);
		fc->root = NULL;
		deactivate_locked_super(sb);
		return -EBUSY;
	}
	return 0;
}

enum { Opt_volume };

static const struct fs_parameter_spec engram_param_specs[] = {
	fsparam_string("volume", Opt_volume),
	{}
};

static int engram_parse_param(struct fs_context *fc, struct fs_parameter *param)
{
	struct fs_parse_result result;
	int opt;

	opt = fs_parse(fc, engram_param_specs, param, &result);
	if (opt < 0)
		return opt;

	switch (opt) {
	case Opt_volume:
		kfree(fc->fs_private);
		fc->fs_private = kstrdup(param->string, GFP_KERNEL);
		if (!fc->fs_private)
			return -ENOMEM;
		break;
	}
	return 0;
}

static void engram_free_fc(struct fs_context *fc)
{
	kfree(fc->fs_private);
}

static const struct fs_context_operations engram_context_ops = {
	.parse_param = engram_parse_param,
	.free        = engram_free_fc,
	.get_tree    = engram_get_tree,
};

static int engram_init_fs_context(struct fs_context *fc)
{
	fc->ops = &engram_context_ops;
	fc->sb_flags |= SB_RDONLY;
	return 0;
}

static struct file_system_type engram_fs_type = {
	.owner           = THIS_MODULE,
	.name            = "engram",
	.parameters      = engram_param_specs,
	.init_fs_context = engram_init_fs_context,
	.kill_sb         = kill_block_super,
	.fs_flags        = FS_REQUIRES_DEV,
};

/* ── Module init/exit ──────────────────────────────────────────────── */

static int __init engram_init(void)
{
	int err;

	err = register_filesystem(&engram_fs_type);
	if (err) {
		pr_err("engram: failed to register filesystem: %d\n", err);
		return err;
	}

	pr_info("engram: filesystem module loaded\n");
	return 0;
}

static void __exit engram_exit(void)
{
	unregister_filesystem(&engram_fs_type);
	pr_info("engram: filesystem module unloaded\n");
}

module_init(engram_init);
module_exit(engram_exit);

MODULE_LICENSE("GPL");
MODULE_AUTHOR("engram-fs team");
MODULE_DESCRIPTION("Engram filesystem — APFS-like CoW filesystem with snapshots");
MODULE_VERSION("15.1");
