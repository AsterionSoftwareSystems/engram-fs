/// Block allocator — unified interface over bitmap + refcount B-tree.
///
/// This is the single authority for block lifecycle management.
/// All invariants from CONTRACT.md are enforced here:
///
/// - alloc: bitmap marks used, refcount set to 1.
/// - ref_block: refcount incremented (clone/snapshot). Bitmap unchanged.
/// - unref_block: refcount decremented. If it reaches 0, bitmap marks free (immediate).
/// - No deferred GC. No pending free list. The unref IS the liberation.
///
/// SPARSE CACHE DESIGN (Sprint 6):
/// The Allocator maintains a sparse `HashMap<BlockAddress, u32>` cache
/// that only stores blocks with non-default refcounts. Default: rc=1 if
/// bitmap says used, rc=0 if free. This scales O(shared_blocks) not
/// O(total_blocks). The on-disk backing store is a B-tree that only
/// stores entries for `rc >= 2`. During `flush()`, dirty entries are
/// written to the B-tree using `BTree::insert_raw()`/`delete_raw()`
/// which allocate nodes directly from the Bitmap, breaking the circular
/// dependency: Allocator.flush() → BTree.insert_raw(bitmap) → Bitmap.alloc()

use std::collections::{HashMap, HashSet};

use crate::bitmap::{Bitmap, BitmapError};
use crate::block::{BlockAddress, BlockDevice, BlockError, BLOCK_ADDR_INVALID, BLOCK_SIZE};
use crate::btree::BTree;
use crate::spaceherd::SpaceHerd;

// ── Refcount helpers (migrated from legacy refcount.rs) ─────────────

/// Number of refcount entries per on-disk block (4096 / 4 = 1024).
pub const REFCOUNTS_PER_BLOCK: u64 = (BLOCK_SIZE / 4) as u64;

/// Calculate how many blocks the flat refcount table needs for `total_blocks`.
/// Used by mkfs to reserve space in the superblock layout.
pub fn refcount_blocks_needed(total_blocks: u64) -> u64 {
    (total_blocks + REFCOUNTS_PER_BLOCK - 1) / REFCOUNTS_PER_BLOCK
}

/// Rough resident cost of one `refcount_cache` entry: an 8-byte key, a 4-byte
/// value, and the HashMap's own slack (hash + control byte + the ~1/8 of the
/// table left empty). Used only to make the mount log readable.
const REFCOUNT_CACHE_BYTES_PER_ENTRY: usize = 24;

/// Entry count above which the mount says so out loud. Roughly 100 MiB of
/// resident cache — not a limit, a threshold for "this image is expensive to
/// mount and here is why". See `Allocator::load`.
const REFCOUNT_CACHE_WARN_ENTRIES: usize = 4 * 1024 * 1024;

// ── Refcount errors ─────────────────────────────────────────────────

#[derive(Debug)]
pub enum RefcountError {
    /// Block address is outside the tracked range.
    OutOfRange { addr: BlockAddress, total: u64 },
    /// Attempted to decrement a refcount that is already zero.
    AlreadyZero { addr: BlockAddress },
    /// Refcount overflow (u32::MAX).
    Overflow { addr: BlockAddress },
    /// Underlying block I/O error.
    BlockIo(BlockError),
}

impl std::fmt::Display for RefcountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefcountError::OutOfRange { addr, total } => {
                write!(f, "refcount: block {} out of range (total: {})", addr, total)
            }
            RefcountError::AlreadyZero { addr } => {
                write!(f, "refcount: block {} is already zero", addr)
            }
            RefcountError::Overflow { addr } => {
                write!(f, "refcount: block {} would overflow u32", addr)
            }
            RefcountError::BlockIo(e) => write!(f, "refcount I/O error: {}", e),
        }
    }
}

impl std::error::Error for RefcountError {}

impl From<BlockError> for RefcountError {
    fn from(e: BlockError) -> Self {
        RefcountError::BlockIo(e)
    }
}

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum AllocatorError {
    Bitmap(BitmapError),
    Refcount(RefcountError),
    BlockIo(BlockError),
    /// Attempted to ref a block with refcount 0 (not allocated).
    NotAllocated { addr: BlockAddress },
    /// No free blocks available in the container pool.
    OutOfSpace,
    /// Operation would exceed the volume's quota (Fase 5+).
    QuotaExceeded { volume_id: u64, quota: u64, used: u64 },
    /// Internal inconsistency between bitmap and refcount.
    Inconsistent { addr: BlockAddress, detail: String },
}

impl std::fmt::Display for AllocatorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AllocatorError::Bitmap(e) => write!(f, "allocator: bitmap: {}", e),
            AllocatorError::Refcount(e) => write!(f, "allocator: refcount: {}", e),
            AllocatorError::BlockIo(e) => write!(f, "allocator: block I/O: {}", e),
            AllocatorError::NotAllocated { addr } => {
                write!(f, "allocator: block {} is not allocated (refcount 0)", addr)
            }
            AllocatorError::OutOfSpace => {
                write!(f, "allocator: no free blocks available")
            }
            AllocatorError::QuotaExceeded { volume_id, quota, used } => {
                write!(f, "allocator: volume {} quota exceeded ({} used of {} allowed)",
                       volume_id, used, quota)
            }
            AllocatorError::Inconsistent { addr, detail } => {
                write!(f, "allocator: block {} inconsistent: {}", addr, detail)
            }
        }
    }
}

impl std::error::Error for AllocatorError {}

impl From<BitmapError> for AllocatorError {
    fn from(e: BitmapError) -> Self { AllocatorError::Bitmap(e) }
}
impl From<RefcountError> for AllocatorError {
    fn from(e: RefcountError) -> Self { AllocatorError::Refcount(e) }
}
impl From<BlockError> for AllocatorError {
    fn from(e: BlockError) -> Self { AllocatorError::BlockIo(e) }
}

// ── Allocator ───────────────────────────────────────────────────────

/// Read-side mirror of the checksum tree's persisted contents.
///
/// Without it, `block_checksum` descends the B-tree on every lookup, so a
/// sequential read of N blocks pays N descents — and an unsampled block,
/// the common case under sampling, pays a full descent just to learn there
/// is nothing to verify. The sampled set is small by construction (default
/// one block in 64), so the whole set is walked into memory on first use
/// and `flush` keeps the mirror in step with what the tree accepted; every
/// later lookup, hit or miss, is a hash probe.
#[derive(Default)]
struct ChecksumCache {
    /// False until the persisted tree has been walked into `map`.
    /// `set_checksum_tree_root` swaps the tree out from under the mirror,
    /// so it is the one place that resets this.
    loaded: bool,
    map: HashMap<BlockAddress, u32>,
}

