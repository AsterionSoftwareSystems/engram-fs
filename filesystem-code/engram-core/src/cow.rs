/// Copy-on-Write engine — atomic data block operations with CoW semantics.
///
/// Implements the CONTRACT §2 sequence for data blocks:
/// 1. Read current refcount — confirm > 1 (shared).
/// 2. Allocate a new block from the pool.
/// 3. Copy original data to the new block.
/// 4. Apply the modification to the new block.
/// 5. (Caller updates pointer in inode/extent to the new address.)
/// 6. Decrement refcount of the original block.
///
/// If refcount = 1, write in-place (sole owner, no CoW needed).
///
/// Every function that may trigger CoW returns the (possibly new) block address.
/// The caller MUST use the returned address to update pointers.

use crate::allocator::{Allocator, AllocatorError};
use crate::block::{Block, BlockAddress, BlockDevice, BlockError, KeyId, zero_block};
// A CRC32C footer cannot live inside a data block: bytes [4092..4096] are the
// user's, and stamping them destroyed 4 bytes of every sampled block. Data
// blocks are written verbatim and their checksum is recorded out-of-band, in
// the allocator's checksum B-tree, for the sampled subset of addresses.
use crate::integrity::is_sampled;

/// Record the checksum of the bytes just written to `addr`, when sampling
/// selects it. The checksum covers exactly what lands on disk — ciphertext
/// for encrypted volumes — so verification needs no key.
///
/// That sentence used to be false for volume-wide mode: this CRC'd the buffer
/// as handed, and the device encrypted it later at flush, so every recorded
/// checksum on a mode-0 image covered plaintext the disk never held. Scrub
/// could not verify those entries without the passphrase, and worse, they
/// doubled as a 32-bit plaintext-confirmation oracle readable with no
/// credential. `stored_crc32c` asks the device what the bytes will become.
pub(crate) fn record_block_checksum(dev: &BlockDevice, alloc: &mut Allocator, addr: BlockAddress, data: &Block, sampling_factor: u64, key: KeyId) {
    if is_sampled(addr, sampling_factor) {
        alloc.record_checksum(addr, dev.stored_crc32c(addr, data, key));
    } else {
        // The block content just changed; any checksum recorded under an
        // earlier (finer) sampling factor is now a false-corruption report.
        alloc.drop_checksum(addr);
    }
}

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum CowError {
    BlockIo(BlockError),
    Allocator(AllocatorError),
    /// Attempted to operate on a block with refcount 0 (not allocated).
    NotAllocated { addr: BlockAddress },
}

impl std::fmt::Display for CowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CowError::BlockIo(e) => write!(f, "cow: block I/O: {}", e),
            CowError::Allocator(e) => write!(f, "cow: allocator: {}", e),
            CowError::NotAllocated { addr } => {
                write!(f, "cow: block {} is not allocated (refcount 0)", addr)
            }
        }
    }
}

impl std::error::Error for CowError {}

impl From<BlockError> for CowError {
    fn from(e: BlockError) -> Self { CowError::BlockIo(e) }
}
impl From<AllocatorError> for CowError {
    fn from(e: AllocatorError) -> Self { CowError::Allocator(e) }
}

// ── CoW Operations ──────────────────────────────────────────────────

/// Write data to a block with CoW semantics.
///
/// If the block has refcount > 1 (shared), allocates a new block, writes there,
/// and decrements the original's refcount. Returns the new address.
///
/// If refcount = 1 (sole owner), writes in-place and returns the same address.
///
/// If `sampling_factor > 0` and the final block address is sampled,
/// a CRC32C footer is stamped onto the data before writing.
///
/// CONTRACT §2: the original block is NEVER modified when shared.
pub fn cow_write(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    addr: BlockAddress,
    data: &Block,
    sampling_factor: u64,
    key: KeyId,
) -> Result<BlockAddress, CowError> {
    let (new_addr, old) = cow_write_deferred(dev, alloc, addr, data, sampling_factor, key)?;
    if let Some(old) = old {
        alloc.unref_block(old)?;
    }
    Ok(new_addr)
}

