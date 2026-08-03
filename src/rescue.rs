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
use crate::btree::BTreeNode;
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
        if !self.skipped.is_empty() {
            writeln!(f, "\nNot recovered ({}):", self.skipped.len())?;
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
    if key.len() != 8 || value.len() < 80 {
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

/// Sweep the image for volume records.
///
/// The volume catalog is itself an omap-addressed tree whose root lived in the
/// superblock, so it cannot be descended. Its leaves, though, are ordinary live
/// blocks, and each carries a complete `VolumeRecord` — including the physical
/// address of that volume's omap, which is the entry point everything else
/// hangs off. Harvesting the leaves directly sidesteps the missing root.
fn find_volumes(dev: &BlockDevice, live: &LiveMap, report: &mut RescueReport) -> Vec<FoundVolume> {
    let mut by_id: HashMap<u64, VolumeRecord> = HashMap::new();
    let mut nodes = 0u64;

    for addr in 0..live.total_blocks {
        if !live.is_live(addr) {
            continue;
        }
        let Some(node) = live_node(dev, live, addr) else { continue };
        nodes += 1;
        if !node.is_leaf {
            continue;
        }
        for (k, v) in node.keys.iter().zip(node.values.iter()) {
            if k.len() != 8 || as_inode_entry(k, v).is_some() {
                continue;
            }
            let Ok(record) = VolumeRecord::from_bytes(v) else { continue };
            // The catalog keys by volume id; a record whose key disagrees with
            // its own id is a coincidence, not a catalog entry.
            if u64::from_le_bytes(k.as_slice().try_into().unwrap()) != record.volume_id {
                continue;
            }
            by_id.entry(record.volume_id).or_insert(record);
        }
    }

    report.live_nodes = nodes;
    let mut out: Vec<FoundVolume> = by_id.into_values().map(|record| FoundVolume { record }).collect();
    out.sort_by_key(|v| v.record.volume_id);
    out
}

// ── Namespace reconstruction, per volume ────────────────────────────

struct VolumeTree {
    name: String,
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
        if k.len() == 8 && v.len() == 8 {
            let oid = u64::from_le_bytes(k.try_into().unwrap());
            let phys = u64::from_le_bytes(v.try_into().unwrap());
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

    VolumeTree { name: rec.name.clone(), inodes, ambiguous, bad_crc, children }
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

/// Read a file's bytes from its extents.
///
/// File and symlink extents hold physical block addresses — no omap
/// translation — which is what makes extraction possible at all once the trees
/// have been rebuilt. A `start` of 0 is a hole, not block 0: the live read path
/// emits zeros without touching the disk, and block 0 is a checkpoint slot.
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

fn read_file(
    dev: &BlockDevice,
    inode: &Inode,
    overflow: Option<BlockAddress>,
    sums: &RecordedChecksums,
    verify: &mut Verification,
) -> (Vec<u8>, Option<String>) {
    let mut extents = inode.extents.clone();
    let mut note = None;

    if let Some(first) = overflow {
        match collect_overflow_blocks(dev, first) {
            Ok((_, ext)) => extents = ext,
            Err(e) => return (Vec::new(), Some(format!("extent overflow chain unreadable: {}", e))),
        }
    }

    let mut out: Vec<u8> = Vec::with_capacity(inode.size.min(1 << 24) as usize);
    let total = dev.block_count();

    for ext in &extents {
        if out.len() as u64 >= inode.size {
            break;
        }
        if ext.is_hole() {
            // A hole's count is not bounded by the container, so clamp the
            // zero-fill to the file's own size rather than trusting it.
            let want = (ext.count.saturating_mul(BLOCK_SIZE as u64))
                .min(inode.size - out.len() as u64);
            out.resize(out.len() + want as usize, 0);
            continue;
        }
        if ext.start.checked_add(ext.count).map_or(true, |end| end > total) {
            note = Some(format!(
                "TRUNCATED: extent {}+{} runs past the end of the image",
                ext.start, ext.count));
            break;
        }
        for b in 0..ext.count {
            if out.len() as u64 >= inode.size {
                break;
            }
            let mut buf = zero_block();
            if dev.read_block_raw(ext.start + b, &mut buf).is_err() {
                note = Some(format!("TRUNCATED: block {} unreadable", ext.start + b));
                break;
            }
            verify.blocks += 1;
            if let Some(ok) = sums.check(ext.start + b, &buf) {
                verify.checked += 1;
                if !ok {
                    verify.failed += 1;
                }
            }
            let want = ((inode.size - out.len() as u64) as usize).min(BLOCK_SIZE);
            out.extend_from_slice(&buf[..want]);
        }
    }

    // The live read path zero-fills a tail the extents do not cover. Do the
    // same, but say so — a zero tail the operator does not know about is
    // indistinguishable from real data.
    if (out.len() as u64) < inode.size {
        if note.is_none() {
            note = Some(format!(
                "TRUNCATED: extents cover {} of {} bytes; tail zero-filled",
                out.len(), inode.size));
        }
        out.resize(inode.size as usize, 0);
    }
    (out, note)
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

    let volumes = find_volumes(&dev, &live, &mut report);
    if volumes.is_empty() {
        report.refused = Some(
            "no volume record survived. Without one there is no entry point to any \
             volume's object map, and every tree in the image is addressed through \
             it."
                .to_string());
        return Ok(report);
    }

    for v in &volumes {
        if v.record.encrypted {
            report.refused = Some(format!(
                "volume '{}' is encrypted. AES-XTS is unauthenticated, so decrypting \
                 with the wrong key yields plausible bytes rather than an error — \
                 attempting it would fill the output with convincing garbage.",
                v.record.name));
            return Ok(report);
        }
        report.volumes.push(v.record.name.clone());
    }

    if opts.report_only {
        for v in &volumes {
            let tree = load_volume(&dev, &live, &v.record);
            let paths = resolve_paths(&tree);
            report.files_written += tree.inodes.values()
                .filter(|(i, _)| i.inode_type != InodeType::Directory).count() as u64;
            report.dirs_created += tree.inodes.values()
                .filter(|(i, _)| i.inode_type == InodeType::Directory).count() as u64;
            report.orphans += tree.inodes.keys()
                .filter(|id| paths.get(id).map_or(true, |p| p.is_empty())).count() as u64;
            for id in &tree.bad_crc {
                report.skipped.push(Skipped {
                    what: format!("{}:inode {}", tree.name, id),
                    why: "header checksum mismatch".into(),
                });
            }
        }
        return Ok(report);
    }

    let sums = RecordedChecksums::harvest(&dev, &live);
    report.recorded_checksums = sums.len() as u64;

    prepare_outdir(outdir, opts)?;
    for v in &volumes {
        let tree = load_volume(&dev, &live, &v.record);
        extract_volume(&dev, &tree, &sums, outdir, volumes.len() > 1, &mut report)?;
    }
    write_manifest(outdir, &report)?;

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

fn extract_volume(
    dev: &BlockDevice,
    tree: &VolumeTree,
    sums: &RecordedChecksums,
    outdir: &Path,
    prefix_volume: bool,
    report: &mut RescueReport,
) -> Result<(), String> {
    let paths = resolve_paths(tree);
    // Several volumes reuse the same inode ids for unrelated files, so their
    // trees only stay distinct if each gets its own subdirectory.
    let base = if prefix_volume {
        outdir.join(safe_name(&tree.name))
    } else {
        outdir.to_path_buf()
    };

    for id in &tree.bad_crc {
        report.skipped.push(Skipped {
            what: format!("inode {}", id),
            why: "header checksum mismatch: size and type cannot be trusted".into(),
        });
    }

    // Directories first, so files have somewhere to land.
    let mut dirs: Vec<&String> = paths.iter()
        .filter(|(id, _)| tree.inodes.get(id).map(|(i, _)| i.inode_type) == Some(InodeType::Directory))
        .filter_map(|(_, p)| p.first())
        .collect();
    dirs.sort_by_key(|p| p.len());
    for rel in dirs {
        let target = if rel.is_empty() { base.clone() } else { base.join(rel) };
        std::fs::create_dir_all(&target)
            .map_err(|e| format!("create {:?}: {}", target, e))?;
        report.dirs_created += 1;
    }

    for (id, (inode, overflow)) in &tree.inodes {
        if inode.inode_type == InodeType::Directory {
            continue;
        }
        let (names, orphan) = match paths.get(id) {
            Some(p) if !p.is_empty() => (p.clone(), false),
            _ => (vec![format!("lost+found/inode-{}", id)], true),
        };

        if let Some(why) = unextractable(inode) {
            for rel in &names {
                report.skipped.push(Skipped { what: rel.clone(), why: why.to_string() });
                report.manifest.push(format!("SKIPPED\t{}\t{}\t{}\t{}", rel, id, inode.size, why));
            }
            continue;
        }

        // Read once, write under each of the inode's names: a hard-linked file
        // has more than one and dropping the extras loses real structure.
        let mut verify = Verification::default();
        let (bytes, note) = read_file(dev, inode, *overflow, sums, &mut verify);
        let generations = if tree.ambiguous.contains(id) {
            " (SEVERAL GENERATIONS on disk; newest by mtime chosen)"
        } else {
            ""
        };

        for rel in &names {
            let target = base.join(rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create {:?}: {}", parent, e))?;
            }

            if inode.inode_type == InodeType::Symlink {
                let link_target = String::from_utf8_lossy(&bytes).to_string();
                // A dangling or absolute target is normal; recreate it as-is
                // and let the operator judge.
                let _ = std::fs::remove_file(&target);
                std::os::unix::fs::symlink(&link_target, &target)
                    .map_err(|e| format!("symlink {:?}: {}", target, e))?;
                report.manifest.push(format!(
                    "SYMLINK\t{}\t{}\t{}\t-> {}{}", rel, id, inode.size, link_target, generations));
                report.files_written += 1;
                if orphan { report.orphans += 1; }
                continue;
            }

            std::fs::write(&target, &bytes)
                .map_err(|e| format!("write {:?}: {}", target, e))?;

            report.files_written += 1;
            report.bytes_written += bytes.len() as u64;
            if orphan { report.orphans += 1; }
            match note {
                Some(ref n) => {
                    report.skipped.push(Skipped { what: rel.clone(), why: n.clone() });
                    report.manifest.push(format!(
                        "PARTIAL\t{}\t{}\t{}\t{}{}", rel, id, inode.size, n, generations));
                }
                None if !generations.is_empty() => {
                    report.skipped.push(Skipped {
                        what: rel.clone(),
                        why: "several on-disk generations; newest by mtime chosen".into(),
                    });
                    report.manifest.push(format!(
                        "AMBIGUOUS\t{}\t{}\t{}\theader CRC verified;{}", rel, id, inode.size, generations));
                }
                None if verify.failed > 0 => {
                    // The image itself recorded what these bytes should hash
                    // to, and they do not. The file is written anyway — it is
                    // the only copy — but saying OK here would be a lie.
                    report.skipped.push(Skipped {
                        what: rel.clone(),
                        why: verify.describe(),
                    });
                    report.manifest.push(format!(
                        "CORRUPT\t{}\t{}\t{}\t{}", rel, id, inode.size, verify.describe()));
                }
                None => {
                    report.manifest.push(format!(
                        "OK\t{}\t{}\t{}\theader CRC verified; {}",
                        rel, id, inode.size, verify.describe()));
                }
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
