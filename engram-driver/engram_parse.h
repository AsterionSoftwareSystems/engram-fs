/* SPDX-License-Identifier: GPL-2.0 */
/*
 * engram_parse.h — On-disk format definitions and parse helpers.
 *
 * Sprint 14.1: All packed C structs matching the Rust on-disk formats.
 * All integers on disk are little-endian.
 *
 * Reference: engram-fs/src/{inode.rs, btree.rs, volume.rs, snapshot.rs,
 *            directory.rs, crypto.rs, superblock.rs}
 */

#ifndef _ENGRAM_PARSE_H
#define _ENGRAM_PARSE_H

#ifdef __KERNEL__
#include <linux/types.h>
#include <linux/byteorder/generic.h>
#else
/* Userspace compatibility */
#include <stdint.h>
#include <stddef.h>
#include <string.h>
typedef uint8_t  u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t  s64;
typedef u16 __le16;
typedef u32 __le32;
typedef u64 __le64;
/* LE accessors for userspace (assuming x86 little-endian host) */
static inline u16 le16_to_cpu(u16 v) { return v; }
static inline u32 le32_to_cpu(u32 v) { return v; }
static inline u64 le64_to_cpu(u64 v) { return v; }
static inline u16 cpu_to_le16(u16 v) { return v; }
static inline u32 cpu_to_le32(u32 v) { return v; }
static inline u64 cpu_to_le64(u64 v) { return v; }
#endif

/* ── Inode on-disk format (v4, Sprint 13.16) ─────────────────────────
 *
 * 84-byte fixed header, followed by inline extents or overflow pointer.
 * Stored as B-tree values in volume inode trees.
 */

#define ENGRAM_INODE_TYPE_FILE    1
#define ENGRAM_INODE_TYPE_DIR     2
#define ENGRAM_INODE_TYPE_SYMLINK 3

/* Inode flags (byte at offset 9) */
#define ENGRAM_INODE_FLAG_COMPRESSED  0x01
#define ENGRAM_INODE_FLAG_EXT_TABLE   0x02
#define ENGRAM_INODE_FLAG_ENCRYPTED   0x04
#define ENGRAM_INODE_FLAG_CLONE_HINT  0x08
#define ENGRAM_INODE_FLAG_SPARSE      0x10

/* v4 CRC32C marker at offset 10 */
#define ENGRAM_INODE_CHECKSUM_MARKER  0xCC

/* Extent overflow flag in num_extents */
#define ENGRAM_EXTENT_OVERFLOW_FLAG   0x80000000U

/* Max inline extents before requiring overflow blocks */
#define ENGRAM_MAX_INLINE_EXTENTS     200

/* Extents per overflow block: (4096 - 16 header - 8 fletcher64) / 16 */
#define ENGRAM_EXTENTS_PER_OVERFLOW   254

/* Inode header byte offsets */
#define ENGRAM_INO_OFF_ID                0
#define ENGRAM_INO_OFF_TYPE              8
#define ENGRAM_INO_OFF_FLAGS             9
#define ENGRAM_INO_OFF_CKSUM_MARKER     10
#define ENGRAM_INO_OFF_PAD              11
#define ENGRAM_INO_OFF_LINK_COUNT       12
#define ENGRAM_INO_OFF_SIZE             16
#define ENGRAM_INO_OFF_CREATED          24
#define ENGRAM_INO_OFF_MODIFIED         32
#define ENGRAM_INO_OFF_CHANGED          40
#define ENGRAM_INO_OFF_ACCESSED         48
#define ENGRAM_INO_OFF_MODE             56
#define ENGRAM_INO_OFF_UID              60
#define ENGRAM_INO_OFF_GID              64
#define ENGRAM_INO_OFF_NUM_EXTENTS      68
#define ENGRAM_INO_OFF_XATTR_ROOT       72
#define ENGRAM_INO_OFF_CRC              80
#define ENGRAM_INO_HEADER_SIZE          84
#define ENGRAM_INO_V3_HEADER_SIZE       80

/*
 * Parsed in-memory inode structure (NOT on-disk packed struct).
 * We parse manually from byte offsets for portability.
 */
