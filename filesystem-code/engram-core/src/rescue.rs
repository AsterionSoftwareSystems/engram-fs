//! Salvage files from an image whose checkpoint ring is gone.
//!
//! Every mount, fsck and repair path in this crate starts by reading a valid
//! superblock out of the 64-slot ring. Destroy all 64 — 256 KiB at the front of
//! the image, which is what a stray `dd` or a wiper does — and every one of
//! them refuses, while all of the user's data is still sitting on disk
//! untouched. This module is the way out: it reconstructs enough of the
//! filesystem to copy files back out, and it never writes to the image.
//!
//! ## Why this is a reconstruction and not a scan
//!
//! The tempting design is to sweep every block, keep whatever parses as a
//! B-tree node, and stitch the results together. On a CoW filesystem that
//! produces wrong data. A freshly populated 60000-block image holds 37 valid
//! B-tree nodes of which only 7 are current: 81% of what a blind sweep finds is
//! a superseded generation, and the oldest generation of a file's inode says
//! `size = 0`. Stitching those together emits an empty or truncated file
//! **under the correct name**, which is worse than recovering nothing — the
//! operator has no way to tell.
//!
//! What separates the 7 from the 37 is the allocation bitmap, and the bitmap is
//! reachable without a superblock: `bitmap_start` is always `FIRST_DATA_BLOCK`
//! and its length follows from the image's size on disk. So every step here
//! treats "the bitmap says this block is allocated" as the liveness oracle, and
//! descends the real trees — container catalog, per-volume omap, inode tree,
//! directory trees — instead of guessing at how harvested fragments fit
//! together. A stale generation is not merely deprioritised; it is never read.
//!
//! ## What that costs
//!
//! The oracle is the bitmap, so when the bitmap is gone too there is nothing to
//! separate current from superseded, and this module reports what it can see
//! and extracts nothing. That is deliberate. It also means the image must have
//! been unmounted cleanly: after a crash the on-disk bitmap predates the last
//! allocations, so the newest blocks can read as free. Recovery of a crashed
//! image is the mount path's job (it reclaims orphans), not this one's.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::block::{BlockAddress, BlockDevice, BLOCK_SIZE, zero_block, BLOCK_ADDR_INVALID};
use crate::bitmap::bitmap_blocks_needed;
use crate::btree::{BTreeNode, BTREE_MAGIC};
use crate::checkpoint::FIRST_DATA_BLOCK;
use crate::directory::DirEntry;
use crate::inode::{
    collect_overflow_blocks, verify_inode_crc, Inode, InodeId, InodeType, ROOT_INODE,
    INODE_FLAG_COMPRESSED, INODE_FLAG_ENCRYPTED,
};
use crate::volume::VolumeRecord;

/// Ceiling on tree descent. The real trees enforce their own limit internally;
/// a hand-rolled descent over a damaged image has none, and a corrupt child
/// pointer that loops back to an ancestor would recurse until the stack dies.
/// A SIGSEGV is the worst possible outcome for a recovery run.
const MAX_DEPTH: u32 = 64;

/// Recovered content goes under this subdirectory, and the manifest sits beside
/// it rather than inside it. A file legitimately named MANIFEST.tsv used to be
/// silently overwritten by the manifest and then reported OK — the right name
/// with the wrong bytes, which is the one thing this tool must never produce.
const RECOVERED_DIR: &str = "recovered";

// ── Options and report ──────────────────────────────────────────────

pub struct RescueOptions {
    /// Write into an output directory that already has files in it.
    pub into_existing: bool,
    /// Report what would be recovered without writing any file.
    pub report_only: bool,
}

impl Default for RescueOptions {
    fn default() -> Self {
        RescueOptions { into_existing: false, report_only: false }
    }
}

/// One thing that was not recovered, and why. Kept as data rather than a log
/// line because "what did it refuse to give me" is the question an operator
/// actually has after a rescue run.
#[derive(Debug)]
pub struct Skipped {
    pub what: String,
    pub why: String,
}

#[derive(Debug, Default)]
pub struct RescueReport {
    pub image_blocks: u64,
    /// Blocks the bitmap marks allocated. Zero means the oracle is gone.
    pub live_blocks: u64,
    /// Live blocks that parse as a B-tree node.
    pub live_nodes: u64,
    /// Live blocks that carry the B-tree magic but fail their own checksum.
    /// Each one is metadata the filesystem placed and cannot be read back, so
    /// whatever it described is missing from this recovery.
    pub damaged_nodes: u64,
    /// Snapshot records seen. Their frozen copies are still on the disk; this
    /// version does not walk them.
    pub snapshots: u64,
    /// Volumes found in the catalog, by name.
    pub volumes: Vec<String>,
    pub dirs_created: u64,
    pub files_written: u64,
    pub bytes_written: u64,
    /// Files written under `lost+found/` because no path led to them.
    pub orphans: u64,
    pub skipped: Vec<Skipped>,
    /// Set when the run declined to extract at all, with the reason.
    pub refused: Option<String>,
    /// Data blocks for which the image itself recorded a CRC32C. Zero unless
    /// the image was formatted with `--checksum-all`, since the default
    /// sampling factor covers roughly one block in 64.
    pub recorded_checksums: u64,
    /// Per-file provenance, one line each, for the manifest.
    pub manifest: Vec<String>,
}

impl std::fmt::Display for RescueReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "=== Rescue Report ===")?;
        writeln!(f, "Image blocks:        {}", self.image_blocks)?;
        writeln!(f, "Allocated blocks:    {}", self.live_blocks)?;
        writeln!(f, "Live B-tree nodes:   {}", self.live_nodes)?;
        writeln!(f, "Volumes:             {}",
            if self.volumes.is_empty() { "(none found)".to_string() }
            else { self.volumes.join(", ") })?;
        if let Some(ref why) = self.refused {
            writeln!(f, "\nNOTHING EXTRACTED: {}", why)?;
            return Ok(());
        }
        writeln!(f, "Directories:         {}", self.dirs_created)?;
        writeln!(f, "Files recovered:     {}", self.files_written)?;
        writeln!(f, "Bytes recovered:     {}", self.bytes_written)?;
        writeln!(f, "Recorded checksums:  {}{}", self.recorded_checksums,
            if self.recorded_checksums == 0 {
                "  (none — content could not be verified, only parsed)"
            } else { "" })?;
        if self.orphans > 0 {
            writeln!(f, "In lost+found:       {}", self.orphans)?;
        }
        if self.damaged_nodes > 0 {
            writeln!(f, "Damaged metadata:    {} block(s) carry the B-tree marker but \
                         fail their own checksum; whatever they described is missing",
                     self.damaged_nodes)?;
        }
        if self.snapshots > 0 {
            writeln!(f, "Snapshots on disk:   {} (frozen copies NOT extracted by this tool)",
                     self.snapshots)?;
        }
        if !self.skipped.is_empty() {
            // These are not all absences: a PARTIAL or CORRUPT file IS in the
            // output directory. Saying "not recovered" over that list sent
            // operators looking for files that were sitting right there.
            writeln!(f, "\nRecovered with reservations, or not at all ({}):", self.skipped.len())?;
            for s in self.skipped.iter().take(20) {
                writeln!(f, "  {} — {}", s.what, s.why)?;
            }
            if self.skipped.len() > 20 {
                writeln!(f, "  … and {} more (see MANIFEST.tsv)", self.skipped.len() - 20)?;
            }
        }
        Ok(())
    }
}

