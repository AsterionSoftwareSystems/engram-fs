//! Session state and mount-independent engine logic moved out of the old
//! `fuse_fs.rs` monolith (t-2149 stage B): `EngramFs`'s FsState/committer/
//! online-fsck/online-defrag machinery, the image lock file protocol, and
//! auto-snapshot helpers. The fuser-specific glue (the `impl Filesystem`
//! block, `inode_to_attr`, mount entry points) lives in the `engram-fs`
//! frontend crate instead.

use std::collections::{HashMap, VecDeque};
#[cfg(test)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, UNIX_EPOCH};

use log::{debug, error, info, warn};

use crate::allocator::Allocator;
use crate::block::{BlockAddress, BlockDevice};
use crate::checkpoint;
use crate::inode::{Inode, InodeId};
use crate::integrity::IntegrityState;
use crate::omap::ObjectMap;
use crate::snapshot::{SnapshotCatalog, snapshot_create, snapshot_delete};
use crate::superblock::Superblock;
use crate::volume::{Volume, VolumeCatalog, VolumeError};

// ── Constants ───────────────────────────────────────────────────────

/// Minimum interval between auto-snapshots (nanoseconds).
/// If the last auto-snapshot was created less than this ago, skip creating a new one on mount.
const AUTO_SNAPSHOT_MIN_INTERVAL_NS: u64 = 3600 * 1_000_000_000; // 1 hour

/// Default maximum number of auto-snapshots to keep per volume.
/// Oldest auto-snapshots exceeding this limit are pruned on mount.
pub const DEFAULT_MAX_AUTO_SNAPSHOTS: usize = 10;

/// Parse defrag command string from `engram.defrag_trigger` value.
/// Accepts: "analyze", "run", "run --threshold N".
/// Returns (threshold, analyze_only).
pub fn parse_defrag_command(cmd: &str) -> (usize, bool) {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    match parts.first().copied() {
        Some("analyze") => (2, true),
        Some("run") => {
            let mut threshold = 2usize;
            if parts.len() >= 3 && parts[1] == "--threshold" {
                threshold = parts[2].parse().unwrap_or(2);
            }
            (threshold, false)
        }
        _ => (2, false), // default: run with threshold 2
    }
}

/// Parse fsck command string from `engram.fsck_trigger` value.
/// Accepts: "verify", "verify --scrub".
/// Returns `include_scrub: bool`.
pub fn parse_fsck_command(cmd: &str) -> bool {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    match parts.first().copied() {
        Some("verify") => parts.contains(&"--scrub"),
        _ => false, // default: verify without scrub
    }
}

// ── Inode LRU cache ─────────────────────────────────────────────────

/// Default capacity for the inode cache.
const INODE_CACHE_CAPACITY: usize = 1024;

/// Simple LRU cache mapping InodeId → Inode. Lives inside FsState
/// (protected by the existing RwLock) — no extra locking needed.
/// Every write op that modifies an inode must call `invalidate(id)`.
pub struct InodeCache {
    map: HashMap<InodeId, Inode>,
    order: VecDeque<InodeId>,
    capacity: usize,
}