struct engram_inode_disk {
	u64 id;
	u8  inode_type;
	u8  flags;
	u8  checksum_marker;
	u32 link_count;
	u64 size;
	u64 created;
	u64 modified;
	u64 changed;
	u64 accessed;
	u32 mode;
	u32 uid;
	u32 gid;
	u32 num_extents;
	u64 xattr_tree_root;
	u32 inode_crc;
	u8  has_crc;        /* v4: marker present and CRC field in range */
	u32 ext_offset;     /* where inline extents / overflow pointer start */
};

/* ── Extent format (16 bytes) ────────────────────────────────────────
 *
 *   @0-7:  start  u64 LE  (block address; 0 = hole/sparse sentinel)
 *   @8-15: count  u64 LE  (number of contiguous blocks)
 */

#define ENGRAM_EXTENT_SIZE  16

struct engram_extent {
	u64 start;  /* 0 = hole */
	u64 count;
};

/* ── Extent overflow block format ────────────────────────────────────
 *
 *   @0-3:     magic        u32 LE  (0x4558544F "EXTO")
 *   @4-11:    next         u64 LE  (next overflow block; 0 = last)
 *   @12-15:   count        u32 LE  (number of extents in this block)
 *   @16-4087: extents      [16 bytes each] × count
 *   @4088-4095: fletcher64 u64 LE  (covers [0..4088))
 */

#define ENGRAM_EXTENT_OVERFLOW_MAGIC  0x4558544FU  /* "EXTO" */

#define ENGRAM_OVERFLOW_OFF_MAGIC      0
#define ENGRAM_OVERFLOW_OFF_NEXT       4
#define ENGRAM_OVERFLOW_OFF_COUNT     12
#define ENGRAM_OVERFLOW_OFF_EXTENTS   16

struct engram_overflow_header {
	u32 magic;
	u64 next;
	u32 count;
};

/* ── B-tree node format ──────────────────────────────────────────────
 *
 *   @0-3:     magic      u32 LE  (0x42545245 "BTRE")
 *   @4-7:     flags      u32 LE  (bit 0 = is_leaf)
 *   @8-11:    num_keys   u32 LE
 *   @12-15:   reserved   u32 LE  (must be 0)
 *   @16-4087: entries    (variable-length keys/values)
 *   @4088-4095: fletcher64  u64 LE  (covers [0..4088))
 *
 * A node written with magic 0x32545245 carries an object trailer immediately
 * before the checksum, and its entries stop 24 bytes earlier:
 *
 *   @4064-4071: oid        u64 LE  (OID for omap-routed trees, address for physical)
 *   @4072-4079: xid        u64 LE  (transaction that wrote this node)
 *   @4080-4083: type       u32 LE
 *   @4084-4087: subtype    u32 LE  (reserved, 0)
 *
 * The trailer is inside the checksummed range, so a torn write cannot rewrite
 * an identity unnoticed.
 *
 * Leaf entry:  [key_len: u16][val_len: u16][key_data][val_data]
 * Internal:    [leftmost_child: u64] then [key_len: u16][key][child: u64]...
 */

#define ENGRAM_BTREE_MAGIC       0x42545245U  /* "BTRE" */
#define ENGRAM_BTREE_MAGIC_V2    0x32545245U  /* node carries an object trailer */
#define ENGRAM_BTREE_TRAILER_SIZE 24
#define ENGRAM_BTREE_OFF_TRAILER  (ENGRAM_BLOCK_SIZE - 8 - ENGRAM_BTREE_TRAILER_SIZE)
#define ENGRAM_BTREE_FLAG_LEAF   1
#define ENGRAM_BTREE_HEADER_SIZE 16

#define ENGRAM_BTREE_OFF_MAGIC     0
#define ENGRAM_BTREE_OFF_FLAGS     4
#define ENGRAM_BTREE_OFF_NUM_KEYS  8
#define ENGRAM_BTREE_OFF_RESERVED 12
#define ENGRAM_BTREE_OFF_ENTRIES  16

