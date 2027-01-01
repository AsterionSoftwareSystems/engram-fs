// SPDX-License-Identifier: GPL-2.0
/*
 * inode.c — Inode operations for Engram filesystem.
 *
 * Sprint 14.3: Read-only inode support.
 *   - engram_iget(): read inode from on-disk B-tree, populate VFS inode
 *   - engram_lookup(): directory name → child inode
 *   - engram_getattr(): stat support
 *
 * Sprint 14.4: File read support (readfolio, extent resolution).
 */

#include <linux/fs.h>
#include <linux/buffer_head.h>
#include <linux/slab.h>
#include <linux/pagemap.h>
#include <linux/mpage.h>
#include <linux/xattr.h>
#include <linux/mm.h>
#include <linux/overflow.h>
#include "engram.h"
#include "engram_parse.h"
#include "btree.h"
#include "omap.h"
#include "checksum.h"
#include "inode.h"
#include <linux/version.h>

/*
 * Kernel 7.0 turned inode->i_state into struct inode_state_flags with
 * accessor functions; 6.x exposes a plain integer. One gate, both worlds.
 */
static inline bool engram_inode_is_new(struct inode *inode)
{
#if LINUX_VERSION_CODE >= KERNEL_VERSION(7, 0, 0)
	return inode_state_read_once(inode) & I_NEW;
#else
	return inode->i_state & I_NEW;
#endif
}

#define ENGRAM_ROOT_INO 1

/* ── Per-inode private data ──────────────────────────────────────── */

struct engram_inode_info {
	struct inode vfs_inode;

	/* Parsed from on-disk inode */
	u64 engram_ino;          /* engram inode ID */
	u8  engram_type;         /* ENGRAM_INODE_TYPE_* */
	u8  engram_flags;        /* compression, encryption, sparse */
	u64 xattr_tree_root;    /* xattr B-tree root (0=none) */

	/* Extents (inline or loaded from overflow) */
	struct engram_extent *extents;
	u32 num_extents;         /* count without overflow flag */
};

static inline struct engram_inode_info *ENGRAM_I(struct inode *inode)
{
	return container_of(inode, struct engram_inode_info, vfs_inode);
}

/* ── Forward declarations ────────────────────────────────────────── */

static const struct inode_operations engram_dir_iops;
static const struct file_operations engram_dir_fops;
static const struct inode_operations engram_file_iops;
static const struct file_operations engram_file_fops;
static const struct address_space_operations engram_aops;
static const struct inode_operations engram_symlink_iops;

/* ── Inode alloc/free (VFS integration) ──────────────────────────── */

struct inode *engram_alloc_inode(struct super_block *sb)
{
	struct engram_inode_info *ei;

	ei = kzalloc(sizeof(*ei), GFP_KERNEL);
	if (!ei)
		return NULL;

	inode_init_once(&ei->vfs_inode);
	ei->extents = NULL;
	ei->num_extents = 0;
	return &ei->vfs_inode;
}

void engram_free_inode(struct inode *inode)
{
	struct engram_inode_info *ei = ENGRAM_I(inode);

	kvfree(ei->extents);
	kfree(ei);
}

/* ── Timestamp conversion ────────────────────────────────────────── */

static struct timespec64 ns_to_timespec(u64 ns)
{
	struct timespec64 ts;

	ts.tv_sec = (time64_t)(ns / 1000000000ULL);
	ts.tv_nsec = (long)(ns % 1000000000ULL);
	return ts;
}

/* ── Load extents from overflow blocks ───────────────────────────── */

