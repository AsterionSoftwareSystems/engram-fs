/* SPDX-License-Identifier: GPL-2.0 */
/*
 * engram.h — Master header for the Engram filesystem kernel module.
 *
 * On-disk format definitions, in-memory structures, and shared constants.
 * All integers on disk are little-endian.
 */

#ifndef _ENGRAM_H
#define _ENGRAM_H

#include <linux/types.h>
#include <linux/fs.h>
#include <linux/mutex.h>

/* ── Magic numbers and version ─────────────────────────────────────── */

#define ENGRAM_SUPER_MAGIC      0x454E4653  /* "ENFS" */
#define ENGRAM_VERSION          8
#define ENGRAM_BLOCK_SIZE       4096
#define ENGRAM_BLOCK_ADDR_INVALID  (~0ULL)

/* Checkpoint ring: blocks [0..64) */
#define ENGRAM_CHECKPOINT_SLOTS 64
#define ENGRAM_FIRST_DATA_BLOCK 64

/* Fletcher-64 footer position (last 8 bytes of a block) */
#define ENGRAM_FLETCHER64_OFFSET (ENGRAM_BLOCK_SIZE - 8)

/*
 * Extents a single inode may hold in memory. The whole list is loaded at
 * iget, 16 bytes per extent, so this bounds one open inode at 4 MB — enough
 * to map a 1 GB file even if every block sits in its own extent. Past it the
 * inode is refused with -EFBIG: a pathologically fragmented file (or an image
 * crafted to claim it is) must not be able to pin hundreds of megabytes of
 * kernel memory per open.
 */
#define ENGRAM_MAX_INODE_EXTENTS  (1u << 18)

/* ── On-disk superblock layout ─────────────────────────────────────
 *
 * Serialized at a fixed position within each checkpoint ring slot.
 * Byte offsets (all little-endian):
 *
 *   @0    magic               u32
 *   @4    version             u32
 *   @8    block_size          u32
 *   @12   _padding            u32
 *   @16   block_count         u64
 *   @24   bitmap_start        u64
 *   @32   bitmap_block_count  u64
 *   @40   refcount_start      u64  (legacy)
 *   @48   refcount_block_count u64 (legacy)
 *   @56   checkpoint_seq      u64
 *   @64   volume_root         u64
 *   @72   next_inode_id       u64
 *   @80   used_blocks         u64
 *   @88   omap_root           u64
 *   @96   next_oid            u64
 *   @104  snapshot_catalog_root u64
 *   @112  refcount_tree_root  u64
 *   @120  sampling_factor     u64
 *   @128  omap_root_crc32c    u32
 *   @132  refcount_root_crc32c u32
 *   @136  snapshot_catalog_root_crc32c u32
 *   @140  cib_start           u64
 *   @148  cib_block_count     u64
 *   @156  volume_catalog_root u64
 *   @164  volume_catalog_root_crc32c u32
 *   @168  cab_start           u64
 *   @176  cab_block_count     u64
 *   @184  container_omap_root u64
 *   @192  container_omap_next_oid u64
 *   @200  integrity_level     u8
 *   @201  sub_version         u8
 *   @202  container_label_len u8
 *   @203  container_label     [u8; label_len]
 *
 * Checkpoint ring slot: superblock data at [0..4088), Fletcher-64 at [4088..4096).
 */

