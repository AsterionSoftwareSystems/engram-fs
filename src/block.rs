/// Block I/O layer — the lowest abstraction in the filesystem.
///
/// Provides fixed-size block read/write over a backing file with
/// integrated read cache and write-back buffering.
///
/// Read cache: recently read blocks are kept in memory to avoid
/// redundant disk reads (critical for omap lookups and B-tree walks).
///
/// Write-back: writes go to an in-memory dirty buffer. Dirty blocks
/// are flushed to disk only on `sync()`, which is called by the
/// checkpoint path. This batches I/O and dramatically reduces disk
/// writes during metadata-heavy operations.
///
/// Crash safety: CONTRACT §7 permits data loss between checkpoints.
/// `sync()` is called at checkpoint boundaries, ensuring all dirty
/// blocks reach disk before the checkpoint superblock is written.
///
/// Interior mutability: `read_block` and `write_block` take `&self`
/// so that concurrent FUSE read operations can share a BlockDevice
/// reference. File access is serialized via Mutex; cache access is
/// gated by RwLock (concurrent reads, exclusive writes).

use std::collections::HashMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::{Mutex, RwLock};

use crate::crypto::{self, Vek};

/// Block size in bytes. Matches typical OS page size.
pub const BLOCK_SIZE: usize = 4096;

/// Block address — index, not byte offset.
pub type BlockAddress = u64;

/// Sentinel value: no valid block.
pub const BLOCK_ADDR_INVALID: BlockAddress = u64::MAX;

/// A fixed-size block of data.
pub type Block = [u8; BLOCK_SIZE];

/// Returns a zeroed block.
pub fn zero_block() -> Block {
    [0u8; BLOCK_SIZE]
}

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum BlockError {
    /// Block address is beyond the device boundary.
    OutOfBounds { addr: BlockAddress, total: u64 },
    /// Underlying I/O failed.
    Io(io::Error),
    /// Backing file size is not a multiple of BLOCK_SIZE.
    UnalignedSize { size: u64 },
    /// Requested device size is zero.
    ZeroSize,
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockError::OutOfBounds { addr, total } => {
                write!(f, "block address {} out of bounds (total: {})", addr, total)
            }
            BlockError::Io(e) => write!(f, "block I/O error: {}", e),
            BlockError::UnalignedSize { size } => {
                write!(f, "backing file size {} is not aligned to block size {}", size, BLOCK_SIZE)
            }
            BlockError::ZeroSize => write!(f, "device size cannot be zero"),
        }
    }
}

impl std::error::Error for BlockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            BlockError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for BlockError {
    fn from(e: io::Error) -> Self {
        BlockError::Io(e)
    }
}

// ── Block Device ────────────────────────────────────────────────────

/// Safety valve: if cache exceeds this, flush dirty and clear.
/// 32768 entries × 4KB = 128MB max memory. Not expected in normal use.
const MAX_CACHE_ENTRIES: usize = 32768;

/// Cached block with dirty tracking.
struct CacheEntry {
    data: Block,
    dirty: bool,
}

/// Block device with integrated read cache and write-back buffer.
///
/// Uses interior mutability so that `read_block` and `write_block`
/// take `&self`. The file is protected by a Mutex; the cache by a
/// RwLock (allowing concurrent cache reads).
///
/// Read path:  cache hit → return immediately.  Cache miss → disk read → cache.
/// Write path: write to cache as dirty.  No disk I/O until sync().
/// Sync path:  flush all dirty blocks to disk → fsync.
pub struct BlockDevice {
    file: Mutex<File>,
    /// Total number of blocks in this device.
    block_count: u64,
    /// Unified cache: clean (read cache) + dirty (write-back buffer).
    cache: RwLock<HashMap<BlockAddress, CacheEntry>>,
    /// Optional volume encryption key for AES-256-XTS encryption.
    /// When set, blocks at addr >= encrypt_start are encrypted/decrypted
    /// transparently at the I/O boundary. Cache always stores plaintext.
    encryption_key: RwLock<Option<Vek>>,
    /// First block address that is subject to encryption. Blocks below this
    /// address are always plaintext (container metadata: superblock, checkpoint,
    /// bitmap, CIB, refcount tree area). Set alongside the encryption key.
    encrypt_start: RwLock<u64>,
    /// Pending TRIM ranges: (start_addr, block_count). Accumulated from
    /// freed blocks, drained via `flush_trim()` at checkpoint boundaries.
    trim_pending: RwLock<Vec<(BlockAddress, u64)>>,
    /// Whether the backing store supports `fallocate(PUNCH_HOLE)`.
    /// Detected at open time; if false, TRIM ops are silently skipped.
    trim_supported: bool,
}