static int engram_load_overflow_extents(struct super_block *sb,
					u64 overflow_start,
					u32 total_count,
					struct engram_extent **out_extents,
					u32 *out_count)
{
	struct engram_extent *extents;
	u64 addr = overflow_start;
	u32 loaded = 0;
	/* A corrupt chain (count=0, next=self) makes no progress — the loaded
	 * bound never fires. A legit chain needs ceil(total/254) hops. */
	u32 hops = 0, max_hops = total_count / 254 + 8;

	/* total_count comes off disk. Cap it at what the container could
	 * possibly describe (one extent per block) so a crafted inode cannot
	 * ask for a multi-gigabyte contiguous kernel allocation. */
	if (total_count == 0 ||
	    total_count > ENGRAM_SB(sb)->esb.block_count) {
		pr_err("engram: overflow chain: bogus extent count %u\n",
		       total_count);
		return -EINVAL;
	}

	/* Plausible-but-huge lists are refused rather than served: the list is
	 * resident for as long as the inode is cached, so an unbounded one is
	 * an out-of-memory condition attributable to nothing in particular.
	 * Failing the open with -EFBIG degrades predictably instead. */
	if (total_count > ENGRAM_MAX_INODE_EXTENTS) {
		pr_err("engram: inode with %u extents exceeds the %u-extent limit\n",
		       total_count, ENGRAM_MAX_INODE_EXTENTS);
		return -EFBIG;
	}
	extents = kvmalloc_array(total_count, sizeof(*extents), GFP_KERNEL);
	if (!extents)
		return -ENOMEM;

	while (addr != 0 && loaded < total_count) {
		struct buffer_head *bh;

		if (++hops > max_hops) {
			pr_err("engram: overflow chain too long — cycle?\n");
			kvfree(extents);
			return -ELOOP;
		}

		struct engram_overflow_header oh;
		const u8 *data;
		u64 stored, computed;
		u32 i;

		bh = sb_bread(sb, addr);
		if (!bh) {
			kvfree(extents);
			return -EIO;
		}

		data = (const u8 *)bh->b_data;

		/* Verify Fletcher-64 */
		stored = le64_to_cpup((__le64 *)(data + ENGRAM_FLETCHER64_OFFSET));
		computed = engram_fletcher64(data, ENGRAM_FLETCHER64_OFFSET);
		if (stored != computed) {
			pr_err("engram: overflow block %llu: Fletcher-64 mismatch\n", addr);
			brelse(bh);
			kvfree(extents);
			return -EINVAL;
		}

		if (engram_parse_overflow_header(data, ENGRAM_BLOCK_SIZE, &oh) != 0) {
			pr_err("engram: overflow block %llu: bad header\n", addr);
			brelse(bh);
			kvfree(extents);
			return -EINVAL;
		}

		/* Rust refuses a block claiming more than fits (inode.rs
		 * "extent count exceeds"); serving a prefix would read the
		 * rest of the file as holes. */
		if (oh.count > ENGRAM_EXTENTS_PER_OVERFLOW ||
		    oh.count > total_count - loaded) {
			pr_err("engram: overflow block %llu: bad extent count %u\n",
			       addr, oh.count);
			brelse(bh);
			kvfree(extents);
			return -EUCLEAN;
		}

		for (i = 0; i < oh.count; i++) {
			size_t off = ENGRAM_OVERFLOW_OFF_EXTENTS + i * ENGRAM_EXTENT_SIZE;

			engram_parse_extent(data + off, &extents[loaded]);
			loaded++;
		}

		addr = oh.next;
		brelse(bh);
	}

	if (loaded != total_count) {
		pr_err("engram: overflow chain ended after %u of %u extents\n",
		       loaded, total_count);
		kvfree(extents);
		return -EUCLEAN;
	}

	*out_extents = extents;
	*out_count = loaded;
	return 0;
}

/*
 * Port of Rust validate_extents() (inode.rs): a file or symlink extent must
 * neither wrap the address space nor run past the container. Directories keep
 * an OID in extents[0].start, which is not a block address, and holes have no
 * physical storage.
 */
static int engram_validate_extents(u8 type, const struct engram_extent *ext,
				   u32 n, u64 total_blocks)
{
	u32 i;

	if (type == ENGRAM_INODE_TYPE_DIR)
		return 0;
	for (i = 0; i < n; i++) {
		u64 end;

		if (ext[i].start == 0)
			continue;
		if (check_add_overflow(ext[i].start, ext[i].count, &end) ||
		    end > total_blocks) {
			pr_err("engram: extent %u out of range: start=%llu count=%llu total=%llu\n",
			       i, ext[i].start, ext[i].count, total_blocks);
			return -EUCLEAN;
		}
	}
	return 0;
}

/* ── Read inode from B-tree ──────────────────────────────────────── */

/*
 * engram_iget — Read an inode by ID and instantiate it in the VFS cache.
 *
 * Uses iget_locked() for VFS inode cache integration.
 */
struct inode *engram_iget(struct super_block *sb, u64 ino)
{
	struct engram_sb_info *sbi = ENGRAM_SB(sb);
	struct engram_omap vol_omap;
	struct engram_btree inode_tree;
	struct inode *inode;
	struct engram_inode_info *ei;
	struct engram_inode_disk disk_ino;
	u8 key[8];
	u8 *val = NULL;
	u16 vlen = 0;
	int err;

	inode = iget_locked(sb, (unsigned long)ino);
	if (!inode)
		return ERR_PTR(-ENOMEM);

