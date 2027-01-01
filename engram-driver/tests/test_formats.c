/*
 * test_formats.c — Sprint 14.1 userspace format verification test.
 *
 * Opens an engram image (created by FUSE mkfs), parses on-disk structures,
 * and verifies byte-level compatibility with the Rust implementation.
 *
 * Build:  gcc -o test_formats tests/test_formats.c -I. -Wall -Wextra
 * Usage:  ./test_formats <image_path>
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <assert.h>

#define ENGRAM_BLOCK_SIZE 4096

#include "engram_parse.h"

/* ── Checksum implementations (copied from checksum.c for userspace) ─ */

static u64 fletcher64(const u8 *data, size_t len)
{
	u64 sum1 = 0, sum2 = 0;
	size_t n_words = len / 4;
	size_t i;

	for (i = 0; i < n_words; i++) {
		size_t off = i * 4;
		u32 word = (u32)data[off]
			 | ((u32)data[off + 1] << 8)
			 | ((u32)data[off + 2] << 16)
			 | ((u32)data[off + 3] << 24);
		sum1 += word;
		sum2 += sum1;
	}

	u64 c1 = 0xFFFFFFFF - (sum1 + sum2) % 0xFFFFFFFF;
	u64 c2 = 0xFFFFFFFF - (sum1 + c1) % 0xFFFFFFFF;
	return (c2 << 32) | c1;
}

/* CRC32C (Castagnoli) — software table implementation */
static u32 crc32c_table[256];
static int crc32c_table_ready = 0;

static void crc32c_init_table(void)
{
	for (int i = 0; i < 256; i++) {
		u32 crc = (u32)i;
		for (int j = 0; j < 8; j++) {
			if (crc & 1)
				crc = (crc >> 1) ^ 0x82F63B78;
			else
				crc >>= 1;
		}
		crc32c_table[i] = crc;
	}
	crc32c_table_ready = 1;
}

static u32 crc32c(const u8 *data, size_t len)
{
	if (!crc32c_table_ready)
		crc32c_init_table();

	u32 crc = 0xFFFFFFFF;
	for (size_t i = 0; i < len; i++) {
		u32 idx = (crc ^ data[i]) & 0xFF;
		crc = (crc >> 8) ^ crc32c_table[idx];
	}
	return crc ^ 0xFFFFFFFF;
}

/* ── Test infrastructure ─────────────────────────────────────────── */

static int pass_count = 0;
static int fail_count = 0;

#define PASS(msg, ...) do { printf("  [PASS] " msg "\n", ##__VA_ARGS__); pass_count++; } while(0)
#define FAIL(msg, ...) do { printf("  [FAIL] " msg "\n", ##__VA_ARGS__); fail_count++; } while(0)
#define CHECK(cond, msg, ...) do { if (cond) PASS(msg, ##__VA_ARGS__); else FAIL(msg, ##__VA_ARGS__); } while(0)

/* Read a block from the image file */
static int read_block(FILE *f, u64 block_addr, u8 *buf)
{
	if (fseek(f, (long)(block_addr * ENGRAM_BLOCK_SIZE), SEEK_SET) != 0)
		return -1;
	if (fread(buf, 1, ENGRAM_BLOCK_SIZE, f) != ENGRAM_BLOCK_SIZE)
		return -1;
	return 0;
}

/* ── Superblock offset constants (from engram.h) ─────────────────── */

#define SB_OFF_MAGIC              0
#define SB_OFF_VERSION            4
#define SB_OFF_BLOCK_SIZE         8
#define SB_OFF_BLOCK_COUNT       16
#define SB_OFF_BITMAP_START      24
#define SB_OFF_CHECKPOINT_SEQ    56
#define SB_OFF_VOLUME_ROOT       64
#define SB_OFF_NEXT_INODE_ID     72
#define SB_OFF_USED_BLOCKS       80
#define SB_OFF_OMAP_ROOT         88
#define SB_OFF_NEXT_OID          96
#define SB_OFF_VOLCAT_ROOT      156
#define SB_OFF_CONT_OMAP_ROOT   184
#define SB_OFF_INTEGRITY_LEVEL  200
#define SB_OFF_SUB_VERSION      201
#define SB_OFF_LABEL_LEN        202
#define SB_OFF_LABEL_DATA       203

/* ── Test: Sizeof assertions ─────────────────────────────────────── */