/// `cow_write` that does not release the block it relocates from: it returns
/// `(new_addr, Some(old))` and the caller releases `old` once the pointer to
/// `new_addr` is stored. Releasing first (t-2148 #6) left a failed caller's
/// inode pointing at a block whose refcount was already gone.
pub fn cow_write_deferred(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    addr: BlockAddress,
    data: &Block,
    sampling_factor: u64,
    key: KeyId,
) -> Result<(BlockAddress, Option<BlockAddress>), CowError> {
    let rc = alloc.refcount(addr)?;
    if rc == 0 {
        return Err(CowError::NotAllocated { addr });
    }

    if rc == 1 && alloc.is_txn_block(addr) {
        // Sole owner AND allocated in this transaction — no durable
        // checkpoint references the block, so in-place is safe. An rc==1
        // block from a committed checkpoint must relocate: overwriting it
        // would put NEW content behind the OLD checkpoint's extents, so a
        // crash could not roll file content back.
        dev.write_block_keyed(addr, data, key)?;
        record_block_checksum(dev, alloc, addr, data, sampling_factor, key);
        Ok((addr, None))
    } else {
        // Shared — full CoW sequence. Use alloc_near for locality:
        // the new block should land in the same chunk as the old one.
        let new_addr = alloc.alloc_near(addr)?;
        dev.write_block_keyed(new_addr, data, key)?;
        record_block_checksum(dev, alloc, new_addr, data, sampling_factor, key);
        Ok((new_addr, Some(addr)))
    }
}

/// Read-modify-write a block with CoW semantics.
///
/// Reads the current block data, applies the modifier function, then writes
/// via CoW. Returns the (possibly new) block address.
///
/// The modifier receives a mutable reference to the block data.
/// If the modifier needs to signal failure, it should leave the data unchanged
/// — this function does not propagate modifier errors.
///
pub fn cow_modify<F>(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    addr: BlockAddress,
    modifier: F,
    sampling_factor: u64,
    key: KeyId,
) -> Result<BlockAddress, CowError>
where
    F: FnOnce(&mut Block),
{
    let rc = alloc.refcount(addr)?;
    if rc == 0 {
        return Err(CowError::NotAllocated { addr });
    }

    // Read current data.
    let mut data = zero_block();
    dev.read_block_keyed(addr, &mut data, key)?;

    // Apply modification.
    modifier(&mut data);

    cow_write(dev, alloc, addr, &data, sampling_factor, key)
}

/// `cow_modify` with the old block's release left to the caller (see
/// `cow_write_deferred`).
pub fn cow_modify_deferred<F>(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    addr: BlockAddress,
    modifier: F,
    sampling_factor: u64,
    key: KeyId,
) -> Result<(BlockAddress, Option<BlockAddress>), CowError>
where
    F: FnOnce(&mut Block),
{
    let rc = alloc.refcount(addr)?;
    if rc == 0 {
        return Err(CowError::NotAllocated { addr });
    }
    let mut data = zero_block();
    dev.read_block_keyed(addr, &mut data, key)?;
    modifier(&mut data);
    cow_write_deferred(dev, alloc, addr, &data, sampling_factor, key)
}

/// Allocate a new block and write initial data to it.
///
/// Used for new file data — not CoW (no previous block exists).
/// Returns the allocated block address with refcount = 1.
/// If sampled, stamps CRC32C footer before writing.
pub fn alloc_and_write(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    data: &Block,
    sampling_factor: u64,
    key: KeyId,
) -> Result<BlockAddress, CowError> {
    let addr = alloc.alloc()?;
    dev.write_block_keyed(addr, data, key)?;
    record_block_checksum(dev, alloc, addr, data, sampling_factor, key);
    Ok(addr)
}

/// Allocate a new block near `hint` and write initial data to it.
///
/// Like `alloc_and_write` but with locality preference — the new block
/// is allocated in the same chunk as `hint` when possible.
/// Used when appending to a file so new data lands near existing extents.
pub fn alloc_and_write_near(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    data: &Block,
    sampling_factor: u64,
    hint: BlockAddress,
    key: KeyId,
) -> Result<BlockAddress, CowError> {
    let addr = alloc.alloc_near(hint)?;
    dev.write_block_keyed(addr, data, key)?;
    record_block_checksum(dev, alloc, addr, data, sampling_factor, key);
    Ok(addr)
}