	if (!(engram_inode_is_new(inode)))
		return inode; /* Already cached */

	ei = ENGRAM_I(inode);

	/* Set up omap and inode tree */
	engram_omap_init(&vol_omap, sbi->vol_omap_root);
	inode_tree.root = sbi->vol_inode_root;

	/* Search inode B-tree: key = inode_id as LE u64 */
	engram_put_le64(key, ino);
	err = engram_btree_search_omap(sb, &inode_tree, &vol_omap,
				       key, 8, &val, &vlen);
	if (err) {
		pr_debug("engram: iget: inode %llu not found (err=%d)\n", ino, err);
		goto fail;
	}

	/* Parse on-disk inode header */
	if (engram_parse_inode(val, vlen, &disk_ino) != 0) {
		pr_err("engram: iget: inode %llu parse error\n", ino);
		err = -EINVAL;
		goto fail;
	}

	/* The key is the ID: a record naming another inode is misfiled. */
	if (disk_ino.id != ino) {
		pr_err("engram: iget: record for inode %llu carries id %llu\n",
		       ino, disk_ino.id);
		err = -EUCLEAN;
		goto fail;
	}

	/* Verify CRC32C for v4 inodes */
	if (disk_ino.has_crc) {
		u32 computed_crc = engram_crc32c(val, 80);

		if (computed_crc != disk_ino.inode_crc) {
			pr_err("engram: iget: inode %llu CRC32C mismatch "
			       "(computed=%08x stored=%08x)\n",
			       ino, computed_crc, disk_ino.inode_crc);
			err = -EINVAL;
			goto fail;
		}
	}

	/* Populate engram private data */
	ei->engram_ino = disk_ino.id;
	ei->engram_type = disk_ino.inode_type;
	ei->engram_flags = disk_ino.flags;
	ei->xattr_tree_root = disk_ino.xattr_tree_root;

	/* Load extents */
	{
		u32 raw_num = disk_ino.num_extents;
		int overflow = (raw_num & ENGRAM_EXTENT_OVERFLOW_FLAG) != 0;
		u32 count = raw_num & ~ENGRAM_EXTENT_OVERFLOW_FLAG;

		u32 xo = disk_ino.ext_offset;

		if (overflow && vlen >= xo + 8) {
			u64 overflow_start = engram_get_le64(val + xo);

			err = engram_load_overflow_extents(sb, overflow_start,
							   count,
							   &ei->extents,
							   &ei->num_extents);
			if (err)
				goto fail;
		} else if (count > 0) {
			u32 max_inline = (vlen - xo) / ENGRAM_EXTENT_SIZE;
			u32 i;

			if (count > max_inline)
				count = max_inline;

			ei->extents = kmalloc_array(count, sizeof(*ei->extents),
						    GFP_KERNEL);
			if (!ei->extents) {
				err = -ENOMEM;
				goto fail;
			}
			for (i = 0; i < count; i++)
				engram_parse_extent(val + xo +
						    i * ENGRAM_EXTENT_SIZE,
						    &ei->extents[i]);
			ei->num_extents = count;
		} else {
			ei->extents = NULL;
			ei->num_extents = 0;
		}
	}

	err = engram_validate_extents(disk_ino.inode_type, ei->extents,
				      ei->num_extents, sbi->esb.block_count);
	if (err)
		goto fail;

	/* Set VFS inode fields */
	inode->i_ino = ino;
	set_nlink(inode, disk_ino.link_count);
	i_uid_write(inode, disk_ino.uid);
	i_gid_write(inode, disk_ino.gid);
	/* The on-disk size is attacker-controlled (the v4 CRC is opt-in via the
	 * marker byte, and a crafted image simply recomputes it). Assigning it
	 * unchecked to the SIGNED loff_t let a size of U64_MAX become -1, which
	 * slipped past every `size > LIMIT` guard downstream. */
	if (disk_ino.size > (u64)sb->s_maxbytes) {
		pr_err("engram: iget: inode %llu size %llu exceeds s_maxbytes\n",
		       ino, disk_ino.size);
		err = -EINVAL;
		goto fail;
	}
	inode->i_size = (loff_t)disk_ino.size;
	inode_set_atime_to_ts(inode, ns_to_timespec(disk_ino.accessed));
	inode_set_mtime_to_ts(inode, ns_to_timespec(disk_ino.modified));
	inode_set_ctime_to_ts(inode, ns_to_timespec(disk_ino.changed));