static void test_sizeof(void)
{
	printf("--- Sizeof assertions ---\n");

	CHECK(ENGRAM_INO_HEADER_SIZE == 84,
	      "Inode header size = %d (expected 84)", ENGRAM_INO_HEADER_SIZE);
	CHECK(ENGRAM_EXTENT_SIZE == 16,
	      "Extent size = %d (expected 16)", ENGRAM_EXTENT_SIZE);
	CHECK(ENGRAM_DIRENT_VAL_SIZE == 9,
	      "Dirent value size = %d (expected 9)", ENGRAM_DIRENT_VAL_SIZE);
	CHECK(ENGRAM_BTREE_HEADER_SIZE == 16,
	      "B-tree header size = %d (expected 16)", ENGRAM_BTREE_HEADER_SIZE);
	CHECK(ENGRAM_KEYBAG_SIZE == 141,
	      "Keybag size = %d (expected 141)", ENGRAM_KEYBAG_SIZE);
	CHECK(ENGRAM_EXTENTS_PER_OVERFLOW == 254,
	      "Extents per overflow = %d (expected 254)", ENGRAM_EXTENTS_PER_OVERFLOW);
}

/* ── Test: Checksum test vectors ─────────────────────────────────── */

static void test_checksums(void)
{
	printf("--- Checksum test vectors ---\n");

	/* Fletcher-64: two LE u32 words [1, 2] → 0x00000004FFFFFFF8 */
	{
		u8 data[] = {0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00};
		u64 result = fletcher64(data, 8);
		CHECK(result == 0x00000004FFFFFFF8ULL,
		      "Fletcher-64([1,2]) = 0x%016llx (expected 0x00000004FFFFFFF8)",
		      (unsigned long long)result);
	}

	/* Fletcher-64: four words [1,2,3,4] → 0x00000014FFFFFFE1 */
	{
		u8 data[] = {
			0x01, 0x00, 0x00, 0x00,
			0x02, 0x00, 0x00, 0x00,
			0x03, 0x00, 0x00, 0x00,
			0x04, 0x00, 0x00, 0x00,
		};
		u64 result = fletcher64(data, 16);
		CHECK(result == 0x00000014FFFFFFE1ULL,
		      "Fletcher-64([1,2,3,4]) = 0x%016llx (expected 0x00000014FFFFFFE1)",
		      (unsigned long long)result);
	}

	/* Fletcher-64: zeros → 0xFFFFFFFFFFFFFFFF */
	{
		u8 zeros[4088];
		memset(zeros, 0, sizeof(zeros));
		u64 result = fletcher64(zeros, sizeof(zeros));
		CHECK(result == 0xFFFFFFFFFFFFFFFFULL,
		      "Fletcher-64(zeros) = 0x%016llx (expected 0xFFFFFFFFFFFFFFFF)",
		      (unsigned long long)result);
	}

	/* CRC32C: standard test vector "123456789" → 0xE3069283 */
	{
		u32 result = crc32c((const u8 *)"123456789", 9);
		CHECK(result == 0xE3069283,
		      "CRC32C(\"123456789\") = 0x%08x (expected 0xE3069283)", result);
	}

	/* CRC32C: empty → 0 */
	{
		u32 result = crc32c((const u8 *)"", 0);
		CHECK(result == 0x00000000,
		      "CRC32C(\"\") = 0x%08x (expected 0x00000000)", result);
	}
}

/* ── Test: Superblock checkpoint recovery ────────────────────────── */