/* Byte offsets within the on-disk superblock block */
#define ENGRAM_SB_OFF_MAGIC              0
#define ENGRAM_SB_OFF_VERSION            4
#define ENGRAM_SB_OFF_BLOCK_SIZE         8
#define ENGRAM_SB_OFF_BLOCK_COUNT       16
#define ENGRAM_SB_OFF_BITMAP_START      24
#define ENGRAM_SB_OFF_BITMAP_COUNT      32
#define ENGRAM_SB_OFF_REFCOUNT_START    40
#define ENGRAM_SB_OFF_REFCOUNT_COUNT    48
#define ENGRAM_SB_OFF_CHECKPOINT_SEQ    56
#define ENGRAM_SB_OFF_VOLUME_ROOT       64
#define ENGRAM_SB_OFF_NEXT_INODE_ID     72
#define ENGRAM_SB_OFF_USED_BLOCKS       80
#define ENGRAM_SB_OFF_OMAP_ROOT         88
#define ENGRAM_SB_OFF_NEXT_OID          96
#define ENGRAM_SB_OFF_SNAP_CAT_ROOT    104
#define ENGRAM_SB_OFF_REFCOUNT_TREE    112
#define ENGRAM_SB_OFF_SAMPLING_FACTOR  120
#define ENGRAM_SB_OFF_OMAP_CRC32C      128
#define ENGRAM_SB_OFF_REFCOUNT_CRC32C  132
#define ENGRAM_SB_OFF_SNAP_CAT_CRC32C  136
#define ENGRAM_SB_OFF_CIB_START        140
#define ENGRAM_SB_OFF_CIB_COUNT        148
#define ENGRAM_SB_OFF_VOLCAT_ROOT      156
#define ENGRAM_SB_OFF_VOLCAT_CRC32C    164
#define ENGRAM_SB_OFF_CAB_START        168
#define ENGRAM_SB_OFF_CAB_COUNT        176
#define ENGRAM_SB_OFF_CONT_OMAP_ROOT   184
#define ENGRAM_SB_OFF_CONT_OMAP_NEXT   192
#define ENGRAM_SB_OFF_INTEGRITY_LEVEL  200
#define ENGRAM_SB_OFF_SUB_VERSION      201
#define ENGRAM_SB_OFF_LABEL_LEN        202
#define ENGRAM_SB_OFF_LABEL_DATA       203

/* ── In-memory superblock (parsed from disk) ───────────────────────── */

struct engram_super_block {
	__u32 block_size;
	__u64 block_count;
	__u64 bitmap_start;
	__u64 bitmap_block_count;
	__u64 refcount_start;
	__u64 refcount_block_count;
	__u64 checkpoint_seq;
	__u64 volume_root;
	__u64 next_inode_id;
	__u64 used_blocks;
	__u64 omap_root;
	__u64 next_oid;
	__u64 snapshot_catalog_root;
	__u64 refcount_tree_root;
	__u64 sampling_factor;
	__u32 omap_root_crc32c;
	__u32 refcount_root_crc32c;
	__u32 snapshot_catalog_root_crc32c;
	__u64 cib_start;
	__u64 cib_block_count;
	__u64 volume_catalog_root;
	__u32 volume_catalog_root_crc32c;
	__u64 cab_start;
	__u64 cab_block_count;
	__u64 container_omap_root;
	__u64 container_omap_next_oid;
	__u8  integrity_level;
	__u8  sub_version;
	char  container_label[256];
	__u8  container_label_len;
};

/* ── VFS-private superblock info ───────────────────────────────────── */

struct engram_sb_info {
	struct engram_super_block esb;  /* parsed on-disk superblock */
	struct mutex fs_lock;           /* global write serialization */
	/* Mounted volume, resolved from the volume catalog at fill_super
	 * (falls back to the legacy single-volume superblock fields). */
	u64 vol_inode_root;             /* inode tree root (OID) */
	u64 vol_omap_root;              /* volume omap root (physical) */
	char vol_name[256];
};

/* ── Accessors ─────────────────────────────────────────────────────── */

static inline struct engram_sb_info *ENGRAM_SB(struct super_block *sb)
{
	return sb->s_fs_info;
}

/* ── Checksum prototypes (checksum.c) ──────────────────────────────── */

u64 engram_fletcher64(const u8 *data, size_t len);
u32 engram_crc32c(const u8 *data, size_t len);

/* ── Super prototypes (super.c) ────────────────────────────────────── */

int engram_parse_superblock(const u8 *data, struct engram_super_block *esb);

#endif /* _ENGRAM_H */
