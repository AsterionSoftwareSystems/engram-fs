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

    /// A strict test for "this block holds a v1 keybag", for callers that
    /// destroy what matches (fsck's orphan scrub, #18). `from_block` is
    /// permissive by design, because its fallback parses any block for old
    /// images, so it cannot serve here (Jim, re-check 2 of PR #10). True only
    /// if a checksummed copy verifies and carries this version with sane
    /// Argon2 parameters, or, for a legacy block without checksums, the first
    /// copy carries this version with sane parameters and every byte after it
    /// is zero, the layout the legacy writer produced.
    pub fn looks_like_v1_block(block: &Block) -> bool {
        let sane = |kb: &Keybag| kb.version == KEYBAG_VERSION
            && kb.argon2_time > 0 && kb.argon2_time <= KDF_MAX_TIME
            && kb.argon2_mem > 0 && kb.argon2_mem <= KDF_MAX_MEM_KIB
            && kb.argon2_par > 0 && kb.argon2_par <= KDF_MAX_PAR;
        for &off in &KEYBAG_COPY_OFFSETS {
            let end = off + KEYBAG_SERIALIZED_SIZE;
            let stored = u32::from_le_bytes([block[end], block[end + 1], block[end + 2], block[end + 3]]);
            if stored != 0 && crate::checksum::crc32c(&block[off..end]) == stored {
                if let Ok(kb) = Self::from_bytes(&block[off..end]) {
                    if sane(&kb) {
                        return true;
                    }
                }
            }
        }
        block[KEYBAG_SERIALIZED_SIZE..].iter().all(|&b| b == 0)
            && Self::from_bytes(&block[..KEYBAG_SERIALIZED_SIZE]).map_or(false, |kb| sane(&kb))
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

// ════════════════════════════════════════════════════════════════════
// v2 per-volume key hierarchy
// ════════════════════════════════════════════════════════════════════
//
// Everything above this line is the v1 format: one passphrase, one XOR-wrapped
// VEK, one `verify_hash` that doubles as a credential-free VEK-equality oracle.
// Modes 0/1/2 read it forever and it does not change.
//
// v2 replaces the single-credential wrap with a two-level hierarchy stored in
// redundant, CRC'd, slot-based keybags:
//
//   credential ──KDF──▶ slot key ──AES-KW──▶ KEK ──AES-KW──▶ VEK
//
// - The VEK never changes when a passphrase does; re-keying a slot re-wraps
//   the KEK, not the data. (Still not revocation — see `Keybag::rekey`.)
// - Every wrap is RFC 3394 AES-KW (`crate::keywrap`), so a wrong credential,
//   a tampered blob and a blob lifted from another slot or volume all fail
//   the same way, at 2^-64, indistinguishably.
// - Up to 8 slots per volume: passphrases, a recovery key, keyfiles.
// - The volume keybag (VKB) lives in two in-block copies; the container
//   keybag (CKB) — which holds NO key material, only per-volume locations
//   and receipts — lives in three. Torn writes and single-sector rot take
//   out at most one copy.
//
// The confidentiality-only warning at the top of this file applies with full
// force: the CRCs here detect *torn and rotten* storage, not a forger — a
// forger recomputes them. The one authentication-shaped check in v2 is the
// vek_id receipt verified at unlock, and even that only binds a keybag to
// the VEK it claims to hold; it does not prove the VEK is the volume's own.

// ── v2 constants ─────────────────────────────────────────────────────

/// Domain separation tag for the per-slot Argon2 salt. Fixed width, NUL-padded.
pub const TAG_SLOT_SALT: &[u8; 17] = b"engram/kbslot/v2\0";
/// Domain separation tag for recovery-slot key derivation (no Argon2).
pub const TAG_RECOVERY: &[u8; 21] = b"engram/kbrecovery/v2\0";
/// Domain separation tag for the VEK receipt hash.
pub const TAG_VEK_ID: &[u8; 16] = b"engram/vekid/v2\0";

/// KDF parameter ceilings, checked BEFORE Argon2 runs. The parameters sit in
/// an unauthenticated on-disk slot, so a flipped bit in `argon2_m` would
/// otherwise ask for petabytes of memory and take the machine down with it.
pub const KDF_MAX_MEM_KIB: u32 = 1024 * 1024;
pub const KDF_MAX_TIME: u32 = 16;
pub const KDF_MAX_PAR: u32 = 16;

/// Slot kinds.
pub const SLOT_KIND_PASSPHRASE: u8 = 1;
pub const SLOT_KIND_RECOVERY: u8 = 2;
pub const SLOT_KIND_KEYFILE: u8 = 3;

/// Slot states.
pub const SLOT_STATE_EMPTY: u8 = 0;
pub const SLOT_STATE_ACTIVE: u8 = 1;

/// On-disk size of one key slot.
pub const SLOT_SIZE: usize = 240;
/// Maximum number of slots in a volume keybag.
pub const MAX_SLOTS: usize = 8;

/// VEK receipt: SHA-256(TAG_VEK_ID ‖ volume_uuid ‖ vek.key).
///
/// Binds a keybag header to the exact VEK its slots unwrap to, on this volume.
/// A forged header over a lifted slot unwraps fine and then fails this check,
/// because the forger cannot produce a slot that unwraps to a VEK matching a
/// receipt they chose without knowing the VEK. NOT a MAC — see the file header.
pub fn vek_id(volume_uuid: &[u8; 16], vek: &Vek) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(TAG_VEK_ID);
    hasher.update(volume_uuid);
    hasher.update(&vek.key);
    hasher.finalize().into()
}

/// Overwrite a byte buffer in a way the compiler cannot elide, then fence.
/// Same best-effort scrub as `Vek`'s Drop — shrinks the window, does not close it.
fn zeroize_bytes(buf: &mut [u8]) {
    for byte in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
}

/// A 32-byte secret in the slot hierarchy (slot key or KEK).
///
/// Exists so that intermediate key material gets the same treatment as the
/// VEK: zeroed on drop, redacted in Debug.
pub struct SlotSecret(pub [u8; 32]);