impl InodeCache {
    pub fn new(capacity: usize) -> Self {
        InodeCache {
            map: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Get a cached inode (cloned). Moves it to front (most recent).
    pub fn get(&mut self, id: InodeId) -> Option<Inode> {
        if self.map.contains_key(&id) {
            self.order.retain(|&x| x != id);
            self.order.push_front(id);
            Some(self.map[&id].clone())
        } else {
            None
        }
    }

    /// Insert or update a cached inode. Evicts LRU if at capacity.
    pub fn put(&mut self, id: InodeId, inode: Inode) {
        if self.map.contains_key(&id) {
            self.order.retain(|&x| x != id);
        } else if self.map.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_back() {
                self.map.remove(&evicted);
            }
        }
        self.map.insert(id, inode);
        self.order.push_front(id);
    }

    /// Remove a single entry (invalidation after mutation).
    pub fn invalidate(&mut self, id: InodeId) {
        if self.map.remove(&id).is_some() {
            self.order.retain(|&x| x != id);
        }
    }

    /// Remove all entries.
    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

// ── Filesystem state ────────────────────────────────────────────────

pub struct FsState {
    pub dev: BlockDevice,
    pub alloc: Allocator,
    pub vol: Volume,
    pub omap: ObjectMap,
    pub sb: Superblock,
    pub integrity: IntegrityState,
    /// Cached volume catalog root for checkpoint sync. 0 = legacy single-volume.
    pub volume_catalog_root: BlockAddress,
    /// Sum of reserve_blocks for all volumes *other* than the mounted one.
    /// Used for container-level reserve enforcement: available = free - other_reserves.
    pub other_reserves_sum: u64,
    /// Container-level omap for snapshot catalog and volume catalog B-trees.
    pub container_omap: ObjectMap,
    /// LRU cache for frequently accessed inodes.
    pub inode_cache: InodeCache,
}

impl FsState {
    /// Get an inode, checking the LRU cache first. On miss, reads from B-tree and caches.
    pub fn get_inode_cached(&mut self, ino: InodeId) -> Result<Inode, VolumeError> {
        if let Some(inode) = self.inode_cache.get(ino) {
            return Ok(inode);
        }
        let inode = self.vol.get_inode_with_omap(&self.dev, &self.omap, ino)?;
        self.inode_cache.put(ino, inode.clone());
        Ok(inode)
    }

    /// Flush allocator + commit checkpoint.
    /// Called after metadata mutations for immediate durability.
    /// Deferred frees only return to the pool when a commit lands. A long
    /// non-paranoid session that deletes heavily could pin gigabytes until
    /// the next fsync — commit early once the backlog passes ~32 MB.
    pub fn maybe_checkpoint_for_pressure(&mut self) {
        // ponytail: fixed threshold; make it a mount option if workloads differ.
        const DEFERRED_PRESSURE: usize = 8192;
        if self.alloc.deferred_len() >= DEFERRED_PRESSURE {
            if let Err(e) = self.checkpoint() {
                warn!("deferred-free pressure checkpoint failed: {}", e);
            }
        }
    }

    pub fn checkpoint(&mut self) -> Result<(), String> {
        self.checkpoint_inner(false)
    }

    /// The last checkpoint of the session, at unmount.
    ///
    /// Every other commit retains two generations of freed blocks so a torn
    /// newest slot costs one interval instead of the image. That retention
    /// lives in memory: once this process exits, nothing will ever release
    /// those blocks, and they stay allocated and unreachable forever. Clean
    /// mount/unmount cycles were leaking a handful of blocks each and leaving
    /// fsck reporting ERRORS DETECTED on a healthy filesystem — which is how
    /// operators learn to ignore fsck. The final commit releases them, exactly
    /// as a one-shot CLI command does.
    pub fn checkpoint_final(&mut self) -> Result<(), String> {
        self.checkpoint_inner(true)
    }

    fn checkpoint_inner(&mut self, release: bool) -> Result<(), String> {
        self.vol.sync_record();
        // Flush buffered omap mutations to B-tree before checkpoint.
        // Omap is volume-level metadata → written with encryption active.
        self.omap.flush(&mut self.dev, &mut self.alloc)
            .map_err(|e| format!("flush omap: {}", e))?;

        // Update volume record with current omap state.
        self.vol.record.omap_root = self.omap.root();
        self.vol.record.next_oid = self.omap.next_oid();

        // An ordinary write barrier: get the volume's own work durable before
        // the checkpoint that will claim it is. It used to be load-bearing for
        // confidentiality too — everything still dirty when the key came off
        // went to the platter in the clear — which is not a job a barrier can
        // hold. `flush_dirty_locked` refuses that write outright now.
        self.dev.sync()
            .map_err(|e| format!("sync encrypted data: {}", e))?;

        // The container structures written below say for themselves that they
        // are stored in the clear, so the key stays installed. Suspending it
        // here used to be how they got that way — and it painted every other
        // dirty block above the boundary plaintext along with them.
        Self::checkpoint_body(
            &mut self.dev, &mut self.alloc, &mut self.vol, &self.omap,
            &mut self.container_omap, &mut self.sb, &mut self.volume_catalog_root,
            &self.integrity, release,
        )?;

        // TRIM: punch holes for freed blocks. This MUST come after the commit:
        // until the new slot is durable, the previous checkpoint (the recovery
        // target) still references these blocks. punch_trims re-checks the
        // bitmap at punch time so reallocated addresses are never zeroed.
        self.alloc.punch_trims(&mut self.dev)
            .map_err(|e| format!("punch trims: {}", e))?;

        Ok(())
    }

    /// Everything between VEK take and VEK restore — factored out so the key
    /// is restored regardless of which step fails.
    #[allow(clippy::too_many_arguments)]
    fn checkpoint_body(
        dev: &mut BlockDevice,
        alloc: &mut Allocator,
        vol: &mut Volume,
        omap: &ObjectMap,
        container_omap: &mut ObjectMap,
        sb: &mut Superblock,
        volume_catalog_root: &mut u64,
        integrity: &IntegrityState,
        release: bool,
    ) -> Result<(), String> {
        // Sync volume catalog if multi-volume mode. MUST happen before the
        // container omap flush: catalog.update() mutates the container omap
        // (new root → new OID mapping). Flushing first would persist a
        // superblock pointing at an OID the on-disk omap does not have.
        if *volume_catalog_root != 0 {
            let mut catalog = VolumeCatalog::with_root(*volume_catalog_root);
            catalog.update(dev, alloc, container_omap, &vol.record)
                .map_err(|e| format!("update volume catalog: {}", e))?;
            *volume_catalog_root = catalog.root();
            sb.volume_catalog_root = *volume_catalog_root;
        }

        // Flush container omap (routes snapshot catalog + volume catalog B-trees).
        container_omap.flush(dev, alloc)
            .map_err(|e| format!("flush container omap: {}", e))?;
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();

        // Legacy single-volume fields (always synced for backward compat).
        sb.volume_root = vol.inode_tree_root();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        // Persist integrity escalation level so it survives remount.
        sb.integrity_level = integrity.level_u8();

        alloc.flush(dev)
            .map_err(|e| format!("flush allocator: {}", e))?;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        // Root double-checksums are refreshed inside checkpoint_commit.
        if release {
            checkpoint::checkpoint_commit(dev, sb, alloc)
        } else {
            checkpoint::checkpoint_commit_retaining(dev, sb, alloc)
        }.map_err(|e| format!("checkpoint: {}", e))?;
        Ok(())
    }
}

/// Resolve a catalog root OID to its physical block through the container omap.
/// Returns 0 when there is no catalog or the OID does not resolve — the caller
/// then stores a 0 checksum, which readers skip.
pub(crate) fn resolve_catalog_root(
    dev: &BlockDevice,
    container_omap: &ObjectMap,
    oid: u64,
) -> u64 {
    if oid == 0 || oid == crate::block::BLOCK_ADDR_INVALID {
        return 0;
    }
    container_omap.lookup(dev, oid).unwrap_or(0)
}

// ── Lock file helpers ──────────────────────────────────────────────


/// Refuse to mutate an image that a live mount holds.
///
/// Every offline command that writes must call this: the FUSE mount owns the
/// allocator and the checkpoint ring, so a second writer produces guaranteed
/// corruption (two allocators handing out the same blocks). Returns the PID
/// of the holder when refused.
pub fn ensure_not_mounted(image_path: &str) -> Result<(), String> {
    // The shared protocol (crate::imagelock): held means the flock is taken,
    // or an older build's live PID or fresh empty file. An empty file used to
    // read as "stale" here, so an offline writer could start while a mount
    // was still publishing its lock.
    match crate::imagelock::probe(image_path) {
        crate::imagelock::Probe::Held(pid) => Err(format!(
            "image is mounted read-write by {} — offline changes would corrupt it. \
             Unmount first (fusermount3 -u <mountpoint>), or use the online interface.",
            if pid == 0 { "another process".to_string() } else { format!("PID {}", pid) })),
        _ => Ok(()),
    }
}

/// Path for the image lock file: `<image>.lock`.
#[cfg(test)]
fn lock_file_path(image_path: &str) -> PathBuf {
    crate::imagelock::lock_path(image_path)
}

/// Acquire the exclusive image lock for a read-write mount.
#[cfg(test)]
fn acquire_lock_file(image_path: &str) -> Result<crate::imagelock::ImageLock, String> {
    acquire_lock_file_detecting_crash(image_path).map(|(l, _)| l)
}

/// As `acquire_lock_file`, and also reports whether the previous session ended
/// without unmounting. A lock file left behind by a process that no longer
/// exists is exactly that evidence, and it costs nothing to read — the
/// alternative is scanning the whole bitmap at every mount to find out.
///
/// The protocol is shared with engramctl (crate::imagelock, t-2153): the
/// lock is a held flock, so taking over a dead holder's file cannot race,
/// and a lock still being published is never mistaken for a stale one.
pub fn acquire_lock_file_detecting_crash(image_path: &str)
    -> Result<(crate::imagelock::ImageLock, bool), String>
{
    use crate::imagelock::{acquire, lock_path, AcquireError};
    let path = lock_path(image_path);
    match acquire(image_path) {
        Ok((lock, stale)) => {
            if let Some(pid) = stale {
                // The last session never reached its unmount checkpoint.
                warn!("took over stale lock file {:?} (PID {} no longer running)", path, pid);
            }
            info!("acquired lock file {:?} (PID {})", path, std::process::id());
            Ok((lock, stale.is_some()))
        }
        Err(AcquireError::Busy(pid)) => Err(format!(
            "image is already mounted read-write by {} (lock file: {:?}). \
             Use `fusermount3 -u` to unmount first.",
            if pid == 0 { "another process".to_string() } else { format!("PID {}", pid) }, path)),
        Err(e @ AcquireError::StaleNoFlock(..)) => Err(e.to_string()),
        Err(AcquireError::Io(e)) => Err(format!("create lock file {:?}: {}", path, e)),
    }
}

/// Release the lock (best-effort: the file is removed, then the flock drops).
pub fn release_lock_file(lock: crate::imagelock::ImageLock) {
    let path = lock.path().to_path_buf();
    lock.release();
    info!("released lock file {:?}", path);
}

/// FUSE filesystem backed by an ENGRAM-fs container.
///
// ── Online defrag state ─────────────────────────────────────────────

/// Status of the online defragmentation engine.
#[derive(Debug, Clone)]
pub enum DefragStatus {
    Idle,
    Analyzing,
    Running { files_done: u64, files_total: u64 },
    Complete(String),
    Error(String),
}

impl std::fmt::Display for DefragStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DefragStatus::Idle => write!(f, "idle"),
            DefragStatus::Analyzing => write!(f, "analyzing"),
            DefragStatus::Running { files_done, files_total } =>
                write!(f, "running {}/{}", files_done, files_total),
            DefragStatus::Complete(msg) => write!(f, "complete: {}", msg),
            DefragStatus::Error(msg) => write!(f, "error: {}", msg),
        }
    }
}