// ── The allocation bitmap, read without a superblock ────────────────

/// The image's allocation bitmap, located from the image's size alone.
///
/// `bitmap_start` is `FIRST_DATA_BLOCK` in every mkfs variant and its length is
/// a function of the block count, so this survives the loss of every superblock
/// in the ring. It is the only evidence in the image of which generation of a
/// CoW structure is the current one.
struct LiveMap {
    blocks: Vec<[u8; BLOCK_SIZE]>,
    total_blocks: u64,
    live: u64,
}

impl LiveMap {
    fn read(dev: &BlockDevice) -> Result<Self, String> {
        let total_blocks = dev.block_count();
        let n = bitmap_blocks_needed(total_blocks);
        let mut blocks = Vec::with_capacity(n as usize);
        for i in 0..n {
            let addr = FIRST_DATA_BLOCK + i;
            if addr >= total_blocks {
                return Err(format!(
                    "image is too small to hold its own bitmap ({} blocks)", total_blocks));
            }
            let mut buf = zero_block();
            dev.read_block_raw(addr, &mut buf)
                .map_err(|e| format!("read bitmap block {}: {}", addr, e))?;
            blocks.push(buf);
        }
        let mut map = LiveMap { blocks, total_blocks, live: 0 };
        map.live = (0..total_blocks).filter(|&a| map.is_live(a)).count() as u64;
        Ok(map)
    }

    fn is_live(&self, addr: BlockAddress) -> bool {
        if addr >= self.total_blocks {
            return false;
        }
        let bits_per = (BLOCK_SIZE as u64) * 8;
        let bi = (addr / bits_per) as usize;
        let within = (addr % bits_per) as usize;
        match self.blocks.get(bi) {
            Some(b) => (b[within / 8] >> (within % 8)) & 1 == 1,
            None => false,
        }
    }
}

// ── Reading nodes, always through the liveness filter ───────────────

/// Read one block and parse it as a B-tree node, refusing any block the bitmap
/// does not claim. Returns None for anything that is not a live, intact node —
/// there is no error path worth propagating here, because "this address does
/// not hold a usable node" is the normal case on a damaged image.
fn live_node(dev: &BlockDevice, live: &LiveMap, addr: BlockAddress) -> Option<BTreeNode> {
    if addr == BLOCK_ADDR_INVALID || !live.is_live(addr) {
        return None;
    }
    let mut buf = zero_block();
    dev.read_block_raw(addr, &mut buf).ok()?;
    BTreeNode::from_block(&buf, addr).ok()
}

/// Walk a B-tree whose internal child pointers are physical block addresses,
/// handing every leaf entry to `visit`. Damaged or superseded subtrees are
/// skipped rather than aborting the walk — half a directory is worth more than
/// an error.
fn walk_physical(
    dev: &BlockDevice,
    live: &LiveMap,
    root: BlockAddress,
    visit: &mut dyn FnMut(&[u8], &[u8]),
) {
    let mut seen = HashSet::new();
    walk_physical_inner(dev, live, root, 0, &mut seen, visit);
}

fn walk_physical_inner(
    dev: &BlockDevice,
    live: &LiveMap,
    addr: BlockAddress,
    depth: u32,
    seen: &mut HashSet<BlockAddress>,
    visit: &mut dyn FnMut(&[u8], &[u8]),
) {
    if depth > MAX_DEPTH || !seen.insert(addr) {
        return;
    }
    let Some(node) = live_node(dev, live, addr) else { return };
    if node.is_leaf {
        for (k, v) in node.keys.iter().zip(node.values.iter()) {
            visit(k, v);
        }
    } else {
        for child in &node.children {
            walk_physical_inner(dev, live, *child, depth + 1, seen, visit);
        }
    }
}

/// Walk a B-tree whose root and internal child pointers are OIDs, resolved
/// through `omap`. The inode tree, every directory tree and every xattr tree
/// are addressed this way.
fn walk_virtual(
    dev: &BlockDevice,
    live: &LiveMap,
    omap: &HashMap<u64, BlockAddress>,
    root_oid: u64,
    visit: &mut dyn FnMut(&[u8], &[u8]),
) {
    let mut seen = HashSet::new();
    walk_virtual_inner(dev, live, omap, root_oid, 0, &mut seen, visit);
}

fn walk_virtual_inner(
    dev: &BlockDevice,
    live: &LiveMap,
    omap: &HashMap<u64, BlockAddress>,
    oid: u64,
    depth: u32,
    seen: &mut HashSet<u64>,
    visit: &mut dyn FnMut(&[u8], &[u8]),
) {
    if depth > MAX_DEPTH || !seen.insert(oid) {
        return;
    }
    let Some(&phys) = omap.get(&oid) else { return };
    let Some(node) = live_node(dev, live, phys) else { return };
    if node.is_leaf {
        for (k, v) in node.keys.iter().zip(node.values.iter()) {
            visit(k, v);
        }
    } else {
        for child_oid in &node.children {
            walk_virtual_inner(dev, live, omap, *child_oid, depth + 1, seen, visit);
        }
    }
}

// ── Leaf classification ─────────────────────────────────────────────

/// An inode-tree leaf entry: 8-byte key that equals the id inside the value.
/// That self-reference is what separates an inode leaf from a volume-catalog
/// leaf, which also has an 8-byte key.
fn as_inode_entry(key: &[u8], value: &[u8]) -> Option<(InodeId, Vec<u8>)> {
    // A volume-catalog entry is keyed the same way AND begins with the same
    // eight bytes, because a VolumeRecord starts with its volume id. What
    // separates them is the v4 checksum marker at offset 10: in a record that
    // byte is the first byte of the volume's name, and 0xCC cannot begin a
    // UTF-8 string. Without this test a volume whose name is one to three
    // characters long was read as an inode and dropped, taking the entire
    // image's entry point with it.
    if key.len() != 8 || value.len() < 84 || value[10] != crate::inode::INODE_CHECKSUM_MARKER {
        return None;
    }
    let id = u64::from_le_bytes(key.try_into().ok()?);
    let embedded = u64::from_le_bytes(value[0..8].try_into().ok()?);
    if id != embedded {
        return None;
    }
    InodeType::from_u8(value[8])?;
    Some((id, value.to_vec()))
}