static void test_superblock(FILE *f)
{
	u8 buf[ENGRAM_BLOCK_SIZE];
	int found = 0;
	u64 best_seq = 0;
	int best_slot = -1;

	printf("--- Superblock checkpoint ring ---\n");

	for (int slot = 0; slot < 64; slot++) {
		if (read_block(f, (u64)slot, buf) != 0)
			continue;

		u64 stored_cksum = engram_get_le64(buf + 4088);
		u64 computed_cksum = fletcher64(buf, 4088);

		if (stored_cksum != computed_cksum)
			continue;

		u32 magic = engram_get_le32(buf + SB_OFF_MAGIC);
		u32 version = engram_get_le32(buf + SB_OFF_VERSION);

		if (magic != 0x454E4653 || version != 8)
			continue;

		u64 seq = engram_get_le64(buf + SB_OFF_CHECKPOINT_SEQ);
		if (best_slot < 0 || seq > best_seq) {
			best_seq = seq;
			best_slot = slot;
		}
		found++;
	}

	CHECK(found > 0, "Found %d valid checkpoint slot(s)", found);
	CHECK(best_slot >= 0, "Best checkpoint: slot=%d, seq=%llu",
	      best_slot, (unsigned long long)best_seq);

	if (best_slot < 0)
		return;

	/* Re-read best slot and parse fields */
	read_block(f, (u64)best_slot, buf);

	u32 magic = engram_get_le32(buf + SB_OFF_MAGIC);
	u32 version = engram_get_le32(buf + SB_OFF_VERSION);
	u32 block_size = engram_get_le32(buf + SB_OFF_BLOCK_SIZE);
	u64 block_count = engram_get_le64(buf + SB_OFF_BLOCK_COUNT);
	u64 bitmap_start = engram_get_le64(buf + SB_OFF_BITMAP_START);
	u64 omap_root = engram_get_le64(buf + SB_OFF_OMAP_ROOT);
	u64 volume_root = engram_get_le64(buf + SB_OFF_VOLUME_ROOT);
	u8 sub_version = buf[SB_OFF_SUB_VERSION];

	CHECK(magic == 0x454E4653, "Magic = 0x%08X (ENFS)", magic);
	CHECK(version == 8, "Version = %u", version);
	CHECK(block_size == 4096, "Block size = %u", block_size);
	CHECK(block_count > 0, "Block count = %llu", (unsigned long long)block_count);
	CHECK(bitmap_start == 64, "Bitmap start = %llu (expected 64)",
	      (unsigned long long)bitmap_start);
	CHECK(omap_root > 0, "Omap root = %llu", (unsigned long long)omap_root);
	CHECK(volume_root > 0, "Volume root = %llu", (unsigned long long)volume_root);

	/* Sub-version: 7 = 'g' (8g) */
	char sub_letter = sub_version ? ('a' + sub_version - 1) : ' ';
	printf("  [INFO] Format: %u%c\n", version, sub_letter);
}

/* ── Test: B-tree node parsing ───────────────────────────────────── */

static void test_btree_node(FILE *f, u64 block_addr, const char *label)
{
	u8 buf[ENGRAM_BLOCK_SIZE];
	struct engram_btree_header hdr;

	printf("--- B-tree node: %s (block %llu) ---\n",
	       label, (unsigned long long)block_addr);

	if (read_block(f, block_addr, buf) != 0) {
		FAIL("Could not read block %llu", (unsigned long long)block_addr);
		return;
	}

	/* Verify Fletcher-64 */
	u64 stored = engram_get_le64(buf + 4088);
	u64 computed = fletcher64(buf, 4088);
	CHECK(stored == computed,
	      "Fletcher-64: stored=0x%016llx computed=0x%016llx",
	      (unsigned long long)stored, (unsigned long long)computed);

	/* Parse header */
	int rc = engram_parse_btree_header(buf, ENGRAM_BLOCK_SIZE, &hdr);
	CHECK(rc == 0, "B-tree header parse: magic=0x%08X", hdr.magic);

	if (rc != 0)
		return;

	int is_leaf = (hdr.flags & ENGRAM_BTREE_FLAG_LEAF) != 0;
	CHECK(hdr.magic == ENGRAM_BTREE_MAGIC || hdr.magic == ENGRAM_BTREE_MAGIC_V2,
	      "Magic = 0x%08X (BTRE)", hdr.magic);
	printf("  [INFO] flags=0x%x (leaf=%d), num_keys=%u\n",
	       hdr.flags, is_leaf, hdr.num_keys);
	if (hdr.has_trailer)
		printf("  [INFO] trailer: oid=%llu xid=%llu type=%u\n",
		       (unsigned long long)hdr.oid,
		       (unsigned long long)hdr.xid, hdr.node_type);

	/* Walk leaf entries to verify we can parse them */
	if (is_leaf && hdr.num_keys > 0) {
		size_t pos = ENGRAM_BTREE_HEADER_SIZE;
		int parsed = 0;

		for (u32 i = 0; i < hdr.num_keys && pos < 4088; i++) {
			if (pos + 4 > 4088) break;
			u16 key_len = engram_get_le16(buf + pos);
			u16 val_len = engram_get_le16(buf + pos + 2);
			pos += 4;

			if (pos + key_len + val_len > 4088) break;
			pos += key_len + val_len;
			parsed++;
		}

		CHECK(parsed == (int)hdr.num_keys,
		      "Parsed %d/%u leaf entries", parsed, hdr.num_keys);
	}
}