/// Status of the online fsck engine.
#[derive(Debug, Clone)]
pub enum OnlineFsckStatus {
    Idle,
    Snapshotting,
    Verifying { phase: &'static str },
    Scrubbing,
    Complete(String),
    Error(String),
}

impl std::fmt::Display for OnlineFsckStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OnlineFsckStatus::Idle => write!(f, "idle"),
            OnlineFsckStatus::Snapshotting => write!(f, "snapshotting"),
            OnlineFsckStatus::Verifying { phase } => write!(f, "verifying {}", phase),
            OnlineFsckStatus::Scrubbing => write!(f, "scrubbing"),
            OnlineFsckStatus::Complete(msg) => write!(f, "complete: {}", msg),
            OnlineFsckStatus::Error(msg) => write!(f, "error: {}", msg),
        }
    }
}

/// Read-only FUSE ops acquire a read lock (concurrent).
/// Write ops acquire a write lock (exclusive).

/// How often the background committer makes a mount's work durable.
///
/// Without it the only checkpoints are fsync, the paranoid path, and unmount:
/// a machine that loses power mid-session loses EVERYTHING written since the
/// last fsync — for a workload that never calls fsync (cp, tar, make), that is
/// the entire session. ext4 commits every 5s by default; matching that bounds
/// the loss to seconds instead of hours.
pub const COMMIT_INTERVAL_SECS: u64 = 5;

/// Spawn the background committer. Returns a handle that stops it on drop.
///
/// It takes the write lock only when there is something to commit, and skips
/// silently while another thread holds it — a periodic commit must never
/// contend with foreground I/O.
fn spawn_committer(
    state: Arc<RwLock<FsState>>,
    mutations: Arc<AtomicU64>,
    interval_secs: u64,
) -> CommitterHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name("engram-commit".to_string())
        .spawn(move || {
            let tick = std::time::Duration::from_millis(250);
            let period = std::time::Duration::from_secs(interval_secs);
            // A burst of writes that stops is the common shape: an application
            // finishes, calls syncfs(2) — which FUSE cannot deliver to us — and
            // believes it is safe. Committing as soon as the writes go quiet
            // shrinks that lie from the full interval to about a tick, without
            // committing mid-burst or on an idle mount.
            let quiet = std::time::Duration::from_secs(1);
            let mut last = std::time::Instant::now();
            let mut seen = mutations.load(Ordering::Relaxed);
            let mut changed_at: Option<std::time::Instant> = None;
            while !stop_thread.load(Ordering::Relaxed) {
                std::thread::sleep(tick);
                let now_count = mutations.load(Ordering::Relaxed);
                if now_count != seen {
                    seen = now_count;
                    changed_at = Some(std::time::Instant::now());
                    continue;
                }
                // Nothing to commit since the last one: do not burn a ring
                // generation (and the retained generation with it) on an idle
                // mount.
                let Some(since) = changed_at else { continue };
                if since.elapsed() < quiet && last.elapsed() < period {
                    continue;
                }
                changed_at = None;
                last = std::time::Instant::now();
                // try_write: if a FUSE op holds the lock, skip this tick rather
                // than stall it. The next tick picks the work up.
                match state.try_write() {
                    Ok(mut st) => {
                        if let Err(e) = st.checkpoint() {
                            warn!("background commit failed: {}", e);
                        } else {
                            debug!("background commit");
                        }
                    }
                    Err(std::sync::TryLockError::Poisoned(p)) => {
                        let mut st = p.into_inner();
                        if let Err(e) = st.checkpoint() {
                            warn!("background commit (after poison) failed: {}", e);
                        }
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {}
                }
            }
        })
        .ok();
    CommitterHandle { stop, handle }
}