/// Unified block allocator.
///
/// Owns the bitmap (free/used) and a sparse refcount cache:
/// - `refcount_cache`: HashMap storing only blocks with non-default refcounts.
///   Default: rc=1 if bitmap says used, rc=0 if free. Memory = O(shared_blocks).
/// - `refcount_dirty`: HashSet of modified block addresses pending B-tree sync
/// - `refcount_tree`: on-disk B-tree that only stores entries for rc >= 2
///
/// All block lifecycle goes through this struct.
pub struct Allocator {
    bitmap: Bitmap,
    /// Sparse refcount cache — only stores blocks with non-default refcounts.
    /// Missing entry → derive from bitmap: 1 if used, 0 if free.
    refcount_cache: HashMap<BlockAddress, u32>,
    /// Dirty set — block addresses whose refcounts changed and need B-tree sync.
    refcount_dirty: HashSet<BlockAddress>,
    /// On-disk B-tree backing store. Only entries with rc >= 2 are stored.
    refcount_tree: BTree,
    /// Blocks allocated since the last checkpoint. These can be written
    /// in-place by always_cow trees because no checkpoint references them.
    txn_blocks: HashSet<BlockAddress>,
    /// Chunk-based space herd — hierarchical index over the bitmap.
    spaceherd: SpaceHerd,
    /// Blocks freed (rc→0) since last flush — pending TRIM notification.
    /// Drained and coalesced into contiguous runs during flush().
    trim_queue: Vec<BlockAddress>,
    /// On-disk B-tree mapping block address → CRC32C of the stored block.
    /// Out-of-band: a checksum cannot live inside the block it protects.
    checksum_tree: BTree,
    /// Pending checksum changes: Some(crc) = record, None = drop (block freed).
    /// Only dirty entries live in memory — lookups fall through to the tree,
    /// so the footprint does not grow with image size.
    checksum_dirty: HashMap<BlockAddress, Option<u32>>,
    /// Mirror of the persisted checksum tree, for read-path lookups that
    /// must not pay a tree descent per block. Interior mutability because
    /// `block_checksum` takes `&self` (it is called under the FUSE read
    /// lock); the lazy fill walks the tree once, under the write half.
    checksum_cache: std::sync::RwLock<ChecksumCache>,
    /// Blocks logically freed in the CURRENT transaction. The last durable
    /// checkpoint still references them.
    deferred_free: Vec<BlockAddress>,
    /// Blocks freed in the PREVIOUS transaction, held one generation longer so
    /// the previous checkpoint stays readable — see `end_transaction`.
    deferred_prev: Vec<BlockAddress>,
    /// A commit attempt has already rotated the deferred generations and no
    /// commit has been confirmed durable since. A retry must NOT rotate again:
    /// the second rotation would release the blocks freed in this transaction,
    /// which the newest durable checkpoint still references (t-2148 #1).
    rotation_pending: bool,
    /// The bitmap bits released by that rotation have not been flushed yet.
    rotation_needs_flush: bool,
    /// The chunk `alloc()` is currently filling.
    ///
    /// Without it, every single-block allocation re-picked the globally
    /// emptiest chunk, so consecutive blocks of one sequential write landed in
    /// different chunks and `merge_all_extents` had nothing adjacent to merge —
    /// a 16 MiB file became ~4000 one-block extents. Staying in one chunk until
    /// it is exhausted makes those allocations contiguous, which is what lets
    /// them collapse into a single extent.
    current_chunk: Option<usize>,
    /// The transaction every node written from now on is stamped with.
    ///
    /// It lives here because every B-tree write path already holds the
    /// allocator, so stamping costs no new parameters on six write functions.
    /// Zero means "do not stamp" — which is what keeps a pre-trailer image
    /// readable and writable in exactly its old format.
    txn_id: u64,
    /// Blocks other volumes have reserved and this one may not take.
    ///
    /// The reserve was persisted, settable, and reported by `statfs` — and
    /// consulted by nothing that allocates, so a volume with a 5000-block
    /// reserve watched another volume fill the container to zero free. A
    /// reserve only the space *report* believes in is worse than none: it reads
    /// as a guarantee.
    other_reserves: u64,
    /// Blocks allocated and released since the last commit.
    ///
    /// `used_blocks` on a volume record used to move only when a write filled a
    /// hole, and down only through `Volume::release_block`. Copy-on-write
    /// relocations, B-tree nodes and extent-overflow blocks were free, and most
    /// delete paths freed blocks without telling the volume — so overwriting 50
    /// blocks of a snapshotted file consumed 54 container blocks while the
    /// counter moved 0, and a volume with no files at all reported 64 used.
    /// Since quota is enforced against that counter, the drift ends in ENOSPC
    /// on a container that is nearly empty.
    ///
    /// Counting at the allocator catches every block, whoever asked for it.
    txn_allocated: u64,
    txn_released: u64,
}

impl Allocator {
    /// Create a new allocator with fresh bitmap and refcount cache.
    ///
    /// `bitmap_start`: on-disk address for the bitmap.
    /// `refcount_start`: kept for API compatibility but no longer used
    ///   (refcounts are stored in a B-tree, not a flat region).
    /// `total_blocks`: total number of blocks managed by this allocator.
    pub fn new(bitmap_start: BlockAddress, _refcount_start: BlockAddress, total_blocks: u64, cib_start: BlockAddress) -> Self {
        Allocator {
            bitmap: Bitmap::new(bitmap_start, total_blocks),
            refcount_cache: HashMap::new(),
            refcount_dirty: HashSet::new(),
            refcount_tree: BTree::new().typed(crate::btree::NodeType::Refcount).plain(),
            txn_blocks: HashSet::new(),
            spaceherd: SpaceHerd::new(total_blocks, cib_start),
            trim_queue: Vec::new(),
            checksum_tree: BTree::new().typed(crate::btree::NodeType::Checksum).plain(),
            checksum_dirty: HashMap::new(),
            checksum_cache: std::sync::RwLock::new(ChecksumCache::default()),
            deferred_free: Vec::new(),
            deferred_prev: Vec::new(),
            rotation_pending: false,
            rotation_needs_flush: false,
            current_chunk: None,
            txn_id: 0,
            other_reserves: 0,
            txn_allocated: 0,
            txn_released: 0,
        }
    }