struct engram_btree_header {
	u32 magic;
	u32 flags;
	u32 num_keys;
	u32 reserved;
	/* Non-zero when magic is V2; the fields below are then meaningful. */
	u32 has_trailer;
	u64 oid;
	u64 xid;
	u32 node_type;
};

/* ── Directory entry value (9 bytes in B-tree value) ─────────────────
 *
 *   @0-7: inode_id    u64 LE
 *   @8:   entry_type  u8  (1=File, 2=Dir, 3=Symlink)
 *
 * B-tree key: filename (UTF-8 bytes)
 */

#define ENGRAM_DIRENT_VAL_SIZE  9

struct engram_dirent_val {
	u64 inode_id;
	u8  entry_type;
};

/* ── Volume record (variable length in B-tree value) ─────────────────
 *
 *   @0-7:    volume_id       u64 LE
 *   @8-9:    name_len        u16 LE
 *   @10+:    name            [name_len bytes, UTF-8]
 *   Then:
 *     inode_tree_root     u64
 *     next_inode_id       u64
 *     quota_blocks        u64
 *     reserve_blocks      u64
 *     used_blocks         u64
 *     created             u64
 *     modified            u64
 *     omap_root           u64
 *     next_oid            u64
 *     encrypted           u8
 *     keybag_block        u64
 *     encryption_mode     u8
 *
 * Total: 10 + name_len + 72 + 18 = 100 + name_len bytes (full v8g)
 */

#define ENGRAM_VOLREC_FIXED_BEFORE_NAME  10  /* volume_id(8) + name_len(2) */

/* Encryption modes */
#define ENGRAM_ENCRYPT_NONE       0
#define ENGRAM_ENCRYPT_VOLUME     1
#define ENGRAM_ENCRYPT_PER_FILE   2

struct engram_volume_record {
	u64  volume_id;
	char name[256];
	u16  name_len;
	u64  inode_tree_root;
	u64  next_inode_id;
	u64  quota_blocks;
	u64  reserve_blocks;
	u64  used_blocks;
	u64  created;
	u64  modified;
	u64  omap_root;
	u64  next_oid;
	u8   encrypted;
	u64  keybag_block;
	u8   encryption_mode;
};

/* ── Snapshot record (variable length in B-tree value) ───────────────
 *
 *   @0-1:    name_len        u16 LE
 *   @2+:     name            [name_len bytes, UTF-8]
 *   Then:
 *     created           u64
 *     omap_root         u64
 *     volume_root       u64
 *     next_oid          u64
 *     next_inode_id     u64
 *     used_blocks       u64
 *     volume_id         u64  (optional; defaults to 1)
 */

struct engram_snapshot_record {
	char name[256];
	u16  name_len;
	u64  created;
	u64  omap_root;
	u64  volume_root;
	u64  next_oid;
	u64  next_inode_id;
	u64  used_blocks;
	u64  volume_id;
};

/* ── Keybag format (141 bytes) ───────────────────────────────────────
 *
 *   @0:      version       u8    (=1)
 *   @1-32:   salt          [32 bytes]
 *   @33-36:  argon2_time   u32 LE
 *   @37-40:  argon2_mem    u32 LE
 *   @41-44:  argon2_par    u32 LE
 *   @45-108: encrypted_vek [64 bytes]
 *   @109-140: verify_hash  [32 bytes]
 */

#define ENGRAM_KEYBAG_VERSION         1
#define ENGRAM_KEYBAG_SIZE          141
#define ENGRAM_VEK_SIZE              64
#define ENGRAM_SALT_SIZE             32
#define ENGRAM_HASH_SIZE             32
#define ENGRAM_FEK_ID_SIZE           16

#define ENGRAM_KEYBAG_OFF_VERSION     0
#define ENGRAM_KEYBAG_OFF_SALT        1
#define ENGRAM_KEYBAG_OFF_TIME       33
#define ENGRAM_KEYBAG_OFF_MEM        37
#define ENGRAM_KEYBAG_OFF_PAR        41
#define ENGRAM_KEYBAG_OFF_VEK        45
#define ENGRAM_KEYBAG_OFF_HASH      109