/* ── Test: Inode parsing from B-tree ─────────────────────────────── */

static void test_inode_from_btree(FILE *f, u64 btree_block)
{
	u8 buf[ENGRAM_BLOCK_SIZE];
	struct engram_btree_header hdr;

	printf("--- Inode parsing from inode B-tree (block %llu) ---\n",
	       (unsigned long long)btree_block);

	if (read_block(f, btree_block, buf) != 0) {
		FAIL("Could not read inode B-tree block");
		return;
	}

	if (engram_parse_btree_header(buf, ENGRAM_BLOCK_SIZE, &hdr) != 0) {
		FAIL("Not a valid B-tree node");
		return;
	}

	if (!(hdr.flags & ENGRAM_BTREE_FLAG_LEAF)) {
		printf("  [INFO] Internal node — skipping inode parse (need omap)\n");
		return;
	}

	/* Walk leaf entries and try to parse inodes */
	size_t pos = ENGRAM_BTREE_HEADER_SIZE;
	int inodes_parsed = 0;
	int v4_count = 0;
	int v3_count = 0;

	for (u32 i = 0; i < hdr.num_keys && pos + 4 < 4088; i++) {
		u16 key_len = engram_get_le16(buf + pos);
		u16 val_len = engram_get_le16(buf + pos + 2);
		pos += 4;

		if (pos + key_len + val_len > 4088) break;

		const u8 *val_data = buf + pos + key_len;

		if (val_len >= ENGRAM_INO_HEADER_SIZE) {
			struct engram_inode_disk ino;
			if (engram_parse_inode(val_data, val_len, &ino) == 0) {
				inodes_parsed++;

				if (ino.checksum_marker == ENGRAM_INODE_CHECKSUM_MARKER) {
					v4_count++;
					/* Verify CRC32C */
					u32 computed_crc = crc32c(val_data, 80);
					CHECK(computed_crc == ino.inode_crc,
					      "Inode %llu CRC32C: computed=0x%08x stored=0x%08x",
					      (unsigned long long)ino.id,
					      computed_crc, ino.inode_crc);
				} else {
					v3_count++;
				}

				const char *type_str =
					ino.inode_type == ENGRAM_INODE_TYPE_FILE ? "file" :
					ino.inode_type == ENGRAM_INODE_TYPE_DIR  ? "dir" :
					ino.inode_type == ENGRAM_INODE_TYPE_SYMLINK ? "symlink" : "?";

				u32 ext_count = ino.num_extents & ~ENGRAM_EXTENT_OVERFLOW_FLAG;
				int overflow = (ino.num_extents & ENGRAM_EXTENT_OVERFLOW_FLAG) != 0;

				printf("  [INFO] Inode %llu: type=%s, mode=%04o, "
				       "size=%llu, extents=%u%s, links=%u\n",
				       (unsigned long long)ino.id, type_str,
				       ino.mode & 07777,
				       (unsigned long long)ino.size,
				       ext_count, overflow ? " (overflow)" : "",
				       ino.link_count);

				/* Parse inline extents if present */
				if (!overflow && ext_count > 0) {
					size_t ext_off = (size_t)(val_data - buf) + ENGRAM_INO_HEADER_SIZE;
					for (u32 e = 0; e < ext_count && ext_off + 16 <= (size_t)pos + key_len + val_len; e++) {
						struct engram_extent ext;
						engram_parse_extent(buf + ext_off, &ext);
						if (ext.start == 0 && ext.count > 0)
							printf("  [INFO]   Extent %u: HOLE (%llu blocks)\n",
							       e, (unsigned long long)ext.count);
						else
							printf("  [INFO]   Extent %u: start=%llu, count=%llu\n",
							       e, (unsigned long long)ext.start,
							       (unsigned long long)ext.count);
						ext_off += 16;
					}
				}
			}
		}

		pos += key_len + val_len;
	}

	CHECK(inodes_parsed > 0, "Parsed %d inodes (v4=%d, v3=%d)",
	      inodes_parsed, v4_count, v3_count);
}

/* ── Test: Parse LE accessor correctness ─────────────────────────── */

