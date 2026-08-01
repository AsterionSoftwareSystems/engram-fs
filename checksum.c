// SPDX-License-Identifier: GPL-2.0
/*
 * checksum.c — Fletcher-64 and CRC32C for Engram filesystem.
 *
 * Fletcher-64: APFS-compatible metadata checksum.
 *   Algorithm from apfsprogs/lib/checksum.c (Gabriel Krisman Bertazi).
 *   Interprets input as little-endian u32 words.
 *
 * CRC32C: Uses kernel's hardware-accelerated implementation via <linux/crc32c.h>.
 *   Castagnoli polynomial 0x82F63B78.
 */

#include <linux/types.h>
#include <linux/crc32c.h>
#include "checksum.h"

/*
 * engram_fletcher64 - Compute APFS-compatible Fletcher-64.
 *
 * Matches the Rust implementation in engram-fs/src/checksum.rs lines 87-104.
 */
u64 engram_fletcher64(const u8 *data, size_t len)
{
	u64 sum1 = 0, sum2 = 0;
	u64 c1, c2;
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

	c1 = 0xFFFFFFFF - (sum1 + sum2) % 0xFFFFFFFF;
	c2 = 0xFFFFFFFF - (sum1 + c1) % 0xFFFFFFFF;
	return (c2 << 32) | c1;
}

/*
 * engram_crc32c - Compute CRC32C using kernel's implementation.
 *
 * The kernel's crc32c() uses hardware acceleration (CRC32C instruction on x86)
 * when available, falling back to software table lookup.
 *
 * Note: kernel crc32c() takes an initial seed; we use ~0U and invert the result
 * to match the standard CRC32C used by the Rust implementation.
 */
u32 engram_crc32c(const u8 *data, size_t len)
{
	/*
	 * Kernel crc32c() does NOT invert seed or result.
	 * Rust engram uses standard CRC32C: seed = ~0, final XOR = ~0.
	 * So we pass ~0U as seed and invert the result.
	 */
	return ~crc32c(~0U, data, len);
}