struct engram_keybag {
	u8  version;
	u8  salt[ENGRAM_SALT_SIZE];
	u32 argon2_time;
	u32 argon2_mem;
	u32 argon2_par;
	u8  encrypted_vek[ENGRAM_VEK_SIZE];
	u8  verify_hash[ENGRAM_HASH_SIZE];
};

/* ── CRC32C data block integrity ─────────────────────────────────────
 *
 * Not a footer: Rust (8h+) keeps a CRC32C of each full 4096-byte stored
 * block in the container's checksum tree (superblock @460). These two
 * constants are historical and unused by the driver.
 */

#define ENGRAM_CRC32C_SIZE          4
#define ENGRAM_DATA_CHECKSUM_OFFSET (ENGRAM_BLOCK_SIZE - ENGRAM_CRC32C_SIZE)

/* ── Parse helpers ───────────────────────────────────────────────────
 *
 * Manual field extraction from raw byte buffers.
 * These avoid packed-struct alignment issues across architectures.
 */

static inline u16 engram_get_le16(const u8 *p)
{
	return (u16)p[0] | ((u16)p[1] << 8);
}

static inline u32 engram_get_le32(const u8 *p)
{
	return (u32)p[0] | ((u32)p[1] << 8) |
	       ((u32)p[2] << 16) | ((u32)p[3] << 24);
}

static inline u64 engram_get_le64(const u8 *p)
{
	return (u64)p[0] | ((u64)p[1] << 8) |
	       ((u64)p[2] << 16) | ((u64)p[3] << 24) |
	       ((u64)p[4] << 32) | ((u64)p[5] << 40) |
	       ((u64)p[6] << 48) | ((u64)p[7] << 56);
}

static inline void engram_put_le16(u8 *p, u16 v)
{
	p[0] = (u8)(v);
	p[1] = (u8)(v >> 8);
}

static inline void engram_put_le32(u8 *p, u32 v)
{
	p[0] = (u8)(v);
	p[1] = (u8)(v >> 8);
	p[2] = (u8)(v >> 16);
	p[3] = (u8)(v >> 24);
}

static inline void engram_put_le64(u8 *p, u64 v)
{
	p[0] = (u8)(v);
	p[1] = (u8)(v >> 8);
	p[2] = (u8)(v >> 16);
	p[3] = (u8)(v >> 24);
	p[4] = (u8)(v >> 32);
	p[5] = (u8)(v >> 40);
	p[6] = (u8)(v >> 48);
	p[7] = (u8)(v >> 56);
}

/* ── Inode parser ────────────────────────────────────────────────────
 *
 * Parse raw B-tree value bytes into an engram_inode_disk.
 * Returns 0 on success, -1 on error.
 */
static inline int engram_parse_inode(const u8 *data, size_t len,
				     struct engram_inode_disk *ino)
{
	/* v3 inodes (no CRC marker) are 80 bytes; v4 adds the CRC at @80. */
	if (len < ENGRAM_INO_V3_HEADER_SIZE)
		return -1;

	ino->id              = engram_get_le64(data + ENGRAM_INO_OFF_ID);
	ino->inode_type      = data[ENGRAM_INO_OFF_TYPE];
	ino->flags           = data[ENGRAM_INO_OFF_FLAGS];
	ino->checksum_marker = data[ENGRAM_INO_OFF_CKSUM_MARKER];
	ino->link_count      = engram_get_le32(data + ENGRAM_INO_OFF_LINK_COUNT);
	ino->size            = engram_get_le64(data + ENGRAM_INO_OFF_SIZE);
	ino->created         = engram_get_le64(data + ENGRAM_INO_OFF_CREATED);
	ino->modified        = engram_get_le64(data + ENGRAM_INO_OFF_MODIFIED);
	ino->changed         = engram_get_le64(data + ENGRAM_INO_OFF_CHANGED);
	ino->accessed        = engram_get_le64(data + ENGRAM_INO_OFF_ACCESSED);
	ino->mode            = engram_get_le32(data + ENGRAM_INO_OFF_MODE);
	ino->uid             = engram_get_le32(data + ENGRAM_INO_OFF_UID);
	ino->gid             = engram_get_le32(data + ENGRAM_INO_OFF_GID);
	ino->num_extents     = engram_get_le32(data + ENGRAM_INO_OFF_NUM_EXTENTS);
	ino->xattr_tree_root = engram_get_le64(data + ENGRAM_INO_OFF_XATTR_ROOT);
	ino->has_crc = len >= ENGRAM_INO_HEADER_SIZE &&
		       ino->checksum_marker == ENGRAM_INODE_CHECKSUM_MARKER;
	ino->inode_crc = ino->has_crc ?
		engram_get_le32(data + ENGRAM_INO_OFF_CRC) : 0;
	/* Extents follow the CRC in v4 and the xattr root in v3 (Rust
	 * inode.rs from_bytes_ext). */
	ino->ext_offset = ino->has_crc ? ENGRAM_INO_HEADER_SIZE :
					 ENGRAM_INO_V3_HEADER_SIZE;