static void test_le_accessors(void)
{
	u8 buf[8];

	printf("--- LE accessor tests ---\n");

	/* u16 */
	buf[0] = 0x34; buf[1] = 0x12;
	CHECK(engram_get_le16(buf) == 0x1234, "get_le16(0x34,0x12) = 0x%04x",
	      engram_get_le16(buf));

	/* u32 */
	buf[0] = 0x78; buf[1] = 0x56; buf[2] = 0x34; buf[3] = 0x12;
	CHECK(engram_get_le32(buf) == 0x12345678, "get_le32 = 0x%08x",
	      engram_get_le32(buf));

	/* u64 */
	buf[0] = 0xEF; buf[1] = 0xCD; buf[2] = 0xAB; buf[3] = 0x90;
	buf[4] = 0x78; buf[5] = 0x56; buf[6] = 0x34; buf[7] = 0x12;
	CHECK(engram_get_le64(buf) == 0x1234567890ABCDEFULL,
	      "get_le64 = 0x%016llx", (unsigned long long)engram_get_le64(buf));

	/* Round-trip */
	u8 rt[8];
	engram_put_le64(rt, 0xDEADBEEFCAFEBABEULL);
	CHECK(engram_get_le64(rt) == 0xDEADBEEFCAFEBABEULL,
	      "put/get round-trip = 0x%016llx",
	      (unsigned long long)engram_get_le64(rt));
}

/* ── Test: Volume record parsing (from volume catalog B-tree) ─────── */

static void test_volume_record_from_btree(FILE *f, u64 btree_block)
{
	u8 buf[ENGRAM_BLOCK_SIZE];
	struct engram_btree_header hdr;

	printf("--- Volume catalog (block %llu) ---\n",
	       (unsigned long long)btree_block);

	if (read_block(f, btree_block, buf) != 0) {
		FAIL("Could not read volume catalog block");
		return;
	}

	if (engram_parse_btree_header(buf, ENGRAM_BLOCK_SIZE, &hdr) != 0) {
		FAIL("Not a valid B-tree node");
		return;
	}

	if (!(hdr.flags & ENGRAM_BTREE_FLAG_LEAF)) {
		printf("  [INFO] Internal node — volume records in leaves\n");
		return;
	}

	size_t pos = ENGRAM_BTREE_HEADER_SIZE;
	int vols_parsed = 0;

	for (u32 i = 0; i < hdr.num_keys && pos + 4 < 4088; i++) {
		u16 key_len = engram_get_le16(buf + pos);
		u16 val_len = engram_get_le16(buf + pos + 2);
		pos += 4;

		if (pos + key_len + val_len > 4088) break;

		const u8 *val_data = buf + pos + key_len;

		struct engram_volume_record vr;
		if (engram_parse_volume_record(val_data, val_len, &vr) == 0) {
			vols_parsed++;
			printf("  [INFO] Volume %llu: \"%s\", inode_tree=%llu, "
			       "omap=%llu, used=%llu, encrypted=%u (mode=%u)\n",
			       (unsigned long long)vr.volume_id,
			       vr.name,
			       (unsigned long long)vr.inode_tree_root,
			       (unsigned long long)vr.omap_root,
			       (unsigned long long)vr.used_blocks,
			       vr.encrypted, vr.encryption_mode);
		}

		pos += key_len + val_len;
	}

	CHECK(vols_parsed > 0, "Parsed %d volume record(s)", vols_parsed);
}

/* ── Helper: resolve OID → physical address via omap B-tree leaf ── */

static u64 resolve_oid(FILE *f, u64 omap_phys, u64 oid)
{
	u8 buf[ENGRAM_BLOCK_SIZE];
	struct engram_btree_header hdr;

	if (read_block(f, omap_phys, buf) != 0)
		return 0;
	if (engram_parse_btree_header(buf, ENGRAM_BLOCK_SIZE, &hdr) != 0)
		return 0;
	if (!(hdr.flags & ENGRAM_BTREE_FLAG_LEAF))
		return 0;  /* TODO: traverse internal nodes */

	size_t pos = ENGRAM_BTREE_HEADER_SIZE;
	for (u32 i = 0; i < hdr.num_keys && pos + 4 < 4088; i++) {
		u16 kl = engram_get_le16(buf + pos);
		u16 vl = engram_get_le16(buf + pos + 2);
		pos += 4;
		if (pos + kl + vl > 4088) break;
		/* An omap value is the physical address, optionally followed by
		 * the transaction that wrote the object. Both are the same
		 * mapping; the address is always the first eight bytes. */
		if (kl == 8 && (vl == 8 || vl == 16)) {
			u64 entry_oid = engram_get_le64(buf + pos);
			u64 entry_phys = engram_get_le64(buf + pos + 8);
			if (entry_oid == oid)
				return entry_phys;
		}
		pos += kl + vl;
	}
	return 0;
}

