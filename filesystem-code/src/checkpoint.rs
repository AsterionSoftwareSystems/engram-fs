/// Checkpoint — circular buffer atomic state persistence with Fletcher-64 integrity.
///
/// The filesystem uses a ring buffer of CHECKPOINT_AREA_BLOCKS slots
/// (blocks [0..64)) to store checkpoint history. Each commit writes the
/// superblock to the next slot in the ring. Recovery scans all slots and
/// picks the one with the highest valid checkpoint_seq.
///
/// This enables rollback to any of the last ~63 valid states, forensic
/// recovery, and future snapshot support.
///
/// On-disk layout per slot (one block each):
///   Bytes [0 .. BLOCK_SIZE-8):  Superblock data (serialized by Superblock::to_block)
///   Bytes [BLOCK_SIZE-8 .. BLOCK_SIZE): Fletcher-64 of bytes [0 .. BLOCK_SIZE-8)
///
/// CONTRACT §7: a crash reverts to the last valid checkpoint.
/// Pre-existing data is never corrupted.

use crate::allocator::Allocator;
use crate::block::{BlockAddress, BlockDevice, BlockError, BLOCK_SIZE, zero_block};
use crate::btree::BTree;
use crate::checksum::fletcher64;
use crate::inode::{Inode, InodeType, collect_overflow_blocks};
use crate::omap::ObjectMap;
use crate::superblock::{Superblock, SuperblockError};
use std::collections::HashSet;

/// Number of blocks reserved for the checkpoint ring buffer.
/// Each slot holds one serialized superblock + Fletcher-64 checksum.
pub const CHECKPOINT_AREA_BLOCKS: BlockAddress = 64;

/// First block available after the checkpoint area.
/// Bitmap, refcount table, and data blocks start here.
pub const FIRST_DATA_BLOCK: BlockAddress = CHECKPOINT_AREA_BLOCKS;

/// Byte offset where Fletcher-64 checksum is stored within each checkpoint block.
const CHECKSUM_OFFSET: usize = BLOCK_SIZE - 8;

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum CheckpointError {
    BlockIo(BlockError),
    Superblock(SuperblockError),
    /// No valid checkpoint found in any ring slot.
    NoValidCheckpoint,
    /// Fletcher-64 mismatch on a slot.
    ChecksumMismatch { slot: u64, expected: u64, found: u64 },
    /// Error during orphan recovery scan.
    Recovery(String),
}

impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CheckpointError::BlockIo(e) => write!(f, "checkpoint: block I/O: {}", e),
            CheckpointError::Superblock(e) => write!(f, "checkpoint: superblock: {}", e),
            CheckpointError::NoValidCheckpoint => {
                write!(f, "checkpoint: no valid checkpoint found in ring buffer")
            }
            CheckpointError::ChecksumMismatch { slot, expected, found } => {
                write!(f, "checkpoint: slot {} fletcher64 mismatch: expected {:016x}, found {:016x}",
                       slot, expected, found)
            }
            CheckpointError::Recovery(msg) => write!(f, "checkpoint: recovery: {}", msg),
        }
    }
}

impl std::error::Error for CheckpointError {}

impl From<BlockError> for CheckpointError {
    fn from(e: BlockError) -> Self { CheckpointError::BlockIo(e) }
}
impl From<SuperblockError> for CheckpointError {
    fn from(e: SuperblockError) -> Self { CheckpointError::Superblock(e) }
}

// ── Ring slot I/O ───────────────────────────────────────────────────

/// Compute which ring slot a given checkpoint_seq maps to.
fn slot_for_seq(seq: u64) -> BlockAddress {
    seq % CHECKPOINT_AREA_BLOCKS
}

/// Serialize superblock + Fletcher-64 and write to a specific ring slot.
fn write_slot(
    dev: &mut BlockDevice,
    slot: BlockAddress,
    sb: &Superblock,
) -> Result<(), CheckpointError> {
    assert!(slot < CHECKPOINT_AREA_BLOCKS, "slot {} out of ring range", slot);
    let mut buf = sb.to_block();
    let checksum = fletcher64(&buf[..CHECKSUM_OFFSET]);
    buf[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 8].copy_from_slice(&checksum.to_le_bytes());
    dev.write_block_plain(slot, &buf)?;
    Ok(())
}

/// Read and validate a checkpoint from a specific ring slot.
///
/// Returns `Ok(Some(superblock))` if valid, `Ok(None)` if Fletcher-64 mismatch
/// or superblock parse fails (slot is corrupt/uninitialized).
fn read_slot(
    dev: &BlockDevice,
    slot: BlockAddress,
) -> Result<Option<Superblock>, CheckpointError> {
    assert!(slot < CHECKPOINT_AREA_BLOCKS, "slot {} out of ring range", slot);
    let mut buf = zero_block();
    if let Err(_) = dev.read_block_plain(slot, &mut buf) {
        return Ok(None);
    }

    // Verify Fletcher-64.
    let stored = u64::from_le_bytes([
        buf[CHECKSUM_OFFSET], buf[CHECKSUM_OFFSET + 1],
        buf[CHECKSUM_OFFSET + 2], buf[CHECKSUM_OFFSET + 3],
        buf[CHECKSUM_OFFSET + 4], buf[CHECKSUM_OFFSET + 5],
        buf[CHECKSUM_OFFSET + 6], buf[CHECKSUM_OFFSET + 7],
    ]);
    let computed = fletcher64(&buf[..CHECKSUM_OFFSET]);
    if stored != computed {
        return Ok(None);
    }

    // An insane-but-checksummed slot is treated like a corrupt one: recovery
    // falls back to an older checkpoint instead of mounting garbage.
    match Superblock::from_block(&buf) {
        Ok(sb) => match sb.validate(dev.block_count()) {
            Ok(()) => {
                // The slot's own Fletcher-64 only proves the SLOT landed. Each
                // commit also records a CRC32C of the roots it points at,
                // precisely so a slot whose metadata never reached the disk can
                // be told apart from one whose did — and recovery was storing
                // them without ever looking. Checking here is what turns
                // "mount, then die on a raw B-tree error" into "fall back to
                // the previous checkpoint".
                if let Err(e) = verify_slot_roots(dev, &sb) {
                    log::warn!("checkpoint slot {} rejected: {}", slot, e);
                    return Ok(None);
                }
                Ok(Some(sb))
            }
            Err(e) => {
                log::warn!("checkpoint slot {} rejected: {}", slot, e);
                Ok(None)
            }
        },
        Err(_) => Ok(None),
    }
}