    /// Load allocator state from disk.
    ///
    /// Loads the bitmap, then populates the sparse refcount cache:
    /// - No O(N) bitmap scan — cache starts empty.
    /// - B-tree entries (rc >= 2) are loaded into the cache.
    /// - Missing entries derive rc from bitmap: 1 if used, 0 if free.
    /// `checkpoint_seq` is the sequence of the checkpoint being opened; nodes
    /// written through this allocator are stamped with the next one. It is a
    /// required argument because forgetting it silently disables staleness
    /// detection everywhere downstream — the node carries no transaction, the
    /// object map records none, and a superseded generation becomes acceptable
    /// again without anything saying so.
    pub fn load(
        dev: &mut BlockDevice,
        checkpoint_seq: u64,
        bitmap_start: BlockAddress,
        refcount_tree_root: BlockAddress,
        total_blocks: u64,
        cib_start: BlockAddress,
    ) -> Result<Self, AllocatorError> {
        let bitmap = Bitmap::load(dev, bitmap_start, total_blocks)?;

        // Load chunk-based space herd from CIB blocks.
        // cib_start == 0 means no CIB persisted yet (legacy or test images).
        let spaceherd = if cib_start != 0 {
            match SpaceHerd::load(dev, cib_start, total_blocks) {
                Ok(sh) => sh,
                Err(e) => {
                    // The CIB is a free-count INDEX over the bitmap, and the
                    // bitmap is the authority. Refusing to mount because a
                    // derived cache is damaged bricked images over a structure
                    // that costs one bitmap pass to rebuild — a torn 512-byte
                    // sector was enough. Rebuild instead, and say so.
                    log::warn!("CIB unreadable ({}) — rebuilding it from the bitmap", e);
                    let mut sh = SpaceHerd::new(total_blocks, cib_start);
                    sh.resync_from_bitmap(&bitmap);
                    sh
                }
            }
        } else {
            SpaceHerd::new(total_blocks, 0)
        };

        // Sparse cache: only load entries with rc >= 2 from B-tree.
        // Default derivation (rc=1 if used, rc=0 if free) happens in cache_get().
        let mut cache: HashMap<BlockAddress, u32> = HashMap::new();
        let mut out_of_range = 0u64;

        let tree = if refcount_tree_root != 0 && refcount_tree_root != BLOCK_ADDR_INVALID {
            let t = BTree::with_root(refcount_tree_root)
                .typed(crate::btree::NodeType::Refcount).plain();
            t.for_each(dev, |key, val| {
                if key.len() < 8 || val.len() < 4 {
                    return true;
                }
                let addr = u64::from_le_bytes([
                    key[0], key[1], key[2], key[3],
                    key[4], key[5], key[6], key[7],
                ]);
                let rc = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
                if addr < total_blocks {
                    cache.insert(addr, rc);
                } else {
                    out_of_range += 1;
                }
                true
            }).map_err(|e| AllocatorError::Inconsistent {
                addr: refcount_tree_root,
                detail: format!("failed to iterate refcount B-tree: {}", e),
            })?;
            t
        } else {
            BTree::new().typed(crate::btree::NodeType::Refcount).plain()
        };

        // The whole rc>=2 population is resident before the first I/O. There is
        // no bound to enforce here — the entry count is bounded only by the
        // container, and refusing to mount an image because it shares too many
        // blocks would be worse than the memory. So it is measured instead: a
        // mount that stalls or an RSS spike after heavy snapshot/clone use has
        // its explanation in the log rather than in a profiler.
        log::info!(
            "allocator: refcount cache {} entries (~{} KiB) over {} blocks",
            cache.len(),
            (cache.len() * REFCOUNT_CACHE_BYTES_PER_ENTRY) / 1024,
            total_blocks,
        );
        if cache.len() >= REFCOUNT_CACHE_WARN_ENTRIES {
            log::warn!(
                "allocator: refcount cache holds {} shared blocks (~{} MiB resident); \
                 mount time and RSS scale with this count",
                cache.len(),
                (cache.len() * REFCOUNT_CACHE_BYTES_PER_ENTRY) / (1024 * 1024),
            );
        }
        if out_of_range > 0 {
            log::warn!(
                "allocator: refcount B-tree has {} entries past the container end \
                 ({} blocks) — dropped; run fsck",
                out_of_range, total_blocks,
            );
        }

        Ok(Allocator {
            bitmap,
            refcount_cache: cache,
            refcount_dirty: HashSet::new(),
            refcount_tree: tree,
            txn_blocks: HashSet::new(),
            spaceherd,
            trim_queue: Vec::new(),
            checksum_tree: BTree::new().typed(crate::btree::NodeType::Checksum).plain(),
            checksum_dirty: HashMap::new(),
            checksum_cache: std::sync::RwLock::new(ChecksumCache::default()),
            deferred_free: Vec::new(),
            deferred_prev: Vec::new(),
            rotation_pending: false,
            rotation_needs_flush: false,
            current_chunk: None,
            txn_id: checkpoint_seq + 1,
            other_reserves: 0,
            txn_allocated: 0,
            txn_released: 0,
        })
    }

    /// Flush bitmap and dirty refcount entries to disk.
    ///
    /// Dirty entries with rc >= 2 are inserted into the B-tree.
    /// Dirty entries with rc < 2 are deleted from the B-tree.
    /// Uses `BTree::insert_raw()`/`delete_raw()` to avoid circular dependency.
    pub fn flush(&mut self, dev: &mut BlockDevice) -> Result<(), AllocatorError> {
        // First bitmap flush: persist allocations made before this flush.
        self.bitmap.flush(dev)?;

        // Snapshot the dirty sets WITHOUT draining them: a mid-loop failure
        // (ENOSPC relocating a tree node, EIO) must leave the unprocessed
        // entries dirty so the next flush retries them. Destructive draining
        // silently lost pending rc>=2 updates on error — a remount then
        // derived rc=1 and the first unref freed a block another owner still
        // referenced. Each entry is removed from the live set only AFTER its
        // tree write succeeds.
        let mut dirty_addrs: Vec<BlockAddress> = self.refcount_dirty.iter().copied().collect();
        dirty_addrs.sort_unstable();

        let mut csum: Vec<(BlockAddress, Option<u32>)> =
            self.checksum_dirty.iter().map(|(a, v)| (*a, *v)).collect();
        csum.sort_unstable_by_key(|(addr, _)| *addr);

        // Flush dirty refcount + checksum entries to their B-trees under a
        // transactional context: node allocations join the txn set, nodes
        // from a committed checkpoint relocate (CoW) and their old addresses
        // are deferred until the commit is durable. This keeps the previous
        // checkpoint's trees intact under their old roots.
        {
            let txn_id = self.txn_id;
            let mut ctx = crate::btree::RawTxn {
                bitmap: &mut self.bitmap,
                txn_blocks: &mut self.txn_blocks,
                deferred_free: &mut self.deferred_free,
                xid: txn_id,
            };

            for addr in dirty_addrs {
                let rc = self.refcount_cache.get(&addr).copied().unwrap_or(0);
                let key = addr.to_le_bytes().to_vec();
                if rc >= 2 {
                    let val = rc.to_le_bytes().to_vec();
                    self.refcount_tree.insert_raw(dev, &mut ctx, key, val)
                        .map_err(|e| AllocatorError::Inconsistent {
                            addr,
                            detail: format!("refcount B-tree insert: {}", e),
                        })?;
                } else {
                    // rc < 2: remove from B-tree (implicit rc=1 or freed).
                    // Errors must propagate: a swallowed failure leaves an
                    // rc>=2 entry durable for a freed block — the next owner
                    // of that address inherits phantom sharing.
                    self.refcount_tree.delete_raw(dev, &mut ctx, &key)
                        .map_err(|e| AllocatorError::Inconsistent {
                            addr,
                            detail: format!("refcount B-tree delete: {}", e),
                        })?;
                }
                self.refcount_dirty.remove(&addr);
            }

            for (addr, entry) in csum {
                let key = addr.to_le_bytes().to_vec();
                match entry {
                    Some(crc) => {
                        self.checksum_tree.insert_raw(dev, &mut ctx, key, crc.to_le_bytes().to_vec())
                            .map_err(|e| AllocatorError::Inconsistent {
                                addr,
                                detail: format!("checksum B-tree insert: {}", e),
                            })?;
                    }
                    None => {
                        self.checksum_tree.delete_raw(dev, &mut ctx, &key)
                            .map_err(|e| AllocatorError::Inconsistent {
                                addr,
                                detail: format!("checksum B-tree delete: {}", e),
                            })?;
                    }
                }
                self.checksum_dirty.remove(&addr);
                // The tree now holds this entry, so the read-side mirror
                // must too — but only entries the tree actually accepted
                // may be mirrored, which is why this sits after the `?`.
                {
                    let cache = self.checksum_cache.get_mut().unwrap();
                    if cache.loaded {
                        match entry {
                            Some(crc) => { cache.map.insert(addr, crc); }
                            None => { cache.map.remove(&addr); }
                        }
                    }
                }
            }
        }

        // Second bitmap flush: persist any new allocations made by insert_raw
        // (B-tree node splits) or frees made by delete_raw during the loop above.
        self.bitmap.flush(dev)?;

        // CIB flush: persist chunk metadata after all bitmap changes are final.
        // Resync chunk free_counts from bitmap — insert_raw/delete_raw may have
        // allocated/freed bitmap blocks directly, bypassing spaceherd updates.
        // Skip if cib_start == 0 (no CIB region allocated — test or legacy image).
        if self.spaceherd.cib_start() != 0 {
            self.spaceherd.resync_from_bitmap(&self.bitmap);
            self.spaceherd.flush(dev).map_err(|e| AllocatorError::Inconsistent {
                addr: self.spaceherd.cib_start(),
                detail: format!("flush CIB: {}", e),
            })?;
        }

        // TRIM is NOT issued here. Enqueueing during flush let entries sit in
        // the device queue across a FAILED checkpoint; a later flush_trim then
        // punched addresses that had been reallocated in the meantime —
        // zeroing live blocks. `punch_trims()` (called by the checkpoint owner
        // AFTER a successful commit) filters against the bitmap at punch time.

        Ok(())
    }

