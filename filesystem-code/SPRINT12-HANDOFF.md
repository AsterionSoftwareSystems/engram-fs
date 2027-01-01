# ENGRAM-fs Sprint 12 — Handoff Document
## Per-Volume Encryption
### Generated: 2026-02-10

---

## Pre-Sprint State (post Sprint 11)

| Metric              | Value                          |
|---------------------|--------------------------------|
| Version             | v0.11.0                        |
| Tests               | 424 passing (414 unit + 10 smoke) |
| Warnings            | 0                              |
| SUPERBLOCK_VERSION  | 7                              |
| Inode header        | 80 bytes (v3)                  |

---

## Sprint 12 Scope

From ROADMAP Phase D1 — Per-Volume Encryption. Add transparent AES-256-XTS encryption at the block I/O layer with Argon2id key derivation and passphrase-protected keybag.

**Nine blocks completed (B1 → B2 → B3 → B5 → B6 → B7 → B8 → B9):**

---

## B1 — crypto.rs module (NEW)

### Problem
No encryption support in the codebase. Need AES-256-XTS block encryption, Argon2id key derivation, and a keybag format for passphrase-protected volume encryption keys.

### Solution
- New module `src/crypto.rs` (~376 LOC) with companion `src/crypto_test.rs` (~193 LOC)
- **Vek** (Volume Encryption Key): 64-byte AES-XTS key pair (two 32-byte keys)
- **Keybag struct**: 141 bytes on disk — version, salt, Argon2 params, encrypted VEK, verify hash
- `Keybag::create(passphrase)` → generate random VEK, derive wrapping key via Argon2id, XOR-encrypt VEK, SHA-256 verify hash
- `Keybag::unlock(passphrase)` → derive key, decrypt VEK, verify hash → `Result<Vek, CryptoError>`
- `Keybag::rekey(old_pass, new_pass)` → same VEK, new wrapping key (instant, no data re-encryption)
- `aes_xts_encrypt_block(vek, addr, block)` / `aes_xts_decrypt_block(vek, addr, block)` — tweak = block address
- `to_block()` / `from_block()` / `to_bytes()` / `from_bytes()` serialization
- 15 unit tests: roundtrip encrypt/decrypt, keybag create/unlock, wrong passphrase, rekey, edge cases

### Files added
- `src/crypto.rs` — AES-256-XTS + Argon2id + Keybag
- `src/crypto_test.rs` — 15 crypto unit tests

### Dependencies added (Cargo.toml)
- `aes = "0.8"` — AES block cipher
- `xts-mode = "0.5"` — XTS mode wrapper
- `argon2 = "0.5"` — Argon2id key derivation
- `sha2 = "0.10"` — SHA-256 for verify hash
- `rand = "0.8"` — VEK + salt generation

---

## B2 — BlockDevice encryption integration

### Problem
BlockDevice had no encryption awareness. Need transparent encrypt/decrypt at the I/O boundary.

### Solution
- Added `encryption_key: RwLock<Option<Vek>>` and `encrypt_start: RwLock<u64>` fields to BlockDevice
- `set_encryption_key(vek, start_block)` — installs VEK with dynamic encryption boundary
- `take_encryption_key()` → `Option<(Vek, u64)>` — temporarily removes key (for container metadata writes)
- `restore_encryption_key(vek, start_block)` — re-installs after container metadata flush
- `is_encrypted()` — check if VEK is installed
- `read_block()`: after disk read, if `addr >= encrypt_start` and key present → AES-XTS decrypt
- `flush_dirty_locked()`: before disk write, if `addr >= encrypt_start` and key present → AES-XTS encrypt
- Cache always stores plaintext — encryption is purely at the disk boundary
- Dynamic `encrypt_start` (not fixed constant) — set to `keybag_block + 1` per image

### Key design decision: Dynamic encryption boundary
Originally `ENCRYPT_START_BLOCK = 64` was a fixed constant. This failed because container metadata (bitmap, CIB, refcount area) lives at blocks 64+ and must be plaintext. Solution: `encrypt_start` is stored alongside the VEK and set dynamically per image to `keybag_block + 1`.