/// Check a slot's recorded root checksums against the blocks on disk.
///
/// A zero checksum means "not recorded" (older image, or a root that does not
/// exist) and is skipped — this must never reject an image it simply cannot
/// judge.
fn verify_slot_roots(dev: &BlockDevice, sb: &Superblock) -> Result<(), String> {
    let pairs = [
        (sb.omap_root, sb.omap_root_crc32c, "omap root"),
        (sb.refcount_tree_root, sb.refcount_root_crc32c, "refcount tree root"),
    ];
    for (addr, expected, name) in pairs {
        if expected == 0 || addr == 0 || addr == crate::block::BLOCK_ADDR_INVALID {
            continue;
        }
        if addr >= sb.block_count {
            return Err(format!("{} block {} is outside the container", name, addr));
        }
        let mut block = zero_block();
        if dev.read_block_raw(addr, &mut block).is_err() {
            return Err(format!("{} block {} is unreadable", name, addr));
        }
        let actual = crate::checksum::crc32c(&block);
        if actual != expected {
            return Err(format!(
                "{} at block {} does not match the checkpoint \
                 (recorded {:#010x}, found {:#010x}) — the metadata this slot \
                 points at never reached the disk",
                name, addr, expected, actual));
        }
    }
    Ok(())
}

// ── Checkpoint Commit ───────────────────────────────────────────────


/// Refresh the double-checksum (CRC32C) fields for the critical tree roots.
/// Runs inside every commit: offline CLI paths used to skip this, leaving
/// stale CRCs behind whenever they mutated a tree — every later scrub then
/// reported a false root mismatch.
fn refresh_root_crcs(dev: &mut BlockDevice, sb: &mut Superblock) {
    // The CRC covers the RAW on-disk bytes, read via read_block_raw: no cache
    // (a raw read through the cache would poison it with ciphertext on
    // encrypted volumes) and no decryption (state-independent — verifier and
    // writer agree regardless of whether a key is installed). Raw reads
    // bypass dirty cache entries, so this MUST run after the barrier-1 sync.
    fn crc_of(dev: &BlockDevice, addr: BlockAddress) -> u32 {
        if addr == 0 || addr == crate::block::BLOCK_ADDR_INVALID {
            return 0;
        }
        let mut block = zero_block();
        if dev.read_block_raw(addr, &mut block).is_ok() {
            crate::checksum::crc32c(&block)
        } else {
            0
        }
    }
    sb.omap_root_crc32c = crc_of(dev, sb.omap_root);
    sb.refcount_root_crc32c = crc_of(dev, sb.refcount_tree_root);
    // Catalog roots are OIDs in the container omap — resolve to physical.
    let (snap_phys, volcat_phys) = if sb.container_omap_root != 0 {
        let om = crate::omap::ObjectMap::with_root(
            sb.container_omap_root, sb.container_omap_next_oid);
        (crate::fuse_fs::resolve_catalog_root(dev, &om, sb.snapshot_catalog_root),
         crate::fuse_fs::resolve_catalog_root(dev, &om, sb.volume_catalog_root))
    } else {
        (sb.snapshot_catalog_root, sb.volume_catalog_root)
    };
    sb.snapshot_catalog_root_crc32c = crc_of(dev, snap_phys);
    sb.volume_catalog_root_crc32c = crc_of(dev, volcat_phys);
    // The container keybag gets the same treatment: fsck's CKB audit compares
    // this against the primary block's bytes on every run (FINDING 5).
    if sb.ckb_block != 0 {
        sb.ckb_crc32c = crc_of(dev, sb.ckb_block);
    }
}

/// Commit a checkpoint to the next ring slot.
///
/// Increments `checkpoint_seq`, serializes the superblock with Fletcher-64,
/// and writes to slot `checkpoint_seq % CHECKPOINT_AREA_BLOCKS`.
///
/// Two-fsync write barrier: all metadata the slot points at must be durable
/// BEFORE the slot itself. With a single fsync covering both, a crash mid-sync
/// can persist the slot (whose Fletcher-64 validates) while the bitmap or tree
/// nodes it references never reached the disk — recovery then mounts a valid-
/// looking superblock over stale metadata.
///
/// Cost of one commit, counted honestly:
///   barrier 1 — one fdatasync   (metadata the new slot will point at)
///   barrier 2 — one fdatasync   (the slot itself)
///   drain     — one fdatasync, ONLY when the drain released blocks
/// It used to be four, because the drain ran a full follow-up commit: flush,
/// fdatasync, a second ring slot, fdatasync. That slot carried a superblock
/// byte-identical to the one just committed (the drain empties the refcount
/// dirty set, so the follow-up flush rewrites bitmap + CIB and no root moves),
/// and it was not protecting anything: the drain releases only blocks the
/// just-committed checkpoint does not reference, so persisting those bitmap
/// bits cannot invalidate it. Dropping it also stops each commit from burning
/// two of the 64 ring slots, which had halved the rollback history.
///
/// Not reduced: the CIB is rewritten in full by every `Allocator::flush`, even
/// when no chunk count moved. Making that conditional belongs in the SpaceHerd
/// (dirty-chunk tracking), not here.
/// Commit, keeping one previous generation of freed blocks alive.
///
/// For a LONG-RUNNING session (a mount): the retained generation is what makes
/// the previous checkpoint genuinely recoverable, so a torn newest slot costs
/// one commit interval instead of the filesystem.
pub fn checkpoint_commit_retaining(
    dev: &mut BlockDevice,
    sb: &mut Superblock,
    alloc: &mut Allocator,
) -> Result<(), CheckpointError> {
    commit_inner(dev, sb, alloc)
}

/// Commit and release everything: for a process that is about to exit.
///
/// A one-shot CLI command rotates one generation and dies, so anything still
/// deferred would stay allocated and unreachable forever — the next process
/// starts with empty deferred lists and has no way to learn about them.
pub fn checkpoint_commit(
    dev: &mut BlockDevice,
    sb: &mut Superblock,
    alloc: &mut Allocator,
) -> Result<(), CheckpointError> {
    commit_inner(dev, sb, alloc)?;
    if alloc.release_all_deferred() > 0 {
        alloc.flush(dev).map_err(|e| CheckpointError::Recovery(
            format!("flush after final release: {}", e)))?;
        // Same reason as in `commit_inner`: this flush can move both roots.
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        sb.bitmap_crc32c = alloc.bitmap_digest();
        dev.sync()?;
        sb.checkpoint_seq += 1;
        let slot = slot_for_seq(sb.checkpoint_seq);
        write_slot(dev, slot, sb)?;
        dev.sync()?;
        alloc.seal_transaction();
    }
    Ok(())
}