	switch (disk_ino.inode_type) {
	case ENGRAM_INODE_TYPE_DIR:
		inode->i_mode = S_IFDIR | (disk_ino.mode & 07777);
		inode->i_op = &engram_dir_iops;
		inode->i_fop = &engram_dir_fops;
		break;
	case ENGRAM_INODE_TYPE_FILE:
		inode->i_mode = S_IFREG | (disk_ino.mode & 07777);
		inode->i_op = &engram_file_iops;
		inode->i_fop = &engram_file_fops;
		inode->i_mapping->a_ops = &engram_aops;
		inode->i_blocks = (disk_ino.size + 511) / 512;
		break;
	case ENGRAM_INODE_TYPE_SYMLINK:
		inode->i_mode = S_IFLNK | 0777;
		inode->i_op = &engram_symlink_iops;
		inode->i_link = NULL; /* read via get_link */
		break;
	default:
		pr_err("engram: iget: unknown inode type %u for ino %llu\n",
		       disk_ino.inode_type, ino);
		err = -EINVAL;
		goto fail;
	}

	kfree(val);
	unlock_new_inode(inode);
	return inode;

fail:
	kfree(val);
	iget_failed(inode);
	return ERR_PTR(err);
}

/* ── Extent resolution (Sprint 14.4) ────────────────────────────── */

/*
 * Reads walk the file forward, so resolution keeps a cursor on the extent it
 * last landed in. Rescanning from extents[0] for every 4 KB block made a
 * sequential read of an E-extent file cost O(E) per block.
 */
struct engram_extent_cursor {
	u32 idx;         /* extent the cursor currently sits on */
	u64 base;        /* logical block at which extents[idx] begins */
	u64 prefetched;  /* logical block up to which readahead was queued */
	bool prefetch;   /* false: caller is not walking the file forward */
};

static void engram_cursor_init(struct engram_extent_cursor *cur, bool prefetch)
{
	cur->idx = 0;
	cur->base = 0;
	cur->prefetched = 0;
	cur->prefetch = prefetch;
}

/*
 * Resolve a logical block number to a physical block address, advancing the
 * cursor. Returns 0 for holes (sparse) or out-of-range.
 */
static u64 engram_resolve_block(struct engram_inode_info *ei,
				struct engram_extent_cursor *cur,
				u64 logical_block)
{
	/* Backward jump: the cursor is past the target, so restart the walk.
	 * Correctness does not depend on the cursor being where we left it. */
	if (logical_block < cur->base) {
		cur->idx = 0;
		cur->base = 0;
	}

	while (cur->idx < ei->num_extents) {
		const struct engram_extent *ext = &ei->extents[cur->idx];

		if (logical_block - cur->base < ext->count) {
			if (ext->start == 0)
				return 0; /* Hole */
			return ext->start + (logical_block - cur->base);
		}
		cur->base += ext->count;
		cur->idx++;
	}

	return 0; /* Out of range */
}

/* ── File read (Sprint 14.4) ────────────────────────────────────── */

/* Blocks queued per readahead hint: 128 KB, one window per hop. */
#define ENGRAM_PREFETCH_BLOCKS 32

/*
 * Ask the block layer to start fetching the blocks that the folio loop is
 * about to want, so a sequential read is not one synchronous round-trip per
 * 4 KB. This is a hint only — it copies the cursor, reports no errors, and a
 * wrong guess costs a cache miss, never wrong data.
 */
static void engram_prefetch_window(struct super_block *sb,
				   struct engram_inode_info *ei,
				   struct engram_extent_cursor *cur,
				   u64 logical_block, u64 nr_blocks)
{
	struct engram_extent_cursor scan = *cur;
	u64 block_count = ENGRAM_SB(sb)->esb.block_count;
	u64 end, i;

	if (!cur->prefetch)
		return;

	if (logical_block < cur->prefetched)
		return; /* window already queued */

	end = logical_block + ENGRAM_PREFETCH_BLOCKS;
	if (end > nr_blocks)
		end = nr_blocks;

	for (i = logical_block; i < end; i++) {
		u64 phys = engram_resolve_block(ei, &scan, i);

		if (phys != 0 && phys < block_count)
			sb_breadahead(sb, phys);
	}

	cur->prefetched = end;
}

/*
 * Fill one folio. Unlocks the folio on every path, so both .read_folio and
 * .readahead can hand it straight over.
 */