### Key design decision: sync-before-take-VEK pattern
Dirty blocks are flushed with the CURRENT encryption state in `dev.sync()`. Before taking the VEK for container metadata writes, `dev.sync()` must be called first to flush encrypted volume data as ciphertext. Then VEK is taken, container metadata written as plaintext, and VEK restored.

### Files changed
- `src/block.rs` — encryption_key/encrypt_start fields, set/take/restore methods, encrypt/decrypt in I/O
- `src/block_test.rs` — 6 encryption tests + TEST_ENCRYPT_START constant

---

## B3 — VolumeRecord encryption fields

### Problem
VolumeRecord had no encryption metadata. Need to track whether a volume is encrypted and where its keybag lives.

### Solution
- Added `encrypted: bool` and `keybag_block: BlockAddress` fields to VolumeRecord
- Updated `to_bytes()` / `from_bytes()` — appended 9 bytes (1 bool + 8 addr)
- Backward compatible: old records default to `encrypted=false, keybag_block=0`

### Files changed
- `src/volume.rs` — VolumeRecord struct + serialization

---

## B5 — mkfs --encrypt

### Problem
Need CLI command to create encrypted filesystem images.

### Solution
- `mkfs_encrypted(image_path, block_count, passphrase)` in fuse_fs.rs
- Flow: create device → reserve metadata → create keybag → allocate keybag block → write keybag (plaintext, before VEK installed) → install VEK → format volume (encrypted) → sync encrypted data → take VEK → write catalog + checkpoint (plaintext) → restore VEK
- CLI: `engram-fs mkfs --encrypt <image> <block_count>` — passphrase via `--passphrase` flag or stdin prompt

### Files changed
- `src/fuse_fs.rs` — `mkfs_encrypted()` function
- `src/main.rs` — CLI parsing for `--encrypt` flag

---

## B6 — Mount encrypted volume

### Problem
Mounting encrypted images requires passphrase to unlock keybag and install VEK.

### Solution
- `unlock_volume(dev, record, passphrase)` in fuse_fs.rs — reads keybag block, unlocks with passphrase, installs VEK
- Mount flow: open image → load allocator → load volume → check if encrypted → unlock → all subsequent reads transparent
- Key ordering: allocator loaded BEFORE VEK install (allocator reads container metadata that must be plaintext)
- Wrong passphrase → `CryptoError::InvalidPassphrase` → clean error, no mount
- CLI: `--passphrase <pass>` or `--passphrase-file <path>` (flexible flag ordering)

### Files changed
- `src/fuse_fs.rs` — `unlock_volume()`, `load_volume()` updated
- `src/main.rs` — mount/mount-ro passphrase parsing

---

## B7 — fsck + scrub encrypted support

### Problem
fsck and scrub need passphrase to verify encrypted volumes. Also, fsck didn't know about keybag blocks (reported them as orphans).

### Solution
- `run_fsck` and `run_scrub` accept optional passphrase parameter
- `open_image_with_passphrase()` — opens image, loads allocator, optionally unlocks encrypted volume
- fsck keybag reachability: when walking volumes, if `encrypted && keybag_block != 0`, mark keybag block as reachable + increment computed_refs
- This fixes the "allocated in bitmap but unreachable (orphan)" false positive for keybag blocks

### Files changed
- `src/fsck.rs` — keybag block reachability in volume walk
- `src/main.rs` — fsck/scrub passphrase CLI flags + `open_image_with_passphrase()`

---

## B8 — rekey CLI

### Problem
Need ability to change passphrase without re-encrypting all data.

### Solution
- `engram-fs rekey <image> --old-passphrase <old> --new-passphrase <new>`
- Reads keybag block → `Keybag::rekey(old, new)` → writes new keybag → checkpoint commit
- VEK unchanged — only the wrapping key changes. Instant operation, no data re-encryption.
- Validates volume is encrypted before proceeding

### Files changed
- `src/main.rs` — `run_rekey()` function + CLI handler

---

## B9 — smoke_k_encryption integration test

### Problem
Need end-to-end integration test covering full encrypted filesystem lifecycle.