fn commit_inner(
    dev: &mut BlockDevice,
    sb: &mut Superblock,
    alloc: &mut Allocator,
) -> Result<(), CheckpointError> {
    // Release the generation that is now two checkpoints old, BEFORE the
    // bitmap is made durable. Doing it after the slot write forced a second
    // commit to persist the freed bits, and that follow-up burned a ring
    // generation — so "the previous checkpoint" was no longer the one whose
    // blocks are retained, and fsck saw the retention as orphans.
    //
    // Safety: these blocks were freed during transaction N-1, so only
    // checkpoints N-2 and older reference them. Checkpoint N-1 (the rollback
    // target) does not, and neither does the checkpoint about to be written.
    //
    // Only once per durable commit: a retry after a failed attempt must not
    // rotate again, or it would release blocks the newest durable checkpoint
    // still references (`begin_commit_rotation`).
    if alloc.begin_commit_rotation() {
        alloc.flush(dev).map_err(|e| CheckpointError::Recovery(
            format!("flush after releasing retained blocks: {}", e)))?;
        alloc.rotation_flushed();
    }

    // The allocator owns these two trees, and flushing them rewrites their
    // roots copy-on-write — the old root block is freed. A caller that copied
    // the roots into the superblock before the flush therefore committed a
    // pointer to a block that is now free, which the next trim happily zeroed;
    // the damage only surfaced later, as a checksum failure on a block nothing
    // appeared to own. Taking the roots here, after every flush this commit
    // performs, removes the ordering from the ~25 places that commit.
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();

    // Record the bitmap's digest with the state it belongs to: it is the only
    // integrity signal the bitmap has, and a torn bitmap block is otherwise
    // accepted silently at the next mount.
    sb.bitmap_crc32c = alloc.bitmap_digest();

    // Barrier 1: everything written so far (bitmap, refcount/checksum trees,
    // CIB, omap, catalogs) becomes durable.
    dev.sync()?;
    // Root double-checksums must match what just became durable — computed
    // from raw file bytes, so this must follow the sync.
    refresh_root_crcs(dev, sb);
    sb.checkpoint_seq += 1;
    let slot = slot_for_seq(sb.checkpoint_seq);
    write_slot(dev, slot, sb)?;
    // Barrier 2: the slot itself becomes durable. From write_slot on, the new
    // slot MAY be durable even if this sync errors — so on failure the txn
    // set must be sealed (no more in-place writes to its blocks); deferred
    // frees stay pinned because the commit is unconfirmed.
    if let Err(e) = dev.sync() {
        alloc.abort_transaction();
        return Err(e.into());
    }
    // The blocks allocated in this transaction are now referenced by a durable
    // checkpoint: no more in-place writes to them.
    alloc.seal_transaction();
    Ok(())
}

/// Write the initial checkpoint to slot 0 (formatting a new container).
///
/// Writes to `slot_for_seq(sb.checkpoint_seq)`. All other slots
/// remain zeroed (invalid CRC → skipped by recovery).
pub fn checkpoint_format(
    dev: &mut BlockDevice,
    sb: &Superblock,
) -> Result<(), CheckpointError> {
    // Same two-fsync barrier as checkpoint_commit: the freshly formatted
    // metadata must be durable before the slot that points at it.
    dev.sync()?;
    let slot = slot_for_seq(sb.checkpoint_seq);
    write_slot(dev, slot, sb)?;
    dev.sync()?;
    Ok(())
}

// ── Checkpoint Recovery ─────────────────────────────────────────────

/// Recover the filesystem state from the checkpoint ring buffer.
///
/// Scans all CHECKPOINT_AREA_BLOCKS slots, verifies Fletcher-64 and superblock
/// integrity, and returns the one with the highest checkpoint_seq.
///
/// CONTRACT §7: crash reverts to the last valid checkpoint.
pub fn checkpoint_recover(
    dev: &BlockDevice,
) -> Result<Superblock, CheckpointError> {
    let mut best: Option<Superblock> = None;

    for slot in 0..CHECKPOINT_AREA_BLOCKS {
        if let Some(sb) = read_slot(dev, slot)? {
            // A sequence lives in exactly one slot: slot_for_seq(seq). A second
            // slot claiming the same sequence is a stale or forged copy that
            // happens to checksum, and the loop used to hand the tie to the
            // lower slot number — so the impostor could win and recovery would
            // mount its roots. The canonical slot is the tiebreak.
            let canonical = slot == slot_for_seq(sb.checkpoint_seq);
            match &best {
                None => best = Some(sb),
                Some(current) => {
                    let better = sb.checkpoint_seq > current.checkpoint_seq
                        || (sb.checkpoint_seq == current.checkpoint_seq && canonical);
                    if better {
                        best = Some(sb);
                    }
                }
            }
        }
    }

    // The read path needs the format version for one decision: whether a
    // recorded data CRC may still cover plaintext (t-2153, #11).
    if let Some(sb) = &best {
        dev.set_format_sub_version(sb.sub_version);
    }
    best.ok_or(CheckpointError::NoValidCheckpoint)
}

/// List all valid checkpoints in the ring, sorted by sequence number (ascending).
///
/// Useful for admin tools, rollback selection, and forensic analysis.
pub fn checkpoint_list(
    dev: &BlockDevice,
) -> Result<Vec<(BlockAddress, u64)>, CheckpointError> {
    let mut valid: Vec<(BlockAddress, u64)> = Vec::new();

    for slot in 0..CHECKPOINT_AREA_BLOCKS {
        if let Some(sb) = read_slot(dev, slot)? {
            valid.push((slot, sb.checkpoint_seq));
        }
    }

    valid.sort_by_key(|&(_, seq)| seq);
    Ok(valid)
}