/// A directory-tree leaf entry. The value is exactly 9 bytes; anything longer
/// is an xattr, whose leaves have the identical shape of raw-bytes key and
/// raw-bytes value and would otherwise be read as directory entries.
fn as_dir_entry(key: &[u8], value: &[u8]) -> Option<DirEntry> {
    if value.len() != 9 {
        return None;
    }
    InodeType::from_u8(value[8])?;
    DirEntry::from_kv(key, value).ok()
}

// ── Recorded data checksums ─────────────────────────────────────────

/// CRC32Cs the filesystem recorded for individual data blocks, recovered by
/// self-validation.
///
/// The checksum B-tree and the refcount B-tree are indistinguishable by shape:
/// both key an 8-byte block address to a 4-byte value, and neither node carries
/// any tag saying which tree it belongs to. What tells them apart is that a
/// checksum entry's value *is* the CRC32C of the block it names, so a leaf can
/// be asked to prove itself. A refcount leaf passes that test only by
/// coincidence, at 2^-32 per entry.
///
/// This is the only bit-level evidence in the image about file *content*, and
/// on an image formatted with `--checksum-all` it covers every data block. It
/// is what lets a recovered file be reported as verified rather than merely
/// intact.
struct RecordedChecksums {
    by_block: HashMap<BlockAddress, u32>,
}

impl RecordedChecksums {
    fn harvest(dev: &BlockDevice, live: &LiveMap) -> Self {
        let mut by_block = HashMap::new();
        for addr in 0..live.total_blocks {
            if !live.is_live(addr) {
                continue;
            }
            let Some(node) = live_node(dev, live, addr) else { continue };
            if !node.is_leaf || node.keys.is_empty() {
                continue;
            }
            let mut candidates = Vec::new();
            let mut matched = 0usize;
            for (k, v) in node.keys.iter().zip(node.values.iter()) {
                if k.len() != 8 || v.len() != 4 {
                    candidates.clear();
                    break;
                }
                let target = u64::from_le_bytes(k.as_slice().try_into().unwrap());
                let value = u32::from_le_bytes(v.as_slice().try_into().unwrap());
                let mut buf = zero_block();
                if target < live.total_blocks && dev.read_block_raw(target, &mut buf).is_ok()
                    && crate::checksum::crc32c(&buf) == value
                {
                    matched += 1;
                }
                candidates.push((target, value));
            }
            // A leaf earns the label by proving most of itself. The entries
            // that did NOT match are the interesting ones — they name blocks
            // whose contents have changed since the checksum was written.
            if !candidates.is_empty() && matched * 4 >= candidates.len() * 3 {
                for (target, value) in candidates {
                    by_block.insert(target, value);
                }
            }
        }
        RecordedChecksums { by_block }
    }

    /// Compare a block's bytes against its recorded checksum.
    /// `None` means no checksum was ever recorded for this address — the
    /// default sampling factor records roughly one block in 64.
    fn check(&self, addr: BlockAddress, data: &[u8]) -> Option<bool> {
        self.by_block.get(&addr).map(|&want| crate::checksum::crc32c(data) == want)
    }

    fn len(&self) -> usize {
        self.by_block.len()
    }
}

// ── Volume discovery ────────────────────────────────────────────────

struct FoundVolume {
    record: VolumeRecord,
}

/// Every physical address that some live object map maps an OID to.
///
/// This is the difference between a structure the filesystem placed and a
/// sequence of bytes that merely looks like one. Metadata nodes are reached
/// through an object map, so their addresses appear here; a file's data blocks
/// never do, because file extents are physical and bypass the map entirely.
///
/// It is what stops a 4 KiB user file whose contents happen to be a valid
/// B-tree leaf — or, with no attacker at all, an ordinary engram image stored
/// as a backup file inside this one — from being read as the volume catalog and
/// redirecting the whole recovery.
fn omap_targets(dev: &BlockDevice, live: &LiveMap) -> HashSet<BlockAddress> {
    let mut targets = HashSet::new();
    for addr in 0..live.total_blocks {
        if !live.is_live(addr) {
            continue;
        }
        let Some(node) = live_node(dev, live, addr) else { continue };
        if !node.is_leaf || node.keys.is_empty() {
            continue;
        }
        // Every entry must have the omap shape, or this is some other tree
        // that happens to contain a few 8/8 pairs.
        // An omap value is the physical address, optionally followed by the
        // transaction that wrote the object. Both shapes are the same mapping.
        if node.keys.iter().zip(node.values.iter())
            .all(|(k, v)| k.len() == 8 && (v.len() == 8 || v.len() == 16))
        {
            for v in &node.values {
                targets.insert(u64::from_le_bytes(v[..8].try_into().unwrap()));
            }
        }
    }
    targets
}

/// Volume ids are handed out as "one more than the largest in the catalog",
/// starting at 1, so a real container's ids are small and dense. This bound is
/// what keeps an extended attribute from becoming a volume: an xattr's key is
/// its raw name, and the shortest legal one — `user.abc` — is exactly eight
/// bytes, which read as a little-endian integer is about 7·10^18. One
/// `setfattr` from anyone with write access to any file was otherwise enough to
/// inject a second volume and, with `encrypted` set, veto an entire recovery.
fn plausible_volume_id(id: u64) -> bool {
    id >= 1 && id <= 65_535
}

/// The same guard stated in terms of the key, because that is the shape the
/// attack actually takes: an attribute name is printable ASCII, and a volume id
/// in the plausible range never is.
fn plausible_volume_key(key: &[u8]) -> bool {
    !key.iter().all(|b| b.is_ascii_graphic() || *b == b' ')
}