	return 0;
}

/* Parse an extent from raw bytes */
static inline void engram_parse_extent(const u8 *data, struct engram_extent *ext)
{
	ext->start = engram_get_le64(data);
	ext->count = engram_get_le64(data + 8);
}

/* Parse a B-tree node header from raw bytes */
static inline int engram_parse_btree_header(const u8 *data, size_t len,
					    struct engram_btree_header *hdr)
{
	if (len < ENGRAM_BTREE_HEADER_SIZE)
		return -1;

	hdr->magic    = engram_get_le32(data + ENGRAM_BTREE_OFF_MAGIC);
	hdr->flags    = engram_get_le32(data + ENGRAM_BTREE_OFF_FLAGS);
	hdr->num_keys = engram_get_le32(data + ENGRAM_BTREE_OFF_NUM_KEYS);
	hdr->reserved = engram_get_le32(data + ENGRAM_BTREE_OFF_RESERVED);

	hdr->has_trailer = 0;
	hdr->oid = 0;
	hdr->xid = 0;
	hdr->node_type = 0;

	if (hdr->magic == ENGRAM_BTREE_MAGIC_V2) {
		if (len < ENGRAM_BLOCK_SIZE)
			return -1;
		hdr->has_trailer = 1;
		hdr->oid       = engram_get_le64(data + ENGRAM_BTREE_OFF_TRAILER);
		hdr->xid       = engram_get_le64(data + ENGRAM_BTREE_OFF_TRAILER + 8);
		hdr->node_type = engram_get_le32(data + ENGRAM_BTREE_OFF_TRAILER + 16);
	} else if (hdr->magic != ENGRAM_BTREE_MAGIC) {
		return -1;
	}

	return 0;
}

/* Parse a directory entry value from raw bytes */
static inline int engram_parse_dirent_val(const u8 *data, size_t len,
					  struct engram_dirent_val *de)
{
	if (len < ENGRAM_DIRENT_VAL_SIZE)
		return -1;

	de->inode_id   = engram_get_le64(data);
	de->entry_type = data[8];

	return 0;
}

/* Parse an overflow block header */
static inline int engram_parse_overflow_header(const u8 *data, size_t len,
					       struct engram_overflow_header *oh)
{
	if (len < ENGRAM_OVERFLOW_OFF_EXTENTS)
		return -1;

	oh->magic = engram_get_le32(data + ENGRAM_OVERFLOW_OFF_MAGIC);
	oh->next  = engram_get_le64(data + ENGRAM_OVERFLOW_OFF_NEXT);
	oh->count = engram_get_le32(data + ENGRAM_OVERFLOW_OFF_COUNT);

	if (oh->magic != ENGRAM_EXTENT_OVERFLOW_MAGIC)
		return -1;

	return 0;
}

/* Parse a volume record from variable-length bytes */
static inline int engram_parse_volume_record(const u8 *data, size_t len,
					     struct engram_volume_record *vr)
{
	size_t pos;

	if (len < ENGRAM_VOLREC_FIXED_BEFORE_NAME)
		return -1;

	vr->volume_id = engram_get_le64(data);
	vr->name_len  = engram_get_le16(data + 8);

	if (vr->name_len > 255 || len < 10 + (size_t)vr->name_len)
		return -1;