static int engram_read_one_folio(struct folio *folio,
				 struct engram_extent_cursor *cur)
{
	struct inode *inode = folio->mapping->host;
	struct engram_inode_info *ei = ENGRAM_I(inode);
	struct super_block *sb = inode->i_sb;
	loff_t isize = i_size_read(inode);
	pgoff_t index = folio->index;
	u64 logical_block;
	u64 nr_blocks;
	unsigned int blocksize = ENGRAM_BLOCK_SIZE;
	unsigned int blocks_per_page;
	unsigned int i;
	u8 *kaddr;

	/*
	 * ponytail: zstd/AES in-kernel is a whole sprint. Until then refuse the
	 * read — handing back raw compressed/ciphertext bytes as file content is
	 * worse than an error.
	 */
	if (ei->engram_flags & (ENGRAM_INODE_FLAG_COMPRESSED |
				ENGRAM_INODE_FLAG_ENCRYPTED)) {
		folio_unlock(folio);
		return -EOPNOTSUPP;
	}

	blocks_per_page = folio_size(folio) / blocksize;
	logical_block = (u64)index * blocks_per_page;
	nr_blocks = ((u64)isize + blocksize - 1) / blocksize;

	engram_prefetch_window(sb, ei, cur, logical_block, nr_blocks);

	kaddr = kmap_local_folio(folio, 0);

	for (i = 0; i < blocks_per_page; i++) {
		loff_t block_start = (loff_t)(logical_block + i) * blocksize;
		u64 phys;

		if (block_start >= isize) {
			/* Beyond EOF — zero fill */
			memset(kaddr + i * blocksize, 0, blocksize);
			continue;
		}

		phys = engram_resolve_block(ei, cur, logical_block + i);
		if (phys == 0) {
			/* Hole or unallocated — zero fill */
			memset(kaddr + i * blocksize, 0, blocksize);
		} else {
			struct buffer_head *bh = sb_bread(sb, phys);
			unsigned int valid = blocksize;

			if (!bh) {
				kunmap_local(kaddr);
				folio_unlock(folio);
				return -EIO;
			}
			/* The last block of the file is only partly valid: the
			 * bytes past i_size are whatever the block still holds
			 * (a previous file's data). mmap would expose them. */
			if (block_start + blocksize > isize)
				valid = (unsigned int)(isize - block_start);
			memcpy(kaddr + i * blocksize, bh->b_data, valid);
			if (valid < blocksize)
				memset(kaddr + i * blocksize + valid, 0,
				       blocksize - valid);
			brelse(bh);
		}
	}

	kunmap_local(kaddr);
	folio_mark_uptodate(folio);
	folio_unlock(folio);
	return 0;
}

static int engram_readfolio(struct file *file, struct folio *folio)
{
	struct engram_extent_cursor cur;

	/*
	 * No prefetch here. The cursor dies with this one folio, so the window
	 * would re-arm on every call: a random 4 KB read or an mmap fault would
	 * pay 32 extent resolutions and 32 async block reads it will not use.
	 * Sequential access reaches .readahead, which is where the hint pays.
	 */
	engram_cursor_init(&cur, false);
	return engram_read_one_folio(folio, &cur);
}

/*
 * Readahead hands folios out in ascending index order, so one cursor serves
 * the whole batch and the extent list is walked once per window instead of
 * once per block. A folio left !uptodate here is simply retried through
 * .read_folio, which is where the error reaches the caller.
 */
static void engram_readahead(struct readahead_control *rac)
{
	struct engram_extent_cursor cur;
	struct folio *folio;

	engram_cursor_init(&cur, true);

	while ((folio = readahead_folio(rac)) != NULL)
		engram_read_one_folio(folio, &cur);
}

/* ── Symlink (Sprint 14.3) ──────────────────────────────────────── */

static const char *engram_get_link(struct dentry *dentry,
				   struct inode *inode,
				   struct delayed_call *done)
{
	struct engram_inode_info *ei;
	struct super_block *sb;
	char *target;
	u64 remaining;
	size_t offset = 0;
	u32 i;
	u64 len;

	if (!dentry)
		return ERR_PTR(-ECHILD); /* RCU walk, can't block */

	ei = ENGRAM_I(inode);
	sb = inode->i_sb;

	/* Rust reads a target through read_at (zstd, FEK): raw extent bytes
	 * of a compressed or encrypted symlink are not its target. */
	if (ei->engram_flags & (ENGRAM_INODE_FLAG_COMPRESSED |
				ENGRAM_INODE_FLAG_ENCRYPTED))
		return ERR_PTR(-EOPNOTSUPP);