/// Find the volume records, and refuse rather than guess when they disagree.
///
/// The volume catalog is an omap-addressed tree whose root lived in the
/// superblock, so it cannot be descended; its leaves have to be recognised
/// among the live blocks. Two things make that safe. A candidate leaf's address
/// must be one an object map actually points at, which rules out anything
/// living inside a file's data. And every entry in the leaf must be a volume
/// record keyed by its own id, which rules out an extended-attribute leaf
/// carrying one crafted attribute — an xattr is enough to inject a second
/// "root" volume otherwise, and one `setfattr` from any user with write access
/// was enough to redirect or veto an entire recovery.
///
/// If two different records still claim one volume id, the bitmap cannot say
/// which is current, and that is exactly the condition this module refuses on
/// rather than picking by block address.
fn find_volumes(
    dev: &BlockDevice,
    live: &LiveMap,
    report: &mut RescueReport,
) -> Result<Vec<FoundVolume>, String> {
    let targets = omap_targets(dev, live);
    let mut by_id: HashMap<u64, Vec<(BlockAddress, VolumeRecord)>> = HashMap::new();
    let mut nodes = 0u64;
    let mut unreadable = 0u64;
    let mut snapshots = 0u64;

    for addr in 0..live.total_blocks {
        if !live.is_live(addr) {
            continue;
        }
        let mut buf = zero_block();
        if dev.read_block_raw(addr, &mut buf).is_err() {
            continue;
        }
        // Distinguish "not a node" from "a node whose checksum failed": the
        // second means a live metadata block was damaged, and silently
        // dropping it is how five of eight files disappear from a run that
        // still prints a clean summary.
        let magic = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let node = match BTreeNode::from_block(&buf, addr) {
            Ok(n) => { nodes += 1; n }
            Err(_) if magic == BTREE_MAGIC => { unreadable += 1; continue }
            Err(_) => continue,
        };
        if !node.is_leaf || node.keys.is_empty() {
            continue;
        }
        if !targets.contains(&addr) {
            continue;
        }

        // Snapshots are worth naming even though this version does not walk
        // them: an operator told "1 file recovered" needs to know that frozen
        // copies of the rest are still on the disk.
        if node.keys.iter().zip(node.values.iter())
            .all(|(k, v)| crate::snapshot::SnapshotRecord::from_bytes(v)
                 .map_or(false, |r| r.name.as_bytes() == k.as_slice()))
        {
            snapshots += node.keys.len() as u64;
            continue;
        }

        let mut records = Vec::new();
        let consistent = node.keys.iter().zip(node.values.iter()).all(|(k, v)| {
            if k.len() != 8 || !plausible_volume_key(k) {
                return false;
            }
            match VolumeRecord::from_bytes(v) {
                Ok(r) if u64::from_le_bytes(k.as_slice().try_into().unwrap()) == r.volume_id
                      && plausible_volume_id(r.volume_id) => {
                    records.push(r);
                    true
                }
                _ => false,
            }
        });
        if !consistent {
            continue;
        }
        for r in records {
            by_id.entry(r.volume_id).or_default().push((addr, r));
        }
    }

    report.live_nodes = nodes;
    report.damaged_nodes = unreadable;
    report.snapshots = snapshots;

    // Only the fields that steer the reconstruction decide whether two records
    // conflict. Successive catalog writes in one session differ in `modified`
    // by a millisecond while naming the same trees, and refusing on that would
    // reject every healthy image. Two records that disagree about which object
    // map or which inode tree to read are a different matter: they describe
    // different filesystems, and nothing left in the image says which one is
    // current.
    fn steering(r: &VolumeRecord) -> (u64, u64, u64, u64) {
        (r.omap_root, r.inode_tree_root, r.next_oid, r.next_inode_id)
    }

    let mut out: Vec<FoundVolume> = Vec::new();
    let mut ambiguous = Vec::new();
    for (id, mut candidates) in by_id {
        let head = steering(&candidates[0].1);
        if candidates.iter().any(|(_, r)| steering(r) != head) {
            ambiguous.push(format!(
                "volume {} has {} records naming different trees (blocks {})",
                id, candidates.len(),
                candidates.iter().map(|(a, _)| a.to_string()).collect::<Vec<_>>().join(", ")));
            continue;
        }
        // Identical destinations: any of them reconstructs the same thing.
        candidates.sort_by_key(|(_, r)| r.modified);
        out.push(FoundVolume { record: candidates.pop().unwrap().1 });
    }

    if !ambiguous.is_empty() {
        return Err(format!(
            "two or more volume records claim the same volume, and nothing in the \n\
             image can say which is current: {}.\n\
             Picking one by block address is how a recovery silently rebuilds a \n\
             superseded generation under the live names.",
            ambiguous.join("; ")));
    }

    out.sort_by_key(|v| v.record.volume_id);
    Ok(out)
}

// ── Namespace reconstruction, per volume ────────────────────────────

struct VolumeTree {
    /// Inode plus the first block of its extent-overflow chain, when its
    /// extents did not fit inline. The chain address is only available at parse
    /// time, so it is kept here rather than re-derived later.
    inodes: HashMap<InodeId, (Inode, Option<BlockAddress>)>,
    /// Inode ids for which more than one distinct live record was found. The
    /// allocator retains the previous checkpoint's blocks on purpose, so on an
    /// image damaged mid-session both generations are allocated and the bitmap
    /// cannot separate them. The newest `changed` timestamp wins and the file
    /// is flagged, because that heuristic is not sound for defrag and compress,
    /// which rewrite an inode's extents without touching its timestamps.
    ambiguous: HashSet<InodeId>,
    /// Inodes whose stored bytes failed their own CRC32C. Their size and type
    /// cannot be trusted, so they are reported rather than written.
    bad_crc: Vec<InodeId>,
    /// parent inode -> (name, child inode)
    children: HashMap<InodeId, Vec<(String, InodeId)>>,
}

fn load_volume(dev: &BlockDevice, live: &LiveMap, rec: &VolumeRecord) -> VolumeTree {
    // The volume's own omap is a physical tree: its root address came straight
    // out of the volume record, and its internal pointers are block addresses.
    // Everything else in the volume is addressed through it.
    let mut omap: HashMap<u64, BlockAddress> = HashMap::new();
    walk_physical(dev, live, rec.omap_root, &mut |k, v| {
        if k.len() == 8 && (v.len() == 8 || v.len() == 16) {
            let oid = u64::from_le_bytes(k.try_into().unwrap());
            let phys = u64::from_le_bytes(v[..8].try_into().unwrap());
            omap.insert(oid, phys);
        }
    });

    let mut inodes: HashMap<InodeId, (Inode, Option<BlockAddress>)> = HashMap::new();
    let mut ambiguous: HashSet<InodeId> = HashSet::new();
    let mut bad_crc: Vec<InodeId> = Vec::new();
    let mut raw_seen: HashMap<InodeId, Vec<u8>> = HashMap::new();
    walk_virtual(dev, live, &omap, rec.inode_tree_root, &mut |k, v| {
        let Some((id, raw)) = as_inode_entry(k, v) else { return };
        // Grade the header before parsing. from_bytes_ext refuses a record
        // whose CRC32C does not match, which is right for the live path and
        // backwards for salvage: here the mismatch is the finding.
        if verify_inode_crc(&raw).is_err() {
            bad_crc.push(id);
            return;
        }
        let Ok((inode, overflow)) = Inode::from_bytes_ext(&raw) else { return };
        match raw_seen.get(&id) {
            Some(prev) if prev.as_slice() == raw.as_slice() => return,
            Some(_) => {
                ambiguous.insert(id);
                // Newest wins, but only if it really is newer.
                if inodes.get(&id).map_or(true, |(cur, _)| inode.changed > cur.changed) {
                    raw_seen.insert(id, raw);
                    inodes.insert(id, (inode, overflow));
                }
            }
            None => {
                raw_seen.insert(id, raw);
                inodes.insert(id, (inode, overflow));
            }
        }
    });

    // Directory entries carry no parent id — the only thing that binds an entry
    // to its directory is which tree it was found in. So descend each directory
    // separately and record the edge as we go, rather than harvesting entries
    // loose and guessing at parents afterwards.
    let mut children: HashMap<InodeId, Vec<(String, InodeId)>> = HashMap::new();
    let dirs: Vec<(InodeId, u64)> = inodes.values()
        .map(|(i, _)| i)
        .filter(|i| i.inode_type == InodeType::Directory)
        .filter_map(|i| i.extents.first().map(|e| (i.id, e.start)))
        .filter(|&(_, root)| root != 0 && root != BLOCK_ADDR_INVALID)
        .collect();

    for (dir_id, root_oid) in dirs {
        let mut entries = Vec::new();
        walk_virtual(dev, live, &omap, root_oid, &mut |k, v| {
            if let Some(e) = as_dir_entry(k, v) {
                entries.push((e.name, e.inode_id));
            }
        });
        if !entries.is_empty() {
            children.insert(dir_id, entries);
        }
    }

    VolumeTree { inodes, ambiguous, bad_crc, children }
}