    /// Get the root block address of the refcount B-tree.
    /// Used by the superblock to persist the tree root across checkpoints.
    pub fn refcount_tree_root(&self) -> BlockAddress {
        self.refcount_tree.root()
    }

    // ── Cache helpers ───────────────────────────────────────────────

    fn validate_addr(&self, addr: BlockAddress) -> Result<(), AllocatorError> {
        if addr >= self.bitmap.total_blocks() {
            return Err(AllocatorError::Inconsistent {
                addr,
                detail: format!("block address {} out of range (total: {})", addr, self.bitmap.total_blocks()),
            });
        }
        Ok(())
    }

    fn cache_get(&self, addr: BlockAddress) -> Result<u32, AllocatorError> {
        self.validate_addr(addr)?;
        if let Some(&rc) = self.refcount_cache.get(&addr) {
            Ok(rc)
        } else {
            // Default: 1 if bitmap says used, 0 if free.
            Ok(if self.bitmap.is_used(addr)? { 1 } else { 0 })
        }
    }

    fn cache_set(&mut self, addr: BlockAddress, value: u32) -> Result<(), AllocatorError> {
        self.validate_addr(addr)?;
        self.refcount_cache.insert(addr, value);
        self.refcount_dirty.insert(addr);
        Ok(())
    }

    fn cache_increment(&mut self, addr: BlockAddress) -> Result<u32, AllocatorError> {
        let current = self.cache_get(addr)?;
        if current == u32::MAX {
            return Err(AllocatorError::Inconsistent {
                addr,
                detail: "refcount would overflow u32".to_string(),
            });
        }
        let new_rc = current + 1;
        self.refcount_cache.insert(addr, new_rc);
        self.refcount_dirty.insert(addr);
        Ok(new_rc)
    }

    fn cache_decrement(&mut self, addr: BlockAddress) -> Result<u32, AllocatorError> {
        let current = self.cache_get(addr)?;
        if current == 0 {
            return Err(AllocatorError::Inconsistent {
                addr,
                detail: "refcount is already zero".to_string(),
            });
        }
        let new_rc = current - 1;
        self.refcount_cache.insert(addr, new_rc);
        self.refcount_dirty.insert(addr);
        Ok(new_rc)
    }

    // ── Public API (unchanged signatures) ───────────────────────────

    /// Allocate a new block. Returns the block address.
    /// Bitmap marks it used, refcount set to 1.
    /// Uses chunk-based allocation: selects the best chunk, then scans
    /// only that chunk's bitmap block.
    pub fn alloc(&mut self) -> Result<BlockAddress, AllocatorError> {
        // Try chunk-based allocation first.
        // Keep filling the chunk we are already in, and only look for the
        // emptiest one when it runs out. Re-picking on every call scattered
        // sequential allocations across chunks, which is what turned large
        // files into thousands of one-block extents.
        let candidate = self.current_chunk
            .filter(|&i| i < self.spaceherd.len() && self.spaceherd.chunk(i).free_count > 0)
            .or_else(|| self.spaceherd.best_chunk());

        if let Some(chunk_idx) = candidate {
            let chunk = *self.spaceherd.chunk(chunk_idx);
            if let Some(addr) = self.bitmap.alloc_in_chunk(
                chunk.addr,
                chunk.block_count as u64,
                chunk.alloc_hint,
            )? {
                self.cache_set(addr, 1)?;
                self.txn_blocks.insert(addr);
                self.spaceherd.update_free_count(chunk_idx, -1);
                let local_offset = (addr - chunk.addr) as u32;
                self.spaceherd.update_alloc_hint(chunk_idx, (local_offset + 1) % chunk.block_count);
                self.current_chunk = Some(chunk_idx);
                self.txn_allocated += 1;
                return Ok(addr);
            }
            // Free count said there was room and the bitmap disagreed; stop
            // trusting this chunk and fall through to the global scan.
            self.current_chunk = None;
        }
        // Fallback to global bitmap scan (should be rare).
        let addr = self.bitmap.alloc()?;
        let chunk_idx = self.spaceherd.chunk_of(addr);
        self.spaceherd.update_free_count(chunk_idx, -1);
        self.cache_set(addr, 1)?;
        self.txn_blocks.insert(addr);
        self.txn_allocated += 1;
        Ok(addr)
    }

    /// Stamp every node written from now on with this transaction id.
    /// Set from `sb.checkpoint_seq + 1` — the checkpoint this work will land in.
    pub fn set_transaction_id(&mut self, xid: u64) {
        self.txn_id = xid;
    }

    /// The transaction id nodes are being stamped with, or 0 for none.
    pub fn transaction_id(&self) -> u64 {
        self.txn_id
    }

    /// Mark a specific block as used — for fixed-layout regions (checkpoint
    /// ring, bitmap, CIB, CAB, refcount table) whose addresses are decided by
    /// the layout, not by the allocator.
    ///
    /// `alloc()` cannot do this job: it picks the emptiest chunk, so on an
    /// image with more than one chunk a "reserve N blocks" loop hands back
    /// addresses scattered across chunks and leaves the actual metadata region
    /// marked free — where it will later be handed out as data.
    pub fn reserve(&mut self, addr: BlockAddress) -> Result<(), AllocatorError> {
        self.bitmap.set_used(addr)?;
        let chunk_idx = self.spaceherd.chunk_of(addr);
        self.spaceherd.update_free_count(chunk_idx, -1);
        self.cache_set(addr, 1)?;
        self.txn_blocks.insert(addr);
        Ok(())
    }


    // ── Data checksums (out-of-band) ────────────────────────────────