/// Stops the background committer when the filesystem goes away.
struct CommitterHandle {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CommitterHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub struct EngramFs {
    state: Arc<RwLock<FsState>>,
    pub read_only: bool,
    /// If true, checkpoint after every metadata mutation (safe but slow).
    /// If false, checkpoint only on fsync and destroy (fast, crash may lose recent metadata).
    pub paranoid: bool,
    /// If true, create auto-snapshots on mount and unmount (default: true).
    /// Disabled with `--no-auto-snapshot` CLI flag.
    pub auto_snapshot: bool,
    /// Maximum auto-snapshots to keep per volume (0 = unlimited).
    pub max_auto_snapshots: usize,
    /// Lock file path (only set for read-write mounts).
    pub lock_file: Option<crate::imagelock::ImageLock>,
    /// Online defrag status (independent of FsState RwLock).
    pub defrag_status: Mutex<DefragStatus>,
    /// Online fsck status (independent of FsState RwLock).
    pub fsck_status: Mutex<OnlineFsckStatus>,
    /// Set once the state lock has been observed poisoned.
    pub poisoned: AtomicBool,
    /// Bumped on every exclusive-lock acquisition, i.e. every mutating op.
    /// The background committer watches it to know whether there is anything
    /// to commit and when the write burst went quiet.
    mutations: Arc<AtomicU64>,
    /// Background committer; stopped when the filesystem is dropped.
    committer: Option<CommitterHandle>,
    /// Inodes with open file handles, and whether unlink already removed their
    /// last directory entry. POSIX keeps an unlinked file's data alive until
    /// the last descriptor closes; without this the reader gets EIO mid-stream
    /// and the bytes are already gone.
    pub open_handles: Mutex<HashMap<u64, OpenState>>,
}

/// Open-handle bookkeeping for one inode.
#[derive(Default, Clone, Copy)]
pub struct OpenState {
    /// Number of live descriptors.
    pub count: u32,
    /// The last link is gone; delete when `count` reaches zero.
    pub orphaned: bool,
}

/// Recover a poisoned `Mutex` guard.
///
/// The status mutexes only ever hold a short enum; a panic while one is held
/// leaves no invariant broken, and propagating the poison would turn a single
/// failed defrag/fsck into a mount that panics on every later status read.
pub fn lock_status<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl EngramFs {
    /// Create a new FUSE filesystem from opened components.
    pub fn new(dev: BlockDevice, alloc: Allocator, vol: Volume, omap: ObjectMap,
               sb: Superblock, read_only: bool, paranoid: bool,
               other_reserves_sum: u64, container_omap: ObjectMap) -> Self {
        Self::with_auto_snapshot(dev, alloc, vol, omap, sb, read_only, paranoid,
                                 other_reserves_sum, container_omap, true)
    }

    /// Create a new FUSE filesystem with explicit auto-snapshot control.
    pub fn with_auto_snapshot(
        dev: BlockDevice, alloc: Allocator, mut vol: Volume, omap: ObjectMap,
        sb: Superblock, read_only: bool, paranoid: bool,
        other_reserves_sum: u64, container_omap: ObjectMap, auto_snapshot: bool,
    ) -> Self {
        let integrity = IntegrityState::new_with_level(sb.sampling_factor, sb.integrity_level);
        vol.sampling_factor = sb.sampling_factor;
        let volume_catalog_root = sb.volume_catalog_root;
        // Until now this number was computed, stored, reported by statfs, and
        // consulted by nothing that allocates. Handing it to the allocator is
        // what turns the reserve from a label into a limit.
        let mut alloc = alloc;
        alloc.set_other_reserves(other_reserves_sum);
        EngramFs {
            state: Arc::new(RwLock::new(FsState {
                dev, alloc, vol, omap, sb, integrity,
                volume_catalog_root, other_reserves_sum,
                container_omap,
                inode_cache: InodeCache::new(INODE_CACHE_CAPACITY),
            })),
            read_only,
            paranoid,
            auto_snapshot,
            max_auto_snapshots: DEFAULT_MAX_AUTO_SNAPSHOTS,
            lock_file: None,
            defrag_status: Mutex::new(DefragStatus::Idle),
            fsck_status: Mutex::new(OnlineFsckStatus::Idle),
            poisoned: AtomicBool::new(false),
            mutations: Arc::new(AtomicU64::new(0)),
            committer: None,
            open_handles: Mutex::new(HashMap::new()),
        }
    }

    /// Start the periodic committer (read-write mounts only). Called by the
    /// mount entry points once the filesystem is fully constructed.
    pub fn start_background_commits(&mut self, interval_secs: u64) {
        if self.read_only || interval_secs == 0 {
            return;
        }
        self.committer = Some(spawn_committer(
            Arc::clone(&self.state), Arc::clone(&self.mutations), interval_secs));
        info!("background commits: within ~1s of writes going quiet, \
               and at most every {}s during a sustained burst", interval_secs);
    }

    /// Note a poisoned state lock, loudly, but only the first time.
    fn note_poison(&self) {
        if !self.poisoned.swap(true, Ordering::SeqCst) {
            error!("FsState lock POISONED: a FUSE operation panicked while holding it. \
                    Continuing with the recovered state so the mount can still be \
                    checkpointed and unmounted — run `engram-fs fsck` on this image, \
                    the in-memory metadata may be half-updated.");
        }
    }

    /// Acquire the shared state lock, recovering from poison.
    ///
    /// Propagating the poison would be worse than the inconsistency it warns
    /// about: one panicking operation would make every later operation panic,
    /// `destroy()` would never run, and every metadata mutation since the last
    /// checkpoint would be lost. Recovering keeps the unmount path alive.
    pub fn read_state(&self) -> RwLockReadGuard<'_, FsState> {
        match self.state.read() {
            Ok(g) => g,
            Err(e) => {
                self.note_poison();
                e.into_inner()
            }
        }
    }