// ── Paths ───────────────────────────────────────────────────────────

/// Make a directory-entry name safe to create on the host.
///
/// Nothing in this crate has written an image-derived name to the host
/// filesystem before, and the names here come from raw leaves in a damaged
/// image — possibly torn, possibly authored by whoever sent a replication
/// stream. The live filesystem rejects separators and dot names at write time;
/// a salvage read bypasses that check entirely, so it is re-applied here.
fn safe_name(name: &str) -> String {
    if name.is_empty() || name == "." || name == ".." {
        return format!("_{}", name.escape_debug());
    }
    let cleaned: String = name
        .chars()
        .map(|c| if c == '/' || c == '\0' { '_' } else { c })
        .collect();
    cleaned
}

/// Resolve every reachable inode to a path, starting from the volume root.
/// Breadth-first with a visited set, so a directory cycle — which a received
/// stream can still create — costs one skipped edge instead of an infinite
/// walk.
fn resolve_paths(tree: &VolumeTree) -> HashMap<InodeId, Vec<String>> {
    let mut paths: HashMap<InodeId, Vec<String>> = HashMap::new();
    if !tree.inodes.contains_key(&ROOT_INODE) {
        return paths;
    }
    paths.insert(ROOT_INODE, vec![String::new()]);

    let mut queue = std::collections::VecDeque::new();
    queue.push_back(ROOT_INODE);
    let mut expanded: HashSet<InodeId> = HashSet::new();
    expanded.insert(ROOT_INODE);

    while let Some(dir) = queue.pop_front() {
        let base = paths.get(&dir).and_then(|p| p.first().cloned()).unwrap_or_default();
        let Some(entries) = tree.children.get(&dir) else { continue };
        for (name, child) in entries {
            let path = if base.is_empty() {
                safe_name(name)
            } else {
                format!("{}/{}", base, safe_name(name))
            };
            let is_dir = tree.inodes.get(child).map(|(i, _)| i.inode_type)
                == Some(InodeType::Directory);
            // A hard-linked file genuinely has several names and each one is
            // written; a directory gets exactly one, because a second path to
            // a directory is a cycle rather than a link, and following it walks
            // forever.
            if is_dir {
                if !expanded.insert(*child) {
                    continue;
                }
                paths.insert(*child, vec![path]);
                queue.push_back(*child);
            } else {
                paths.entry(*child).or_default().push(path);
            }
        }
    }
    paths
}

// ── File extraction ─────────────────────────────────────────────────

/// Why an inode's bytes cannot be written out faithfully. Returning a reason
/// rather than writing something approximate is the whole point: a file with
/// the right name and the wrong bytes is the one outcome a recovery tool must
/// never produce.
fn unextractable(inode: &Inode) -> Option<&'static str> {
    if inode.flags & INODE_FLAG_ENCRYPTED != 0 {
        return Some("per-file encrypted: the key is derived from the volume key \
                     and an xattr, neither recoverable here");
    }
    if inode.flags & INODE_FLAG_COMPRESSED != 0 {
        return Some("compressed: extents point at zstd frames while size is the \
                     uncompressed length");
    }
    None
}

/// How a recovered file's bytes stood up to the checksums the filesystem had
/// recorded for them. `checked` of zero is the common case: sampling records
/// roughly one block in 64 unless the image was formatted `--checksum-all`.
#[derive(Default, Clone, Copy)]
struct Verification {
    checked: u32,
    failed: u32,
    blocks: u32,
}

impl Verification {
    fn describe(&self) -> String {
        if self.checked == 0 {
            "no checksum was recorded for any block of this file".to_string()
        } else if self.failed == 0 {
            format!("{} of {} blocks matched their recorded checksum", self.checked, self.blocks)
        } else {
            format!("{} of {} checked blocks FAILED their recorded checksum",
                    self.failed, self.checked)
        }
    }
}

/// The path a manifest line names, relative to the output directory rather than
/// to a volume. A manifest whose paths do not resolve is a manifest an operator
/// cannot use, and in multi-volume mode identical rows described different
/// files.
fn manifest_path(dir_name: &str, rel: &str, prefix_volume: bool) -> String {
    if prefix_volume {
        format!("{}/{}/{}", RECOVERED_DIR, dir_name, rel)
    } else {
        format!("{}/{}", RECOVERED_DIR, rel)
    }
}