	/* Unsigned comparison: a negative i_size must not read as "small".
	 * (engram_iget now rejects oversized sizes, but this is the last line
	 * of defence before a kmalloc and a memcpy.) */
	len = (u64)inode->i_size;
	if (len == 0 || len > PATH_MAX)
		return ERR_PTR(-EINVAL);

	/* kzalloc, not kmalloc: a symlink whose extents cover fewer bytes than
	 * its size leaves the tail uncopied, and readlink() would hand that
	 * uninitialised kernel heap to userspace. */
	target = kzalloc(len + 1, GFP_KERNEL);
	if (!target)
		return ERR_PTR(-ENOMEM);

	remaining = len;

	for (i = 0; i < ei->num_extents && remaining > 0; i++) {
		struct engram_extent *ext = &ei->extents[i];
		u64 j;

		if (ext->start == 0) {
			/* Hole in symlink — shouldn't happen, zero-fill */
			size_t fill = ext->count * ENGRAM_BLOCK_SIZE;

			if (fill > remaining)
				fill = remaining;
			memset(target + offset, 0, fill);
			offset += fill;
			remaining -= fill;
			continue;
		}

		for (j = 0; j < ext->count && remaining > 0; j++) {
			struct buffer_head *bh = sb_bread(sb, ext->start + j);
			size_t copy_len;

			if (!bh) {
				kfree(target);
				return ERR_PTR(-EIO);
			}

			copy_len = remaining < ENGRAM_BLOCK_SIZE ?
				   remaining : ENGRAM_BLOCK_SIZE;
			memcpy(target + offset, bh->b_data, copy_len);
			brelse(bh);
			offset += copy_len;
			remaining -= copy_len;
		}
	}

	target[len] = '\0';
	set_delayed_call(done, kfree_link, target);
	return target;
}

/* ── Directory lookup (Sprint 14.3) ──────────────────────────────── */

static struct dentry *engram_lookup(struct inode *dir, struct dentry *dentry,
				    unsigned int flags)
{
	struct engram_inode_info *ei = ENGRAM_I(dir);
	struct engram_sb_info *sbi = ENGRAM_SB(dir->i_sb);
	struct engram_omap vol_omap;
	struct engram_btree dir_tree;
	u8 *val = NULL;
	u16 vlen = 0;
	struct inode *child;
	int err;

	if (ei->num_extents == 0) {
		/* Empty directory */
		return d_splice_alias(NULL, dentry);
	}

	/* Directory B-tree root = extents[0].start (OID) */
	engram_omap_init(&vol_omap, sbi->vol_omap_root);
	dir_tree.root = ei->extents[0].start;

	/* Search by filename */
	err = engram_btree_search_omap(dir->i_sb, &dir_tree, &vol_omap,
				       dentry->d_name.name,
				       dentry->d_name.len,
				       &val, &vlen);
	if (err == -ENOENT) {
		/* Not found — negative dentry */
		return d_splice_alias(NULL, dentry);
	}
	if (err)
		return ERR_PTR(err);

	/* Parse directory entry value (9 bytes: inode_id + type) */
	if (vlen < ENGRAM_DIRENT_VAL_SIZE) {
		kfree(val);
		pr_err("engram: lookup: dirent value of %u bytes (< %u)\n",
		       vlen, ENGRAM_DIRENT_VAL_SIZE);
		return ERR_PTR(-EUCLEAN);
	}

	{
		struct engram_dirent_val de;
		umode_t want;

		engram_parse_dirent_val(val, vlen, &de);
		kfree(val);

		switch (de.entry_type) {
		case ENGRAM_INODE_TYPE_FILE:    want = S_IFREG; break;
		case ENGRAM_INODE_TYPE_DIR:     want = S_IFDIR; break;
		case ENGRAM_INODE_TYPE_SYMLINK: want = S_IFLNK; break;
		default:
			pr_err("engram: lookup: dirent type %u\n", de.entry_type);
			return ERR_PTR(-EUCLEAN);
		}

		child = engram_iget(dir->i_sb, de.inode_id);
		if (IS_ERR(child))
			return ERR_CAST(child);
		/* The entry and the inode must agree on what the child is:
		 * readdir reports the entry's type, the VFS acts on the
		 * inode's. */
		if ((child->i_mode & S_IFMT) != want) {
			pr_err("engram: lookup: dirent type %u, inode %llu is mode %o\n",
			       de.entry_type, de.inode_id, child->i_mode & S_IFMT);
			iput(child);
			return ERR_PTR(-EUCLEAN);
		}
	}

	return d_splice_alias(child, dentry);
}