    /// Acquire the exclusive state lock, recovering from poison. See `read_state`.
    ///
    /// Every mutating operation comes through here, so this is also where the
    /// background committer learns that there is something to commit — one
    /// counter instead of a hook in each of two dozen FUSE ops.
    pub fn write_state(&self) -> RwLockWriteGuard<'_, FsState> {
        self.mutations.fetch_add(1, Ordering::Relaxed);
        match self.state.write() {
            Ok(g) => g,
            Err(e) => {
                self.note_poison();
                e.into_inner()
            }
        }
    }

    /// Set the lock file path (for read-write mounts).
    pub fn set_lock_file(&mut self, lock: crate::imagelock::ImageLock) {
        self.lock_file = Some(lock);
    }

    /// Set the maximum number of auto-snapshots to keep (0 = unlimited).
    pub fn set_max_auto_snapshots(&mut self, max: usize) {
        self.max_auto_snapshots = max;
    }

    /// Run online defragmentation. Called from the setxattr handler.
    /// Acquires/releases the FsState write lock per-file to allow I/O interleaving.
    pub fn run_online_defrag(&self, threshold: usize, analyze_only: bool) {
        // Phase 1: Analyze under read lock.
        {
            let mut ds = lock_status(&self.defrag_status);
            *ds = DefragStatus::Analyzing;
        }

        let file_list: Vec<(u64, usize)>; // (inode_id, extent_count)
        {
            let st = self.read_state();
            let report = crate::defrag::analyze_fragmentation(
                &st.dev, st.vol.inode_tree_root(), &st.omap, threshold,
            );
            match report {
                Ok(r) => {
                    if analyze_only {
                        let summary = format!("{}", r);
                        let mut ds = lock_status(&self.defrag_status);
                        *ds = DefragStatus::Complete(summary);
                        return;
                    }
                    file_list = r.top_fragmented.iter()
                        .filter(|f| f.extent_count >= threshold && f.total_blocks >= 16 && !f.is_compressed)
                        .map(|f| (f.inode_id, f.extent_count))
                        .collect();
                }
                Err(e) => {
                    let mut ds = lock_status(&self.defrag_status);
                    *ds = DefragStatus::Error(e);
                    return;
                }
            }
        }

        if file_list.is_empty() {
            let mut ds = lock_status(&self.defrag_status);
            *ds = DefragStatus::Complete("no fragmented files".to_string());
            return;
        }

        // Phase 2: Defrag files one at a time under write lock.
        let total = file_list.len() as u64;
        let mut defragged = 0u64;
        let mut failed = 0u64;
        for (i, (inode_id, _)) in file_list.iter().enumerate() {
            {
                let mut ds = lock_status(&self.defrag_status);
                *ds = DefragStatus::Running { files_done: i as u64, files_total: total };
            }

            let mut st = self.write_state();
            let FsState { ref dev, ref mut alloc, ref mut vol, ref mut omap, ref sb, .. } = *st;
            let sampling = sb.sampling_factor;
            let result = crate::defrag::defrag_file(
                dev, alloc, vol, omap,
                *inode_id, sampling, false,
            );

            match result {
                Ok(r) => {
                    if r.blocks_moved > 0 {
                        defragged += 1;
                    }
                }
                Err(e) => {
                    // A file that could not be defragmented and one that
                    // needed nothing are not the same outcome, and reporting
                    // them the same way hides real failures inside a number
                    // that looks like a partial success.
                    failed += 1;
                    warn!("online defrag: inode {} failed: {}", inode_id, e);
                }
            }

            // Checkpoint to persist progress.
            if let Err(e) = st.checkpoint() {
                warn!("online defrag: checkpoint failed: {}", e);
            }
            // Write lock released when `st` goes out of scope.
        }

        let mut ds = lock_status(&self.defrag_status);
        *ds = DefragStatus::Complete(if failed > 0 {
            format!("defragged {} of {} files, {} FAILED (see the log)",
                    defragged, total, failed)
        } else {
            format!("defragged {} of {} files ({} already contiguous)",
                    defragged, total, total - defragged)
        });
    }

    /// Run online fsck. Called from the setxattr handler.
    ///
    /// Phases 1+2: write lock (snapshot, checkpoint, verify — the verification
    /// only means anything on state that no writer can move under it),
    /// Phase 3: optional write lock (scrub), Phase 4: write lock (cleanup).
    pub fn run_online_fsck(&self, include_scrub: bool) {
        let fsck_snap_name: String;
        let fsck_report: crate::fsck::FsckReport;

        // ── Phase 1: Take temporary snapshot (write lock, brief) ──
        {
            let mut fs = lock_status(&self.fsck_status);
            *fs = OnlineFsckStatus::Snapshotting;
        }

        {
            let mut st = self.write_state();

            // Snapshot phase: destructure to avoid borrow conflicts.
            {
                let FsState {
                    ref mut dev, ref mut alloc, ref mut vol, ref mut omap,
                    ref mut sb, ref mut container_omap, ..
                } = *st;

                // Sync volume state (same pattern as try_auto_snapshot_mount).
                vol.sync_record();
                if let Err(e) = omap.flush(dev, alloc) {
                    let mut fs = lock_status(&self.fsck_status);
                    *fs = OnlineFsckStatus::Error(format!("flush omap: {}", e));
                    return;
                }
                vol.record.omap_root = omap.root();
                vol.record.next_oid = omap.next_oid();

                // Update superblock fields for snapshot_create.
                sb.volume_root = vol.inode_tree_root();
                sb.next_inode_id = vol.record.next_inode_id;
                sb.used_blocks = vol.used_blocks();
                sb.omap_root = omap.root();
                sb.next_oid = omap.next_oid();

                let volume_id = vol.record.volume_id;

                // Load or create snapshot catalog.
                let mut catalog = if sb.snapshot_catalog_root != 0 {
                    SnapshotCatalog::with_root(sb.snapshot_catalog_root)
                } else {
                    SnapshotCatalog::new()
                };

                fsck_snap_name = format!("_fsck-{}", auto_snapshot_timestamp());

                match snapshot_create(
                    dev, alloc, omap, sb,
                    &mut catalog, container_omap,
                    &fsck_snap_name, volume_id,
                ) {
                    Ok(_record) => {
                        sb.snapshot_catalog_root = catalog.root();
                    }
                    Err(e) => {
                        let mut fs = lock_status(&self.fsck_status);
                        *fs = OnlineFsckStatus::Error(format!("snapshot: {}", e));
                        return;
                    }
                }
            } // destructured refs dropped

            // Checkpoint to persist snapshot.
            if let Err(e) = st.checkpoint() {
                warn!("online fsck: checkpoint after snapshot failed: {}", e);
                let mut fs = lock_status(&self.fsck_status);
                *fs = OnlineFsckStatus::Error(format!("checkpoint: {}", e));
                return;
            }

            // ── Phase 2: verify, still under the SAME write lock ──
            //
            // fsck_inner cross-checks the tree roots in `sb` against the
            // allocator bitmap, so the two must describe the same instant.
            // `sb.volume_root`/`omap_root`/`refcount_tree_root` are only
            // refreshed by checkpoint(); the bitmap is mutated by every
            // allocation. Verifying after releasing the lock let writes land
            // in between, and the walk of the stale roots then reported every
            // newly allocated block as an orphan and every CoW'd node as a
            // refcount mismatch. Dropping the lock here would reopen exactly
            // that window, so the checkpoint above and the walk below stay
            // inside one exclusive section.
            {
                let mut fs = lock_status(&self.fsck_status);
                *fs = OnlineFsckStatus::Verifying { phase: "tree walk + refcount + bitmap" };
            }
            // Same retained-generation awareness the offline fsck has. Without
            // it every block the allocator deliberately holds for the previous
            // checkpoint reads as an orphan, so a healthy idle filesystem
            // reported errors on every run — and a verifier that always cries
            // wolf is how a real finding gets ignored.
            let retained = crate::checkpoint::previous_checkpoint(
                &st.dev, st.sb.checkpoint_seq);
            let (report, _computed_refs, _reachable) =
                crate::fsck::fsck_inner_with_retained(
                    &st.dev, &st.alloc, &st.sb, retained.as_ref());
            fsck_report = report;
        } // write lock released

        // ── Phase 3: Optional scrub (write lock — scrub takes &mut BlockDevice) ──
        let scrub_report: Option<crate::fsck::ScrubReport> = if include_scrub {
            {
                let mut fs = lock_status(&self.fsck_status);
                *fs = OnlineFsckStatus::Scrubbing;
            }
            // NOTE: scrub() takes &mut BlockDevice. BlockDevice uses interior
            // mutability, but Rust requires &mut syntactically. Hold write lock.
            // Future improvement: change scrub_resumable() to take &BlockDevice.
            let mut st = self.write_state();
            let FsState { ref mut dev, ref sb, .. } = *st;
            let report = crate::fsck::scrub(dev, sb, false);
            Some(report)
        } else {
            None
        };

        // ── Phase 4: Delete temporary snapshot (write lock, brief) ──
        {
            let mut st = self.write_state();

            {
                let FsState {
                    ref dev, ref mut alloc, ref mut sb,
                    ref mut container_omap, ..
                } = *st;

                let mut catalog = if sb.snapshot_catalog_root != 0 {
                    SnapshotCatalog::with_root(sb.snapshot_catalog_root)
                } else {
                    // Should not happen — we just created the catalog in Phase 1.
                    let mut fs = lock_status(&self.fsck_status);
                    *fs = OnlineFsckStatus::Error("snapshot catalog vanished".to_string());
                    return;
                };

                match snapshot_delete(
                    dev, alloc, &mut catalog,
                    container_omap, &fsck_snap_name,
                ) {
                    Ok(_del_report) => {
                        sb.snapshot_catalog_root = catalog.root();
                    }
                    Err(e) => {
                        warn!("online fsck: failed to delete temp snapshot '{}': {}",
                              fsck_snap_name, e);
                        // Non-fatal: report success but note the leftover snapshot.
                    }
                }
            } // destructured refs dropped

            if let Err(e) = st.checkpoint() {
                warn!("online fsck: checkpoint after cleanup failed: {}", e);
            }
        } // write lock released

        // ── Phase 5: Report findings ──
        let mut summary = fsck_report.summary();
        if let Some(ref sr) = scrub_report {
            if sr.is_clean() {
                summary.push_str(", scrub CLEAN");
            } else {
                summary.push_str(&format!(", scrub {} error(s)", sr.checksum_errors));
            }
        }

        info!("online fsck complete: {}", summary);

        let mut fs = lock_status(&self.fsck_status);
        *fs = OnlineFsckStatus::Complete(summary);
    }
}