/// Copy a file's bytes out of the image, streaming block by block.
///
/// File and symlink extents hold physical block addresses — no object-map
/// translation — which is what makes extraction possible once the trees have
/// been rebuilt. Three things are deliberate here. A `start` of 0 is a hole,
/// not block 0: the live read path emits zeros without touching the disk, and
/// block 0 is a checkpoint slot, so reading it would splice ring metadata into
/// the middle of a user's file. Holes and any uncovered tail are made with
/// `set_len` rather than materialised, because a hole's block count is not
/// bounded by the container and `size` is not bounded by anything — a corrupt
/// inode claiming 2^63 bytes used to abort the whole run trying to allocate it.
/// And nothing is ever read into memory beyond one block at a time.
fn write_file_content(
    dev: &BlockDevice,
    inode: &Inode,
    overflow: Option<BlockAddress>,
    sums: &RecordedChecksums,
    verify: &mut Verification,
    out: &mut std::fs::File,
) -> Result<Option<String>, String> {
    use std::io::{Seek, SeekFrom, Write};

    let mut note: Option<String> = None;
    let mut extents = inode.extents.clone();
    if let Some(first) = overflow {
        // Rescue reads with whatever key the session holds — slot 1, where
        // `--passphrase` installs it. Same class the chain was read with
        // before the key parameter existed.
        match collect_overflow_blocks(dev, first, crate::block::KEY_VOLUME_DEFAULT) {
            Ok((_, ext)) => extents = ext,
            Err(e) => {
                out.set_len(0).map_err(|e| e.to_string())?;
                return Ok(Some(format!("extent overflow chain unreadable: {}", e)));
            }
        }
    }

    // The declared size is the file's length; the extents say which parts of it
    // have physical storage, and everything else is a hole. The size field is
    // CRC-protected but the extents are not, so a size the host filesystem
    // cannot even represent means the header is damaged — the bytes the extents
    // DO cover are still worth recovering, so note it and carry on rather than
    // losing the file to its own length field.
    let declared = out.set_len(inode.size).is_ok();
    if !declared {
        note = Some(format!(
            "PARTIAL: declared size {} is not representable; only the bytes the \
             extents cover were written", inode.size));
    }

    let total = dev.block_count();
    let mut pos: u64 = 0;

    'extents: for ext in &extents {
        if pos >= inode.size {
            break;
        }
        if ext.is_hole() {
            pos = pos.saturating_add(ext.count.saturating_mul(BLOCK_SIZE as u64));
            continue;
        }
        if ext.start.checked_add(ext.count).map_or(true, |end| end > total) {
            note = Some(format!(
                "TRUNCATED: extent {}+{} runs past the end of the image",
                ext.start, ext.count));
            break;
        }
        for b in 0..ext.count {
            if pos >= inode.size {
                break 'extents;
            }
            let mut buf = zero_block();
            if dev.read_block_raw(ext.start + b, &mut buf).is_err() {
                note = Some(format!("TRUNCATED: block {} unreadable", ext.start + b));
                break 'extents;
            }
            verify.blocks += 1;
            if let Some(ok) = sums.check(ext.start + b, &buf) {
                verify.checked += 1;
                if !ok {
                    verify.failed += 1;
                }
            }
            let want = ((inode.size - pos) as usize).min(BLOCK_SIZE);
            out.seek(SeekFrom::Start(pos)).map_err(|e| format!("seek: {}", e))?;
            out.write_all(&buf[..want]).map_err(|e| format!("write: {}", e))?;
            pos += want as u64;
        }
    }

    // A tail the extents never covered reads back as zeros, the same as the
    // live path. Say so: a zero tail the operator does not know about is
    // indistinguishable from real data.
    if declared && note.is_none() && pos < inode.size {
        note = Some(format!(
            "PARTIAL: extents cover {} of {} bytes; the rest reads as zeros",
            pos, inode.size));
    }
    Ok(note)
}

/// Read a symlink's target. Bounded: a target is a path, and a multi-megabyte
/// one is a damaged inode rather than a link worth recreating.
fn read_link_target(dev: &BlockDevice, inode: &Inode) -> Vec<u8> {
    const MAX: u64 = 4 * BLOCK_SIZE as u64;
    let mut out = Vec::new();
    let limit = inode.size.min(MAX);
    for ext in &inode.extents {
        if out.len() as u64 >= limit || ext.is_hole() {
            continue;
        }
        for b in 0..ext.count {
            if out.len() as u64 >= limit || ext.start + b >= dev.block_count() {
                break;
            }
            let mut buf = zero_block();
            if dev.read_block_raw(ext.start + b, &mut buf).is_err() {
                return out;
            }
            let want = ((limit - out.len() as u64) as usize).min(BLOCK_SIZE);
            out.extend_from_slice(&buf[..want]);
        }
    }
    out
}

// ── Entry point ─────────────────────────────────────────────────────

pub fn rescue(
    image: &Path,
    outdir: &Path,
    opts: &RescueOptions,
) -> Result<RescueReport, String> {
    let dev = BlockDevice::open_readonly(image)
        .map_err(|e| format!("open image read-only: {}", e))?;

    let mut report = RescueReport {
        image_blocks: dev.block_count(),
        ..Default::default()
    };

    let live = LiveMap::read(&dev)?;
    report.live_blocks = live.live;

    // Without the bitmap there is no way to tell a current structure from a
    // superseded one, and every candidate looks equally valid: same magic, same
    // checksum, same ordering. Guessing here is how a rescue tool writes one
    // file's bytes under another file's name.
    if live.live == 0 {
        report.refused = Some(
            "the allocation bitmap is empty or destroyed, so nothing in this image \
             can be told apart from a superseded copy of itself. Extracting under \
             those conditions produces files with the right names and the wrong \
             contents. The image's data blocks may still be intact — recover them \
             with a forensic carver, not with this tool."
                .to_string());
        return Ok(report);
    }

    let volumes = match find_volumes(&dev, &live, &mut report) {
        Ok(v) => v,
        Err(why) => {
            report.refused = Some(why);
            return Ok(report);
        }
    };
    if volumes.is_empty() {
        report.refused = Some(
            "no volume record survived. Without one there is no entry point to any \
             volume's object map, and every tree in the image is addressed through \
             it."
                .to_string());
        return Ok(report);
    }

    // Name what was found before deciding whether it can be used, so a refusal
    // does not print "(none found)" one line above naming the volume it
    // refused on.
    for v in &volumes {
        report.volumes.push(v.record.name.clone());
    }

    // Volume-wide encryption puts the volume's whole tree beyond reach. Per-file
    // encryption (mode 2) does not: the metadata is plaintext, so the namespace
    // and every unencrypted file in it are recoverable, and only the encrypted
    // files are skipped one by one.
    if let Some(v) = volumes.iter().find(|v| v.record.encrypted && v.record.encryption_mode != 2) {
        report.refused = Some(format!(
            "volume '{}' is encrypted. AES-XTS is unauthenticated, so decrypting \
             with the wrong key yields plausible bytes rather than an error — \
             attempting it would fill the output with convincing garbage.",
            v.record.name));
        return Ok(report);
    }

    if opts.report_only {
        // A preview is only useful if it previews the real run: count names
        // rather than inodes (a hard-linked file is written once per name),
        // leave out what the tool already knows it cannot extract, and say why.
        for v in &volumes {
            let tree = load_volume(&dev, &live, &v.record);
            let paths = resolve_paths(&tree);
            for (id, (inode, _)) in &tree.inodes {
                if inode.inode_type == InodeType::Directory {
                    report.dirs_created += 1;
                    continue;
                }
                let names = paths.get(id).map_or(1, |p| p.len().max(1)) as u64;
                let orphan = paths.get(id).map_or(true, |p| p.is_empty());
                if let Some(why) = unextractable(inode) {
                    report.skipped.push(Skipped {
                        what: format!("inode {}", id),
                        why: why.to_string(),
                    });
                    continue;
                }
                report.files_written += names;
                report.bytes_written += inode.size * names;
                if orphan {
                    report.orphans += names;
                }
            }
            for id in &tree.bad_crc {
                report.skipped.push(Skipped {
                    what: format!("inode {}", id),
                    why: "header checksum mismatch: size and type cannot be trusted".into(),
                });
            }
        }
        return Ok(report);
    }

    let sums = RecordedChecksums::harvest(&dev, &live);
    report.recorded_checksums = sums.len() as u64;

    prepare_outdir(outdir, opts)?;

    // Two volumes whose names differ only in a character `safe_name` rewrites
    // — a '/' becomes '_' — would land on one subtree and overwrite each
    // other. Disambiguate by id, which is unique by construction.
    let mut used: HashSet<String> = HashSet::new();
    let prefix = volumes.len() > 1;
    let mut dirs: Vec<String> = Vec::new();
    for v in &volumes {
        let mut name = safe_name(&v.record.name);
        if !used.insert(name.clone()) {
            name = format!("{}-vol{}", name, v.record.volume_id);
            used.insert(name.clone());
        }
        dirs.push(name);
    }

    let mut failure: Option<String> = None;
    for (v, dir) in volumes.iter().zip(dirs.iter()) {
        let tree = load_volume(&dev, &live, &v.record);
        if let Err(e) = extract_volume(&dev, &tree, &sums, outdir, dir, prefix, &mut report) {
            // Keep whatever was recovered and still write the record of it.
            // Discarding the manifest on the way out left files on disk with
            // no way to tell a zero-filled partial from a good one.
            failure = Some(e);
            break;
        }
    }

    write_manifest(outdir, &report)?;
    if let Some(e) = failure {
        return Err(format!(
            "{}\nPartial results and MANIFEST.tsv were kept in {}.", e, outdir.display()));
    }

    Ok(report)
}