/* ── Main ────────────────────────────────────────────────────────── */

int main(int argc, char *argv[])
{
	if (argc != 2) {
		fprintf(stderr, "Usage: %s <image_path>\n", argv[0]);
		return 1;
	}

	FILE *f = fopen(argv[1], "rb");
	if (!f) {
		fprintf(stderr, "Cannot open %s: %s\n", argv[1], strerror(errno));
		return 1;
	}

	printf("=== Engram Format Verification Test (Sprint 14.1) ===\n");
	printf("Image: %s\n\n", argv[1]);

	/* Pure unit tests (no image needed) */
	test_sizeof();
	test_checksums();
	test_le_accessors();

	/* Image-based tests */
	test_superblock(f);

	/* Find the best checkpoint to get omap_root and volume_root */
	u8 sb_buf[ENGRAM_BLOCK_SIZE];
	u64 best_seq = 0;
	int best_slot = -1;

	for (int slot = 0; slot < 64; slot++) {
		if (read_block(f, (u64)slot, sb_buf) != 0) continue;
		u64 stored = engram_get_le64(sb_buf + 4088);
		u64 computed = fletcher64(sb_buf, 4088);
		if (stored != computed) continue;
		u32 magic = engram_get_le32(sb_buf + SB_OFF_MAGIC);
		if (magic != 0x454E4653) continue;
		u64 seq = engram_get_le64(sb_buf + SB_OFF_CHECKPOINT_SEQ);
		if (best_slot < 0 || seq > best_seq) {
			best_seq = seq;
			best_slot = slot;
		}
	}

	if (best_slot >= 0) {
		read_block(f, (u64)best_slot, sb_buf);

		u64 omap_root = engram_get_le64(sb_buf + SB_OFF_OMAP_ROOT);
		u64 volume_root = engram_get_le64(sb_buf + SB_OFF_VOLUME_ROOT);
		u64 volcat_root = engram_get_le64(sb_buf + SB_OFF_VOLCAT_ROOT);
		u64 cont_omap_root = engram_get_le64(sb_buf + SB_OFF_CONT_OMAP_ROOT);

		/* Test container omap B-tree (if non-zero) */
		if (cont_omap_root > 0)
			test_btree_node(f, cont_omap_root, "container omap");

		/* Test volume omap B-tree */
		if (omap_root > 0)
			test_btree_node(f, omap_root, "volume omap");

		/*
		 * volume_root is an OID resolved via volume omap.
		 * volcat_root is an OID resolved via container omap.
		 */
		if (omap_root > 0 && volume_root > 0) {
			u64 phys = resolve_oid(f, omap_root, volume_root);
			if (phys > 0) {
				printf("  [INFO] Volume root OID %llu → physical block %llu\n",
				       (unsigned long long)volume_root,
				       (unsigned long long)phys);
				test_inode_from_btree(f, phys);
			} else {
				FAIL("Could not resolve volume_root OID %llu via omap",
				     (unsigned long long)volume_root);
			}
		}

		/* Volume catalog: OID resolved via container omap */
		if (cont_omap_root > 0 && volcat_root > 0) {
			u64 volcat_phys = resolve_oid(f, cont_omap_root, volcat_root);
			if (volcat_phys > 0) {
				printf("  [INFO] Volcat root OID %llu → physical block %llu\n",
				       (unsigned long long)volcat_root,
				       (unsigned long long)volcat_phys);
				test_volume_record_from_btree(f, volcat_phys);
			} else {
				FAIL("Could not resolve volcat_root OID %llu via container omap",
				     (unsigned long long)volcat_root);
			}
		}
	}

	fclose(f);

	printf("\n=== Results: %d passed, %d failed ===\n", pass_count, fail_count);
	if (fail_count == 0)
		printf("ALL TESTS PASSED\n");
	else
		printf("SOME TESTS FAILED\n");

	return fail_count;
}
