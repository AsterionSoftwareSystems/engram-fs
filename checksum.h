/* SPDX-License-Identifier: GPL-2.0 */
/*
 * checksum.h — Fletcher-64 and CRC32C for Engram filesystem.
 */

#ifndef _ENGRAM_CHECKSUM_H
#define _ENGRAM_CHECKSUM_H

#include <linux/types.h>

/*
 * engram_fletcher64 - Compute APFS-compatible Fletcher-64.
 * @data: input bytes (interpreted as little-endian u32 words)
 * @len:  byte count (should be a multiple of 4)
 *
 * Returns the 64-bit Fletcher-64 checksum.
 */
u64 engram_fletcher64(const u8 *data, size_t len);

/*
 * engram_crc32c - Compute CRC32C (Castagnoli) checksum.
 * @data: input bytes
 * @len:  byte count
 *
 * Uses the kernel's hardware-accelerated crc32c when available.
 * Returns the 32-bit CRC32C checksum.
 */
u32 engram_crc32c(const u8 *data, size_t len);

#endif /* _ENGRAM_CHECKSUM_H */