fn prepare_outdir(outdir: &Path, opts: &RescueOptions) -> Result<(), String> {
    if outdir.exists() {
        let mut entries = std::fs::read_dir(outdir)
            .map_err(|e| format!("read output directory {:?}: {}", outdir, e))?;
        if entries.next().is_some() && !opts.into_existing {
            return Err(format!(
                "output directory {:?} is not empty. Recovered files mixed into \
                 existing ones cannot be told apart afterwards; use an empty \
                 directory, or pass --into-existing if that is what you want.",
                outdir));
        }
    } else {
        std::fs::create_dir_all(outdir)
            .map_err(|e| format!("create output directory {:?}: {}", outdir, e))?;
    }
    Ok(())
}

/// Create `outdir/rel` one component at a time without following symlinks.
///
/// The image decides every name below `outdir`, and rescue is often run as
/// root on someone else's image. `create_dir_all` and `File::create` follow
/// symlinks, so an image that planted a symlink named like a directory
/// (`lost+found -> /etc`), or two names that collide after sanitising, steered
/// writes outside the output directory (t-2148 #9). Any component that exists
/// and is not a real directory is refused.
fn ensure_dir_nofollow(outdir: &Path, rel: &Path) -> Result<(), String> {
    let mut cur = outdir.to_path_buf();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(c) => cur.push(c),
            other => return Err(format!("refusing path component {:?} in {}", other, rel.display())),
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return Err(format!(
                "refusing to write through symlink {}", cur.display())),
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{} exists and is not a directory", cur.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur).map_err(|e| format!("create {}: {}", cur.display(), e))?;
            }
            Err(e) => return Err(format!("stat {}: {}", cur.display(), e)),
        }
    }
    Ok(())
}

/// `ensure_dir_nofollow` for the parent of `target`, which lies under `outdir`.
fn ensure_parent_nofollow(outdir: &Path, target: &Path) -> Result<(), String> {
    let parent = target.parent().unwrap_or(outdir);
    let rel = parent.strip_prefix(outdir)
        .map_err(|_| format!("{} is outside {}", target.display(), outdir.display()))?;
    ensure_dir_nofollow(outdir, rel)
}

/// A root-level name for orphans that no entry of the image's root uses, so an
/// `p` if nothing exists there (not even a dangling symlink), else the first
/// free `p.rescue-dupN`.
fn unused_path(p: &Path) -> std::path::PathBuf {
    if std::fs::symlink_metadata(p).is_err() {
        return p.to_path_buf();
    }
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    (1u32..).map(|n| p.with_file_name(format!("{}.rescue-dup{}", name, n)))
        .find(|c| std::fs::symlink_metadata(c).is_err())
        .expect("a free name")
}

/// image cannot pre-plant (or symlink) the directory orphans are written into.
fn lost_found_name(paths: &HashMap<InodeId, Vec<String>>) -> String {
    let taken = |n: &str| paths.values().flatten()
        .any(|p| p.split('/').next() == Some(n));
    let mut name = "lost+found".to_string();
    let mut i = 0;
    while taken(&name) {
        i += 1;
        name = format!("lost+found.rescue{}", i);
    }
    name
}