/// Superblock of the newest checkpoint strictly older than `seq`, if the ring
/// still holds one.
///
/// The allocator retains a freed block for one extra generation so this
/// checkpoint stays readable (see `Allocator::end_transaction`). Anything that
/// computes reachability — fsck, orphan recovery — has to count its blocks as
/// in use, or it reports the retention as leakage and, worse, frees it.
pub fn previous_checkpoint(
    dev: &BlockDevice,
    seq: u64,
) -> Option<Superblock> {
    let mut best: Option<Superblock> = None;
    for slot in 0..CHECKPOINT_AREA_BLOCKS {
        if let Ok(Some(sb)) = read_slot(dev, slot) {
            if sb.checkpoint_seq >= seq {
                continue;
            }
            if best.as_ref().is_none_or(|b| sb.checkpoint_seq > b.checkpoint_seq) {
                best = Some(sb);
            }
        }
    }
    best
}

/// Rollback to a specific checkpoint sequence number.
///
/// Finds the slot containing the requested seq, validates it,
/// and returns the superblock. The caller is responsible for
/// committing this as the new active state if desired.
pub fn checkpoint_rollback(
    dev: &BlockDevice,
    target_seq: u64,
) -> Result<Superblock, CheckpointError> {
    let slot = slot_for_seq(target_seq);
    match read_slot(dev, slot)? {
        Some(sb) if sb.checkpoint_seq == target_seq => Ok(sb),
        _ => Err(CheckpointError::Recovery(
            format!("checkpoint seq {} not found or overwritten", target_seq)
        )),
    }
}

// ── Orphan Block Recovery ───────────────────────────────────────────

/// Every keybag block the v2 per-volume key hierarchy occupies, collected
/// from the container keybag (CKB) chain the superblock points at.
///
/// Returns the CKB blocks themselves plus every entry's `vkb_block` and
/// `vkb_mirror`. These blocks are referenced only by the CKB and the volume
/// records — no B-tree points at them — so any reachability walk that frees
/// "unreferenced" blocks (orphan recovery, fsck) must pin them explicitly or
/// it will free the keys to data that is still on disk.
///
/// Resilient by construction (FINDING 4): the primary CKB block is read
/// first; if it does not parse, the mirror is tried. The same fallback
/// applies to `next_ckb` hops should the chain ever grow past one block —
/// each hop's mirror is the block allocated right after it. Garbage never
/// panics and never aborts the walk: an unreadable or unparseable hop just
/// ends the chain, and out-of-range entry addresses are skipped. The caller
/// pins the records' own `keybag_block`/`vkb_mirror` too, so pinning never
/// depends on the CKB parsing at all.
///
/// Empty when the image has no CKB (`sb.ckb_block == 0`, every pre-v2 image).
pub fn collect_keybag_blocks(dev: &BlockDevice, sb: &Superblock) -> Vec<BlockAddress> {
    /// Most the chain may ever have. No current code writes more than one
    /// CKB block; the bound exists so a corrupt `next_ckb` cycle cannot
    /// spin the walk forever.
    const MAX_CKB_HOPS: usize = 64;

    let mut out: Vec<BlockAddress> = Vec::new();
    if sb.ckb_block == 0 || sb.ckb_block == crate::block::BLOCK_ADDR_INVALID {
        return out;
    }

    let in_range = |addr: u64| addr != 0
        && addr != crate::block::BLOCK_ADDR_INVALID
        && addr < sb.block_count;

    let read_ckb = |addr: u64| -> Option<crate::crypto::ContainerKeybag> {
        if !in_range(addr) {
            return None;
        }
        let mut block = zero_block();
        if dev.read_block_plain(addr, &mut block).is_err() {
            return None;
        }
        crate::crypto::ContainerKeybag::from_block(&block).ok()
    };

    let mut primary = sb.ckb_block;
    let mut mirror = sb.ckb_mirror;
    for _ in 0..MAX_CKB_HOPS {
        if !in_range(primary) {
            break;
        }
        out.push(primary);
        // The mirror is a keybag block too: unpinned, orphan recovery would
        // free half the redundancy it is supposed to preserve.
        if in_range(mirror) {
            out.push(mirror);
        }
        let ckb = match read_ckb(primary).or_else(|| read_ckb(mirror)) {
            Some(c) => c,
            // The head block not parsing is exactly the case the volume
            // records still cover: the caller pins each volume's keybag
            // blocks straight from the records, so nothing is lost here.
            None => break,
        };
        for entry in ckb.entries() {
            if entry.is_empty() {
                continue;
            }
            if in_range(entry.vkb_block) {
                out.push(entry.vkb_block);
            }
            if in_range(entry.vkb_mirror) {
                out.push(entry.vkb_mirror);
            }
        }
        if ckb.next_ckb == 0 {
            break;
        }
        // A chained CKB block's mirror is its allocation sibling.
        primary = ckb.next_ckb;
        mirror = ckb.next_ckb.saturating_add(1);
    }
    out
}

/// Report from orphan block recovery.
///
/// CONTRACT §6: if a crash leaves allocated-but-unlinked blocks
/// (CoW interrupted mid-sequence), checkpoint recovery identifies
/// and reclaims them. Reclamation happens during recovery, not "eventually".
#[derive(Debug, Default)]
pub struct OrphanRecoveryReport {
    /// Number of orphaned blocks found and reclaimed.
    pub blocks_reclaimed: u64,
    /// Total bytes freed.
    pub bytes_freed: u64,
    /// Structures that could not be walked, by name. When this is non-empty
    /// NOTHING was freed: every block behind an unwalked structure looks
    /// unreferenced, so "orphan" has stopped meaning orphan. The caller
    /// decides whether that is fatal (repair) or a reported leak (a crash
    /// mount, a rollback — both of which used to hard-fail on any encrypted
    /// image, because this scan runs before anyone supplies a passphrase).
    pub unwalked: Vec<String>,
}

