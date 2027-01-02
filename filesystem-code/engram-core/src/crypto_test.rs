use super::*;
use crate::block::BLOCK_SIZE;

// ── AES-256-XTS roundtrip ──────────────────────────────────────────

#[test]
fn aes_xts_encrypt_decrypt_roundtrip() {
    let vek = Vek::generate();
    let original = [0x42u8; BLOCK_SIZE];
    let mut block = original;

    aes_xts_encrypt_block(&vek, 100, &mut block);
    // Encrypted data should differ from plaintext
    assert_ne!(&block[..], &original[..]);

    aes_xts_decrypt_block(&vek, 100, &mut block);
    assert_eq!(&block[..], &original[..]);
}

#[test]
fn aes_xts_different_addresses_different_ciphertext() {
    let vek = Vek::generate();
    let plaintext = [0xABu8; BLOCK_SIZE];

    let mut block_a = plaintext;
    let mut block_b = plaintext;

    aes_xts_encrypt_block(&vek, 100, &mut block_a);
    aes_xts_encrypt_block(&vek, 200, &mut block_b);

    // Same plaintext at different addresses → different ciphertext
    assert_ne!(&block_a[..], &block_b[..]);
}

#[test]
fn aes_xts_wrong_address_decryption_fails() {
    let vek = Vek::generate();
    let original = [0x55u8; BLOCK_SIZE];
    let mut block = original;

    aes_xts_encrypt_block(&vek, 100, &mut block);
    // Decrypt with wrong address → garbage
    aes_xts_decrypt_block(&vek, 999, &mut block);
    assert_ne!(&block[..], &original[..]);
}

#[test]
fn aes_xts_wrong_key_decryption_fails() {
    let vek1 = Vek::generate();
    let vek2 = Vek::generate();
    let original = [0x77u8; BLOCK_SIZE];
    let mut block = original;

    aes_xts_encrypt_block(&vek1, 100, &mut block);
    // Decrypt with different key → garbage
    aes_xts_decrypt_block(&vek2, 100, &mut block);
    assert_ne!(&block[..], &original[..]);
}

#[test]
fn aes_xts_zero_block_encrypts() {
    let vek = Vek::generate();
    let mut block = [0u8; BLOCK_SIZE];

    aes_xts_encrypt_block(&vek, 0, &mut block);
    // Even zero plaintext should produce non-zero ciphertext
    assert!(!block.iter().all(|&b| b == 0));
}

// ── Keybag create / unlock ─────────────────────────────────────────

#[test]
fn keybag_create_and_unlock() {
    let passphrase = b"test-passphrase-123";
    let (keybag, vek) = Keybag::create(passphrase).unwrap();

    assert_eq!(keybag.version, KEYBAG_VERSION);

    let unlocked_vek = keybag.unlock(passphrase).unwrap();
    assert_eq!(&vek.key[..], &unlocked_vek.key[..]);
}

#[test]
fn keybag_wrong_passphrase_rejected() {
    let (keybag, _vek) = Keybag::create(b"correct-passphrase").unwrap();

    let result = keybag.unlock(b"wrong-passphrase");
    assert!(result.is_err());
    match result.unwrap_err() {
        CryptoError::InvalidPassphrase => {} // expected
        other => panic!("expected InvalidPassphrase, got: {:?}", other),
    }
}

#[test]
fn keybag_empty_passphrase_works() {
    // Empty passphrase is technically valid (user's choice)
    let (keybag, vek) = Keybag::create(b"").unwrap();
    let unlocked = keybag.unlock(b"").unwrap();
    assert_eq!(&vek.key[..], &unlocked.key[..]);
}

// ── Keybag serialization ───────────────────────────────────────────

#[test]
fn keybag_serialize_deserialize_roundtrip() {
    let (keybag, _vek) = Keybag::create(b"my-passphrase").unwrap();

    let bytes = keybag.to_bytes();
    assert_eq!(bytes.len(), KEYBAG_SERIALIZED_SIZE);

    let restored = Keybag::from_bytes(&bytes).unwrap();
    assert_eq!(restored.version, keybag.version);
    assert_eq!(&restored.salt[..], &keybag.salt[..]);
    assert_eq!(restored.argon2_time, keybag.argon2_time);
    assert_eq!(restored.argon2_mem, keybag.argon2_mem);
    assert_eq!(restored.argon2_par, keybag.argon2_par);
    assert_eq!(&restored.encrypted_vek[..], &keybag.encrypted_vek[..]);
    assert_eq!(&restored.verify_hash[..], &keybag.verify_hash[..]);
}