#[allow(clippy::too_many_arguments)]
fn extract_volume(
    dev: &BlockDevice,
    tree: &VolumeTree,
    sums: &RecordedChecksums,
    outdir: &Path,
    dir_name: &str,
    prefix_volume: bool,
    report: &mut RescueReport,
) -> Result<(), String> {
    let paths = resolve_paths(tree);
    let lost_found = lost_found_name(&paths);
    // Symlinks are recreated last, once every file and directory is written,
    // so none of them can be a path component of a later write.
    let mut symlinks: Vec<(std::path::PathBuf, Vec<u8>, String, InodeId, u64)> = Vec::new();
    // Several volumes reuse the same inode ids for unrelated files, so their
    // trees only stay distinct if each gets its own subdirectory.
    let base = if prefix_volume {
        outdir.join(RECOVERED_DIR).join(dir_name)
    } else {
        outdir.join(RECOVERED_DIR)
    };

    for id in &tree.bad_crc {
        let why = "header checksum mismatch: size and type cannot be trusted";
        report.skipped.push(Skipped { what: format!("inode {}", id), why: why.into() });
        // The report tells the operator to consult the manifest, so anything
        // it declines has to be in there.
        report.manifest.push(format!("FAILED\t(no path: inode {})\t{}\t?\t{}", id, id, why));
    }

    // Directories first, so files have somewhere to land.
    let mut dirs: Vec<&String> = paths.iter()
        .filter(|(id, _)| tree.inodes.get(id).map(|(i, _)| i.inode_type) == Some(InodeType::Directory))
        .filter_map(|(_, p)| p.first())
        .collect();
    dirs.sort_by_key(|p| p.len());
    for rel in dirs {
        let target = if rel.is_empty() { base.clone() } else { base.join(rel) };
        let rel_out = target.strip_prefix(outdir).map_err(|e| e.to_string())?;
        ensure_dir_nofollow(outdir, rel_out)?;
        report.dirs_created += 1;
    }

    for (id, (inode, overflow)) in &tree.inodes {
        if inode.inode_type == InodeType::Directory {
            continue;
        }
        let (names, orphan) = match paths.get(id) {
            Some(p) if !p.is_empty() => (p.clone(), false),
            _ => (vec![format!("{}/inode-{}", lost_found, id)], true),
        };

        if let Some(why) = unextractable(inode) {
            for rel in &names {
                report.skipped.push(Skipped { what: rel.clone(), why: why.to_string() });
                report.manifest.push(format!("SKIPPED\t{}\t{}\t{}\t{}", rel, id, inode.size, why));
            }
            continue;
        }

        // Read once into the first name, then hard-link the rest: a
        // hard-linked file has more than one name and dropping the extras
        // loses real structure, while re-reading would double the I/O and can
        // disagree with itself on a failing device.
        let mut verify = Verification::default();
        let generations = if tree.ambiguous.contains(id) {
            " (SEVERAL GENERATIONS on disk; newest by mtime chosen)"
        } else {
            ""
        };

        let mut first_written: Option<std::path::PathBuf> = None;
        for rel in &names {
            let wanted = base.join(rel);
            // Two image names can map to one host name (safe_name turns
            // "a/b" into "a_b"). The output directory started empty, so
            // anything already there was recovered by this run: never
            // overwrite or delete it, take a free name instead (t-2153).
            // Symlinks pick theirs when they are created, at the end.
            let target = if inode.inode_type == InodeType::Symlink { wanted.clone() }
                         else { unused_path(&wanted) };
            let renamed = (target != wanted).then(|| target.display().to_string());
            // One unwritable name — a component longer than NAME_MAX, a
            // permission problem — must cost that name and nothing else. This
            // used to abort the run, losing every file after it AND the
            // manifest that would have said what happened.
            let outcome: Result<Option<String>, String> = (|| {
                if inode.inode_type == InodeType::Symlink {
                    // Recreated byte for byte, but only after everything else.
                    let raw = read_link_target(dev, inode);
                    symlinks.push((target.clone(), raw.to_vec(),
                        manifest_path(dir_name, rel, prefix_volume), *id, inode.size));
                    return Ok(Some(String::new()));
                }

                ensure_parent_nofollow(outdir, &target)?;

                if let Some(ref src) = first_written {
                    return match std::fs::hard_link(src, &target) {
                        Ok(()) => Ok(None),
                        // Not every destination supports links; a copy keeps
                        // the data, which is the point.
                        Err(_) => std::fs::copy(src, &target)
                            .map(|_| None)
                            .map_err(|e| format!("copy {}: {}", target.display(), e)),
                    };
                }

                // O_NOFOLLOW: the last component must not be a symlink either.
                let mut file = {
                    use std::os::unix::fs::OpenOptionsExt;
                    std::fs::OpenOptions::new().write(true).create_new(true)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(&target)
                        .map_err(|e| format!("create {}: {}", target.display(), e))?
                };
                let note = write_file_content(dev, inode, *overflow, sums, &mut verify, &mut file)?;
                first_written = Some(target.clone());
                Ok(note)
            })();

            let full = manifest_path(dir_name, rel, prefix_volume);
            if matches!(&outcome, Ok(Some(n)) if n.is_empty()) {
                continue; // a deferred symlink, reported below
            }
            match outcome {
                Err(why) => {
                    report.skipped.push(Skipped { what: full.clone(), why: why.clone() });
                    report.manifest.push(format!(
                        "FAILED\t{}\t{}\t{}\t{}", full, id, inode.size, why));
                }
                Ok(note) => {
                    report.files_written += 1;
                    report.bytes_written += inode.size;
                    if orphan { report.orphans += 1; }
                    let status = match (&note, verify.failed > 0, generations.is_empty()) {
                        (Some(_), _, _) => "PARTIAL",
                        (None, true, _) => "CORRUPT",
                        (None, false, false) => "AMBIGUOUS",
                        (None, false, true) => "OK",
                    };
                    let mut detail = match &note {
                        Some(n) => format!("{}{}", n, generations),
                        None => format!("header CRC verified; {}{}",
                                        verify.describe(), generations),
                    };
                    if let Some(r) = &renamed {
                        detail.push_str(&format!("; name taken, written as {}", r));
                    }
                    if status != "OK" {
                        report.skipped.push(Skipped { what: full.clone(), why: detail.clone() });
                    }
                    report.manifest.push(format!(
                        "{}\t{}\t{}\t{}\t{}", status, full, id, inode.size, detail));
                }
            }
        }
    }

    for (wanted, raw, full, id, size) in symlinks {
        // A recovered file or directory may already hold this name (see the
        // note in the loop above). It used to be deleted, while the manifest
        // still said OK for it. The link takes a free name instead.
        let target = unused_path(&wanted);
        let made = ensure_parent_nofollow(outdir, &target).and_then(|()| {
            let link_target: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(&raw[..]);
            std::os::unix::fs::symlink(link_target, &target)
                .map_err(|e| format!("symlink {}: {}", target.display(), e))
        });
        match made {
            Ok(()) => {
                report.files_written += 1;
                report.bytes_written += size;
                let how = if target == wanted { "symlink recreated".to_string() }
                          else { format!("symlink recreated; name taken, written as {}", target.display()) };
                report.manifest.push(format!("OK\t{}\t{}\t{}\t{}", full, id, size, how));
            }
            Err(why) => {
                report.skipped.push(Skipped { what: full.clone(), why: why.clone() });
                report.manifest.push(format!("FAILED\t{}\t{}\t{}\t{}", full, id, size, why));
            }
        }
    }
    Ok(())
}

fn write_manifest(outdir: &Path, report: &RescueReport) -> Result<(), String> {
    let mut out = String::new();
    out.push_str("# engram-fs rescue manifest\n");
    out.push_str("# status\tpath\tinode\tsize\tnotes\n");
    for line in &report.manifest {
        out.push_str(line);
        out.push('\n');
    }
    let path = outdir.join("MANIFEST.tsv");
    std::fs::write(&path, out).map_err(|e| format!("write {:?}: {}", path, e))
}

#[cfg(test)]
#[path = "rescue_test.rs"]
mod tests;
