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
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// A block belonging to an encrypted volume was about to reach the disk
    /// with no key installed to encrypt it with.
    KeyMissing { addr: BlockAddress },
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
            BlockError::KeyMissing { addr } => write!(f,
                "block {} belongs to an encrypted volume and no key is installed \
                 to encrypt it with; refusing to write it in the clear", addr),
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

/// Cache capacity. 32768 entries × 4KB = 128MB max memory.
const MAX_CACHE_ENTRIES: usize = 32768;

/// Entries reclaimed per pressure event. The valve used to evict the ENTIRE
/// cache, so the working set was destroyed every time it tripped and the hit
/// rate restarted from zero. Reclaiming a batch keeps the hot set resident and
/// amortises the sweep over the next EVICT_BATCH misses.
const EVICT_BATCH: usize = MAX_CACHE_ENTRIES / 16;

/// Cached block with dirty tracking and a CLOCK reference bit.
struct CacheEntry {
    data: Block,
    dirty: bool,
    /// Whether this block belongs to a structure that is stored in the clear.
    ///
    /// Declared by whoever wrote it, and it must be SET on every write, never
    /// merged with what was here before: a block freed by one owner and
    /// reallocated to another inherits nothing. That is not hypothetical — one
    /// measured address held a per-volume omap node (ciphertext) at mkfs, was
    /// freed by a defrag copy-on-write, and came back as the allocator's
    /// checksum-tree root (plaintext) in the same image.
    plain: bool,
    /// Second-chance bit: set by a hit, cleared by the eviction sweep, so an
    /// entry survives one sweep per hit it took. Atomic because hits are
    /// served under a SHARED cache lock — a plain bool could not be touched
    /// there without giving up the concurrent read path.
    referenced: AtomicBool,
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
    /// Set once the image is known to hold a volume-wide encrypted volume,
    /// whether or not anyone has unlocked it yet. It is what lets the flush
    /// tell "this image has nothing to encrypt" apart from "this image has a
    /// key and nobody installed it", which otherwise look identical.
    declared_encrypted: RwLock<bool>,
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
            declared_encrypted: RwLock::new(false),
        })
    }

    /// Open a backing file for reading only.
    ///
    /// For tools that must not be able to damage what they are inspecting.
    /// `open()` takes the write bit even when the caller never writes, which
    /// is the wrong default for salvaging an already-damaged image: the whole
    /// value of the run is that the evidence is still there for the next
    /// attempt. Any write through this handle fails at the OS level, not on
    /// our good intentions.
    pub fn open_readonly(path: &Path) -> Result<Self, BlockError> {
        let file = OpenOptions::new().read(true).open(path)?;

        let size = file.metadata()?.len();
        if size == 0 {
            return Err(BlockError::ZeroSize);
        }
        if size % BLOCK_SIZE as u64 != 0 {
            return Err(BlockError::UnalignedSize { size });
        }

        Ok(BlockDevice {
            file: Mutex::new(file),
            block_count: size / BLOCK_SIZE as u64,
            cache: RwLock::new(HashMap::new()),
            encryption_key: RwLock::new(None),
            encrypt_start: RwLock::new(u64::MAX),
            trim_pending: RwLock::new(Vec::new()),
            // Punching holes in a read-only handle is neither possible nor
            // ever wanted here.
            trim_supported: false,
            declared_encrypted: RwLock::new(false),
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
        // The one place the file's length changes. Making it durable here is
        // what lets every later barrier use fdatasync instead of fsync.
        file.sync_all()?;

        let trim_supported = Self::detect_trim_support(&file);
        Ok(BlockDevice {
            file: Mutex::new(file),
            block_count,
            cache: RwLock::new(HashMap::new()),
            encryption_key: RwLock::new(None),
            encrypt_start: RwLock::new(u64::MAX), // No encryption by default
            trim_pending: RwLock::new(Vec::new()),
            trim_supported,
            declared_encrypted: RwLock::new(false),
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

    /// Record that this image carries a volume-wide encrypted volume, and
    /// where its encrypted range starts — before any passphrase is supplied.
    ///
    /// Without this the flush cannot refuse anything: `encrypt_start` is
    /// `u64::MAX` until a key arrives, so every address looks like container
    /// metadata and nothing is ever above the boundary.
    pub fn declare_encrypted(&self, start_block: u64) {
        *self.declared_encrypted.write().unwrap() = true;
        let mut start = self.encrypt_start.write().unwrap();
        if start_block < *start { *start = start_block; }
    }

    /// Read a block from the disk and decrypt it, touching nothing else — for
    /// the one structure whose on-disk polarity depends on which version of
    /// the code wrote the image.
    ///
    /// Deliberately cache-free in both directions. The cache is keyed by
    /// address alone, so writing this result into it would leave a decrypted
    /// buffer standing in for a block that is actually plaintext whenever the
    /// guess is wrong — the same poisoning that sank the first attempt at
    /// this bug, reintroduced one layer down. A legacy node costs a disk read
    /// per access until the next mutation rewrites it in the declared class.
    pub fn read_block_decrypted_uncached(&self, addr: BlockAddress, buf: &mut Block) -> Result<(), BlockError> {
        self.validate_addr(addr)?;
        // A dirty entry is someone's unflushed write and outranks the platter.
        if let Some(entry) = self.cache.read().unwrap().get(&addr) {
            if entry.dirty {
                *buf = entry.data;
                return Ok(());
            }
        }
        let mut disk = zero_block();
        {
            let mut file = self.file.lock().unwrap();
            Self::disk_read_locked(&mut file, addr, &mut disk)?;
        }
        let enc_start = *self.encrypt_start.read().unwrap();
        if addr >= enc_start {
            if let Some(ref vek) = *self.encryption_key.read().unwrap() {
                crypto::aes_xts_decrypt_block(vek, addr, &mut disk);
            }
        }
        *buf = disk;
        Ok(())
    }

    /// First address subject to encryption; `u64::MAX` when nothing is.
    pub fn encrypt_start(&self) -> u64 {
        *self.encrypt_start.read().unwrap()
    }

    /// Check if encryption is active.
    pub fn is_encrypted(&self) -> bool {
        self.encryption_key.read().unwrap().is_some()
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
        // The one place bytes reach the file, and therefore the only place a
        // fault needs to be injected for every write path to be covered.
        // Compiled out of release builds entirely.
        #[cfg(test)]
        if let Some(fault) = crate::faultdev::take(addr) {
            match fault {
                crate::faultdev::Fault::Fail => {
                    return Err(BlockError::Io(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        format!("injected write failure at block {}", addr),
                    )));
                }
                crate::faultdev::Fault::Tear => {
                    // A sector is atomic; a 4 KiB block is eight of them. Land
                    // the first one and leave the rest as it was, which is what
                    // a power cut in the middle of a write actually produces —
                    // and what defeats a checksum stored inside the block it
                    // protects.
                    file.seek(SeekFrom::Start(Self::offset_of(addr)))?;
                    file.write_all(&buf[..crate::faultdev::TORN_PREFIX])?;
                    return Ok(());
                }
            }
        }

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
        self.read_inner(addr, buf, false)
    }

    /// Read a block belonging to a structure stored in the clear.
    ///
    /// Not `read_block_raw`: that one bypasses dirty cache entries, and the
    /// allocator's B-trees are built and re-read inside a single
    /// `Allocator::flush` before any sync — a dirty-bypassing read would hand
    /// back a superseded generation, and only under node splits, which is the
    /// worst possible way to find out.
    pub fn read_block_plain(&self, addr: BlockAddress, buf: &mut Block) -> Result<(), BlockError> {
        self.read_inner(addr, buf, true)
    }

    fn read_inner(&self, addr: BlockAddress, buf: &mut Block, plain: bool) -> Result<(), BlockError> {
        self.validate_addr(addr)?;

        // Fast path: read-lock → cache hit
        {
            let cache = self.cache.read().unwrap();
            if let Some(entry) = cache.get(&addr) {
                // A clean entry holds whatever the reader who fetched it
                // decided the block was. Serve it only to readers asking the
                // same question: the cache is keyed by address alone, so
                // otherwise the first reader's interpretation becomes
                // everyone's, and a container node fetched once through the
                // volume-class reader stays garbage for the rest of the run.
                //
                // A dirty entry is different — the cache holds plaintext, so
                // its content is the writer's own bytes and correct for
                // anybody. Its class only decides what happens at the disk.
                if !entry.dirty && entry.plain != plain {
                    // Fall through to the disk and re-interpret.
                } else {
                *buf = entry.data;
                // Re-storing an already-set bit would bounce the cache line
                // between cores on every hit of a hot block.
                if !entry.referenced.load(Ordering::Relaxed) {
                    entry.referenced.store(true, Ordering::Relaxed);
                }
                return Ok(());
                }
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
        if !plain && addr >= enc_start {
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
        // Inserted cold: a block read once has not yet earned protection, so a
        // streaming scan cannot evict the hot set out from under itself.
        match cache.get_mut(&addr) {
            // Won by a dirty write while we were reading: that is the truth.
            Some(e) if e.dirty => *buf = e.data,
            // A clean entry in the other class is the stale interpretation we
            // came here to replace.
            Some(e) if e.plain != plain => { e.data = disk_buf; e.plain = plain; }
            Some(_) => {}
            None => {
                cache.insert(addr, CacheEntry {
                    data: disk_buf,
                    dirty: false,
                    plain,
                    referenced: AtomicBool::new(false),
                });
            }
        }
        Ok(())
    }

    /// Write a block to the write-back buffer.
    ///
    /// The block is NOT written to disk here. It is marked dirty and
    /// will be flushed to disk on the next `sync()` call.
    pub fn write_block(&self, addr: BlockAddress, buf: &Block) -> Result<(), BlockError> {
        self.write_inner(addr, buf, false)
    }

    /// Write a block belonging to a structure stored in the clear — container
    /// metadata that has to be readable before anyone supplies a passphrase.
    pub fn write_block_plain(&self, addr: BlockAddress, buf: &Block) -> Result<(), BlockError> {
        self.write_inner(addr, buf, true)
    }

    fn write_inner(&self, addr: BlockAddress, buf: &Block, plain: bool) -> Result<(), BlockError> {
        self.validate_addr(addr)?;
        let mut cache = self.cache.write().unwrap();
        if let Some(entry) = cache.get_mut(&addr) {
            entry.data = *buf;
            entry.dirty = true;
            // Set, not merge. See `CacheEntry::plain`.
            entry.plain = plain;
            entry.referenced.store(true, Ordering::Relaxed);
            return Ok(());
        }
        if cache.len() >= MAX_CACHE_ENTRIES {
            self.relieve_pressure_locked(&mut cache)?;
        }
        cache.insert(addr, CacheEntry {
            data: *buf,
            dirty: true,
            plain,
            referenced: AtomicBool::new(true),
        });
        Ok(())
    }

    /// Write a zeroed block at the given address.
    pub fn zero_block_at(&self, addr: BlockAddress) -> Result<(), BlockError> {
        self.write_block(addr, &zero_block())
    }


    /// Cache pressure relief: reclaim a bounded batch of CLEAN entries.
    ///
    /// Two invariants survive from the earlier fix and must keep holding: a
    /// dirty entry is never evicted (its contents are not on disk yet) and a
    /// flush error is never swallowed (acknowledged writes must not vanish
    /// silently). What changed is the scope — the valve used to flush
    /// everything and then clear the whole map, destroying the working set on
    /// every trip.
    ///
    /// Flushing is now the fallback, not the default: it only runs when the
    /// cache holds too few clean victims, which is the only case where it buys
    /// anything (a flush makes entries evictable by turning them clean).
    fn relieve_pressure_locked(
        &self,
        cache: &mut HashMap<BlockAddress, CacheEntry>,
    ) -> Result<(), BlockError> {
        let evicted = Self::evict_clean_locked(cache, EVICT_BATCH);
        if evicted < EVICT_BATCH {
            self.flush_dirty_locked(cache)?;
            Self::evict_clean_locked(cache, EVICT_BATCH - evicted);
        }
        Ok(())
    }

    /// CLOCK second chance: remove up to `want` clean entries whose reference
    /// bit is clear, demoting the referenced ones as the sweep passes them.
    ///
    /// Runs on the read path, so the work is capped at two sweeps regardless
    /// of how few victims are found — an unbounded search for the coldest
    /// entry would turn a cache miss into an O(cache) stall.
    fn evict_clean_locked(
        cache: &mut HashMap<BlockAddress, CacheEntry>,
        want: usize,
    ) -> usize {
        if want == 0 {
            return 0;
        }
        let mut evicted = 0usize;
        // First sweep demotes the entries that were hit since the last one;
        // the second collects whatever stayed cold.
        for _ in 0..2 {
            let mut victims: Vec<BlockAddress> = Vec::new();
            for (&addr, entry) in cache.iter() {
                if entry.dirty {
                    continue;
                }
                if entry.referenced.swap(false, Ordering::Relaxed) {
                    continue;
                }
                victims.push(addr);
                if evicted + victims.len() >= want {
                    break;
                }
            }
            for addr in &victims {
                cache.remove(addr);
            }
            evicted += victims.len();
            if evicted >= want {
                break;
            }
        }
        evicted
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

        let declared = *self.declared_encrypted.read().unwrap();
        for &addr in &dirty_addrs {
            let mut data = cache[&addr].data;
            // Volume data and volume metadata may not reach the platter in the
            // clear. This used to hold because a `dev.sync()` sat in front of
            // the window where the key came off — a write barrier carrying a
            // confidentiality property, which nothing enforced and one edit
            // could remove. The entry stays dirty, so the caller's commit
            // fails rather than leaking and reporting success.
            if declared && !cache[&addr].plain && addr >= enc_start && key_guard.is_none() {
                return Err(BlockError::KeyMissing { addr });
            }
            // Transitional cross-check, debug builds only: while the
            // positional boundary still exists, every fixed-region block below
            // it must also be DECLARED plain, and nothing above it may be —
            // except the container structures, which are the whole point of
            // the declaration. So only the "below the line but not declared"
            // direction is checkable, and it catches exactly the I/O sites
            // that were plaintext by position rather than by intent.
            debug_assert!(
                enc_start == BLOCK_ADDR_INVALID || !(addr < enc_start && !cache[&addr].plain),
                "block {} sits in the fixed plaintext region but was written \
                 through the volume-class path", addr);
            // Encrypt before writing to disk (cache keeps plaintext).
            //
            // The class comes from the entry, declared by the owner that wrote
            // it. Deriving it here from whether a key happens to be installed
            // is what H22 was: a flush inside a keyless window painted every
            // dirty block above the boundary plaintext, whoever owned it.
            if !cache[&addr].plain && addr >= enc_start {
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
        // fdatasync, not fsync. The backing file's length is fixed at create
        // time (and synced there), so the only metadata fsync would add is
        // timestamps, which no read path consults — while every piece of
        // metadata a later read DOES need (block mapping for a block rewritten
        // after a TRIM hole punch) is still flushed. On a journalling host
        // that removes one journal commit from each checkpoint barrier.
        file.sync_data()?;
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
