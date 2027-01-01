//! Image lifecycle for `engramctl`: open, commit, and the `<image>.lock`
//! sidecar that keeps an offline path from mutating a mounted image.
//!
//! Spec: `docs/ENGRAMCTL-SPEC.md` §4.1 (canonical open sequence), §4.7 (commit
//! sequence), §5.7 (frozen signatures), §7.2 (consistency caveat), §9.1 (lock
//! semantics).
//!
//! Invariants honoured here:
//!   * The open sequence is exactly §4.1 — recover the checkpoint, load the
//!     allocator, load the CAB when present, install the checksum tree root.
//!     Skipping either of the last two corrupts a later commit.
//!   * The commit sequence is exactly §4.7 — volume omap, container omap,
//!     roots into the superblock, `alloc.flush` last among tree writers, then
//!     `checkpoint_commit`, then `sync`.
//!   * A read-only open never writes and never takes a lock; it degrades to
//!     `ENG-W-0901` when the image is mounted (§0.4).
//!   * The lock file is byte-compatible with `fuse_fs::acquire_lock_file`:
//!     `<image>.lock` containing the decimal PID and one `\n`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};

use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::crypto::Vek;
use crate::fuse_fs;
use crate::omap::ObjectMap;
use crate::snapshot::SnapshotCatalog;
use crate::superblock::Superblock;
use crate::volume::{VolumeCatalog, VolumeRecord};

use super::args::Ctx;
use super::diag::{lib, CtlError};
use super::json::JsonValue;
use super::secret::Passphrase;
use super::table::human_bytes;

/// Sub-version letter this build writes (`superblock::Superblock::new`).
/// An image above it was written by a newer engramctl: `ENG-W-0101`.
use crate::superblock::CURRENT_SUB_VERSION;

/// An opened container image plus everything a command needs to read or
/// mutate it.
pub struct Image {
    pub path: String,
    pub dev: BlockDevice,
    pub alloc: Allocator,
    pub sb: Superblock,
    pub container_omap: ObjectMap,
    /// `Some` only for a read-write open outside `--dry-run`; the guard
    /// releases the lock on drop and decides `is_read_only`.
    lock: Option<LockGuard>,
    /// True when a live lock was observed at open time (§7.2).
    mounted: bool,
}

/// Open read-only. No lock is taken and nothing is written. When the image is
/// locked by a live process the result is still returned, with `ENG-W-0901`
/// and a point-in-time consistency caveat (§0.4, §7.2).
pub fn open_ro(ctx: &Ctx, path: &str) -> Result<Image, CtlError> {
    let mounted = warn_if_mounted(ctx, path);
    let image = open_inner(path, None, mounted)?;
    warn_sub_version(ctx, &image);
    Ok(image)
}

/// Open read-write, acquiring `<image>.lock` first. A live holder is
/// `ENG-E-0902` of class *busy* (exit 4); a stale lock is removed with
/// `ENG-W-0903`. Under `ctx.dry_run` this behaves exactly like [`open_ro`]:
/// no lock is created and [`Image::commit`] refuses (§1.5, §9.1).
pub fn open_rw(ctx: &Ctx, path: &str) -> Result<Image, CtlError> {
    if ctx.dry_run {
        return open_ro(ctx, path);
    }
    if let LockState::Stale(pid) = lock_state(path) {
        ctx.warn(
            "ENG-W-0903",
            format!("removed stale lock file for PID {}", pid),
            None,
        );
    }
    let guard = acquire_lock(path)?;
    install_signal_handler();
    let image = open_inner(path, Some(guard), false)?;
    warn_sub_version(ctx, &image);
    Ok(image)
}

/// Warn when the image is held by a live process; returns whether it is.
fn warn_if_mounted(ctx: &Ctx, path: &str) -> bool {
    match lock_state(path) {
        LockState::Held(pid) => {
            ctx.warn(
                "ENG-W-0901",
                format!("image is locked by live PID {}; results are point-in-time", pid),
                None,
            );
            true
        }
        _ => false,
    }
}

/// Warn when the on-disk sub-version is newer than this build understands.
fn warn_sub_version(ctx: &Ctx, image: &Image) {
    if image.sb.sub_version > CURRENT_SUB_VERSION {
        ctx.warn(
            "ENG-W-0101",
            format!(
                "image sub-version {} is newer than this build",
                image.sb.version_display()
            ),
            None,
        );
    }
}