/* ── Getattr (Sprint 14.3) ──────────────────────────────────────── */

static int engram_getattr(struct mnt_idmap *idmap,
			  const struct path *path,
			  struct kstat *stat,
			  u32 request_mask,
			  unsigned int query_flags)
{
	struct inode *inode = d_inode(path->dentry);

	generic_fillattr(idmap, request_mask, inode, stat);
	stat->blksize = ENGRAM_BLOCK_SIZE;
	return 0;
}

/* ── Readdir (Sprint 14.3) ──────────────────────────────────────── */

struct readdir_ctx {
	struct dir_context *ctx;
	loff_t skip;   /* entries to skip (already emitted in prior calls) */
	loff_t count;  /* entries seen so far in this iteration */
};

static int readdir_emit_entry(const u8 *key, u16 klen,
			      const u8 *val, u16 vlen,
			      void *data)
{
	struct readdir_ctx *rctx = data;
	struct engram_dirent_val de;
	unsigned int dtype;

	/* A short value is damage, not an entry to leave out: skipping it
	 * would list a directory short with no error (the finding 4
	 * pattern). */
	if (vlen < ENGRAM_DIRENT_VAL_SIZE) {
		pr_err("engram: readdir: dirent value of %u bytes (< %u)\n",
		       vlen, ENGRAM_DIRENT_VAL_SIZE);
		return -EUCLEAN;
	}

	/* Skip entries already emitted in previous readdir calls */
	if (rctx->count < rctx->skip) {
		rctx->count++;
		return 0;
	}

	engram_parse_dirent_val(val, vlen, &de);

	switch (de.entry_type) {
	case ENGRAM_INODE_TYPE_DIR:
		dtype = DT_DIR;
		break;
	case ENGRAM_INODE_TYPE_SYMLINK:
		dtype = DT_LNK;
		break;
	case ENGRAM_INODE_TYPE_FILE:
		dtype = DT_REG;
		break;
	default:
		/* Rust's InodeType has no other value. */
		pr_err("engram: readdir: dirent type %u\n", de.entry_type);
		return -EUCLEAN;
	}

	if (!dir_emit(rctx->ctx, (const char *)key, klen,
		      de.inode_id, dtype))
		return 1; /* Stop iteration (buffer full) */

	rctx->ctx->pos++;
	rctx->count++;
	return 0;
}

static int engram_readdir(struct file *file, struct dir_context *ctx)
{
	struct inode *inode = file_inode(file);
	struct engram_inode_info *ei = ENGRAM_I(inode);
	struct engram_sb_info *sbi = ENGRAM_SB(inode->i_sb);
	struct engram_omap vol_omap;
	struct engram_btree dir_tree;
	struct readdir_ctx rctx;

	/* Emit . and .. first */
	if (!dir_emit_dots(file, ctx))
		return 0;

	if (ei->num_extents == 0)
		return 0; /* Empty directory */

	/* Directory B-tree root = extents[0].start (OID) */
	engram_omap_init(&vol_omap, sbi->vol_omap_root);
	dir_tree.root = ei->extents[0].start;

	rctx.ctx = ctx;
	rctx.skip = ctx->pos - 2; /* entries already emitted (minus . and ..) */
	rctx.count = 0;

	return engram_btree_for_each_omap(inode->i_sb, &dir_tree, &vol_omap,
					  readdir_emit_entry, &rctx);
}


/* ── Xattr read support (Sprint 15.0) ────────────────────────────── */

/*
 * Per-inode xattr B-tree: OID-routed (nodes resolved through the volume
 * omap), keys are raw xattr names, values are raw xattr values. Read-only.
 */

static ssize_t engram_xattr_lookup(struct inode *inode, const char *name,
				   void *buffer, size_t size)
{
	struct engram_inode_info *ei = ENGRAM_I(inode);
	struct engram_sb_info *sbi = ENGRAM_SB(inode->i_sb);
	struct engram_omap vol_omap;
	struct engram_btree tree;
	u8 *val = NULL;
	u16 vlen = 0;
	size_t nlen = strlen(name);
	int err;

	if (ei->xattr_tree_root == 0)
		return -ENODATA;
	if (nlen == 0 || nlen > 255)
		return -ENODATA;
	/* engram.* is filesystem-internal (FEK id, compression table):
	 * listxattr already hides it, a direct get must not serve it. */
	if (strncmp(name, "engram.", 7) == 0)
		return -ENODATA;

	engram_omap_init(&vol_omap, sbi->vol_omap_root);
	tree.root = ei->xattr_tree_root;

	err = engram_btree_search_omap(inode->i_sb, &tree, &vol_omap,
				       (const u8 *)name, (u16)nlen,
				       &val, &vlen);
	if (err == -ENOENT)
		return -ENODATA;
	if (err)
		return err;

	if (buffer) {
		if (size < vlen) {
			kfree(val);
			return -ERANGE;
		}
		memcpy(buffer, val, vlen);
	}
	kfree(val);
	return vlen;
}

