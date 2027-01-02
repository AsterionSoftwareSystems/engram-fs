//! Mount entry points (t-2149 stage B): moved out of the old `fuse_fs.rs`
//! monolith unchanged. These build an `engram_core::session::EngramFs` and
//! hand it to `fuser::mount2` — the only place in this crate (besides
//! `fuse_adapter.rs`) that talks to `fuser` directly.

use log::{info, warn};

use engram_core::allocator::Allocator;
use engram_core::block::BlockDevice;
use engram_core::checkpoint;
use engram_core::session::{
    acquire_lock_file_detecting_crash, EngramFs, COMMIT_INTERVAL_SECS, DEFAULT_MAX_AUTO_SNAPSHOTS,
};
use engram_core::image::{
    compute_other_reserves, load_container_omap, load_volume, require_trusted_bitmap,
    unlock_volume,
};
use engram_core::snapshot::{snapshot_open, SnapshotCatalog};
use engram_core::volume::Volume;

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

    fuser::mount2(crate::fuse_adapter::EngramFsHandle(fs), mountpoint, &options)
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
    let (lock, crashed) = acquire_lock_file_detecting_crash(image_path)?;

    // The lock moves into the filesystem, which releases it in destroy().
    // If mount setup fails first, it is dropped with the error, and dropping
    // releases it.
    mount_readwrite_inner(image_path, mountpoint, volume_name,
                          passphrase, auto_snapshot, max_auto_snapshots,
                          lock, crashed)
}

/// Refuse to write against a bitmap that does not match the checkpoint.
///
fn mount_readwrite_inner(
    image_path: &str,
    mountpoint: &str,
    volume_name: &str,
    passphrase: Option<&[u8]>,
    auto_snapshot: bool,
    max_auto_snapshots: usize,
    lock: engram_core::imagelock::ImageLock,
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
    fs.set_lock_file(lock);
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

    fuser::mount2(crate::fuse_adapter::EngramFsHandle(fs), mountpoint, &options)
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

    fuser::mount2(crate::fuse_adapter::EngramFsHandle(fs), mountpoint, &options)
        .map_err(|e| format!("FUSE mount failed: {}", e))
}
