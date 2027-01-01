/// Checksum functions — shared across all modules.
///
/// CRC32: Polynomial 0xEDB88320 (ISO 3309 / ITU-T V.42).
/// CRC32C: Polynomial 0x82F63B78 (Castagnoli). Used for data block integrity (Sprint 8b).
/// Fletcher-64: APFS-compatible metadata checksum (Sprint 7.5).
///
/// CONTRACT §11: All metadata structures carry checksums.
/// Checksum verification is mandatory on read. A failed checksum is a hard error.

/// CRC32 lookup table — computed at compile time.
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut crc = i;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB88320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i as usize] = crc;
        i += 1;
    }
    table
};

/// Compute CRC32 over a byte slice.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFFFFFFu32;
    for &byte in data {
        let index = ((crc ^ byte as u32) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[index];
    }
    crc ^ 0xFFFFFFFF
}

/// CRC32C (Castagnoli) lookup table — computed at compile time.
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut crc = i;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0x82F63B78;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i as usize] = crc;
        i += 1;
    }
    table
};

/// Compute CRC32C (Castagnoli) over a byte slice.
///
/// Used for data block integrity checksums (Sprint 8b).
/// Different polynomial from CRC32 — better error detection for random bit flips.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = 0xFFFFFFFFu32;
    for &byte in data {
        let index = ((crc ^ byte as u32) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[index];
    }
    crc ^ 0xFFFFFFFF
}

/// Continue a running CRC32C over a second span of bytes.
///
/// `crc32c` returns the finalized (XOR'd) value, which cannot be fed back in
/// directly. This un-finalizes `prev`, folds `data` in, and re-finalizes, so
/// `crc32c_continue(crc32c(a), b) == crc32c(a || b)` for any split — including
/// empty spans on either side.
///
/// Needed when the bytes being checksummed are not contiguous: the container
/// keybag's CRC covers its header prefix and its entry array but skips the
/// CRC field sitting between them.
pub fn crc32c_continue(prev: u32, data: &[u8]) -> u32 {
    let mut crc = prev ^ 0xFFFFFFFF;
    for &byte in data {
        let index = ((crc ^ byte as u32) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[index];
    }
    crc ^ 0xFFFFFFFF
}

/// Size of a CRC32C checksum in bytes.
pub const CRC32C_SIZE: usize = 4;

/// Offset of the CRC32C footer within a data block (BLOCK_SIZE - CRC32C_SIZE).
pub const DATA_CHECKSUM_OFFSET: usize = 4092;

/// Compute Fletcher-64 over a byte slice (APFS-compatible).
///
/// Interprets the input as little-endian u32 words.
/// Algorithm from `apfsprogs/lib/checksum.c` (Gabriel Krisman Bertazi).
///
/// Used for all metadata object checksums (B-tree nodes, checkpoint blocks).
pub fn fletcher64(data: &[u8]) -> u64 {
    let mut sum1: u64 = 0;
    let mut sum2: u64 = 0;

    let n_words = data.len() / 4;
    for i in 0..n_words {
        let off = i * 4;
        let word = u32::from_le_bytes([
            data[off], data[off + 1], data[off + 2], data[off + 3],
        ]) as u64;
        sum1 += word;
        sum2 += sum1;
    }

    let c1 = 0xFFFFFFFF - (sum1 + sum2) % 0xFFFFFFFF;
    let c2 = 0xFFFFFFFF - (sum1 + c1) % 0xFFFFFFFF;
    (c2 << 32) | c1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_vectors() {
        // IEEE 802.3 test vector: CRC32("123456789") = 0xCBF43926
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
        // Empty input
        assert_eq!(crc32(b""), 0x00000000);
        // Single byte
        assert_eq!(crc32(b"a"), 0xE8B7BE43);
    }

    #[test]
    fn crc32_nonzero_for_zero_data() {
        // A block of zeros should NOT produce CRC32 = 0.
        // This is important: it means legacy nodes (zero padding at end)
        // will always fail CRC verification → detectable.
        let zeros = vec![0u8; 4092];
        assert_ne!(crc32(&zeros), 0);
    }

    #[test]
    fn crc32c_known_vectors() {
        // CRC32C("123456789") = 0xE3069283 (iSCSI standard test vector)
        assert_eq!(crc32c(b"123456789"), 0xE3069283);
        // Empty input
        assert_eq!(crc32c(b""), 0x00000000);
    }

    #[test]
    fn crc32c_nonzero_for_zero_data() {
        let zeros = vec![0u8; 4092];
        assert_ne!(crc32c(&zeros), 0);
    }

    #[test]
    fn crc32c_differs_from_crc32() {
        // Ensure CRC32C and CRC32 produce different results for the same input.
        let data = b"123456789";
        assert_ne!(crc32c(data), crc32(data));
    }

    #[test]
    fn crc32c_continue_matches_one_shot_at_every_split() {
        // crc32c(a‖b) == crc32c_continue(crc32c(a), b) for any split point,
        // including empty spans on either side.
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        for split in [0, 1, 7, 60, 255, 500, 999, 1000] {
            let (a, b) = data.split_at(split);
            assert_eq!(
                crc32c(&data),
                crc32c_continue(crc32c(a), b),
                "split at {} diverged", split,
            );
        }
        // Chained three ways still agrees.
        let (ab, c) = data.split_at(400);
        let (a, b) = ab.split_at(133);
        let chained = crc32c_continue(crc32c_continue(crc32c(a), b), c);
        assert_eq!(crc32c(&data), chained);
    }

    #[test]
    fn fletcher64_known_vectors() {
        // Two LE u32 words: [1, 2]
        // sum1=3, sum2=4, c1=0xFFFFFFF8, c2=4 → 0x00000004_FFFFFFF8
        let data = [0x01u8, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00];
        assert_eq!(fletcher64(&data), 0x00000004_FFFFFFF8);

        // Four LE u32 words: [1, 2, 3, 4]
        let data4 = [
            0x01, 0x00, 0x00, 0x00,
            0x02, 0x00, 0x00, 0x00,
            0x03, 0x00, 0x00, 0x00,
            0x04, 0x00, 0x00, 0x00,
        ];
        assert_eq!(fletcher64(&data4), 0x00000014_FFFFFFE1);
    }

    #[test]
    fn fletcher64_nonzero_for_zero_data() {
        // A block of zeros must NOT produce fletcher64 = 0.
        // (It produces 0xFFFFFFFF_FFFFFFFF — all ones.)
        let zeros = vec![0u8; 4088];
        let result = fletcher64(&zeros);
        assert_ne!(result, 0, "fletcher64 of zeros must not be 0");
        assert_eq!(result, 0xFFFFFFFF_FFFFFFFF);
    }
}