    /// Attach a previously persisted checksum tree (from `sb.checksum_tree_root`).
    /// Call right after `load()`, like `load_cab`.
    pub fn set_checksum_tree_root(&mut self, root: BlockAddress) {
        if root != 0 && root != BLOCK_ADDR_INVALID {
            // Rebuilt, so everything the tree knows about itself has to be put
            // back. This used to hand over a bare tree, which silently dropped
            // the identity stamp on every node written after the first reload.
            self.checksum_tree = BTree::with_root(root)
                .typed(crate::btree::NodeType::Checksum).plain();
            // The tree was swapped out from under the read-side mirror.
            *self.checksum_cache.get_mut().unwrap() = ChecksumCache::default();
        }
    }

    /// Root of the checksum B-tree, for the superblock.
    pub fn checksum_tree_root(&self) -> BlockAddress {
        self.checksum_tree.root()
    }

    /// Record the CRC32C of the bytes stored at `addr`.
    pub fn record_checksum(&mut self, addr: BlockAddress, crc: u32) {
        self.checksum_dirty.insert(addr, Some(crc));
    }

    /// Drop any recorded checksum for `addr` (block rewritten while not
    /// sampled). The integrity level changes the effective sampling factor at
    /// runtime, so a block checksummed under factor 8 can later be rewritten
    /// in place under factor 64 — leaving the old CRC to fail every scrub.
    pub fn drop_checksum(&mut self, addr: BlockAddress) {
        self.checksum_dirty.insert(addr, None);
    }

    /// Look up the recorded checksum for `addr`, if any.
    ///
    /// Most blocks legitimately have no entry (sampling) — a miss is not an
    /// error, and after the mirror's first fill it does not cost a walk
    /// either.
    pub fn block_checksum(&self, dev: &BlockDevice, addr: BlockAddress) -> Option<u32> {
        if let Some(pending) = self.checksum_dirty.get(&addr) {
            return *pending;
        }
        if self.checksum_tree.is_empty() {
            return None;
        }
        {
            let cache = self.checksum_cache.read().unwrap();
            if cache.loaded {
                return cache.map.get(&addr).copied();
            }
        }
        let mut cache = self.checksum_cache.write().unwrap();
        if !cache.loaded {
            let mut map = HashMap::new();
            let walk = self.checksum_tree.for_each(dev, |k, v| {
                if k.len() >= 8 && v.len() >= 4 {
                    map.insert(
                        u64::from_le_bytes(k[..8].try_into().unwrap()),
                        u32::from_le_bytes([v[0], v[1], v[2], v[3]]),
                    );
                }
                true
            });
            match walk {
                Ok(()) => {
                    cache.map = map;
                    cache.loaded = true;
                }
                // A tree that cannot be walked reports nothing — the same
                // answer the old per-block search gave on error. `loaded`
                // stays false so the next lookup retries the walk rather
                // than trusting a partial mirror.
                Err(_) => return None,
            }
        }
        cache.map.get(&addr).copied()
    }

    /// Number of checksum changes waiting to be flushed (diagnostics/tests).
    pub fn pending_checksums(&self) -> usize {
        self.checksum_dirty.len()
    }

    /// Increment refcount of an allocated block (clone/snapshot).
    /// The block must already be allocated (refcount >= 1).
    /// Returns the new refcount.
    pub fn ref_block(&mut self, addr: BlockAddress) -> Result<u32, AllocatorError> {
        let current = self.cache_get(addr)?;
        if current == 0 {
            return Err(AllocatorError::NotAllocated { addr });
        }
        self.cache_increment(addr)
    }

    /// Decrement refcount. At rc→0 the block is *logically* freed:
    ///
    /// - Allocated in the CURRENT transaction (`txn_blocks`): no durable
    ///   checkpoint references it — release to the bitmap immediately.
    /// - Otherwise the last committed checkpoint still references it. The
    ///   bitmap bit stays SET until `end_transaction()` (called by
    ///   `checkpoint_commit` after the new slot is durable), so the block
    ///   cannot be reallocated and overwritten inside a window where a crash
    ///   would roll back to a checkpoint that reads it. A crash mid-window
    ///   leaves it as a used-but-unreachable orphan — a leak fsck can
    ///   reclaim, never corruption.
    ///
    /// Returns the new refcount (0 means logically freed).
    pub fn unref_block(&mut self, addr: BlockAddress) -> Result<u32, AllocatorError> {
        // The checkpoint ring is fixed layout, never a refcounted object.
        // Freeing one of its blocks hands it to the next allocation, which the
        // next checkpoint then overwrites — corruption that only surfaces much
        // later. Fail loudly at the source instead.
        //
        // Only applies to real images; unit-test allocators put the bitmap at
        // block 0 and legitimately hand out low addresses.
        if self.bitmap.start_addr() >= crate::checkpoint::CHECKPOINT_AREA_BLOCKS
            && addr < crate::checkpoint::CHECKPOINT_AREA_BLOCKS {
            return Err(AllocatorError::Inconsistent {
                addr,
                detail: "attempt to unref a checkpoint ring block".to_string(),
            });
        }
        let new_rc = self.cache_decrement(addr)?;
        if new_rc == 0 {
            self.checksum_dirty.insert(addr, None); // stale checksum must not outlive the block
            if self.txn_blocks.remove(&addr) {
                self.bitmap.set_free(addr)?;
                self.txn_released += 1;
                let chunk_idx = self.spaceherd.chunk_of(addr);
                self.spaceherd.update_free_count(chunk_idx, 1);
                self.refcount_cache.remove(&addr); // prevent zombie entries
                self.trim_queue.push(addr);
            } else {
                self.deferred_free.push(addr);
                // Pin rc at 0: the bitmap still says "used", so without this
                // entry the default derivation would resurrect the block as
                // rc=1 — allowing a double-unref or a spurious ref.
                self.refcount_cache.insert(addr, 0);
                self.refcount_dirty.insert(addr);
            }
        }
        Ok(new_rc)
    }

    /// Finish the transaction after a checkpoint commit is durable: release
    /// every deferred free to the bitmap and seal the txn block set.
    ///
    /// Called by `checkpoint_commit` — the just-committed checkpoint no longer
    /// references these blocks, so reuse is safe from this instant on. The
    /// bitmap bits become durable at the NEXT checkpoint; a crash before that
    /// re-marks them used (orphans — safe). Returns how many blocks were
    /// released so the caller can decide to persist the updated bitmap.
    pub fn end_transaction(&mut self) -> usize {
        // TWO-GENERATION RETENTION. Releasing this transaction's frees right
        // here made the PREVIOUS checkpoint a dangling pointer the instant this
        // one committed: its trees referenced blocks that were now free and
        // immediately reusable. The ring advertised 63 rollback targets and
        // exactly one of them was real — so a torn newest slot meant total
        // loss, with a "valid" older slot that recovered into garbage.
        //
        // Now a block freed in transaction N is released after commit N+1, so
        // checkpoint N-1 is genuinely readable: a torn newest slot costs one
        // checkpoint interval, not the filesystem. The price is that freed
        // space returns one commit later.
        let to_release = std::mem::take(&mut self.deferred_prev);
        self.deferred_prev = std::mem::take(&mut self.deferred_free);
        let released = to_release.len();
        for addr in to_release {
            match self.bitmap.set_free(addr) {
                Ok(()) => {
                    let chunk_idx = self.spaceherd.chunk_of(addr);
                    self.spaceherd.update_free_count(chunk_idx, 1);
                    self.trim_queue.push(addr);
                    self.txn_released += 1;
                }
                // Already free: force_free (repair) got there first. Harmless.
                Err(BitmapError::AlreadyFree { .. }) => {}
                Err(e) => log::warn!("end_transaction: free {}: {}", addr, e),
            }
            self.refcount_cache.remove(&addr);
            self.refcount_dirty.remove(&addr);
        }
        released
    }

