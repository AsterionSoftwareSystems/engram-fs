/// FUSE filesystem — read-write mount for ENGRAM-fs.
///
/// Phase 6.2: full read-write FUSE integration.
/// Read ops: lookup, getattr, readdir, open, read, statfs.
/// Write ops: create, write, setattr (truncate), fsync, mkdir, unlink, rmdir, rename.
/// Unsupported: symlink, link, mknod (return ENOSYS or EROFS).
///
/// Architecture: single Mutex<FsState> for all operations (lock global).
/// This is correct and simple; concurrency refinement is future work.
///
/// DURABILITY POLICY:
///   - Metadata mutations (create, mkdir, unlink, rmdir, rename, setattr)
///     → flush allocator + checkpoint. Immediately durable.
///   - Data writes (write) → blocks written to device, NO automatic checkpoint.
///     Crash may lose unsynced writes. This matches POSIX expectations.
///   - fsync → flush + checkpoint. Explicit durability guarantee.
///   - flush/release → no-op.
///
/// ATIME POLICY: noatime (documented in volume.rs).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEntry, ReplyOpen, ReplyStatfs, Request,
};
use log::{debug, error, info, warn};

use crate::allocator::Allocator;
use crate::block::{BlockAddress, BlockDevice, BLOCK_SIZE};
use crate::checkpoint;
use crate::clone::{clone_blocks_to_existing_with_omap, clone_range_with_omap};
use crate::inode::{Inode, InodeId, InodeType};
use crate::integrity::IntegrityState;
use crate::omap::ObjectMap;
pub(crate) use crate::clone::{delete_then_release, DeleteError};
use crate::snapshot::{SnapshotCatalog, snapshot_create, snapshot_delete, snapshot_delete_keyed, snapshot_open};
use crate::superblock::Superblock;
use crate::volume::{Volume, VolumeCatalog, VolumeError, VolumeRecord};

// ── Constants ───────────────────────────────────────────────────────

/// Attribute cache TTL. Short for safety; increase once stable.
const TTL: Duration = Duration::from_secs(1);

/// Inode generation number (fixed — we don't reuse inode IDs).
const GENERATION: u64 = 0;

/// Minimum interval between auto-snapshots (nanoseconds).
/// If the last auto-snapshot was created less than this ago, skip creating a new one on mount.
const AUTO_SNAPSHOT_MIN_INTERVAL_NS: u64 = 3600 * 1_000_000_000; // 1 hour

/// Virtual xattr: per-file count of shared (refcount > 1) blocks.
const VIRTUAL_XATTR_SHARED_BLOCKS: &str = "engram.shared_blocks";

/// Virtual xattr: write to root inode to trigger online defrag.
const VIRTUAL_XATTR_DEFRAG_TRIGGER: &str = "engram.defrag_trigger";
/// Virtual xattr: read from root inode to get defrag status.
const VIRTUAL_XATTR_DEFRAG_STATUS: &str = "engram.defrag_status";