/// The §4.1 open sequence. `lock` is `Some` for a read-write open.
fn open_inner(path: &str, lock: Option<LockGuard>, mounted: bool) -> Result<Image, CtlError> {
    let mut dev = BlockDevice::open(Path::new(path))
        .map_err(|e| lib("ENG-E-0100", "open image", e).ctx("image", JsonValue::s(path)))?;
    let sb = crate::checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| lib("ENG-E-0104", "recover checkpoint", e).ctx("image", JsonValue::s(path)))?;
    let mut alloc = Allocator::load(
        &mut dev,
        sb.checkpoint_seq,
        sb.bitmap_start,
        sb.refcount_tree_root,
        sb.block_count,
        sb.cib_start,
    )
    .map_err(|e| lib("ENG-E-0500", "load allocator", e).ctx("image", JsonValue::s(path)))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc
            .load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| lib("ENG-E-0500", "load CAB", e).ctx("image", JsonValue::s(path)))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    let container_omap = fuse_fs::load_container_omap(&sb);
    Ok(Image {
        path: path.to_string(),
        dev,
        alloc,
        sb,
        container_omap,
        lock,
        mounted,
    })
}

impl Image {
    /// True when this handle holds no lock and therefore may not commit.
    pub fn is_read_only(&self) -> bool {
        self.lock.is_none()
    }