// ── Filesystem trait implementation (read-only) ─────────────────────


/// A stored xattr as a FUSE reader may see it. `engram.*` is the
/// filesystem's own namespace: engram.fek_id names the file's key
/// derivation and engram.compression is its block table. setxattr and
/// removexattr already refuse those names; getxattr served them to any
/// reader (t-2153, Jim's t-2144 residual 1), so they now read as absent.
/// The virtual engram.* names are answered before this is reached.
pub fn visible_stored_xattr(
    dev: &BlockDevice,
    vol: &Volume,
    omap: &ObjectMap,
    ino: u64,
    name: &str,
) -> Result<Option<Vec<u8>>, VolumeError> {
    if name.starts_with("engram.") {
        return Ok(None);
    }
    vol.get_xattr_with_omap(dev, omap, ino, name)
}

/// Stored xattr names a FUSE reader may list: `engram.*` left out, as above.
pub fn visible_stored_xattr_names(
    dev: &BlockDevice,
    vol: &Volume,
    omap: &ObjectMap,
    ino: u64,
) -> Result<Vec<String>, VolumeError> {
    Ok(vol.list_xattrs_with_omap(dev, omap, ino)?
        .into_iter().filter(|n| !n.starts_with("engram.")).collect())
}


// ── Auto-snapshot helpers ────────────────────────────────────────────

/// Generate a timestamp suffix like "20250210-143025".
fn auto_snapshot_timestamp() -> String {
    use std::time::SystemTime;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(0))
        .as_secs();
    // Convert epoch seconds to YYYYMMDD-HHMMSS.
    // We use a simple arithmetic approach (no chrono dependency).
    let secs_per_day = 86400u64;
    let secs_per_hour = 3600u64;
    let secs_per_min = 60u64;

    // Days since epoch → date via the leap-year-aware civil calendar.
    let days = now / secs_per_day;
    let time_of_day = now % secs_per_day;
    let hh = time_of_day / secs_per_hour;
    let mm = (time_of_day % secs_per_hour) / secs_per_min;
    let ss = time_of_day % secs_per_min;

    // Civil date from days since 1970-01-01 (Euclidean algorithm).
    let (y, m, d) = civil_from_days(days as i64);
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", y, m, d, hh, mm, ss)
}

/// Convert days since 1970-01-01 to (year, month, day).
/// Algorithm from Howard Hinnant's `civil_from_days`.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64; // day of era [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// Create an auto-snapshot on mount if the last auto-snapshot is >1 hour old.
///
/// Loads the snapshot catalog, checks timestamps of existing auto-* snapshots,
/// and creates a new `auto-YYYYMMDD-HHMMSS` snapshot if warranted.
pub fn try_auto_snapshot_mount(st: &mut FsState) -> Result<(), String> {
    let now_ns = crate::inode::now_ns();
    let volume_id = st.vol.record.volume_id;

    // Sync current volume state before snapshotting.
    st.vol.sync_record();
    st.omap.flush(&mut st.dev, &mut st.alloc)
        .map_err(|e| format!("flush omap for auto-snapshot: {}", e))?;
    st.vol.record.omap_root = st.omap.root();
    st.vol.record.next_oid = st.omap.next_oid();

    // Update superblock fields for snapshot_create.
    st.sb.volume_root = st.vol.inode_tree_root();
    st.sb.next_inode_id = st.vol.record.next_inode_id;
    st.sb.used_blocks = st.vol.used_blocks();
    st.sb.omap_root = st.omap.root();
    st.sb.next_oid = st.omap.next_oid();

    // Load or create snapshot catalog.
    let mut catalog = if st.sb.snapshot_catalog_root != 0 {
        SnapshotCatalog::with_root(st.sb.snapshot_catalog_root)
    } else {
        SnapshotCatalog::new()
    };

    // Check if last auto-snapshot is recent enough to skip.
    if let Ok(snapshots) = catalog.list(&st.dev, &st.container_omap) {
        let last_auto_ts = snapshots.iter()
            .filter(|s| s.name.starts_with("auto-") && s.volume_id == volume_id)
            .map(|s| s.created)
            .max()
            .unwrap_or(0);
        if last_auto_ts > 0 && now_ns.saturating_sub(last_auto_ts) < AUTO_SNAPSHOT_MIN_INTERVAL_NS {
            info!("auto-snapshot: skipped (last auto-snapshot is < 1 hour old)");
            return Ok(());
        }
    }

    let snap_name = format!("auto-{}", auto_snapshot_timestamp());
    info!("auto-snapshot: creating '{}' on mount", snap_name);

    snapshot_create(
        &st.dev, &mut st.alloc, &st.omap, &st.sb,
        &mut catalog, &mut st.container_omap, &snap_name, volume_id,
    ).map_err(|e| format!("auto-snapshot create: {}", e))?;

    st.sb.snapshot_catalog_root = catalog.root();
    info!("auto-snapshot: '{}' created successfully", snap_name);
    Ok(())
}

