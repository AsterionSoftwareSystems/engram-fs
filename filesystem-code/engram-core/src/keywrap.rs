/// RFC 3394 AES Key Wrap over the AES-256 core already in this tree.
///
/// The key hierarchy has no MAC anywhere, so how key material is wrapped is
/// the only integrity its storage gets. The XOR wrap this replaces had none —
/// any 64 bytes "unwrapped" under any key — and leaned on a separate
/// `verify_hash = SHA-256(VEK)`, which doubled as a credential-free
/// VEK-equality oracle across volumes. AES-KW folds the verification into
/// the unwrap: the 64-bit integrity value rejects a wrong key, a tampered
/// blob, or a blob lifted from anywhere else, all at 2^-64, all
/// indistinguishably. One primitive, one failure mode.
///
/// Payloads here are always whole 64-bit blocks (32-byte KEKs, 64-byte
/// VEKs), so the RFC 5649 padding variant is not needed.

use aes::Aes256;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};

/// RFC 3394 §2.2.3.1 initial value.
const IV: u64 = 0xA6A6_A6A6_A6A6_A6A6;

/// Wrap `plain` (n×8 bytes, n ≥ 2) under `kek`. Output is `plain.len() + 8`.
pub fn wrap(kek: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    assert!(plain.len() >= 16 && plain.len() % 8 == 0,
        "AES-KW wraps two or more whole 64-bit blocks");
    let cipher = Aes256::new(GenericArray::from_slice(kek));
    let n = plain.len() / 8;

    let mut a = IV;
    let mut r: Vec<[u8; 8]> = plain.chunks_exact(8)
        .map(|c| c.try_into().unwrap())
        .collect();

    let mut buf = [0u8; 16];
    for j in 0..6u64 {
        for i in 0..n {
            buf[..8].copy_from_slice(&a.to_be_bytes());
            buf[8..].copy_from_slice(&r[i]);
            cipher.encrypt_block(GenericArray::from_mut_slice(&mut buf));
            let t = (n as u64) * j + (i as u64) + 1;
            a = u64::from_be_bytes(buf[..8].try_into().unwrap()) ^ t;
            r[i].copy_from_slice(&buf[8..]);
        }
    }

    let mut out = Vec::with_capacity(plain.len() + 8);
    out.extend_from_slice(&a.to_be_bytes());
    for ri in &r {
        out.extend_from_slice(ri);
    }
    out
}

/// Unwrap under `kek`. `None` is a wrong key or a tampered blob — the two
/// are indistinguishable by design, and callers must treat both as "this
/// credential does not open this slot".
pub fn unwrap(kek: &[u8; 32], wrapped: &[u8]) -> Option<Vec<u8>> {
    if wrapped.len() < 24 || wrapped.len() % 8 != 0 {
        return None;
    }
    let cipher = Aes256::new(GenericArray::from_slice(kek));
    let n = wrapped.len() / 8 - 1;

    let mut a = u64::from_be_bytes(wrapped[..8].try_into().unwrap());
    let mut r: Vec<[u8; 8]> = wrapped[8..].chunks_exact(8)
        .map(|c| c.try_into().unwrap())
        .collect();

    let mut buf = [0u8; 16];
    for j in (0..6u64).rev() {
        for i in (0..n).rev() {
            let t = (n as u64) * j + (i as u64) + 1;
            buf[..8].copy_from_slice(&(a ^ t).to_be_bytes());
            buf[8..].copy_from_slice(&r[i]);
            cipher.decrypt_block(GenericArray::from_mut_slice(&mut buf));
            a = u64::from_be_bytes(buf[..8].try_into().unwrap());
            r[i].copy_from_slice(&buf[8..]);
        }
    }

    if a != IV {
        return None;
    }
    let mut out = Vec::with_capacity(n * 8);
    for ri in &r {
        out.extend_from_slice(ri);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 3394 §4.6: 256-bit KEK wrapping 256-bit key data. If this does
    /// not match, nothing else about the hierarchy matters.
    #[test]
    fn rfc_3394_vector_4_6() {
        let kek: [u8; 32] = (0..32u8).collect::<Vec<_>>().try_into().unwrap();
        // Key Data = 00112233445566778899AABBCCDDEEFF000102030405060708090A0B0C0D0E0F
        let mut key = Vec::with_capacity(32);
        key.extend((0x00..=0x0Fu8).map(|i| i * 0x11));
        key.extend(0x00..=0x0Fu8);
        let expected = "28C9F404C4B810F4CBCCB35CFB87F8263F5786E2D80ED326CBC7F0E71A99F43BFB988B9B7A02DD21";

        let wrapped = wrap(&kek, &key);
        let hex: String = wrapped.iter().map(|b| format!("{:02X}", b)).collect();
        assert_eq!(hex, expected);
        assert_eq!(unwrap(&kek, &wrapped).as_deref(), Some(&key[..]));
    }

    #[test]
    fn the_two_sizes_this_filesystem_uses_round_trip() {
        let kek = [0x5Au8; 32];
        for len in [32usize, 64] {
            let payload: Vec<u8> = (0..len as u8).collect();
            let wrapped = wrap(&kek, &payload);
            assert_eq!(wrapped.len(), len + 8);
            assert_eq!(unwrap(&kek, &wrapped).as_deref(), Some(&payload[..]));
        }
    }

    #[test]
    fn every_single_flipped_bit_is_rejected() {
        let kek = [0x77u8; 32];
        let wrapped = wrap(&kek, &[0xC3u8; 64]);
        for byte in 0..wrapped.len() {
            for bit in [0x01u8, 0x80] {
                let mut bad = wrapped.clone();
                bad[byte] ^= bit;
                assert!(unwrap(&kek, &bad).is_none(),
                    "byte {} bit {:#04x} unwrapped anyway", byte, bit);
            }
        }
    }

    #[test]
    fn a_wrong_key_is_rejected() {
        let wrapped = wrap(&[0xAAu8; 32], &[0x11u8; 32]);
        assert!(unwrap(&[0xABu8; 32], &wrapped).is_none());
    }

    #[test]
    fn malformed_lengths_are_rejected_not_panicked_on() {
        let kek = [0u8; 32];
        assert!(unwrap(&kek, &[]).is_none());
        assert!(unwrap(&kek, &[0u8; 8]).is_none());
        assert!(unwrap(&kek, &[0u8; 23]).is_none());
        assert!(unwrap(&kek, &[0u8; 25]).is_none());
    }
}