    /// `"stable"`, or `"point-in-time-unstable"` when the image was locked by
    /// a live process at open time (§7.2).
    pub fn consistency(&self) -> &'static str {
        if self.mounted {
            "point-in-time-unstable"
        } else {
            "stable"
        }
    }

    /// A volume record and its object map. An empty `name` means `root`.
    pub fn volume(&self, name: &str) -> Result<(VolumeRecord, ObjectMap), CtlError> {
        let name = if name.is_empty() { "root" } else { name };
        if self.legacy_single_volume() && name != "root" {
            return Err(CtlError::new(
                "ENG-E-0200",
                format!("volume '{}' not found: image is legacy single-volume", name),
            )
            .ctx("volume", JsonValue::s(name)));
        }
        fuse_fs::load_volume(&self.dev, &self.sb, name, !self.is_read_only()).map_err(|e| {
            CtlError::new("ENG-E-0200", format!("volume '{}': {}", name, e))
                .ctx("volume", JsonValue::s(name))
        })
    }

    /// Every volume in the catalog, or the one synthesised record of a legacy
    /// single-volume image (§4.2).
    pub fn volumes(&self) -> Result<Vec<VolumeRecord>, CtlError> {
        if self.legacy_single_volume() {
            let (record, _) = self.volume("root")?;
            return Ok(vec![record]);
        }
        VolumeCatalog::with_root(self.sb.volume_catalog_root)
            .list(&self.dev, &self.container_omap)
            .map_err(|e| lib("ENG-E-0200", "list volumes", e))
    }

    /// True when the image predates the volume catalog (§4.2).
    pub fn legacy_single_volume(&self) -> bool {
        self.sb.volume_catalog_root == 0
    }

    /// The snapshot catalog, or `None` when the image has no snapshots.
    pub fn snapshot_catalog(&self) -> Option<SnapshotCatalog> {
        if self.sb.snapshot_catalog_root == 0 {
            None
        } else {
            Some(SnapshotCatalog::with_root(self.sb.snapshot_catalog_root))
        }
    }

    /// Unlock an encrypted volume. Volume-wide mode installs the VEK in the
    /// device and yields `Ok(None)`; per-file mode returns the VEK for
    /// `Volume::set_per_file_vek`. An unencrypted volume is `Ok(None)` and
    /// needs no passphrase.
    pub fn unlock(
        &self,
        record: &VolumeRecord,
        pass: Option<&Passphrase>,
    ) -> Result<Option<Vek>, CtlError> {
        if !record.encrypted {
            return Ok(None);
        }
        let pass = pass.ok_or_else(|| {
            CtlError::new(
                "ENG-E-0802",
                format!("volume '{}' is encrypted and needs a passphrase", record.name),
            )
            .ctx("volume", JsonValue::s(record.name.clone()))
        })?;
        fuse_fs::unlock_volume(&self.dev, record, pass.as_bytes()).map_err(|e| {
            // The library reports keybag I/O and parse failures separately from
            // a rejected passphrase; neither message can contain the secret.
            let code = if e.starts_with("unlock keybag") {
                "ENG-E-0803"
            } else {
                "ENG-E-0801"
            };
            CtlError::new(code, format!("unlock volume '{}': {}", record.name, e))
                .ctx("volume", JsonValue::s(record.name.clone()))
        })
    }

    /// The §4.7 commit sequence. Pass the volume omap when one was mutated;
    /// the container omap is always flushed. Order is load-bearing: tree
    /// flushes, roots into the superblock, `alloc.flush`, commit, `sync`.
    pub fn commit(&mut self, volume_omap: Option<&mut ObjectMap>) -> Result<(), CtlError> {
        if self.is_read_only() {
            return Err(CtlError::new(
                "ENG-E-0106",
                "refusing to commit: the image was opened read-only",
            )
            .ctx("image", JsonValue::s(self.path.clone())));
        }
        if let Some(omap) = volume_omap {
            omap.flush(&self.dev, &mut self.alloc)
                .map_err(|e| lib("ENG-E-0106", "flush volume omap", e))?;
        }
        self.container_omap
            .flush(&self.dev, &mut self.alloc)
            .map_err(|e| lib("ENG-E-0106", "flush container omap", e))?;
        self.sb.container_omap_root = self.container_omap.root();
        self.sb.container_omap_next_oid = self.container_omap.next_oid();
        self.alloc
            .flush(&mut self.dev)
            .map_err(|e| lib("ENG-E-0106", "flush allocator", e))?;
        self.sb.refcount_tree_root = self.alloc.refcount_tree_root();
        self.sb.checksum_tree_root = self.alloc.checksum_tree_root();
        crate::checkpoint::checkpoint_commit(&mut self.dev, &mut self.sb, &mut self.alloc)
            .map_err(|e| lib("ENG-E-0106", "commit checkpoint", e))?;
        self.dev
            .sync()
            .map_err(|e| lib("ENG-E-0106", "sync device", e))?;
        Ok(())
    }

    /// Identity fields shared by every `show`-style command: path, consistency
    /// caveat, label, version and block geometry.
    pub fn identity_json(&self) -> JsonValue {
        let block_size = self.sb.block_size as u64;
        let total_blocks = self.sb.block_count;
        let free_blocks = self.alloc.free_count();
        let used_blocks = total_blocks.saturating_sub(free_blocks);
        let mut pairs: Vec<(String, JsonValue)> = Vec::new();
        pairs.push(("image".to_string(), JsonValue::s(self.path.clone())));
        pairs.push((
            "consistency".to_string(),
            JsonValue::s(self.consistency()),
        ));
        pairs.push((
            "label".to_string(),
            JsonValue::s(self.sb.container_label.clone()),
        ));
        pairs.push((
            "version".to_string(),
            JsonValue::s(self.sb.version_display()),
        ));
        pairs.push((
            "block_size_bytes".to_string(),
            JsonValue::u(block_size),
        ));
        pairs.push(("block_count".to_string(), JsonValue::u(total_blocks)));
        JsonValue::push_bytes(
            &mut pairs,
            "total_size",
            total_blocks.saturating_mul(block_size),
        );
        pairs.push(("used_blocks".to_string(), JsonValue::u(used_blocks)));
        pairs.push(("free_blocks".to_string(), JsonValue::u(free_blocks)));
        pairs.push((
            "used_pct".to_string(),
            JsonValue::pct(used_blocks, total_blocks),
        ));
        pairs.push((
            "checkpoint_seq".to_string(),
            JsonValue::u(self.sb.checkpoint_seq),
        ));
        pairs.push((
            "legacy_single_volume".to_string(),
            JsonValue::b(self.legacy_single_volume()),
        ));
        JsonValue::Object(pairs)
    }

    /// Human-readable container size, for text rendering.
    pub fn total_size_human(&self) -> String {
        human_bytes(self.sb.block_count.saturating_mul(self.sb.block_size as u64))
    }

    /// Close the image and release the lock without committing. Required
    /// before delegating to a path-based `fuse_fs` helper (§4.6).
    pub fn close(self) {
        drop(self);
    }
}

// ── Lock sidecar ───────────────────────────────────────────────────

/// State of the `<image>.lock` sidecar (§9.1).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LockState {
    /// No lock file.
    Unlocked,
    /// Held by a process that answers `kill(pid, 0)`.
    Held(u32),
    /// A lock file whose holder is gone (or whose content is unparseable,
    /// reported as PID 0).
    Stale(u32),
}

