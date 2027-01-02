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
    /// while that volume is locked — no key to encrypt it with.
    KeyLocked { addr: BlockAddress, volume: String },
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
            BlockError::KeyLocked { addr, volume } => write!(f,
                "block {} belongs to encrypted volume '{}', which is locked; \
                 refusing to write it in the clear — supply that volume's \
                 passphrase", addr, volume),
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

// ── Keys ────────────────────────────────────────────────────────────

/// Mount-local handle for the key a block is written under.
///
/// Dense and session-scoped, deliberately NOT `volume_id`: volume ids grow
/// without bound and are reused after `volume delete`, and a reused id keyed
/// into anything cryptographic is a misdirected decrypt waiting to happen.
pub type KeyId = u16;

/// `BlockDevice::format_sub_version` before any superblock was read.
const SUB_VERSION_UNKNOWN: u16 = u16::MAX;

/// First sub_version whose writers record data CRCs over the ciphertext.
pub const CIPHERTEXT_CRC_SUB_VERSION: u8 = 11;

/// The container's slot: superblock, checkpoint ring, bitmap, CIB/CAB,
/// keybags, the allocator's trees, the catalogs and the container omap.
/// Always stored in the clear — recovery has to read all of it before anyone
/// can supply a passphrase.
pub const KEY_CONTAINER: KeyId = 0;

/// No owner declared. Flushes verbatim and is counted, so "every block's key
/// is known" is a number a gate can check instead of a claim.
pub const KEY_UNDECLARED: KeyId = u16::MAX;

/// The slot a single-volume session uses. Multi-volume mounts register each
/// volume and get its own id; everything that predates that lands here, which
/// is why it is 1 and not something clever.
pub const KEY_VOLUME_DEFAULT: KeyId = 1;

/// What the device does with blocks written under one key slot.
///
/// Two policies exist because two are constructed. Stage 5 (per-volume keys
/// live) adds Clear and PerFile so every volume registers explicitly; until
/// then an unregistered slot IS the clear/per-file case, and the flush's
/// `None` arm handles it.
enum KeyPolicy {
    /// Volume-wide (mode 0), unlocked: AES-256-XTS at the I/O boundary, the
    /// block address as the tweak. The cache always holds plaintext.
    Whole(Vek),
    /// Known encrypted, not yet unlocked. Reads of these blocks return
    /// ciphertext (callers fail on checksums); a flush REFUSES rather than
    /// writing in the clear — a caller can retry a failed commit, it cannot
    /// un-publish a plaintext block.
    Locked,
}

/// The keys this session knows, indexed by `KeyId`. Slot 0 is the container
/// and is not stored — it is plaintext by definition. Volume slots start at 1.
///
/// One entry today: stage 2 of the per-volume-key plan is single-tenant, and
/// the vec exists so that N volumes with N keys is a data change, not a
/// redesign. fsck's parallel per-volume walk needs exactly this shape — a key
/// chosen per block from a shared read-locked table, never a key "installed"
/// on the device where two threads would fight over it.
#[derive(Default)]
struct KeyRing {
    volumes: Vec<(KeyPolicy, String)>,
}