impl std::fmt::Debug for SlotSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SlotSecret([redacted; 32])")
    }
}

impl Drop for SlotSecret {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

// ── KeySlot ──────────────────────────────────────────────────────────

/// One credential slot of a volume keybag — 240 bytes on disk:
///
/// ```text
///   state:        u8        @0    (0 = empty, 1 = active)
///   kind:         u8        @1    (1 = passphrase, 2 = recovery, 3 = keyfile)
///   (reserved)              @2..4
///   argon2_t:     u32 LE    @4
///   argon2_m:     u32 LE    @8    (KiB)
///   argon2_p:     u32 LE    @12
///   slot_uuid:    [u8; 16]  @16
///   slot_random:  [u8; 32]  @32
///   wrapped_kek:  [u8; 40]  @64   (AES-KW of the 32-byte KEK under the slot key)
///   wrapped_vek:  [u8; 72]  @104  (AES-KW of the 64-byte VEK under the KEK)
///   created:      u64 LE    @176  (timestamp ns)
///   label:        [u8; 48]  @184  (UTF-8 fragment, NUL-padded; operator aid only)
///   (reserved, zero)        @232..240
/// ```
#[derive(Clone, Debug)]
pub struct KeySlot {
    pub state: u8,
    pub kind: u8,
    pub argon2_t: u32,
    pub argon2_m: u32,
    pub argon2_p: u32,
    pub slot_uuid: [u8; 16],
    pub slot_random: [u8; 32],
    pub wrapped_kek: [u8; 40],
    pub wrapped_vek: [u8; 72],
    pub created: u64,
    pub label: [u8; 48],
}

impl KeySlot {
    /// An all-zero (empty) slot.
    pub fn empty() -> Self {
        KeySlot {
            state: SLOT_STATE_EMPTY,
            kind: 0,
            argon2_t: 0,
            argon2_m: 0,
            argon2_p: 0,
            slot_uuid: [0; 16],
            slot_random: [0; 32],
            wrapped_kek: [0; 40],
            wrapped_vek: [0; 72],
            created: 0,
            label: [0; 48],
        }
    }