/// Create an auto-snapshot on unmount.
///
/// Always creates `unmount-YYYYMMDD-HHMMSS` — no interval check on unmount.
pub fn try_auto_snapshot_unmount(st: &mut FsState) -> Result<(), String> {
    let volume_id = st.vol.record.volume_id;

    // Sync current volume state before snapshotting.
    st.vol.sync_record();
    st.omap.flush(&mut st.dev, &mut st.alloc)
        .map_err(|e| format!("flush omap for unmount-snapshot: {}", e))?;
    st.vol.record.omap_root = st.omap.root();
    st.vol.record.next_oid = st.omap.next_oid();

    // Update superblock fields for snapshot_create.
    st.sb.volume_root = st.vol.inode_tree_root();
    st.sb.next_inode_id = st.vol.record.next_inode_id;
    st.sb.used_blocks = st.vol.used_blocks();
    st.sb.omap_root = st.omap.root();
    st.sb.next_oid = st.omap.next_oid();

    // Load or create snapshot catalog.
    let mut catalog = if st.sb.snapshot_catalog_root != 0 {
        SnapshotCatalog::with_root(st.sb.snapshot_catalog_root)
    } else {
        SnapshotCatalog::new()
    };

    let snap_name = format!("unmount-{}", auto_snapshot_timestamp());
    info!("auto-snapshot: creating '{}' on unmount", snap_name);

    snapshot_create(
        &st.dev, &mut st.alloc, &st.omap, &st.sb,
        &mut catalog, &mut st.container_omap, &snap_name, volume_id,
    ).map_err(|e| format!("unmount-snapshot create: {}", e))?;

    st.sb.snapshot_catalog_root = catalog.root();
    info!("auto-snapshot: '{}' created successfully", snap_name);
    Ok(())
}