    /// The commit-side entry to `end_transaction`: rotate the deferred
    /// generations at most ONCE per durable commit. Returns whether the
    /// allocator must be flushed before the commit goes on — true when this
    /// call released blocks, and also when an earlier attempt released blocks
    /// but failed before flushing them.
    ///
    /// Without the guard, a failed commit followed by a retry rotated twice:
    /// the retry released the blocks freed in the current transaction, which
    /// the last durable checkpoint still references, and the allocator could
    /// hand them to new data before anything newer was durable.
    pub fn begin_commit_rotation(&mut self) -> bool {
        if !self.rotation_pending {
            self.rotation_pending = true;
            if self.end_transaction() > 0 {
                self.rotation_needs_flush = true;
            }
        }
        self.rotation_needs_flush
    }

    /// The flush that followed `begin_commit_rotation` succeeded.
    pub fn rotation_flushed(&mut self) {
        self.rotation_needs_flush = false;
    }

    /// Release BOTH deferred generations. For a process that is about to exit:
    /// the retention protects a running session from a crash, and a one-shot
    /// command that finished successfully has nothing left to protect — while
    /// leaving the blocks pinned would strand them as orphans forever, since
    /// the next process starts with empty deferred lists and cannot know.
    pub fn release_all_deferred(&mut self) -> usize {
        let mut n = self.end_transaction();
        n += self.end_transaction();
        n
    }

    /// Seal the transaction after its checkpoint is durable: the blocks it
    /// allocated are now referenced by a committed checkpoint, so they can no
    /// longer be written in place.
    pub fn seal_transaction(&mut self) {
        self.txn_blocks.clear();
        // A commit is durable: the next one may rotate again.
        self.rotation_pending = false;
    }

    /// CRC32C over the whole bitmap as it currently stands in memory.
    /// Recorded in the superblock at each commit; checked at load.
    pub fn bitmap_digest(&self) -> u32 {
        self.bitmap.digest()
    }

    /// Compare the loaded bitmap against a recorded digest. `expected == 0`
    /// means the image predates the check.
    pub fn verify_bitmap(&self, expected: u32) -> Result<(), AllocatorError> {
        if expected == 0 {
            return Ok(());
        }
        let actual = self.bitmap.digest();
        if actual != expected {
            return Err(AllocatorError::Inconsistent {
                addr: self.bitmap.start_addr(),
                detail: format!(
                    "bitmap does not match the committed checkpoint \
                     (recorded {:#010x}, found {:#010x}) — a torn or damaged \
                     bitmap block; run fsck --repair",
                    expected, actual),
            });
        }
        Ok(())
    }

    /// Deferred frees waiting for the next commit (diagnostics / pressure).
    pub fn deferred_len(&self) -> usize {
        self.deferred_free.len() + self.deferred_prev.len()
    }

    /// Conservative seal after a commit attempt that MAY have made a new
    /// slot durable (failure after write_slot): blocks allocated this txn
    /// might now be referenced by a durable checkpoint, so they must not be
    /// written in place any more. Deferred frees stay pinned — the commit is
    /// unconfirmed, so releasing them would be unsound.
    pub fn abort_transaction(&mut self) {
        self.txn_blocks.clear();
    }

    /// Punch holes for freed blocks — call ONLY after a successful commit.
    ///
    /// The still-free filter runs HERE, at punch time: a block freed earlier
    /// and reallocated since (by anyone, through any path) is skipped.
    /// Punching is a space optimization for the backing file; failures are
    /// returned but the queue is drained either way (a missed punch only
    /// means unreclaimed host space, never corruption).
    pub fn punch_trims(&mut self, dev: &mut BlockDevice) -> Result<(), AllocatorError> {
        if self.trim_queue.is_empty() {
            return Ok(());
        }
        self.trim_queue.sort_unstable();
        self.trim_queue.dedup();
        let still_free: Vec<BlockAddress> = self.trim_queue.iter()
            .copied()
            .filter(|addr| self.bitmap.is_free(*addr).unwrap_or(false))
            .collect();
        self.trim_queue.clear();
        if still_free.is_empty() {
            return Ok(());
        }
        let mut start = still_free[0];
        let mut count: u64 = 1;
        for &addr in &still_free[1..] {
            if addr == start + count {
                count += 1;
            } else {
                dev.queue_trim(start, count);
                start = addr;
                count = 1;
            }
        }
        dev.queue_trim(start, count);
        dev.flush_trim().map_err(AllocatorError::BlockIo)
    }

    /// Check if a block is shared (refcount > 1).
    /// Used to decide whether CoW is needed before writing.
    pub fn is_shared(&self, addr: BlockAddress) -> Result<bool, AllocatorError> {
        Ok(self.cache_get(addr)? > 1)
    }

    /// Get the refcount for a block.
    pub fn refcount(&self, addr: BlockAddress) -> Result<u32, AllocatorError> {
        self.cache_get(addr)
    }

    /// Number of free blocks available for allocation.
    pub fn free_count(&self) -> u64 {
        self.bitmap.free_count()
    }

    /// Pre-check that at least `count` blocks are available.
    ///
    /// Use this before starting a multi-step mutation to guarantee that
    /// subsequent allocations will not fail mid-operation. This prevents
    /// partial state from ENOSPC errors during compound operations like
    /// write_at (extend + CoW + B-tree updates).
    ///
    /// In a single-threaded FUSE model (global mutex), the check is
    /// race-free: no other thread can allocate between check and use.
    pub fn ensure_available(&self, count: u64) -> Result<(), AllocatorError> {
        if self.free_count() < count + self.txn_reserve() + self.other_reserves {
            return Err(AllocatorError::OutOfSpace);
        }
        Ok(())
    }

    /// Net blocks this transaction consumed: allocated minus released. Applied
    /// to the volume's `used_blocks` at commit and reset there.
    pub fn take_usage_delta(&mut self) -> i64 {
        let d = self.txn_allocated as i64 - self.txn_released as i64;
        self.txn_allocated = 0;
        self.txn_released = 0;
        d
    }

    /// Space set aside for volumes other than the one allocating. Set at mount
    /// from the volume catalog; the allocator refuses to hand it out.
    pub fn set_other_reserves(&mut self, blocks: u64) {
        self.other_reserves = blocks;
    }