    pub fn to_bytes(&self) -> [u8; SLOT_SIZE] {
        let mut buf = [0u8; SLOT_SIZE];
        buf[0] = self.state;
        buf[1] = self.kind;
        buf[4..8].copy_from_slice(&self.argon2_t.to_le_bytes());
        buf[8..12].copy_from_slice(&self.argon2_m.to_le_bytes());
        buf[12..16].copy_from_slice(&self.argon2_p.to_le_bytes());
        buf[16..32].copy_from_slice(&self.slot_uuid);
        buf[32..64].copy_from_slice(&self.slot_random);
        buf[64..104].copy_from_slice(&self.wrapped_kek);
        buf[104..176].copy_from_slice(&self.wrapped_vek);
        buf[176..184].copy_from_slice(&self.created.to_le_bytes());
        buf[184..232].copy_from_slice(&self.label);
        buf
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self, CryptoError> {
        if data.len() < SLOT_SIZE {
            return Err(CryptoError::MalformedKeybag);
        }
        let mut slot = KeySlot::empty();
        slot.state = data[0];
        slot.kind = data[1];
        slot.argon2_t = u32::from_le_bytes(data[4..8].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
        slot.argon2_m = u32::from_le_bytes(data[8..12].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
        slot.argon2_p = u32::from_le_bytes(data[12..16].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
        slot.slot_uuid.copy_from_slice(&data[16..32]);
        slot.slot_random.copy_from_slice(&data[32..64]);
        slot.wrapped_kek.copy_from_slice(&data[64..104]);
        slot.wrapped_vek.copy_from_slice(&data[104..176]);
        slot.created = u64::from_le_bytes(data[176..184].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
        slot.label.copy_from_slice(&data[184..232]);
        Ok(slot)
    }

    /// Per-slot KDF salt:
    /// SHA-256(TAG_SLOT_SALT ‖ volume_uuid ‖ slot_uuid ‖ slot_random ‖
    ///         [kind] ‖ argon2_t.le ‖ argon2_m.le ‖ argon2_p.le).
    ///
    /// The volume UUID is an input, so the same passphrase on two volumes —
    /// or the same slot bytes copied to another volume's keybag — derives a
    /// different key. Deliberately NOT inputs: volume_id, label, state and
    /// the volume name all change under operations that must not re-key data.
    pub fn salt(&self, volume_uuid: &[u8; 16]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(TAG_SLOT_SALT);
        hasher.update(volume_uuid);
        hasher.update(&self.slot_uuid);
        hasher.update(&self.slot_random);
        hasher.update([self.kind]);
        hasher.update(self.argon2_t.to_le_bytes());
        hasher.update(self.argon2_m.to_le_bytes());
        hasher.update(self.argon2_p.to_le_bytes());
        hasher.finalize().into()
    }

    /// Derive the 32-byte slot key from a credential.
    ///
    /// - RECOVERY: SHA-256(TAG_RECOVERY ‖ salt ‖ credential). No Argon2 — a
    ///   recovery key is already a high-entropy machine-generated string, so
    ///   stretching buys nothing and only slows down a bad day.
    /// - PASSPHRASE: Argon2id(t, m, p) over the raw credential.
    /// - KEYFILE: the credential bytes are SHA-512'd first (keyfiles can be
    ///   megabytes of anything; Argon2 wants a bounded input) and the 64-byte
    ///   digest is fed to Argon2id.
    ///
    /// The KDF ceilings are enforced BEFORE Argon2 runs — the parameters come
    /// from unauthenticated disk bytes (see KDF_MAX_* docs).
    pub fn derive_slot_key(
        &self,
        volume_uuid: &[u8; 16],
        credential: &[u8],
    ) -> Result<SlotSecret, CryptoError> {
        let salt = self.salt(volume_uuid);
        match self.kind {
            SLOT_KIND_RECOVERY => {
                let mut hasher = Sha256::new();
                hasher.update(TAG_RECOVERY);
                hasher.update(&salt);
                hasher.update(credential);
                Ok(SlotSecret(hasher.finalize().into()))
            }
            SLOT_KIND_PASSPHRASE | SLOT_KIND_KEYFILE => {
                if self.argon2_t == 0 || self.argon2_t > KDF_MAX_TIME
                    || self.argon2_m == 0 || self.argon2_m > KDF_MAX_MEM_KIB
                    || self.argon2_p == 0 || self.argon2_p > KDF_MAX_PAR
                {
                    return Err(CryptoError::MalformedKeybag);
                }
                // A keyfile's SHA-512 digest is password-equivalent — it is
                // all Argon2 ever sees — so it gets the same scrub as every
                // other intermediate in this module once the KDF has run.
                let mut digest = [0u8; 64];
                let cred: &[u8] = if self.kind == SLOT_KIND_KEYFILE {
                    let mut hasher = Sha512::new();
                    hasher.update(credential);
                    digest = hasher.finalize().into();
                    &digest
                } else {
                    credential
                };
                let params = Params::new(self.argon2_m, self.argon2_t, self.argon2_p, Some(32))
                    .map_err(|e| CryptoError::Kdf(format!("bad argon2 params: {}", e)));
                let mut out = [0u8; 32];
                let result = params.and_then(|params| {
                    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
                    argon2.hash_password_into(cred, &salt, &mut out)
                        .map_err(|e| CryptoError::Kdf(format!("argon2id failed: {}", e)))
                });
                zeroize_bytes(&mut digest);
                result?;
                Ok(SlotSecret(out))
            }
            _ => Err(CryptoError::MalformedKeybag),
        }
    }

    /// Unlock this slot: derive the slot key, unwrap the KEK, unwrap the VEK.
    ///
    /// Any unwrap failure maps to `InvalidPassphrase` — wrong credential and
    /// tampered blob are indistinguishable by design (`crate::keywrap`).
    ///
    /// Both intermediate `Vec<u8>`s returned by the unwraps are zeroized after
    /// their contents are copied into the returned types (FINDING 6): a plain
    /// `Vec` drop would leave the KEK, and then the VEK, sitting in freed heap
    /// for the next allocation to trip over.
    pub fn unlock(&self, volume_uuid: &[u8; 16], credential: &[u8]) -> Result<Vek, CryptoError> {
        let slot_key = self.derive_slot_key(volume_uuid, credential)?;

        let mut kek_vec = crate::keywrap::unwrap(&slot_key.0, &self.wrapped_kek)
            .ok_or(CryptoError::InvalidPassphrase)?;
        let mut kek = SlotSecret([0u8; 32]);
        kek.0.copy_from_slice(&kek_vec);
        zeroize_bytes(&mut kek_vec);

        let mut vek_vec = crate::keywrap::unwrap(&kek.0, &self.wrapped_vek)
            .ok_or(CryptoError::InvalidPassphrase)?;
        let mut key = [0u8; VEK_SIZE];
        key.copy_from_slice(&vek_vec);
        zeroize_bytes(&mut vek_vec);

        Ok(Vek { key })
    }

    /// Fill this slot with a fresh wrap of `vek` under `credential`,
    /// using the default Argon2 parameters.
    pub fn fill(
        &mut self,
        volume_uuid: &[u8; 16],
        vek: &Vek,
        credential: &[u8],
        kind: u8,
        label: &[u8],
        created: u64,
    ) -> Result<(), CryptoError> {
        self.fill_with_kdf(volume_uuid, vek, credential, kind, label, created,
            (DEFAULT_ARGON2_TIME, DEFAULT_ARGON2_MEM, DEFAULT_ARGON2_PAR))
    }

    /// Fill with explicit Argon2 parameters `(t, m, p)`. Tests pass (1, 8, 1)
    /// so the suite does not spend its life in the KDF.
    ///
    /// Fresh random slot_uuid/slot_random (a re-filled slot is a NEW slot —
    /// salt reuse across wraps of the same KEK would hand out a free
    /// known-plaintext pair) and a fresh random KEK; the VEK is wrapped under
    /// the KEK, the KEK under the slot key. The KEK plaintext lives only in a
    /// `SlotSecret`, so it is scrubbed when this function returns.
    pub fn fill_with_kdf(
        &mut self,
        volume_uuid: &[u8; 16],
        vek: &Vek,
        credential: &[u8],
        kind: u8,
        label: &[u8],
        created: u64,
        kdf: (u32, u32, u32),
    ) -> Result<(), CryptoError> {
        *self = KeySlot::empty();
        // state flips to ACTIVE only after the derive below SUCCEEDS: a slot
        // left ACTIVE with zero wraps on the error path reads as a real
        // credential that opens nothing.
        self.kind = kind;
        self.argon2_t = kdf.0;
        self.argon2_m = kdf.1;
        self.argon2_p = kdf.2;
        OsRng.fill_bytes(&mut self.slot_uuid);
        OsRng.fill_bytes(&mut self.slot_random);
        self.created = created;
        let label_len = label.len().min(48);
        self.label[..label_len].copy_from_slice(&label[..label_len]);

        let slot_key = self.derive_slot_key(volume_uuid, credential)?;
        self.state = SLOT_STATE_ACTIVE;

        let mut kek = SlotSecret([0u8; 32]);
        OsRng.fill_bytes(&mut kek.0);

        let wrapped_vek = crate::keywrap::wrap(&kek.0, &vek.key);
        self.wrapped_vek.copy_from_slice(&wrapped_vek);

        let wrapped_kek = crate::keywrap::wrap(&slot_key.0, &kek.0);
        self.wrapped_kek.copy_from_slice(&wrapped_kek);
        Ok(())
    }
}

// ── VolumeKeybag ─────────────────────────────────────────────────────

/// Magic of the v2 volume keybag: "EVKB" little-endian.
pub const VKB_MAGIC: u32 = 0x424B5645;
/// v2 keybag format version.
pub const VKB_FORMAT_VERSION: u16 = 2;
/// Size of one in-block VKB copy: 64-byte header + 8×240 slots + 4-byte CRC.
pub const VKB_COPY_SIZE: usize = 64 + MAX_SLOTS * SLOT_SIZE + 4; // 1988
/// Where the two copies live inside the keybag block.
pub const VKB_COPY_OFFSETS: [usize; 2] = [0, 2048];
const VKB_SLOTS_OFF: usize = 64;
const VKB_CRC_OFF: usize = VKB_COPY_SIZE - 4; // 1984

/// v2 per-volume keybag: up to 8 credential slots wrapping one VEK.
///
/// One block on disk (with a mirror block tracked in the volume record), two
/// copies inside it. Each copy:
///
/// ```text
///   magic:        u32 LE    @0     (0x424B5645 = "EVKB")
///   format_ver:   u16 LE    @4     (2)
///   slot_count:   u8        @6     (non-empty slots)
///   copy_index:   u8        @7     (0 or 1)
///   generation:   u64 LE    @8
///   volume_uuid:  [u8; 16]  @16
///   vek_id:       [u8; 32]  @32    (receipt — see `vek_id`)
///   slots:        8 × 240   @64
///   crc32c:       u32 LE    @1984  (over [0..1984) of this copy)
/// ```
pub struct VolumeKeybag {
    /// Volume this keybag belongs to. Mixed into every slot salt.
    pub volume_uuid: [u8; 16],
    /// SHA-256 receipt of the VEK this keybag's slots unwrap to.
    pub vek_id: [u8; 32],
    generation: u64,
    slots: [KeySlot; MAX_SLOTS],
}

impl VolumeKeybag {
    /// A fresh, empty keybag for `volume_uuid`. `vek_id` is zero until the
    /// caller wraps a VEK into a slot and records the receipt.
    pub fn new(volume_uuid: [u8; 16]) -> Self {
        VolumeKeybag {
            volume_uuid,
            vek_id: [0; 32],
            generation: 0,
            slots: std::array::from_fn(|_| KeySlot::empty()),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Bump before writing so a newer keybag always wins the
    /// highest-generation merge in `from_block`.
    pub fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }

    pub fn slots(&self) -> &[KeySlot; MAX_SLOTS] {
        &self.slots
    }

    pub fn slots_mut(&mut self) -> &mut [KeySlot; MAX_SLOTS] {
        &mut self.slots
    }

    /// Number of non-empty slots, as written into the header.
    fn slot_count(&self) -> u8 {
        self.slots.iter().filter(|s| s.state != SLOT_STATE_EMPTY).count() as u8
    }

    /// Serialize into one block: both copies, identical except `copy_index`
    /// (which is inside the CRC'd region, so each copy gets its own CRC).
    pub fn to_block(&self) -> Block {
        let mut block = [0u8; BLOCK_SIZE];
        for (index, &off) in VKB_COPY_OFFSETS.iter().enumerate() {
            let copy = &mut block[off..off + VKB_COPY_SIZE];
            copy[0..4].copy_from_slice(&VKB_MAGIC.to_le_bytes());
            copy[4..6].copy_from_slice(&VKB_FORMAT_VERSION.to_le_bytes());
            copy[6] = self.slot_count();
            copy[7] = index as u8;
            copy[8..16].copy_from_slice(&self.generation.to_le_bytes());
            copy[16..32].copy_from_slice(&self.volume_uuid);
            copy[32..64].copy_from_slice(&self.vek_id);
            for (i, slot) in self.slots.iter().enumerate() {
                let s = VKB_SLOTS_OFF + i * SLOT_SIZE;
                copy[s..s + SLOT_SIZE].copy_from_slice(&slot.to_bytes());
            }
            let crc = crate::checksum::crc32c(&copy[..VKB_CRC_OFF]);
            copy[VKB_CRC_OFF..VKB_COPY_SIZE].copy_from_slice(&crc.to_le_bytes());
        }
        block
    }

    /// Parse from a block. HIGHEST GENERATION WINS across every CRC-valid
    /// copy — never first-valid-wins: a torn write leaves the OLD copy intact
    /// at the other offset, and taking the first valid one would resurrect
    /// it. A copy with bad magic, wrong format version or a failed CRC is
    /// skipped, not fatal; only when neither copy parses is the keybag
    /// declared malformed.
    pub fn from_block(block: &Block) -> Result<Self, CryptoError> {
        let mut best: Option<VolumeKeybag> = None;
        for &off in &VKB_COPY_OFFSETS {
            let copy = &block[off..off + VKB_COPY_SIZE];
            if u32::from_le_bytes(copy[0..4].try_into().map_err(|_| CryptoError::MalformedKeybag)?)
                != VKB_MAGIC
            {
                continue;
            }
            if u16::from_le_bytes([copy[4], copy[5]]) != VKB_FORMAT_VERSION {
                continue;
            }
            let stored_crc = u32::from_le_bytes([
                copy[VKB_CRC_OFF], copy[VKB_CRC_OFF + 1],
                copy[VKB_CRC_OFF + 2], copy[VKB_CRC_OFF + 3],
            ]);
            if crate::checksum::crc32c(&copy[..VKB_CRC_OFF]) != stored_crc {
                log::warn!("volume keybag copy at offset {} failed CRC; trying the next", off);
                continue;
            }
            let generation = u64::from_le_bytes(
                copy[8..16].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
            let mut volume_uuid = [0u8; 16];
            volume_uuid.copy_from_slice(&copy[16..32]);
            let mut vek_id = [0u8; 32];
            vek_id.copy_from_slice(&copy[32..64]);
            let mut slots: Vec<KeySlot> = Vec::with_capacity(MAX_SLOTS);
            for i in 0..MAX_SLOTS {
                let s = VKB_SLOTS_OFF + i * SLOT_SIZE;
                slots.push(KeySlot::from_bytes(&copy[s..s + SLOT_SIZE])?);
            }
            let candidate = VolumeKeybag {
                volume_uuid,
                vek_id,
                generation,
                slots: slots.try_into().map_err(|_| CryptoError::MalformedKeybag)?,
            };
            let replace = match &best {
                None => true,
                Some(b) => candidate.generation > b.generation,
            };
            if replace {
                best = Some(candidate);
            }
        }
        best.ok_or(CryptoError::MalformedKeybag)
    }

    /// Try each active slot with `credential`. The first slot that unwraps is
    /// checked against the header receipt: `vek_id(volume_uuid, vek)` must
    /// equal the stored `vek_id`, otherwise the header was forged over a
    /// lifted slot and the answer is `MalformedKeybag`, not a key. If no
    /// active slot opens, `InvalidPassphrase`.
    ///
    /// Returns the winning slot index and the VEK.
    pub fn unlock(&self, credential: &[u8]) -> Result<(usize, Vek), CryptoError> {
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.state != SLOT_STATE_ACTIVE {
                continue;
            }
            if let Ok(vek) = slot.unlock(&self.volume_uuid, credential) {
                if vek_id(&self.volume_uuid, &vek) != self.vek_id {
                    return Err(CryptoError::MalformedKeybag);
                }
                return Ok((i, vek));
            }
        }
        Err(CryptoError::InvalidPassphrase)
    }
}

// ── ContainerKeybag ──────────────────────────────────────────────────

/// Magic of the v2 container keybag: "ECKB" little-endian.
pub const CKB_MAGIC: u32 = 0x424B4345;
/// v2 container keybag format version.
pub const CKB_FORMAT_VERSION: u16 = 2;
/// Number of volume entries per CKB block.
pub const CKB_MAX_ENTRIES: usize = 16;
/// Size of one entry.
pub const CKB_ENTRY_SIZE: usize = 80;
/// Size of one in-block CKB copy: 64-byte header + 16×80 entries.
pub const CKB_COPY_SIZE: usize = 64 + CKB_MAX_ENTRIES * CKB_ENTRY_SIZE; // 1344
/// Where the three copies live inside the CKB block.
pub const CKB_COPY_OFFSETS: [usize; 3] = [0, 1344, 2688];
const CKB_ENTRIES_OFF: usize = 64;
const CKB_CRC_OFF: usize = 60;

/// One container-keybag entry — 80 bytes:
///
/// ```text
///   volume_uuid:     [u8; 16]  @0
///   vkb_block:       u64 LE    @16
///   vkb_mirror:      u64 LE    @24
///   vkb_generation:  u64 LE    @32  (rollback watermark, compared >=)
///   vek_id:          [u8; 32]  @40  (expected receipt of the volume's VEK)
///   flags:           u16 LE    @72
///   (reserved, zero)           @74..80
/// ```
///
/// Holds NO key material — only where a volume's keybag lives and what its
/// VEK must hash to.
#[derive(Clone, Debug)]
pub struct CkbEntry {
    pub volume_uuid: [u8; 16],
    pub vkb_block: u64,
    pub vkb_mirror: u64,
    pub vkb_generation: u64,
    pub vek_id: [u8; 32],
    pub flags: u16,
}

impl CkbEntry {
    pub fn empty() -> Self {
        CkbEntry {
            volume_uuid: [0; 16],
            vkb_block: 0,
            vkb_mirror: 0,
            vkb_generation: 0,
            vek_id: [0; 32],
            flags: 0,
        }
    }

    /// An entry slot is free iff its uuid is all zero.
    pub fn is_empty(&self) -> bool {
        self.volume_uuid == [0; 16]
    }

    pub fn to_bytes(&self) -> [u8; CKB_ENTRY_SIZE] {
        let mut buf = [0u8; CKB_ENTRY_SIZE];
        buf[0..16].copy_from_slice(&self.volume_uuid);
        buf[16..24].copy_from_slice(&self.vkb_block.to_le_bytes());
        buf[24..32].copy_from_slice(&self.vkb_mirror.to_le_bytes());
        buf[32..40].copy_from_slice(&self.vkb_generation.to_le_bytes());
        buf[40..72].copy_from_slice(&self.vek_id);
        buf[72..74].copy_from_slice(&self.flags.to_le_bytes());
        buf
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self, CryptoError> {
        if data.len() < CKB_ENTRY_SIZE {
            return Err(CryptoError::MalformedKeybag);
        }
        let mut entry = CkbEntry::empty();
        entry.volume_uuid.copy_from_slice(&data[0..16]);
        entry.vkb_block = u64::from_le_bytes(data[16..24].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
        entry.vkb_mirror = u64::from_le_bytes(data[24..32].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
        entry.vkb_generation = u64::from_le_bytes(data[32..40].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
        entry.vek_id.copy_from_slice(&data[40..72]);
        entry.flags = u16::from_le_bytes([data[72], data[73]]);
        Ok(entry)
    }
}

/// v2 container keybag: the directory of per-volume keybags.
///
/// Three copies in one block (offsets 0, 1344, 2688). Each copy:
///
/// ```text
///   magic:        u32 LE    @0   (0x424B4345 = "ECKB")
///   format_ver:   u16 LE    @4   (2)
///   entry_count:  u16 LE    @6   (non-empty entries)
///   generation:   u64 LE    @8
///   next_ckb:     u64 LE    @16  (next CKB block when >16 volumes, 0 = none)
///   copy_index:   u8        @24
///   (reserved, zero)        @25..60
///   crc32c:       u32 LE    @60  (over [0..60) continued over the entries)
///   entries:      16 × 80   @64
/// ```
///
/// The CRC skips itself: `crc32c([0..60))` continued with
/// `crc32c_continue` over the entry array.
pub struct ContainerKeybag {
    generation: u64,
    /// Block address of the next CKB in the chain (>16 volumes). 0 = none.
    pub next_ckb: u64,
    entries: [CkbEntry; CKB_MAX_ENTRIES],
}

impl ContainerKeybag {
    pub fn new() -> Self {
        ContainerKeybag {
            generation: 0,
            next_ckb: 0,
            entries: std::array::from_fn(|_| CkbEntry::empty()),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }

    pub fn entries(&self) -> &[CkbEntry; CKB_MAX_ENTRIES] {
        &self.entries
    }

    fn entry_count(&self) -> u16 {
        self.entries.iter().filter(|e| !e.is_empty()).count() as u16
    }

    /// Look up a volume's entry by uuid.
    pub fn find(&self, volume_uuid: &[u8; 16]) -> Option<(usize, &CkbEntry)> {
        self.entries.iter().enumerate()
            .find(|(_, e)| !e.is_empty() && &e.volume_uuid == volume_uuid)
            .map(|(i, e)| (i, e))
    }

    /// Replace the entry with the same uuid, or insert into the first empty
    /// slot. Returns the slot index, or None when the CKB is full (the caller
    /// must then allocate/extend via `next_ckb`).
    pub fn upsert(&mut self, entry: CkbEntry) -> Option<usize> {
        if let Some((i, _)) = self.find(&entry.volume_uuid) {
            self.entries[i] = entry;
            return Some(i);
        }
        if let Some(i) = self.entries.iter().position(|e| e.is_empty()) {
            self.entries[i] = entry;
            return Some(i);
        }
        None
    }

    /// Remove the entry for `volume_uuid`. Returns whether one was there.
    ///
    /// The slot goes back to `empty()`, which `upsert` treats as free — a
    /// deleted volume's seat is reusable, the table does not ratchet shut.
    pub fn remove(&mut self, volume_uuid: &[u8; 16]) -> bool {
        match self.find(volume_uuid) {
            Some((i, _)) => {
                self.entries[i] = CkbEntry::empty();
                true
            }
            None => false,
        }
    }

    /// CRC of one serialized copy, skipping the crc field at 60..64.
    fn copy_crc(copy: &[u8]) -> u32 {
        let head = crate::checksum::crc32c(&copy[..CKB_CRC_OFF]);
        crate::checksum::crc32c_continue(head, &copy[CKB_ENTRIES_OFF..CKB_COPY_SIZE])
    }

    /// Serialize into one block: three copies, identical except `copy_index`
    /// (inside the CRC'd region, so each copy gets its own CRC).
    pub fn to_block(&self) -> Block {
        let mut block = [0u8; BLOCK_SIZE];
        for (index, &off) in CKB_COPY_OFFSETS.iter().enumerate() {
            let copy = &mut block[off..off + CKB_COPY_SIZE];
            copy[0..4].copy_from_slice(&CKB_MAGIC.to_le_bytes());
            copy[4..6].copy_from_slice(&CKB_FORMAT_VERSION.to_le_bytes());
            copy[6..8].copy_from_slice(&self.entry_count().to_le_bytes());
            copy[8..16].copy_from_slice(&self.generation.to_le_bytes());
            copy[16..24].copy_from_slice(&self.next_ckb.to_le_bytes());
            copy[24] = index as u8;
            for (i, entry) in self.entries.iter().enumerate() {
                let s = CKB_ENTRIES_OFF + i * CKB_ENTRY_SIZE;
                copy[s..s + CKB_ENTRY_SIZE].copy_from_slice(&entry.to_bytes());
            }
            let crc = Self::copy_crc(copy);
            copy[CKB_CRC_OFF..CKB_CRC_OFF + 4].copy_from_slice(&crc.to_le_bytes());
        }
        block
    }

    /// Parse from a block. Highest generation wins across CRC-valid copies,
    /// for the same reason as `VolumeKeybag::from_block`: a torn write leaves
    /// the older copy intact and first-valid-wins would resurrect it. A copy
    /// with bad magic, wrong version or a failed CRC is skipped, not fatal.
    pub fn from_block(block: &Block) -> Result<Self, CryptoError> {
        let mut best: Option<ContainerKeybag> = None;
        for &off in &CKB_COPY_OFFSETS {
            let copy = &block[off..off + CKB_COPY_SIZE];
            if u32::from_le_bytes(copy[0..4].try_into().map_err(|_| CryptoError::MalformedKeybag)?)
                != CKB_MAGIC
            {
                continue;
            }
            if u16::from_le_bytes([copy[4], copy[5]]) != CKB_FORMAT_VERSION {
                continue;
            }
            let stored_crc = u32::from_le_bytes([
                copy[CKB_CRC_OFF], copy[CKB_CRC_OFF + 1],
                copy[CKB_CRC_OFF + 2], copy[CKB_CRC_OFF + 3],
            ]);
            if Self::copy_crc(copy) != stored_crc {
                log::warn!("container keybag copy at offset {} failed CRC; trying the next", off);
                continue;
            }
            let generation = u64::from_le_bytes(
                copy[8..16].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
            let next_ckb = u64::from_le_bytes(
                copy[16..24].try_into().map_err(|_| CryptoError::MalformedKeybag)?);
            let mut entries: Vec<CkbEntry> = Vec::with_capacity(CKB_MAX_ENTRIES);
            for i in 0..CKB_MAX_ENTRIES {
                let s = CKB_ENTRIES_OFF + i * CKB_ENTRY_SIZE;
                entries.push(CkbEntry::from_bytes(&copy[s..s + CKB_ENTRY_SIZE])?);
            }
            let candidate = ContainerKeybag {
                generation,
                next_ckb,
                entries: entries.try_into().map_err(|_| CryptoError::MalformedKeybag)?,
            };
            let replace = match &best {
                None => true,
                Some(b) => candidate.generation > b.generation,
            };
            if replace {
                best = Some(candidate);
            }
        }
        best.ok_or(CryptoError::MalformedKeybag)
    }
}

// ── v2 tests ─────────────────────────────────────────────────────────

#[cfg(test)]
mod v2_tests {
    use super::*;

    /// Test KDF parameters: fast enough that the suite does not live in Argon2.
    const TEST_KDF: (u32, u32, u32) = (1, 8, 1);

    fn test_uuid(byte: u8) -> [u8; 16] {
        [byte; 16]
    }

    fn filled_slot(volume_uuid: &[u8; 16], vek: &Vek, pass: &[u8]) -> KeySlot {
        let mut slot = KeySlot::empty();
        slot.fill_with_kdf(volume_uuid, vek, pass, SLOT_KIND_PASSPHRASE, b"test", 42, TEST_KDF)
            .unwrap();
        slot
    }

    fn keybag_with_slot(volume_uuid: [u8; 16], vek: &Vek, pass: &[u8]) -> VolumeKeybag {
        let mut kb = VolumeKeybag::new(volume_uuid);
        kb.vek_id = vek_id(&volume_uuid, vek);
        kb.slots_mut()[0] = filled_slot(&volume_uuid, vek, pass);
        kb.set_generation(1);
        kb
    }

    #[test]
    fn slot_round_trip_and_wrong_pass_rejected() {
        let uuid = test_uuid(1);
        let vek = Vek::generate();
        let slot = filled_slot(&uuid, &vek, b"correct horse");

        let unlocked = slot.unlock(&uuid, b"correct horse").unwrap();
        assert_eq!(unlocked.key, vek.key);

        assert!(matches!(
            slot.unlock(&uuid, b"wrong horse"),
            Err(CryptoError::InvalidPassphrase)
        ));
    }

    #[test]
    fn same_passphrase_on_a_different_volume_fails() {
        // The volume UUID is a salt input: the identical passphrase, slot_uuid
        // and slot_random derive a different slot key under another volume.
        let uuid_a = test_uuid(1);
        let uuid_b = test_uuid(2);
        let vek = Vek::generate();
        let slot = filled_slot(&uuid_a, &vek, b"hunter2");

        assert!(slot.unlock(&uuid_b, b"hunter2").is_err(),
            "slot filled under volume A must not open under volume B");
    }

    #[test]
    fn kdf_ceilings_reject_absurd_params_before_any_allocation() {
        let uuid = test_uuid(1);
        let vek = Vek::generate();
        let mut slot = filled_slot(&uuid, &vek, b"pass");

        // One TiB of Argon2 memory would OOM the host; it must be rejected
        // before the KDF runs.
        slot.argon2_m = KDF_MAX_MEM_KIB + 1;
        assert!(matches!(
            slot.derive_slot_key(&uuid, b"pass"),
            Err(CryptoError::MalformedKeybag)
        ));

        slot.argon2_m = 0;
        assert!(matches!(
            slot.derive_slot_key(&uuid, b"pass"),
            Err(CryptoError::MalformedKeybag)
        ));

        slot.argon2_m = 8;
        slot.argon2_t = 0;
        assert!(matches!(
            slot.derive_slot_key(&uuid, b"pass"),
            Err(CryptoError::MalformedKeybag)
        ));

        slot.argon2_t = KDF_MAX_TIME + 1;
        assert!(matches!(
            slot.derive_slot_key(&uuid, b"pass"),
            Err(CryptoError::MalformedKeybag)
        ));

        slot.argon2_t = 1;
        slot.argon2_p = 0;
        assert!(matches!(
            slot.derive_slot_key(&uuid, b"pass"),
            Err(CryptoError::MalformedKeybag)
        ));
    }

    #[test]
    fn vkb_survives_a_torn_copy() {
        let uuid = test_uuid(7);
        let vek = Vek::generate();
        let kb = keybag_with_slot(uuid, &vek, b"pass");
        let mut block = kb.to_block();

        // Shred bytes inside copy 0 (past its CRC, so the CRC fails).
        for i in 100..200 {
            block[i] ^= 0xFF;
        }

        let parsed = VolumeKeybag::from_block(&block).unwrap();
        assert_eq!(parsed.volume_uuid, uuid);
        let (_idx, unlocked) = parsed.unlock(b"pass").unwrap();
        assert_eq!(unlocked.key, vek.key);
    }

    #[test]
    fn vkb_newest_generation_wins_regardless_of_position() {
        let uuid = test_uuid(3);
        let vek = Vek::generate();

        let mut kb5 = keybag_with_slot(uuid, &vek, b"pass");
        kb5.set_generation(5);
        let block5 = kb5.to_block();

        let mut kb7 = keybag_with_slot(uuid, &vek, b"pass");
        kb7.set_generation(7);
        let block7 = kb7.to_block();

        // Copy 0 from the gen-5 block, copy 1 from the gen-7 block.
        // (Each copy carries its own copy_index and matching CRC.)
        let mut mixed = [0u8; BLOCK_SIZE];
        mixed[..VKB_COPY_SIZE].copy_from_slice(&block5[..VKB_COPY_SIZE]);
        mixed[VKB_COPY_OFFSETS[1]..VKB_COPY_OFFSETS[1] + VKB_COPY_SIZE]
            .copy_from_slice(&block7[VKB_COPY_OFFSETS[1]..VKB_COPY_OFFSETS[1] + VKB_COPY_SIZE]);
        assert_eq!(VolumeKeybag::from_block(&mixed).unwrap().generation(), 7);

        // And the reverse arrangement: newest still wins — never first-valid.
        let mut mixed_rev = [0u8; BLOCK_SIZE];
        mixed_rev[..VKB_COPY_SIZE].copy_from_slice(&block7[..VKB_COPY_SIZE]);
        mixed_rev[VKB_COPY_OFFSETS[1]..VKB_COPY_OFFSETS[1] + VKB_COPY_SIZE]
            .copy_from_slice(&block5[VKB_COPY_OFFSETS[1]..VKB_COPY_OFFSETS[1] + VKB_COPY_SIZE]);
        assert_eq!(VolumeKeybag::from_block(&mixed_rev).unwrap().generation(), 7);
    }

    #[test]
    fn forged_header_fails_the_receipt() {
        let uuid = test_uuid(9);
        let vek = Vek::generate();
        let mut kb = keybag_with_slot(uuid, &vek, b"pass");

        // A forger who cannot produce a slot that unwraps to a VEK matching
        // a receipt of their choosing tampers the header instead: point
        // vek_id at some other VEK. The slot still unwraps — the receipt
        // must catch it.
        let other_vek = Vek::generate();
        kb.vek_id = vek_id(&uuid, &other_vek);

        assert!(matches!(
            kb.unlock(b"pass"),
            Err(CryptoError::MalformedKeybag)
        ));
    }

    #[test]
    fn ckb_survives_two_torn_copies() {
        let mut ckb = ContainerKeybag::new();
        ckb.set_generation(11);
        let mut entry = CkbEntry::empty();
        entry.volume_uuid = test_uuid(5);
        entry.vkb_block = 1000;
        entry.vkb_mirror = 2000;
        entry.vkb_generation = 4;
        entry.vek_id = [0xAB; 32];
        assert_eq!(ckb.upsert(entry.clone()), Some(0));

        let mut block = ckb.to_block();

        // Corrupt copies 0 and 1 entirely (including their CRCs).
        for i in 0..CKB_COPY_OFFSETS[2] {
            block[i] ^= 0xA5;
        }

        let parsed = ContainerKeybag::from_block(&block).unwrap();
        assert_eq!(parsed.generation(), 11);
        let (idx, found) = parsed.find(&test_uuid(5)).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(found.vkb_block, 1000);
        assert_eq!(found.vkb_mirror, 2000);
        assert_eq!(found.vkb_generation, 4);
        assert_eq!(found.vek_id, [0xAB; 32]);
        assert!(parsed.find(&test_uuid(6)).is_none());

        // Round-trip the whole block too: three good copies parse fine.
        let clean = ContainerKeybag::from_block(&ckb.to_block()).unwrap();
        assert_eq!(clean.generation(), 11);
    }

    #[test]
    fn ckb_upsert_replaces_by_uuid() {
        let mut ckb = ContainerKeybag::new();
        let mut a = CkbEntry::empty();
        a.volume_uuid = test_uuid(1);
        a.vkb_block = 10;
        assert_eq!(ckb.upsert(a), Some(0));

        let mut b = CkbEntry::empty();
        b.volume_uuid = test_uuid(2);
        assert_eq!(ckb.upsert(b), Some(1));

        let mut a2 = CkbEntry::empty();
        a2.volume_uuid = test_uuid(1);
        a2.vkb_block = 99;
        assert_eq!(ckb.upsert(a2), Some(0), "same uuid must replace in place");
        assert_eq!(ckb.find(&test_uuid(1)).unwrap().1.vkb_block, 99);
        assert!(ckb.find(&test_uuid(2)).is_some());
    }

    #[test]
    fn v1_parser_rejects_a_vkb_block() {
        // The v1 Keybag reads its first byte as a version. A VKB block starts
        // with the "EVKB" magic whose low byte is 0x45 ('E' = 69). The v1
        // from_block has a legacy bare-parse fallback that does not gate on
        // version (v1 is frozen, so that stays), but the version check in
        // v1 `unlock` refuses the bag loudly: nothing v1-side can ever
        // consume a v2 keybag.
        let uuid = test_uuid(4);
        let vek = Vek::generate();
        let kb = keybag_with_slot(uuid, &vek, b"pass");
        let block = kb.to_block();

        let parsed = Keybag::from_block(&block)
            .expect("v1 legacy fallback parses the bytes (version unchecked)");
        assert_eq!(parsed.version, 69, "first byte of a VKB block is 'E' = 0x45");
        match parsed.unlock(b"irrelevant") {
            Err(CryptoError::UnsupportedVersion { version: 69 }) => {}
            Err(e) => panic!("expected UnsupportedVersion {{ version: 69 }}, got Err({})", e),
            Ok(_) => panic!("v1 unlock accepted a v2 volume keybag"),
        }
        assert_eq!(
            format!("{}", CryptoError::UnsupportedVersion { version: 69 }),
            "unsupported keybag version: 69"
        );
    }

    #[test]
    fn keyslot_serialization_round_trip() {
        let uuid = test_uuid(8);
        let vek = Vek::generate();
        let slot = filled_slot(&uuid, &vek, b"pass");
        let bytes = slot.to_bytes();
        assert_eq!(bytes.len(), SLOT_SIZE);
        let parsed = KeySlot::from_bytes(&bytes).unwrap();
        assert_eq!(parsed.state, SLOT_STATE_ACTIVE);
        assert_eq!(parsed.kind, SLOT_KIND_PASSPHRASE);
        assert_eq!(parsed.slot_uuid, slot.slot_uuid);
        assert_eq!(parsed.wrapped_vek, slot.wrapped_vek);
        assert_eq!(&parsed.label[..4], b"test");
        // Truncated input is an error, not a panic.
        assert!(KeySlot::from_bytes(&bytes[..SLOT_SIZE - 1]).is_err());
    }

    #[test]
    fn recovery_and_keyfile_kinds_round_trip() {
        let uuid = test_uuid(6);
        let vek = Vek::generate();

        // Recovery: no Argon2, any kdf params stored are irrelevant to derive.
        let mut rec = KeySlot::empty();
        rec.fill_with_kdf(&uuid, &vek, b"0123456789abcdef", SLOT_KIND_RECOVERY,
            b"recovery", 1, TEST_KDF).unwrap();
        assert_eq!(rec.unlock(&uuid, b"0123456789abcdef").unwrap().key, vek.key);
        assert!(rec.unlock(&uuid, b"0123456789abcdeF").is_err());

        // Keyfile: credential bytes are SHA-512'd before Argon2.
        let keyfile_bytes: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let mut kf = KeySlot::empty();
        kf.fill_with_kdf(&uuid, &vek, &keyfile_bytes, SLOT_KIND_KEYFILE,
            b"keyfile", 2, TEST_KDF).unwrap();
        assert_eq!(kf.unlock(&uuid, &keyfile_bytes).unwrap().key, vek.key);
        let mut tampered = keyfile_bytes.clone();
        tampered[0] ^= 1;
        assert!(kf.unlock(&uuid, &tampered).is_err());
    }
}