// ── Per-file-encryption aware variants ──────────────────────────────
//
// XTS ties ciphertext to its block address (the tweak). Any path that can
// RELOCATE a block must therefore encrypt with the FINAL address — routing
// ready-made ciphertext through the plain CoW helpers used to relocate bytes
// that decrypt to garbage. These variants also record the checksum of what is
// actually stored (the ciphertext), so scrub needs no key.

/// Allocate a block and store `plaintext` encrypted with the allocated
/// address as tweak. Plaintext never touches the disk.
pub fn alloc_and_write_encrypted(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    plaintext: &Block,
    sampling_factor: u64,
    fek: &crate::crypto::Vek,
    key: KeyId,
) -> Result<BlockAddress, CowError> {
    let addr = alloc.alloc()?;
    let mut data = *plaintext;
    crate::crypto::aes_xts_encrypt_block(fek, addr, &mut data);
    dev.write_block_keyed(addr, &data, key)?;
    record_block_checksum(dev, alloc, addr, &data, sampling_factor, key);
    Ok(addr)
}

/// Read+decrypt a block, apply `modifier` to the plaintext, and store the
/// result encrypted with the DESTINATION address (in place at rc==1, CoW to a
/// fresh block otherwise).
pub fn cow_modify_encrypted<F>(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    addr: BlockAddress,
    fek: &crate::crypto::Vek,
    modifier: F,
    sampling_factor: u64,
    key: KeyId,
) -> Result<BlockAddress, CowError>
where
    F: FnOnce(&mut Block),
{
    let (target, old) = cow_modify_encrypted_deferred(
        dev, alloc, addr, fek, modifier, sampling_factor, key)?;
    if let Some(old) = old {
        alloc.unref_block(old)?;
    }
    Ok(target)
}

/// `cow_modify_encrypted` with the old block's release left to the caller
/// (see `cow_write_deferred`).
pub fn cow_modify_encrypted_deferred<F>(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    addr: BlockAddress,
    fek: &crate::crypto::Vek,
    modifier: F,
    sampling_factor: u64,
    key: KeyId,
) -> Result<(BlockAddress, Option<BlockAddress>), CowError>
where
    F: FnOnce(&mut Block),
{
    let rc = alloc.refcount(addr)?;
    if rc == 0 {
        return Err(CowError::NotAllocated { addr });
    }

    let mut data = zero_block();
    dev.read_block_keyed(addr, &mut data, key)?;
    crate::crypto::aes_xts_decrypt_block(fek, addr, &mut data);
    modifier(&mut data);

    let target = if rc == 1 && alloc.is_txn_block(addr) {
        addr // txn-local: no durable checkpoint references it
    } else {
        alloc.alloc_near(addr)?
    };
    crate::crypto::aes_xts_encrypt_block(fek, target, &mut data);
    dev.write_block_keyed(target, &data, key)?;
    record_block_checksum(dev, alloc, target, &data, sampling_factor, key);
    Ok((target, if target != addr { Some(addr) } else { None }))
}

/// Increment the refcount of a block (clone/snapshot sharing).
///
/// CONTRACT §3: cloning shares the block, no data is duplicated.
/// Returns the new refcount.
pub fn clone_block(
    alloc: &mut Allocator,
    addr: BlockAddress,
) -> Result<u32, CowError> {
    Ok(alloc.ref_block(addr)?)
}

/// Decrement the refcount of a block (delete/unlink).
///
/// CONTRACT §4: if refcount reaches 0, the block is freed immediately.
/// Returns the new refcount (0 = freed).
pub fn release_block(
    alloc: &mut Allocator,
    addr: BlockAddress,
) -> Result<u32, CowError> {
    Ok(alloc.unref_block(addr)?)
}

#[cfg(test)]
#[path = "cow_test.rs"]
mod tests;