/// Parse defrag command string from `engram.defrag_trigger` value.
/// Accepts: "analyze", "run", "run --threshold N".
/// Returns (threshold, analyze_only).
fn parse_defrag_command(cmd: &str) -> (usize, bool) {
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

/// Virtual xattr: write to root inode to trigger online fsck.
const VIRTUAL_XATTR_FSCK_TRIGGER: &str = "engram.fsck_trigger";
/// Virtual xattr: read from root inode to get online fsck status.
const VIRTUAL_XATTR_FSCK_STATUS: &str = "engram.fsck_status";

/// Parse fsck command string from `engram.fsck_trigger` value.
/// Accepts: "verify", "verify --scrub".
/// Returns `include_scrub: bool`.
fn parse_fsck_command(cmd: &str) -> bool {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    match parts.first().copied() {
        Some("verify") => parts.contains(&"--scrub"),
        _ => false, // default: verify without scrub
    }
}

/// Default maximum number of auto-snapshots to keep per volume.
/// Oldest auto-snapshots exceeding this limit are pruned on mount.
const DEFAULT_MAX_AUTO_SNAPSHOTS: usize = 10;

// ── Error mapping ───────────────────────────────────────────────────

/// Map VolumeError to libc errno for FUSE replies.
///
/// Explicit table per GPT review recommendation. Covers all VolumeError
/// variants to avoid catch-all surprises.
fn vol_err_to_errno(e: &VolumeError) -> libc::c_int {
    match e {
        VolumeError::InodeNotFound { .. } => libc::ENOENT,
        VolumeError::InodeExists { .. } => libc::EEXIST,
        VolumeError::TypeMismatch { expected: "directory", .. } => libc::ENOTDIR,
        VolumeError::TypeMismatch { .. } => libc::EISDIR,
        VolumeError::QuotaExceeded { .. } => libc::EDQUOT,
        VolumeError::OutOfSpace => libc::ENOSPC,
        VolumeError::InvalidName(_) => libc::EINVAL,
        VolumeError::Dir(ref de) => {
            use crate::directory::DirError;
            match de {
                DirError::NotFound { .. } => libc::ENOENT,
                DirError::AlreadyExists { .. } => libc::EEXIST,
                DirError::InvalidName(_) => libc::EINVAL,
                _ => libc::EIO,
            }
        }
        VolumeError::Allocator(ref ae) => {
            use crate::allocator::AllocatorError;
            match ae {
                AllocatorError::OutOfSpace => libc::ENOSPC,
                _ => libc::EIO,
            }
        }
        VolumeError::Xattr(ref xe) => {
            use crate::xattr::XattrError;
            match xe {
                XattrError::NotFound { .. } => libc::ENODATA,
                XattrError::AlreadyExists { .. } => libc::EEXIST,
                XattrError::InvalidName(_) => libc::EINVAL,
                XattrError::ValueTooLarge { .. } => libc::E2BIG,
                _ => libc::EIO,
            }
        }
        VolumeError::BTree(_)
            | VolumeError::Cow(_) | VolumeError::Format(_) => libc::EIO,
        VolumeError::DataChecksumMismatch { .. } => libc::EIO,
        VolumeError::Compress(_) => libc::EIO,
    }
}

// ── Timestamp conversion ────────────────────────────────────────────

/// Convert nanoseconds-since-epoch to SystemTime.
fn ns_to_system_time(ns: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(ns)
}

/// Convert SystemTime to nanoseconds-since-epoch.
fn system_time_to_ns(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64
}

/// Convert fuser `TimeOrNow` to nanoseconds-since-epoch.
fn time_or_now_to_ns(t: fuser::TimeOrNow) -> u64 {
    match t {
        fuser::TimeOrNow::SpecificTime(st) => system_time_to_ns(st),
        fuser::TimeOrNow::Now => crate::inode::now_ns(),
    }
}

// ── Inode → FileAttr conversion ─────────────────────────────────────

fn inode_to_attr(inode: &Inode) -> FileAttr {
    let kind = match inode.inode_type {
        InodeType::File => FileType::RegularFile,
        InodeType::Directory => FileType::Directory,
        InodeType::Symlink => FileType::Symlink,
    };
    FileAttr {
        ino: inode.id,
        size: inode.size,
        blocks: inode.total_blocks() * (BLOCK_SIZE as u64 / 512), // physical blocks (sparse-aware)
        atime: ns_to_system_time(inode.accessed),
        mtime: ns_to_system_time(inode.modified),
        ctime: ns_to_system_time(inode.changed),
        crtime: ns_to_system_time(inode.created),
        kind,
        perm: (inode.mode & 0o7777) as u16,
        nlink: inode.link_count,
        uid: inode.uid,
        gid: inode.gid,
        rdev: 0,
        blksize: BLOCK_SIZE as u32,
        flags: 0,
    }
}

// ── Inode LRU cache ─────────────────────────────────────────────────

/// Default capacity for the inode cache.
const INODE_CACHE_CAPACITY: usize = 1024;

/// Simple LRU cache mapping InodeId → Inode. Lives inside FsState
/// (protected by the existing RwLock) — no extra locking needed.
/// Every write op that modifies an inode must call `invalidate(id)`.
struct InodeCache {
    map: HashMap<InodeId, Inode>,
    order: VecDeque<InodeId>,
    capacity: usize,
}

impl InodeCache {
    fn new(capacity: usize) -> Self {
        InodeCache {
            map: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Get a cached inode (cloned). Moves it to front (most recent).
    fn get(&mut self, id: InodeId) -> Option<Inode> {
        if self.map.contains_key(&id) {
            self.order.retain(|&x| x != id);
            self.order.push_front(id);
            Some(self.map[&id].clone())
        } else {
            None
        }
    }

    /// Insert or update a cached inode. Evicts LRU if at capacity.
    fn put(&mut self, id: InodeId, inode: Inode) {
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
    fn invalidate(&mut self, id: InodeId) {
        if self.map.remove(&id).is_some() {
            self.order.retain(|&x| x != id);
        }
    }

    /// Remove all entries.
    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

// ── Filesystem state ────────────────────────────────────────────────

struct FsState {
    dev: BlockDevice,
    alloc: Allocator,
    vol: Volume,
    omap: ObjectMap,
    sb: Superblock,
    integrity: IntegrityState,
    /// Cached volume catalog root for checkpoint sync. 0 = legacy single-volume.
    volume_catalog_root: BlockAddress,
    /// Sum of reserve_blocks for all volumes *other* than the mounted one.
    /// Used for container-level reserve enforcement: available = free - other_reserves.
    other_reserves_sum: u64,
    /// Container-level omap for snapshot catalog and volume catalog B-trees.
    container_omap: ObjectMap,
    /// LRU cache for frequently accessed inodes.
    inode_cache: InodeCache,
}

impl FsState {
    /// Get an inode, checking the LRU cache first. On miss, reads from B-tree and caches.
    fn get_inode_cached(&mut self, ino: InodeId) -> Result<Inode, VolumeError> {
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
    fn maybe_checkpoint_for_pressure(&mut self) {
        // ponytail: fixed threshold; make it a mount option if workloads differ.
        const DEFERRED_PRESSURE: usize = 8192;
        if self.alloc.deferred_len() >= DEFERRED_PRESSURE {
            if let Err(e) = self.checkpoint() {
                warn!("deferred-free pressure checkpoint failed: {}", e);
            }
        }
    }

    fn checkpoint(&mut self) -> Result<(), String> {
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
    fn checkpoint_final(&mut self) -> Result<(), String> {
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
    let path = lock_file_path(image_path);
    let contents = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return Ok(()), // no lock file → not mounted
    };
    let pid: u32 = match contents.lines().next().and_then(|l| l.trim().parse().ok()) {
        Some(p) => p,
        None => return Ok(()), // unreadable lock: treat as stale
    };
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    let alive = rc == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if alive {
        return Err(format!(
            "image is mounted read-write by PID {} — offline changes would corrupt it. \
             Unmount first (fusermount3 -u <mountpoint>), or use the online interface.",
            pid));
    }
    Ok(())
}

/// Path for the image lock file: `<image>.lock`.
fn lock_file_path(image_path: &str) -> PathBuf {
    PathBuf::from(format!("{}.lock", image_path))
}

/// Acquire an exclusive lock file for read-write mount.
/// Returns the lock file path on success, or an error if another process holds the lock.
#[cfg(test)]
fn acquire_lock_file(image_path: &str) -> Result<PathBuf, String> {
    acquire_lock_file_detecting_crash(image_path).map(|(p, _)| p)
}

/// As `acquire_lock_file`, and also reports whether the previous session ended
/// without unmounting. A lock file left behind by a process that no longer
/// exists is exactly that evidence, and it costs nothing to read — the
/// alternative is scanning the whole bitmap at every mount to find out.
fn acquire_lock_file_detecting_crash(image_path: &str) -> Result<(PathBuf, bool), String> {
    let mut crashed = false;
    let path = lock_file_path(image_path);
    if path.exists() {
        // Check if the PID in the lock file is still alive.
        let contents = std::fs::read_to_string(&path)
            .map_err(|e| format!("read lock file {:?}: {}", path, e))?;
        if let Some(pid_str) = contents.lines().next() {
            if let Ok(pid) = pid_str.trim().parse::<u32>() {
                // Check if process is still running (kill -0).
                // kill(pid, 0) == 0 → alive. EPERM → alive but owned by
                // another user (treating that as "stale" let a second writer
                // in). Only ESRCH means the process is really gone.
                let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
                let alive = rc == 0
                    || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
                if alive {
                    return Err(format!(
                        "image is already mounted read-write by PID {} (lock file: {:?}). \
                         Use `fusermount3 -u` to unmount first.",
                        pid, path
                    ));
                }
                // Stale lock — process is dead, so the last session never
                // reached its unmount checkpoint.
                crashed = true;
                warn!("removing stale lock file {:?} (PID {} no longer running)", path, pid);
            }
        }
    }
    // Create atomically: exists()-then-write loses the race between two
    // mounts starting together. O_EXCL makes exactly one of them win.
    // The stale-lock case was already handled above (the holder is dead), so
    // one removal + retry is enough; a second AlreadyExists means a live
    // competitor created it in between, and that one wins.
    use std::io::Write;
    let pid = std::process::id();
    let open_excl = || std::fs::OpenOptions::new().write(true).create_new(true).open(&path);
    let mut f = match open_excl() {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&path);
            open_excl().map_err(|e2| format!(
                "image is already locked (lock file: {:?}): {}", path, e2))?
        }
        Err(e) => return Err(format!("create lock file {:?}: {}", path, e)),
    };
    f.write_all(format!("{}\n", pid).as_bytes())
        .map_err(|e| format!("write lock file {:?}: {}", path, e))?;
    info!("acquired lock file {:?} (PID {})", path, pid);
    Ok((path, crashed))
}

/// Release the lock file (best-effort: ignore errors on removal).
fn release_lock_file(path: &std::path::Path) {
    match std::fs::remove_file(path) {
        Ok(()) => info!("released lock file {:?}", path),
        Err(e) => warn!("failed to remove lock file {:?}: {}", path, e),
    }
}

/// FUSE filesystem backed by an ENGRAM-fs container.
///
// ── Online defrag state ─────────────────────────────────────────────

/// Status of the online defragmentation engine.
#[derive(Debug, Clone)]
enum DefragStatus {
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
enum OnlineFsckStatus {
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
    read_only: bool,
    /// If true, checkpoint after every metadata mutation (safe but slow).
    /// If false, checkpoint only on fsync and destroy (fast, crash may lose recent metadata).
    paranoid: bool,
    /// If true, create auto-snapshots on mount and unmount (default: true).
    /// Disabled with `--no-auto-snapshot` CLI flag.
    auto_snapshot: bool,
    /// Maximum auto-snapshots to keep per volume (0 = unlimited).
    max_auto_snapshots: usize,
    /// Lock file path (only set for read-write mounts).
    lock_file: Option<PathBuf>,
    /// Online defrag status (independent of FsState RwLock).
    defrag_status: Mutex<DefragStatus>,
    /// Online fsck status (independent of FsState RwLock).
    fsck_status: Mutex<OnlineFsckStatus>,
    /// Set once the state lock has been observed poisoned.
    poisoned: AtomicBool,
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
    open_handles: Mutex<HashMap<u64, OpenState>>,
}

/// Open-handle bookkeeping for one inode.
#[derive(Default, Clone, Copy)]
struct OpenState {
    /// Number of live descriptors.
    count: u32,
    /// The last link is gone; delete when `count` reaches zero.
    orphaned: bool,
}

/// Recover a poisoned `Mutex` guard.
///
/// The status mutexes only ever hold a short enum; a panic while one is held
/// leaves no invariant broken, and propagating the poison would turn a single
/// failed defrag/fsck into a mount that panics on every later status read.
fn lock_status<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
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
    fn read_state(&self) -> RwLockReadGuard<'_, FsState> {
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
    fn write_state(&self) -> RwLockWriteGuard<'_, FsState> {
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
    pub fn set_lock_file(&mut self, path: PathBuf) {
        self.lock_file = Some(path);
    }

    /// Set the maximum number of auto-snapshots to keep (0 = unlimited).
    pub fn set_max_auto_snapshots(&mut self, max: usize) {
        self.max_auto_snapshots = max;
    }

    /// Run online defragmentation. Called from the setxattr handler.
    /// Acquires/releases the FsState write lock per-file to allow I/O interleaving.
    fn run_online_defrag(&self, threshold: usize, analyze_only: bool) {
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
    fn run_online_fsck(&self, include_scrub: bool) {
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
pub(crate) fn visible_stored_xattr(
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
pub(crate) fn visible_stored_xattr_names(
    dev: &BlockDevice,
    vol: &Volume,
    omap: &ObjectMap,
    ino: u64,
) -> Result<Vec<String>, VolumeError> {
    Ok(vol.list_xattrs_with_omap(dev, omap, ino)?
        .into_iter().filter(|n| !n.starts_with("engram.")).collect())
}

/// Longest directory entry name, in bytes: what statfs advertises (namelen).
pub const MAX_NAME_LEN: usize = 255;

/// A name a handler is about to CREATE (create, mkdir, symlink, link, the new
/// name of rename). The kernel's FUSE layer passes names up to 1024 bytes
/// (FUSE_NAME_MAX), not the 255 this filesystem advertises, so the limit is
/// enforced here (t-2148 H1).
///
/// Only for new names: a longer name that already exists (created before the
/// limit) must stay reachable, so lookup, unlink, rmdir and the old name of
/// rename take `existing_name`. Refusing those stranded the file: listed by
/// readdir, but impossible to open, rename or remove.
pub(crate) fn entry_name(name: &OsStr) -> Result<&str, i32> {
    let s = name.to_str().ok_or(libc::EINVAL)?;
    if s.len() > MAX_NAME_LEN {
        return Err(libc::ENAMETOOLONG);
    }
    Ok(s)
}

/// A name that refers to an entry that may already exist: no length limit.
pub(crate) fn existing_name(name: &OsStr) -> Result<&str, i32> {
    name.to_str().ok_or(libc::EINVAL)
}

impl Filesystem for EngramFs {
    fn init(
        &mut self,
        _req: &Request<'_>,
        config: &mut fuser::KernelConfig,
    ) -> Result<(), libc::c_int> {
        // Negotiate the connection. This used to bind the config and drop it,
        // leaving the kernel at its 4 KiB default: every page of a write(2)
        // arrived as its own FUSE request, so the write path never saw more
        // than one block to place at a time. A 16 MiB sequential write measured
        // 4.8 MB/s and landed as ~4000 one-block extents — past the inline
        // extent cap and into an overflow chain rewritten on every append.
        //
        // Errors are ignored throughout: a kernel that will not grant a value
        // leaves the previous one in place, which is slower and still correct.
        // Failing the mount over a performance hint would be the wrong trade.
        let _ = config.set_max_write(1024 * 1024);
        let _ = config.set_max_readahead(1024 * 1024);

        if !self.read_only {
            // Writeback caching lets the kernel return from write(2) and flush
            // in large batches, which is what actually turns the 4 KiB requests
            // into big ones. It also moves size and mtime bookkeeping for
            // cached writes into the kernel, so it is only advertised on a
            // read-write mount, where that bookkeeping is ours to lose.
            // ENGRAM_WRITEBACK=0 turns it off. This is the one change here that
            // moves bookkeeping we own — a file's size and mtime for cached
            // writes — into the kernel, so it gets a switch an operator can
            // reach without rebuilding. It also costs about 8% on
            // metadata-heavy small-file work, against roughly 11x on
            // sequential writes, so a workload that is all the former has a
            // reason to use it.
            if std::env::var("ENGRAM_WRITEBACK").as_deref() != Ok("0") {
                let _ = config.add_capabilities(fuser::consts::FUSE_WRITEBACK_CACHE);
            }
        }

        // Log restored integrity level from superblock.
        {
            let st = self.read_state();
            let level = st.integrity.level();
            if level != crate::integrity::IntegrityLevel::Normal {
                warn!("init: restored integrity level {:?} from previous session", level);
            }
        }
        if !self.read_only && self.auto_snapshot {
            let mut st = self.write_state();
            if let Err(e) = try_auto_snapshot_mount(&mut st) {
                warn!("init: auto-snapshot on mount failed: {}", e);
                // Non-fatal: continue mount even if auto-snapshot fails.
            }
            // Prune old auto-snapshots if we exceed the limit.
            if self.max_auto_snapshots > 0 {
                if let Err(e) = prune_auto_snapshots(&mut st, self.max_auto_snapshots) {
                    warn!("init: auto-snapshot pruning failed: {}", e);
                    // Non-fatal: continue mount even if pruning fails.
                }
            }
        }
        Ok(())
    }

    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let name_str = match existing_name(name) {
            Ok(s) => s,
            Err(e) => { reply.error(e); return; }
        };

        debug!("lookup: parent={} name={:?}", parent, name_str);
        let mut st = self.write_state();

        let entry_result = {
            let FsState { ref dev, ref vol, ref omap, .. } = *st;
            vol.lookup_dir_entry_with_omap(dev, omap, parent, name_str)
        };

        match entry_result {
            Ok(Some(entry)) => match st.get_inode_cached(entry.inode_id) {
                Ok(inode) => {
                    reply.entry(&TTL, &inode_to_attr(&inode), GENERATION);
                }
                Err(_e) => {
                    // Stale dir entry: inode missing. Return synthetic attr so
                    // unlink/rmdir can proceed to clean it up.
                    warn!("lookup: stale entry {:?} -> inode {} missing, returning synthetic attr",
                          name_str, entry.inode_id);
                    let now = std::time::SystemTime::now();
                    let attr = fuser::FileAttr {
                        ino: entry.inode_id,
                        size: 0,
                        blocks: 0,
                        atime: now,
                        mtime: now,
                        ctime: now,
                        crtime: now,
                        kind: fuser::FileType::RegularFile,
                        perm: 0o644,
                        nlink: 1,
                        uid: 0,
                        gid: 0,
                        rdev: 0,
                        blksize: 4096,
                        flags: 0,
                    };
                    reply.entry(&TTL, &attr, GENERATION);
                }
            },
            Ok(None) => reply.error(libc::ENOENT),
            Err(e) => {
                warn!("lookup: dir entry failed: {}", e);
                reply.error(vol_err_to_errno(&e));
            }
        }
    }

    fn getattr(&mut self, _req: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        debug!("getattr: ino={}", ino);
        let mut st = self.write_state();

        match st.get_inode_cached(ino) {
            Ok(inode) => reply.attr(&TTL, &inode_to_attr(&inode)),
            Err(e) => {
                warn!("getattr: inode {} failed: {}", ino, e);
                reply.error(vol_err_to_errno(&e));
            }
        }
    }

    fn readdir(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        debug!("readdir: ino={} offset={}", ino, offset);
        let st = self.read_state();
        let FsState { ref dev, ref vol, ref omap, .. } = *st;

        // Build entry list: "." and ".." first, then real entries.
        // Offsets are 1-indexed (0 = start, offset N means "already saw N entries").
        let mut entries: Vec<(u64, FileType, String)> = Vec::new();
        entries.push((ino, FileType::Directory, ".".to_string()));
        // Simplified: ".." points to self for root, otherwise to parent.
        // Full parent tracking requires parent_id in inode — use self for now.
        entries.push((ino, FileType::Directory, "..".to_string()));

        // Tolerant listing: one unreadable node in a directory's B-tree used to
        // fail the whole readdir with EIO, so a directory with four intact
        // leaves and one torn one listed nothing at all — while every one of
        // those files was still openable by name, because a lookup descends a
        // single path and never touches the torn node. Nothing could enumerate
        // them: not ls, not cp -r, not a backup. Showing the survivors and
        // saying the rest is missing is strictly better than showing none.
        match vol.list_dir_entries_tolerant_with_omap(dev, omap, ino) {
            Ok((dir_entries, damage)) => {
                if !damage.is_clean() {
                    warn!("readdir: ino={} is damaged — listing the {} entries that \
                           still read, {} subtree(s) unreadable{}. Run \
                           `engram-fs fsck --repair` to relink what is missing.",
                          ino, dir_entries.len(), damage.unreadable_nodes,
                          damage.first_error.as_deref()
                              .map(|e| format!(" (first: {})", e)).unwrap_or_default());
                }
                for entry in dir_entries {
                    let ft = match entry.entry_type {
                        InodeType::File => FileType::RegularFile,
                        InodeType::Directory => FileType::Directory,
                        InodeType::Symlink => FileType::Symlink,
                    };
                    entries.push((entry.inode_id, ft, entry.name));
                }
            }
            Err(e) => {
                warn!("readdir: ino={} failed: {}", ino, e);
                reply.error(vol_err_to_errno(&e));
                return;
            }
        }

        // Emit entries starting from offset. Each entry gets offset = index+1.
        for (i, (entry_ino, ft, name)) in entries.iter().enumerate().skip(offset as usize) {
            // reply.add returns true when the buffer is full.
            if reply.add(*entry_ino, (i + 1) as i64, *ft, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&mut self, _req: &Request, ino: u64, flags: i32, reply: ReplyOpen) {
        debug!("open: ino={} flags={:#x}", ino, flags);

        let write_flags = libc::O_WRONLY | libc::O_RDWR | libc::O_APPEND | libc::O_TRUNC;
        if self.read_only && (flags & write_flags != 0) {
            reply.error(libc::EROFS);
            return;
        }

        {
            let mut handles = lock_status(&self.open_handles);
            handles.entry(ino).or_default().count += 1;
        }

        let mut st = self.write_state();

        match st.get_inode_cached(ino) {
            Ok(inode) => {
                if !inode.is_file() {
                    reply.error(libc::EISDIR);
                    return;
                }
                // Handle O_TRUNC: truncate file to 0 on open.
                if flags & libc::O_TRUNC != 0 {
                    let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;
                    if let Err(e) = vol.truncate_with_omap(dev, alloc, omap, ino, 0) {
                        warn!("open: truncate ino={} failed: {}", ino, e);
                        reply.error(vol_err_to_errno(&e));
                        return;
                    }
                    st.inode_cache.invalidate(ino);
                }
                reply.opened(0, 0);
            }
            Err(e) => reply.error(vol_err_to_errno(&e)),
        }
    }

    fn read(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        debug!("read: ino={} offset={} size={}", ino, offset, size);
        let st = self.read_state();

        let result = {
            let FsState { ref dev, ref alloc, ref vol, ref omap, .. } = *st;
            vol.read_at_with_omap(dev, alloc, omap, ino, offset as u64, size as u64)
        };

        match result {
            Ok(data) => reply.data(&data),
            Err(ref e @ VolumeError::DataChecksumMismatch { addr, .. }) => {
                warn!("read: ino={} data CRC32C mismatch at block {} (integrity level: {:?})",
                      ino, addr, st.integrity.level());
                st.integrity.report_anomaly();
                reply.error(vol_err_to_errno(e));
            }
            Err(e) => {
                warn!("read: ino={} failed: {}", ino, e);
                reply.error(vol_err_to_errno(&e));
            }
        }
    }

    fn statfs(&mut self, _req: &Request, _ino: u64, reply: ReplyStatfs) {
        debug!("statfs");
        let st = self.read_state();

        // Per-volume quota: if quota > 0, report quota as total, quota-used as free.
        // Otherwise report container-level stats minus other volumes' reserves.
        let quota = st.vol.quota_blocks();
        let (total, free) = if quota > 0 {
            let used = st.vol.used_blocks();
            (quota, quota.saturating_sub(used))
        } else {
            let container_free = st.alloc.free_count();
            // Subtract space reserved by other volumes.
            let available = container_free.saturating_sub(st.other_reserves_sum);
            (st.alloc.total_blocks(), available)
        };

        reply.statfs(
            total,              // total data blocks
            free,               // free blocks
            free,               // available blocks (non-root)
            0,                  // total inodes (0 = not tracked)
            0,                  // free inodes
            BLOCK_SIZE as u32,  // block size
            MAX_NAME_LEN as u32, // max name length
            BLOCK_SIZE as u32,  // fragment size
        );
    }

    fn opendir(&mut self, _req: &Request, ino: u64, _flags: i32, reply: ReplyOpen) {
        debug!("opendir: ino={}", ino);
        let mut st = self.write_state();
        match st.get_inode_cached(ino) {
            Ok(inode) => {
                if !inode.is_dir() {
                    reply.error(libc::ENOTDIR);
                } else {
                    reply.opened(0, 0);
                }
            }
            Err(e) => reply.error(vol_err_to_errno(&e)),
        }
    }

    // ── Write operations ─────────────────────────────────────────────

    fn setattr(
        &mut self, _req: &Request, ino: u64, mode: Option<u32>,
        uid: Option<u32>, gid: Option<u32>, size: Option<u64>,
        atime: Option<fuser::TimeOrNow>, mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<SystemTime>, _fh: Option<u64>, crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>, _bkuptime: Option<SystemTime>,
        _flags: Option<u32>, reply: ReplyAttr,
    ) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let mut st = self.write_state();

        // Handle truncate (size change).
        if let Some(new_size) = size {
            debug!("setattr: ino={} truncate to {}", ino, new_size);
            let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;
            if let Err(e) = vol.truncate_with_omap(dev, alloc, omap, ino, new_size) {
                warn!("setattr: truncate ino={} failed: {}", ino, e);
                reply.error(vol_err_to_errno(&e));
                return;
            }
        }

        // Handle mode/uid/gid changes.
        if mode.is_some() || uid.is_some() || gid.is_some() {
            let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;
            match vol.get_inode_with_omap(dev, omap, ino) {
                Ok(mut inode) => {
                    if let Some(m) = mode {
                        inode.mode = m;
                    }
                    if let Some(u) = uid {
                        inode.uid = u;
                    }
                    if let Some(g) = gid {
                        inode.gid = g;
                    }
                    inode.changed = crate::inode::now_ns();
                    if let Err(e) = vol.update_inode_with_omap(dev, alloc, omap, &inode) {
                        warn!("setattr: update mode/uid/gid ino={} failed: {}", ino, e);
                        reply.error(vol_err_to_errno(&e));
                        return;
                    }
                }
                Err(e) => {
                    reply.error(vol_err_to_errno(&e));
                    return;
                }
            }
        }

        // Handle explicit timestamp changes (atime/mtime/crtime via utimensat/touch).
        // POSIX: ctime is kernel-managed, not user-settable — _ctime stays ignored.
        if atime.is_some() || mtime.is_some() || crtime.is_some() {
            let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;
            match vol.get_inode_with_omap(dev, omap, ino) {
                Ok(mut inode) => {
                    if let Some(a) = atime {
                        inode.accessed = time_or_now_to_ns(a);
                    }
                    if let Some(m) = mtime {
                        inode.modified = time_or_now_to_ns(m);
                    }
                    if let Some(cr) = crtime {
                        inode.created = system_time_to_ns(cr);
                    }
                    inode.changed = crate::inode::now_ns();
                    if let Err(e) = vol.update_inode_with_omap(dev, alloc, omap, &inode) {
                        warn!("setattr: update timestamps ino={} failed: {}", ino, e);
                        reply.error(vol_err_to_errno(&e));
                        return;
                    }
                }
                Err(e) => {
                    reply.error(vol_err_to_errno(&e));
                    return;
                }
            }
        }

        let changed = size.is_some() || mode.is_some() || uid.is_some() || gid.is_some()
            || atime.is_some() || mtime.is_some() || crtime.is_some();

        if changed {
            st.inode_cache.invalidate(ino);
        }

        st.maybe_checkpoint_for_pressure();
        if self.paranoid && changed {
            if let Err(e) = st.checkpoint() {
                warn!("setattr: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        match st.get_inode_cached(ino) {
            Ok(inode) => reply.attr(&TTL, &inode_to_attr(&inode)),
            Err(e) => reply.error(vol_err_to_errno(&e)),
        }
    }

    fn create(
        &mut self, req: &Request, parent: u64, name: &OsStr,
        mode: u32, _umask: u32, flags: i32, reply: fuser::ReplyCreate,
    ) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let name_str = match entry_name(name) {
            Ok(s) => s,
            Err(e) => { reply.error(e); return; }
        };
        debug!("create: parent={} name={:?} flags={:#x} mode={:#o}", parent, name_str, flags, mode);

        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

        // Create file inode with mode/uid/gid from request.
        let mut inode = match vol.create_inode_with_omap(dev, alloc, omap, InodeType::File) {
            Ok(i) => i,
            Err(e) => {
                warn!("create: inode alloc failed: {}", e);
                reply.error(vol_err_to_errno(&e));
                return;
            }
        };
        inode.mode = mode;
        inode.uid = req.uid();
        inode.gid = req.gid();
        if let Err(e) = vol.update_inode_with_omap(dev, alloc, omap, &inode) {
            let _ = vol.delete_inode_with_omap(dev, alloc, omap, inode.id);
            warn!("create: update inode mode failed: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        // Per-file encryption: mark new files as encrypted when volume uses mode 2.
        if vol.record.encryption_mode == 2 && vol.per_file_vek.is_some() {
            if let Err(e) = vol.encrypt_inode_with_omap(dev, alloc, omap, inode.id) {
                let _ = vol.delete_inode_with_omap(dev, alloc, omap, inode.id);
                warn!("create: encrypt inode failed: {}", e);
                reply.error(vol_err_to_errno(&e));
                return;
            }
            // Refresh inode to pick up encrypted flag + xattr changes.
            inode = match vol.get_inode_with_omap(dev, omap, inode.id) {
                Ok(i) => i,
                Err(e) => {
                    warn!("create: re-read inode failed: {}", e);
                    reply.error(vol_err_to_errno(&e));
                    return;
                }
            };
        }

        if let Err(e) = vol.add_dir_entry_with_omap(dev, alloc, omap, parent,
            name_str, inode.id, InodeType::File)
        {
            // Rollback: delete the orphan inode.
            let _ = vol.delete_inode_with_omap(dev, alloc, omap, inode.id);
            warn!("create: add dir entry failed: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        st.inode_cache.invalidate(parent);

        st.maybe_checkpoint_for_pressure();
        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("create: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        let attr = inode_to_attr(&inode);
        // fh=0 (stateless), flags=0.
        reply.created(&TTL, &attr, GENERATION, 0, 0);
        info!("create: parent={} name={:?} → ino={}", parent, name_str, inode.id);
    }

    fn write(
        &mut self, _req: &Request, ino: u64, _fh: u64, offset: i64,
        data: &[u8], _write_flags: u32, _flags: i32, _lock_owner: Option<u64>,
        reply: fuser::ReplyWrite,
    ) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        debug!("write: ino={} offset={} len={}", ino, offset, data.len());
        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

        match vol.write_at_with_omap(dev, alloc, omap, ino, offset as u64, data) {
            Ok(written) => {
                st.inode_cache.invalidate(ino);
                reply.written(written as u32);
            }
            Err(e) => {
                warn!("write: ino={} failed: {}", ino, e);
                reply.error(vol_err_to_errno(&e));
            }
        }
        // No checkpoint here — durability via fsync. Matches POSIX.
        // But CoW of committed blocks defers their old copies — bound the
        // backlog so heavy rewrite sessions don't pin the free pool.
        st.maybe_checkpoint_for_pressure();
    }

    fn fsync(
        &mut self, _req: &Request, ino: u64, _fh: u64, _datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        debug!("fsync: ino={}", ino);
        let mut st = self.write_state();
        match st.checkpoint() {
            Ok(()) => reply.ok(),
            Err(e) => {
                warn!("fsync: checkpoint failed: {}", e);
                reply.error(libc::EIO);
            }
        }
    }

    /// POSIX: after fsync() on a directory fd, entries created or removed in it
    /// must survive a power cut. Without this the editor idiom
    /// (write tmp -> fsync -> rename -> fsync(dir)) reported success and then
    /// silently reverted — the whole point of the idiom is that last step.
    fn fsyncdir(
        &mut self, _req: &Request, ino: u64, _fh: u64, _datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        debug!("fsyncdir: ino={}", ino);
        let mut st = self.write_state();
        match st.checkpoint() {
            Ok(()) => reply.ok(),
            Err(e) => {
                warn!("fsyncdir: checkpoint failed: {}", e);
                reply.error(libc::EIO);
            }
        }
    }

    fn flush(
        &mut self, _req: &Request, ino: u64, _fh: u64, _lock_owner: u64,
        reply: fuser::ReplyEmpty,
    ) {
        debug!("flush: ino={} (no-op)", ino);
        reply.ok();
    }

    fn release(
        &mut self, _req: &Request, ino: u64, _fh: u64, _flags: i32,
        _lock_owner: Option<u64>, _flush: bool, reply: fuser::ReplyEmpty,
    ) {
        debug!("release: ino={}", ino);

        // Was this the last descriptor on an unlinked inode? Then its storage
        // is finally free to go.
        let finalize = {
            let mut handles = lock_status(&self.open_handles);
            match handles.get_mut(&ino) {
                Some(state) => {
                    state.count = state.count.saturating_sub(1);
                    let done = state.count == 0;
                    let orphaned = state.orphaned;
                    if done {
                        handles.remove(&ino);
                    }
                    done && orphaned
                }
                None => false,
            }
        };

        if finalize {
            let mut st = self.write_state();
            let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;
            match vol.get_inode_with_omap(dev, omap, ino) {
                Ok(inode) => match delete_then_release(dev, alloc, vol, omap, &inode) {
                    Err(DeleteError::Delete(e)) =>
                        warn!("release: deleting unlinked ino={} failed: {}", ino, e),
                    Err(DeleteError::Release(e)) =>
                        warn!("release: freeing unlinked ino={} failed: {}", ino, e),
                    Ok(()) => debug!("release: deleted unlinked ino={} (last handle closed)", ino),
                },
                Err(e) => warn!("release: unlinked ino={} vanished: {}", ino, e),
            }
            st.inode_cache.invalidate(ino);
        }

        reply.ok();
    }

    fn mkdir(
        &mut self, req: &Request, parent: u64, name: &OsStr,
        mode: u32, _umask: u32, reply: ReplyEntry,
    ) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let name_str = match entry_name(name) {
            Ok(s) => s,
            Err(e) => { reply.error(e); return; }
        };
        debug!("mkdir: parent={} name={:?} mode={:#o}", parent, name_str, mode);

        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

        let mut inode = match vol.create_inode_with_omap(dev, alloc, omap, InodeType::Directory) {
            Ok(i) => i,
            Err(e) => {
                warn!("mkdir: inode alloc failed: {}", e);
                reply.error(vol_err_to_errno(&e));
                return;
            }
        };
        inode.mode = mode;
        inode.uid = req.uid();
        inode.gid = req.gid();
        if let Err(e) = vol.update_inode_with_omap(dev, alloc, omap, &inode) {
            let _ = vol.delete_inode_with_omap(dev, alloc, omap, inode.id);
            warn!("mkdir: update inode mode failed: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        if let Err(e) = vol.add_dir_entry_with_omap(dev, alloc, omap, parent,
            name_str, inode.id, InodeType::Directory)
        {
            let _ = vol.delete_inode_with_omap(dev, alloc, omap, inode.id);
            warn!("mkdir: add dir entry failed: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        st.inode_cache.invalidate(parent);

        st.maybe_checkpoint_for_pressure();
        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("mkdir: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        reply.entry(&TTL, &inode_to_attr(&inode), GENERATION);
        info!("mkdir: parent={} name={:?} → ino={}", parent, name_str, inode.id);
    }

    fn unlink(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: fuser::ReplyEmpty) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let name_str = match existing_name(name) {
            Ok(s) => s,
            Err(e) => { reply.error(e); return; }
        };
        debug!("unlink: parent={} name={:?}", parent, name_str);

        // Resolve first so we can consult the open-handle table before the
        // state lock is destructured.
        let target_ino = {
            let st = self.read_state();
            match st.vol.lookup_dir_entry_with_omap(&st.dev, &st.omap, parent, name_str) {
                Ok(Some(e)) => Some(e.inode_id),
                _ => None,
            }
        };
        let still_open = match target_ino {
            Some(ino) => {
                let mut handles = lock_status(&self.open_handles);
                match handles.get_mut(&ino) {
                    Some(state) if state.count > 0 => { state.orphaned = true; true }
                    _ => false,
                }
            }
            None => false,
        };

        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

        // Remove dir entry first.
        let entry = match vol.remove_dir_entry_with_omap(dev, alloc, omap, parent, name_str) {
            Ok(e) => e,
            Err(e) => {
                warn!("unlink: remove dir entry failed: {}", e);
                reply.error(vol_err_to_errno(&e));
                return;
            }
        };

        // Handle inode lifecycle based on link_count.
        // If inode is missing (stale dir entry), skip — dir entry already removed above.
        match vol.get_inode_with_omap(dev, omap, entry.inode_id) {
            Ok(mut inode) => {
                inode.link_count = inode.link_count.saturating_sub(1);
                inode.changed = crate::inode::now_ns();

                if inode.link_count == 0 {
                    // POSIX: an unlinked file lives until its last descriptor
                    // closes. Deleting here made a reader's next read() return
                    // EIO with the bytes already freed — and freed blocks are
                    // reallocatable, so the reader could even see another
                    // file's data. Defer to release() when anyone still has it
                    // open; a crash in that window leaves orphan blocks, which
                    // fsck reclaims.
                    if still_open {
                        inode.link_count = 0;
                        if let Err(e) = vol.update_inode_with_omap(dev, alloc, omap, &inode) {
                            warn!("unlink: marking ino={} orphaned failed: {}", inode.id, e);
                            reply.error(vol_err_to_errno(&e));
                            return;
                        }
                        debug!("unlink: ino={} still open, deletion deferred", inode.id);
                    } else {
                        // Last link removed: delete the inode, then release its blocks.
                        match delete_then_release(dev, alloc, vol, omap, &inode) {
                            Err(DeleteError::Delete(e)) => {
                                warn!("unlink: delete inode {} failed: {}", entry.inode_id, e);
                                reply.error(vol_err_to_errno(&e));
                                return;
                            }
                            Err(DeleteError::Release(e)) => {
                                warn!("unlink: release blocks for ino={} failed: {}", inode.id, e);
                                reply.error(libc::EIO);
                                return;
                            }
                            Ok(()) => {}
                        }
                    }
                } else {
                    // Other links remain: just persist the decremented link_count.
                    if let Err(e) = vol.update_inode_with_omap(dev, alloc, omap, &inode) {
                        warn!("unlink: update inode {} failed: {}", inode.id, e);
                        reply.error(vol_err_to_errno(&e));
                        return;
                    }
                }
            }
            Err(_e) => {
                warn!("unlink: inode {} missing (stale entry cleaned)", entry.inode_id);
                // Dir entry already removed above — nothing more to do.
            }
        }

        st.inode_cache.invalidate(entry.inode_id);
        st.inode_cache.invalidate(parent);

        st.maybe_checkpoint_for_pressure();
        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("unlink: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        info!("unlink: parent={} name={:?} ino={}", parent, name_str, entry.inode_id);
        reply.ok();
    }

    fn rmdir(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: fuser::ReplyEmpty) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let name_str = match existing_name(name) {
            Ok(s) => s,
            Err(e) => { reply.error(e); return; }
        };
        debug!("rmdir: parent={} name={:?}", parent, name_str);

        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

        // Lookup to get inode_id and verify it's a directory.
        let entry = match vol.lookup_dir_entry_with_omap(dev, omap, parent, name_str) {
            Ok(Some(e)) => e,
            Ok(None) => { reply.error(libc::ENOENT); return; }
            Err(e) => { reply.error(vol_err_to_errno(&e)); return; }
        };
        if entry.entry_type != InodeType::Directory {
            reply.error(libc::ENOTDIR);
            return;
        }

        // If inode exists, check directory is empty. If inode missing, skip check
        // (stale entry — just remove the dir entry from parent).
        let inode_exists = match vol.get_inode_with_omap(dev, omap, entry.inode_id) {
            Ok(_) => {
                // Check directory is empty.
                match vol.list_dir_entries_with_omap(dev, omap, entry.inode_id) {
                    Ok(entries) if !entries.is_empty() => {
                        reply.error(libc::ENOTEMPTY);
                        return;
                    }
                    Err(e) => {
                        warn!("rmdir: list entries failed: {}", e);
                        reply.error(vol_err_to_errno(&e));
                        return;
                    }
                    _ => {} // empty — proceed
                }
                true
            }
            Err(_) => {
                warn!("rmdir: inode {} missing (stale dir entry)", entry.inode_id);
                false
            }
        };

        // Remove dir entry from parent.
        if let Err(e) = vol.remove_dir_entry_with_omap(dev, alloc, omap, parent, name_str) {
            warn!("rmdir: remove dir entry failed: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        // Delete the directory inode (skip if already missing).
        if inode_exists {
            if let Err(e) = vol.delete_inode_with_omap(dev, alloc, omap, entry.inode_id) {
                warn!("rmdir: delete inode {} failed: {}", entry.inode_id, e);
                reply.error(vol_err_to_errno(&e));
                return;
            }
        }

        st.inode_cache.invalidate(entry.inode_id);
        st.inode_cache.invalidate(parent);

        st.maybe_checkpoint_for_pressure();
        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("rmdir: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        info!("rmdir: parent={} name={:?} ino={}", parent, name_str, entry.inode_id);
        reply.ok();
    }

    fn rename(
        &mut self, _req: &Request, parent: u64, name: &OsStr,
        newparent: u64, newname: &OsStr, _flags: u32, reply: fuser::ReplyEmpty,
    ) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let old_name = match existing_name(name) {
            Ok(s) => s,
            Err(e) => { reply.error(e); return; }
        };
        let new_name = match entry_name(newname) {
            Ok(s) => s,
            Err(e) => { reply.error(e); return; }
        };
        debug!("rename: {}/{} → {}/{}", parent, old_name, newparent, new_name);

        let mut st = self.write_state();
        let mut replaced_target: Option<u64> = None;

        {
            let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

            // Source must exist (also needed for the type checks below).
            let src_entry = match vol.lookup_dir_entry_with_omap(dev, omap, parent, old_name) {
                Ok(Some(e)) => e,
                Ok(None) => { reply.error(libc::ENOENT); return; }
                Err(e) => { reply.error(vol_err_to_errno(&e)); return; }
            };

            // POSIX checks on an existing target — BEFORE mutating anything.
            // rename over a non-empty directory used to silently delete it,
            // orphaning its whole subtree.
            let target = match vol.lookup_dir_entry_with_omap(dev, omap, newparent, new_name) {
                Ok(t) => t,
                Err(e) => { reply.error(vol_err_to_errno(&e)); return; }
            };
            if let Some(ref existing) = target {
                let src_is_dir = src_entry.entry_type == InodeType::Directory;
                let tgt_is_dir = existing.entry_type == InodeType::Directory;
                if src_is_dir && !tgt_is_dir {
                    reply.error(libc::ENOTDIR);
                    return;
                }
                if !src_is_dir && tgt_is_dir {
                    reply.error(libc::EISDIR);
                    return;
                }
                if tgt_is_dir {
                    match vol.list_dir_entries_with_omap(dev, omap, existing.inode_id) {
                        Ok(entries) if !entries.is_empty() => {
                            reply.error(libc::ENOTEMPTY);
                            return;
                        }
                        Err(e) => { reply.error(vol_err_to_errno(&e)); return; }
                        _ => {}
                    }
                }
            }

            // Reserve the whole compound operation's space BEFORE touching
            // anything. rename replaces the target by unlinking it first, so an
            // allocation failure halfway (ENOSPC on a CoW of a B-tree node)
            // used to leave the destination DELETED and the rename undone —
            // an editor saving onto a full disk destroyed the file it was
            // saving. Four tree mutations at BTREE_WRITE_OVERHEAD each.
            const RENAME_DEMAND: u64 = 4 * 8;
            if let Err(e) = alloc.ensure_available(RENAME_DEMAND) {
                warn!("rename: refusing, not enough space: {}", e);
                reply.error(libc::ENOSPC);
                return;
            }

            // Unlink the target (POSIX: atomically replaced). Same-directory
            // renames replace too — rename_dir_entry used to return EEXIST,
            // which broke every editor's write-tmp-then-rename save pattern.
            if let Some(existing) = target {
                if let Err(e) = vol.remove_dir_entry_with_omap(dev, alloc, omap, newparent, new_name) {
                    reply.error(vol_err_to_errno(&e));
                    return;
                }
                if let Ok(mut old_inode) = vol.get_inode_with_omap(dev, omap, existing.inode_id) {
                    old_inode.link_count = old_inode.link_count.saturating_sub(1);
                    old_inode.changed = crate::inode::now_ns();
                    if old_inode.link_count == 0 {
                        let _ = delete_then_release(dev, alloc, vol, omap, &old_inode);
                    } else {
                        let _ = vol.update_inode_with_omap(dev, alloc, omap, &old_inode);
                    }
                }
                replaced_target = Some(existing.inode_id);
            }

            if parent == newparent {
                if let Err(e) = vol.rename_dir_entry_with_omap(dev, alloc, omap, parent, old_name, new_name) {
                    warn!("rename: same-dir failed: {}", e);
                    reply.error(vol_err_to_errno(&e));
                    return;
                }
            } else {
                // Cross-directory: remove from old parent, add to new parent.
                let entry = match vol.remove_dir_entry_with_omap(dev, alloc, omap, parent, old_name) {
                    Ok(e) => e,
                    Err(e) => {
                        warn!("rename: remove old entry failed: {}", e);
                        reply.error(vol_err_to_errno(&e));
                        return;
                    }
                };

                if let Err(e) = vol.add_dir_entry_with_omap(dev, alloc, omap, newparent,
                    new_name, entry.inode_id, entry.entry_type)
                {
                    // Attempt rollback: re-add to old parent.
                    let _ = vol.add_dir_entry_with_omap(dev, alloc, omap, parent,
                        old_name, entry.inode_id, entry.entry_type);
                    warn!("rename: add new entry failed: {}", e);
                    reply.error(vol_err_to_errno(&e));
                    return;
                }
            }
        }

        // The demoted target may survive via another hard link — its cached
        // nlink/ctime are stale now.
        if let Some(ino) = replaced_target {
            st.inode_cache.invalidate(ino);
        }
        st.inode_cache.invalidate(parent);
        if newparent != parent { st.inode_cache.invalidate(newparent); }

        st.maybe_checkpoint_for_pressure();
        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("rename: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        info!("rename: {}/{} → {}/{}", parent, old_name, newparent, new_name);
        reply.ok();
    }

    // ── Copy file range (reflink clone) ────────────────────────────

    fn copy_file_range(
        &mut self, _req: &Request,
        src_ino: u64, _src_fh: u64, src_offset: i64,
        dest_ino: u64, _dest_fh: u64, dest_offset: i64,
        len: u64, _flags: u32,
        reply: fuser::ReplyWrite,
    ) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }

        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, ref sb, .. } = *st;

        // Unsupported flags → EINVAL (argument error, not capability gap).
        if _flags != 0 {
            reply.error(libc::EINVAL);
            return;
        }

        let src_off = src_offset as u64;
        let dest_off = dest_offset as u64;

        // Full-file clone fast path: offsets both 0 and len covers entire file.
        if src_off == 0 && dest_off == 0 {
            let source = match vol.get_inode_with_omap(dev, omap, src_ino) {
                Ok(i) => i,
                Err(e) => {
                    warn!("copy_file_range: get source ino={} failed: {}", src_ino, e);
                    reply.error(vol_err_to_errno(&e));
                    return;
                }
            };
            // The fast path replaces the ENTIRE destination inode. POSIX says
            // bytes past dest_offset+len must survive — so it is only legal
            // when the destination has nothing past `len`. Cloning a 4 KB file
            // over a 1 MB file with len=4096 used to truncate away the megabyte.
            let dest_tail_safe = match vol.get_inode_with_omap(dev, omap, dest_ino) {
                Ok(d) => d.size <= len,
                Err(_) => false,
            };
            if len >= source.size && dest_tail_safe {
                debug!("copy_file_range: full-file reflink src={} dest={} size={}", src_ino, dest_ino, source.size);
                match clone_blocks_to_existing_with_omap(dev, alloc, vol, omap, src_ino, dest_ino) {
                    Ok(dest) => {
                        st.inode_cache.invalidate(dest_ino);
                        reply.written(dest.size as u32);
                        info!("copy_file_range: ino {} → ino {} ({} bytes, full reflink)", src_ino, dest_ino, dest.size);
                    }
                    Err(e) => {
                        warn!("copy_file_range: full clone failed: {}", e);
                        reply.error(libc::EIO);
                    }
                }
                if self.paranoid {
                    if let Err(e) = st.checkpoint() {
                        warn!("copy_file_range: checkpoint failed: {}", e);
                    }
                }
                return;
            }
        }

        // Partial range clone: share block-aligned extents, copy unaligned edges.
        debug!("copy_file_range: partial range src={} dest={} src_off={} dest_off={} len={}",
            src_ino, dest_ino, src_off, dest_off, len);

        match clone_range_with_omap(
            dev, alloc, vol, omap, src_ino, dest_ino,
            src_off, dest_off, len, sb.sampling_factor,
        ) {
            Ok(bytes_cloned) => {
                st.inode_cache.invalidate(dest_ino);
                reply.written(bytes_cloned as u32);
                info!("copy_file_range: ino {} → ino {} ({} bytes, partial reflink)", src_ino, dest_ino, bytes_cloned);
            }
            Err(e) => {
                warn!("copy_file_range: partial clone failed: {}", e);
                reply.error(libc::EIO);
            }
        }

        // Checkpoint if paranoid mode.
        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("copy_file_range: checkpoint failed: {}", e);
            }
        }
    }

    // ── Unsupported operations ───────────────────────────────────────

    fn mknod(
        &mut self, _req: &Request, _parent: u64, _name: &OsStr,
        _mode: u32, _umask: u32, _rdev: u32, reply: ReplyEntry,
    ) {
        reply.error(libc::ENOSYS);
    }

    fn symlink(
        &mut self, req: &Request, parent: u64, link_name: &OsStr,
        target: &std::path::Path, reply: ReplyEntry,
    ) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let name_str = match entry_name(link_name) {
            Ok(s) => s,
            Err(e) => { reply.error(e); return; }
        };
        let target_bytes = target.as_os_str().as_encoded_bytes();
        if target_bytes.is_empty() {
            reply.error(libc::EINVAL);
            return;
        }
        debug!("symlink: parent={} name={:?} target={:?}", parent, name_str, target);

        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

        // Create symlink inode.
        let mut inode = match vol.create_inode_with_omap(dev, alloc, omap, InodeType::Symlink) {
            Ok(i) => i,
            Err(e) => {
                warn!("symlink: inode alloc failed: {}", e);
                reply.error(vol_err_to_errno(&e));
                return;
            }
        };
        inode.uid = req.uid();
        inode.gid = req.gid();

        // Write target path as file data.
        if let Err(e) = vol.write_at_with_omap(dev, alloc, omap, inode.id, 0, target_bytes) {
            let _ = vol.delete_inode_with_omap(dev, alloc, omap, inode.id);
            warn!("symlink: write target failed: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        // Re-read inode (write_at updates size).
        inode = match vol.get_inode_with_omap(dev, omap, inode.id) {
            Ok(i) => i,
            Err(e) => {
                let _ = vol.delete_inode_with_omap(dev, alloc, omap, inode.id);
                reply.error(vol_err_to_errno(&e));
                return;
            }
        };

        // Add directory entry.
        if let Err(e) = vol.add_dir_entry_with_omap(dev, alloc, omap, parent,
            name_str, inode.id, InodeType::Symlink)
        {
            let _ = vol.delete_inode_with_omap(dev, alloc, omap, inode.id);
            warn!("symlink: add dir entry failed: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        st.inode_cache.invalidate(parent);

        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("symlink: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        reply.entry(&TTL, &inode_to_attr(&inode), GENERATION);
        info!("symlink: parent={} name={:?} target={:?} → ino={}", parent, name_str, target, inode.id);
    }

    fn readlink(&mut self, _req: &Request, ino: u64, reply: fuser::ReplyData) {
        debug!("readlink: ino={}", ino);
        let mut st = self.write_state();

        let inode = match st.get_inode_cached(ino) {
            Ok(i) => i,
            Err(e) => {
                reply.error(vol_err_to_errno(&e));
                return;
            }
        };
        if !inode.is_symlink() {
            reply.error(libc::EINVAL);
            return;
        }

        let size = inode.size;
        let FsState { ref dev, ref alloc, ref vol, ref omap, .. } = *st;
        match vol.read_at_with_omap(dev, alloc, omap, ino, 0, size) {
            Ok(data) => reply.data(&data),
            Err(e) => {
                warn!("readlink: ino={} read failed: {}", ino, e);
                reply.error(vol_err_to_errno(&e));
            }
        }
    }

    fn link(
        &mut self, _req: &Request, ino: u64, newparent: u64,
        newname: &OsStr, reply: ReplyEntry,
    ) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let new_name_str = match entry_name(newname) {
            Ok(s) => s,
            Err(e) => { reply.error(e); return; }
        };
        debug!("link: ino={} newparent={} newname={:?}", ino, newparent, new_name_str);

        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

        // Read existing inode.
        let mut inode = match vol.get_inode_with_omap(dev, omap, ino) {
            Ok(i) => i,
            Err(e) => {
                warn!("link: get inode {} failed: {}", ino, e);
                reply.error(vol_err_to_errno(&e));
                return;
            }
        };

        // Directories cannot be hard-linked (POSIX).
        if inode.is_dir() {
            reply.error(libc::EPERM);
            return;
        }

        // Increment link count and update timestamps.
        inode.link_count += 1;
        inode.changed = crate::inode::now_ns();
        if let Err(e) = vol.update_inode_with_omap(dev, alloc, omap, &inode) {
            warn!("link: update inode {} failed: {}", ino, e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        // Add new directory entry pointing to existing inode.
        if let Err(e) = vol.add_dir_entry_with_omap(
            dev, alloc, omap, newparent, new_name_str, ino, inode.inode_type,
        ) {
            // Rollback: decrement link_count.
            inode.link_count -= 1;
            let _ = vol.update_inode_with_omap(dev, alloc, omap, &inode);
            warn!("link: add dir entry failed: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        st.inode_cache.invalidate(ino);
        st.inode_cache.invalidate(newparent);

        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("link: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        info!("link: ino={} newparent={} newname={:?} nlink={}", ino, newparent, new_name_str, inode.link_count);
        reply.entry(&TTL, &inode_to_attr(&inode), GENERATION);
    }

    // ── Extended attribute operations ───────────────────────────────

    fn getxattr(
        &mut self, _req: &Request, ino: u64, name: &OsStr, size: u32,
        reply: fuser::ReplyXattr,
    ) {
        let name_str = match name.to_str() {
            Some(s) => s,
            None => { reply.error(libc::EINVAL); return; }
        };
        debug!("getxattr: ino={} name={:?} size={}", ino, name_str, size);

        // Virtual xattr: engram.shared_blocks
        if name_str == VIRTUAL_XATTR_SHARED_BLOCKS {
            let st = self.read_state();
            let FsState { ref dev, ref alloc, ref vol, ref omap, .. } = *st;
            match vol.get_inode_with_omap(dev, omap, ino) {
                Ok(inode) => {
                    let mut shared = 0u64;
                    for addr in inode.all_block_addrs() {
                        if alloc.refcount(addr).unwrap_or(1) > 1 {
                            shared += 1;
                        }
                    }
                    let value = shared.to_string();
                    let value_bytes = value.as_bytes();
                    if size == 0 {
                        reply.size(value_bytes.len() as u32);
                    } else if (size as usize) < value_bytes.len() {
                        reply.error(libc::ERANGE);
                    } else {
                        reply.data(value_bytes);
                    }
                }
                Err(e) => {
                    warn!("getxattr shared_blocks: {}", e);
                    reply.error(vol_err_to_errno(&e));
                }
            }
            return;
        }

        // Virtual xattr: engram.defrag_status (root inode only)
        if name_str == VIRTUAL_XATTR_DEFRAG_STATUS && ino == 1 {
            let ds = lock_status(&self.defrag_status);
            let value = format!("{}", *ds);
            let value_bytes = value.as_bytes();
            if size == 0 {
                reply.size(value_bytes.len() as u32);
            } else if (size as usize) < value_bytes.len() {
                reply.error(libc::ERANGE);
            } else {
                reply.data(value_bytes);
            }
            return;
        }

        // Virtual xattr: engram.fsck_status (root inode only)
        if name_str == VIRTUAL_XATTR_FSCK_STATUS && ino == 1 {
            let fs = lock_status(&self.fsck_status);
            let value = format!("{}", *fs);
            let value_bytes = value.as_bytes();
            if size == 0 {
                reply.size(value_bytes.len() as u32);
            } else if (size as usize) < value_bytes.len() {
                reply.error(libc::ERANGE);
            } else {
                reply.data(value_bytes);
            }
            return;
        }

        let st = self.read_state();
        let FsState { ref dev, ref vol, ref omap, .. } = *st;

        match visible_stored_xattr(dev, vol, omap, ino, name_str) {
            Ok(Some(value)) => {
                if size == 0 {
                    reply.size(value.len() as u32);
                } else if (size as usize) < value.len() {
                    reply.error(libc::ERANGE);
                } else {
                    reply.data(&value);
                }
            }
            Ok(None) => reply.error(libc::ENODATA),
            Err(e) => {
                warn!("getxattr: {}", e);
                reply.error(vol_err_to_errno(&e));
            }
        }
    }

    fn setxattr(
        &mut self, _req: &Request, ino: u64, name: &OsStr, value: &[u8],
        flags: i32, _position: u32, reply: fuser::ReplyEmpty,
    ) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let name_str = match name.to_str() {
            Some(s) => s,
            None => { reply.error(libc::EINVAL); return; }
        };
        debug!("setxattr: ino={} name={:?} value_len={} flags={:#x}", ino, name_str, value.len(), flags);

        // Virtual xattrs are read-only.
        if name_str == VIRTUAL_XATTR_SHARED_BLOCKS
            || name_str == VIRTUAL_XATTR_DEFRAG_STATUS
            || name_str == VIRTUAL_XATTR_FSCK_STATUS
        {
            reply.error(libc::EPERM);
            return;
        }

        // Virtual control xattr: engram.defrag_trigger (root inode only)
        if name_str == VIRTUAL_XATTR_DEFRAG_TRIGGER && ino == 1 {
            let cmd = std::str::from_utf8(value).unwrap_or("").trim();
            let (threshold, analyze_only) = parse_defrag_command(cmd);
            self.run_online_defrag(threshold, analyze_only);
            reply.ok();
            return;
        }

        // defrag_trigger on non-root inode → EPERM
        if name_str == VIRTUAL_XATTR_DEFRAG_TRIGGER {
            reply.error(libc::EPERM);
            return;
        }

        // Virtual control xattr: engram.fsck_trigger (root inode only)
        if name_str == VIRTUAL_XATTR_FSCK_TRIGGER && ino == 1 {
            let cmd = std::str::from_utf8(value).unwrap_or("").trim();
            let include_scrub = parse_fsck_command(cmd);
            self.run_online_fsck(include_scrub);
            reply.ok();
            return;
        }

        // fsck_trigger on non-root inode → EPERM
        if name_str == VIRTUAL_XATTR_FSCK_TRIGGER {
            reply.error(libc::EPERM);
            return;
        }

        // engram.* is the filesystem's namespace: engram.fek_id IS the file's
        // encryption key derivation and engram.compression IS the block map.
        // One `setfattr -x engram.fek_id` used to render an encrypted file
        // permanently undecryptable.
        if name_str.starts_with("engram.") {
            reply.error(libc::EPERM);
            return;
        }

        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

        if let Err(e) = vol.set_xattr_with_omap(dev, alloc, omap, ino, name_str, value, flags as u32) {
            warn!("setxattr: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        st.inode_cache.invalidate(ino);

        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("setxattr: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        reply.ok();
    }

    fn listxattr(&mut self, _req: &Request, ino: u64, size: u32, reply: fuser::ReplyXattr) {
        debug!("listxattr: ino={} size={}", ino, size);

        let st = self.read_state();
        let FsState { ref dev, ref vol, ref omap, .. } = *st;

        match visible_stored_xattr_names(dev, vol, omap, ino) {
            Ok(names) => {
                // Inject virtual xattrs for discoverability.
                let mut virt_names: Vec<&str> = vec![VIRTUAL_XATTR_SHARED_BLOCKS];
                if ino == 1 {
                    virt_names.push(VIRTUAL_XATTR_DEFRAG_TRIGGER);
                    virt_names.push(VIRTUAL_XATTR_DEFRAG_STATUS);
                    virt_names.push(VIRTUAL_XATTR_FSCK_TRIGGER);
                    virt_names.push(VIRTUAL_XATTR_FSCK_STATUS);
                }
                // NUL-separated list of names (each name + NUL terminator).
                let total_size: usize = names.iter().map(|n| n.len() + 1).sum::<usize>()
                    + virt_names.iter().map(|n| n.len() + 1).sum::<usize>();
                if size == 0 {
                    reply.size(total_size as u32);
                } else if (size as usize) < total_size {
                    reply.error(libc::ERANGE);
                } else {
                    let mut buf = Vec::with_capacity(total_size);
                    for name in &names {
                        buf.extend_from_slice(name.as_bytes());
                        buf.push(0);
                    }
                    for vn in &virt_names {
                        buf.extend_from_slice(vn.as_bytes());
                        buf.push(0);
                    }
                    reply.data(&buf);
                }
            }
            Err(e) => {
                warn!("listxattr: {}", e);
                reply.error(vol_err_to_errno(&e));
            }
        }
    }

    fn removexattr(&mut self, _req: &Request, ino: u64, name: &OsStr, reply: fuser::ReplyEmpty) {
        if self.read_only {
            reply.error(libc::EROFS);
            return;
        }
        let name_str = match name.to_str() {
            Some(s) => s,
            None => { reply.error(libc::EINVAL); return; }
        };
        debug!("removexattr: ino={} name={:?}", ino, name_str);

        // Virtual xattrs cannot be removed — and neither can anything else in
        // the engram.* namespace: removing engram.fek_id would destroy the
        // file's key derivation, removing engram.compression its block map.
        if name_str.starts_with("engram.") {
            reply.error(libc::EPERM);
            return;
        }

        let mut st = self.write_state();
        let FsState { ref mut dev, ref mut alloc, ref mut vol, ref mut omap, .. } = *st;

        if let Err(e) = vol.remove_xattr_with_omap(dev, alloc, omap, ino, name_str) {
            warn!("removexattr: {}", e);
            reply.error(vol_err_to_errno(&e));
            return;
        }

        st.inode_cache.invalidate(ino);

        if self.paranoid {
            if let Err(e) = st.checkpoint() {
                warn!("removexattr: checkpoint failed: {}", e);
                reply.error(libc::EIO);
                return;
            }
        }

        reply.ok();
    }

    fn destroy(&mut self) {
        info!("destroy: final checkpoint on unmount");
        let mut checkpoint_failed: Option<String> = None;
        {
            let mut st = self.write_state();
            st.inode_cache.clear();
            if !self.read_only {
                // Auto-snapshot before final checkpoint.
                if self.auto_snapshot {
                    if let Err(e) = try_auto_snapshot_unmount(&mut st) {
                        warn!("destroy: auto-snapshot on unmount failed: {}", e);
                        // Non-fatal: continue with final checkpoint.
                    }
                }
                if let Err(e) = st.checkpoint_final() {
                    checkpoint_failed = Some(e);
                }
            }
        }

        // Release lock file (best-effort). Must happen before the exit below,
        // otherwise a failed unmount leaves a stale lock that blocks every
        // later offline command.
        if let Some(ref lock_path) = self.lock_file {
            release_lock_file(lock_path);
        }

        // A failed final checkpoint silently discards every metadata mutation
        // since the last one. Exiting 0 here told the supervisor/script that
        // the unmount was clean; it must see a failure instead.
        if let Some(reason) = checkpoint_failed {
            error!("destroy: FINAL CHECKPOINT FAILED: {} — all metadata written \
                    since the last checkpoint is LOST. Run `engram-fs fsck` before \
                    remounting.", reason);
            eprintln!("engram-fs: final checkpoint on unmount failed: {}", reason);
            eprintln!("engram-fs: metadata since the last checkpoint was NOT persisted");
            std::process::exit(3);
        }
        if self.poisoned.load(Ordering::SeqCst) {
            eprintln!("engram-fs: a FUSE operation panicked during this mount — \
                       run `engram-fs fsck` on the image");
        }
    }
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
fn try_auto_snapshot_mount(st: &mut FsState) -> Result<(), String> {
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
fn try_auto_snapshot_unmount(st: &mut FsState) -> Result<(), String> {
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
fn prune_auto_snapshots(st: &mut FsState, max_count: usize) -> Result<(), String> {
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

// ── Public API ──────────────────────────────────────────────────────

use crate::bitmap::bitmap_blocks_needed;
use crate::checkpoint::FIRST_DATA_BLOCK;
use crate::allocator::refcount_blocks_needed;
use crate::spaceherd::{cib_blocks_needed, cab_blocks_needed};

/// Format a new container image with a single volume.
///
/// Creates the image file, sets up allocator, formats the volume with a root
/// directory, commits a checkpoint, and flushes all metadata to disk.
///
/// Returns Ok(()) on success. The image is ready for `mount_readonly`.
/// Format an image whose data blocks are ALL checksummed.
///
/// The default samples one block in 64, so a scrub proves almost nothing about
/// data — a torn sector in an unsampled block reads back as wrong bytes with
/// every check reporting CLEAN. Full coverage closes that, at the cost of one
/// checksum-tree entry per block (~12 bytes per 4 KiB, so ~0.3% of capacity).
pub fn mkfs_checksummed(image_path: &str, block_count: u64) -> Result<(), String> {
    mkfs_with_sampling(image_path, block_count, 1)
}

pub fn mkfs(image_path: &str, block_count: u64) -> Result<(), String> {
    mkfs_with_sampling(image_path, block_count, crate::integrity::DEFAULT_SAMPLING_FACTOR)
}

fn mkfs_with_sampling(image_path: &str, block_count: u64, sampling_factor: u64) -> Result<(), String> {
    if block_count < 64 {
        return Err("minimum 64 blocks required".into());
    }

    let mut dev = BlockDevice::create(
        std::path::Path::new(image_path), block_count,
    ).map_err(|e| format!("create device: {}", e))?;

    // Layout: [checkpoint:64][bitmap:N][CIB:M][CAB:K][data...]
    let bitmap_start = FIRST_DATA_BLOCK; // after checkpoint ring
    let bitmap_blocks = bitmap_blocks_needed(block_count);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(block_count);
    let cab_blks = cab_blocks_needed(cib_blocks);
    let cab_start_addr = if cab_blks > 0 { cib_start + cib_blocks } else { 0 };
    let refcount_start = cib_start + cib_blocks + cab_blks; // legacy param, unused
    let refcount_blocks = refcount_blocks_needed(block_count);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + cab_blks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, block_count, cib_start);

    // Reserve metadata blocks (checkpoint slots + bitmap + CIB + CAB + refcount).
    // By address: these live at fixed offsets, and alloc() would spread them
    // across chunks, leaving the real metadata region marked free.
    for addr in 0..metadata_blocks {
        alloc.reserve(addr).map_err(|e| format!("reserve metadata: {}", e))?;
    }

    // Set up CAB if volume is large enough.
    if cab_blks > 0 {
        alloc.setup_cab(cab_start_addr, cab_blks);
    }

    // Format single volume (id=1, "root", no quota/reserve).
    // Each volume gets its own omap for independent snapshots.
    let mut vol_omap = ObjectMap::new(crate::omap::OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut vol_omap, 1, "root", 0, 0)
        .map_err(|e| format!("format volume: {}", e))?;
    vol.sync_record();

    // Flush per-volume omap to persist B-tree nodes.
    vol_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush volume omap: {}", e))?;

    // Update volume record with per-volume omap state.
    vol.record.omap_root = vol_omap.root();
    vol.record.next_oid = vol_omap.next_oid();

    // Create container-level omap for catalog B-trees.
    let mut container_omap = ObjectMap::new(crate::omap::OID_FIRST).plain();

    // Create volume catalog and register the root volume.
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record)
        .map_err(|e| format!("insert volume into catalog: {}", e))?;

    // Flush container omap to persist catalog node mappings.
    container_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // Build superblock.
    let mut sb = Superblock::new(
        block_count, bitmap_start, bitmap_blocks,
        refcount_start, refcount_blocks,
    );
    // Legacy single-volume fields (backward compat).
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = vol_omap.root();
    sb.next_oid = vol_omap.next_oid();
    // Multi-volume catalog.
    sb.volume_catalog_root = catalog.root();
    // Container omap.
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.cab_start = cab_start_addr;
    sb.cab_block_count = cab_blks;
    sb.sampling_factor = sampling_factor;

    // Flush allocator (bitmap + refcount tree + CIB) to disk.
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();

    // Commit checkpoint (writes to both slots on first format).
    checkpoint::checkpoint_format(&mut dev, &sb)
        .map_err(|e| format!("checkpoint: {}", e))?;

    dev.sync().map_err(|e| format!("sync: {}", e))?;

    Ok(())
}

/// Format a new encrypted container image with a single "root" volume.
///
/// Same as `mkfs` but generates a VEK and a volume UUID, wraps the VEK into
/// slot 0 of a v2 per-volume keybag (`VolumeKeybag`, `encryption_mode = 3`),
/// and records the keybag's whereabouts in the container keybag (CKB) the
/// superblock points at. Four blocks carry the hierarchy: VKB primary +
/// mirror, CKB primary + mirror — a torn write takes out at most one copy of
/// either, and the CKB holds no key material, only locators and the VEK
/// receipt. The VEK is installed into BlockDevice before writing volume data
/// blocks, so all data blocks are encrypted transparently on disk.
pub fn mkfs_encrypted(image_path: &str, block_count: u64, passphrase: &[u8]) -> Result<(), String> {
    use crate::crypto::{vek_id, CkbEntry, ContainerKeybag, VolumeKeybag, Vek,
                        SLOT_KIND_PASSPHRASE};
    use rand::RngCore;

    if block_count < 128 {
        return Err("minimum 128 blocks required for encrypted images".into());
    }

    let mut dev = BlockDevice::create(
        std::path::Path::new(image_path), block_count,
    ).map_err(|e| format!("create device: {}", e))?;

    // Layout: [checkpoint:64][bitmap:N][CIB:M][CAB:K][data...]
    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(block_count);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(block_count);
    let cab_blks = cab_blocks_needed(cib_blocks);
    let cab_start_addr = if cab_blks > 0 { cib_start + cib_blocks } else { 0 };
    let refcount_start = cib_start + cib_blocks + cab_blks;
    let refcount_blocks = refcount_blocks_needed(block_count);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + cab_blks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, block_count, cib_start);

    // Reserve metadata blocks (checkpoint slots + bitmap + CIB + CAB + refcount).
    // By address: these live at fixed offsets, and alloc() would spread them
    // across chunks, leaving the real metadata region marked free.
    for addr in 0..metadata_blocks {
        alloc.reserve(addr).map_err(|e| format!("reserve metadata: {}", e))?;
    }

    // Set up CAB if volume is large enough.
    if cab_blks > 0 {
        alloc.setup_cab(cab_start_addr, cab_blks);
    }

    // Create the v2 key hierarchy: a fresh VEK and volume UUID, the VEK
    // wrapped into slot 0 of a VolumeKeybag under the passphrase. The volume
    // UUID salts every slot's KDF, so key material can never be lifted across
    // volumes.
    let vek = Vek::generate();
    let mut volume_uuid = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut volume_uuid);
    let mut vkb = VolumeKeybag::new(volume_uuid);
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    vkb.slots_mut()[0]
        .fill(&volume_uuid, &vek, passphrase, SLOT_KIND_PASSPHRASE, b"", created)
        .map_err(|e| format!("create keybag: {}", e))?;
    vkb.vek_id = vek_id(&volume_uuid, &vek);
    vkb.set_generation(1);

    // Allocate four blocks: VKB primary + mirror, CKB primary + mirror. They
    // are in the data area, so they would be encrypted when written through
    // the volume slot. We write them BEFORE installing the VEK (and via the
    // container slot) so the keybags are stored as plaintext on disk —
    // readable without the key, which is the whole point of a keybag.
    let keybag_block = alloc.alloc().map_err(|e| format!("alloc keybag block: {}", e))?;
    let vkb_mirror = alloc.alloc().map_err(|e| format!("alloc keybag mirror: {}", e))?;
    let ckb_block = alloc.alloc().map_err(|e| format!("alloc container keybag: {}", e))?;
    let ckb_mirror = alloc.alloc().map_err(|e| format!("alloc container keybag mirror: {}", e))?;

    // Write both VKB copies (plaintext — no VEK installed yet).
    let vkb_data = vkb.to_block();
    dev.write_block_plain(keybag_block, &vkb_data)
        .map_err(|e| format!("write keybag: {}", e))?;
    dev.write_block_plain(vkb_mirror, &vkb_data)
        .map_err(|e| format!("write keybag mirror: {}", e))?;

    // The container keybag: one entry locating this volume's VKB pair plus
    // the VEK receipt. Written to both of its blocks.
    let mut ckb = ContainerKeybag::new();
    ckb.set_generation(1);
    ckb.upsert(CkbEntry {
        volume_uuid,
        vkb_block: keybag_block,
        vkb_mirror,
        vkb_generation: vkb.generation(),
        vek_id: vkb.vek_id,
        flags: 0,
    });
    let ckb_data = ckb.to_block();
    dev.write_block_plain(ckb_block, &ckb_data)
        .map_err(|e| format!("write container keybag: {}", e))?;
    dev.write_block_plain(ckb_mirror, &ckb_data)
        .map_err(|e| format!("write container keybag mirror: {}", e))?;

    // Encryption boundary: the container-layout frontier — the first block
    // past the fixed metadata region. The four keybag blocks live at or above
    // it (pool allocations) and went out through the container slot
    // (`write_block_plain`), so neither the cross-check nor the polarity
    // audit has anything to say about them; everything below the frontier is
    // container metadata by construction. Deriving it from the keybag block
    // instead would tie the boundary to wherever the allocator happened to
    // put the VKB — the migrated-volume bug `container_data_frontier`
    // documents. The boundary feeds only the transitional cross-check and
    // the polarity audit — no I/O decision reads it (the key ring decides).
    let encrypt_start = metadata_blocks;
    debug_assert_eq!(encrypt_start, container_data_frontier(block_count),
        "mkfs reserves exactly the fixed region the frontier recomputes");

    // Install VEK so all subsequent volume-class writes are encrypted.
    dev.set_encryption_key(vek, encrypt_start);

    // Format single volume (id=1, "root", no quota/reserve, encrypted).
    let mut vol_omap = ObjectMap::new(crate::omap::OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut vol_omap, 1, "root", 0, 0)
        .map_err(|e| format!("format volume: {}", e))?;
    vol.sync_record();

    // Flush per-volume omap.
    vol_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush volume omap: {}", e))?;

    // Update volume record with omap state + encryption.
    vol.record.omap_root = vol_omap.root();
    vol.record.next_oid = vol_omap.next_oid();
    vol.record.encrypted = true;
    vol.record.keybag_block = keybag_block;
    vol.record.encryption_mode = 3;
    vol.record.volume_uuid = volume_uuid;
    vol.record.vkb_mirror = vkb_mirror;

    dev.sync().map_err(|e| format!("sync encrypted data: {}", e))?;

    // Create container-level omap for catalog B-trees.
    let mut container_omap = ObjectMap::new(crate::omap::OID_FIRST).plain();

    // Create volume catalog and register the root volume.
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record)
        .map_err(|e| format!("insert volume into catalog: {}", e))?;

    // Flush container omap to persist catalog node mappings.
    container_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // Build superblock (always unencrypted — block 0).
    let mut sb = Superblock::new(
        block_count, bitmap_start, bitmap_blocks,
        refcount_start, refcount_blocks,
    );
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = vol_omap.root();
    sb.next_oid = vol_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.cab_start = cab_start_addr;
    sb.cab_block_count = cab_blks;
    // The container-keybag locator: where the CKB lives, which generation the
    // checkpoint vouches for, and the CRC of its bytes — the audit in fsck
    // checks this on every run.
    sb.ckb_block = ckb_block;
    sb.ckb_mirror = ckb_mirror;
    sb.ckb_generation = ckb.generation();
    sb.ckb_crc32c = crate::checksum::crc32c(&ckb_data);

    // Flush allocator (writes bitmap + CIB + CAB blocks as plaintext).
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();

    // Commit checkpoint (written to blocks 0..63 — always unencrypted).
    checkpoint::checkpoint_format(&mut dev, &sb)
        .map_err(|e| format!("checkpoint: {}", e))?;

    dev.sync().map_err(|e| format!("sync: {}", e))?;

    Ok(())
}

/// Format a new engram-fs image with per-file encryption.
///
/// Like `mkfs_encrypted()` but sets `encryption_mode = 2`. Each file gets its
/// own encryption key (FEK) derived from the volume VEK + a random per-file
/// encryption_id. Data blocks are NOT encrypted at the BlockDevice layer —
/// encryption/decryption happens at the Volume read/write layer instead.
pub fn mkfs_per_file_encrypted(image_path: &str, block_count: u64, passphrase: &[u8]) -> Result<(), String> {
    use crate::crypto::Keybag;

    if block_count < 128 {
        return Err("minimum 128 blocks required for encrypted images".into());
    }

    let mut dev = BlockDevice::create(
        std::path::Path::new(image_path), block_count,
    ).map_err(|e| format!("create device: {}", e))?;

    // Layout: [checkpoint:64][bitmap:N][CIB:M][CAB:K][data...]
    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(block_count);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(block_count);
    let cab_blks = cab_blocks_needed(cib_blocks);
    let cab_start_addr = if cab_blks > 0 { cib_start + cib_blocks } else { 0 };
    let refcount_start = cib_start + cib_blocks + cab_blks;
    let refcount_blocks = refcount_blocks_needed(block_count);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + cab_blks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, block_count, cib_start);

    // Reserve metadata blocks (fixed layout — see mkfs()).
    for addr in 0..metadata_blocks {
        alloc.reserve(addr).map_err(|e| format!("reserve metadata: {}", e))?;
    }

    if cab_blks > 0 {
        alloc.setup_cab(cab_start_addr, cab_blks);
    }

    // Create keybag: generate VEK, encrypt with passphrase.
    let (keybag, _vek) = Keybag::create(passphrase)
        .map_err(|e| format!("create keybag: {}", e))?;

    // Allocate keybag block. Written as plaintext (no device-level encryption).
    let keybag_block = alloc.alloc().map_err(|e| format!("alloc keybag block: {}", e))?;
    let keybag_data = keybag.to_block();
    dev.write_block_plain(keybag_block, &keybag_data)
        .map_err(|e| format!("write keybag: {}", e))?;

    // NOTE: No dev.set_encryption_key() — per-file mode does NOT use
    // device-level encryption. Each file encrypts at the Volume layer.

    // Format single volume (id=1, "root", no quota/reserve).
    let mut vol_omap = ObjectMap::new(crate::omap::OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut vol_omap, 1, "root", 0, 0)
        .map_err(|e| format!("format volume: {}", e))?;
    vol.sync_record();

    vol_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush volume omap: {}", e))?;

    // Mark volume as per-file encrypted.
    vol.record.omap_root = vol_omap.root();
    vol.record.next_oid = vol_omap.next_oid();
    vol.record.encrypted = true;
    vol.record.keybag_block = keybag_block;
    vol.record.encryption_mode = 2;

    // Create container-level omap for catalog B-trees.
    let mut container_omap = ObjectMap::new(crate::omap::OID_FIRST).plain();

    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record)
        .map_err(|e| format!("insert volume into catalog: {}", e))?;

    container_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // Build superblock (always unencrypted — block 0).
    let mut sb = Superblock::new(
        block_count, bitmap_start, bitmap_blocks,
        refcount_start, refcount_blocks,
    );
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = vol_omap.root();
    sb.next_oid = vol_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.cab_start = cab_start_addr;
    sb.cab_block_count = cab_blks;

    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();

    checkpoint::checkpoint_format(&mut dev, &sb)
        .map_err(|e| format!("checkpoint: {}", e))?;

    dev.sync().map_err(|e| format!("sync: {}", e))?;

    Ok(())
}

/// Unlock an encrypted volume by reading its keybag and deriving the VEK.
///
/// If the volume is not encrypted, does nothing and returns Ok(None).
/// If encrypted with volume-wide mode (encryption_mode 1 or 3), installs the
/// VEK into the BlockDevice for transparent I/O encryption and returns
/// Ok(None). If encrypted with per-file mode (encryption_mode 2 or 4), returns
/// Ok(Some(vek)) so the caller can install it into the Volume via
/// `set_per_file_vek()`.
///
/// Modes 0/1/2 read the v1 single-credential keybag; modes 3/4 the v2
/// per-volume hierarchy (`unlock_v2`).
pub fn unlock_volume(
    dev: &BlockDevice,
    record: &VolumeRecord,
    passphrase: &[u8],
) -> Result<Option<crate::crypto::Vek>, String> {
    use crate::crypto::Keybag;
    use crate::block::zero_block;

    if !record.encrypted || record.keybag_block == 0 {
        return Ok(None);
    }

    if record.encryption_mode >= 3 {
        return unlock_v2(dev, record, passphrase);
    }

    // Volume-wide mode encrypts through the device, so the device has to know
    // the image is encrypted whether or not this call succeeds — a wrong
    // passphrase must not leave it willing to write volume data in the clear.
    if record.encryption_mode != 2 {
        dev.register_volume_locked(&record.name, record.keybag_block + 1);
    }

    // Read keybag block (plaintext — keybag is never encrypted on disk).
    let mut kb_block = zero_block();
    dev.read_block_plain(record.keybag_block, &mut kb_block)
        .map_err(|e| format!("read keybag: {}", e))?;

    let keybag = Keybag::from_block(&kb_block)
        .map_err(|e| format!("parse keybag: {}", e))?;

    let vek = keybag.unlock(passphrase)
        .map_err(|e| format!("unlock keybag: {}", e))?;

    if record.encryption_mode == 2 {
        // Per-file encryption: return VEK for the caller to install in Volume.
        // No BlockDevice encryption — each file encrypts/decrypts at the Volume layer.
        Ok(Some(vek))
    } else {
        // Volume-wide encryption: install VEK in BlockDevice.
        let encrypt_start = record.keybag_block + 1;
        dev.set_encryption_key(vek, encrypt_start);
        Ok(None)
    }
}

/// Read a v2 volume keybag, mirror-resilient: both blocks are tried, a copy
/// that does not read or parse is skipped, and when BOTH parse the
/// HIGHER-generation keybag wins (ties go to the primary). Highest-generation
/// wins is the same rule `VolumeKeybag::from_block` applies across the
/// in-block copies, and it has to hold across blocks too: a rekey crash can
/// persist any subset of the four keybag blocks, and first-valid-wins would
/// resurrect the older keybag whenever the primary survived. Every v2
/// consumer (unlock, rekey, `key status`) goes through here so the rule lives
/// in exactly one place (FINDING 2).
pub fn read_volume_keybag(
    dev: &BlockDevice,
    primary: BlockAddress,
    mirror: BlockAddress,
) -> Result<crate::crypto::VolumeKeybag, String> {
    use crate::block::zero_block;
    use crate::crypto::VolumeKeybag;

    let mut best: Option<VolumeKeybag> = None;
    for addr in [primary, mirror] {
        if addr == 0 || addr == crate::block::BLOCK_ADDR_INVALID {
            continue;
        }
        let mut block = zero_block();
        if dev.read_block_plain(addr, &mut block).is_err() {
            continue;
        }
        if let Ok(parsed) = VolumeKeybag::from_block(&block) {
            let replace = match &best {
                None => true,
                Some(b) => parsed.generation() > b.generation(),
            };
            if replace {
                best = Some(parsed);
            }
        }
    }
    best.ok_or_else(|| format!(
        "parse keybag: no valid copy at primary {} or mirror {}",
        primary, mirror))
}

/// Read the container keybag the superblock points at, mirror-resilient with
/// the same highest-generation-wins rule as `read_volume_keybag`: a rekey
/// crash can leave `sb.ckb_block` and `sb.ckb_mirror` a generation apart, and
/// the watermark check in `unlock_v2` is only as strong as the NEWER of them.
pub fn read_container_keybag(
    dev: &BlockDevice,
    sb: &Superblock,
) -> Result<crate::crypto::ContainerKeybag, String> {
    use crate::block::zero_block;
    use crate::crypto::ContainerKeybag;

    let mut best: Option<ContainerKeybag> = None;
    for addr in [sb.ckb_block, sb.ckb_mirror] {
        if addr == 0 || addr == crate::block::BLOCK_ADDR_INVALID {
            continue;
        }
        let mut block = zero_block();
        if dev.read_block_plain(addr, &mut block).is_err() {
            continue;
        }
        if let Ok(parsed) = ContainerKeybag::from_block(&block) {
            let replace = match &best {
                None => true,
                Some(b) => parsed.generation() > b.generation(),
            };
            if replace {
                best = Some(parsed);
            }
        }
    }
    best.ok_or_else(|| format!(
        "parse container keybag: no valid copy at primary {} or mirror {}",
        sb.ckb_block, sb.ckb_mirror))
}

/// The encryption boundary for a v2 (`encryption_mode >= 3`) volume: the
/// first block past the fixed container-metadata region
/// [checkpoint | bitmap | CIB | CAB | refcount] — the same formula mkfs
/// reserves as `metadata_blocks`.
///
/// Mode 3 must derive the boundary from the container LAYOUT, never from the
/// keybag block: `run_migrate` allocates the VKB from the free pool, so
/// `keybag_block + 1` lands mid-data-area, above blocks that already hold
/// volume data (debug builds then trip the fixed-plaintext-region
/// cross-check on ordinary writes, and the polarity audit scans the wrong
/// range in every build). The load-bearing invariant is that NO pool block
/// sits below the frontier: mkfs reserves `0..metadata_blocks`, so every
/// block a volume can ever own — including the v1 keybag block migrate frees
/// back into the pool — is at or above it, and the frontier is stable across
/// migrate because the fixed region never moves. On single-chunk v1-shaped
/// layouts (up to 32768 blocks) the v1 keybag is in fact the FIRST pool
/// allocation, making the frontier exactly `keybag_block`, one below v1's
/// old `keybag_block + 1` boundary; on larger images `best_chunk` may place
/// it higher, and only the universal invariant carries.
///
/// The boundary feeds only the transitional cross-check in
/// `BlockDevice::flush_dirty_locked` and fsck's polarity audit; no I/O
/// decision reads it (the key ring decides).
pub fn container_data_frontier(block_count: u64) -> u64 {
    let cib_blocks = cib_blocks_needed(block_count);
    FIRST_DATA_BLOCK
        + bitmap_blocks_needed(block_count)
        + cib_blocks
        + cab_blocks_needed(cib_blocks)
        + refcount_blocks_needed(block_count)
}

/// Unlock a v2 (encryption_mode >= 3) volume through its `VolumeKeybag`.
///
/// A record whose `volume_uuid` is known and disagrees with the keybag's is
/// rejected: the locator pointed at another volume's keybag, and silently
/// deriving a key from it would decrypt to garbage rather than fail.
///
/// The CKB entry's `vkb_generation` is a rollback WATERMARK, enforced here:
/// a VKB older than the watermark was rolled back (an old backup restored,
/// or writes lost), and the passphrase it still honours is a revoked one.
/// The check is skipped when the CKB cannot be read or carries no entry for
/// this volume — by design a volume still opens through its record when the
/// container keybag is lost, and fsck reports that loss.
///
/// The wrong-passphrase error starts with "unlock keybag" so ctl maps it to
/// ENG-E-0803 exactly like the v1 path; the rollback refusal deliberately
/// does NOT — a rolled-back keybag is not a wrong passphrase.
fn unlock_v2(
    dev: &BlockDevice,
    record: &VolumeRecord,
    passphrase: &[u8],
) -> Result<Option<crate::crypto::Vek>, String> {
    // The committed superblock, recovered once: it carries the CKB locator
    // the watermark check needs, and its `block_count` — not the device's —
    // sizes the layout frontier, so a device/image size disagreement cannot
    // silently shift the boundary. Recovery failure falls back to the
    // device's count; the frontier is advisory (the key ring decides I/O).
    let sb = crate::checkpoint::checkpoint_recover(dev).ok();
    let frontier = container_data_frontier(match &sb {
        Some(sb) => sb.block_count,
        None => dev.block_count(),
    });

    // Same rule as the v1 path: the device must learn the volume is locked
    // whether or not the unlock succeeds.
    if record.encryption_mode != 4 {
        dev.register_volume_locked(&record.name, frontier);
    }

    let vkb = read_volume_keybag(dev, record.keybag_block, record.vkb_mirror)?;

    if record.volume_uuid != [0; 16] && vkb.volume_uuid != record.volume_uuid {
        return Err(format!(
            "parse keybag: keybag at {} belongs to a different volume",
            record.keybag_block));
    }

    // The watermark.
    if record.volume_uuid != [0; 16] {
        let watermark = sb.as_ref()
            .and_then(|sb| read_container_keybag(dev, sb).ok())
            .and_then(|ckb| ckb.find(&record.volume_uuid)
                .map(|(_, e)| e.vkb_generation));
        if let Some(watermark) = watermark {
            if vkb.generation() < watermark {
                return Err(format!(
                    "keybag at block {} is generation {} but the container \
                     keybag records generation {} for this volume: the keybag \
                     was rolled back (an old backup or lost writes) and the \
                     passphrase it still honours is revoked. Restore the \
                     newer keybag; the volume stays closed until then",
                    record.keybag_block, vkb.generation(), watermark));
            }
        }
    }

    let (_slot, vek) = vkb.unlock(passphrase)
        .map_err(|e| format!("unlock keybag: {}", e))?;

    if record.encryption_mode == 4 {
        // Per-file v2: return the VEK for the Volume layer, as in mode 2.
        Ok(Some(vek))
    } else {
        // Volume-wide v2: install in the BlockDevice. The frontier feeds only
        // the transitional cross-check and the polarity audit; encryption
        // itself is decided by the key ring.
        dev.set_encryption_key(vek, frontier);
        Ok(None)
    }
}

/// Load or create the container-level omap from superblock fields.
///
/// The container omap routes snapshot catalog and volume catalog B-tree nodes.
/// If the superblock has no container_omap_root (freshly formatted or pre-v8),
/// returns a new empty omap.
pub fn load_container_omap(sb: &Superblock) -> ObjectMap {
    // Container metadata: the mount enumerates volumes through this omap
    // before it has a passphrase to unlock any of them with.
    if sb.container_omap_root != 0 {
        ObjectMap::with_root(sb.container_omap_root, sb.container_omap_next_oid).plain()
    } else {
        ObjectMap::new(crate::omap::OID_FIRST).plain()
    }
}

/// Compute the sum of reserve_blocks for all volumes other than `exclude_id`.
/// Returns 0 if no catalog exists or on error.
fn compute_other_reserves(dev: &BlockDevice, sb: &Superblock, exclude_id: u64) -> u64 {
    if sb.volume_catalog_root == 0 {
        return 0;
    }
    let container_omap = load_container_omap(sb);
    let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    match catalog.list(dev, &container_omap) {
        Ok(vols) => vols.iter()
            .filter(|v| v.volume_id != exclude_id)
            .map(|v| v.reserve_blocks)
            .sum(),
        Err(_) => 0,
    }
}

/// Load a volume and its omap from the container.
///
/// If `volume_catalog_root != 0`, loads from the volume catalog by name.
/// Otherwise falls back to legacy superblock fields (single-volume mode).
/// `versioned`: if true, opens volume with always-CoW B-tree (for read-write).
pub fn load_volume(
    dev: &BlockDevice,
    sb: &Superblock,
    volume_name: &str,
    _versioned: bool,
) -> Result<(VolumeRecord, ObjectMap), String> {
    if sb.volume_catalog_root != 0 {
        // Multi-volume mode: look up by name in catalog.
        let container_omap = load_container_omap(sb);
        let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        let record = catalog.lookup_by_name(dev, &container_omap, volume_name)
            .map_err(|e| format!("volume lookup '{}': {}", volume_name, e))?;

        // The device learns the container is encrypted from the CATALOG, not
        // from a successful unlock. Any volume in it being encrypted is
        // enough: `encrypt_start` is device-wide, so a tool that opens the
        // image and writes without unlocking would otherwise put volume-class
        // blocks on the platter in the clear and report success. It now hits
        // KeyMissing at the flush instead.
        //
        // This is how `volume create` on an encrypted container was writing
        // the new volume's omap and directory nodes unencrypted: it takes no
        // passphrase, so nothing ever called unlock_volume.
        if let Ok(all) = catalog.list(dev, &container_omap) {
            // Per-file modes (v1 mode 2, v2 mode 4) are excluded like
            // `volume_wide_encrypted_volumes` in main.rs: their VEK is handed
            // to the Volume layer and never installed in the device
            // (`unlock_v2` calls no `set_encryption_key` for mode 4), so a
            // device slot registered Locked here would stay Locked forever.
            // Mode 4 has no producer yet — the predicate must agree anyway.
            if let Some(enc) = all.iter().find(|r| r.encrypted
                && r.encryption_mode != 2 && r.encryption_mode != 4)
            {
                // v2 volumes bound the fixed region by the container layout
                // (`container_data_frontier`, sized from the superblock's
                // block_count — the value the layout was actually built
                // from) — their keybag block sits in the data pool and says
                // nothing about the boundary. v1 keeps its historical
                // `keybag_block + 1`.
                let boundary = if enc.encryption_mode >= 3 {
                    container_data_frontier(sb.block_count)
                } else {
                    enc.keybag_block + 1
                };
                dev.register_volume_locked(&enc.name, boundary);
            }
        }

        // The omap on the volume's own slot, like the Volume built from this
        // record. This is the long-lived omap `set_key_id`'s doc says its
        // holder must bind — and no holder did: in a mixed container the
        // plaintext volume's inode tree sat on the container slot while its
        // omap nodes entered the cache on slot 1, which `register_volume_locked`
        // above had just locked for the encrypted sibling. The flush pre-scan
        // then refused every checkpoint, so a FUSE session accepted writes,
        // served them back, and lost all of them at unmount.
        let omap = if record.omap_root != 0 {
            ObjectMap::with_root(record.omap_root, record.next_oid).keyed(record.key_slot())
        } else {
            ObjectMap::new(crate::omap::OID_FIRST).keyed(record.key_slot())
        };
        Ok((record, omap))
    } else {
        // Legacy single-volume mode: reconstruct from superblock fields.
        let record = VolumeRecord {
            volume_id: 1,
            name: "root".to_string(),
            inode_tree_root: sb.volume_root,
            next_inode_id: sb.next_inode_id,
            quota_blocks: 0,
            reserve_blocks: 0,
            used_blocks: sb.used_blocks,
            created: 0,
            modified: 0,
            omap_root: sb.omap_root,
            next_oid: sb.next_oid,
        encrypted: false,
        keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
        };
        let omap = if sb.omap_root != 0 {
            ObjectMap::with_root(sb.omap_root, sb.next_oid)
        } else {
            ObjectMap::new(crate::omap::OID_FIRST)
        };
        Ok((record, omap))
    }
}

/// Mount a container image read-only via FUSE.
///
/// Opens the image, recovers the last valid checkpoint, loads the allocator
/// and volume, then enters the FUSE event loop (blocks until unmounted).
pub fn mount_readonly(
    image_path: &str,
    mountpoint: &str,
) -> Result<(), String> {
    mount_readonly_volume(image_path, mountpoint, "root")
}

/// Mount a specific volume read-only via FUSE.
///
/// If the volume is encrypted and `passphrase` is Some, unlocks with that passphrase.
/// If encrypted and passphrase is None, returns an error.
pub fn mount_readonly_volume(
    image_path: &str,
    mountpoint: &str,
    volume_name: &str,
) -> Result<(), String> {
    mount_readonly_volume_with_passphrase(image_path, mountpoint, volume_name, None)
}

/// Mount a specific volume read-only via FUSE, with optional encryption passphrase.
pub fn mount_readonly_volume_with_passphrase(
    image_path: &str,
    mountpoint: &str,
    volume_name: &str,
    passphrase: Option<&[u8]>,
) -> Result<(), String> {
    let mut dev = BlockDevice::open(std::path::Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;

    // Recover checkpoint → superblock.
    let sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;

    // Load allocator from disk (metadata is unencrypted).
    let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;

    // Load volume from catalog or legacy superblock.
    let (record, omap) = load_volume(&dev, &sb, volume_name, false)?;

    // Unlock encryption if volume is encrypted.
    let mut per_file_vek = None;
    if record.encrypted {
        let pass = passphrase.ok_or_else(||
            "volume is encrypted — passphrase required (use --passphrase)".to_string())?;
        per_file_vek = unlock_volume(&dev, &record, pass)?;
    }

    let other_reserves = compute_other_reserves(&dev, &sb, record.volume_id);
    let container_omap = load_container_omap(&sb);
    let mut vol = Volume::open(record, sb.sampling_factor);
    if let Some(vek) = per_file_vek {
        vol.set_per_file_vek(vek);
    }

    let fs = EngramFs::new(dev, alloc, vol, omap, sb, true, false, other_reserves, container_omap);

    let options = vec![
        fuser::MountOption::RO,
        fuser::MountOption::FSName("engram-fs".to_string()),
    ];

    eprintln!("Mounting {} at {} (read-only, volume '{}')", image_path, mountpoint, volume_name);
    eprintln!("Use `fusermount3 -u {}` to unmount", mountpoint);

    fuser::mount2(fs, mountpoint, &options)
        .map_err(|e| format!("FUSE mount failed: {}", e))
}

/// Mount a container image read-write via FUSE.
///
/// Opens the image, recovers the last valid checkpoint, loads the allocator
/// and volume, then enters the FUSE event loop (blocks until unmounted).
///
/// DURABILITY: metadata ops checkpoint immediately. Data writes are durable
/// only after fsync. Crash between writes loses un-fsynced data but never
/// corrupts existing data (CoW guarantee).
pub fn mount_readwrite(
    image_path: &str,
    mountpoint: &str,
) -> Result<(), String> {
    mount_readwrite_volume(image_path, mountpoint, "root")
}

/// Mount a specific volume read-write via FUSE.
pub fn mount_readwrite_volume(
    image_path: &str,
    mountpoint: &str,
    volume_name: &str,
) -> Result<(), String> {
    mount_readwrite_volume_with_passphrase(image_path, mountpoint, volume_name, None)
}

/// Mount a specific volume read-write via FUSE, with optional encryption passphrase.
pub fn mount_readwrite_volume_with_passphrase(
    image_path: &str,
    mountpoint: &str,
    volume_name: &str,
    passphrase: Option<&[u8]>,
) -> Result<(), String> {
    mount_readwrite_full(image_path, mountpoint, volume_name, passphrase, true)
}

/// Mount a specific volume read-write via FUSE, with full control over options.
///
/// `auto_snapshot`: if true, create auto-snapshots on mount and unmount.
pub fn mount_readwrite_full(
    image_path: &str,
    mountpoint: &str,
    volume_name: &str,
    passphrase: Option<&[u8]>,
    auto_snapshot: bool,
) -> Result<(), String> {
    mount_readwrite_with_prune(image_path, mountpoint, volume_name,
                                passphrase, auto_snapshot, DEFAULT_MAX_AUTO_SNAPSHOTS)
}

/// Mount read-write with explicit auto-snapshot pruning limit.
pub fn mount_readwrite_with_prune(
    image_path: &str,
    mountpoint: &str,
    volume_name: &str,
    passphrase: Option<&[u8]>,
    auto_snapshot: bool,
    max_auto_snapshots: usize,
) -> Result<(), String> {
    // Acquire exclusive lock file before opening the image.
    let (lock_path, crashed) = acquire_lock_file_detecting_crash(image_path)?;

    let result = mount_readwrite_inner(image_path, mountpoint, volume_name,
                                        passphrase, auto_snapshot, max_auto_snapshots,
                                        lock_path.clone(), crashed);

    // If mount setup fails (before fuser::mount2), release lock.
    // If mount succeeds and unmounts cleanly, destroy() already released the lock.
    if result.is_err() {
        release_lock_file(&lock_path);
    }
    result
}

/// Refuse to write against a bitmap that does not match the checkpoint.
///
/// A torn bitmap block is not a cosmetic mismatch: the bits it lost read as
/// free, so the very next allocation hands out storage another file is still
/// using, and the damage lands in two files at once. Every mutating entry
/// point goes through here. Read-only paths and fsck do not — repair has to be
/// able to open exactly this image.
fn require_trusted_bitmap(alloc: &Allocator, sb: &Superblock) -> Result<(), String> {
    alloc.verify_bitmap(sb.bitmap_crc32c).map_err(|e| format!(
        "{}\n\
         Writing now would allocate blocks that other files still hold. \
         Run 'engram-fs fsck --repair <image>' to rebuild the bitmap from the \
         checkpoint, then retry. A read-only mount works meanwhile.", e))
}


fn mount_readwrite_inner(
    image_path: &str,
    mountpoint: &str,
    volume_name: &str,
    passphrase: Option<&[u8]>,
    auto_snapshot: bool,
    max_auto_snapshots: usize,
    lock_path: PathBuf,
    crashed: bool,
) -> Result<(), String> {
    let mut dev = BlockDevice::open(std::path::Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;

    let mut sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;

    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    // The previous session died without unmounting, so blocks it allocated for
    // work that never reached a checkpoint are still marked used and reachable
    // from nothing. checkpoint.rs CONTRACT §6 promises these come back "during
    // recovery, not eventually", and nothing was doing it: every crash leaked,
    // and fsck reported ERRORS DETECTED forever after. This runs only on the
    // Load volume from catalog or legacy superblock.
    let (record, omap) = load_volume(&dev, &sb, volume_name, true)?;

    // Unlock encryption if volume is encrypted — BEFORE crash recovery, so
    // the orphan scan can read the volume's own trees. With the key absent
    // every one of its walks fails, the scan frees nothing, and the mount
    // leaks until an unlocked pass runs; with the key installed a
    // credentialled mount recovers like an unencrypted one.
    let mut per_file_vek = None;
    if record.encrypted {
        let pass = passphrase.ok_or_else(||
            "volume is encrypted — passphrase required (use --passphrase)".to_string())?;
        per_file_vek = unlock_volume(&dev, &record, pass)?;
    }

    // crashed path, so a clean mount pays nothing for it.
    if crashed {
        let mut sb_for_recovery = sb.clone();
        match checkpoint::recover_orphans(&mut dev, &mut alloc, &sb_for_recovery) {
            Ok(report) if !report.unwalked.is_empty() => {
                // Nothing was freed: with any structure unreadable, "orphan"
                // stops meaning orphan. The mount still comes up.
                warn!("crash recovery: freed nothing — {} structure(s) could \
                       not be walked ({}); run `engram-fs fsck`",
                      report.unwalked.len(), report.unwalked.join("; "));
            }
            Ok(report) if report.blocks_reclaimed > 0 => {
                info!("crash recovery: reclaimed {} orphaned block(s) ({} bytes)",
                      report.blocks_reclaimed, report.bytes_freed);
                alloc.flush(&mut dev).map_err(|e| format!("flush after crash recovery: {}", e))?;
                sb_for_recovery.refcount_tree_root = alloc.refcount_tree_root();
                sb_for_recovery.checksum_tree_root = alloc.checksum_tree_root();
                checkpoint::checkpoint_commit(&mut dev, &mut sb_for_recovery, &mut alloc)
                    .map_err(|e| format!("commit after crash recovery: {}", e))?;
                sb = sb_for_recovery;
            }
            Ok(_) => info!("crash recovery: nothing to reclaim"),
            // Best-effort: a mount must still come up so the operator can run
            // fsck and read their data.
            Err(e) => warn!("crash recovery: orphan scan failed: {} — run `engram-fs fsck`", e),
        }
    }

    let other_reserves = compute_other_reserves(&dev, &sb, record.volume_id);
    let container_omap = load_container_omap(&sb);
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    if let Some(vek) = per_file_vek {
        vol.set_per_file_vek(vek);
    }

    let mut fs = EngramFs::with_auto_snapshot(
        dev, alloc, vol, omap, sb, false, false, other_reserves, container_omap, auto_snapshot,
    );
    fs.set_lock_file(lock_path);
    fs.set_max_auto_snapshots(max_auto_snapshots);
    // Bound the power-loss window: without periodic commits, a workload that
    // never calls fsync (cp, tar, make) loses the entire session.
    fs.start_background_commits(COMMIT_INTERVAL_SECS);

    let options = vec![
        fuser::MountOption::FSName("engram-fs".to_string()),
        fuser::MountOption::DefaultPermissions,
    ];

    let auto_label = if auto_snapshot { ", auto-snapshot" } else { "" };
    eprintln!("Mounting {} at {} (read-write, volume '{}'{})", image_path, mountpoint, volume_name, auto_label);
    eprintln!("Use `fusermount3 -u {}` or Ctrl+C to unmount", mountpoint);

    // Install signal handler for graceful shutdown.
    // On SIGINT/SIGTERM, unmount the FUSE filesystem which triggers destroy()
    // → auto-snapshot + checkpoint → lock file release.
    let mp = mountpoint.to_string();
    if let Err(e) = ctrlc::set_handler(move || {
        eprintln!("\nReceived signal, unmounting {}...", mp);
        // Best-effort unmount: triggers destroy() in the FUSE session.
        let _ = std::process::Command::new("fusermount3")
            .args(["-u", &mp])
            .status();
    }) {
        warn!("failed to install signal handler: {} (Ctrl+C may not unmount cleanly)", e);
    }

    fuser::mount2(fs, mountpoint, &options)
        .map_err(|e| format!("FUSE mount failed: {}", e))
}

/// Mount a named snapshot read-only via FUSE.
///
/// Opens the image, recovers the last valid checkpoint, loads the snapshot
/// catalog, looks up the named snapshot, and mounts it read-only.
/// All reads resolve through the snapshot's frozen omap.
pub fn mount_snapshot(
    image_path: &str,
    mountpoint: &str,
    snapshot_name: &str,
) -> Result<(), String> {
    let mut dev = BlockDevice::open(std::path::Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;

    let sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;

    let alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;

    // Load snapshot catalog
    if sb.snapshot_catalog_root == 0 {
        return Err("no snapshots exist (catalog root is 0)".into());
    }
    let container_omap = load_container_omap(&sb);
    let catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
    let record = catalog.lookup(&dev, &container_omap, snapshot_name)
        .map_err(|e| format!("snapshot lookup: {}", e))?;

    // Open snapshot state
    let (omap, vol) = snapshot_open(&record, sb.sampling_factor);

    // Snapshots are read-only, reserve enforcement not needed.
    let fs = EngramFs::new(dev, alloc, vol, omap, sb, true, false, 0, container_omap);

    let options = vec![
        fuser::MountOption::RO,
        fuser::MountOption::FSName("engram-fs".to_string()),
    ];

    eprintln!("Mounting snapshot '{}' from {} at {} (read-only)",
              snapshot_name, image_path, mountpoint);
    eprintln!("Use `fusermount3 -u {}` to unmount", mountpoint);

    fuser::mount2(fs, mountpoint, &options)
        .map_err(|e| format!("FUSE mount failed: {}", e))
}

/// Populate a container image with test files for FUSE validation.
///
/// Opens an existing image (created by `mkfs`), adds test files and
/// a subdirectory, then commits a clean checkpoint.
///
/// Creates:
///   /hello.txt          — small text file (< 1 block)
///   /multiblock.bin     — 10KB file (spans 3 blocks)
///   /exact.bin          — exactly 1 block (4096 bytes)
///   /docs/              — subdirectory
///   /docs/readme.txt    — file inside subdirectory
pub fn populate_test_data(image_path: &str) -> Result<(), String> {
    use crate::inode::InodeType;

    let mut dev = BlockDevice::open(std::path::Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;

    let sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;

    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    // Load volume from catalog or legacy superblock.
    let (record, omap) = load_volume(&dev, &sb, "root", false)?;
    // Versioned tree: every omap-routed mutation must CoW its nodes, or the
    // old ones are freed while the volume catalog still points at them.
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let mut omap = omap;

    // 1) /hello.txt — small text file
    let hello = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File)
        .map_err(|e| format!("create hello.txt inode: {}", e))?;
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, hello.id, b"Hello from engram-fs!\n")
        .map_err(|e| format!("write hello.txt: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "hello.txt", hello.id, InodeType::File)
        .map_err(|e| format!("add hello.txt entry: {}", e))?;
    // Xattr so the kernel driver's getxattr/listxattr have something to read.
    vol.set_xattr_with_omap(&mut dev, &mut alloc, &mut omap, hello.id,
        "user.demo", b"kernel-xattr-test", 0)
        .map_err(|e| format!("set hello.txt xattr: {}", e))?;
    eprintln!("  created /hello.txt (inode {}, xattr user.demo)", hello.id);

    // 2) /multiblock.bin — 10KB pattern file (3 blocks)
    let multi = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File)
        .map_err(|e| format!("create multiblock.bin inode: {}", e))?;
    let mut pattern = Vec::with_capacity(10_000);
    for i in 0..10_000u32 {
        pattern.push((i % 256) as u8);
    }
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, multi.id, &pattern)
        .map_err(|e| format!("write multiblock.bin: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "multiblock.bin", multi.id, InodeType::File)
        .map_err(|e| format!("add multiblock.bin entry: {}", e))?;
    eprintln!("  created /multiblock.bin (inode {}, {} bytes)", multi.id, pattern.len());

    // 3) /exact.bin — exactly 1 block
    let exact = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File)
        .map_err(|e| format!("create exact.bin inode: {}", e))?;
    let exact_data = vec![0xEEu8; BLOCK_SIZE];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, exact.id, &exact_data)
        .map_err(|e| format!("write exact.bin: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "exact.bin", exact.id, InodeType::File)
        .map_err(|e| format!("add exact.bin entry: {}", e))?;
    eprintln!("  created /exact.bin (inode {}, {} bytes)", exact.id, BLOCK_SIZE);

    // 4) /docs/ — subdirectory
    let docs = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Directory)
        .map_err(|e| format!("create docs dir inode: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "docs", docs.id, InodeType::Directory)
        .map_err(|e| format!("add docs entry: {}", e))?;
    eprintln!("  created /docs/ (inode {})", docs.id);

    // 5) /docs/readme.txt — file in subdirectory
    let readme = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File)
        .map_err(|e| format!("create readme.txt inode: {}", e))?;
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, readme.id,
        b"This is the readme inside /docs.\nLine 2.\n")
        .map_err(|e| format!("write readme.txt: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, docs.id,
        "readme.txt", readme.id, InodeType::File)
        .map_err(|e| format!("add docs/readme.txt entry: {}", e))?;
    eprintln!("  created /docs/readme.txt (inode {})", readme.id);

    // Persist: sync volume record, flush allocator, checkpoint.
    vol.sync_record();

    let mut sb = sb; // make mutable for checkpoint update
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush omap: {}", e))?;
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();

    // The volume catalog is the authority on multi-volume images: leaving it
    // pointing at the pre-mutation roots makes those blocks reachable to fsck
    // while the omap flush has already freed them (use-after-free), and the
    // written data invisible on the next mount.
    if sb.volume_catalog_root != 0 {
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut container_omap = load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record)
            .map_err(|e| format!("update volume catalog: {}", e))?;
        container_omap.flush(&dev, &mut alloc)
            .map_err(|e| format!("flush container omap: {}", e))?;
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
    }

    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    dev.sync().map_err(|e| format!("sync: {}", e))?;

    eprintln!("Populate complete. Checkpoint committed.");
    Ok(())
}

// ── Volume management (create / delete / list) ──────────────────────

/// Create a new volume in the container.
///
/// Opens the image offline, allocates a new per-volume omap + inode tree,
/// inserts the record into the VolumeCatalog, then checkpoints.
///
/// Reserve enforcement: `sum(all_reserves) + new_reserve <= total_data_blocks`.
pub fn volume_create(
    image_path: &str,
    name: &str,
    quota_blocks: u64,
    reserve_blocks: u64,
    passphrase: Option<&[u8]>,
) -> Result<(), String> {
    use std::path::Path;

    let mut dev = BlockDevice::open(Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let mut sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    // Require multi-volume mode (volume_catalog_root != 0).
    if sb.volume_catalog_root == 0 {
        return Err("image has no volume catalog — reformat with latest mkfs".into());
    }

    let mut container_omap = load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);

    // Refuse a PLAINTEXT volume inside an encrypted container, rather than
    // quietly adding one. `--passphrase` is the way past this now: it gives
    // the new volume its own VEK and keybag, which is what the paragraph
    // below said was the real fix.
    //
    // This command takes no passphrase and has no encryption path: it builds a
    // VolumeRecord with `encrypted: false` and no keybag, so the new volume's
    // omap, directory nodes and user data all went to the platter in the
    // clear, in an image whose whole point is that they do not. Measured on a
    // fresh `mkfs --encrypt`: volume 1's omap root reads as ciphertext, volume
    // 2's reads as a plain B-tree node.
    //
    // It got worse downstream. The device key comes from the root volume's
    // keybag, so fsck cannot walk the new volume at all, counts its live
    // blocks as orphans, and `fsck --repair --yes` frees them — 24 blocks in
    // one measured case, 165 in a three-volume image, whose volumes then
    // returned EIO on every access.
    //
    // Giving the volume its own keybag is the real fix and it is a feature,
    // not a guard — `--passphrase` is that feature. Without one, this still
    // says so.
    if passphrase.is_none() {
        if let Ok(existing) = catalog.list(&dev, &container_omap) {
            if let Some(enc) = existing.iter().find(|r| r.encrypted && r.encryption_mode != 2) {
                return Err(format!(
                    "cannot add a plaintext volume to an encrypted container: volume \
                     '{}' uses volume-wide encryption, so '{}' would be written in \
                     the clear inside it. Pass --passphrase to give '{}' its own key",
                    enc.name, name, name));
            }
        }
    } else {
        // An encrypted volume needs the v2 hierarchy, and creating one plants
        // a container keybag. On a container still on v1 that CKB is a trap:
        // `migrate` reads sb.ckb_block != 0 as "already migrated" and refuses
        // forever, locking the v1 volume out of the upgrade path. Demand the
        // migration first — it is one command and it keeps the container in
        // exactly one key regime at a time.
        if let Ok(existing) = catalog.list(&dev, &container_omap) {
            if let Some(v1) = existing.iter().find(|r|
                r.encrypted && r.encryption_mode < 2 && r.keybag_block != 0)
            {
                return Err(format!(
                    "volume '{}' still uses the v1 key hierarchy; run \
                     `engram-fs migrate` first, then create '{}'",
                    v1.name, name));
            }
        }
        // The CKB holds 16 entries and this refusal must land before a single
        // block is written: the full-table failure used to be discovered by
        // `upsert` returning None AFTER the volume existed, which left it
        // created, reported as encrypted, and permanently absent from the
        // rollback watermark.
        if sb.ckb_block != 0 {
            let ckb = read_container_keybag(&dev, &sb)?;
            let used = ckb.entries().iter().filter(|e| !e.is_empty()).count();
            if used >= crate::crypto::CKB_MAX_ENTRIES {
                return Err(format!(
                    "container keybag is full ({} of {} entries): no more \
                     encrypted volumes can be added to this container",
                    used, crate::crypto::CKB_MAX_ENTRIES));
            }
        }
    }

    // Check for duplicate name.
    if catalog.lookup_by_name(&dev, &container_omap, name).is_ok() {
        return Err(format!("volume '{}' already exists", name));
    }

    // Reserve enforcement: sum of all existing reserves + new must fit.
    if reserve_blocks > 0 {
        let volumes = catalog.list(&dev, &container_omap)
            .map_err(|e| format!("list volumes: {}", e))?;
        let total_reserves: u64 = volumes.iter().map(|v| v.reserve_blocks).sum();
        // Reserves must fit within the total block pool.
        if total_reserves + reserve_blocks > sb.block_count {
            return Err(format!(
                "reserve over-commitment: existing reserves ({}) + new ({}) > total blocks ({})",
                total_reserves, reserve_blocks, sb.block_count,
            ));
        }
    }

    let next_id = catalog.next_volume_id(&dev, &container_omap)
        .map_err(|e| format!("next volume id: {}", e))?;

    // The new volume's key, decided BEFORE anything of the volume is written.
    // A volume's blocks carry the key they were written under; there is no
    // rebinding a tree after its first node exists.
    //
    // The VEK is fresh random and belongs to this volume alone. Two volumes
    // created with the same passphrase get different VEKs: the passphrase
    // opens a keyslot, the keyslot unwraps a KEK, the KEK unwraps the VEK,
    // and each of those is generated per volume. Sharing a credential is not
    // sharing a key.
    let mut new_keybag = None;
    let vol_key = match passphrase {
        // Unchanged: a plaintext volume in a plaintext container. The ring is
        // empty there, so slot 1 and the container slot are the same thing —
        // this stays on the default so nothing about the existing path moves.
        None => crate::block::KEY_VOLUME_DEFAULT,
        Some(pass) => {
            use rand::RngCore;
            if pass.is_empty() {
                return Err("passphrase must not be empty".into());
            }
            let mut volume_uuid = [0u8; 16];
            rand::rngs::OsRng.fill_bytes(&mut volume_uuid);
            let vek = crate::crypto::Vek::generate();
            let created = crate::inode::now_ns();

            let mut vkb = crate::crypto::VolumeKeybag::new(volume_uuid);
            vkb.set_generation(1);
            vkb.slots_mut()[0]
                .fill(&volume_uuid, &vek, pass,
                      crate::crypto::SLOT_KIND_PASSPHRASE, b"", created)
                .map_err(|e| format!("fill keyslot: {}", e))?;
            vkb.vek_id = crate::crypto::vek_id(&volume_uuid, &vek);

            // Keybags are plaintext on disk by construction — a keybag you
            // need the key to read is not a keybag.
            let vkb_block = alloc.alloc().map_err(|e| format!("alloc keybag: {}", e))?;
            let vkb_mirror = alloc.alloc().map_err(|e| format!("alloc keybag mirror: {}", e))?;
            let vkb_data = vkb.to_block();
            dev.write_block_plain(vkb_block, &vkb_data)
                .map_err(|e| format!("write keybag: {}", e))?;
            dev.write_block_plain(vkb_mirror, &vkb_data)
                .map_err(|e| format!("write keybag mirror: {}", e))?;

            new_keybag = Some((volume_uuid, vkb_block, vkb_mirror, vkb.generation(), vkb.vek_id));
            dev.add_volume_key(name, vek)
        }
    };

    // Create per-volume omap.
    let mut vol_omap = ObjectMap::new(crate::omap::OID_FIRST).keyed(vol_key);

    // Format volume with its own inode tree routed through the omap.
    let mut vol = Volume::format_with_omap_keyed(
        &dev, &mut alloc, &mut vol_omap, next_id, name, quota_blocks, reserve_blocks,
        vol_key,
    ).map_err(|e| format!("format volume: {}", e))?;
    if let Some((volume_uuid, vkb_block, vkb_mirror, _, _)) = new_keybag {
        vol.record.encrypted = true;
        // 3 = volume-wide v2. Per-file (4) is not offered here: it needs the
        // Volume layer to hold the VEK, which this offline path does not.
        vol.record.encryption_mode = 3;
        vol.record.volume_uuid = volume_uuid;
        vol.record.keybag_block = vkb_block;
        vol.record.vkb_mirror = vkb_mirror;
    }
    vol.sync_record();

    // Flush per-volume omap to persist B-tree nodes.
    vol_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush volume omap: {}", e))?;

    // Update volume record with omap state.
    vol.record.omap_root = vol_omap.root();
    vol.record.next_oid = vol_omap.next_oid();

    // Insert into catalog.
    catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record)
        .map_err(|e| format!("insert into catalog: {}", e))?;

    // Flush container omap.
    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // The container keybag: the index that says which VKB pair belongs to
    // which volume, and the generation watermark that makes a rolled-back
    // VKB detectable. It holds no key material, so it is created on demand
    // here — a plaintext container gaining its first encrypted volume needs
    // one, and there is nothing secret about making it.
    //
    // The updated CKB goes to a FRESH block pair, never over the old one.
    // The old pair is what the committed checkpoint's `ckb_block`/`ckb_crc32c`
    // point at: overwrite it, crash before the commit below, and recovery
    // rolls back to a superblock whose CKB bytes no longer match its recorded
    // CRC — fsck reports the container keybag corrupt on an image that never
    // had anything wrong with it. Same rule `migrate` follows for the same
    // reason. The superseded pair is unreferenced after the commit and the
    // next fsck reclaims it.
    let old_ckb_pair = if new_keybag.is_some() && sb.ckb_block != 0 {
        Some((sb.ckb_block, sb.ckb_mirror))
    } else {
        None
    };
    if let Some((volume_uuid, vkb_block, vkb_mirror, vkb_generation, receipt)) = new_keybag {
        let mut ckb = if sb.ckb_block != 0 {
            read_container_keybag(&dev, &sb)?
        } else {
            crate::crypto::ContainerKeybag::new()
        };
        if ckb.upsert(crate::crypto::CkbEntry {
            volume_uuid,
            vkb_block,
            vkb_mirror,
            vkb_generation,
            vek_id: receipt,
            flags: 0,
        }).is_none() {
            // Unreachable after the early capacity check; kept because the
            // failure it would otherwise cause — a volume created, reported
            // encrypted, and absent from the watermark — is silent.
            return Err("container keybag is full".into());
        }
        ckb.set_generation(ckb.generation() + 1);
        sb.ckb_block = alloc.alloc()
            .map_err(|e| format!("alloc container keybag: {}", e))?;
        sb.ckb_mirror = alloc.alloc()
            .map_err(|e| format!("alloc container keybag mirror: {}", e))?;
        let ckb_data = ckb.to_block();
        dev.write_block_plain(sb.ckb_block, &ckb_data)
            .map_err(|e| format!("write container keybag: {}", e))?;
        dev.write_block_plain(sb.ckb_mirror, &ckb_data)
            .map_err(|e| format!("write container keybag mirror: {}", e))?;
        // The keybags durable before the checkpoint that points at them: a
        // crash in between leaves allocated-but-unreferenced blocks, which
        // fsck reclaims, rather than a catalog entry citing a keybag that
        // never landed.
        dev.sync().map_err(|e| format!("sync keybags: {}", e))?;
        sb.ckb_generation = ckb.generation();
        sb.ckb_crc32c = crate::checksum::crc32c(&ckb_data);
    }

    // Checkpoint.
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    dev.sync().map_err(|e| format!("sync: {}", e))?;

    // AFTER the commit: release the superseded CKB pair, migrate's janitor
    // rule — the volume exists either way, so a failure here is a warning
    // about two reclaimable blocks, not a failed create.
    if let Some((old_ckb, old_mirror)) = old_ckb_pair {
        let release = (|| -> Result<(), String> {
            alloc.unref_block(old_ckb)
                .map_err(|e| format!("release old container keybag: {}", e))?;
            alloc.unref_block(old_mirror)
                .map_err(|e| format!("release old container keybag mirror: {}", e))?;
            alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
            sb.refcount_tree_root = alloc.refcount_tree_root();
            sb.checksum_tree_root = alloc.checksum_tree_root();
            checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
                .map_err(|e| format!("commit: {}", e))?;
            Ok(())
        })();
        if let Err(e) = release {
            eprintln!("volume create: '{}' IS created — only releasing the \
                       superseded container keybag pair failed ({}); fsck \
                       will reclaim it.", name, e);
        }
    }

    if new_keybag.is_some() {
        eprintln!("Created encrypted volume '{}' (id={}, quota={}, reserve={}) \
                   with its own key", name, next_id, quota_blocks, reserve_blocks);
    } else {
        eprintln!("Created volume '{}' (id={}, quota={}, reserve={})",
            name, next_id, quota_blocks, reserve_blocks);
    }
    Ok(())
}

/// Delete a volume from the container.
///
/// The volume must be empty (only the root inode). Walks the volume's omap
/// and inode tree to verify emptiness, then removes from the catalog and
/// checkpoints. Refuses to delete the last remaining volume.
pub fn volume_delete(
    image_path: &str,
    name: &str,
    passphrase: Option<&[u8]>,
) -> Result<(), String> {
    use std::path::Path;
    use crate::inode::ROOT_INODE;

    let mut dev = BlockDevice::open(Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let mut sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    if sb.volume_catalog_root == 0 {
        return Err("image has no volume catalog — reformat with latest mkfs".into());
    }

    let mut container_omap = load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);

    // Look up the volume.
    let record = catalog.lookup_by_name(&dev, &container_omap, name)
        .map_err(|e| format!("{}", e))?;

    // Refuse to delete the last volume.
    let all_volumes = catalog.list(&dev, &container_omap)
        .map_err(|e| format!("list volumes: {}", e))?;
    if all_volumes.len() <= 1 {
        return Err("cannot delete the last volume in the container".into());
    }

    // The emptiness check below READS the volume's trees, so an encrypted
    // volume needs its key first. Without this the walk decrypted nothing
    // and the refusal surfaced as "fletcher64 mismatch" — a key problem
    // reported as corruption, on an image with nothing wrong.
    let vol_key = if record.is_volume_wide_encrypted() {
        if record.encryption_mode < 3 {
            // v1 containers hold exactly one volume (v1 `volume create`
            // refused more) and the last volume cannot be deleted, so this
            // arm is defensive, not a supported path.
            return Err(format!(
                "volume '{}' uses the v1 key hierarchy; run `engram-fs \
                 migrate` first", name));
        }
        let pass = passphrase.ok_or_else(|| format!(
            "volume '{}' is encrypted: deleting it walks its trees, which \
             needs its passphrase (--passphrase)", name))?;
        let vkb = read_volume_keybag(&dev, record.keybag_block, record.vkb_mirror)?;
        if record.volume_uuid != [0; 16] && vkb.volume_uuid != record.volume_uuid {
            return Err(format!(
                "parse keybag: keybag at {} belongs to a different volume",
                record.keybag_block));
        }
        let (_slot, vek) = vkb.unlock(pass)
            .map_err(|e| format!("unlock keybag: {}", e))?;
        dev.add_volume_key(name, vek)
    } else {
        record.key_slot()
    };

    // Verify volume is empty: only root inode, no directory entries.
    let omap = if record.omap_root != 0 {
        ObjectMap::with_root(record.omap_root, record.next_oid).keyed(vol_key)
    } else {
        ObjectMap::new(crate::omap::OID_FIRST).keyed(vol_key)
    };
    let mut vol = Volume::open_versioned(record.clone(), sb.sampling_factor);
    vol.set_key_id(vol_key);
    let vol = vol;

    // Check if root dir has any entries.
    let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE)
        .map_err(|e| format!("list root dir: {}", e))?;
    if !entries.is_empty() {
        return Err(format!(
            "volume '{}' is not empty ({} entries in root directory)",
            name, entries.len(),
        ));
    }

    // Take the volume's snapshots with it, in the SAME transaction as the
    // volume. Mounting auto-creates snapshots (auto-*, unmount-*), so a volume
    // that was ever mounted carries history that holds blocks; leaving those
    // records behind orphans them in the catalog, pointing at a volume that no
    // longer exists. For a plaintext volume that is only untidy — fsck warns
    // and the refcounts still hold the blocks. For an encrypted one it is a
    // trap: this delete frees the volume's keybag pair below, so an orphaned
    // snapshot's key is GONE and it becomes permanently unverifiable AND
    // undeletable, since nothing can walk its ciphertext to free its blocks.
    // They go now, while the volume's key is still installed on `vol_key`.
    //
    // A LOCKED snapshot is never swept silently — the lock means "do not delete
    // without deciding", the same contract the mount's auto-pruning and the CLI
    // honour. Refuse and name it; nothing has been written yet, so the image is
    // untouched.
    if sb.snapshot_catalog_root != 0 {
        let mut snap_catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
        let mine: Vec<_> = snap_catalog.list(&dev, &container_omap)
            .map_err(|e| format!("list snapshots: {}", e))?
            .into_iter()
            .filter(|s| s.volume_id == record.volume_id)
            .collect();
        if let Some(locked) = mine.iter().find(|s| s.locked != 0) {
            return Err(format!(
                "volume '{}' has a locked snapshot '{}'; unlock it first with \
                 `engram-fs snapshot unlock {}`, then retry the delete",
                name, locked.name, locked.name));
        }
        for snap in &mine {
            // The filter above matched by numeric volume_id, which is reused
            // (max-live + 1) and carries no uuid on the record. A snapshot left
            // orphaned by an OLDER `volume_delete` — one that froze a since-
            // deleted volume whose keybag is gone — can share this id. Its trees
            // are ciphertext under that dead key; walking them under `vol_key`
            // would fail the btree checksum and abort the whole delete, leaving
            // a healthy empty volume permanently undeletable. So confirm each
            // one actually decrypts under this volume's key before touching it.
            // A stranger is left exactly as it was (already orphaned, already
            // unfixable — its key died with its volume); it is not ours to free.
            if !crate::snapshot::snapshot_decrypts_under(&dev, snap, vol_key) {
                eprintln!("volume delete: snapshot '{}' shares volume '{}'s id but \
                           does not decrypt under its key — a stale orphan of a \
                           reused id; left untouched.", snap.name, name);
                continue;
            }
            // Keyed with the volume's slot: a snapshot froze this volume's
            // trees, so on an encrypted volume its nodes are ciphertext under
            // `vol_key`. All deletions land in the same in-memory allocator and
            // container omap as the volume removal below, and nothing is durable
            // until the one commit — so a failure here returns Err and leaves
            // the image exactly as it was.
            snapshot_delete_keyed(&dev, &mut alloc, &mut snap_catalog,
                &mut container_omap, &snap.name, vol_key)
                .map_err(|e| format!("delete snapshot '{}' of volume '{}': {}",
                    snap.name, name, e))?;
        }
        sb.snapshot_catalog_root = snap_catalog.root();
    }

    // Volume is empty — free its inode tree nodes and omap nodes.
    // Walk omap to find all physical blocks it maps.
    if record.omap_root != 0 {
        let omap_nodes = omap.walk_nodes(&dev)
            .map_err(|e| format!("walk omap nodes: {}", e))?;
        for addr in &omap_nodes {
            alloc.unref_block(*addr)
                .map_err(|e| format!("unref omap node {}: {}", addr, e))?;
        }
    }

    // The inode tree root is a virtual OID — resolve via omap to get physical addr.
    // For an empty volume, this is just the root node containing only the root inode.
    if record.inode_tree_root != 0 {
        let phys_addr = omap.lookup(&dev, record.inode_tree_root);
        if let Ok(addr) = phys_addr {
            alloc.unref_block(addr)
                .map_err(|e| format!("unref inode tree root {}: {}", addr, e))?;
        }
    }

    // The volume's keybag pair goes with it, same transaction as its trees.
    if record.encryption_mode >= 3 && record.keybag_block != 0 {
        alloc.unref_block(record.keybag_block)
            .map_err(|e| format!("unref volume keybag {}: {}", record.keybag_block, e))?;
        if record.vkb_mirror != 0 && record.vkb_mirror != crate::block::BLOCK_ADDR_INVALID {
            alloc.unref_block(record.vkb_mirror)
                .map_err(|e| format!("unref keybag mirror {}: {}", record.vkb_mirror, e))?;
        }
    }

    // Remove from catalog.
    catalog.delete(&dev, &mut alloc, &mut container_omap, record.volume_id)
        .map_err(|e| format!("delete from catalog: {}", e))?;

    // Flush container omap.
    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // Drop the volume's CKB entry — a fresh pair, never over the committed
    // one, for the same crash-window reason as `volume_create`. The freed
    // seat is reusable; a stale entry would instead pin a dead volume's
    // watermark and keybag locator forever.
    let old_ckb_pair = if record.encryption_mode >= 3
        && record.volume_uuid != [0; 16]
        && sb.ckb_block != 0
    {
        let mut ckb = read_container_keybag(&dev, &sb)?;
        if ckb.remove(&record.volume_uuid) {
            ckb.set_generation(ckb.generation() + 1);
            let pair = (sb.ckb_block, sb.ckb_mirror);
            sb.ckb_block = alloc.alloc()
                .map_err(|e| format!("alloc container keybag: {}", e))?;
            sb.ckb_mirror = alloc.alloc()
                .map_err(|e| format!("alloc container keybag mirror: {}", e))?;
            let ckb_data = ckb.to_block();
            dev.write_block_plain(sb.ckb_block, &ckb_data)
                .map_err(|e| format!("write container keybag: {}", e))?;
            dev.write_block_plain(sb.ckb_mirror, &ckb_data)
                .map_err(|e| format!("write container keybag mirror: {}", e))?;
            dev.sync().map_err(|e| format!("sync keybags: {}", e))?;
            sb.ckb_generation = ckb.generation();
            sb.ckb_crc32c = crate::checksum::crc32c(&ckb_data);
            Some(pair)
        } else {
            None
        }
    } else {
        None
    };

    // Checkpoint.
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    dev.sync().map_err(|e| format!("sync: {}", e))?;

    // Janitor, after the point of no return — as in create and migrate.
    if let Some((old_ckb, old_mirror)) = old_ckb_pair {
        let release = (|| -> Result<(), String> {
            alloc.unref_block(old_ckb)
                .map_err(|e| format!("release old container keybag: {}", e))?;
            alloc.unref_block(old_mirror)
                .map_err(|e| format!("release old container keybag mirror: {}", e))?;
            alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
            sb.refcount_tree_root = alloc.refcount_tree_root();
            sb.checksum_tree_root = alloc.checksum_tree_root();
            checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
                .map_err(|e| format!("commit: {}", e))?;
            Ok(())
        })();
        if let Err(e) = release {
            eprintln!("volume delete: '{}' IS deleted — only releasing the \
                       superseded container keybag pair failed ({}); fsck \
                       will reclaim it.", name, e);
        }
    }

    eprintln!("Deleted volume '{}'.", name);
    Ok(())
}

/// List all volumes in the container.
pub fn volume_list(
    image_path: &str,
) -> Result<(), String> {
    use std::path::Path;

    let mut dev = BlockDevice::open(Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;

    if sb.volume_catalog_root == 0 {
        // Legacy single-volume mode: show what we can from superblock.
        eprintln!("1 volume(s) (legacy single-volume mode):");
        eprintln!("  {:>4}  {:<20}  {:>10}  {:>10}  {:>10}  {:>12}",
            "ID", "NAME", "USED", "QUOTA", "RESERVE", "OMAP_ROOT");
        eprintln!("  {:>4}  {:<20}  {:>10}  {:>10}  {:>10}  {:>12}",
            1, "root", sb.used_blocks, 0, 0, sb.omap_root);
        return Ok(());
    }

    let container_omap = load_container_omap(&sb);
    let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    let volumes = catalog.list(&dev, &container_omap)
        .map_err(|e| format!("list volumes: {}", e))?;

    eprintln!("{} volume(s):", volumes.len());
    eprintln!("  {:>4}  {:<20}  {:>10}  {:>10}  {:>10}  {:>12}",
        "ID", "NAME", "USED", "QUOTA", "RESERVE", "OMAP_ROOT");
    for v in &volumes {
        eprintln!("  {:>4}  {:<20}  {:>10}  {:>10}  {:>10}  {:>12}",
            v.volume_id, v.name, v.used_blocks, v.quota_blocks, v.reserve_blocks, v.omap_root);
    }

    Ok(())
}

// ── Offline compression CLI ─────────────────────────────────────────

/// Compress a file offline inside a container image.
///
/// Opens the image, resolves `path` to an inode, compresses the file
/// data using zstd, stores the block table as xattr, then checkpoints.
///
/// Returns `CompressionStats` with compression ratio and block counts.
pub fn compress_file(
    image_path: &str,
    path: &str,
    level: i32,
) -> Result<crate::compress::CompressionStats, String> {
    use crate::compress::compress_file_offline;
    use crate::volume::Volume;
    use crate::checkpoint::checkpoint_commit;

    let mut dev = BlockDevice::open(std::path::Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let mut sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    let (record, omap) = load_volume(&dev, &sb, "root", true)?;
    let mut omap = omap;
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);

    // Resolve path to inode ID
    let inode_id = vol.resolve_path_with_omap(&dev, &omap, path)
        .map_err(|e| format!("resolve path '{}': {}", path, e))?;

    let stats = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, inode_id, level)
        .map_err(|e| format!("compress: {}", e))?;

    // Only checkpoint if the file was actually compressed (ratio < 1.0 or empty file)
    if stats.blocks_after < stats.blocks_before || stats.original_size == 0 {
        // Flush omap and checkpoint
        vol.sync_record();
        omap.flush(&dev, &mut alloc)
            .map_err(|e| format!("flush omap: {}", e))?;
        sb.volume_root = vol.inode_tree_root();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        // Update volume catalog if multi-volume.
        if sb.volume_catalog_root != 0 {
            vol.record.omap_root = omap.root();
            vol.record.next_oid = omap.next_oid();
            let mut container_omap = load_container_omap(&sb);
            let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
            catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record)
                .map_err(|e| format!("update volume catalog: {}", e))?;
            container_omap.flush(&dev, &mut alloc)
                .map_err(|e| format!("flush container omap: {}", e))?;
            sb.container_omap_root = container_omap.root();
            sb.container_omap_next_oid = container_omap.next_oid();
            sb.volume_catalog_root = catalog.root();
        }
        alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        checkpoint_commit(&mut dev, &mut sb, &mut alloc)
            .map_err(|e| format!("checkpoint: {}", e))?;
        dev.sync().map_err(|e| format!("sync: {}", e))?;
    }

    Ok(stats)
}

/// Decompress a compressed file offline inside a container image.
///
/// Opens the image, resolves `path` to an inode, decompresses the file
/// data, restores uncompressed blocks, removes the compression xattr,
/// then checkpoints.
pub fn decompress_file(
    image_path: &str,
    path: &str,
) -> Result<(), String> {
    use crate::compress::decompress_file_offline;
    use crate::volume::Volume;
    use crate::checkpoint::checkpoint_commit;

    let mut dev = BlockDevice::open(std::path::Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let mut sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    let (record, omap) = load_volume(&dev, &sb, "root", true)?;
    let mut omap = omap;
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);

    // Resolve path to inode ID
    let inode_id = vol.resolve_path_with_omap(&dev, &omap, path)
        .map_err(|e| format!("resolve path '{}': {}", path, e))?;

    decompress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, inode_id)
        .map_err(|e| format!("decompress: {}", e))?;

    // Flush omap and checkpoint
    vol.sync_record();
    omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush omap: {}", e))?;
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    // Update volume catalog if multi-volume.
    if sb.volume_catalog_root != 0 {
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut container_omap = load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record)
            .map_err(|e| format!("update volume catalog: {}", e))?;
        container_omap.flush(&dev, &mut alloc)
            .map_err(|e| format!("flush container omap: {}", e))?;
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
    }
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    dev.sync().map_err(|e| format!("sync: {}", e))?;

    Ok(())
}

// ── TRIM ────────────────────────────────────────────────────────────

/// Report from an offline trim operation.
pub struct TrimReport {
    pub blocks_trimmed: u64,
    pub bytes_reclaimed: u64,
    pub runs_punched: u64,
}

/// Invalidate every checkpoint ring slot except the newest valid one.
///
/// The bitmap describes the newest checkpoint only. Older slots in the ring
/// are still fully valid superblocks whose trees reference blocks that have
/// since been freed — those blocks are free in the bitmap, so trim is about to
/// punch them. Recovery falling back to such a slot (newest slot torn) or an
/// explicit `checkpoint rollback` would then mount a checksum-clean superblock
/// over holes and read zeroes as file data, with nothing detecting it.
///
/// Their data is gone either way once the holes are punched, so retire the
/// slots first: an honest "checkpoint not found" beats silent zeroes. Ordering
/// matters — the slots must be durably dead BEFORE the first hole is punched,
/// or a crash mid-trim leaves live slots pointing at punched blocks.
fn retire_stale_checkpoints(dev: &BlockDevice) -> Result<(), String> {
    use crate::block::zero_block;
    use crate::checkpoint::CHECKPOINT_AREA_BLOCKS;
    use crate::checksum::fletcher64;

    const CK_SUM_OFF: usize = BLOCK_SIZE - 8;

    // Mirrors checkpoint::read_slot (private): Fletcher-64 + parse + validate.
    let slot_seq = |slot: BlockAddress| -> Option<u64> {
        let mut buf = zero_block();
        dev.read_block_plain(slot, &mut buf).ok()?;
        let stored = u64::from_le_bytes(buf[CK_SUM_OFF..].try_into().ok()?);
        if stored != fletcher64(&buf[..CK_SUM_OFF]) {
            return None;
        }
        let sb = Superblock::from_block(&buf).ok()?;
        sb.validate(dev.block_count()).ok()?;
        Some(sb.checkpoint_seq)
    };

    let valid: Vec<(BlockAddress, u64)> = (0..CHECKPOINT_AREA_BLOCKS)
        .filter_map(|slot| slot_seq(slot).map(|seq| (slot, seq)))
        .collect();
    let keep = match valid.iter().max_by_key(|&&(_, seq)| seq) {
        Some(&(slot, _)) => slot,
        None => return Ok(()), // nothing valid to protect
    };

    let mut retired = 0u64;
    for &(slot, seq) in &valid {
        if slot == keep {
            continue;
        }
        // A ring slot is container metadata; zeroing it through the volume
        // class would trip the fixed-region cross-check, and rightly.
        dev.write_block_plain(slot, &crate::block::zero_block())
            .map_err(|e| format!("retire checkpoint slot {}: {}", slot, e))?;
        debug!("trim: retired stale checkpoint slot {} (seq {})", slot, seq);
        retired += 1;
    }
    if retired > 0 {
        dev.sync().map_err(|e| format!("sync after retiring checkpoints: {}", e))?;
        warn!("trim: retired {} stale checkpoint(s); only the newest remains \
               recoverable (trim punches the blocks the older ones reference)", retired);
    }
    Ok(())
}


/// Persist a volume's mutated state and commit it.
///
/// Offline commands kept re-deriving this sequence by hand and kept getting it
/// wrong the same way: updating the legacy superblock fields but not the VOLUME
/// CATALOG, which is the authority on a multi-volume image. The omap flush has
/// already freed the previous roots by then, so the catalog is left pointing at
/// freed blocks — fsck reports use-after-free and the work is invisible on the
/// next mount. One function, one order, every caller.
pub fn commit_volume_state(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    sb: &mut Superblock,
    vol: &mut Volume,
    omap: &mut ObjectMap,
) -> Result<(), String> {
    vol.sync_record();
    omap.flush(dev, alloc).map_err(|e| format!("flush omap: {}", e))?;

    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();

    if sb.volume_catalog_root != 0 {
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut container_omap = load_container_omap(sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(dev, alloc, &mut container_omap, &vol.record)
            .map_err(|e| format!("update volume catalog: {}", e))?;
        container_omap.flush(dev, alloc)
            .map_err(|e| format!("flush container omap: {}", e))?;
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
    }

    alloc.flush(dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint::checkpoint_commit(dev, sb, alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    Ok(())
}

/// Walk bitmap, find all free blocks, punch holes in the backing file.
///
/// This is the offline trim tool — reclaims backing-file space for blocks
/// that are free in the bitmap but still occupy physical storage.
///
/// Refuses to run against a live read-write mount via the `ensure_not_mounted`
/// gate in the CLI (`mutating_target` routes non-`--dry-run` trim through it).
///
/// Verify-before-destroy: punching a block that fsck classifies as
/// use-after-free (reachable from a live inode, yet marked free in the bitmap)
/// turns recoverable corruption into zeroes with no error path anywhere. The
/// check runs here, at the point of destruction, so every caller inherits it —
/// `force` exists for the operator who has decided the data is already lost.
pub fn trim_image(
    dev: &mut BlockDevice,
    alloc: &Allocator,
    sb: &Superblock,
    dry_run: bool,
    force: bool,
) -> Result<TrimReport, String> {
    if !dry_run && !force {
        let report = crate::fsck::fsck(dev, alloc, sb);
        let uaf = report.findings.iter()
            .filter(|f| f.category == "bitmap" && f.message.contains("use-after-free"))
            .count();
        if uaf > 0 {
            return Err(format!(
                "image has {} block(s) reachable but marked free (use-after-free) — \
                 trimming would zero live data permanently. Run `fsck --repair` \
                 first, or pass --force to trim anyway.", uaf));
        }
    }
    let total = alloc.total_blocks();
    let mut runs: Vec<(BlockAddress, u64)> = Vec::new();
    let mut current_start: Option<BlockAddress> = None;
    let mut current_count: u64 = 0;

    for addr in 0..total {
        let free = alloc.is_free(addr).map_err(|e| format!("check block {}: {}", addr, e))?;
        if free {
            if let Some(start) = current_start {
                if addr == start + current_count {
                    current_count += 1;
                } else {
                    runs.push((start, current_count));
                    current_start = Some(addr);
                    current_count = 1;
                }
            } else {
                current_start = Some(addr);
                current_count = 1;
            }
        }
    }
    if let Some(start) = current_start {
        runs.push((start, current_count));
    }

    let blocks_trimmed: u64 = runs.iter().map(|&(_, c)| c).sum();
    let bytes_reclaimed = blocks_trimmed * BLOCK_SIZE as u64;
    let runs_punched = runs.len() as u64;

    if !dry_run && blocks_trimmed > 0 && dev.trim_supported() {
        retire_stale_checkpoints(dev)?;
        for (start, count) in &runs {
            dev.queue_trim(*start, *count);
        }
        dev.flush_trim().map_err(|e| format!("flush trim: {}", e))?;
    }

    Ok(TrimReport {
        blocks_trimmed,
        bytes_reclaimed,
        runs_punched,
    })
}

// ── Defragmentation wrappers ────────────────────────────────────────

/// Analyze fragmentation on a volume.
pub fn defrag_analyze(
    dev: &BlockDevice,
    sb: &Superblock,
    volume_name: &str,
    threshold: usize,
) -> Result<crate::defrag::FragReport, String> {
    let (record, _) = load_volume(dev, sb, volume_name, false)?;
    let omap = ObjectMap::with_root(record.omap_root, record.next_oid);
    crate::defrag::analyze_fragmentation(dev, record.inode_tree_root, &omap, threshold)
}

/// Run offline defragmentation on a volume and PERSIST the result.
///
/// Defrag rewrites inodes through the omap; the previous version of this
/// function dropped the mutated omap/volume on the floor and returned only
/// the report — the caller's commit then released the old data blocks while
/// the on-disk inodes still pointed at them. All persistence (omap flush,
/// catalog update, superblock roots, commit) now happens HERE, atomically
/// with the mutation.
pub fn defrag_run(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    sb: &mut Superblock,
    volume_name: &str,
    threshold: usize,
    dry_run: bool,
) -> Result<crate::defrag::DefragVolumeReport, String> {
    use crate::checkpoint::checkpoint_commit;

    let (record, _) = load_volume(dev, sb, volume_name, false)?;
    let mut omap = ObjectMap::with_root(record.omap_root, record.next_oid);
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let report = crate::defrag::defrag_volume(
        dev, alloc, &mut vol, &mut omap, threshold, sb.sampling_factor, dry_run)?;

    if !dry_run && report.files_defragged > 0 {
        vol.sync_record();
        omap.flush(dev, alloc).map_err(|e| format!("flush omap: {}", e))?;
        sb.volume_root = vol.inode_tree_root();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        if sb.volume_catalog_root != 0 {
            vol.record.omap_root = omap.root();
            vol.record.next_oid = omap.next_oid();
            let mut container_omap = load_container_omap(sb);
            let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
            catalog.update(dev, alloc, &mut container_omap, &vol.record)
                .map_err(|e| format!("update volume catalog: {}", e))?;
            container_omap.flush(dev, alloc)
                .map_err(|e| format!("flush container omap: {}", e))?;
            sb.container_omap_root = container_omap.root();
            sb.container_omap_next_oid = container_omap.next_oid();
            sb.volume_catalog_root = catalog.root();
        }
        alloc.flush(dev).map_err(|e| format!("flush allocator: {}", e))?;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        checkpoint_commit(dev, sb, alloc).map_err(|e| format!("checkpoint: {}", e))?;
        alloc.punch_trims(dev).map_err(|e| format!("punch trims: {}", e))?;
    }
    Ok(report)
}

// ── Tests ────────────────────────────────────────────────────────────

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
        let path = acquire_lock_file(image_str).unwrap();
        assert!(path.exists());

        // Read lock file — should contain our PID.
        let contents = std::fs::read_to_string(&path).unwrap();
        let pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(pid, std::process::id());

        // Acquire again — should fail (our PID is alive).
        let err = acquire_lock_file(image_str);
        assert!(err.is_err());
        assert!(err.unwrap_err().contains("already mounted"));

        // Release lock.
        release_lock_file(&path);
        assert!(!path.exists());

        // Acquire again — should succeed after release.
        let path2 = acquire_lock_file(image_str).unwrap();
        assert!(path2.exists());
        release_lock_file(&path2);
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
        let path = acquire_lock_file(image_str).unwrap();
        assert!(path.exists());
        let contents = std::fs::read_to_string(&path).unwrap();
        let pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(pid, std::process::id());

        release_lock_file(&path);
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
            inode_type: InodeType::File,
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

    // ── Sprint 13.15: Timestamp conversion tests ─────────────────────

    #[test]
    fn system_time_to_ns_epoch() {
        assert_eq!(system_time_to_ns(UNIX_EPOCH), 0);
    }

    #[test]
    fn system_time_to_ns_roundtrip() {
        let ns: u64 = 1_700_000_000_000_000_000; // ~ 2023-11-14
        let st = ns_to_system_time(ns);
        assert_eq!(system_time_to_ns(st), ns);
    }

    #[test]
    fn time_or_now_to_ns_specific() {
        let ns: u64 = 1_600_000_000_000_000_000; // ~ 2020-09-13
        let st = ns_to_system_time(ns);
        let result = time_or_now_to_ns(fuser::TimeOrNow::SpecificTime(st));
        assert_eq!(result, ns);
    }

    #[test]
    fn time_or_now_to_ns_now() {
        let before = crate::inode::now_ns();
        let result = time_or_now_to_ns(fuser::TimeOrNow::Now);
        let after = crate::inode::now_ns();
        assert!(result >= before);
        assert!(result <= after);
    }
}