#[test]
fn keybag_block_roundtrip() {
    let passphrase = b"block-roundtrip-test";
    let (keybag, vek) = Keybag::create(passphrase).unwrap();

    let block = keybag.to_block();
    let restored = Keybag::from_block(&block).unwrap();

    // Restored keybag should unlock with same passphrase
    let unlocked = restored.unlock(passphrase).unwrap();
    assert_eq!(&vek.key[..], &unlocked.key[..]);
}

#[test]
fn keybag_from_bytes_too_short_fails() {
    let short_data = [0u8; 10];
    let result = Keybag::from_bytes(&short_data);
    assert!(matches!(result, Err(CryptoError::MalformedKeybag)));
}

#[test]
fn keybag_unsupported_version_rejected() {
    let (mut keybag, _) = Keybag::create(b"test").unwrap();
    keybag.version = 99; // bogus version

    let result = keybag.unlock(b"test");
    assert!(matches!(result, Err(CryptoError::UnsupportedVersion { version: 99 })));
}

// ── Rekey ──────────────────────────────────────────────────────────

#[test]
fn keybag_rekey_changes_passphrase() {
    let old_pass = b"old-passphrase";
    let new_pass = b"new-passphrase";

    let (keybag, original_vek) = Keybag::create(old_pass).unwrap();

    // Rekey with new passphrase
    let new_keybag = keybag.rekey(old_pass, new_pass).unwrap();

    // Old passphrase should fail on new keybag
    assert!(new_keybag.unlock(old_pass).is_err());

    // New passphrase should succeed and return same VEK
    let unlocked = new_keybag.unlock(new_pass).unwrap();
    assert_eq!(&original_vek.key[..], &unlocked.key[..]);
}

#[test]
fn keybag_rekey_wrong_old_passphrase_fails() {
    let (keybag, _) = Keybag::create(b"correct").unwrap();

    let result = keybag.rekey(b"wrong", b"new");
    assert!(matches!(result, Err(CryptoError::InvalidPassphrase)));
}

// ── VEK generation ─────────────────────────────────────────────────

#[test]
fn vek_generate_produces_nonzero() {
    let vek = Vek::generate();
    // Extremely unlikely that a 64-byte random value is all zeros
    assert!(!vek.key.iter().all(|&b| b == 0));
}

#[test]
fn vek_generate_unique() {
    let vek1 = Vek::generate();
    let vek2 = Vek::generate();
    assert_ne!(&vek1.key[..], &vek2.key[..]);
}

// ── Per-File Encryption Key (FEK) derivation tests ──────────────

#[test]
fn derive_fek_deterministic() {
    let vek = Vek::generate();
    let id = generate_encryption_id();
    let fek1 = derive_fek(&vek, &id);
    let fek2 = derive_fek(&vek, &id);
    assert_eq!(&fek1.key[..], &fek2.key[..],
        "same VEK + same id must produce identical FEK");
}

#[test]
fn derive_fek_different_id() {
    let vek = Vek::generate();
    let id1 = generate_encryption_id();
    let id2 = generate_encryption_id();
    let fek1 = derive_fek(&vek, &id1);
    let fek2 = derive_fek(&vek, &id2);
    assert_ne!(&fek1.key[..], &fek2.key[..],
        "same VEK + different id must produce different FEK");
}

#[test]
fn derive_fek_different_vek() {
    let vek1 = Vek::generate();
    let vek2 = Vek::generate();
    let id = generate_encryption_id();
    let fek1 = derive_fek(&vek1, &id);
    let fek2 = derive_fek(&vek2, &id);
    assert_ne!(&fek1.key[..], &fek2.key[..],
        "different VEK + same id must produce different FEK");
}

/// The keybag has no checksum of its own and its Argon2 parameters are used
/// before the passphrase can be verified — a corrupt m_cost would ask for
/// terabytes, a corrupt t_cost would spin forever.
#[test]
fn keybag_rejects_absurd_argon2_params() {
    let (mut kb, _vek) = Keybag::create(b"correct horse").unwrap();
    assert!(kb.unlock(b"correct horse").is_ok());

    kb.argon2_mem = u32::MAX;
    assert!(matches!(kb.unlock(b"correct horse"), Err(CryptoError::MalformedKeybag)));

    kb.argon2_mem = DEFAULT_ARGON2_MEM;
    kb.argon2_time = u32::MAX;
    assert!(matches!(kb.unlock(b"correct horse"), Err(CryptoError::MalformedKeybag)));

    kb.argon2_time = 0;
    assert!(matches!(kb.unlock(b"correct horse"), Err(CryptoError::MalformedKeybag)));
}
