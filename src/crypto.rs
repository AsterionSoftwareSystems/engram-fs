//! Per-volume encryption — AES-256-XTS with Argon2id key derivation.
//!
//! # CONFIDENTIALITY ONLY — NOTHING HERE IS AUTHENTICATED
//!
//! Every primitive in this module hides data. None of them proves who wrote it.
//! There is no MAC on a block, no MAC on the keybag, and no authenticated root
//! in the checkpoint. An attacker who can write to the raw image can reorder,
//! replay, splice, truncate and forge without any of it being detected, and the
//! Fletcher-64 / CRC32C checksums do not help: they are unkeyed, so whoever
//! forges the bytes also forges the checksum.
//!
//! Callers must not read "encrypted" as "tamper-evident". Do not build a
//! trust decision on the fact that a block decrypted successfully — under XTS
//! every 4096-byte input decrypts to *something*, and garbage is indistinguishable
//! from an attacker's chosen old version of the same block.
//!
//! `docs/SECURITY.md` is the operator-facing threat model: what an attacker with
//! raw image access can and cannot do today, what the checksum tree actually
//! buys, and which deployments this encryption is unsuitable for. Read it before
//! extending this module or promising anything about it.
//!
//! Encryption is transparent at the BlockDevice I/O boundary:
//! - `read_block()` decrypts after disk read (before cache)
//! - `sync()` encrypts before disk write (cache stores plaintext)
//! - Superblock (block 0) and checkpoint ring (blocks 1..64) are NEVER encrypted.
//!
//! Keybag: one per encrypted volume, stores the encrypted Volume Encryption Key (VEK).
//! The VEK is a 64-byte AES-256-XTS key pair (key1 + key2).
//! The keybag is encrypted/decrypted using a key derived from a user passphrase via Argon2id.
//!
//! APFS reference: `apfsck/crypto.c` — simplified (no container keybag, no per-file keys).

use aes::Aes256;
use aes::cipher::KeyInit;
use aes::cipher::generic_array::GenericArray;
use xts_mode::{Xts128, get_tweak_default};
use argon2::{Argon2, Algorithm, Version, Params};
use sha2::{Sha256, Sha512, Digest};
use rand::RngCore;
use rand::rngs::OsRng;

use crate::block::{Block, BLOCK_SIZE};

// ── Constants ──────────────────────────────────────────────────────

/// VEK size: 64 bytes = two AES-256 keys (32 bytes each) for XTS mode.
pub const VEK_SIZE: usize = 64;

/// Salt size for Argon2id key derivation.
pub const SALT_SIZE: usize = 32;

/// SHA-256 hash size for VEK verification.
pub const HASH_SIZE: usize = 32;

/// Keybag version (format identifier).
pub const KEYBAG_VERSION: u8 = 1;

/// Default Argon2id parameters — balance security vs. speed.
/// time_cost=3, mem_cost=65536 KB (64 MB), parallelism=4.
pub const DEFAULT_ARGON2_TIME: u32 = 3;
pub const DEFAULT_ARGON2_MEM: u32 = 65536;
pub const DEFAULT_ARGON2_PAR: u32 = 4;

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum CryptoError {
    /// Passphrase verification failed — wrong passphrase or corrupted keybag.
    InvalidPassphrase,
    /// Keybag format version is unsupported.
    UnsupportedVersion { version: u8 },
    /// Keybag data is malformed (wrong size, bad fields).
    MalformedKeybag,
    /// Argon2 key derivation failed.
    Kdf(String),
}

impl std::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CryptoError::InvalidPassphrase => write!(f, "invalid passphrase"),
            CryptoError::UnsupportedVersion { version } =>
                write!(f, "unsupported keybag version: {}", version),
            CryptoError::MalformedKeybag => write!(f, "malformed keybag data"),
            CryptoError::Kdf(msg) => write!(f, "key derivation error: {}", msg),
        }
    }
}

impl std::error::Error for CryptoError {}

// ── Volume Encryption Key ──────────────────────────────────────────

/// Volume Encryption Key — 64-byte AES-256-XTS key pair.
///
/// key[0..32]  = AES-256 key 1 (data encryption)
/// key[32..64] = AES-256 key 2 (tweak encryption)
#[derive(Clone)]
pub struct Vek {
    pub key: [u8; VEK_SIZE],
}

/// A derived `Debug` would print the raw key bytes, so a stray `{:?}` in a log
/// line, an `unwrap_err()` or a panic message would put the volume key on disk
/// or on a terminal. Redact it — nothing legitimate needs to format a key.
impl std::fmt::Debug for Vek {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Vek([redacted; {}])", VEK_SIZE)
    }
}