static int engram_xattr_get(const struct xattr_handler *handler,
			    struct dentry *dentry, struct inode *inode,
			    const char *name, void *buffer, size_t size)
{
	/* Catch-all handler (empty prefix): `name` is the full xattr name. */
	return (int)engram_xattr_lookup(inode, name, buffer, size);
}

static const struct xattr_handler engram_xattr_handler = {
	.prefix = "",	/* catch-all: match every namespace */
	.get    = engram_xattr_get,
	/* no .set — read-only filesystem */
};

const struct xattr_handler * const engram_xattr_handlers[] = {
	&engram_xattr_handler,
	NULL,
};

struct engram_listxattr_ctx {
	char *buf;
	size_t size;   /* 0 = size query */
	size_t used;
	int overflow;
};

/*
 * Namespaces an unprivileged listxattr() may see. trusted.* is
 * CAP_SYS_ADMIN-only per VFS policy, and engram.* is filesystem-internal
 * (the FEK id, the compression block table) — neither belongs in a listing
 * we hand to any caller. security.* and system.* are owned by LSMs/ACLs,
 * which this read-only driver does not implement.
 */
static bool engram_xattr_listable(const u8 *key, u16 klen)
{
	static const char user_prefix[] = "user.";

	if (klen <= sizeof(user_prefix) - 1)
		return false;
	return memcmp(key, user_prefix, sizeof(user_prefix) - 1) == 0;
}

static int engram_listxattr_cb(const u8 *key, u16 klen,
			       const u8 *val, u16 vlen, void *ctx_v)
{
	struct engram_listxattr_ctx *ctx = ctx_v;

	if (!engram_xattr_listable(key, klen))
		return 0; /* skip: not visible to this caller */

	if (ctx->buf) {
		if (ctx->used + klen + 1 > ctx->size) {
			ctx->overflow = 1;
			return 1; /* stop */
		}
		memcpy(ctx->buf + ctx->used, key, klen);
		ctx->buf[ctx->used + klen] = '\0';
	}
	ctx->used += klen + 1;
	return 0;
}

ssize_t engram_listxattr(struct dentry *dentry, char *buffer, size_t size)
{
	struct inode *inode = d_inode(dentry);
	struct engram_inode_info *ei = ENGRAM_I(inode);
	struct engram_sb_info *sbi = ENGRAM_SB(inode->i_sb);
	struct engram_omap vol_omap;
	struct engram_btree tree;
	struct engram_listxattr_ctx ctx = {
		.buf = buffer, .size = size, .used = 0, .overflow = 0,
	};
	int err;

	if (ei->xattr_tree_root == 0)
		return 0;

	engram_omap_init(&vol_omap, sbi->vol_omap_root);
	tree.root = ei->xattr_tree_root;

	err = engram_btree_for_each_omap(inode->i_sb, &tree, &vol_omap,
					 engram_listxattr_cb, &ctx);
	if (ctx.overflow)
		return -ERANGE;
	if (err)
		return err;
	return (ssize_t)ctx.used;
}

/* ── Operations tables ───────────────────────────────────────────── */

static const struct inode_operations engram_dir_iops = {
	.lookup    = engram_lookup,
	.getattr   = engram_getattr,
	.listxattr = engram_listxattr,
};

static const struct file_operations engram_dir_fops = {
	.iterate_shared = engram_readdir,
	.llseek         = generic_file_llseek,
};

static const struct inode_operations engram_file_iops = {
	.getattr   = engram_getattr,
	.listxattr = engram_listxattr,
};

static const struct file_operations engram_file_fops = {
	.read_iter  = generic_file_read_iter,
	.mmap       = generic_file_readonly_mmap,
	.llseek     = generic_file_llseek,
	.splice_read = filemap_splice_read,
};

static const struct address_space_operations engram_aops = {
	.read_folio = engram_readfolio,
	.readahead  = engram_readahead,
};

static const struct inode_operations engram_symlink_iops = {
	.get_link  = engram_get_link,
	.getattr   = engram_getattr,
	.listxattr = engram_listxattr,
};