    /// Like `ensure_available`, but WITHOUT the transaction reserve — for
    /// operations that free space (unlink, rmdir, truncate-shrink). Deferred
    /// frees return to the pool only at commit, so freeing ops must be able
    /// to dip into the reserve or a full volume could never delete anything.
    pub fn ensure_available_for_free(&self, count: u64) -> Result<(), AllocatorError> {
        if self.free_count() < count {
            return Err(AllocatorError::OutOfSpace);
        }
        Ok(())
    }

    /// Blocks held back from normal allocations so the commit machinery
    /// (omap CoW, refcount/checksum tree relocation) always has room to run.
    /// Without this, a full disk wedges permanently: deletes defer their
    /// frees, the draining commit needs allocations, and neither can proceed.
    /// Scaled down for tiny (test) images.
    fn txn_reserve(&self) -> u64 {
        (self.bitmap.total_blocks() / 64).min(128)
    }

    /// Total blocks managed.
    pub fn total_blocks(&self) -> u64 {
        self.bitmap.total_blocks()
    }

    /// Check if a block is marked as used in the bitmap.
    /// Used by crash recovery to find orphaned blocks.
    pub fn is_used(&self, addr: BlockAddress) -> Result<bool, AllocatorError> {
        Ok(self.bitmap.is_used(addr)?)
    }

    /// Force-free a block unconditionally: set refcount to 0 and mark free.
    /// Used ONLY during orphan recovery — bypasses normal lifecycle checks.
    /// The block must already be marked as used.
    pub fn force_free(&mut self, addr: BlockAddress) -> Result<(), AllocatorError> {
        self.cache_set(addr, 0)?;
        self.bitmap.set_free(addr)?;
        self.txn_released += 1;
        let chunk_idx = self.spaceherd.chunk_of(addr);
        self.spaceherd.update_free_count(chunk_idx, 1);
        self.txn_blocks.remove(&addr);
        self.refcount_cache.remove(&addr); // cleanup
        self.checksum_dirty.insert(addr, None);
        self.trim_queue.push(addr);
        Ok(())
    }

    /// Set refcount for a block to an explicit value.
    /// Used by fsck --repair to correct refcount mismatches.
    pub fn set_refcount(&mut self, addr: BlockAddress, rc: u32) -> Result<(), AllocatorError> {
        self.cache_set(addr, rc)?;
        Ok(())
    }

    /// Check if a block was allocated in the current transaction
    /// (since last checkpoint). Such blocks can be safely written
    /// in-place by always_cow trees — no previous checkpoint references them.
    pub fn is_txn_block(&self, addr: BlockAddress) -> bool {
        self.txn_blocks.contains(&addr)
    }

    /// Number of dirty refcount entries pending B-tree sync.
    /// Returns 0 after a successful flush().
    pub fn dirty_count(&self) -> usize {
        self.refcount_dirty.len()
    }

    /// Number of entries in the sparse refcount cache.
    /// Only blocks with non-default refcounts are stored.
    pub fn cache_entries(&self) -> usize {
        self.refcount_cache.len()
    }

    /// Clear the transaction block set. Called after checkpoint commit.
    pub fn clear_txn(&mut self) {
        self.txn_blocks.clear();
    }

    /// Access the space herd (for fsck CIB verification).
    pub fn spaceherd(&self) -> &SpaceHerd {
        &self.spaceherd
    }

    /// Number of blocks pending TRIM notification.
    pub fn trim_queue_len(&self) -> usize {
        self.trim_queue.len()
    }

    /// Check if a block is free in the bitmap. Used by offline trim tool.
    pub fn is_free(&self, addr: BlockAddress) -> Result<bool, AllocatorError> {
        Ok(self.bitmap.is_free(addr)?)
    }

    /// Load CAB (CIB Address Block) from disk into the SpaceHerd.
    /// Called after `Allocator::load()` when `sb.cab_start != 0`.
    pub fn load_cab(
        &mut self,
        dev: &mut BlockDevice,
        cab_start: BlockAddress,
        cab_block_count: u64,
    ) -> Result<(), AllocatorError> {
        self.spaceherd.load_cab(dev, cab_start, cab_block_count)
            .map_err(|e| AllocatorError::Inconsistent {
                addr: cab_start,
                detail: format!("load CAB: {}", e),
            })
    }

    /// Set up CAB for a freshly formatted volume.
    /// Called during format when `cib_block_count > CAB_THRESHOLD`.
    pub fn setup_cab(&mut self, cab_start: BlockAddress, cab_block_count: u64) {
        self.spaceherd.setup_cab(cab_start, cab_block_count);
    }

    /// Number of chunks reserved as the metadata zone (first ~512 MB).
    /// B-tree node allocations prefer these chunks to keep metadata
    /// clustered near the front of the volume.
    const METADATA_ZONE_CHUNKS: usize = 4;

    /// Allocate a block in the metadata zone (first few chunks).
    ///
    /// Used for B-tree node allocations so that metadata stays clustered
    /// near the front of the volume, separate from file data.
    ///
    /// Strategy:
    /// 1. Scan the first `METADATA_ZONE_CHUNKS` chunks for one with free space.
    /// 2. Allocate from the best (most-free) metadata-zone chunk.
    /// 3. If no metadata-zone chunk has space, fall back to `alloc()`.
    pub fn alloc_metadata(&mut self) -> Result<BlockAddress, AllocatorError> {
        let zone_end = Self::METADATA_ZONE_CHUNKS.min(self.spaceherd.len());
        let mut best_idx: Option<usize> = None;
        let mut best_free = 0u32;

        for i in 0..zone_end {
            let chunk = self.spaceherd.chunk(i);
            if chunk.free_count > best_free {
                best_free = chunk.free_count;
                best_idx = Some(i);
            }
        }

        if let Some(chunk_idx) = best_idx {
            let chunk = *self.spaceherd.chunk(chunk_idx);
            if let Some(addr) = self.bitmap.alloc_in_chunk(
                chunk.addr,
                chunk.block_count as u64,
                chunk.alloc_hint,
            )? {
                self.cache_set(addr, 1)?;
                self.txn_blocks.insert(addr);
                self.spaceherd.update_free_count(chunk_idx, -1);
                let local_offset = (addr - chunk.addr) as u32;
                self.spaceherd.update_alloc_hint(chunk_idx, (local_offset + 1) % chunk.block_count);
                return Ok(addr);
            }
        }
        // Metadata zone full — fall back to global best-chunk allocation.
        self.alloc()
    }