impl BlockDevice {
    /// Open an existing backing file as a block device.
    ///
    /// The file size must be a non-zero multiple of BLOCK_SIZE.
    pub fn open(path: &Path) -> Result<Self, BlockError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;

        let size = file.metadata()?.len();
        if size == 0 {
            return Err(BlockError::ZeroSize);
        }
        if size % BLOCK_SIZE as u64 != 0 {
            return Err(BlockError::UnalignedSize { size });
        }

        let trim_supported = Self::detect_trim_support(&file);
        Ok(BlockDevice {
            file: Mutex::new(file),
            block_count: size / BLOCK_SIZE as u64,
            cache: RwLock::new(HashMap::new()),
            encryption_key: RwLock::new(None),
            encrypt_start: RwLock::new(u64::MAX), // No encryption by default
            trim_pending: RwLock::new(Vec::new()),
            trim_supported,
        })
    }

    /// Create a new backing file with the given number of blocks.
    ///
    /// The file is created and zero-filled to the exact size.
    /// Fails if block_count is zero.
    pub fn create(path: &Path, block_count: u64) -> Result<Self, BlockError> {
        if block_count == 0 {
            return Err(BlockError::ZeroSize);
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;

        let total_bytes = block_count * BLOCK_SIZE as u64;
        file.set_len(total_bytes)?;

        let trim_supported = Self::detect_trim_support(&file);
        Ok(BlockDevice {
            file: Mutex::new(file),
            block_count,
            cache: RwLock::new(HashMap::new()),
            encryption_key: RwLock::new(None),
            encrypt_start: RwLock::new(u64::MAX), // No encryption by default
            trim_pending: RwLock::new(Vec::new()),
            trim_supported,
        })
    }

    /// Total number of blocks in this device.
    pub fn block_count(&self) -> u64 {
        self.block_count
    }

    /// Total size in bytes.
    pub fn size_bytes(&self) -> u64 {
        self.block_count * BLOCK_SIZE as u64
    }

    /// Install a volume encryption key for transparent AES-256-XTS encryption.
    ///
    /// Once set, all block reads at addr >= `start_block` will be
    /// decrypted after disk read, and all block writes will be encrypted
    /// before disk write. Cache always stores plaintext.
    ///
    /// `start_block` should be set to the first block after all container
    /// metadata (bitmap, CIB, refcount area) so that container metadata
    /// remains plaintext on disk.
    pub fn set_encryption_key(&self, vek: Vek, start_block: u64) {
        let mut key = self.encryption_key.write().unwrap();
        *key = Some(vek);
        let mut start = self.encrypt_start.write().unwrap();
        *start = start_block;
    }

    /// Check if encryption is active.
    pub fn is_encrypted(&self) -> bool {
        self.encryption_key.read().unwrap().is_some()
    }

    /// Temporarily remove the encryption key and return it.
    ///
    /// Used to wrap container metadata operations (allocator flush,
    /// volume catalog flush, checkpoint commit) that must write
    /// plaintext. Call `set_encryption_key` to restore afterwards.
    pub fn take_encryption_key(&self) -> Option<(Vek, u64)> {
        let mut key = self.encryption_key.write().unwrap();
        let start = *self.encrypt_start.read().unwrap();
        key.take().map(|vek| (vek, start))
    }

    /// Restore a previously taken encryption key.
    pub fn restore_encryption_key(&self, vek: Vek, start_block: u64) {
        self.set_encryption_key(vek, start_block);
    }

    /// Validate that a block address is within bounds.
    fn validate_addr(&self, addr: BlockAddress) -> Result<(), BlockError> {
        if addr >= self.block_count {
            Err(BlockError::OutOfBounds {
                addr,
                total: self.block_count,
            })
        } else {
            Ok(())
        }
    }

    /// Byte offset for a given block address.
    fn offset_of(addr: BlockAddress) -> u64 {
        addr * BLOCK_SIZE as u64
    }

    /// Read a block from disk (bypassing cache). Caller must hold file mutex.
    fn disk_read_locked(file: &mut File, addr: BlockAddress, buf: &mut Block) -> Result<(), BlockError> {
        file.seek(SeekFrom::Start(Self::offset_of(addr)))?;
        file.read_exact(buf)?;
        Ok(())
    }

    /// Write a block to disk (bypassing cache). Caller must hold file mutex.
    fn disk_write_locked(file: &mut File, addr: BlockAddress, buf: &Block) -> Result<(), BlockError> {
        file.seek(SeekFrom::Start(Self::offset_of(addr)))?;
        file.write_all(buf)?;
        Ok(())
    }

    /// Read a block into the provided buffer.
    ///
    /// Cache hit → copy from memory (zero disk I/O).
    /// Cache miss → read from disk, store in cache for future reads.
    ///
    /// Uses interior mutability: takes `&self`, not `&mut self`.
    /// Deadlock-safe: read-lock is dropped before acquiring write-lock.
    /// Read the RAW on-disk bytes of a block: no cache lookup, no cache
    /// insert, no decryption. For integrity checks whose convention is
    /// "checksum covers the file bytes" — routing these reads through the
    /// cache while the VEK is suspended used to poison it with ciphertext.
    ///
    /// NOTE: bypasses dirty cache entries — only meaningful after a sync.
    pub fn read_block_raw(&self, addr: BlockAddress, buf: &mut Block) -> Result<(), BlockError> {
        self.validate_addr(addr)?;
        let mut file = self.file.lock().unwrap();
        Self::disk_read_locked(&mut file, addr, buf)
    }

    pub fn read_block(&self, addr: BlockAddress, buf: &mut Block) -> Result<(), BlockError> {
        self.validate_addr(addr)?;

        // Fast path: read-lock → cache hit
        {
            let cache = self.cache.read().unwrap();
            if let Some(entry) = cache.get(&addr) {
                *buf = entry.data;
                return Ok(());
            }
        } // read-lock dropped here — no upgrade deadlock

        // Cache miss — read from disk under file mutex
        let mut disk_buf = zero_block();
        {
            let mut file = self.file.lock().unwrap();
            Self::disk_read_locked(&mut file, addr, &mut disk_buf)?;
        }

        // Decrypt if encryption is active and block is in encrypted range
        let enc_start = *self.encrypt_start.read().unwrap();
        if addr >= enc_start {
            let key_guard = self.encryption_key.read().unwrap();
            if let Some(ref vek) = *key_guard {
                crypto::aes_xts_decrypt_block(vek, addr, &mut disk_buf);
            }
        }

        *buf = disk_buf;

        // Insert into cache under write-lock.
        // Double-check: another thread may have populated it while we read.
        let mut cache = self.cache.write().unwrap();
        if cache.len() >= MAX_CACHE_ENTRIES {
            self.relieve_pressure_locked(&mut cache)?;
        }
        cache.entry(addr).or_insert(CacheEntry { data: disk_buf, dirty: false });
        Ok(())
    }

    /// Write a block to the write-back buffer.
    ///
    /// The block is NOT written to disk here. It is marked dirty and
    /// will be flushed to disk on the next `sync()` call.
    pub fn write_block(&self, addr: BlockAddress, buf: &Block) -> Result<(), BlockError> {
        self.validate_addr(addr)?;
        let mut cache = self.cache.write().unwrap();
        if let Some(entry) = cache.get_mut(&addr) {
            entry.data = *buf;
            entry.dirty = true;
            return Ok(());
        }
        if cache.len() >= MAX_CACHE_ENTRIES {
            self.relieve_pressure_locked(&mut cache)?;
        }
        cache.insert(addr, CacheEntry { data: *buf, dirty: true });
        Ok(())
    }

    /// Write a zeroed block at the given address.
    pub fn zero_block_at(&self, addr: BlockAddress) -> Result<(), BlockError> {
        self.write_block(addr, &zero_block())
    }

    /// Cache pressure relief: flush dirty entries, then evict CLEAN ones only.
    ///
    /// The old valve did `let _ = flush(); cache.clear()` — if the flush
    /// failed (ENOSPC, EIO), the error was discarded and the still-dirty
    /// entries were dropped anyway: acknowledged writes vanished with no
    /// error path anywhere. Now a failed flush propagates, and eviction never
    /// touches an entry whose contents are not yet on disk.
    fn relieve_pressure_locked(
        &self,
        cache: &mut HashMap<BlockAddress, CacheEntry>,
    ) -> Result<(), BlockError> {
        self.flush_dirty_locked(cache)?;
        cache.retain(|_, e| e.dirty);
        Ok(())
    }

    /// Flush dirty blocks to disk. Caller must hold cache write-lock.
    ///
    /// If encryption is active, blocks at addr >= encrypt_start are
    /// encrypted before disk write. Cache retains plaintext.
    fn flush_dirty_locked(
        &self,
        cache: &mut HashMap<BlockAddress, CacheEntry>,
    ) -> Result<(), BlockError> {
        let mut file = self.file.lock().unwrap();
        let key_guard = self.encryption_key.read().unwrap();
        let enc_start = *self.encrypt_start.read().unwrap();

        let dirty_addrs: Vec<BlockAddress> = cache.iter()
            .filter(|(_, e)| e.dirty)
            .map(|(&addr, _)| addr)
            .collect();

        for &addr in &dirty_addrs {
            let mut data = cache[&addr].data;
            // Encrypt before writing to disk (cache keeps plaintext)
            if addr >= enc_start {
                if let Some(ref vek) = *key_guard {
                    crypto::aes_xts_encrypt_block(vek, addr, &mut data);
                }
            }
            Self::disk_write_locked(&mut file, addr, &data)?;
        }

        for &addr in &dirty_addrs {
            if let Some(entry) = cache.get_mut(&addr) {
                entry.dirty = false;
            }
        }

        Ok(())
    }

    /// Flush all pending writes to the backing store.
    ///
    /// 1. Write all dirty cached blocks to disk.
    /// 2. fsync the backing file for durability.
    ///
    /// Called by the checkpoint path to ensure atomicity.
    pub fn sync(&self) -> Result<(), BlockError> {
        {
            let mut cache = self.cache.write().unwrap();
            self.flush_dirty_locked(&mut cache)?;
        }
        let file = self.file.lock().unwrap();
        file.sync_all()?;
        Ok(())
    }

    /// Number of blocks currently cached (for diagnostics).
    pub fn cache_size(&self) -> usize {
        self.cache.read().unwrap().len()
    }

    /// Number of dirty blocks waiting to be flushed (for diagnostics).
    pub fn dirty_count(&self) -> usize {
        self.cache.read().unwrap().values().filter(|e| e.dirty).count()
    }

    // ── TRIM support ─────────────────────────────────────────────────

    /// Probe whether the backing file supports `fallocate(PUNCH_HOLE)`.
    ///
    /// Tries a zero-length punch hole at offset 0. If the kernel or
    /// filesystem returns `EOPNOTSUPP` or `ENOTSUP`, TRIM is not available.
    fn detect_trim_support(file: &File) -> bool {
        let fd = file.as_raw_fd();
        let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
        // Zero-length punch_hole is a no-op but reveals capability.
        let ret = unsafe { libc::fallocate(fd, mode, 0, 0) };
        if ret == 0 {
            return true;
        }
        let err = io::Error::last_os_error();
        // EINVAL with len=0 is expected on supported filesystems (ext4 rejects 0-length).
        // EOPNOTSUPP means the filesystem genuinely doesn't support it.
        match err.raw_os_error() {
            Some(libc::EOPNOTSUPP) => false,
            _ => true, // EINVAL or other → likely supported
        }
    }

    /// Whether this device supports TRIM (backing file hole-punching).
    pub fn trim_supported(&self) -> bool {
        self.trim_supported
    }

    /// Queue a block range for TRIM. Called when blocks are freed (rc → 0).
    ///
    /// The actual `fallocate(PUNCH_HOLE)` is deferred to `flush_trim()`,
    /// which is called at checkpoint boundaries.
    pub fn queue_trim(&self, start: BlockAddress, count: u64) {
        if count == 0 || !self.trim_supported {
            return;
        }
        let mut pending = self.trim_pending.write().unwrap();
        pending.push((start, count));
    }

    /// Flush all pending TRIM operations to the backing store.
    ///
    /// Merges adjacent/overlapping ranges, then issues one
    /// `fallocate(PUNCH_HOLE | KEEP_SIZE)` per merged run.
    /// Silently succeeds if TRIM is not supported.
    pub fn flush_trim(&self) -> Result<(), BlockError> {
        let mut pending = self.trim_pending.write().unwrap();
        if pending.is_empty() || !self.trim_supported {
            pending.clear();
            return Ok(());
        }

        // Sort by start address, then merge adjacent/overlapping runs.
        pending.sort_unstable_by_key(|&(start, _)| start);
        let mut merged: Vec<(BlockAddress, u64)> = Vec::new();
        for &(start, count) in pending.iter() {
            if let Some(last) = merged.last_mut() {
                let last_end = last.0 + last.1;
                if start <= last_end {
                    // Overlapping or adjacent — extend.
                    let new_end = std::cmp::max(last_end, start + count);
                    last.1 = new_end - last.0;
                    continue;
                }
            }
            merged.push((start, count));
        }
        pending.clear();

        // Issue fallocate for each merged run.
        let file = self.file.lock().unwrap();
        let fd = file.as_raw_fd();
        let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;

        for (start, count) in merged {
            let offset = start * BLOCK_SIZE as u64;
            let len = count * BLOCK_SIZE as u64;
            let ret = unsafe { libc::fallocate(fd, mode, offset as i64, len as i64) };
            if ret != 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EOPNOTSUPP) => {
                        // Filesystem lost support mid-session — stop trying.
                        return Ok(());
                    }
                    _ => return Err(BlockError::Io(err)),
                }
            }
        }

        Ok(())
    }

    /// Number of pending TRIM runs and total pending blocks.
    pub fn trim_stats(&self) -> (usize, u64) {
        let pending = self.trim_pending.read().unwrap();
        let total_blocks: u64 = pending.iter().map(|&(_, c)| c).sum();
        (pending.len(), total_blocks)
    }
}

#[cfg(test)]
#[path = "block_test.rs"]
mod tests;