### Solution
10-step test in `tests/smoke.rs`:
1. `mkfs_encrypted` with passphrase "hunter2"
2. fsck right after mkfs → CLEAN (validates keybag reachability fix)
3. Open, unlock, create files (hello.txt + subdir/world.txt), checkpoint with sync-before-take-VEK pattern
4. Reopen with correct passphrase → verify files via directory listing
5. Open without passphrase → confirm volume reports `encrypted=true`
6. Wrong passphrase → `Keybag::unlock` fails with `InvalidPassphrase`
7. fsck with passphrase → CLEAN
8. Rekey: old passphrase "hunter2" → new passphrase "correcthorsebatterystaple"
9. Old passphrase fails after rekey
10. New passphrase works, data intact → final fsck CLEAN

### Files changed
- `tests/smoke.rs` — `smoke_k_encryption` test function

---

## Post-Sprint State (v0.12.0)

| Metric              | Value                            |
|---------------------|----------------------------------|
| Version             | v0.12.0                          |
| Tests               | 447 passing (436 unit + 11 smoke) |
| Warnings            | 0                                |
| SUPERBLOCK_VERSION  | 7 (no bump — no on-disk format change to superblock) |
| Inode header        | 80 bytes (v3, unchanged)         |

---

## New Test Breakdown

| Category              | Tests Added |
|-----------------------|-------------|
| crypto unit tests     | 15          |
| block encryption tests| 6           |
| smoke_k_encryption    | 1           |
| volume record (updated)| (existing tests cover new fields) |
| **Total new**         | **+23**     |

---

## Files Changed Summary

| File | Change |
|------|--------|
| `src/crypto.rs` | **NEW** — AES-256-XTS + Argon2id + Keybag (~376 LOC) |
| `src/crypto_test.rs` | **NEW** — 15 crypto unit tests (~193 LOC) |
| `src/block.rs` | encryption_key/encrypt_start fields, set/take/restore, encrypt/decrypt at I/O boundary |
| `src/block_test.rs` | 6 encryption tests |
| `src/volume.rs` | VolumeRecord encrypted + keybag_block fields |
| `src/fuse_fs.rs` | mkfs_encrypted(), unlock_volume(), checkpoint VEK take/restore |
| `src/fsck.rs` | Keybag block reachability in volume walk |
| `src/main.rs` | CLI: --encrypt, --passphrase, rekey command, open_image_with_passphrase() |
| `src/lib.rs` | `pub mod crypto` |
| `tests/smoke.rs` | smoke_k_encryption (10-step lifecycle) |
| `Cargo.toml` | New deps: aes, xts-mode, argon2, sha2, rand |

---

## Key Design Decisions

### 1. Encryption at block I/O boundary
All encryption/decryption happens in `BlockDevice::read_block()` / `flush_dirty_locked()`. Upper layers (volume, fsck, snapshot, clone, compress) are completely unaware of encryption — zero changes to those paths.

### 2. Dynamic encryption boundary (not fixed constant)
`encrypt_start` is set per-image to `keybag_block + 1`. Container metadata (checkpoint ring, bitmap, CIB, refcount area, keybag) is always plaintext. Volume data (inode tree, omap, file data) is encrypted.

### 3. Sync-before-take-VEK pattern
Before container metadata writes (catalog.insert, alloc.flush, checkpoint_commit), must call `dev.sync()` to flush encrypted volume data as ciphertext, then `take_encryption_key()` to disable encryption, write container metadata as plaintext, then `restore_encryption_key()`.

### 4. Keybag stored before encryption boundary
Keybag block is allocated right after container metadata, before the encryption boundary. Written as plaintext (before VEK is installed), readable without passphrase for keybag unlock flow.

### 5. No SUPERBLOCK_VERSION bump
Encryption metadata is in VolumeRecord (already extensible with backward-compatible serialization). The superblock format itself doesn't change.

### 6. Instant rekey
`Keybag::rekey()` only re-encrypts the VEK wrapping — the actual data encryption key (VEK) doesn't change. This makes passphrase changes instant regardless of filesystem size.