/// Best-effort scrub so a freed key is not left in the heap for a later
/// allocation, a core dump or swap to pick up. `write_volatile` is what keeps
/// the compiler from eliding a write to memory that is about to die.
///
/// This is not a guarantee: `Vek` is `Clone`, values get moved and copied, and
/// nothing here pins pages against swap. It shrinks the window, it does not
/// close it.
impl Drop for Vek {
    fn drop(&mut self) {
        for byte in self.key.iter_mut() {
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl Vek {
    /// Generate a random VEK using the OS random number generator.
    pub fn generate() -> Self {
        let mut key = [0u8; VEK_SIZE];
        OsRng.fill_bytes(&mut key);
        Vek { key }
    }

    /// Compute SHA-256 hash for passphrase verification.
    fn hash(&self) -> [u8; HASH_SIZE] {
        let mut hasher = Sha256::new();
        hasher.update(&self.key);
        let result = hasher.finalize();
        let mut hash = [0u8; HASH_SIZE];
        hash.copy_from_slice(&result);
        hash
    }
}

// ── Keybag ─────────────────────────────────────────────────────────

/// On-disk keybag — stores the encrypted VEK for a volume.
///
/// Serialized format (141 bytes):
///   version:        u8          (1 byte)
///   salt:           [u8; 32]    (32 bytes)
///   argon2_time:    u32 LE      (4 bytes)
///   argon2_mem:     u32 LE      (4 bytes)
///   argon2_par:     u32 LE      (4 bytes)
///   encrypted_vek:  [u8; 64]    (64 bytes — AES-256-XTS encrypted)
///   verify_hash:    [u8; 32]    (32 bytes — SHA-256 of plaintext VEK)
///   Total: 141 bytes. Fits easily in a single 4096-byte block.
pub struct Keybag {
    pub version: u8,
    pub salt: [u8; SALT_SIZE],
    pub argon2_time: u32,
    pub argon2_mem: u32,
    pub argon2_par: u32,
    pub encrypted_vek: [u8; VEK_SIZE],
    pub verify_hash: [u8; HASH_SIZE],
}

/// Serialized keybag size in bytes.
/// Where the redundant keybag copies live inside the keybag block. A 512-byte
/// torn write spans at most one of them.
const KEYBAG_COPY_OFFSETS: [usize; 3] = [0, 1024, 2048];

pub const KEYBAG_SERIALIZED_SIZE: usize = 1 + SALT_SIZE + 4 + 4 + 4 + VEK_SIZE + HASH_SIZE; // 141

impl Keybag {
    /// Create a new keybag: generate random VEK, encrypt with passphrase.
    ///
    /// Returns the keybag (for on-disk storage) and the plaintext VEK
    /// (for immediate use in BlockDevice encryption).
    pub fn create(passphrase: &[u8]) -> Result<(Self, Vek), CryptoError> {
        let vek = Vek::generate();
        let verify_hash = vek.hash();

        // Generate random salt
        let mut salt = [0u8; SALT_SIZE];
        OsRng.fill_bytes(&mut salt);

        // Derive wrapping key from passphrase
        let wrapping_key = derive_key(
            passphrase, &salt,
            DEFAULT_ARGON2_TIME, DEFAULT_ARGON2_MEM, DEFAULT_ARGON2_PAR,
        )?;

        // Encrypt VEK with wrapping key (XOR — simple and sufficient since
        // the wrapping key is derived from a strong KDF)
        let encrypted_vek = xor_encrypt_vek(&vek.key, &wrapping_key);

        Ok((
            Keybag {
                version: KEYBAG_VERSION,
                salt,
                argon2_time: DEFAULT_ARGON2_TIME,
                argon2_mem: DEFAULT_ARGON2_MEM,
                argon2_par: DEFAULT_ARGON2_PAR,
                encrypted_vek,
                verify_hash,
            },
            vek,
        ))
    }

    /// Unlock a keybag with a passphrase. Returns the plaintext VEK on success.
    ///
    /// Success means "this passphrase reproduces the VEK this keybag commits
    /// to". It does NOT mean the keybag is the one the volume was created with:
    /// nothing signs the keybag, so an attacker can substitute a keybag of their
    /// own and this returns Ok for *their* passphrase. Old data then reads as
    /// garbage, but data written afterwards is encrypted under a key they know.
    pub fn unlock(&self, passphrase: &[u8]) -> Result<Vek, CryptoError> {
        if self.version != KEYBAG_VERSION {
            return Err(CryptoError::UnsupportedVersion { version: self.version });
        }
        // The keybag has no checksum of its own, and these three fields are fed
        // to Argon2 *before* verify_hash can say anything. A flipped bit in
        // argon2_mem asks for terabytes; in argon2_time it hangs forever.
        // Ceilings: 4 GiB of KDF memory, 64 passes, 64 lanes.
        if self.argon2_mem > 4 * 1024 * 1024 || self.argon2_time > 64 || self.argon2_par > 64
            || self.argon2_mem == 0 || self.argon2_time == 0 || self.argon2_par == 0 {
            return Err(CryptoError::MalformedKeybag);
        }

        // Derive wrapping key from passphrase
        let wrapping_key = derive_key(
            passphrase, &self.salt,
            self.argon2_time, self.argon2_mem, self.argon2_par,
        )?;

        // Decrypt VEK
        let decrypted = xor_encrypt_vek(&self.encrypted_vek, &wrapping_key);
        let vek = Vek { key: decrypted };

        // Verify hash
        let expected = vek.hash();
        if expected != self.verify_hash {
            return Err(CryptoError::InvalidPassphrase);
        }

        Ok(vek)
    }

    /// Re-key: change passphrase without changing VEK.
    ///
    /// Decrypts VEK with old passphrase, re-encrypts with new passphrase.
    /// Data does not need to be re-encrypted (VEK is unchanged).
    ///
    /// Therefore rekey is NOT revocation. Anyone who learned the old passphrase
    /// and kept a copy of the image still holds the VEK, which still decrypts
    /// everything — including data written after the rekey. Revoking access
    /// means a new VEK and a full re-encrypt, which this filesystem cannot do.
    pub fn rekey(
        &self,
        old_passphrase: &[u8],
        new_passphrase: &[u8],
    ) -> Result<Keybag, CryptoError> {
        // Unlock with old passphrase to get VEK
        let vek = self.unlock(old_passphrase)?;

        // Generate new salt
        let mut new_salt = [0u8; SALT_SIZE];
        OsRng.fill_bytes(&mut new_salt);

        // Derive new wrapping key
        let new_wrapping_key = derive_key(
            new_passphrase, &new_salt,
            DEFAULT_ARGON2_TIME, DEFAULT_ARGON2_MEM, DEFAULT_ARGON2_PAR,
        )?;

        // Re-encrypt VEK
        let encrypted_vek = xor_encrypt_vek(&vek.key, &new_wrapping_key);

        Ok(Keybag {
            version: KEYBAG_VERSION,
            salt: new_salt,
            argon2_time: DEFAULT_ARGON2_TIME,
            argon2_mem: DEFAULT_ARGON2_MEM,
            argon2_par: DEFAULT_ARGON2_PAR,
            encrypted_vek,
            verify_hash: self.verify_hash, // VEK unchanged → hash unchanged
        })
    }

    /// Serialize keybag to bytes (for on-disk storage).
    pub fn to_bytes(&self) -> [u8; KEYBAG_SERIALIZED_SIZE] {
        let mut buf = [0u8; KEYBAG_SERIALIZED_SIZE];
        let mut off = 0;

        buf[off] = self.version;
        off += 1;

        buf[off..off + SALT_SIZE].copy_from_slice(&self.salt);
        off += SALT_SIZE;

        buf[off..off + 4].copy_from_slice(&self.argon2_time.to_le_bytes());
        off += 4;

        buf[off..off + 4].copy_from_slice(&self.argon2_mem.to_le_bytes());
        off += 4;

        buf[off..off + 4].copy_from_slice(&self.argon2_par.to_le_bytes());
        off += 4;

        buf[off..off + VEK_SIZE].copy_from_slice(&self.encrypted_vek);
        off += VEK_SIZE;

        buf[off..off + HASH_SIZE].copy_from_slice(&self.verify_hash);

        buf
    }

    /// Deserialize keybag from bytes.
    pub fn from_bytes(data: &[u8]) -> Result<Self, CryptoError> {
        if data.len() < KEYBAG_SERIALIZED_SIZE {
            return Err(CryptoError::MalformedKeybag);
        }

        let mut off = 0;

        let version = data[off];
        off += 1;

        let mut salt = [0u8; SALT_SIZE];
        salt.copy_from_slice(&data[off..off + SALT_SIZE]);
        off += SALT_SIZE;

        let argon2_time = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
        off += 4;

        let argon2_mem = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
        off += 4;

        let argon2_par = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
        off += 4;

        let mut encrypted_vek = [0u8; VEK_SIZE];
        encrypted_vek.copy_from_slice(&data[off..off + VEK_SIZE]);
        off += VEK_SIZE;

        let mut verify_hash = [0u8; HASH_SIZE];
        verify_hash.copy_from_slice(&data[off..off + HASH_SIZE]);

        Ok(Keybag {
            version,
            salt,
            argon2_time,
            argon2_mem,
            argon2_par,
            encrypted_vek,
            verify_hash,
        })
    }

    /// Serialize keybag into a full block (zero-padded).
    pub fn to_block(&self) -> Block {
        let mut block = [0u8; BLOCK_SIZE];
        let bytes = self.to_bytes();
        // Three checksummed copies, far enough apart that no single torn
        // sector can touch two of them. The keybag is 141 bytes holding the
        // wrapped VEK: without a copy, one bad sector meant every byte of the
        // volume stayed on disk and unreadable forever, with nothing to
        // repair from. Copies cost 3 x 145 bytes of a block that was 96%
        // padding.
        for &off in &KEYBAG_COPY_OFFSETS {
            block[off..off + KEYBAG_SERIALIZED_SIZE].copy_from_slice(&bytes);
            let crc = crate::checksum::crc32c(&bytes);
            block[off + KEYBAG_SERIALIZED_SIZE..off + KEYBAG_SERIALIZED_SIZE + 4]
                .copy_from_slice(&crc.to_le_bytes());
        }
        block
    }

    /// Deserialize a keybag from its block, preferring an intact copy.
    ///
    /// Falls back to a bare parse of the first copy for images written before
    /// the copies existed (their checksum field reads as zero).
    pub fn from_block(block: &Block) -> Result<Self, CryptoError> {
        for &off in &KEYBAG_COPY_OFFSETS {
            let end = off + KEYBAG_SERIALIZED_SIZE;
            let stored = u32::from_le_bytes([
                block[end], block[end + 1], block[end + 2], block[end + 3],
            ]);
            if stored == 0 {
                continue; // no checksum here (legacy layout, or unwritten copy)
            }
            if crate::checksum::crc32c(&block[off..end]) != stored {
                log::warn!("keybag copy at offset {} is damaged; trying the next", off);
                continue;
            }
            return Self::from_bytes(&block[off..end]);
        }
        // Legacy image, or every copy damaged: the bare parse still verifies
        // the version and the passphrase hash, so a wrong answer is caught.
        Self::from_bytes(block)
    }
}

// ── AES-256-XTS Block Encryption ───────────────────────────────────

/// Encrypt a single 4096-byte block in-place using AES-256-XTS.
///
/// The tweak is the block address, providing position-dependent encryption
/// (same plaintext at different addresses produces different ciphertext).
///
/// No tag, no nonce, no generation counter. Two consequences the callers have
/// to live with: the same plaintext written twice to the same address produces
/// byte-identical ciphertext, so an old version of a block can be put back at
/// its address and will decrypt cleanly; and a block moved to a different
/// address decrypts to garbage rather than being rejected. Anything that
/// relocates a block must re-encrypt under the destination address — see the
/// `*_encrypted` helpers in `cow.rs`. Threat model: `docs/SECURITY.md`.
pub fn aes_xts_encrypt_block(vek: &Vek, block_addr: u64, block: &mut Block) {
    let cipher_1 = Aes256::new(GenericArray::from_slice(&vek.key[..32]));
    let cipher_2 = Aes256::new(GenericArray::from_slice(&vek.key[32..]));
    let xts = Xts128::<Aes256>::new(cipher_1, cipher_2);

    // Treat the entire 4096-byte block as one sector.
    // sector_size = BLOCK_SIZE, first_sector_index = block_addr.
    xts.encrypt_area(block, BLOCK_SIZE, block_addr as u128, get_tweak_default);
}

/// Decrypt a single 4096-byte block in-place using AES-256-XTS.
pub fn aes_xts_decrypt_block(vek: &Vek, block_addr: u64, block: &mut Block) {
    let cipher_1 = Aes256::new(GenericArray::from_slice(&vek.key[..32]));
    let cipher_2 = Aes256::new(GenericArray::from_slice(&vek.key[32..]));
    let xts = Xts128::<Aes256>::new(cipher_1, cipher_2);

    xts.decrypt_area(block, BLOCK_SIZE, block_addr as u128, get_tweak_default);
}

// ── Key Derivation ─────────────────────────────────────────────────

/// Derive a 64-byte wrapping key from a passphrase using Argon2id.
///
/// The wrapping key is the same size as the VEK (64 bytes) so it can
/// be XOR'd directly for encryption/decryption.
fn derive_key(
    passphrase: &[u8],
    salt: &[u8; SALT_SIZE],
    time_cost: u32,
    mem_cost: u32,
    parallelism: u32,
) -> Result<[u8; VEK_SIZE], CryptoError> {
    let params = Params::new(mem_cost, time_cost, parallelism, Some(VEK_SIZE))
        .map_err(|e| CryptoError::Kdf(format!("bad argon2 params: {}", e)))?;

    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);

    let mut output = [0u8; VEK_SIZE];
    argon2.hash_password_into(passphrase, salt, &mut output)
        .map_err(|e| CryptoError::Kdf(format!("argon2id failed: {}", e)))?;

    Ok(output)
}

/// XOR-based VEK encryption/decryption.
///
/// Since the wrapping key is derived from Argon2id (strong KDF with random salt),
/// XOR is cryptographically sufficient — each wrapping key is unique and
/// indistinguishable from random. Same operation encrypts and decrypts (XOR is involutory).
///
/// Sufficient for confidentiality of the VEK, not for its integrity: the wrap is
/// bit-for-bit malleable, and the salt and Argon2 parameters sitting next to it
/// are covered by nothing at all. `verify_hash` turns a flipped bit into a clean
/// `InvalidPassphrase` rather than a silently wrong key, which is why this is a
/// denial-of-service and not a corruption bug — but it is the only thing
/// standing between a tampered keybag and the caller. A real wrap would derive
/// a second subkey from the Argon2 output and MAC the whole serialized keybag;
/// that costs 16 bytes and removes the 32-byte `verify_hash`. See
/// `docs/SECURITY.md`, "Authenticated keybag".
fn xor_encrypt_vek(vek_data: &[u8; VEK_SIZE], wrapping_key: &[u8; VEK_SIZE]) -> [u8; VEK_SIZE] {
    let mut result = [0u8; VEK_SIZE];
    for i in 0..VEK_SIZE {
        result[i] = vek_data[i] ^ wrapping_key[i];
    }
    result
}

// ── Per-File Encryption Key Derivation ────────────────────────────

/// Size of the per-file encryption ID (random, stored in xattr).
pub const FEK_ID_SIZE: usize = 16;

/// Xattr name for per-file encryption ID.
pub const FEK_XATTR_NAME: &str = "engram.fek_id";

/// Domain separation tag for FEK derivation (prevents cross-protocol attacks).
const FEK_DOMAIN: &[u8] = b"engram-fek";

/// Generate a random per-file encryption ID.
pub fn generate_encryption_id() -> [u8; FEK_ID_SIZE] {
    let mut id = [0u8; FEK_ID_SIZE];
    OsRng.fill_bytes(&mut id);
    id
}

/// Derive a per-file encryption key (FEK) from the volume VEK + a file's encryption ID.
///
/// Uses SHA-512 for domain-separated key derivation:
///   FEK = SHA-512("engram-fek" || VEK || encryption_id)
///
/// SHA-512 produces exactly 64 bytes = VEK_SIZE, so the output maps directly
/// to an AES-256-XTS key pair. This is fast (no Argon2) and deterministic:
/// same (VEK, encryption_id) always produces the same FEK.
///
/// Clones that share blocks must share the same encryption_id so they derive
/// the same FEK and can read shared ciphertext blocks.
///
/// That sharing rule is enforced by an *unauthenticated plaintext xattr*
/// (`engram.fek_id`). An attacker editing the image picks which files share a
/// FEK, so "only clones share a key" is not a property the format can hold: they
/// can copy one file's encryption_id onto another and then graft the first
/// file's extents into the second, which decrypt correctly because the physical
/// addresses (the XTS tweaks) are unchanged. See `docs/SECURITY.md`, "Splicing".
pub fn derive_fek(vek: &Vek, encryption_id: &[u8; FEK_ID_SIZE]) -> Vek {
    let mut hasher = Sha512::new();
    hasher.update(FEK_DOMAIN);
    hasher.update(&vek.key);
    hasher.update(encryption_id);
    let result = hasher.finalize();

    let mut key = [0u8; VEK_SIZE];
    key.copy_from_slice(&result[..VEK_SIZE]);
    Vek { key }
}

#[cfg(test)]
#[path = "crypto_test.rs"]
mod tests;