/// Prune auto-snapshots exceeding the maximum limit for the current volume.
///
/// Counts snapshots with `auto-` or `unmount-` prefix for this volume,
/// deletes the oldest ones until the count is within `max_count`.
pub fn prune_auto_snapshots(st: &mut FsState, max_count: usize) -> Result<(), String> {
    let volume_id = st.vol.record.volume_id;

    let mut catalog = if st.sb.snapshot_catalog_root != 0 {
        SnapshotCatalog::with_root(st.sb.snapshot_catalog_root)
    } else {
        return Ok(()); // No catalog → nothing to prune.
    };

    let snapshots = catalog.list(&st.dev, &st.container_omap)
        .map_err(|e| format!("list snapshots for pruning: {}", e))?;

    // Collect auto-snapshots for this volume, sorted by creation time (oldest first).
    let mut auto_snaps: Vec<_> = snapshots.iter()
        .filter(|s| s.volume_id == volume_id
            && (s.name.starts_with("auto-") || s.name.starts_with("unmount-")))
        .collect();
    auto_snaps.sort_by_key(|s| s.created);

    let count = auto_snaps.len();
    if count <= max_count {
        return Ok(());
    }

    let to_prune = count - max_count;
    info!("auto-snapshot pruning: {} auto-snapshots found, limit is {}, pruning {} oldest",
          count, max_count, to_prune);

    for snap in auto_snaps.iter().take(to_prune) {
        info!("auto-snapshot pruning: deleting '{}'", snap.name);
        match snapshot_delete(&st.dev, &mut st.alloc, &mut catalog, &mut st.container_omap, &snap.name) {
            Ok(report) => {
                info!("auto-snapshot pruning: deleted '{}', freed {} blocks",
                      snap.name, report.total_blocks_freed);
            }
            Err(e) => {
                warn!("auto-snapshot pruning: failed to delete '{}': {}", snap.name, e);
                // Continue pruning remaining snapshots.
            }
        }
    }

    st.sb.snapshot_catalog_root = catalog.root();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_file_acquire_and_release() {
        let dir = tempfile::TempDir::new().unwrap();
        let image = dir.path().join("test.img");
        std::fs::write(&image, b"dummy").unwrap();
        let image_str = image.to_str().unwrap();

        // Acquire lock — should succeed.
        let lock = acquire_lock_file(image_str).unwrap();
        let path = lock.path().to_path_buf();
        assert!(path.exists());

        // Read lock file — should contain our PID.
        let contents = std::fs::read_to_string(&path).unwrap();
        let pid: u32 = contents.lines().next().unwrap().trim().parse().unwrap();
        assert_eq!(pid, std::process::id());

        // Acquire again — should fail (our PID is alive).
        let err = acquire_lock_file(image_str);
        assert!(err.is_err());
        assert!(err.unwrap_err().contains("already mounted"));

        // Release lock.
        release_lock_file(lock);
        assert!(!path.exists());

        // Acquire again — should succeed after release.
        let lock2 = acquire_lock_file(image_str).unwrap();
        assert!(lock2.path().exists());
        release_lock_file(lock2);
    }

    #[test]
    fn lock_file_stale_recovery() {
        let dir = tempfile::TempDir::new().unwrap();
        let image = dir.path().join("test.img");
        std::fs::write(&image, b"dummy").unwrap();
        let image_str = image.to_str().unwrap();

        let lock_path = lock_file_path(image_str);
        // Write a stale lock with a PID that doesn't exist (PID 999999999).
        std::fs::write(&lock_path, "999999999\n").unwrap();

        // Acquire should succeed (stale lock detected and replaced).
        let lock = acquire_lock_file(image_str).unwrap();
        let path = lock.path().to_path_buf();
        assert!(path.exists());
        let contents = std::fs::read_to_string(&path).unwrap();
        let pid: u32 = contents.lines().next().unwrap().trim().parse().unwrap();
        assert_eq!(pid, std::process::id());

        release_lock_file(lock);
    }

    // ── C6: Online defrag tests ─────────────────────────────────────

    #[test]
    fn parse_defrag_command_analyze() {
        let (threshold, analyze_only) = parse_defrag_command("analyze");
        assert!(analyze_only);
        assert_eq!(threshold, 2);
    }

    #[test]
    fn parse_defrag_command_run_default() {
        let (threshold, analyze_only) = parse_defrag_command("run");
        assert!(!analyze_only);
        assert_eq!(threshold, 2);
    }

    #[test]
    fn parse_defrag_command_run_with_threshold() {
        let (threshold, analyze_only) = parse_defrag_command("run --threshold 8");
        assert!(!analyze_only);
        assert_eq!(threshold, 8);
    }

    #[test]
    fn parse_defrag_command_empty_defaults_to_run() {
        let (threshold, analyze_only) = parse_defrag_command("");
        assert!(!analyze_only);
        assert_eq!(threshold, 2);
    }

    #[test]
    fn defrag_status_display_idle() {
        assert_eq!(format!("{}", DefragStatus::Idle), "idle");
    }

    #[test]
    fn defrag_status_display_analyzing() {
        assert_eq!(format!("{}", DefragStatus::Analyzing), "analyzing");
    }

    #[test]
    fn defrag_status_display_running() {
        let s = DefragStatus::Running { files_done: 3, files_total: 10 };
        assert_eq!(format!("{}", s), "running 3/10");
    }

    #[test]
    fn defrag_status_display_complete() {
        let s = DefragStatus::Complete("defragged 5 of 10 files".to_string());
        assert_eq!(format!("{}", s), "complete: defragged 5 of 10 files");
    }

    #[test]
    fn defrag_status_display_error() {
        let s = DefragStatus::Error("disk full".to_string());
        assert_eq!(format!("{}", s), "error: disk full");
    }

    // ── D3: Inode LRU cache tests ──────────────────────────────────

    fn make_test_inode(id: InodeId) -> Inode {
        Inode {
            id,
            inode_type: crate::inode::InodeType::File,
            flags: 0,
            size: 0,
            link_count: 1,
            created: 0, modified: 0, changed: 0, accessed: 0,
            mode: 0o644, uid: 0, gid: 0,
            xattr_tree_root: 0,
            extents: vec![],
        }
    }

    #[test]
    fn cache_hit_and_miss() {
        let mut cache = InodeCache::new(4);
        assert!(cache.get(1).is_none());

        cache.put(1, make_test_inode(1));
        let hit = cache.get(1);
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().id, 1);
    }

    #[test]
    fn cache_evicts_lru() {
        let mut cache = InodeCache::new(3);
        cache.put(1, make_test_inode(1));
        cache.put(2, make_test_inode(2));
        cache.put(3, make_test_inode(3));

        // Access 1 to make it most recent.
        let _ = cache.get(1);

        // Insert 4 — should evict 2 (LRU).
        cache.put(4, make_test_inode(4));

        assert!(cache.get(1).is_some()); // recently used
        assert!(cache.get(2).is_none()); // evicted
        assert!(cache.get(3).is_some());
        assert!(cache.get(4).is_some());
    }

    #[test]
    fn cache_invalidate() {
        let mut cache = InodeCache::new(4);
        cache.put(1, make_test_inode(1));
        cache.put(2, make_test_inode(2));

        cache.invalidate(1);
        assert!(cache.get(1).is_none());
        assert!(cache.get(2).is_some());
    }

    #[test]
    fn cache_clear() {
        let mut cache = InodeCache::new(4);
        cache.put(1, make_test_inode(1));
        cache.put(2, make_test_inode(2));

        cache.clear();
        assert!(cache.get(1).is_none());
        assert!(cache.get(2).is_none());
    }

    #[test]
    fn cache_update_existing() {
        let mut cache = InodeCache::new(4);
        let mut inode = make_test_inode(1);
        inode.size = 100;
        cache.put(1, inode);

        let mut updated = make_test_inode(1);
        updated.size = 200;
        cache.put(1, updated);

        let hit = cache.get(1).unwrap();
        assert_eq!(hit.size, 200);
    }

    // ── D4: Online fsck helpers ────────────────────────────────────

    #[test]
    fn parse_fsck_command_verify() {
        assert!(!parse_fsck_command("verify"));
    }

    #[test]
    fn parse_fsck_command_verify_scrub() {
        assert!(parse_fsck_command("verify --scrub"));
    }

    #[test]
    fn parse_fsck_command_empty() {
        assert!(!parse_fsck_command(""));
    }

    #[test]
    fn fsck_status_display_idle() {
        assert_eq!(format!("{}", OnlineFsckStatus::Idle), "idle");
    }

    #[test]
    fn fsck_status_display_snapshotting() {
        assert_eq!(format!("{}", OnlineFsckStatus::Snapshotting), "snapshotting");
    }

    #[test]
    fn fsck_status_display_verifying() {
        let s = OnlineFsckStatus::Verifying { phase: "tree walk + refcount + bitmap" };
        assert_eq!(format!("{}", s), "verifying tree walk + refcount + bitmap");
    }

    #[test]
    fn fsck_status_display_scrubbing() {
        assert_eq!(format!("{}", OnlineFsckStatus::Scrubbing), "scrubbing");
    }

    #[test]
    fn fsck_status_display_complete() {
        let s = OnlineFsckStatus::Complete("CLEAN".to_string());
        assert_eq!(format!("{}", s), "complete: CLEAN");
    }

    #[test]
    fn fsck_status_display_error() {
        let s = OnlineFsckStatus::Error("snapshot failed".to_string());
        assert_eq!(format!("{}", s), "error: snapshot failed");
    }

    #[test]
    fn fsck_report_summary_clean() {
        let r = crate::fsck::FsckReport::default();
        assert_eq!(r.summary(), "CLEAN");
    }

    #[test]
    fn fsck_report_summary_errors() {
        let mut r = crate::fsck::FsckReport::default();
        r.findings.push(crate::fsck::Finding {
            severity: crate::fsck::Severity::Error,
            category: "test",
            message: "bad".to_string(),
        });
        assert!(r.summary().contains("1 error(s)"));
        assert!(r.summary().contains("0 warning(s)"));
    }
}