/// `<image>.lock` — identical to `fuse_fs`'s own lock path.
pub fn lock_path(image_path: &str) -> PathBuf {
    PathBuf::from(format!("{}.lock", image_path))
}

/// Read the lock sidecar and decide whether its holder is alive (§9.1).
pub fn lock_state(image_path: &str) -> LockState {
    let path = lock_path(image_path);
    let contents = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return LockState::Unlocked,
    };
    let pid: u32 = match contents.lines().next().map(str::trim).map(str::parse) {
        Some(Ok(pid)) => pid,
        _ => return LockState::Stale(0),
    };
    // SAFETY: signal 0 performs the permission and existence check only.
    // EPERM means the process exists but belongs to another user: alive,
    // exactly as fuse_fs reads it (t-2153). Taking it for dead let a second
    // user's engramctl replace a live mount's lock.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    let alive = rc == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if alive {
        LockState::Held(pid)
    } else {
        LockState::Stale(pid)
    }
}

/// Ownership token for `<image>.lock`. `Drop` removes the file best-effort and
/// never panics; the signal handler removes it too (§9.1).
pub struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        unregister_lock(&self.path);
    }
}

/// Take `<image>.lock`, replacing a stale one. A live holder is
/// `ENG-E-0902` of class *busy* (exit 4), with the PID in `context.pid`.
pub fn acquire_lock(image_path: &str) -> Result<LockGuard, CtlError> {
    let path = lock_path(image_path);
    match lock_state(image_path) {
        LockState::Held(pid) => {
            return Err(CtlError::busy(
                "ENG-E-0902",
                format!("image is locked by live PID {}", pid),
            )
            .ctx("image", JsonValue::s(image_path))
            .ctx("pid", JsonValue::u(pid as u64)));
        }
        LockState::Stale(_) => {
            let _ = std::fs::remove_file(&path);
        }
        LockState::Unlocked => {}
    }
    // Published atomically (t-2153). A check-then-write let two starters
    // both see "unlocked" and both take the lock. A bare O_EXCL create
    // still left an instant where the file existed but was empty, and a
    // competitor read that as stale (PID 0) and deleted it. So the PID is
    // written to a private file first, then hard-linked into place: link()
    // fails if the lock exists, and a visible lock always has its PID. A
    // stale file was removed above, so AlreadyExists means a competitor won.
    // It is busy, and its file is left alone.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = PathBuf::from(format!("{}.{}.{}.tmp", path.display(), std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::write(&tmp, format!("{}\n", std::process::id()))
        .map_err(|e| lib("ENG-E-0100", "create lock file", e).ctx("image", JsonValue::s(image_path)))?;
    let linked = std::fs::hard_link(&tmp, &path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(CtlError::busy("ENG-E-0902", "image lock was taken by another process".to_string())
                .ctx("image", JsonValue::s(image_path)));
        }
        Err(e) => return Err(lib("ENG-E-0100", "create lock file", e).ctx("image", JsonValue::s(image_path))),
    }
    register_lock(&path);
    Ok(LockGuard { path })
}

/// Lock files held by this process, so the signal handler can remove them.
static HELD_LOCKS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static SIGNAL_HANDLER: Once = Once::new();

fn register_lock(path: &Path) {
    if let Ok(mut held) = HELD_LOCKS.lock() {
        held.push(path.to_path_buf());
    }
}

fn unregister_lock(path: &Path) {
    if let Ok(mut held) = HELD_LOCKS.lock() {
        held.retain(|p| p != path);
    }
}

/// Install the `SIGINT`/`SIGTERM` handler that releases every held lock and
/// exits 4 with `ENG-E-0011` (§7.8). Installed once; a pre-existing handler
/// (for instance `fuse_fs`'s own) is left alone.
fn install_signal_handler() {
    SIGNAL_HANDLER.call_once(|| {
        let _ = ctrlc::set_handler(|| {
            if let Ok(held) = HELD_LOCKS.lock() {
                for path in held.iter() {
                    let _ = std::fs::remove_file(path);
                }
            }
            // Class *busy*: interrupted while holding the lock is exit 4 (§6).
            let err = CtlError::busy("ENG-E-0011", "interrupted");
            eprint!("{}", err.render_text(false));
            std::process::exit(err.exit_code());
        });
    });
}

#[cfg(test)]
#[path = "image_test.rs"]
mod tests;