/// Scan for and reclaim orphaned blocks after crash recovery.
///
/// An orphaned block is one marked as used in the bitmap (refcount >= 1)
/// but not reachable from any live inode, directory entry, or B-tree node
/// Walk a single volume's omap + inode tree, adding all blocks to the reachable set.
///
/// Used by recover_orphans to handle per-volume B-trees in multi-volume mode.
fn walk_volume_reachable(
    dev: &mut BlockDevice,
    omap_root: BlockAddress,
    next_oid: u64,
    inode_tree_root: BlockAddress,
    reachable: &mut HashSet<BlockAddress>,
    total_blocks: u64,
) -> Result<(), CheckpointError> {
    let vol_has_omap = omap_root != 0 && omap_root != crate::block::BLOCK_ADDR_INVALID;
    let vol_omap: Option<ObjectMap> = if vol_has_omap {
        let omap_tree = BTree::with_root(omap_root);
        let mut omap_nodes: Vec<BlockAddress> = Vec::new();
        // Same rule as the container walks fifteen lines up, and it was not
        // applied here: everything this function reaches is a block something
        // still holds, and the caller force_frees whatever it did not reach. A
        // discarded failure does not report fewer blocks, it reports none.
        //
        // On an encrypted image this is not a corruption case, it is the
        // ordinary one. `recover_orphans` runs at src/fuse_fs.rs:3608, before
        // the volume record is loaded and long before anyone supplies a
        // passphrase, so the volume's own trees are ciphertext to it.
        omap_tree.walk_all(dev, &mut omap_nodes, |_k, _v| Ok(()))
            .map_err(|e| CheckpointError::Recovery(format!(
                "volume omap tree at {} is unreadable, so nothing can be \
                 declared an orphan: {}", omap_root, e)))?;
        for addr in omap_nodes { reachable.insert(addr); }
        let om = ObjectMap::with_root(omap_root, next_oid);
        let mut omap_phys: Vec<BlockAddress> = Vec::new();
        om.for_each(dev, |_oid, phys| { omap_phys.push(phys); true })
            .map_err(|e| CheckpointError::Recovery(format!(
                "volume omap at {} is unreadable, so nothing can be declared \
                 an orphan: {}", omap_root, e)))?;
        for addr in omap_phys { reachable.insert(addr); }
        Some(om)
    } else {
        None
    };

    if inode_tree_root == crate::block::BLOCK_ADDR_INVALID {
        return Ok(());
    }

    // Walk inode tree.
    let inode_tree = BTree::with_root(inode_tree_root);
    let mut node_blocks: Vec<BlockAddress> = Vec::new();
    let mut dir_roots: Vec<BlockAddress> = Vec::new();
    let mut overflow_addrs: Vec<BlockAddress> = Vec::new();

    let walk_result = if let Some(ref om) = vol_omap {
        inode_tree.walk_all_with_omap(dev, om, &mut node_blocks, |_key, value| {
            let (inode, ov) = Inode::from_bytes_ext(value)
                .map_err(|e| crate::btree::BTreeError::Format(format!("inode: {}", e)))?;
            match inode.inode_type {
                InodeType::File | InodeType::Symlink => {
                    for ext in &inode.extents {
                        mark_extent_blocks(reachable, ext, total_blocks);
                    }
                }
                InodeType::Directory => {}
            }
            if let Some(addr) = ov { if addr != 0 { reachable.insert(addr); } }
            Ok(())
        })
    } else {
        inode_tree.walk_all(dev, &mut node_blocks, |_key, value| {
            let (inode, ov) = Inode::from_bytes_ext(value)
                .map_err(|e| crate::btree::BTreeError::Format(format!("inode: {}", e)))?;
            match inode.inode_type {
                InodeType::File | InodeType::Symlink => {
                    for ext in &inode.extents {
                        mark_extent_blocks(reachable, ext, total_blocks);
                    }
                }
                InodeType::Directory => {
                    if let Some(ext) = inode.extents.first() {
                        if ext.start != crate::block::BLOCK_ADDR_INVALID {
                            reachable.insert(ext.start);
                        }
                    }
                }
            }
            if let Some(addr) = ov { if addr != 0 { reachable.insert(addr); } }
            Ok(())
        })
    };
    walk_result.map_err(|e| CheckpointError::Recovery(format!("volume inode walk: {}", e)))?;
    for addr in &node_blocks { reachable.insert(*addr); }

    // Second pass: collect dir roots + overflow.
    let inode_tree2 = BTree::with_root(inode_tree_root);
    let foreach_result = if let Some(ref om) = vol_omap {
        inode_tree2.for_each_with_omap(dev, om, |_key, value| {
            if let Ok((inode, ov)) = Inode::from_bytes_ext(value) {
                if inode.inode_type == InodeType::Directory {
                    if let Some(ext) = inode.extents.first() {
                        if ext.start != crate::block::BLOCK_ADDR_INVALID { dir_roots.push(ext.start); }
                    }
                }
                if let Some(addr) = ov { if addr != 0 { overflow_addrs.push(addr); } }
            }
            true
        })
    } else {
        inode_tree2.for_each(dev, |_key, value| {
            if let Ok((inode, ov)) = Inode::from_bytes_ext(value) {
                if inode.inode_type == InodeType::Directory {
                    if let Some(ext) = inode.extents.first() {
                        if ext.start != crate::block::BLOCK_ADDR_INVALID { dir_roots.push(ext.start); }
                    }
                }
                if let Some(addr) = ov { if addr != 0 { overflow_addrs.push(addr); } }
            }
            true
        })
    };
    foreach_result.map_err(|e| CheckpointError::Recovery(format!("volume inode scan: {}", e)))?;

    for dir_root in dir_roots {
        let dir_tree = BTree::with_root(dir_root);
        let mut dir_nodes: Vec<BlockAddress> = Vec::new();
        let walk_r = if let Some(ref om) = vol_omap {
            dir_tree.walk_all_with_omap(dev, om, &mut dir_nodes, |_k, _v| Ok(()))
        } else {
            dir_tree.walk_all(dev, &mut dir_nodes, |_k, _v| Ok(()))
        };
        walk_r.map_err(|e| CheckpointError::Recovery(format!(
            "directory tree at {} is unreadable, so its blocks cannot be told \
             apart from orphans: {}", dir_root, e)))?;
        for addr in dir_nodes { reachable.insert(addr); }
    }

    for ov_addr in overflow_addrs {
        // A chain that cannot be read hides the file's data behind it, which
        // would then read as orphans (t-2148 #4): fail the walk like a
        // directory tree that cannot be read.
        let (chain_blocks, extents) = collect_overflow_blocks(dev, ov_addr, crate::block::KEY_VOLUME_DEFAULT)
            .map_err(|e| CheckpointError::Recovery(format!(
                "overflow chain at {} is unreadable, so the data behind it cannot be \
                 told apart from orphans: {}", ov_addr, e)))?;
        for addr in chain_blocks { reachable.insert(addr); }
        for ext in extents {
            mark_extent_blocks(reachable, &ext, total_blocks);
        }
    }

    Ok(())
}