	memcpy(vr->name, data + 10, vr->name_len);
	vr->name[vr->name_len] = '\0';

	pos = 10 + vr->name_len;

	/* 9 x u64 fields = 72 bytes */
	if (len < pos + 72)
		return -1;

	vr->inode_tree_root = engram_get_le64(data + pos); pos += 8;
	vr->next_inode_id   = engram_get_le64(data + pos); pos += 8;
	vr->quota_blocks    = engram_get_le64(data + pos); pos += 8;
	vr->reserve_blocks  = engram_get_le64(data + pos); pos += 8;
	vr->used_blocks     = engram_get_le64(data + pos); pos += 8;
	vr->created         = engram_get_le64(data + pos); pos += 8;
	vr->modified        = engram_get_le64(data + pos); pos += 8;
	vr->omap_root       = engram_get_le64(data + pos); pos += 8;
	vr->next_oid        = engram_get_le64(data + pos); pos += 8;

	/* Optional fields with backward-compat defaults */
	if (pos < len) {
		vr->encrypted = data[pos]; pos += 1;
	} else {
		vr->encrypted = 0;
	}

	if (pos + 8 <= len) {
		vr->keybag_block = engram_get_le64(data + pos); pos += 8;
	} else {
		vr->keybag_block = 0;
	}

	if (pos < len) {
		vr->encryption_mode = data[pos]; pos += 1;
	} else {
		vr->encryption_mode = vr->encrypted ? ENGRAM_ENCRYPT_VOLUME : ENGRAM_ENCRYPT_NONE;
	}

	return 0;
}

/* Parse a snapshot record from variable-length bytes */
static inline int engram_parse_snapshot_record(const u8 *data, size_t len,
					       struct engram_snapshot_record *sr)
{
	size_t pos;

	if (len < 2)
		return -1;

	sr->name_len = engram_get_le16(data);
	if (sr->name_len > 255 || len < 2 + (size_t)sr->name_len)
		return -1;

	memcpy(sr->name, data + 2, sr->name_len);
	sr->name[sr->name_len] = '\0';

	pos = 2 + sr->name_len;

	/* 6 required u64 fields = 48 bytes */
	if (len < pos + 48)
		return -1;

	sr->created       = engram_get_le64(data + pos); pos += 8;
	sr->omap_root     = engram_get_le64(data + pos); pos += 8;
	sr->volume_root   = engram_get_le64(data + pos); pos += 8;
	sr->next_oid      = engram_get_le64(data + pos); pos += 8;
	sr->next_inode_id = engram_get_le64(data + pos); pos += 8;
	sr->used_blocks   = engram_get_le64(data + pos); pos += 8;

	/* Optional volume_id (backward compat: default=1) */
	if (pos + 8 <= len) {
		sr->volume_id = engram_get_le64(data + pos);
	} else {
		sr->volume_id = 1;
	}

	return 0;
}

/* Parse a keybag from raw block bytes */
static inline int engram_parse_keybag(const u8 *data, size_t len,
				      struct engram_keybag *kb)
{
	if (len < ENGRAM_KEYBAG_SIZE)
		return -1;

	kb->version = data[ENGRAM_KEYBAG_OFF_VERSION];
	if (kb->version != ENGRAM_KEYBAG_VERSION)
		return -1;

	memcpy(kb->salt, data + ENGRAM_KEYBAG_OFF_SALT, ENGRAM_SALT_SIZE);
	kb->argon2_time = engram_get_le32(data + ENGRAM_KEYBAG_OFF_TIME);
	kb->argon2_mem  = engram_get_le32(data + ENGRAM_KEYBAG_OFF_MEM);
	kb->argon2_par  = engram_get_le32(data + ENGRAM_KEYBAG_OFF_PAR);
	memcpy(kb->encrypted_vek, data + ENGRAM_KEYBAG_OFF_VEK, ENGRAM_VEK_SIZE);
	memcpy(kb->verify_hash, data + ENGRAM_KEYBAG_OFF_HASH, ENGRAM_HASH_SIZE);

	return 0;
}

#endif /* _ENGRAM_PARSE_H */