    /// Allocate a block near `hint`, preferring the same chunk.
    ///
    /// Used to improve file data locality: when extending a file, pass the
    /// last extent's block address as `hint` so the new block lands in the
    /// same 128 MB chunk (or nearby).
    ///
    /// Strategy:
    /// 1. Determine the chunk containing `hint`.
    /// 2. If that chunk has free space, allocate within it.
    /// 3. Otherwise fall back to the normal best-chunk `alloc()`.
    pub fn alloc_near(&mut self, hint: BlockAddress) -> Result<BlockAddress, AllocatorError> {
        // Clamp hint to valid range. An empty bitmap has no chunk to prefer,
        // and `total_blocks() - 1` would underflow into an out-of-bounds index.
        if self.bitmap.total_blocks() == 0 {
            return self.alloc();
        }
        let clamped = hint.min(self.bitmap.total_blocks() - 1);
        let chunk_idx = self.spaceherd.chunk_of(clamped);
        if chunk_idx >= self.spaceherd.len() {
            return self.alloc();
        }
        let chunk = *self.spaceherd.chunk(chunk_idx);

        // block_count == 0 comes only from a corrupt CIB entry; it would make
        // the `% chunk.block_count` below a divide-by-zero.
        if chunk.free_count > 0 && chunk.block_count > 0 && chunk.addr <= clamped {
            // Prefer scanning from just after the hint for locality.
            let local_hint = ((clamped - chunk.addr) as u32 + 1) % chunk.block_count;
            if let Some(addr) = self.bitmap.alloc_in_chunk(
                chunk.addr,
                chunk.block_count as u64,
                local_hint,
            )? {
                self.cache_set(addr, 1)?;
                self.txn_blocks.insert(addr);
                self.spaceherd.update_free_count(chunk_idx, -1);
                let local_offset = (addr - chunk.addr) as u32;
                self.spaceherd.update_alloc_hint(chunk_idx, (local_offset + 1) % chunk.block_count);
                return Ok(addr);
            }
        }
        // Preferred chunk full — fall back to global best-chunk allocation.
        self.alloc()
    }

    /// Allocate a contiguous run of `count` blocks.
    /// Returns Vec of (start_addr, run_length) pairs — ideally a single pair.
    /// Strategy: try full contiguous run first, then halve, then fall back
    /// to single-block allocation. This keeps extent counts low for large files.
    pub fn alloc_run(&mut self, count: u64) -> Result<Vec<(BlockAddress, u64)>, AllocatorError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        if self.free_count() < count {
            return Err(AllocatorError::OutOfSpace);
        }

        let mut result: Vec<(BlockAddress, u64)> = Vec::new();
        let mut remaining = count;

        // Try chunk-based contiguous allocation first.
        while remaining > 1 {
            let try_size = remaining;
            // Find a chunk with enough free space for the full run.
            if let Some(chunk_idx) = self.spaceherd.chunk_for_contiguous(try_size) {
                let chunk = *self.spaceherd.chunk(chunk_idx);
                if let Some(start) = self.bitmap.alloc_contiguous_in_chunk(
                    chunk.addr, chunk.block_count as u64, try_size,
                )? {
                    for i in 0..try_size {
                        self.cache_set(start + i, 1)?;
                        self.txn_blocks.insert(start + i);
                    }
                    self.spaceherd.update_free_count(chunk_idx, -(try_size as i64));
                    result.push((start, try_size));
                    remaining = 0;
                    continue;
                }
            }
            // Try half within a chunk.
            let half = try_size / 2;
            if half > 1 {
                if let Some(chunk_idx) = self.spaceherd.chunk_for_contiguous(half) {
                    let chunk = *self.spaceherd.chunk(chunk_idx);
                    if let Some(start) = self.bitmap.alloc_contiguous_in_chunk(
                        chunk.addr, chunk.block_count as u64, half,
                    )? {
                        for i in 0..half {
                            self.cache_set(start + i, 1)?;
                            self.txn_blocks.insert(start + i);
                        }
                        self.spaceherd.update_free_count(chunk_idx, -(half as i64));
                        result.push((start, half));
                        remaining -= half;
                        continue;
                    }
                }
            }
            // No chunk has enough contiguous space — fall through to single-block.
            break;
        }

        // Fall back to single-block allocation for the rest.
        while remaining > 0 {
            let addr = self.alloc()?;
            if let Some(last) = result.last_mut() {
                if last.0 + last.1 == addr {
                    last.1 += 1;
                    remaining -= 1;
                    continue;
                }
            }
            result.push((addr, 1));
            remaining -= 1;
        }

        Ok(result)
    }

    /// Allocate a contiguous run of `count` blocks near `hint`.
    ///
    /// Like `alloc_run` but prefers the chunk containing `hint` for locality.
    /// Falls back to `alloc_run` if the preferred chunk can't satisfy the request.
    ///
    /// Used when extending a file: pass the last extent's block address as `hint`
    /// so new blocks land in the same 128 MB neighborhood.
    pub fn alloc_run_near(&mut self, count: u64, hint: BlockAddress) -> Result<Vec<(BlockAddress, u64)>, AllocatorError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        if self.free_count() < count {
            return Err(AllocatorError::OutOfSpace);
        }

        // Determine the preferred chunk from the hint.
        let clamped = if hint >= self.bitmap.total_blocks() {
            self.bitmap.total_blocks() - 1
        } else {
            hint
        };
        let pref_idx = self.spaceherd.chunk_of(clamped);
        let pref_chunk = *self.spaceherd.chunk(pref_idx);

        // Try contiguous allocation in the preferred chunk first.
        if pref_chunk.free_count >= count as u32 {
            if let Some(start) = self.bitmap.alloc_contiguous_in_chunk(
                pref_chunk.addr, pref_chunk.block_count as u64, count,
            )? {
                for i in 0..count {
                    self.cache_set(start + i, 1)?;
                    self.txn_blocks.insert(start + i);
                }
                self.spaceherd.update_free_count(pref_idx, -(count as i64));
                return Ok(vec![(start, count)]);
            }
        }

        // Preferred chunk can't give us a contiguous run — fall back.
        // But still try single-block alloc_near for the tail.
        let mut result: Vec<(BlockAddress, u64)> = Vec::new();
        let mut remaining = count;

        // Try chunk-based contiguous allocation (any chunk).
        while remaining > 1 {
            let try_size = remaining;
            if let Some(chunk_idx) = self.spaceherd.chunk_for_contiguous(try_size) {
                let chunk = *self.spaceherd.chunk(chunk_idx);
                if let Some(start) = self.bitmap.alloc_contiguous_in_chunk(
                    chunk.addr, chunk.block_count as u64, try_size,
                )? {
                    for i in 0..try_size {
                        self.cache_set(start + i, 1)?;
                        self.txn_blocks.insert(start + i);
                    }
                    self.spaceherd.update_free_count(chunk_idx, -(try_size as i64));
                    result.push((start, try_size));
                    remaining = 0;
                    continue;
                }
            }
            let half = try_size / 2;
            if half > 1 {
                if let Some(chunk_idx) = self.spaceherd.chunk_for_contiguous(half) {
                    let chunk = *self.spaceherd.chunk(chunk_idx);
                    if let Some(start) = self.bitmap.alloc_contiguous_in_chunk(
                        chunk.addr, chunk.block_count as u64, half,
                    )? {
                        for i in 0..half {
                            self.cache_set(start + i, 1)?;
                            self.txn_blocks.insert(start + i);
                        }
                        self.spaceherd.update_free_count(chunk_idx, -(half as i64));
                        result.push((start, half));
                        remaining -= half;
                        continue;
                    }
                }
            }
            break;
        }

        // Single-block fallback uses alloc_near for locality.
        while remaining > 0 {
            let addr = self.alloc_near(hint)?;
            if let Some(last) = result.last_mut() {
                if last.0 + last.1 == addr {
                    last.1 += 1;
                    remaining -= 1;
                    continue;
                }
            }
            result.push((addr, 1));
            remaining -= 1;
        }

        Ok(result)
    }
}

#[cfg(test)]
#[path = "allocator_test.rs"]
mod tests;