/// rooted in the recovered checkpoint.
///
/// Algorithm:
///   1. Collect fixed metadata block addresses (checkpoint ring, bitmap, refcounts)
///   2. Walk the inode B-tree from superblock.volume_root, collecting all node addresses
///   3. For each inode: collect data block addresses from extents + overflow chains
///   4. For directory inodes: walk the dir B-tree, collecting its node addresses

/// Mark every physical block of `ext` as reachable.
///
/// `count` comes off disk unvalidated: a corrupt extent claiming 2^44 blocks
/// would fill memory before recovery could report anything. Holes (start == 0)
/// have no physical blocks at all.
fn mark_extent_blocks(
    reachable: &mut std::collections::HashSet<BlockAddress>,
    ext: &crate::inode::Extent,
    total_blocks: u64,
) {
    if ext.is_hole() {
        return;
    }
    match ext.start.checked_add(ext.count) {
        Some(end) if end <= total_blocks => {
            for b in ext.start..end {
                reachable.insert(b);
            }
        }
        _ => log::warn!(
            "recovery: ignoring extent {}+{} outside container ({} blocks)",
            ext.start, ext.count, total_blocks
        ),
    }
}

///   5. Scan bitmap: any used block NOT in the reachable set is orphaned → free it
pub fn recover_orphans(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    sb: &Superblock,
) -> Result<OrphanRecoveryReport, CheckpointError> {
    let total_blocks = sb.block_count;
    let mut reachable: HashSet<BlockAddress> = HashSet::new();
    let mut unwalked: Vec<String> = Vec::new();

    // 1. Fixed metadata blocks — entire checkpoint ring
    for i in 0..CHECKPOINT_AREA_BLOCKS {
        reachable.insert(i);
    }
    for i in 0..sb.bitmap_block_count {
        reachable.insert(sb.bitmap_start + i);
    }
    for i in 0..sb.refcount_block_count {
        reachable.insert(sb.refcount_start + i);
    }
    // CIB blocks (chunk information)
    for i in 0..sb.cib_block_count {
        reachable.insert(sb.cib_start + i);
    }
    // CAB blocks (two-level CIB index, >2TB images)
    for i in 0..sb.cab_block_count {
        reachable.insert(sb.cab_start + i);
    }

    // Refcount and checksum B-tree nodes. Omitting these made every rollback
    // force_free the trees' own nodes as "orphans" — and the subsequent
    // alloc.flush() rebuilt the trees over their just-freed nodes.
    for (root, name) in [(sb.refcount_tree_root, "refcount tree"),
                         (sb.checksum_tree_root, "checksum tree")] {
        if root != 0 && root != crate::block::BLOCK_ADDR_INVALID {
            let tree = BTree::with_root(root).plain();
            let mut nodes: Vec<BlockAddress> = Vec::new();
            match tree.walk_all(dev, &mut nodes, |_k, _v| Ok(())) {
                Ok(()) => for addr in nodes { reachable.insert(addr); },
                Err(e) => unwalked.push(format!("{} at {}: {}", name, root, e)),
            }
        }
    }

    // Walk omap B-tree if present, and load for virtual tree resolution
    let has_omap = sb.omap_root != 0 && sb.omap_root != crate::block::BLOCK_ADDR_INVALID;
    let omap: Option<ObjectMap> = if has_omap {
        let omap_tree = BTree::with_root(sb.omap_root);
        let mut omap_nodes: Vec<BlockAddress> = Vec::new();
        if let Ok(()) = omap_tree.walk_all(dev, &mut omap_nodes, |_k, _v| Ok(())) {
            for addr in omap_nodes {
                reachable.insert(addr);
            }
        }
        let om = ObjectMap::with_root(sb.omap_root, sb.next_oid);
        // Mark all physical blocks that omap entries point to as reachable
        let mut omap_phys: Vec<BlockAddress> = Vec::new();
        let _ = om.for_each(dev, |_oid, phys| {
            omap_phys.push(phys);
            true
        });
        for addr in omap_phys {
            reachable.insert(addr);
        }
        Some(om)
    } else {
        None
    };

    // Walk volume catalog if present (multi-volume mode).
    if sb.volume_catalog_root != 0
        && sb.volume_catalog_root != crate::block::BLOCK_ADDR_INVALID
    {
        use crate::volume::VolumeCatalog;
        let container_omap = if sb.container_omap_root != 0 {
            ObjectMap::with_root(sb.container_omap_root, sb.container_omap_next_oid).plain()
        } else if let Some(ref om) = omap {
            ObjectMap::with_root(om.root(), om.next_oid())
        } else {
            ObjectMap::new(crate::omap::OID_FIRST)
        };
        let cat = VolumeCatalog::with_root(sb.volume_catalog_root);
        // Walk catalog B-tree nodes.
        match cat.walk_nodes(dev, &container_omap) {
            Ok(nodes) => for addr in nodes { reachable.insert(addr); },
            Err(e) => unwalked.push(format!("volume catalog nodes: {}", e)),
        }
        // Walk each volume's omap + inode tree.
        match cat.list(dev, &container_omap) {
            Err(e) => unwalked.push(format!("volume catalog: {}", e)),
            Ok(volumes) => for vol_rec in &volumes {
                // The keybag holds the wrapped VEK and is referenced only by
                // the volume record — no tree points at it. Omitting it here
                // made rollback force_free the key: the volume becomes
                // permanently undecryptable, with every byte still on disk.
                // v2 records add the mirror block; both are pinned straight
                // from the record, so this never depends on the CKB parsing.
                for kb in [vol_rec.keybag_block, vol_rec.vkb_mirror] {
                    if kb != 0 && kb != crate::block::BLOCK_ADDR_INVALID {
                        reachable.insert(kb);
                    }
                }
                if let Err(e) = walk_volume_reachable(dev, vol_rec.omap_root,
                    vol_rec.next_oid, vol_rec.inode_tree_root, &mut reachable, total_blocks)
                {
                    unwalked.push(format!("volume '{}': {}", vol_rec.name, e));
                }
            },
        }
    }

    // The CKB chain and every keybag block it locates. Run once per recovery,
    // independent of the catalog walk above: it pins the same blocks by a
    // second route, so either structure alone keeps the keys alive.
    for kb in collect_keybag_blocks(dev, sb) {
        reachable.insert(kb);
    }

    // 2-4. Walk the inode B-tree (volume root)
    if sb.volume_root != crate::block::BLOCK_ADDR_INVALID {
        let inode_tree = BTree::with_root(sb.volume_root);
        let mut node_blocks: Vec<BlockAddress> = Vec::new();

        let walk_result = if let Some(ref om) = omap {
            inode_tree.walk_all_with_omap(dev, om, &mut node_blocks, |_key, value| {
                let (inode, overflow_addr) = Inode::from_bytes_ext(value)
                    .map_err(|e| crate::btree::BTreeError::Format(
                        format!("inode parse during recovery: {}", e)
                    ))?;
                match inode.inode_type {
                    InodeType::File | InodeType::Symlink => {
                        for ext in &inode.extents {
                            mark_extent_blocks(&mut reachable, ext, total_blocks);
                        }
                    }
                    InodeType::Directory => {
                        // With omap, ext.start is an OID (virtual), NOT a physical
                        // address. Do NOT insert into reachable — the second pass
                        // walks dir trees via omap and collects physical addresses.
                    }
                }
                if let Some(ov_addr) = overflow_addr {
                    if ov_addr != 0 { reachable.insert(ov_addr); }
                }
                Ok(())
            })
        } else {
            inode_tree.walk_all(dev, &mut node_blocks, |_key, value| {
                let (inode, overflow_addr) = Inode::from_bytes_ext(value)
                    .map_err(|e| crate::btree::BTreeError::Format(
                        format!("inode parse during recovery: {}", e)
                    ))?;
                match inode.inode_type {
                    InodeType::File | InodeType::Symlink => {
                        for ext in &inode.extents {
                            mark_extent_blocks(&mut reachable, ext, total_blocks);
                        }
                    }
                    InodeType::Directory => {
                        if let Some(ext) = inode.extents.first() {
                            if ext.start != crate::block::BLOCK_ADDR_INVALID {
                                reachable.insert(ext.start);
                            }
                        }
                    }
                }
                if let Some(ov_addr) = overflow_addr {
                    if ov_addr != 0 { reachable.insert(ov_addr); }
                }
                Ok(())
            })
        };

        if let Err(e) = walk_result {
            unwalked.push(format!("inode tree at {}: {}", sb.volume_root, e));
        }

        for addr in &node_blocks {
            reachable.insert(*addr);
        }

        // Second pass: directory B-trees and overflow chains
        let inode_tree2 = BTree::with_root(sb.volume_root);
        let mut dir_roots: Vec<BlockAddress> = Vec::new();
        let mut overflow_addrs: Vec<BlockAddress> = Vec::new();

        let foreach_result = if let Some(ref om) = omap {
            inode_tree2.for_each_with_omap(dev, om, |_key, value| {
                if let Ok((inode, ov_addr)) = Inode::from_bytes_ext(value) {
                    if inode.inode_type == InodeType::Directory {
                        if let Some(ext) = inode.extents.first() {
                            if ext.start != crate::block::BLOCK_ADDR_INVALID {
                                dir_roots.push(ext.start);
                            }
                        }
                    }
                    if let Some(addr) = ov_addr {
                        if addr != 0 { overflow_addrs.push(addr); }
                    }
                }
                true
            })
        } else {
            inode_tree2.for_each(dev, |_key, value| {
                if let Ok((inode, ov_addr)) = Inode::from_bytes_ext(value) {
                    if inode.inode_type == InodeType::Directory {
                        if let Some(ext) = inode.extents.first() {
                            if ext.start != crate::block::BLOCK_ADDR_INVALID {
                                dir_roots.push(ext.start);
                            }
                        }
                    }
                    if let Some(addr) = ov_addr {
                        if addr != 0 { overflow_addrs.push(addr); }
                    }
                }
                true
            })
        };
        if let Err(e) = foreach_result {
            unwalked.push(format!("inode scan at {}: {}", sb.volume_root, e));
        }

        for dir_root in dir_roots {
            let dir_tree = BTree::with_root(dir_root);
            let mut dir_node_blocks: Vec<BlockAddress> = Vec::new();
            let walk_r = if let Some(ref om) = omap {
                dir_tree.walk_all_with_omap(dev, om, &mut dir_node_blocks, |_k, _v| Ok(()))
            } else {
                dir_tree.walk_all(dev, &mut dir_node_blocks, |_k, _v| Ok(()))
            };
            if let Err(e) = walk_r {
                unwalked.push(format!("directory tree at {}: {}", dir_root, e));
            }
            for addr in dir_node_blocks {
                reachable.insert(addr);
            }
        }

        for ov_addr in overflow_addrs {
            match collect_overflow_blocks(dev, ov_addr, crate::block::KEY_VOLUME_DEFAULT) {
                Ok((chain_blocks, extents)) => {
                    for addr in chain_blocks {
                        reachable.insert(addr);
                    }
                    for ext in extents {
                        mark_extent_blocks(&mut reachable, &ext, total_blocks);
                    }
                }
                Err(e) => {
                    unwalked.push(format!("overflow chain at {}: {}", ov_addr, e));
                }
            }
        }
    }

    // 4b-pre. Walk container omap tree nodes as reachable.
    let container_omap = if sb.container_omap_root != 0
        && sb.container_omap_root != crate::block::BLOCK_ADDR_INVALID
    {
        // Everything below decides what is safe to FREE. A walk that fails
        // and is discarded does not report less — it reports that the blocks
        // it never reached are unreferenced, and the caller force_frees them.
        // Refusing is the only safe answer to a structure we cannot read.
        let co_tree = BTree::with_root(sb.container_omap_root).plain();
        let mut co_nodes: Vec<BlockAddress> = Vec::new();
        if let Err(e) = co_tree.walk_all(dev, &mut co_nodes, |_k, _v| Ok(())) {
            unwalked.push(format!("container omap tree at {}: {}", sb.container_omap_root, e));
        }
        for addr in &co_nodes {
            reachable.insert(*addr);
        }
        let co = ObjectMap::with_root(sb.container_omap_root, sb.container_omap_next_oid).plain();
        let mut co_phys: Vec<BlockAddress> = Vec::new();
        if let Err(e) = co.for_each(dev, |_oid, phys| { co_phys.push(phys); true }) {
            unwalked.push(format!("container omap at {}: {}", sb.container_omap_root, e));
        }
        for addr in co_phys { reachable.insert(addr); }
        co
    } else {
        ObjectMap::new(crate::omap::OID_FIRST)
    };

    // 4b. Walk snapshot catalog — mark all snapshot-referenced blocks as reachable
    if sb.snapshot_catalog_root != 0
        && sb.snapshot_catalog_root != crate::block::BLOCK_ADDR_INVALID
    {
        use crate::snapshot::SnapshotRecord;

        let cat_tree = crate::snapshot::SnapshotCatalog::with_root(sb.snapshot_catalog_root)
            .into_tree();
        let mut cat_nodes: Vec<BlockAddress> = Vec::new();
        let mut snap_records: Vec<SnapshotRecord> = Vec::new();

        // The snapshot catalog is the whole record of which blocks the
        // snapshots hold. Swallowing this walk made an unreadable catalog
        // contribute zero reachable blocks, so every block a live snapshot
        // owned looked like an orphan and was freed.
        if let Err(e) = cat_tree.walk_all_with_omap(dev, &container_omap, &mut cat_nodes, |_k, v| {
            if let Ok(rec) = SnapshotRecord::from_bytes(v) {
                snap_records.push(rec);
            }
            Ok(())
        }) {
            unwalked.push(format!("snapshot catalog at {}: {}", sb.snapshot_catalog_root, e));
        }
        for addr in cat_nodes {
            reachable.insert(addr);
        }

        // For each snapshot, walk its frozen omap + inode tree
        for rec in &snap_records {
            if rec.omap_root == 0 || rec.omap_root == crate::block::BLOCK_ADDR_INVALID {
                continue;
            }
            // Walk snapshot's omap B-tree nodes
            let snap_omap_tree = BTree::with_root(rec.omap_root);
            let mut snap_omap_nodes: Vec<BlockAddress> = Vec::new();
            if let Err(e) = snap_omap_tree.walk_all(dev, &mut snap_omap_nodes, |_k, _v| Ok(())) {
                unwalked.push(format!("snapshot '{}' omap at {}: {}", rec.name, rec.omap_root, e));
            }
            for addr in snap_omap_nodes {
                reachable.insert(addr);
            }

            // Walk snapshot's omap entries (physical inode tree nodes)
            let snap_omap = ObjectMap::with_root(rec.omap_root, rec.next_oid);
            let mut snap_phys: Vec<BlockAddress> = Vec::new();
            if let Err(e) = snap_omap.for_each(dev, |_oid, phys| {
                snap_phys.push(phys);
                true
            }) {
                unwalked.push(format!("snapshot '{}' omap at {}: {}", rec.name, rec.omap_root, e));
            }
            for addr in snap_phys {
                reachable.insert(addr);
            }

            // Walk snapshot's inode tree for data blocks
            if rec.volume_root != crate::block::BLOCK_ADDR_INVALID {
                let snap_inode_tree = BTree::with_root(rec.volume_root);
                let mut snap_dir_roots: Vec<BlockAddress> = Vec::new();
                let mut snap_overflow: Vec<BlockAddress> = Vec::new();

                let mut snap_bad_inodes = 0u64;
                let snap_walk = snap_inode_tree.for_each_with_omap(dev, &snap_omap, |_key, value| {
                    if let Ok((inode, ov_addr)) = Inode::from_bytes_ext(value) {
                        match inode.inode_type {
                            InodeType::File | InodeType::Symlink => {
                                for ext in &inode.extents {
                                    mark_extent_blocks(&mut reachable, ext, total_blocks);
                                }
                            }
                            InodeType::Directory => {
                                if let Some(ext) = inode.extents.first() {
                                    if ext.start != crate::block::BLOCK_ADDR_INVALID {
                                        snap_dir_roots.push(ext.start);
                                    }
                                }
                            }
                        }
                        if let Some(addr) = ov_addr {
                            if addr != 0 { snap_overflow.push(addr); }
                        }
                    } else {
                        snap_bad_inodes += 1;
                    }
                    true
                });
                // Each of these leaves blocks the snapshot holds uncounted, so
                // each one stops the sweep (t-2148 #4).
                if let Err(e) = snap_walk {
                    unwalked.push(format!("snapshot '{}' inode tree: {}", rec.name, e));
                }
                if snap_bad_inodes > 0 {
                    unwalked.push(format!("snapshot '{}': {} unparseable inode record(s)",
                        rec.name, snap_bad_inodes));
                }

                for dir_root in snap_dir_roots {
                    let dir_tree = BTree::with_root(dir_root);
                    let mut dir_nodes: Vec<BlockAddress> = Vec::new();
                    if let Err(e) = dir_tree.walk_all_with_omap(dev, &snap_omap, &mut dir_nodes, |_k, _v| Ok(())) {
                        unwalked.push(format!("snapshot '{}' directory tree at {}: {}", rec.name, dir_root, e));
                    }
                    for addr in dir_nodes {
                        reachable.insert(addr);
                    }
                }

                for ov_addr in snap_overflow {
                    match collect_overflow_blocks(dev, ov_addr, crate::block::KEY_VOLUME_DEFAULT) {
                        Ok((chain_blocks, extents)) => {
                            for addr in chain_blocks { reachable.insert(addr); }
                            for ext in extents {
                                mark_extent_blocks(&mut reachable, &ext, total_blocks);
                            }
                        }
                        Err(e) => unwalked.push(format!(
                            "snapshot '{}' overflow chain at {}: {}", rec.name, ov_addr, e)),
                    }
                }
            }
        }
    }

    // 5. Scan bitmap for orphaned blocks
    let mut report = OrphanRecoveryReport::default();
    report.unwalked = unwalked;

    // Freeing is only sound when the reachable set is complete. With any
    // structure unwalked, every block behind it looks unreferenced — so the
    // scan still runs (the caller wants the names), but nothing is freed.
    if !report.unwalked.is_empty() {
        return Ok(report);
    }

    for addr in 0..total_blocks {
        let used = alloc.is_used(addr)
            .map_err(|e| CheckpointError::Recovery(format!("bitmap check at {}: {}", addr, e)))?;
        if used && !reachable.contains(&addr) {
            alloc.force_free(addr)
                .map_err(|e| CheckpointError::Recovery(
                    format!("force_free orphan at {}: {}", addr, e)
                ))?;
            report.blocks_reclaimed += 1;
            report.bytes_freed += BLOCK_SIZE as u64;
        }
    }

    Ok(report)
}

#[cfg(test)]
#[path = "checkpoint_test.rs"]
mod tests;