impl KeyRing {
    fn get(&self, key: KeyId) -> Option<&(KeyPolicy, String)> {
        if key == KEY_CONTAINER || key == KEY_UNDECLARED { return None }
        self.volumes.get((key - 1) as usize)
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
    /// The key this block was written under.
    ///
    /// Declared by whoever wrote it, and it must be SET on every write, never
    /// merged with what was here before: a block freed by one owner and
    /// reallocated to another inherits nothing. That is not hypothetical — one
    /// measured address held a per-volume omap node (ciphertext) at mkfs, was
    /// freed by a defrag copy-on-write, and came back as the allocator's
    /// checksum-tree root (plaintext) in the same image.
    key: KeyId,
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
    /// The keys this session knows. See `KeyRing`.
    keys: RwLock<KeyRing>,
    /// Transitional: the old positional boundary, kept ONLY for the debug
    /// cross-check in the flush ("everything below the fixed region is
    /// written through the container slot") and for fsck's polarity audit.
    /// No I/O decision reads it any more.
    encrypt_start: RwLock<u64>,
    /// The image's superblock sub_version, recorded by `checkpoint_recover`;
    /// `SUB_VERSION_UNKNOWN` until then. Only the legacy checksum fallback
    /// reads it (t-2153).
    format_sub_version: std::sync::atomic::AtomicU16,
    /// Blocks flushed through a slot nobody registered, while at least one
    /// real slot existed. Stage 4 of the per-volume-key plan gates on this
    /// being zero across the whole matrix; until then it is reported.
    undeclared_writes: std::sync::atomic::AtomicU64,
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
            keys: RwLock::new(KeyRing::default()),
            encrypt_start: RwLock::new(u64::MAX), // No encryption by default
            trim_pending: RwLock::new(Vec::new()),
            trim_supported,
            undeclared_writes: std::sync::atomic::AtomicU64::new(0),
            format_sub_version: std::sync::atomic::AtomicU16::new(SUB_VERSION_UNKNOWN),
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
            keys: RwLock::new(KeyRing::default()),
            encrypt_start: RwLock::new(u64::MAX),
            trim_pending: RwLock::new(Vec::new()),
            // Punching holes in a read-only handle is neither possible nor
            // ever wanted here.
            trim_supported: false,
            undeclared_writes: std::sync::atomic::AtomicU64::new(0),
            format_sub_version: std::sync::atomic::AtomicU16::new(SUB_VERSION_UNKNOWN),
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
            keys: RwLock::new(KeyRing::default()),
            encrypt_start: RwLock::new(u64::MAX), // No encryption by default
            trim_pending: RwLock::new(Vec::new()),
            trim_supported,
            undeclared_writes: std::sync::atomic::AtomicU64::new(0),
            format_sub_version: std::sync::atomic::AtomicU16::new(SUB_VERSION_UNKNOWN),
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

    /// Install the volume's AES-256-XTS key: slot 1 becomes `Whole(vek)`.
    ///
    /// Single-tenant shim over the ring — every existing caller (unlock, the
    /// mkfs variants, a hundred tests) names one volume-wide key per session,
    /// and slot 1 is where this session's volume lives until stage 5 hands
    /// out per-volume ids. `start_block` feeds only the transitional
    /// cross-check and the polarity audit; no I/O decision reads it.
    pub fn set_encryption_key(&self, vek: Vek, start_block: u64) {
        let mut ring = self.keys.write().unwrap();
        let label = ring.volumes.first().map(|(_, l)| l.clone())
            .unwrap_or_else(|| "volume".to_string());
        match ring.volumes.first_mut() {
            Some(slot) => *slot = (KeyPolicy::Whole(vek), label),
            None => ring.volumes.push((KeyPolicy::Whole(vek), label)),
        }
        let mut start = self.encrypt_start.write().unwrap();
        *start = start_block;
    }

    /// Add a volume key slot and return its id.
    ///
    /// The multi-volume half of `set_encryption_key`, which can only ever fill
    /// slot 1. Until a multi-credential mount exists this has no production
    /// caller — but the invariant it enables IS testable, and every block-level
    /// bug in the key threading is invisible while a container has one key.
    pub fn add_volume_key(&self, label: &str, vek: Vek) -> KeyId {
        let mut ring = self.keys.write().unwrap();
        ring.volumes.push((KeyPolicy::Whole(vek), label.to_string()));
        ring.volumes.len() as KeyId // slots are 1-based; index 0 is slot 1
    }

    /// Register that this session's volume is encrypted before anyone has
    /// supplied a passphrase: slot 1 becomes `Locked`, so a volume-class
    /// flush refuses instead of leaking, and the refusal can name the volume
    /// whose passphrase is missing.
    ///
    /// A `Whole` slot is never downgraded — unlock wins over a later
    /// catalog scan noticing the same fact.
    pub fn register_volume_locked(&self, label: &str, start_block: u64) {
        let mut ring = self.keys.write().unwrap();
        match ring.volumes.first_mut() {
            Some((KeyPolicy::Whole(_), _)) => {}
            Some(slot) => *slot = (KeyPolicy::Locked, label.to_string()),
            None => ring.volumes.push((KeyPolicy::Locked, label.to_string())),
        }
        let mut start = self.encrypt_start.write().unwrap();
        if start_block < *start { *start = start_block; }
    }

    /// Which slot, if any, holds THIS volume's key — decided by the vek_id
    /// receipt, the keyed digest over (volume_uuid, VEK) that the keybag
    /// stores in the clear. The receipt exists precisely so this question is
    /// answerable without unwrapping anything: equal receipts mean equal
    /// keys, and no VEK is exposed by asking.
    ///
    /// `None` means no unlocked slot holds it: the session either never got
    /// this volume's passphrase, or unlocked a different volume. Callers
    /// that would otherwise read with whatever slot 1 happens to hold use
    /// this to say "no key" instead of reporting AES output as corruption.
    pub fn find_volume_key(
        &self,
        volume_uuid: &[u8; 16],
        expected_vek_id: &[u8; 32],
    ) -> Option<KeyId> {
        let ring = self.keys.read().unwrap();
        for (i, (policy, _)) in ring.volumes.iter().enumerate() {
            if let KeyPolicy::Whole(vek) = policy {
                if crate::crypto::vek_id(volume_uuid, vek) == *expected_vek_id {
                    return Some((i + 1) as KeyId);
                }
            }
        }
        None
    }

    /// Blocks flushed through a slot nobody registered while a real slot
    /// existed. The per-volume-key format change gates on this being zero.
    pub fn undeclared_writes(&self) -> u64 {
        self.undeclared_writes.load(Ordering::Relaxed)
    }

    /// Read the STORED form of a block: the bytes on disk, or — for a dirty
    /// cache entry — the bytes its flush will produce. This is the correct
    /// comparand for the recorded data checksums, which cover storage, in
    /// every state: an offline scrub sees the platter, an in-session scrub
    /// sees what the next sync makes true, and neither direction can report
    /// an intact block as rot.
    pub fn read_block_stored(&self, addr: BlockAddress, buf: &mut Block) -> Result<(), BlockError> {
        self.validate_addr(addr)?;
        {
            let cache = self.cache.read().unwrap();
            if let Some(entry) = cache.get(&addr) {
                if entry.dirty {
                    let mut data = entry.data;
                    let ring = self.keys.read().unwrap();
                    if let Some((KeyPolicy::Whole(vek), _)) = ring.get(entry.key) {
                        crypto::aes_xts_encrypt_block(vek, addr, &mut data);
                    }
                    *buf = data;
                    return Ok(());
                }
            }
        }
        let mut file = self.file.lock().unwrap();
        Self::disk_read_locked(&mut file, addr, buf)
    }

    /// CRC32C of the bytes that will actually land on disk at `addr` for a
    /// volume-class write of `data`: the ciphertext when the volume's key is
    /// installed, the bytes themselves otherwise.
    ///
    /// A scratch copy is encrypted — nothing enters the cache, which must
    /// keep holding plaintext. This is what makes the recorded data checksums
    /// verifiable with no key: scrub compares them against raw disk bytes,
    /// so an image can be checked for rot without being unlockable.
    pub fn stored_crc32c(&self, addr: BlockAddress, data: &Block, key: KeyId) -> u32 {
        let ring = self.keys.read().unwrap();
        if let Some((KeyPolicy::Whole(vek), _)) = ring.get(key) {
            let mut scratch = *data;
            crypto::aes_xts_encrypt_block(vek, addr, &mut scratch);
            crate::checksum::crc32c(&scratch)
        } else {
            crate::checksum::crc32c(data)
        }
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
        {
            let ring = self.keys.read().unwrap();
            if let Some((KeyPolicy::Whole(vek), _)) = ring.get(1) {
                crypto::aes_xts_decrypt_block(vek, addr, &mut disk);
            }
        }
        *buf = disk;
        Ok(())
    }

    /// Record the sub_version of the superblock this image opened with.
    pub fn set_format_sub_version(&self, v: u8) {
        self.format_sub_version.store(v as u16, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether recorded data CRCs on this image may cover plaintext: it was
    /// written before sub_version 11, or no superblock was read (a bare
    /// device, as in unit tests), so no version is known.
    pub fn may_hold_plaintext_crcs(&self) -> bool {
        let v = self.format_sub_version.load(std::sync::atomic::Ordering::Relaxed);
        v == SUB_VERSION_UNKNOWN || v < CIPHERTEXT_CRC_SUB_VERSION as u16
    }

    /// `read_block_decrypted_uncached` with the volume's key slot instead of
    /// slot 1. A legacy image converted to per-volume keys keeps its old
    /// plaintext CRCs under its new slot.
    pub fn read_block_decrypted_uncached_keyed(&self, addr: BlockAddress, buf: &mut Block, key: KeyId)
        -> Result<(), BlockError>
    {
        self.validate_addr(addr)?;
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
        {
            let ring = self.keys.read().unwrap();
            if let Some((KeyPolicy::Whole(vek), _)) = ring.get(key) {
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

    /// Check if encryption is active: any slot holding an installed key.
    pub fn is_encrypted(&self) -> bool {
        self.keys.read().unwrap().volumes.iter()
            .any(|(p, _)| matches!(p, KeyPolicy::Whole(_)))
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
        // Slot 1: this session's volume. Single-tenant until stage 5.
        self.read_inner(addr, buf, KEY_VOLUME_DEFAULT)
    }

    /// Read a block belonging to a structure stored in the clear.
    ///
    /// Not `read_block_raw`: that one bypasses dirty cache entries, and the
    /// allocator's B-trees are built and re-read inside a single
    /// `Allocator::flush` before any sync — a dirty-bypassing read would hand
    /// back a superseded generation, and only under node splits, which is the
    /// worst possible way to find out.
    pub fn read_block_plain(&self, addr: BlockAddress, buf: &mut Block) -> Result<(), BlockError> {
        self.read_inner(addr, buf, KEY_CONTAINER)
    }

    /// Read a block under a named key slot. The slot decides whether the disk
    /// bytes are decrypted and with which key — never ambient device state,
    /// which is what let two volumes with two keys share one `&BlockDevice`
    /// across rayon threads without a lock either of them can see.
    pub fn read_block_keyed(&self, addr: BlockAddress, buf: &mut Block, key: KeyId) -> Result<(), BlockError> {
        self.read_inner(addr, buf, key)
    }

    /// Write a block under a named key slot. See `read_block_keyed`.
    pub fn write_block_keyed(&self, addr: BlockAddress, buf: &Block, key: KeyId) -> Result<(), BlockError> {
        self.write_inner(addr, buf, key)
    }

    fn read_inner(&self, addr: BlockAddress, buf: &mut Block, key: KeyId) -> Result<(), BlockError> {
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
                if !entry.dirty && entry.key != key {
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
        {
            let ring = self.keys.read().unwrap();
            if let Some((KeyPolicy::Whole(vek), _)) = ring.get(key) {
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
            // A clean entry under another key is the stale interpretation we
            // came here to replace.
            Some(e) if e.key != key => { e.data = disk_buf; e.key = key; }
            Some(_) => {}
            None => {
                cache.insert(addr, CacheEntry {
                    data: disk_buf,
                    dirty: false,
                    key,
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
        self.write_inner(addr, buf, KEY_VOLUME_DEFAULT)
    }

    /// Write a block belonging to a structure stored in the clear — container
    /// metadata that has to be readable before anyone supplies a passphrase.
    pub fn write_block_plain(&self, addr: BlockAddress, buf: &Block) -> Result<(), BlockError> {
        self.write_inner(addr, buf, KEY_CONTAINER)
    }

    fn write_inner(&self, addr: BlockAddress, buf: &Block, key: KeyId) -> Result<(), BlockError> {
        self.validate_addr(addr)?;
        let mut cache = self.cache.write().unwrap();
        if let Some(entry) = cache.get_mut(&addr) {
            entry.data = *buf;
            entry.dirty = true;
            // Set, not merge. See `CacheEntry::key`.
            entry.key = key;
            entry.referenced.store(true, Ordering::Relaxed);
            return Ok(());
        }
        if cache.len() >= MAX_CACHE_ENTRIES {
            self.relieve_pressure_locked(&mut cache)?;
        }
        cache.insert(addr, CacheEntry {
            data: *buf,
            dirty: true,
            key,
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
        let ring = self.keys.read().unwrap();
        let enc_start = *self.encrypt_start.read().unwrap();

        let dirty_addrs: Vec<BlockAddress> = cache.iter()
            .filter(|(_, e)| e.dirty)
            .map(|(&addr, _)| addr)
            .collect();

        // Refuse the whole batch BEFORE writing any of it. The loop below
        // used to discover a locked block partway through, return, and leave
        // everything it had already written on the platter while reporting
        // total failure — a caller that retries then writes those blocks
        // twice, and a caller that gives up has published bytes it believes
        // it did not. Scanning first makes the refusal atomic and lets it
        // name the volume whose passphrase is missing rather than a block
        // number nobody can act on.
        for &addr in &dirty_addrs {
            let entry_key = cache[&addr].key;
            if let Some((KeyPolicy::Locked, label)) = ring.get(entry_key) {
                return Err(BlockError::KeyLocked { addr, volume: label.clone() });
            }
        }

        for &addr in &dirty_addrs {
            let entry_key = cache[&addr].key;
            let mut data = cache[&addr].data;

            // Transitional cross-check, debug builds only: while the old
            // positional boundary still exists, everything below it must go
            // out through the container slot. It catches exactly the I/O
            // sites that were plaintext by position rather than by intent.
            debug_assert!(
                enc_start == BLOCK_ADDR_INVALID
                    || !(addr < enc_start && entry_key != KEY_CONTAINER),
                "block {} sits in the fixed plaintext region but was written \
                 through a volume slot", addr);

            // The one decision H22 was about, now a table lookup: the entry
            // says whose block this is, the ring says what that owner does.
            match ring.get(entry_key) {
                None if entry_key == KEY_CONTAINER => {}
                None => {
                    // No such slot. Verbatim — which is correct for every
                    // unencrypted image, where nothing registers — but if a
                    // real slot exists this write's owner is unknown, and
                    // that is a hole the format change must not be built on.
                    if !ring.volumes.is_empty() {
                        self.undeclared_writes.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Some((KeyPolicy::Whole(vek), _)) => {
                    crypto::aes_xts_encrypt_block(vek, addr, &mut data);
                }
                Some((KeyPolicy::Locked, label)) => {
                    // Unreachable: the pre-scan above rejected the batch. Kept
                    // as a belt-and-braces refusal rather than an unreachable!,
                    // because the cost of being wrong here is plaintext on the
                    // platter.
                    return Err(BlockError::KeyLocked {
                        addr, volume: label.clone(),
                    });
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
