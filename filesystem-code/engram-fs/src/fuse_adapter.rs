//! The fuser `Filesystem` trait implementation for `EngramFs` (t-2149 stage
//! B): moved out of the old `fuse_fs.rs` monolith unchanged. Everything
//! platform-free that this adapter drives lives in `engram_core::session`
//! and `engram_core::image` instead.

use std::ffi::OsStr;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEntry, ReplyOpen, ReplyStatfs, Request,
};
use log::{debug, error, info, warn};

use engram_core::block::BLOCK_SIZE;
use engram_core::clone::{clone_blocks_to_existing_with_omap, clone_range_with_omap, delete_then_release, DeleteError};
use engram_core::inode::{Inode, InodeType};
use engram_core::names::{entry_name, existing_name, MAX_NAME_LEN};
use engram_core::session::{
    lock_status, prune_auto_snapshots, release_lock_file, try_auto_snapshot_mount,
    try_auto_snapshot_unmount, visible_stored_xattr, visible_stored_xattr_names, EngramFs,
    FsState,
};

use engram_core::volume::VolumeError;
use engram_core::errors::{classify_volume_error, FsError};

// ── Constants ───────────────────────────────────────────────────────

/// Attribute cache TTL. Short for safety; increase once stable.
const TTL: Duration = Duration::from_secs(1);

/// Inode generation number (fixed — we don't reuse inode IDs).
const GENERATION: u64 = 0;

/// Virtual xattr: per-file count of shared (refcount > 1) blocks.
const VIRTUAL_XATTR_SHARED_BLOCKS: &str = "engram.shared_blocks";

/// Virtual xattr: write to root inode to trigger online defrag.
const VIRTUAL_XATTR_DEFRAG_TRIGGER: &str = "engram.defrag_trigger";
/// Virtual xattr: read from root inode to get defrag status.
const VIRTUAL_XATTR_DEFRAG_STATUS: &str = "engram.defrag_status";

/// Virtual xattr: write to root inode to trigger online fsck.
const VIRTUAL_XATTR_FSCK_TRIGGER: &str = "engram.fsck_trigger";
/// Virtual xattr: read from root inode to get online fsck status.
const VIRTUAL_XATTR_FSCK_STATUS: &str = "engram.fsck_status";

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

/// A `Filesystem`-implementing newtype around [`EngramFs`] (t-2149 stage B).
///
/// Rust's orphan rule blocks `impl Filesystem for EngramFs` directly here:
/// neither `Filesystem` (from `fuser`) nor `EngramFs` (from `engram_core`) is
/// local to this crate. `EngramFsHandle` is local, so the impl goes on it
/// instead; `Deref`/`DerefMut` to `EngramFs` mean every `self.field` and
/// `self.method()` below still resolves exactly as it did when this impl and
/// `EngramFs` lived in the same file.
pub struct EngramFsHandle(pub EngramFs);

impl std::ops::Deref for EngramFsHandle {
    type Target = EngramFs;
    fn deref(&self) -> &EngramFs { &self.0 }
}

impl std::ops::DerefMut for EngramFsHandle {
    fn deref_mut(&mut self) -> &mut EngramFs { &mut self.0 }
}

/// Map a [`VolumeError`] to a POSIX errno for FUSE replies.
///
/// Two hops where the old monolith had one (t-2149 stage B): `engram-core`
/// classifies the error into a platform-neutral [`FsError`] (no `libc`
/// needed there), and this frontend maps that to the same errno the old
/// `fuse_fs::vol_err_to_errno` returned directly. Kept as one function with
/// the original name and signature so none of its ~54 call sites below
/// needed to change.
fn vol_err_to_errno(e: &VolumeError) -> libc::c_int {
    match classify_volume_error(e) {
        FsError::NotFound => libc::ENOENT,
        FsError::Exists => libc::EEXIST,
        FsError::NotDir => libc::ENOTDIR,
        FsError::IsDir => libc::EISDIR,
        FsError::Quota => libc::EDQUOT,
        FsError::NoSpace => libc::ENOSPC,
        FsError::InvalidName => libc::EINVAL,
        FsError::NoData => libc::ENODATA,
        FsError::TooBig => libc::E2BIG,
        FsError::NameTooLong => libc::ENAMETOOLONG,
        FsError::NotEmpty => libc::ENOTEMPTY,
        FsError::ReadOnly => libc::EROFS,
        FsError::Io => libc::EIO,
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
        fuser::TimeOrNow::Now => engram_core::inode::now_ns(),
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

impl Filesystem for EngramFsHandle {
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
            if level != engram_core::integrity::IntegrityLevel::Normal {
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
                    inode.changed = engram_core::inode::now_ns();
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
                    inode.changed = engram_core::inode::now_ns();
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
                inode.changed = engram_core::inode::now_ns();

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
                    old_inode.changed = engram_core::inode::now_ns();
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
        inode.changed = engram_core::inode::now_ns();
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
        if let Some(lock) = self.lock_file.take() {
            release_lock_file(lock);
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let before = engram_core::inode::now_ns();
        let result = time_or_now_to_ns(fuser::TimeOrNow::Now);
        let after = engram_core::inode::now_ns();
        assert!(result >= before);
        assert!(result <= after);
    }
}
