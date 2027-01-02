/// engram-fsck — Offline filesystem verification tool.
///
/// CONTRACT §12: Given the superblock and B-trees on disk, the complete
/// filesystem state is derivable. An offline verifier must be able to read
/// the on-disk structures and determine full consistency without replaying
/// any log or journal.
///
/// Checks performed:
///   1. Superblock + checkpoint Fletcher-64 integrity
///   2. B-tree structural integrity (sorted keys, valid pointers, Fletcher-64 on every node)
///   3. Inode consistency (valid types, extents within bounds)
///   4. Refcount verification (computed from extent walks vs on-disk table)
///   5. Bitmap verification (computed reachable set vs on-disk bitmap)
///   6. Directory integrity (no orphan entries, valid inode references)

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use rayon::prelude::*;

use crate::block::{BlockAddress, BlockDevice, BLOCK_ADDR_INVALID};
use crate::btree::BTree;
use crate::checkpoint::CHECKPOINT_AREA_BLOCKS;
use crate::compress::{
    COMPRESSION_XATTR_NAME, block_table_from_bytes, blocks_needed,
    expected_chunk_count, ALGO_ZSTD,
};
use crate::inode::{Inode, InodeType, collect_overflow_blocks};
use crate::allocator::Allocator;
use crate::omap::ObjectMap;
use crate::spaceherd::CHUNK_SIZE;
use crate::superblock::Superblock;
use crate::xattr::XattrStore;

// ── Report types ────────────────────────────────────────────────────

/// Severity of a verification finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Informational — no data at risk.
    Info,
    /// Warning — potential issue, data likely intact.
    Warning,
    /// Error — inconsistency detected, data may be at risk.
    Error,
    /// Critical — structural corruption, data loss likely.
    Critical,
}

/// A single verification finding.
#[derive(Debug, Clone)]
pub struct Finding {
    pub severity: Severity,
    pub category: &'static str,
    pub message: String,
}

/// Complete verification report.
#[derive(Debug, Default)]
pub struct FsckReport {
    /// Blocks held by the retained previous checkpoint (in use, not leaked).
    pub retained_blocks: u64,
    pub findings: Vec<Finding>,
    /// Total B-tree nodes verified.
    pub nodes_checked: u64,
    /// Total inodes verified.
    pub inodes_checked: u64,
    /// Total data blocks accounted for.
    pub data_blocks_counted: u64,
    /// Refcount mismatches found.
    pub refcount_mismatches: u64,
    /// Bitmap inconsistencies found.
    pub bitmap_errors: u64,
    /// Number of snapshots found in catalog.
    pub snapshot_count: u64,
    /// True if superblock validation passed.
    pub superblock_ok: bool,
    /// True if omap was present and walked.
    pub has_omap: bool,
    /// Data block CRC32C checksum errors found.
    pub data_checksum_errors: u64,
    /// Double-checksum (root node CRC32C) errors found.
    pub root_checksum_errors: u64,
    /// CIB (Chunk Information Block) verification errors found.
    pub cib_errors: u64,
    /// Number of volumes found in catalog (0 = legacy single-volume).
    pub volume_count: u64,
    /// Number of volumes verified.
    pub volumes_checked: u64,
    /// Total extents across all file inodes.
    pub total_file_extents: u64,
    /// Number of files with more than 4 extents.
    pub fragmented_file_count: u64,
    /// B-tree nodes whose Fletcher-64 metadata checksum was verified.
    pub metadata_nodes_verified: u64,
    /// Inodes whose per-inode CRC32C checksum was verified (v4 format).
    pub inode_checksums_verified: u64,
    /// Inodes missing per-inode CRC32C checksum (v3 legacy format).
    pub inode_checksums_missing: u64,
    /// Findings that were counted but not retained, because the report had
    /// already reached `FSCK_MAX_FINDINGS`.
    pub suppressed_findings: u64,
    /// How many of the suppressed findings were Error or Critical. Kept
    /// separately so a truncated report can never be mistaken for a clean one.
    pub suppressed_errors: u64,
    /// Set when the reachable set is known to be short: a volume, snapshot,
    /// retained generation or container structure could not be walked in full,
    /// whether because it is damaged (an Error finding) or because its key was
    /// not installed (a Warning "unverified"). This is the exact condition that
    /// suspends the orphan direction of the bitmap check, and the condition
    /// `--repair` must refuse on — freeing a block the walk never reached is a
    /// use-after-free. Keying repair on severity alone missed the key-absent
    /// case, which reports as a warning yet leaves the set just as short.
    pub reachable_incomplete: bool,
}

/// Findings retained in a single report before only the count is kept.
///
/// A rolled-back or structurally corrupt image produces one finding per block.
/// Each finding owns a heap-allocated message, so an uncapped report exhausts
/// memory and fsck dies without telling anyone anything. Past this cap the
/// findings are counted and summarised by `seal()` instead of stored.
pub const FSCK_MAX_FINDINGS: usize = 10_000;

impl FsckReport {
    /// Record a finding, building its message only once we know there is room
    /// for it. The per-block verification loops reach here millions of times on
    /// a corrupt image; formatting a message that will be dropped is pure waste.
    fn add_lazy(
        &mut self,
        limit: usize,
        severity: Severity,
        category: &'static str,
        message: impl FnOnce() -> String,
    ) {
        if self.findings.len() >= limit {
            self.suppressed_findings += 1;
            if severity == Severity::Error || severity == Severity::Critical {
                self.suppressed_errors += 1;
            }
            return;
        }
        self.findings.push(Finding { severity, category, message: message() });
    }

    fn add(&mut self, severity: Severity, category: &'static str, message: String) {
        self.add_lazy(FSCK_MAX_FINDINGS, severity, category, || message);
    }

    /// Append the "and N more" summary. Call once, on the final merged report:
    /// a capped report has to state how much it is not showing, otherwise a
    /// truncated fsck is indistinguishable from a complete one.
    fn seal(&mut self) {
        if self.suppressed_findings == 0 {
            return;
        }
        let severity = if self.suppressed_errors > 0 {
            Severity::Error
        } else {
            Severity::Warning
        };
        self.findings.push(Finding {
            severity,
            category: "truncated",
            message: format!(
                "and {} more finding(s) not shown ({} of them error(s)) — \
                 report capped at {} findings",
                self.suppressed_findings, self.suppressed_errors, FSCK_MAX_FINDINGS),
        });
    }

    /// True if no errors or critical findings.
    pub fn is_clean(&self) -> bool {
        !self.findings.iter().any(|f|
            f.severity == Severity::Error || f.severity == Severity::Critical
        ) && self.data_checksum_errors == 0 && self.root_checksum_errors == 0
            && self.cib_errors == 0 && self.suppressed_errors == 0
    }

    /// Count findings by severity.
    pub fn count(&self, severity: Severity) -> usize {
        self.findings.iter().filter(|f| f.severity == severity).count()
    }

    /// One-line summary for online fsck status reporting.
    pub fn summary(&self) -> String {
        if self.is_clean() {
            "CLEAN".to_string()
        } else {
            let errors = self.count(Severity::Error) + self.count(Severity::Critical);
            let warnings = self.count(Severity::Warning);
            format!("{} error(s), {} warning(s)", errors, warnings)
        }
    }

    /// Merge another report's findings and counters into this one.
    /// Used to combine results from parallel fsck phases.
    fn merge(&mut self, other: FsckReport) {
        self.suppressed_findings += other.suppressed_findings;
        self.suppressed_errors += other.suppressed_errors;
        // The cap has to survive the merge: the parallel phases each build
        // their own report, and concatenating them unbounded would put the
        // memory back exactly where the cap removed it.
        for finding in other.findings {
            let (severity, category) = (finding.severity, finding.category);
            self.add_lazy(FSCK_MAX_FINDINGS, severity, category, || finding.message);
        }
        self.nodes_checked += other.nodes_checked;
        self.inodes_checked += other.inodes_checked;
        self.data_blocks_counted += other.data_blocks_counted;
        self.refcount_mismatches += other.refcount_mismatches;
        self.bitmap_errors += other.bitmap_errors;
        self.snapshot_count += other.snapshot_count;
        // NOT merged. `superblock_ok` is set once, by phase 1, on the report
        // that owns it; every report merged in here comes from a parallel
        // worker that never ran `check_superblock`, so it carries the derived
        // `Default` value of false. AND-ing that in drove the field to false
        // on every image with at least one volume — a perfectly clean
        // filesystem printed "Superblock: ERRORS", and a genuine superblock
        // error was indistinguishable from the noise.
        self.has_omap = self.has_omap || other.has_omap;
        self.reachable_incomplete = self.reachable_incomplete || other.reachable_incomplete;
        self.data_checksum_errors += other.data_checksum_errors;
        self.root_checksum_errors += other.root_checksum_errors;
        self.cib_errors += other.cib_errors;
        self.volume_count += other.volume_count;
        self.volumes_checked += other.volumes_checked;
        self.total_file_extents += other.total_file_extents;
        self.fragmented_file_count += other.fragmented_file_count;
        self.metadata_nodes_verified += other.metadata_nodes_verified;
        self.inode_checksums_verified += other.inode_checksums_verified;
        self.inode_checksums_missing += other.inode_checksums_missing;
    }
}

/// Maximum number of detail lines printed before truncating.
const FSCK_DETAIL_LIMIT: usize = 10;

impl std::fmt::Display for FsckReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let verdict = if self.is_clean() { "CLEAN" } else { "ERRORS DETECTED" };
        let n_errors = self.count(Severity::Error) + self.count(Severity::Critical);
        let n_warnings = self.count(Severity::Warning);

        // ── Header + verdict ──
        writeln!(f, "=== ENGRAM FSCK ===")?;
        writeln!(f)?;
        writeln!(f, "Verdict:             {}", verdict)?;
        if n_errors > 0 {
            writeln!(f, "Errors:              {}", n_errors)?;
        }
        if n_warnings > 0 {
            writeln!(f, "Warnings:            {}", n_warnings)?;
        }
        if self.suppressed_findings > 0 {
            writeln!(f, "Not shown:           {} finding(s) ({} error(s)) — capped at {}",
                self.suppressed_findings, self.suppressed_errors, FSCK_MAX_FINDINGS)?;
        }

        // ── Filesystem summary ──
        writeln!(f)?;
        writeln!(f, "--- Filesystem ---")?;
        writeln!(f, "Superblock:          {}",
            if self.superblock_ok { "OK" } else { "ERRORS" })?;
        writeln!(f, "OMap:                {}",
            if self.has_omap { "present" } else { "none" })?;
        writeln!(f, "Inode tree:          {} inodes, {} btree nodes",
            self.inodes_checked, self.nodes_checked)?;
        writeln!(f, "Data blocks:         {}", self.data_blocks_counted)?;
        if self.retained_blocks > 0 {
            writeln!(f, "Retained (prev ckpt):{}", format!(" {}", self.retained_blocks))?;
        }

        // ── Allocator ──
        writeln!(f)?;
        writeln!(f, "--- Allocator ---")?;
        if self.bitmap_errors == 0 {
            writeln!(f, "Bitmap:              OK")?;
        } else {
            // Count orphans vs use-after-free
            let orphans = self.findings.iter()
                .filter(|fi| fi.category == "bitmap" && fi.message.contains("orphan"))
                .count();
            let uaf = self.findings.iter()
                .filter(|fi| fi.category == "bitmap" && fi.message.contains("use-after-free"))
                .count();
            write!(f, "Bitmap:              ERRORS (")?;
            let mut parts = Vec::new();
            if orphans > 0 { parts.push(format!("{} orphan(s)", orphans)); }
            if uaf > 0 { parts.push(format!("{} use-after-free", uaf)); }
            let other = self.bitmap_errors as usize - orphans - uaf;
            if other > 0 { parts.push(format!("{} other", other)); }
            writeln!(f, "{})", parts.join(", "))?;
        }
        if self.refcount_mismatches == 0 {
            writeln!(f, "Refcounts:           OK")?;
        } else {
            writeln!(f, "Refcounts:           ERRORS ({} mismatch(es))",
                self.refcount_mismatches)?;
        }

        // ── CIB ──
        if self.findings.iter().any(|fi| fi.category == "cib" || fi.category == "cab") || self.cib_errors > 0 {
            writeln!(f)?;
            writeln!(f, "--- CIB (Space Herd) ---")?;
            if self.cib_errors == 0 {
                writeln!(f, "CIB:                 OK")?;
            } else {
                writeln!(f, "CIB:                 ERRORS ({} mismatch(es))", self.cib_errors)?;
            }
        }

        // ── Data Integrity ──
        writeln!(f)?;
        writeln!(f, "--- Data Integrity ---")?;
        writeln!(f, "Metadata checksums:  {} nodes verified (Fletcher-64)",
            self.metadata_nodes_verified)?;
        if self.inode_checksums_verified > 0 || self.inode_checksums_missing > 0 {
            write!(f, "Inode checksums:     {} verified (CRC32C)", self.inode_checksums_verified)?;
            if self.inode_checksums_missing > 0 {
                write!(f, ", {} legacy (no checksum)", self.inode_checksums_missing)?;
            }
            writeln!(f)?;
        }
        if self.data_checksum_errors == 0 && self.root_checksum_errors == 0 {
            writeln!(f, "Data checksums:      OK")?;
        } else {
            if self.data_checksum_errors > 0 {
                writeln!(f, "Data CRC32C errors:  {}", self.data_checksum_errors)?;
            }
            if self.root_checksum_errors > 0 {
                writeln!(f, "Root CRC32C errors:  {}", self.root_checksum_errors)?;
            }
        }

        // ── Snapshots ──
        writeln!(f)?;
        writeln!(f, "--- Snapshots ---")?;
        if self.snapshot_count == 0
            && !self.findings.iter().any(|fi| fi.category == "snapshot")
        {
            writeln!(f, "Catalog:             absent")?;
        } else {
            let snap_errors = self.findings.iter()
                .filter(|fi| fi.category == "snapshot"
                    && (fi.severity == Severity::Error || fi.severity == Severity::Critical))
                .count();
            writeln!(f, "Catalog:             {}",
                if snap_errors == 0 { "OK" } else { "ERRORS" })?;
            if self.snapshot_count > 0 {
                writeln!(f, "Snapshots:           {}", self.snapshot_count)?;
            }
        }

        // ── Volumes ──
        if self.volume_count > 0 {
            writeln!(f)?;
            writeln!(f, "--- Volumes ---")?;
            writeln!(f, "Volumes:             {} found, {} checked",
                self.volume_count, self.volumes_checked)?;
        }

        // ── Fragmentation ──
        if self.total_file_extents > 0 {
            writeln!(f)?;
            writeln!(f, "--- Fragmentation ---")?;
            writeln!(f, "File extents:        {}", self.total_file_extents)?;
            writeln!(f, "Fragmented (>4 ext): {}", self.fragmented_file_count)?;
        }

        // ── Notes (Info + Warning) ──
        let notes: Vec<&Finding> = self.findings.iter()
            .filter(|fi| fi.severity == Severity::Info || fi.severity == Severity::Warning)
            .collect();
        if !notes.is_empty() {
            writeln!(f)?;
            writeln!(f, "--- Notes ---")?;
            for note in &notes {
                let tag = match note.severity {
                    Severity::Info => "Info",
                    Severity::Warning => "Warn",
                    _ => unreachable!(),
                };
                writeln!(f, "[{}] {}: {}", tag, note.category, note.message)?;
            }
        }

        // ── Details (Error + Critical, truncated) ──
        let errors: Vec<&Finding> = self.findings.iter()
            .filter(|fi| fi.severity == Severity::Error || fi.severity == Severity::Critical)
            .collect();
        if !errors.is_empty() {
            writeln!(f)?;
            writeln!(f, "--- Details (first {}) ---", FSCK_DETAIL_LIMIT.min(errors.len()))?;
            for err in errors.iter().take(FSCK_DETAIL_LIMIT) {
                let tag = match err.severity {
                    Severity::Critical => "CRIT",
                    Severity::Error => "Error",
                    _ => unreachable!(),
                };
                writeln!(f, "[{}] {}: {}", tag, err.category, err.message)?;
            }
            if errors.len() > FSCK_DETAIL_LIMIT {
                writeln!(f, "... (+{} more)", errors.len() - FSCK_DETAIL_LIMIT)?;
            }
        }

        writeln!(f)?;
        writeln!(f, "--- Verdict: {} ---", verdict)?;
        Ok(())
    }
}

/// Thread-local accumulation from a single volume's inode tree walk.
/// Used during parallel per-volume verification in `fsck_inner`.
struct VolumeWalkResult {
    report: FsckReport,
    computed_refs: HashMap<BlockAddress, u32>,
    reachable: HashSet<BlockAddress>,
    has_omap: bool,
    /// The volume's name, so an unverified volume is named, not numbered.
    name: String,
    /// The volume's id, so a snapshot of an unverified volume can be skipped
    /// by the same receipt the volume was.
    volume_id: u64,
    /// Whether this volume's trees were walked in full. False means its
    /// blocks never made it into `reachable`, so "used but unreachable"
    /// stops implying orphan for the whole image.
    walked: bool,
    /// True when the walk was SKIPPED because the volume is encrypted and no
    /// unlocked slot holds its key. Every safety consequence of `!walked`
    /// still applies — the difference is severity: an encrypted volume
    /// without its key is unverifiable by design, not an image error, so it
    /// reports as a warning instead of poisoning the verdict of a healthy
    /// image forever.
    locked: bool,
}

// ── Main verification entry point ───────────────────────────────────

/// Run full offline verification on a filesystem image.
///
/// The filesystem must NOT be mounted (or mounted read-only).
/// All checks are read-only — nothing is modified on disk.
pub fn fsck(
    dev: &mut BlockDevice,
    alloc: &Allocator,
    sb: &Superblock,
) -> FsckReport {
    // The allocator keeps the previous checkpoint's blocks alive on purpose;
    // pull it in so its storage is counted as in use rather than orphaned.
    let retained = crate::checkpoint::previous_checkpoint(dev, sb.checkpoint_seq);
    let (report, _computed_refs, _reachable) =
        fsck_inner_with_retained(dev, alloc, sb, retained.as_ref());
    report
}

/// Internal fsck that also returns computed_refs and reachable sets for repair.

/// Blocks a checkpoint's trees still need, that the bitmap already gave away.
///
/// A checkpoint is only recoverable while every block it points at is still
/// allocated. The allocator retains one generation, so the newest checkpoint
/// and the one before it qualify; older slots in the ring are addresses whose
/// storage has been handed to other files. Rolling back to one of those does
/// not restore old data — it builds a tree over whatever lives there now.
/// This is the evidence a rollback needs before it is allowed to run.
///
/// The second half of the pair names every walk that failed while the set
/// was being built. An empty `missing` means recoverable ONLY when the
/// second half is also empty: a walk that failed contributes no referenced
/// blocks at all, so "nothing is missing" would otherwise be asserted of a
/// generation nobody looked at — and rollback would proceed over reused
/// storage with the gate's blessing.
pub fn checkpoint_missing_blocks(
    dev: &BlockDevice,
    sb: &Superblock,
    alloc: &Allocator,
) -> (Vec<BlockAddress>, Vec<String>) {
    let mut blocks: HashSet<BlockAddress> = HashSet::new();
    // The rollback gate must refuse on ANY incomplete walk — a retained
    // generation whose key is absent is as unsafe to roll over as a corrupt
    // one, because the "missing" set it produces is short either way.
    let unwalked = collect_checkpoint_blocks_split(dev, sb, &mut blocks, None).all();
    let mut missing: Vec<BlockAddress> = blocks
        .into_iter()
        .filter(|&b| !alloc.is_used(b).unwrap_or(true))
        .collect();
    missing.sort_unstable();
    (missing, unwalked)
}

/// Every block a checkpoint's trees reference: omap nodes, the physical blocks
/// those map to, the inode tree, and the raw refcount/checksum trees.
///
/// Returns the names of every walk that failed. This set feeds retain/free
/// decisions (fsck's retained generation, the rollback gate), and a walk that
/// fails and is discarded does not contribute fewer blocks — it contributes
/// none, which both callers read as "nothing holds these". Each failure is
/// named so the caller can refuse the decision the short set would have fed;
/// a failed walk's partial nodes are dropped, as in recover_orphans.
/// `container_out`, when given, receives only the CONTAINER half of what this
/// collects. The retained generation holds both halves — the allocator's trees
/// and the catalogs, which are stored in the clear, and the volume's own omap
/// and inode trees, which are ciphertext — and the polarity audit has to tell
/// them apart. Handing it the whole set makes it call every retained volume
/// node a container block that will not read; handing it nothing makes it call
/// every retained container node a leak. Both were observed.
/// The walks a checkpoint sweep could not complete, split by cause.
///
/// `errors` are genuine failures over structures stored in the clear
/// (refcount/checksum/container trees) — a checksum failure there is real
/// corruption. `unverified` are the benign ones the retained legacy mirror
/// introduces in a multi-volume container: the mirror shadows the last
/// committer, and that volume may be encrypted with a key this session did
/// not install, or may have been deleted so the mirror dangles at freed
/// blocks. Reading either yields AES noise, which is not corruption — it is
/// the absence of a key. Both halves leave the retained set short, so the
/// caller sets `reachable_incomplete` regardless; the split only decides
/// whether fsck's verdict says ERROR or unverified.
#[derive(Default)]
struct RetainedUnwalked {
    errors: Vec<String>,
    unverified: Vec<String>,
}

impl RetainedUnwalked {
    /// The union, for callers (the rollback gate) that must refuse on ANY
    /// incomplete walk regardless of cause.
    fn all(&self) -> Vec<String> {
        self.errors.iter().chain(self.unverified.iter()).cloned().collect()
    }
}

fn collect_checkpoint_blocks_split(
    dev: &BlockDevice,
    sb: &Superblock,
    out: &mut HashSet<BlockAddress>,
    mut container_out: Option<&mut HashSet<BlockAddress>>,
) -> RetainedUnwalked {
    let mut unwalked: Vec<String> = Vec::new();
    let mut unverified: Vec<String> = Vec::new();
    macro_rules! container {
        ($nodes:expr) => {
            if let Some(c) = container_out.as_deref_mut() { c.extend($nodes.iter().copied()); }
        };
    }
    for (root, name) in [
        (sb.refcount_tree_root, "refcount"),
        (sb.checksum_tree_root, "checksum"),
    ] {
        if root != 0 && root != BLOCK_ADDR_INVALID {
            let tree = BTree::with_root(root).plain();
            let mut nodes: Vec<BlockAddress> = Vec::new();
            match tree.walk_all(dev, &mut nodes, |_k, _v| Ok(())) {
                Ok(()) => {
                    container!(nodes);
                    out.extend(nodes);
                }
                Err(e) => unwalked.push(format!("{} tree at {}: {}", name, root, e)),
            }
        }
    }

    // Container omap: the volume and snapshot catalogs live behind it, and
    // every catalog update frees its old nodes — which is most of what a
    // one-shot command retires.
    if sb.container_omap_root != 0 && sb.container_omap_root != BLOCK_ADDR_INVALID {
        let cont_tree = BTree::with_root(sb.container_omap_root).plain();
        let mut nodes: Vec<BlockAddress> = Vec::new();
        match cont_tree.walk_all(dev, &mut nodes, |_k, _v| Ok(())) {
            Ok(()) => {
                container!(nodes);
                out.extend(nodes);
            }
            Err(e) => unwalked.push(format!(
                "container omap tree at {}: {}", sb.container_omap_root, e)),
        }
        let cont = ObjectMap::with_root(sb.container_omap_root, sb.container_omap_next_oid).plain();
        let mut mapped: Vec<BlockAddress> = Vec::new();
        if let Err(e) = cont.for_each(dev, |_oid, phys| { mapped.push(phys); true }) {
            unwalked.push(format!(
                "container omap entries at {}: {}", sb.container_omap_root, e));
        }
        container!(mapped);
        out.extend(mapped.iter().copied());

        // Catalog B-tree nodes are OID-addressed through that omap.
        for root in [sb.volume_catalog_root, sb.snapshot_catalog_root] {
            if root == 0 || root == BLOCK_ADDR_INVALID {
                continue;
            }
            let tree = BTree::with_root(root).plain();
            let mut nodes: Vec<BlockAddress> = Vec::new();
            if let Err(e) = tree.walk_all_with_omap(dev, &cont, &mut nodes, |_k, _v| Ok(())) {
                unwalked.push(format!("catalog tree at {}: {}", root, e));
            }
            container!(nodes);
            out.extend(nodes);
        }

        // Every volume and snapshot this checkpoint's catalogs name, each on
        // its own key (t-2148 #5). The legacy mirror below covers only the
        // volume that committed last, so another volume's blocks that only
        // this checkpoint still holds read as orphans (and repair freed them),
        // and the rollback gate approved a checkpoint it had not looked at.
        retained_volumes_and_snapshots(dev, sb, &cont, out, &mut unwalked, &mut unverified);
    }

    if sb.omap_root != 0 && sb.omap_root != BLOCK_ADDR_INVALID {
        // Whose trees do the legacy mirror fields name? They shadow the last
        // volume that committed, and in a mixed container that volume may be
        // plaintext while slot 1 holds an encrypted sibling's key — reading
        // them on the default slot then reports intact nodes as checksum
        // failures, and this whole generation as unwalkable. The owner is
        // findable: the record whose omap_root is this exact address, in
        // THIS checkpoint's catalog.
        let owner = if sb.volume_catalog_root != 0 {
            let cont = crate::fuse_fs::load_container_omap(sb);
            let catalog = crate::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
            catalog.list(dev, &cont).ok()
                .and_then(|vols| vols.into_iter().find(|r| r.omap_root == sb.omap_root))
        } else {
            None
        };

        // In a multi-volume container the legacy mirror is a shadow, not an
        // authority: every volume's own retained trees are walked through the
        // catalog above, and this mirror only re-walks whichever volume last
        // committed. Two of its failures are the ABSENCE OF A KEY, not damage,
        // and reporting them as corruption is the wrong-key-decrypt bug the
        // per-volume walk already guards against:
        //   (a) the mirror's owner is a v2 volume-wide volume whose VEK is not
        //       on slot 1 — this fsck session unlocked a different sibling, so
        //       reading its nodes yields AES noise. Checked by receipt (the
        //       keybag's vek_id names the key without unwrapping it), exactly
        //       as the current-checkpoint walk does.
        //   (b) no current volume owns this omap_root — the mirrored volume was
        //       deleted, so the mirror dangles at freed blocks.
        // Both leave the retained set short, so `reachable_incomplete` is set
        // by the caller either way and orphan freeing stays suspended; the
        // only thing decided here is unverified (a warning) versus a corruption
        // Error on a healthy image. A legacy single-volume image (no catalog)
        // keeps the old authoritative behaviour: a failure there is real.
        let skip: Option<String> = if sb.volume_catalog_root != 0 {
            match &owner {
                None => Some(format!(
                    "retained legacy mirror at {} belongs to no current volume \
                     (deleted); its blocks are unverifiable without its key",
                    sb.omap_root)),
                Some(r) if r.is_volume_wide_encrypted()
                    && r.encryption_mode >= 3
                    && r.keybag_block != 0 =>
                {
                    let held = crate::fuse_fs::read_volume_keybag(
                            dev, r.keybag_block, r.vkb_mirror)
                        .ok()
                        .and_then(|vkb| dev.find_volume_key(
                            &vkb.volume_uuid, &vkb.vek_id));
                    if held != Some(crate::block::KEY_VOLUME_DEFAULT) {
                        Some(format!(
                            "retained trees of volume '{}' — its key is not \
                             installed in this session", r.name))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        } else {
            None
        };

        if let Some(reason) = skip {
            unverified.push(reason);
        } else {
        let legacy_key = owner.as_ref()
            .map(|r| r.key_slot())
            .unwrap_or(crate::block::KEY_VOLUME_DEFAULT);
        let omap_tree = BTree::with_root(sb.omap_root).keyed(legacy_key);
        let mut nodes: Vec<BlockAddress> = Vec::new();
        match omap_tree.walk_all(dev, &mut nodes, |_k, _v| Ok(())) {
            Ok(()) => out.extend(nodes),
            Err(e) => unwalked.push(format!("omap tree at {}: {}", sb.omap_root, e)),
        }
        let om = ObjectMap::with_root(sb.omap_root, sb.next_oid).keyed(legacy_key);
        if let Err(e) = om.for_each(dev, |_oid, phys| { out.insert(phys); true }) {
            unwalked.push(format!("omap entries at {}: {}", sb.omap_root, e));
        }

        // Data blocks of every inode in that generation.
        if sb.volume_root != BLOCK_ADDR_INVALID {
            let inode_tree = BTree::with_root(sb.volume_root).keyed(legacy_key);
            let mut nodes: Vec<BlockAddress> = Vec::new();
            if let Err(e) = inode_tree.walk_all_with_omap(dev, &om, &mut nodes, |_k, value| {
                if let Ok((inode, _ov)) = crate::inode::Inode::from_bytes_ext(value) {
                    if !inode.is_dir() {
                        for ext in &inode.extents {
                            if ext.is_hole() { continue; }
                            match ext.start.checked_add(ext.count) {
                                Some(end) if end <= sb.block_count => {
                                    for b in ext.start..end { out.insert(b); }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Ok(())
            }) {
                unwalked.push(format!("inode tree at {}: {}", sb.volume_root, e));
            }
            out.extend(nodes);
        }
        }
    }
    RetainedUnwalked { errors: unwalked, unverified }
}

/// Whether the key of a v2 volume-wide volume is on the slot walks read. Same
/// receipt check as the current-checkpoint walk: the keybag's vek_id names the
/// key without unwrapping it. Other volumes need no installed key.
fn volume_key_held(dev: &BlockDevice, r: &crate::volume::VolumeRecord) -> bool {
    if !(r.is_volume_wide_encrypted() && r.encryption_mode >= 3 && r.keybag_block != 0) {
        return true;
    }
    crate::fuse_fs::read_volume_keybag(dev, r.keybag_block, r.vkb_mirror).ok()
        .and_then(|vkb| dev.find_volume_key(&vkb.volume_uuid, &vkb.vek_id))
        == Some(crate::block::KEY_VOLUME_DEFAULT)
}

/// Add the blocks of every volume and snapshot in `sb`'s catalogs to `out`,
/// using the same walkers as the current-checkpoint check (omap, inode tree,
/// directory trees, overflow chains). A walk with any Error goes to
/// `unwalked`; a volume or snapshot whose key is missing goes to `unverified`.
/// Either keeps the caller from freeing anything as an orphan.
fn retained_volumes_and_snapshots(
    dev: &BlockDevice,
    sb: &Superblock,
    cont: &ObjectMap,
    out: &mut HashSet<BlockAddress>,
    unwalked: &mut Vec<String>,
    unverified: &mut Vec<String>,
) {
    let first_error = |r: &FsckReport| r.findings.iter()
        .find(|f| matches!(f.severity, Severity::Error | Severity::Critical))
        .map(|f| f.message.clone());
    let mut known: HashMap<u64, crate::block::KeyId> = HashMap::new();
    let mut locked: HashSet<u64> = HashSet::new();

    if sb.volume_catalog_root != 0 && sb.volume_catalog_root != BLOCK_ADDR_INVALID {
        let catalog = crate::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        match catalog.list(dev, cont) {
            Err(e) => unwalked.push(format!("retained volume catalog: {}", e)),
            Ok(vols) => for r in vols {
                known.insert(r.volume_id, r.key_slot());
                if !volume_key_held(dev, &r) {
                    locked.insert(r.volume_id);
                    unverified.push(format!(
                        "retained trees of volume '{}': its key is not installed in \
                         this session", r.name));
                    continue;
                }
                let key = r.key_slot();
                let om = if r.omap_root != 0 && r.omap_root != BLOCK_ADDR_INVALID {
                    let mut nodes: Vec<BlockAddress> = Vec::new();
                    if let Err(e) = BTree::with_root(r.omap_root).keyed(key)
                        .walk_all(dev, &mut nodes, |_k, _v| Ok(()))
                    {
                        unwalked.push(format!("retained omap tree of volume '{}': {}", r.name, e));
                    }
                    out.extend(nodes);
                    let om = ObjectMap::with_root(r.omap_root, r.next_oid).keyed(key);
                    if let Err(e) = om.for_each(dev, |_oid, phys| { out.insert(phys); true }) {
                        unwalked.push(format!("retained omap entries of volume '{}': {}", r.name, e));
                    }
                    Some(om)
                } else {
                    None
                };
                if r.inode_tree_root != BLOCK_ADDR_INVALID {
                    let mut vol_sb = sb.clone();
                    vol_sb.volume_root = r.inode_tree_root;
                    vol_sb.next_inode_id = r.next_inode_id;
                    vol_sb.used_blocks = r.used_blocks;
                    vol_sb.omap_root = r.omap_root;
                    vol_sb.next_oid = r.next_oid;
                    let mut rep = FsckReport::default();
                    let mut refs: HashMap<BlockAddress, u32> = HashMap::new();
                    let mut reach: HashSet<BlockAddress> = HashSet::new();
                    walk_inode_tree(dev, &vol_sb, &mut rep, &mut refs, &mut reach, &om, key);
                    if let Some(m) = first_error(&rep) {
                        unwalked.push(format!("retained volume '{}': {}", r.name, m));
                    }
                    out.extend(reach);
                }
            },
        }
    }

    if sb.snapshot_catalog_root != 0 && sb.snapshot_catalog_root != BLOCK_ADDR_INVALID {
        let mut rep = FsckReport::default();
        let mut refs: HashMap<BlockAddress, u32> = HashMap::new();
        let mut reach: HashSet<BlockAddress> = HashSet::new();
        let mut cnodes: HashSet<BlockAddress> = HashSet::new();
        if check_snapshot_catalog(dev, sb, cont, &mut rep, &mut refs, &mut reach,
            &mut cnodes, &known, &locked)
        {
            unverified.push("retained snapshots: a parent volume's key is missing".into());
        }
        if let Some(m) = first_error(&rep) {
            unwalked.push(format!("retained snapshots: {}", m));
        }
        out.extend(reach);
    }
}

/// `retained` is the previous checkpoint the allocator deliberately keeps
/// readable. Its blocks are in use, not orphans — counting them is what makes
/// "the previous checkpoint is recoverable" true rather than advertised.
pub(crate) fn fsck_inner_with_retained(
    dev: &BlockDevice,
    alloc: &Allocator,
    sb: &Superblock,
    retained: Option<&Superblock>,
) -> (FsckReport, HashMap<BlockAddress, u32>, HashSet<BlockAddress>) {
    let mut report = FsckReport::default();
    // Volumes whose trees could not be fully walked. Non-zero suspends the
    // orphan direction of the bitmap check: their blocks never entered the
    // reachable set, so "used but unreachable" stops meaning anything.
    let mut unverified_volumes: u32 = 0;
    // Volume ids whose key is not installed on slot 1 (encrypted siblings the
    // session did not unlock). A snapshot froze its parent's trees on its
    // parent's slot, so a snapshot of one of these reads as AES noise too —
    // the snapshot walk skips it as unverified rather than branding the image
    // corrupt, the same receipt the per-volume walk applied.
    let mut locked_volume_ids: std::collections::HashSet<u64> = std::collections::HashSet::new();
    // Same meaning for walks outside the per-volume machinery (the retained
    // generation, the container omap, the legacy volume omap): a walk that
    // failed leaves `reachable` short, and "used but unreachable" stops
    // meaning orphan for every block behind it.
    let mut reachable_incomplete = false;

    // Phase 1: validate superblock fields
    check_superblock(sb, &mut report);
    report.superblock_ok = !report.findings.iter().any(|f|
        f.category == "superblock"
            && (f.severity == Severity::Error || f.severity == Severity::Critical)
    );

    // Phase 2: walk inode B-tree, verify structure, collect all blocks
    let mut computed_refs: HashMap<BlockAddress, u32> = HashMap::new();
    let mut reachable: HashSet<BlockAddress> = HashSet::new();
    // The container half of the reachable set, kept apart because the polarity
    // audit needs to know which side of the line each block is on.
    let mut container_nodes: HashSet<BlockAddress> = HashSet::new();

    // Fixed metadata blocks are always reachable
    // Fixed metadata blocks — entire checkpoint ring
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
    // The retained previous generation: its trees are deliberately kept alive
    // so a torn newest checkpoint costs one interval instead of the image.
    // Walking it here is what stops fsck from calling that retention leakage
    // (and stops --repair from freeing the very thing it protects).
    if let Some(prev) = retained {
        let mut prev_blocks: HashSet<BlockAddress> = HashSet::new();
        let mut prev_container: HashSet<BlockAddress> = HashSet::new();
        let unwalked =
            collect_checkpoint_blocks_split(dev, prev, &mut prev_blocks, Some(&mut prev_container));
        // A retained generation that could not be walked in full contributes
        // a short reachable set, and every block it still holds reads as an
        // orphan — the exact set --repair then frees. Either way the flag
        // suppresses the orphan direction of the bitmap check, whose premise
        // (reachable is complete) no longer holds, so no live block is freed.
        //
        // But WHY the walk fell short decides the verdict. A genuine failure
        // over cleartext structures is corruption (Error). A retained volume
        // encrypted with a key this session did not install — or one deleted
        // out from under a dangling legacy mirror — is UNVERIFIED, not damaged:
        // an offline fsck with the wrong sibling's passphrase (or none) used to
        // brand a perfectly healthy multi-vault image ERRORS DETECTED, exit 1,
        // with `--repair` then refusing forever and no passphrase able to clear
        // it. That is a warning, and the image is clean.
        if !unwalked.errors.is_empty() {
            report.add(Severity::Error, "retained", format!(
                "retained checkpoint could not be walked in full ({}); the blocks \
                 it holds cannot be told from orphans", unwalked.errors.join("; ")));
            reachable_incomplete = true;
        }
        if !unwalked.unverified.is_empty() {
            report.add(Severity::Warning, "unverified", format!(
                "retained checkpoint partially unverified ({}); orphan detection \
                 stays suspended, but this is a missing key, not damage",
                unwalked.unverified.join("; ")));
            reachable_incomplete = true;
        }
        // Retention is best-effort: a one-shot CLI command commits with the
        // releasing variant, which frees the previous generation on purpose
        // (nothing would ever release it otherwise). Counting a deliberately
        // released block as reachable turns that into a phantom
        // use-after-free, so only the part that is still allocated counts.
        prev_blocks.retain(|&b| alloc.is_used(b).unwrap_or(false));
        report.retained_blocks = prev_blocks.len() as u64;
        if std::env::var("ENGRAM_DEBUG_RETAIN").is_ok() {
            let mut v: Vec<_> = prev_blocks.iter().copied().collect();
            v.sort_unstable();
            eprintln!("retained blocks: {:?}", v);
        }
        // The retained generation is container metadata too — the previous
        // checkpoint's own roots and their nodes. Adding it to `reachable`
        // without adding it here made the polarity audit accuse those blocks
        // of leaking, on most ordinary mount/write/unmount cycles: the report
        // said Bitmap OK, Refcounts OK, zero orphans, and then flagged blocks
        // it had just counted as legitimately retained.
        container_nodes.extend(prev_container);
        reachable.extend(prev_blocks);
    }

    // CAB blocks (CIB address blocks for >2TB)
    for i in 0..sb.cab_block_count {
        reachable.insert(sb.cab_start + i);
    }

    // Walk refcount B-tree (if present) to include its nodes in reachable set.
    if sb.refcount_tree_root != 0 && sb.refcount_tree_root != BLOCK_ADDR_INVALID {
        let rc_tree = BTree::with_root(sb.refcount_tree_root).plain();
        let mut rc_nodes: Vec<BlockAddress> = Vec::new();
        let walk_result = rc_tree.walk_all(dev, &mut rc_nodes, |_k, _v| Ok(()));
        for addr in &rc_nodes {
            reachable.insert(*addr);
            container_nodes.insert(*addr);
        }
        report.nodes_checked += rc_nodes.len() as u64;
        report.metadata_nodes_verified += rc_nodes.len() as u64;
        if let Err(e) = walk_result {
            report.add(Severity::Error, "refcount_btree",
                format!("refcount B-tree walk failed: {}", e));
        }
    }

    // Walk the data-checksum B-tree so its nodes count as reachable.
    // fsck symmetry: every block category the allocator can own must be
    // counted here, or it shows up as a bitmap orphan.
    if sb.checksum_tree_root != 0 && sb.checksum_tree_root != BLOCK_ADDR_INVALID {
        let cs_tree = BTree::with_root(sb.checksum_tree_root).plain();
        let mut cs_nodes: Vec<BlockAddress> = Vec::new();
        let walk_result = cs_tree.walk_all(dev, &mut cs_nodes, |_k, _v| Ok(()));
        for addr in &cs_nodes {
            reachable.insert(*addr);
            container_nodes.insert(*addr);
        }
        report.nodes_checked += cs_nodes.len() as u64;
        report.metadata_nodes_verified += cs_nodes.len() as u64;
        if let Err(e) = walk_result {
            report.add(Severity::Error, "checksum_btree",
                format!("checksum B-tree walk failed: {}", e));
        }
    }

    // Known volume IDs for snapshot validation.
    // volume_id -> the slot that volume's trees live on, so the snapshot
    // accounting below can read each snapshot with its parent's key instead
    // of whatever slot 1 holds.
    let mut known_volume_ids: HashMap<u64, crate::block::KeyId> = HashMap::new();

    // Construct container omap (shared by volume catalog + snapshot catalog).
    let container_omap = if sb.container_omap_root != 0
        && sb.container_omap_root != BLOCK_ADDR_INVALID
    {
        ObjectMap::with_root(sb.container_omap_root, sb.container_omap_next_oid).plain()
    } else {
        ObjectMap::new(crate::omap::OID_FIRST)
    };

    // Walk container omap tree nodes as reachable.
    if sb.container_omap_root != 0 && sb.container_omap_root != BLOCK_ADDR_INVALID {
        let co_tree = BTree::with_root(sb.container_omap_root).plain();
        let mut co_nodes: Vec<BlockAddress> = Vec::new();
        let walk_result = co_tree.walk_all(dev, &mut co_nodes, |_k, _v| Ok(()));
        for addr in &co_nodes {
            reachable.insert(*addr);
            container_nodes.insert(*addr);
            *computed_refs.entry(*addr).or_insert(0) += 1;
        }
        report.nodes_checked += co_nodes.len() as u64;
        report.metadata_nodes_verified += co_nodes.len() as u64;
        if let Err(e) = walk_result {
            report.add(Severity::Error, "container_omap",
                format!("container omap tree walk failed: {}", e));
        }
        // Also mark physical targets of container omap entries.
        let mut co_phys: Vec<BlockAddress> = Vec::new();
        if let Err(e) = container_omap.for_each(dev, |_oid, phys| { co_phys.push(phys); true }) {
            // The catalogs live behind these mappings; targets the walk never
            // reached look unreferenced, and "unreachable" is what the orphan
            // direction frees. The category is one the repair gate refuses on.
            report.add(Severity::Error, "container_omap",
                format!("container omap entry walk failed: {}", e));
            reachable_incomplete = true;
        }
        for addr in co_phys { reachable.insert(addr); }
    }

    // Keybag blocks pinned by the volume records (v1 `keybag_block`; v2 adds
    // `vkb_mirror`). Filled during the catalog walk, applied right after it
    // together with the blocks the CKB chain locates.
    let mut keybag_pins: HashSet<BlockAddress> = HashSet::new();

    // Multi-volume mode: walk volume catalog + each volume's omap and inode tree.
    if sb.volume_catalog_root != 0 && sb.volume_catalog_root != BLOCK_ADDR_INVALID {
        use crate::volume::VolumeCatalog;

        let cat = VolumeCatalog::with_root(sb.volume_catalog_root);

        // Walk catalog B-tree nodes.
        let cat_nodes = cat.walk_nodes(dev, &container_omap);
        match cat_nodes {
            Ok(nodes) => {
                for addr in &nodes {
                    reachable.insert(*addr);
                    container_nodes.insert(*addr);
                    *computed_refs.entry(*addr).or_insert(0) += 1;
                }
                report.nodes_checked += nodes.len() as u64;
                report.metadata_nodes_verified += nodes.len() as u64;
            }
            Err(e) => {
                report.add(Severity::Error, "volume_catalog",
                    format!("volume catalog tree walk failed: {}", e));
            }
        }

        // List all volumes and prepare work items for parallel walk.
        match cat.list(dev, &container_omap) {
            Ok(volumes) => {
                report.volume_count = volumes.len() as u64;

                // Pre-process: collect keybag blocks and known_volume_ids (serial,
                // needs &mut reachable/computed_refs which aren't Sync). The pins
                // are applied after the catalog walk, together with the CKB
                // chain's own blocks.
                for vol_rec in &volumes {
                    known_volume_ids.insert(vol_rec.volume_id, vol_rec.key_slot());
                    if vol_rec.encrypted {
                        for kb in [vol_rec.keybag_block, vol_rec.vkb_mirror] {
                            if kb != 0 && kb != BLOCK_ADDR_INVALID {
                                keybag_pins.insert(kb);
                            }
                        }
                    }
                }

                // ── PARALLEL ZONE 1 ─────────────────────────────────
                // Per-volume inode tree walks run in parallel (par_iter).
                // Phases 5, 5b, 6 run concurrently alongside via rayon::scope.
                let phase56_report = Mutex::new(FsckReport::default());

                let volume_results: Vec<VolumeWalkResult> = rayon::scope(|s| {
                    // Spawn phases 5 + 5b + 6 on a background thread.
                    s.spawn(|_| {
                        let mut pr = FsckReport::default();
                        // Phase 5: CIB
                        if sb.cib_start != 0 && sb.cib_block_count > 0 {
                            check_cib(dev, alloc, sb, &mut pr);
                        }
                        // Phase 5b: CAB
                        if sb.cab_start != 0 && sb.cab_block_count > 0 {
                            check_cab(dev, sb, &mut pr);
                        }
                        // Phase 6: root CRC32C
                        {
                            let mut scrub_stub = ScrubReport::default();
                            verify_root_crc32c(dev, sb, &mut scrub_stub);
                            pr.root_checksum_errors = scrub_stub.root_checksum_errors;
                            if scrub_stub.root_checksum_errors > 0 {
                                pr.add(Severity::Error, "root_checksum",
                                    format!("{} root node double-checksum error(s)",
                                        scrub_stub.root_checksum_errors));
                            }
                        }
                        *phase56_report.lock().unwrap() = pr;
                    });

                    // Per-volume walks in parallel.
                    volumes.into_par_iter().map(|vol_rec| {
                        let mut vr = VolumeWalkResult {
                            report: FsckReport::default(),
                            computed_refs: HashMap::new(),
                            reachable: HashSet::new(),
                            has_omap: false,
                            name: vol_rec.name.clone(),
                            volume_id: vol_rec.volume_id,
                            walked: true,
                            locked: false,
                        };

                        // A v2 volume-wide volume is only walkable with ITS
                        // key on the slot the walk reads — slot 1, the only
                        // one an fsck session fills. Checked by receipt: the
                        // keybag's vek_id names the key without unwrapping
                        // it. Walking anyway reads AES output and reports a
                        // healthy volume as fletcher64 corruption; skipping
                        // says what is actually true.
                        if vol_rec.is_volume_wide_encrypted()
                            && vol_rec.encryption_mode >= 3
                            && vol_rec.keybag_block != 0
                        {
                            let held = crate::fuse_fs::read_volume_keybag(
                                    dev, vol_rec.keybag_block, vol_rec.vkb_mirror)
                                .ok()
                                .and_then(|vkb| dev.find_volume_key(
                                    &vkb.volume_uuid, &vkb.vek_id));
                            if held != Some(crate::block::KEY_VOLUME_DEFAULT) {
                                vr.walked = false;
                                vr.locked = true;
                                return vr;
                            }
                        }

                        // Walk this volume's omap B-tree.
                        let vol_has_omap = vol_rec.omap_root != 0
                            && vol_rec.omap_root != BLOCK_ADDR_INVALID;
                        vr.has_omap = vol_has_omap;
                        let vol_omap: Option<ObjectMap> = if vol_has_omap {
                            let omap_tree = BTree::with_root(vol_rec.omap_root)
                                .keyed(vol_rec.key_slot());
                            let mut omap_nodes: Vec<BlockAddress> = Vec::new();
                            let walk_result = omap_tree.walk_all(dev, &mut omap_nodes,
                                |_k, _v| Ok(()));
                            for addr in &omap_nodes {
                                vr.reachable.insert(*addr);
                                *vr.computed_refs.entry(*addr).or_insert(0) += 1;
                            }
                            vr.report.nodes_checked += omap_nodes.len() as u64;
                            vr.report.metadata_nodes_verified += omap_nodes.len() as u64;
                            if let Err(e) = walk_result {
                                vr.report.add(Severity::Error, "omap",
                                    format!("omap walk for volume '{}' failed: {}",
                                        vol_rec.name, e));
                            }
                            let om = ObjectMap::with_root(
                                vol_rec.omap_root, vol_rec.next_oid)
                                .keyed(vol_rec.key_slot());
                            let mut omap_phys: Vec<BlockAddress> = Vec::new();
                            // An Error finding here also marks the volume
                            // unverified below (vr.walked), which suspends the
                            // orphan direction for the whole image — the
                            // mappings this walk missed are exactly the blocks
                            // that would read as orphans.
                            if let Err(e) = om.for_each(dev, |_oid, phys| {
                                omap_phys.push(phys); true
                            }) {
                                vr.report.add(Severity::Error, "omap",
                                    format!("omap entry walk for volume '{}' failed: {}",
                                        vol_rec.name, e));
                            }
                            for addr in omap_phys { vr.reachable.insert(addr); }
                            Some(om)
                        } else {
                            None
                        };

                        // Walk this volume's inode tree.
                        if vol_rec.inode_tree_root != BLOCK_ADDR_INVALID {
                            let mut vol_sb = sb.clone();
                            vol_sb.volume_root = vol_rec.inode_tree_root;
                            vol_sb.next_inode_id = vol_rec.next_inode_id;
                            vol_sb.used_blocks = vol_rec.used_blocks;
                            vol_sb.omap_root = vol_rec.omap_root;
                            vol_sb.next_oid = vol_rec.next_oid;
                            walk_inode_tree(dev, &vol_sb, &mut vr.report,
                                &mut vr.computed_refs, &mut vr.reachable, &vol_omap,
                                vol_rec.key_slot());
                        }
                        vr.report.volumes_checked += 1;
                        // Any error inside THIS volume's isolated report means
                        // its subtree may be partial — a locked volume fails
                        // its first omap read, but a half-torn one fails
                        // somewhere in the middle, and both leave blocks the
                        // walk never saw. Conservative on purpose: freeing
                        // wants certainty, reporting only wants names.
                        vr.walked = !vr.report.findings.iter().any(|f|
                            matches!(f.severity, Severity::Error | Severity::Critical));
                        vr
                    }).collect()
                });

                // Serial merge of per-volume results.
                //
                // Two invariants ride the merge. First: a block may appear in
                // at most ONE volume's reachable set — the refcount tree is
                // container-level and would happily count cross-volume
                // sharing, but under per-volume keys a shared block is
                // undecryptable by one of its owners, and the restore paths
                // refuse to create one. Address-based, so it needs no key.
                // Second: a volume that did not walk clean is named as
                // unverified, and the orphan direction of the bitmap check is
                // suppressed for the whole image — its blocks never entered
                // `reachable`, so "unreachable" stops meaning "orphan".
                let mut first_owner: HashMap<BlockAddress, String> = HashMap::new();
                for vr in volume_results {
                    report.has_omap = report.has_omap || vr.has_omap;
                    if !vr.walked {
                        if vr.locked {
                            locked_volume_ids.insert(vr.volume_id);
                            report.add(Severity::Warning, "unverified", format!(
                                "volume '{}' is encrypted and no key for it was \
                                 supplied; skipped (unverified) — orphan detection \
                                 is suspended", vr.name));
                        } else {
                            report.add(Severity::Error, "unverified", format!(
                                "volume '{}' could not be fully walked; its blocks are \
                                 not verified and orphan detection is suspended", vr.name));
                        }
                        unverified_volumes += 1;
                    }
                    for addr in &vr.reachable {
                        if let Some(other) = first_owner.get(addr) {
                            if *other != vr.name {
                                report.add(Severity::Critical, "cross_volume", format!(
                                    "block {} is reachable from both volume '{}' and \
                                     volume '{}' — blocks may not be shared across \
                                     volumes", addr, other, vr.name));
                            }
                        } else {
                            first_owner.insert(*addr, vr.name.clone());
                        }
                    }
                    report.merge(vr.report);
                    for (addr, rc) in vr.computed_refs {
                        *computed_refs.entry(addr).or_insert(0) += rc;
                    }
                    reachable.extend(vr.reachable);
                }
                drop(first_owner);

                // Merge phase 5/5b/6 results.
                report.merge(phase56_report.into_inner().unwrap());

                verify_no_directory_cycles(dev, sb, &mut report);
                let _ = recompute_volume_usage(dev, sb, &mut report);
            }
            Err(e) => {
                report.add(Severity::Error, "volume_catalog",
                    format!("failed to list volumes: {}", e));
            }
        }

        // Note: Legacy omap/inode tree fields in the superblock mirror the
        // most recently mounted volume. They are already covered by the per-volume
        // walks above — no additional omap walk needed to avoid double-counting.
    } else {
        // Legacy single-volume mode: walk omap + inode tree from superblock fields.
        known_volume_ids.insert(1, crate::block::KEY_VOLUME_DEFAULT);
        let has_omap = sb.omap_root != 0 && sb.omap_root != BLOCK_ADDR_INVALID;
        report.has_omap = has_omap;
        let mut omap: Option<ObjectMap> = None;

        if has_omap {
            let omap_tree = BTree::with_root(sb.omap_root);
            let mut omap_nodes: Vec<BlockAddress> = Vec::new();
            let walk_result = omap_tree.walk_all(dev, &mut omap_nodes, |_k, _v| Ok(()));
            for addr in &omap_nodes {
                reachable.insert(*addr);
                *computed_refs.entry(*addr).or_insert(0) += 1;
            }
            report.nodes_checked += omap_nodes.len() as u64;
            report.metadata_nodes_verified += omap_nodes.len() as u64;
            if let Err(e) = walk_result {
                report.add(Severity::Error, "omap",
                    format!("omap tree walk failed: {}", e));
            }
            omap = Some(ObjectMap::with_root(sb.omap_root, sb.next_oid));
            let omap_ref = omap.as_ref().unwrap();
            let mut omap_phys_addrs: Vec<BlockAddress> = Vec::new();
            // The legacy branch has no per-volume walked tracking, so the
            // suppression the multi-volume merge gets from vr.walked is done
            // by hand: a failed entry walk leaves reachable short, and every
            // block behind it would read as an orphan.
            if let Err(e) = omap_ref.for_each(dev, |_oid, phys| { omap_phys_addrs.push(phys); true }) {
                report.add(Severity::Error, "omap",
                    format!("omap entry walk failed: {}", e));
                reachable_incomplete = true;
            }
            for addr in omap_phys_addrs { reachable.insert(addr); }
        }

        if sb.volume_root != BLOCK_ADDR_INVALID {
            walk_inode_tree(dev, sb, &mut report, &mut computed_refs, &mut reachable, &omap,
                crate::block::KEY_VOLUME_DEFAULT);
        }

        // Phases 5, 5b, 6 still run (serially in legacy mode, but benefit from Zone 2).
        if sb.cib_start != 0 && sb.cib_block_count > 0 {
            check_cib(dev, alloc, sb, &mut report);
        }
        if sb.cab_start != 0 && sb.cab_block_count > 0 {
            check_cab(dev, sb, &mut report);
        }
        {
            let mut scrub_stub = ScrubReport::default();
            verify_root_crc32c(dev, sb, &mut scrub_stub);
            report.root_checksum_errors = scrub_stub.root_checksum_errors;
            if scrub_stub.root_checksum_errors > 0 {
                report.add(Severity::Error, "root_checksum",
                    format!("{} root node double-checksum error(s)",
                        scrub_stub.root_checksum_errors));
            }
        }
    }

    // Apply the keybag pins, extended with every block the CKB chain
    // locates — the second, independent route to the same blocks, so pinning
    // never depends on either structure alone parsing (FINDING 4).
    //
    // A v2 record's keybag_block IS its VKB primary, and the CKB collector
    // returns it too — hence the set: each block must be counted exactly
    // once, or a double count reads as a stored-vs-computed refcount
    // mismatch (rc 1 vs 2).
    keybag_pins.extend(crate::checkpoint::collect_keybag_blocks(dev, sb));
    for kb in keybag_pins {
        reachable.insert(kb);
        *computed_refs.entry(kb).or_insert(0) += 1;
    }

    // Phase 2b: verify snapshot catalog (if present).
    // Must run after volume walks: needs known_volume_ids + merged refs.
    if sb.snapshot_catalog_root != 0
        && sb.snapshot_catalog_root != BLOCK_ADDR_INVALID
    {
        let snap_unverified = check_snapshot_catalog(
            dev, sb, &container_omap, &mut report, &mut computed_refs, &mut reachable,
            &mut container_nodes, &known_volume_ids, &locked_volume_ids);
        if snap_unverified {
            // A snapshot skipped or unwalkable for a missing key leaves
            // reachable short, the same as the volume it froze; keep the
            // orphan direction suspended so --repair frees nothing it holds.
            reachable_incomplete = true;
        }
    }

    // Every block is either container metadata, stored in the clear, or volume
    // data that must not be. Which one is a property of the owner, and it used
    // to be decided from ambient key state instead — see H22.
    //
    // The complete reachable set goes along, so a plaintext block that
    // nothing reaches is told apart from a live volume block in the clear
    // (t-2156). Only a complete set: with a walk short, "unreached" proves
    // nothing, and every such block is still judged a volume block.
    let complete = !(unverified_volumes > 0 || reachable_incomplete);
    audit_block_polarity(dev, sb, alloc, &container_nodes,
        if complete { Some(&reachable) } else { None }, &mut report);

    // The CKB locator in the superblock is how the keybag blocks are found
    // and pinned; its CRC is refreshed by every commit (FINDING 5).
    audit_container_keybag(dev, sb, &mut report);

    // ── PARALLEL ZONE 2 ─────────────────────────────────────────────
    // Phase 3 (refcounts) and Phase 4 (bitmap, chunked) run in parallel.
    let (refcount_report, bitmap_report) = rayon::join(
        || {
            let mut r = FsckReport::default();
            check_refcounts(alloc, sb, &computed_refs, &mut r);
            r
        },
        || check_bitmap_parallel(alloc, sb, &reachable,
            unverified_volumes > 0 || reachable_incomplete),
    );
    report.merge(refcount_report);
    report.merge(bitmap_report);
    // The same condition that suspended the orphan direction above, recorded
    // so `--repair` refuses on it directly rather than inferring it from
    // finding severity — a key-absent volume is a warning but leaves the
    // reachable set exactly as short as a corrupt one.
    report.reachable_incomplete = unverified_volumes > 0 || reachable_incomplete;

    // Fragmentation summary (informational).
    if report.fragmented_file_count > 0 {
        report.add(Severity::Info, "fragmentation",
            format!("{} file(s) with >4 extents (consider defrag)", report.fragmented_file_count));
    }

    // Last thing before handing the report out: every merge is in, so this is
    // the only point where the suppressed totals are final.
    report.seal();

    (report, computed_refs, reachable)
}

// ── Phase 1: Superblock validation ──────────────────────────────────

fn check_superblock(sb: &Superblock, report: &mut FsckReport) {
    if sb.block_count == 0 {
        report.add(Severity::Critical, "superblock", "block_count is zero".into());
    }
    if sb.bitmap_block_count == 0 {
        report.add(Severity::Critical, "superblock", "bitmap_block_count is zero".into());
    }
    // refcount_block_count may be 0 in v2 (B-tree refcounts instead of flat table).
    // Only warn if both flat table and B-tree are absent.
    if sb.refcount_block_count == 0
        && (sb.refcount_tree_root == 0 || sb.refcount_tree_root == BLOCK_ADDR_INVALID)
    {
        // This is fine for a fresh filesystem with no shared blocks.
        // No critical error — the B-tree may simply be empty.
    }
    if sb.bitmap_start >= sb.block_count {
        report.add(Severity::Critical, "superblock",
            format!("bitmap_start {} >= block_count {}", sb.bitmap_start, sb.block_count));
    }
    if sb.refcount_start >= sb.block_count {
        report.add(Severity::Critical, "superblock",
            format!("refcount_start {} >= block_count {}", sb.refcount_start, sb.block_count));
    }
    if sb.used_blocks > sb.block_count {
        report.add(Severity::Error, "superblock",
            format!("used_blocks {} > block_count {}", sb.used_blocks, sb.block_count));
    }
}

// ── Phase 2: Inode B-tree walk ──────────────────────────────────────

fn walk_inode_tree(
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut FsckReport,
    computed_refs: &mut HashMap<BlockAddress, u32>,
    reachable: &mut HashSet<BlockAddress>,
    omap: &Option<ObjectMap>,
    vol_key: crate::block::KeyId,
) {
    let inode_tree = BTree::with_root(sb.volume_root).keyed(vol_key);

    // Pass 1: collect all B-tree node addresses + raw inode data
    let mut node_blocks: Vec<BlockAddress> = Vec::new();
    let mut inode_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();

    let walk_result = if let Some(ref om) = omap {
        // Virtual tree: resolve OIDs through omap, collect physical addresses
        inode_tree.walk_all_with_omap(dev, om, &mut node_blocks, |key, value| {
            inode_entries.push((key.to_vec(), value.to_vec()));
            Ok(())
        })
    } else {
        // Physical tree: direct block addresses
        inode_tree.walk_all(dev, &mut node_blocks, |key, value| {
            inode_entries.push((key.to_vec(), value.to_vec()));
            Ok(())
        })
    };

    report.nodes_checked = node_blocks.len() as u64;
    for addr in &node_blocks {
        reachable.insert(*addr);
        *computed_refs.entry(*addr).or_insert(0) += 1;
    }

    if let Err(e) = walk_result {
        report.add(Severity::Critical, "btree",
            format!("inode tree walk failed: {}", e));
        return;
    }

    // Pass 2: verify each inode (can use dev freely now)
    for (key, value) in &inode_entries {
        let _ = verify_inode_entry(key, value, dev, sb, report, computed_refs, reachable, omap, vol_key);
    }
}

fn verify_inode_entry(
    key: &[u8],
    value: &[u8],
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut FsckReport,
    computed_refs: &mut HashMap<BlockAddress, u32>,
    reachable: &mut HashSet<BlockAddress>,
    omap: &Option<ObjectMap>,
    vol_key: crate::block::KeyId,
) -> Result<(), crate::btree::BTreeError> {
    // Parse inode ID from key
    if key.len() < 8 {
        report.add(Severity::Error, "inode", format!("key too short: {} bytes", key.len()));
        return Ok(());
    }
    let inode_id = u64::from_le_bytes(key[..8].try_into().unwrap());

    // Verify per-inode CRC32C checksum (v4 format) before parsing.
    match crate::inode::verify_inode_crc(value) {
        Ok(true) => { report.inode_checksums_verified += 1; }
        Ok(false) => { report.inode_checksums_missing += 1; }
        Err(e) => {
            report.add(Severity::Error, "inode",
                format!("inode {} CRC32C failed: {}", inode_id, e));
            // Continue parsing — from_bytes_ext will also fail, but we still count it.
        }
    }

    // Parse inode
    let (inode, overflow_addr) = match Inode::from_bytes_ext(value) {
        Ok(r) => r,
        Err(e) => {
            report.add(Severity::Error, "inode",
                format!("inode {} parse failed: {}", inode_id, e));
            return Ok(());
        }
    };
    report.inodes_checked += 1;

    // Validate inode fields
    if inode.id != inode_id {
        report.add(Severity::Error, "inode",
            format!("inode key {} != stored id {}", inode_id, inode.id));
    }

    match inode.inode_type {
        InodeType::File | InodeType::Symlink => {
            // Track fragmentation metrics for files.
            if inode.inode_type == InodeType::File {
                let extent_count = inode.extents.len() as u64;
                report.total_file_extents += extent_count;
                if extent_count > 4 {
                    report.fragmented_file_count += 1;
                }
            }
            if inode.is_compressed() {
                verify_compressed_file(&inode, overflow_addr, dev, sb, report, computed_refs, reachable, omap, vol_key);
            } else {
                verify_file_extents(&inode, overflow_addr, dev, sb, report, computed_refs, reachable, vol_key);
            }
        }
        InodeType::Directory => {
            verify_directory(&inode, dev, sb, report, computed_refs, reachable, omap, vol_key);
        }
    }

    // All inode types can have xattrs
    verify_xattrs(&inode, dev, sb, report, computed_refs, reachable, omap, vol_key);

    // Verify per-file encryption metadata consistency.
    verify_encrypted_inode(&inode, dev, report, omap, vol_key);

    // Verify sparse flag ↔ hole extent consistency.
    verify_sparse_flag(&inode, report);

    Ok(())
}

/// Verify per-file encryption metadata on an inode.
///
/// If the encrypted flag is set, the inode must have a valid `"engram.fek_id"`
/// xattr of exactly 16 bytes. If the flag is not set, the xattr should not exist.
/// No VEK is needed — this checks structural consistency only.
fn verify_encrypted_inode(
    inode: &Inode,
    dev: &BlockDevice,
    report: &mut FsckReport,
    omap: &Option<ObjectMap>,
    vol_key: crate::block::KeyId,
) {
    use crate::crypto::{FEK_XATTR_NAME, FEK_ID_SIZE};
    use crate::xattr::XattrStore;

    let has_fek_xattr = if inode.xattr_tree_root != 0 {
        let store = XattrStore::with_root(inode.xattr_tree_root).keyed(vol_key);
        let result = if let Some(omap) = omap {
            store.get_with_omap(dev, omap, FEK_XATTR_NAME)
        } else {
            store.get(dev, FEK_XATTR_NAME)
        };
        match result {
            Ok(Some(ref v)) if v.len() == FEK_ID_SIZE => true,
            Ok(Some(ref v)) => {
                report.add(Severity::Error, "encrypted",
                    format!("inode {} has {} xattr with wrong size {} (expected {})",
                        inode.id, FEK_XATTR_NAME, v.len(), FEK_ID_SIZE));
                false
            }
            Ok(None) => false,
            Err(_) => false,
        }
    } else {
        false
    };

    if inode.is_encrypted() && !has_fek_xattr {
        report.add(Severity::Error, "encrypted",
            format!("inode {} has encrypted flag but missing {} xattr",
                inode.id, FEK_XATTR_NAME));
    }
    if !inode.is_encrypted() && has_fek_xattr {
        report.add(Severity::Warning, "encrypted",
            format!("inode {} has {} xattr but encrypted flag not set",
                inode.id, FEK_XATTR_NAME));
    }
}

/// Verify sparse flag consistency on a file inode.
///
/// If the sparse flag is set, the inode must have at least one hole extent.
/// If the inode has hole extents, the sparse flag must be set.
fn verify_sparse_flag(inode: &Inode, report: &mut FsckReport) {
    use crate::inode::InodeType;
    if inode.inode_type != InodeType::File { return; }

    let has_holes = inode.has_holes();
    let flag_set = inode.is_sparse();

    if flag_set && !has_holes {
        report.add(Severity::Warning, "sparse",
            format!("inode {} has SPARSE flag set but no hole extents", inode.id));
    }
    if !flag_set && has_holes {
        report.add(Severity::Error, "sparse",
            format!("inode {} has hole extents but SPARSE flag not set", inode.id));
    }
}

/// How many of an extent's blocks actually lie inside the container, reporting
/// an overrun once.
///
/// `count` is an unvalidated u64 straight off the disk. Iterating it before
/// checking means a single corrupt extent claiming 2^44 blocks makes fsck spin
/// for hours allocating one heap-backed Finding per out-of-range block, until
/// the process is killed. The extent is one defect and reads as one finding;
/// the in-bounds prefix is still accounted for, so refcount and bitmap
/// verification see exactly what they saw before.
fn extent_in_bounds(
    ext: &crate::inode::Extent,
    sb: &Superblock,
    inode_id: u64,
    category: &'static str,
    report: &mut FsckReport,
) -> u64 {
    let usable = sb.block_count.saturating_sub(ext.start).min(ext.count);
    if usable < ext.count {
        report.add(Severity::Critical, category,
            format!("inode {} extent {}+{} out of bounds (max {}), {} block(s) unaccounted",
                inode_id, ext.start, ext.count, sb.block_count, ext.count - usable));
    }
    usable
}

fn verify_file_extents(
    inode: &Inode,
    overflow_addr: Option<BlockAddress>,
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut FsckReport,
    computed_refs: &mut HashMap<BlockAddress, u32>,
    reachable: &mut HashSet<BlockAddress>,
    vol_key: crate::block::KeyId,
) {
    // Data blocks carry no CRC32C footer — those 4 bytes are file content.
    // Integrity for plain data now rests on metadata checksums and, for
    // compressed files, the per-chunk CRC32C.

    // Inline extents
    for ext in &inode.extents {
        if ext.is_hole() { continue; } // Sparse gap: no physical block
        let in_bounds = extent_in_bounds(ext, sb, inode.id, "extent", report);
        for b in 0..in_bounds {
            let addr = ext.start + b;
            *computed_refs.entry(addr).or_insert(0) += 1;
            reachable.insert(addr);
            report.data_blocks_counted += 1;
        }
    }

    // Overflow chain
    if let Some(ov_addr) = overflow_addr {
        if ov_addr != 0 && ov_addr != BLOCK_ADDR_INVALID {
            match collect_overflow_blocks(dev, ov_addr, vol_key) {
                Ok((chain_blocks, extents)) => {
                    for cb in chain_blocks {
                        reachable.insert(cb);
                        *computed_refs.entry(cb).or_insert(0) += 1;
                    }
                    for ext in extents {
                        if ext.is_hole() { continue; }
                        let in_bounds = extent_in_bounds(
                            &ext, sb, inode.id, "overflow-extent", report);
                        for b in 0..in_bounds {
                            let addr = ext.start + b;
                            *computed_refs.entry(addr).or_insert(0) += 1;
                            reachable.insert(addr);
                            report.data_blocks_counted += 1;
                        }
                    }
                }
                Err(e) => {
                    report.add(Severity::Error, "overflow",
                        format!("inode {} overflow chain at {}: {}", inode.id, ov_addr, e));
                }
            }
        }
    }
}

/// Validate a compressed file's block table and physical blocks.
///
/// For compressed files, the inode's extents point to physical blocks that
/// hold compressed data. This function:
/// 1. Still walks inline+overflow extents for refcount/reachability (same as uncompressed)
/// 2. Loads and validates the compression block table from the xattr tree
/// 3. Verifies chunk count, physical addresses, and reports compression ratio
fn verify_compressed_file(
    inode: &Inode,
    overflow_addr: Option<BlockAddress>,
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut FsckReport,
    computed_refs: &mut HashMap<BlockAddress, u32>,
    reachable: &mut HashSet<BlockAddress>,
    omap: &Option<ObjectMap>,
    vol_key: crate::block::KeyId,
) {
    // Step 1: Walk extents for refcount/reachability (same as uncompressed).
    verify_file_extents(inode, overflow_addr, dev, sb, report, computed_refs, reachable, vol_key);

    // Step 2: Load and validate the compression block table.
    if inode.xattr_tree_root == 0 {
        report.add(Severity::Error, "compress",
            format!("inode {} is compressed but has no xattr tree", inode.id));
        return;
    }

    let xattr_data = if let Some(ref om) = omap {
        let store = XattrStore::with_root(inode.xattr_tree_root).keyed(vol_key);
        match store.get_with_omap(dev, om, COMPRESSION_XATTR_NAME) {
            Ok(v) => v,
            Err(e) => {
                report.add(Severity::Error, "compress",
                    format!("inode {} failed to load compression xattr: {}", inode.id, e));
                return;
            }
        }
    } else {
        let store = XattrStore::with_root(inode.xattr_tree_root).keyed(vol_key);
        match store.get(dev, COMPRESSION_XATTR_NAME) {
            Ok(v) => v,
            Err(e) => {
                report.add(Severity::Error, "compress",
                    format!("inode {} failed to load compression xattr: {}", inode.id, e));
                return;
            }
        }
    };

    let xattr_data = match xattr_data {
        Some(data) => data,
        None => {
            report.add(Severity::Error, "compress",
                format!("inode {} is compressed but missing '{}' xattr",
                    inode.id, COMPRESSION_XATTR_NAME));
            return;
        }
    };

    // Parse block table
    let table = match block_table_from_bytes(&xattr_data) {
        Ok(t) => t,
        Err(e) => {
            report.add(Severity::Error, "compress",
                format!("inode {} has malformed block table: {}", inode.id, e));
            return;
        }
    };

    // Validate algorithm
    if table.header.algo != ALGO_ZSTD {
        report.add(Severity::Error, "compress",
            format!("inode {} has unknown compression algorithm {}", inode.id, table.header.algo));
    }

    // Validate chunk count matches expected
    let exp_chunks = expected_chunk_count(table.header.uncompressed_size);
    if table.header.chunk_count != exp_chunks {
        report.add(Severity::Error, "compress",
            format!("inode {} chunk count {} doesn't match expected {} for size {}",
                inode.id, table.header.chunk_count, exp_chunks, table.header.uncompressed_size));
    }

    // Validate uncompressed_size matches inode.size
    if table.header.uncompressed_size != inode.size {
        report.add(Severity::Warning, "compress",
            format!("inode {} block table uncompressed_size {} != inode.size {}",
                inode.id, table.header.uncompressed_size, inode.size));
    }

    // Validate each chunk entry
    let mut total_compressed_bytes: u64 = 0;
    for (ci, entry) in table.chunks.iter().enumerate() {
        let num_blocks = blocks_needed(entry.compressed_size as u64);

        if entry.compressed_size == 0 {
            report.add(Severity::Error, "compress",
                format!("inode {} chunk {} has compressed_size 0", inode.id, ci));
            continue;
        }

        // Verify physical blocks are in bounds. Checked as a span rather than
        // per block: a chunk with a corrupt physical_start is one defect, and
        // per-block findings put a u32-sized block count worth of them in the
        // report.
        let end = entry.physical_start.saturating_add(num_blocks);
        if end > sb.block_count {
            report.add(Severity::Error, "compress",
                format!("inode {} chunk {} blocks {}..{} out of bounds (max {})",
                    inode.id, ci, entry.physical_start, end, sb.block_count));
        }

        total_compressed_bytes += entry.compressed_size as u64;
    }

    // Info: report compression ratio
    if inode.size > 0 && total_compressed_bytes > 0 {
        let ratio = inode.size as f64 / total_compressed_bytes as f64;
        report.add(Severity::Info, "compress",
            format!("inode {} compressed: {} → {} bytes ({:.1}x ratio)",
                inode.id, inode.size, total_compressed_bytes, ratio));
    }
}

/// Recompute each volume's `used_blocks` from what it actually reaches.
///
/// The counter was maintained by hand at two places — a write that filled a
/// hole, and a release that took a refcount to zero — so copy-on-write
/// relocations, B-tree nodes and extent-overflow blocks never moved it, and the
/// delete paths that bypass `Volume::release_block` never moved it back. It
/// drifted, and quota is enforced against it, so the end state is a volume that
/// refuses writes with the container half empty. fsck only ever checked that it
/// was below the container size, which is a bound loose enough to catch nothing.
///
/// Returns the drift per volume so `--repair` can correct it.
fn recompute_volume_usage(
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut FsckReport,
) -> Vec<(String, u64, u64)> {
    use crate::volume::{Volume, VolumeCatalog, VolumeRecord};

    let names: Vec<String> = if sb.volume_catalog_root != 0 {
        let container_omap = crate::fuse_fs::load_container_omap(sb);
        let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        match catalog.list(dev, &container_omap) {
            Ok(v) => { let v: Vec<VolumeRecord> = v; v.into_iter().map(|r| r.name).collect() }
            Err(_) => return Vec::new(),
        }
    } else {
        vec!["root".to_string()]
    };

    let mut drift = Vec::new();
    for name in names {
        let Ok((record, omap)) = crate::fuse_fs::load_volume(dev, sb, &name, false) else { continue };
        let vol = Volume::open_versioned(record.clone(), sb.sampling_factor);

        // Data blocks only, which is what `used_blocks` is maintained to mean:
        // it moves when a write fills a hole and when a release frees one.
        // Counting the volume's metadata here as well would report a drift on
        // every healthy image, and a check that fires when nothing is wrong is
        // how the one real drift gets ignored.
        let mut blocks: HashSet<BlockAddress> = HashSet::new();
        let collect = |dev: &BlockDevice, root: BlockAddress, omap: &crate::omap::ObjectMap,
                           blocks: &mut HashSet<BlockAddress>| -> bool {
            let inode_tree = BTree::with_root_versioned(root);
            let mut nodes = Vec::new();
            inode_tree.walk_all_with_omap(dev, omap, &mut nodes, |_k, value| {
                let Ok((mut inode, overflow)) = Inode::from_bytes_ext(value) else { return Ok(()) };
                if inode.inode_type == InodeType::Directory { return Ok(()) }
                // A file past MAX_INLINE_EXTENTS parses with an empty extent
                // list and its blocks in an overflow chain. Counting only what
                // the inode record carries scored the largest files on the
                // volume as occupying nothing.
                if let Some(addr) = overflow {
                    match crate::inode::read_extent_overflow(dev, addr, vol.key_id()) {
                        Ok(exts) => inode.extents = exts,
                        Err(e) => return Err(crate::btree::BTreeError::Format(e)),
                    }
                }
                for e in &inode.extents {
                    if e.is_hole() { continue }
                    for b in 0..e.count { blocks.insert(e.start + b); }
                }
                Ok(())
            }).is_ok()
        };

        // A partial walk would undercount and turn a healthy volume into a
        // reported drift, so say nothing rather than something wrong.
        if !collect(dev, record.inode_tree_root, &omap, &mut blocks) { continue }

        // Blocks a snapshot pins are still charged to the volume: releasing a
        // block only decrements `used_blocks` when its refcount reaches zero,
        // so deleting a file a snapshot holds frees no quota — which is the
        // policy, since the space is genuinely still occupied. Counting the
        // live tree alone reported every such volume as having drifted, and
        // `repair_volume_usage` stood ready to write that undercount in.
        let mut partial = false;
        if sb.snapshot_catalog_root != 0 && sb.snapshot_catalog_root != BLOCK_ADDR_INVALID {
            let container_omap = crate::fuse_fs::load_container_omap(sb);
            let catalog = crate::snapshot::SnapshotCatalog::with_root(sb.snapshot_catalog_root);
            if let Ok(snaps) = catalog.list(dev, &container_omap) {
                for snap in snaps {
                    let owner = if snap.volume_id == 0 { 1 } else { snap.volume_id };
                    if owner != record.volume_id { continue }
                    let snap_omap = crate::omap::ObjectMap::with_root(snap.omap_root, snap.next_oid);
                    if !collect(dev, snap.volume_root, &snap_omap, &mut blocks) {
                        partial = true;
                        break;
                    }
                }
            } else {
                partial = true;
            }
        }
        if partial { continue }

        let actual = blocks.len() as u64;
        if actual != record.used_blocks {
            report.add(Severity::Error, "volume", format!(
                "volume '{}' reports {} data blocks used but holds {} — the \
                 counter quota is enforced against has drifted by {}",
                name, record.used_blocks, actual,
                (actual as i64) - (record.used_blocks as i64)));
            drift.push((name, record.used_blocks, actual));
        }
        let _ = vol;
    }
    drift
}

/// Report directories that are their own ancestors.
///
/// A cycle makes a path that never ends — root/a/b/a/b/… — so `find`, `rm -r`
/// and any backup run until they are killed. Nothing detected it, so the
/// filesystem carrying one was reported CLEAN. The receive path refuses to
/// create one now; this is for an image that already has one, whether from an
/// older binary or from direct damage to a directory tree.
fn verify_no_directory_cycles(
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut FsckReport,
) {
    use crate::volume::{Volume, VolumeCatalog, VolumeRecord};

    let names: Vec<String> = if sb.volume_catalog_root != 0 {
        let container_omap = crate::fuse_fs::load_container_omap(sb);
        let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        match catalog.list(dev, &container_omap) {
            Ok(v) => { let v: Vec<VolumeRecord> = v; v.into_iter().map(|r| r.name).collect() }
            Err(_) => return,
        }
    } else {
        vec!["root".to_string()]
    };

    for name in names {
        let Ok((record, omap)) = crate::fuse_fs::load_volume(dev, sb, &name, false) else { continue };
        let vol = Volume::open_versioned(record, sb.sampling_factor);

        // Walk down from the root, remembering the directories on the current
        // path. Meeting one of them again is the definition of a cycle.
        let mut stack: Vec<(crate::inode::InodeId, Vec<crate::inode::InodeId>)> =
            vec![(crate::inode::ROOT_INODE, Vec::new())];
        let mut visited: HashSet<crate::inode::InodeId> = HashSet::new();

        while let Some((dir, path)) = stack.pop() {
            if !visited.insert(dir) {
                continue;
            }
            let Ok((entries, _)) = vol.list_dir_entries_tolerant_with_omap(dev, &omap, dir)
                else { continue };
            for e in entries {
                if e.entry_type != InodeType::Directory {
                    continue;
                }
                if e.inode_id == dir || path.contains(&e.inode_id) {
                    report.add(Severity::Error, "directory", format!(
                        "directory inode {} is its own ancestor (entry '{}' in inode {}): \
                         the path through it never ends",
                        e.inode_id, e.name, dir));
                    continue;
                }
                let mut next = path.clone();
                next.push(dir);
                stack.push((e.inode_id, next));
            }
        }
    }
}

fn verify_directory(
    inode: &Inode,
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut FsckReport,
    computed_refs: &mut HashMap<BlockAddress, u32>,
    reachable: &mut HashSet<BlockAddress>,
    omap: &Option<ObjectMap>,
    vol_key: crate::block::KeyId,
) {
    if let Some(ext) = inode.extents.first() {
        let dir_root = ext.start;
        if dir_root == BLOCK_ADDR_INVALID {
            if inode.size > 0 {
                report.add(Severity::Error, "directory",
                    format!("inode {} has invalid dir tree root {}", inode.id, dir_root));
            }
            return;
        }

        // With omap: dir_root is an OID, validate via omap lookup range check
        // Without omap: dir_root is a physical address, validate against block_count
        if omap.is_none() && dir_root >= sb.block_count {
            if inode.size > 0 {
                report.add(Severity::Error, "directory",
                    format!("inode {} has invalid dir tree root {}", inode.id, dir_root));
            }
            return;
        }

        let dir_tree = BTree::with_root(dir_root).keyed(vol_key);
        let mut dir_node_blocks: Vec<BlockAddress> = Vec::new();
        let mut entry_count = 0u64;

        let walk_result = if let Some(ref om) = omap {
            dir_tree.walk_all_with_omap(dev, om, &mut dir_node_blocks, |_k, _v| {
                entry_count += 1;
                Ok(())
            })
        } else {
            dir_tree.walk_all(dev, &mut dir_node_blocks, |_k, _v| {
                entry_count += 1;
                Ok(())
            })
        };

        for addr in &dir_node_blocks {
            reachable.insert(*addr);
            *computed_refs.entry(*addr).or_insert(0) += 1;
            report.nodes_checked += 1;
            report.metadata_nodes_verified += 1;
        }

        if let Err(e) = walk_result {
            report.add(Severity::Error, "directory",
                format!("inode {} dir tree walk failed: {}", inode.id, e));
        }
    }
}

fn verify_xattrs(
    inode: &Inode,
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut FsckReport,
    computed_refs: &mut HashMap<BlockAddress, u32>,
    reachable: &mut HashSet<BlockAddress>,
    omap: &Option<ObjectMap>,
    vol_key: crate::block::KeyId,
) {
    if inode.xattr_tree_root == 0 {
        return;
    }

    let xattr_root = inode.xattr_tree_root;

    // Validate root address
    if omap.is_none() && xattr_root >= sb.block_count {
        report.add(Severity::Error, "xattr",
            format!("inode {} has invalid xattr tree root {}", inode.id, xattr_root));
        return;
    }

    let xattr_tree = BTree::with_root(xattr_root).keyed(vol_key);
    let mut node_blocks: Vec<BlockAddress> = Vec::new();
    let mut attr_count = 0u64;

    let walk_result = if let Some(ref om) = omap {
        xattr_tree.walk_all_with_omap(dev, om, &mut node_blocks, |_k, _v| {
            attr_count += 1;
            Ok(())
        })
    } else {
        xattr_tree.walk_all(dev, &mut node_blocks, |_k, _v| {
            attr_count += 1;
            Ok(())
        })
    };

    for addr in &node_blocks {
        reachable.insert(*addr);
        *computed_refs.entry(*addr).or_insert(0) += 1;
        report.nodes_checked += 1;
        report.metadata_nodes_verified += 1;
    }

    if let Err(e) = walk_result {
        report.add(Severity::Error, "xattr",
            format!("inode {} xattr tree walk failed: {}", inode.id, e));
    }
}

// ── Phase 3: Refcount verification ──────────────────────────────────

fn check_refcounts(
    alloc: &Allocator,
    sb: &Superblock,
    computed_refs: &HashMap<BlockAddress, u32>,
    report: &mut FsckReport,
) {
    // For every block with computed_refs, verify against on-disk refcount.
    // A rolled-back refcount table mismatches on every block at once, so the
    // findings are capped while `refcount_mismatches` keeps the true total.
    for (&addr, &expected_rc) in computed_refs {
        match alloc.refcount(addr) {
            Ok(actual_rc) => {
                if actual_rc != expected_rc {
                    report.add_lazy(FSCK_MAX_FINDINGS, Severity::Error, "refcount", ||
                        format!("block {}: on-disk rc={}, computed rc={}", addr, actual_rc, expected_rc));
                    report.refcount_mismatches += 1;
                }
            }
            Err(e) => {
                report.add_lazy(FSCK_MAX_FINDINGS, Severity::Error, "refcount", ||
                    format!("block {}: cannot read refcount: {}", addr, e));
                report.refcount_mismatches += 1;
            }
        }
    }

    // Check for blocks with on-disk refcount > 0 but not in computed set
    // (only data blocks, not metadata/infrastructure blocks)
    let data_start = sb.refcount_start + sb.refcount_block_count;
    for addr in data_start..sb.block_count {
        if computed_refs.contains_key(&addr) {
            continue;
        }
        if let Ok(rc) = alloc.refcount(addr) {
            if rc > 1 {
                // refcount=1 for metadata nodes is normal (not in computed_refs for data)
                // but rc > 1 without computed references is suspicious
                report.add_lazy(FSCK_MAX_FINDINGS, Severity::Warning, "refcount", ||
                    format!("block {}: on-disk rc={} but no data extent references it", addr, rc));
            }
        }
    }
}

// ── Phase 4: Bitmap verification ────────────────────────────────────

/// Parallel bitmap verification — partitions block range into 8192-block chunks
/// processed via `par_iter`, each producing a thread-local `FsckReport`.
fn check_bitmap_parallel(
    alloc: &Allocator,
    sb: &Superblock,
    reachable: &HashSet<BlockAddress>,
    reachable_incomplete: bool,
) -> FsckReport {
    const CHUNK: u64 = 8192;
    let chunks = (sb.block_count + CHUNK - 1) / CHUNK;
    // Every chunk report exists at once before the merge, so a per-report cap
    // alone would still scale with the device: a rolled-back bitmap disagrees
    // on every block of every chunk. Splitting one global budget across the
    // chunks bounds the peak, and spreads the retained examples over the whole
    // image instead of exhausting them on the first few chunks.
    let quota = (FSCK_MAX_FINDINGS / (chunks.max(1) as usize)).max(1);
    let partials: Vec<FsckReport> = (0..chunks).into_par_iter().map(|i| {
        let start = i * CHUNK;
        let end = (start + CHUNK).min(sb.block_count);
        let mut r = FsckReport::default();
        for addr in start..end {
            let used = match alloc.is_used(addr) {
                Ok(u) => u,
                Err(e) => {
                    r.add_lazy(quota, Severity::Error, "bitmap", ||
                        format!("block {}: cannot read bitmap: {}", addr, e));
                    r.bitmap_errors += 1;
                    continue;
                }
            };
            if used && !reachable.contains(&addr) {
                // Only meaningful when every volume walked: an unverified
                // volume's blocks are all "unreachable" and none of them are
                // orphans. The use-after-free direction below stays live —
                // `reachable` is an under-approximation, so anything IN it is
                // known reachable regardless.
                if !reachable_incomplete {
                    r.add_lazy(quota, Severity::Error, "bitmap", ||
                        format!("block {}: allocated in bitmap but unreachable (orphan)", addr));
                    r.bitmap_errors += 1;
                }
            } else if !used && reachable.contains(&addr) {
                r.add_lazy(quota, Severity::Critical, "bitmap", ||
                    format!("block {}: reachable but NOT allocated in bitmap (use-after-free)", addr));
                r.bitmap_errors += 1;
            }
        }
        r
    }).collect();
    let mut merged = FsckReport::default();
    for r in partials { merged.merge(r); }
    merged
}

// ── Phase 5: CIB verification ───────────────────────────────────────

/// Verify CIB (Chunk Information Block) consistency.
///
/// For each chunk, verify that the stored free_count matches
/// the actual number of free bits in the corresponding bitmap region.
fn check_cib(
    dev: &BlockDevice,
    alloc: &Allocator,
    sb: &Superblock,
    report: &mut FsckReport,
) {
    use crate::spaceherd::SpaceHerd;

    let spaceherd = match SpaceHerd::load(dev, sb.cib_start, sb.block_count) {
        Ok(sh) => sh,
        Err(e) => {
            report.add(Severity::Error, "cib",
                format!("failed to load CIB: {}", e));
            report.cib_errors += 1;
            return;
        }
    };

    for (i, chunk) in spaceherd.chunks().iter().enumerate() {
        // Compute actual free count from bitmap
        let chunk_start = chunk.addr;
        let chunk_blocks = chunk.block_count as u64;
        let chunk_end = (chunk_start + chunk_blocks).min(sb.block_count);

        let mut actual_free = 0u64;
        for addr in chunk_start..chunk_end {
            match alloc.is_used(addr) {
                Ok(used) => {
                    if !used {
                        actual_free += 1;
                    }
                }
                Err(_) => continue,
            }
        }

        if actual_free != chunk.free_count as u64 {
            report.add(Severity::Error, "cib",
                format!("chunk {}: CIB free_count={}, bitmap actual={}", i, chunk.free_count, actual_free));
            report.cib_errors += 1;
        }

        // Verify chunk address is consistent
        let expected_addr = (i as u64) * CHUNK_SIZE;
        if chunk.addr != expected_addr {
            report.add(Severity::Error, "cib",
                format!("chunk {}: addr={}, expected={}", i, chunk.addr, expected_addr));
            report.cib_errors += 1;
        }
    }

    if report.cib_errors == 0 {
        report.add(Severity::Info, "cib",
            format!("{} chunk(s) verified OK", spaceherd.len()));
    }
}

/// Verify CAB (CIB Address Block) consistency.
///
/// For each CAB entry, verify that the CIB block address is within the
/// CIB region and that the total_free summary matches the sum of
/// free_counts from the corresponding CIB chunks.
fn check_cab(
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut FsckReport,
) {
    use crate::spaceherd::{SpaceHerd, CabEntry, CAB_ENTRY_SIZE, ENTRIES_PER_CAB_BLOCK, ENTRIES_PER_CIB_BLOCK};
    use crate::block::BLOCK_SIZE;

    // Load SpaceHerd (CIB) to cross-reference chunk free_counts.
    let spaceherd = match SpaceHerd::load(dev, sb.cib_start, sb.block_count) {
        Ok(sh) => sh,
        Err(e) => {
            report.add(Severity::Error, "cab",
                format!("cannot validate CAB: CIB load failed: {}", e));
            report.cib_errors += 1;
            return;
        }
    };

    // Read CAB blocks from disk and parse entries.
    let mut cab_entries: Vec<CabEntry> = Vec::new();
    let total_cib = sb.cib_block_count;
    let mut remaining = total_cib;

    for bi in 0..sb.cab_block_count {
        let addr = sb.cab_start + bi;
        let mut block = crate::block::zero_block();
        // CAB blocks are container metadata, stored in the clear. Reading
        // them through the volume-class reader decrypts them on an encrypted
        // image and reports an intact chunk-address block as corrupt.
        if let Err(e) = dev.read_block_plain(addr, &mut block) {
            report.add(Severity::Error, "cab",
                format!("CAB block {} read failed: {}", addr, e));
            report.cib_errors += 1;
            return;
        }
        // Verify Fletcher-64 checksum.
        let stored = u64::from_le_bytes(block[BLOCK_SIZE-8..BLOCK_SIZE].try_into().unwrap());
        let computed = crate::checksum::fletcher64(&block[..BLOCK_SIZE-8]);
        if stored != computed {
            report.add(Severity::Error, "cab",
                format!("CAB block {}: Fletcher-64 mismatch (stored={:#x}, computed={:#x})",
                    addr, stored, computed));
            report.cib_errors += 1;
            return;
        }

        let entries_in_block = remaining.min(ENTRIES_PER_CAB_BLOCK as u64);
        for ei in 0..entries_in_block as usize {
            let offset = ei * CAB_ENTRY_SIZE;
            match CabEntry::from_bytes(&block[offset..offset + CAB_ENTRY_SIZE]) {
                Ok(entry) => cab_entries.push(entry),
                Err(e) => {
                    report.add(Severity::Error, "cab",
                        format!("CAB entry parse error at block {} offset {}: {}", addr, offset, e));
                    report.cib_errors += 1;
                    return;
                }
            }
        }
        remaining -= entries_in_block;
    }

    // Validate each CAB entry.
    let chunks = spaceherd.chunks();
    let entries_per_cib = ENTRIES_PER_CIB_BLOCK;
    let mut errors = 0u64;

    for (i, entry) in cab_entries.iter().enumerate() {
        // Check CIB block address is within CIB region.
        let expected_cib_addr = sb.cib_start + i as u64;
        if entry.cib_block_addr != expected_cib_addr {
            report.add(Severity::Error, "cab",
                format!("CAB entry {}: cib_block_addr={}, expected={}",
                    i, entry.cib_block_addr, expected_cib_addr));
            errors += 1;
        }

        // Compute expected total_free from chunks in this CIB block.
        let chunk_start = i * entries_per_cib;
        let chunk_end = ((i + 1) * entries_per_cib).min(chunks.len());
        let actual_total_free: u64 = if chunk_start < chunks.len() {
            chunks[chunk_start..chunk_end].iter()
                .map(|c| c.free_count as u64)
                .sum()
        } else {
            0
        };

        if entry.total_free != actual_total_free {
            report.add(Severity::Error, "cab",
                format!("CAB entry {}: total_free={}, actual sum={}",
                    i, entry.total_free, actual_total_free));
            errors += 1;
        }
    }

    report.cib_errors += errors;

    if errors == 0 {
        report.add(Severity::Info, "cab",
            format!("{} CAB entry/entries verified OK", cab_entries.len()));
    }
}

// ── Phase 2b: Snapshot catalog verification ────────────────────────

fn check_snapshot_catalog(
    dev: &BlockDevice,
    sb: &Superblock,
    container_omap: &ObjectMap,
    report: &mut FsckReport,
    computed_refs: &mut HashMap<BlockAddress, u32>,
    reachable: &mut HashSet<BlockAddress>,
    container_nodes: &mut HashSet<BlockAddress>,
    known_volume_ids: &HashMap<u64, crate::block::KeyId>,
    locked_volume_ids: &HashSet<u64>,
) -> bool {
    use crate::snapshot::SnapshotRecord;
    use crate::inode::{Inode, InodeType, collect_overflow_blocks};

    // Set when a snapshot could not be verified for want of a key — its parent
    // volume is locked or gone. The caller suspends orphan detection, the same
    // as for a locked volume: the snapshot's blocks never entered `reachable`.
    let mut any_unverified = false;

    // Through the catalog, so this walk reads it in the class the catalog
    // declares — and tolerates an older image that holds it in the other one.
    let cat_tree = crate::snapshot::SnapshotCatalog::with_root(sb.snapshot_catalog_root)
        .into_tree();
    let mut cat_nodes: Vec<BlockAddress> = Vec::new();
    let mut snap_records: Vec<SnapshotRecord> = Vec::new();

    let walk_result = cat_tree.walk_all_with_omap(dev, container_omap, &mut cat_nodes, |_k, v| {
        match SnapshotRecord::from_bytes(v) {
            Ok(rec) => snap_records.push(rec),
            Err(e) => {
                report.add(Severity::Error, "snapshot",
                    format!("malformed snapshot record: {}", e));
            }
        }
        Ok(())
    });
    if let Err(e) = walk_result {
        report.add(Severity::Error, "snapshot",
            format!("snapshot catalog tree walk failed: {}", e));
        return any_unverified;
    }
    for addr in &cat_nodes {
        reachable.insert(*addr);
        container_nodes.insert(*addr);
    }
    report.nodes_checked += cat_nodes.len() as u64;
    report.metadata_nodes_verified += cat_nodes.len() as u64;

    report.snapshot_count = snap_records.len() as u64;
    report.add(Severity::Info, "snapshot",
        format!("{} snapshot(s) in catalog", snap_records.len()));

    // For each snapshot, verify its omap root is valid and mark blocks reachable.
    // Also track data block references in computed_refs so that refcount
    // verification accounts for snapshot-held references.
    for rec in &snap_records {
        // Validate volume_id references an existing volume.
        if !known_volume_ids.contains_key(&rec.volume_id) {
            report.add(Severity::Warning, "snapshot",
                format!("snapshot '{}': volume_id {} does not match any known volume",
                        rec.name, rec.volume_id));
        }

        if rec.omap_root == 0 || rec.omap_root == BLOCK_ADDR_INVALID {
            report.add(Severity::Warning, "snapshot",
                format!("snapshot '{}': invalid omap_root {}", rec.name, rec.omap_root));
            continue;
        }

        // A snapshot froze its parent volume's trees on the parent's slot. If
        // that parent is an encrypted sibling whose key this session did not
        // install, the snapshot reads as AES noise for the same reason the
        // volume did — a missing key, not damage. The per-volume walk already
        // named the volume unverified and suspended orphan detection; walking
        // its snapshot anyway would re-report the identical wrong-key decrypt
        // as fletcher64 corruption and flip a healthy image to ERRORS. Skip it
        // with the same warning instead.
        if locked_volume_ids.contains(&rec.volume_id) {
            any_unverified = true;
            report.add(Severity::Warning, "unverified", format!(
                "snapshot '{}' froze volume {}, whose key is not installed; \
                 skipped (unverified)", rec.name, rec.volume_id));
            continue;
        }

        // A snapshot's trees froze its parent volume's, so they live on the
        // parent's slot. Reading a plaintext volume's auto-snapshot through
        // an encrypted sibling's key reported every one of its nodes as a
        // fletcher64 mismatch, dropped its blocks from the count, and the
        // refcount comparison then flagged the whole image.
        let snap_key = known_volume_ids.get(&rec.volume_id).copied()
            .unwrap_or(crate::block::KEY_VOLUME_DEFAULT);

        // If the parent volume is GONE (deleted out from under the snapshot),
        // its key is unknowable. A plaintext orphan still walks on the default
        // slot and is counted; but if the walk FAILS we cannot tell a missing
        // key from real damage, and asserting corruption on data we cannot
        // prove we are reading is the wrong-key-decrypt bug again. Such a
        // failure is unverified, not an Error. A known, keyed parent keeps the
        // Error severity — there a fletcher64 mismatch is genuine corruption.
        let parent_key_unknown = !known_volume_ids.contains_key(&rec.volume_id);
        let (snap_sev, snap_cat) = if parent_key_unknown {
            (Severity::Warning, "unverified")
        } else {
            (Severity::Error, "snapshot")
        };

        // Walk snapshot's omap B-tree
        let snap_omap_tree = BTree::with_root(rec.omap_root).keyed(snap_key);
        let mut snap_omap_nodes: Vec<BlockAddress> = Vec::new();
        match snap_omap_tree.walk_all(dev, &mut snap_omap_nodes, |_k, _v| Ok(())) {
            Ok(()) => {
                for addr in &snap_omap_nodes {
                    reachable.insert(*addr);
                    *computed_refs.entry(*addr).or_insert(0) += 1;
                }
            }
            Err(e) => {
                if parent_key_unknown { any_unverified = true; }
                report.add(snap_sev, snap_cat,
                    format!("snapshot '{}': omap tree walk failed: {}", rec.name, e));
                continue;
            }
        }

        // Walk snapshot's omap entries
        let snap_omap = ObjectMap::with_root(rec.omap_root, rec.next_oid).keyed(snap_key);
        let mut snap_phys: Vec<BlockAddress> = Vec::new();
        // Same rule as the inode walk below: a discarded failure does not
        // report fewer held blocks, it reports none — and "snapshot" is a
        // category the repair gate refuses to free against.
        if let Err(e) = snap_omap.for_each(dev, |_oid, phys| {
            snap_phys.push(phys);
            true
        }) {
            if parent_key_unknown { any_unverified = true; }
            report.add(snap_sev, snap_cat, format!(
                "snapshot '{}' omap entry walk failed, so the blocks it maps \
                 cannot be counted: {}", rec.name, e));
        }
        for addr in &snap_phys {
            reachable.insert(*addr);
            // NOT added to computed_refs: same blocks as snap inode tree walk.
        }

        // Walk snapshot's inode tree for data blocks + node addresses
        if rec.volume_root != BLOCK_ADDR_INVALID {
            let snap_inode_tree = BTree::with_root(rec.volume_root).keyed(snap_key);
            let mut snap_dir_roots: Vec<BlockAddress> = Vec::new();
            let mut snap_xattr_roots: Vec<BlockAddress> = Vec::new();
            let mut snap_overflow: Vec<BlockAddress> = Vec::new();
            let mut snap_data_addrs: Vec<BlockAddress> = Vec::new();
            let mut snap_inode_nodes: Vec<BlockAddress> = Vec::new();
            // Records the walk reached but could not parse: their blocks are
            // held by the snapshot and cannot be counted (t-2148 #3).
            let mut snap_bad_inodes: u64 = 0;

            // Reported, not discarded. Everything this walk reaches is a block
            // a live snapshot holds, and a walk that fails silently does not
            // report fewer of them — it reports none, which downstream reads
            // as "unreferenced". The sibling omap walk above already says so
            // out loud; this one did not.
            let snap_inode_walk = snap_inode_tree.walk_all_with_omap(dev, &snap_omap, &mut snap_inode_nodes, |_key, value| {
                if let Ok((inode, ov_addr)) = Inode::from_bytes_ext(value) {
                    match inode.inode_type {
                        InodeType::File | InodeType::Symlink => {
                            for ext in &inode.extents {
                                if ext.is_hole() { continue; }
                                for b in 0..ext.count {
                                    let addr = ext.start + b;
                                    reachable.insert(addr);
                                    snap_data_addrs.push(addr);
                                }
                            }
                        }
                        InodeType::Directory => {
                            if let Some(ext) = inode.extents.first() {
                                if ext.start != BLOCK_ADDR_INVALID {
                                    snap_dir_roots.push(ext.start);
                                }
                            }
                        }
                    }
                    if inode.xattr_tree_root != 0 {
                        snap_xattr_roots.push(inode.xattr_tree_root);
                    }
                    if let Some(addr) = ov_addr {
                        if addr != 0 { snap_overflow.push(addr); }
                    }
                } else {
                    snap_bad_inodes += 1;
                }
                Ok(())
            });
            if let Err(e) = snap_inode_walk {
                if parent_key_unknown { any_unverified = true; }
                report.add(snap_sev, snap_cat, format!(
                    "snapshot '{}' inode tree walk failed, so the blocks it holds \
                     cannot be counted: {}", rec.name, e));
            }
            if snap_bad_inodes > 0 {
                if parent_key_unknown { any_unverified = true; }
                report.add(snap_sev, snap_cat, format!(
                    "snapshot '{}': {} inode record(s) could not be parsed, so the \
                     blocks they hold cannot be counted", rec.name, snap_bad_inodes));
            }

            // Track snapshot inode tree nodes in computed_refs
            for addr in &snap_inode_nodes {
                reachable.insert(*addr);
                *computed_refs.entry(*addr).or_insert(0) += 1;
            }

            // Track snapshot data block refs in computed_refs
            for addr in &snap_data_addrs {
                *computed_refs.entry(*addr).or_insert(0) += 1;
            }

            for dir_root in snap_dir_roots {
                let dir_tree = BTree::with_root(dir_root).keyed(snap_key);
                let mut dir_nodes: Vec<BlockAddress> = Vec::new();
                if let Err(e) = dir_tree.walk_all_with_omap(dev, &snap_omap, &mut dir_nodes, |_k, _v| Ok(())) {
                    if parent_key_unknown { any_unverified = true; }
                    report.add(snap_sev, snap_cat, format!(
                        "snapshot '{}' directory tree at {} could not be walked, so \
                         the blocks it holds cannot be counted: {}", rec.name, dir_root, e));
                }
                for addr in dir_nodes {
                    reachable.insert(addr);
                    *computed_refs.entry(addr).or_insert(0) += 1;
                }
            }

            for xattr_root in snap_xattr_roots {
                let xattr_tree = BTree::with_root(xattr_root).keyed(snap_key);
                let mut xattr_nodes: Vec<BlockAddress> = Vec::new();
                if let Err(e) = xattr_tree.walk_all_with_omap(dev, &snap_omap, &mut xattr_nodes, |_k, _v| Ok(())) {
                    if parent_key_unknown { any_unverified = true; }
                    report.add(snap_sev, snap_cat, format!(
                        "snapshot '{}' xattr tree at {} could not be walked, so \
                         the blocks it holds cannot be counted: {}", rec.name, xattr_root, e));
                }
                for addr in xattr_nodes {
                    reachable.insert(addr);
                    *computed_refs.entry(addr).or_insert(0) += 1;
                }
            }

            for ov_addr in snap_overflow {
                // Reported like the sibling walks: a chain that cannot be read
                // holds data nobody else counts, and silence here let repair
                // free a snapshot's file as orphans (t-2148 #3).
                let walked = collect_overflow_blocks(dev, ov_addr, snap_key);
                if let Err(e) = &walked {
                    if parent_key_unknown { any_unverified = true; }
                    report.add(snap_sev, snap_cat, format!(
                        "snapshot '{}' overflow chain at {} could not be read, so \
                         the blocks it holds cannot be counted: {}", rec.name, ov_addr, e));
                }
                if let Ok((chain_blocks, extents)) = walked {
                    for addr in chain_blocks {
                        reachable.insert(addr);
                        *computed_refs.entry(addr).or_insert(0) += 1;
                    }
                    for ext in extents {
                        if ext.is_hole() { continue; }
                        for b in 0..ext.count {
                            let addr = ext.start + b;
                            reachable.insert(addr);
                            *computed_refs.entry(addr).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
    }
    any_unverified
}

// ── Scrub ───────────────────────────────────────────────────────────

/// Report from a scrub operation.
#[derive(Debug, Default)]
pub struct ScrubReport {
    /// Total data blocks visited during the scan.
    pub blocks_scanned: u64,
    /// Data blocks that had CRC32C verified.
    pub blocks_verified: u64,
    /// Data blocks that had a recorded checksum to compare against. The rest
    /// were only proven READABLE — sampling means most blocks carry no
    /// checksum, and reporting them as "verified" told the operator the data
    /// was checked when nothing had been compared.
    pub blocks_checksummed: u64,
    /// Data blocks where CRC32C didn't match.
    pub checksum_errors: u64,
    /// Inodes with at least one checksum error.
    pub affected_inodes: u64,
    /// Double-checksum errors (root node CRC32C mismatch).
    pub root_checksum_errors: u64,
    /// Data blocks where a re-read resolved a transient mismatch.
    pub transient_retries: u64,
    /// Compressed chunks that had their uncompressed CRC32C verified (deep scrub).
    pub compressed_chunks_verified: u64,
    /// Compressed chunks where uncompressed CRC32C didn't match.
    pub compressed_chunk_errors: u64,
    /// Checksum-tree lookups that FAILED (corrupt tree) — distinct from
    /// "no entry". A corrupt checksum tree must not silently disable
    /// data verification.
    pub checksum_lookup_errors: u64,
}

impl ScrubReport {
    pub fn is_clean(&self) -> bool {
        self.checksum_errors == 0 && self.root_checksum_errors == 0
            && self.compressed_chunk_errors == 0
            && self.checksum_lookup_errors == 0
    }
}

impl std::fmt::Display for ScrubReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let verdict = if self.is_clean() { "CLEAN" } else { "ERRORS DETECTED" };
        writeln!(f, "=== ENGRAM SCRUB ===")?;
        writeln!(f, "Verdict:             {}", verdict)?;
        writeln!(f, "Blocks scanned:      {}", self.blocks_scanned)?;
        if self.checksum_lookup_errors > 0 {
            writeln!(f, "Checksum-tree read failures: {} (tree corrupt — data unverifiable)",
                self.checksum_lookup_errors)?;
        }
        writeln!(f, "Blocks read:         {}", self.blocks_verified)?;
        let pct = if self.blocks_verified > 0 {
            (self.blocks_checksummed as f64 / self.blocks_verified as f64) * 100.0
        } else {
            0.0
        };
        if self.blocks_checksummed == self.blocks_verified {
            writeln!(f, "Blocks checksummed:  {} (100% — full coverage)",
                     self.blocks_checksummed)?;
        } else {
            writeln!(f, "Blocks checksummed:  {} ({:.1}% — the rest were read but \
                         carry no recorded checksum, so nothing was compared)",
                     self.blocks_checksummed, pct)?;
        }
        writeln!(f, "Checksum errors:     {}", self.checksum_errors)?;
        writeln!(f, "Affected inodes:     {}", self.affected_inodes)?;
        writeln!(f, "Root CRC32C errors:  {}", self.root_checksum_errors)?;
        if self.transient_retries > 0 {
            writeln!(f, "Transient retries:   {}", self.transient_retries)?;
        }
        if self.compressed_chunks_verified > 0 || self.compressed_chunk_errors > 0 {
            writeln!(f, "Compressed chunks:   {} verified, {} errors",
                self.compressed_chunks_verified, self.compressed_chunk_errors)?;
        }
        Ok(())
    }
}

// ── Scrub State (resumable) ─────────────────────────────────────────

/// Serialized size of ScrubState (10 × u64 = 80 bytes).
pub const SCRUB_STATE_SIZE: usize = 80;

/// Persistent state for resumable scrub operations.
///
/// Saved to a `<image>.scrub` sidecar file. Tracks the last verified
/// (volume, inode) so that a scrub across N volumes can be resumed from where
/// it left off. A sidecar written by an older single-volume build is a
/// different size and is rejected on load, which restarts the scrub — a scrub
/// carries no durable data, so a restart costs time, never correctness.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrubState {
    /// Resume cursor: last fully verified inode ID within `last_volume_id`.
    pub last_inode_id: u64,
    /// Cumulative inodes verified so far.
    pub inodes_verified: u64,
    /// Cumulative blocks scanned so far.
    pub blocks_scanned: u64,
    /// Cumulative blocks verified (with CRC32C check).
    pub blocks_verified: u64,
    /// Cumulative checksum errors found.
    pub checksum_errors: u64,
    /// Cumulative inodes with at least one error.
    pub affected_inodes: u64,
    /// Whether the scrub completed all inodes.
    pub complete: bool,
    /// Timestamp when scrub started (nanos since epoch).
    pub started_ns: u64,
    /// Timestamp of last checkpoint save (nanos since epoch).
    pub last_checkpoint_ns: u64,
    /// Resume cursor: the volume whose walk `last_inode_id` belongs to.
    /// Volumes with a smaller id are already done; within this one, inodes up
    /// to `last_inode_id` are done. 0 means "no volume cursor yet" — apply
    /// `last_inode_id` to the first/only volume, which is how a single-volume
    /// resume behaves.
    pub last_volume_id: u64,
}

impl ScrubState {
    /// Serialize to 80 bytes (little-endian).
    pub fn to_bytes(&self) -> [u8; SCRUB_STATE_SIZE] {
        let mut buf = [0u8; SCRUB_STATE_SIZE];
        buf[0..8].copy_from_slice(&self.last_inode_id.to_le_bytes());
        buf[8..16].copy_from_slice(&self.inodes_verified.to_le_bytes());
        buf[16..24].copy_from_slice(&self.blocks_scanned.to_le_bytes());
        buf[24..32].copy_from_slice(&self.blocks_verified.to_le_bytes());
        buf[32..40].copy_from_slice(&self.checksum_errors.to_le_bytes());
        buf[40..48].copy_from_slice(&self.affected_inodes.to_le_bytes());
        buf[48..56].copy_from_slice(&(self.complete as u64).to_le_bytes());
        buf[56..64].copy_from_slice(&self.started_ns.to_le_bytes());
        buf[64..72].copy_from_slice(&self.last_checkpoint_ns.to_le_bytes());
        buf[72..80].copy_from_slice(&self.last_volume_id.to_le_bytes());
        buf
    }

    /// Deserialize from 80 bytes (little-endian).
    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        if data.len() < SCRUB_STATE_SIZE {
            return Err(format!("ScrubState too short: {} bytes", data.len()));
        }
        Ok(ScrubState {
            last_inode_id: u64::from_le_bytes(data[0..8].try_into().unwrap()),
            inodes_verified: u64::from_le_bytes(data[8..16].try_into().unwrap()),
            blocks_scanned: u64::from_le_bytes(data[16..24].try_into().unwrap()),
            blocks_verified: u64::from_le_bytes(data[24..32].try_into().unwrap()),
            checksum_errors: u64::from_le_bytes(data[32..40].try_into().unwrap()),
            affected_inodes: u64::from_le_bytes(data[40..48].try_into().unwrap()),
            complete: u64::from_le_bytes(data[48..56].try_into().unwrap()) != 0,
            started_ns: u64::from_le_bytes(data[56..64].try_into().unwrap()),
            last_checkpoint_ns: u64::from_le_bytes(data[64..72].try_into().unwrap()),
            last_volume_id: u64::from_le_bytes(data[72..80].try_into().unwrap()),
        })
    }

    /// Save state to a sidecar file (`<image>.scrub`).
    pub fn save(&self, sidecar_path: &std::path::Path) -> Result<(), String> {
        std::fs::write(sidecar_path, self.to_bytes())
            .map_err(|e| format!("save scrub state: {}", e))
    }

    /// Load state from a sidecar file. Returns None if file doesn't exist.
    pub fn load(sidecar_path: &std::path::Path) -> Result<Option<Self>, String> {
        match std::fs::read(sidecar_path) {
            Ok(data) => Ok(Some(Self::from_bytes(&data)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("load scrub state: {}", e)),
        }
    }

    /// Returns the sidecar path for a given image path.
    pub fn sidecar_for(image_path: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("{}.scrub", image_path))
    }

    pub fn now_ns() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64
    }
}

/// Scrub — verify CRC32C checksums on data blocks.
///
/// If `full` is true, verify ALL data blocks (ignoring sampling_factor).
/// Otherwise, verify only sampled blocks (addr % sampling_factor == 0).
///
/// Also verifies double-checksum on root nodes (omap, refcount tree, snapshot catalog).
pub fn scrub(
    dev: &mut BlockDevice,
    sb: &Superblock,
    full: bool,
) -> ScrubReport {
    scrub_resumable(dev, sb, full, None, None)
}

/// Verify every recorded data checksum against the raw bytes on disk, with
/// no credential and no tree walk beyond the checksum tree itself.
///
/// This is what scrub can do for an image nobody can unlock: the checksum
/// tree is container metadata and its entries cover what the disk holds, so
/// rot is detectable — what is lost is attribution, because saying WHICH file
/// owns a corrupt block takes the volume\'s own trees and therefore its key.
pub fn scrub_recorded_checksums(dev: &BlockDevice, sb: &Superblock) -> ScrubReport {
    let mut report = ScrubReport::default();
    scrub_checksum_tree(dev, sb, &mut report, true);
    report
}

/// The keyless completeness backbone: verify EVERY recorded data checksum
/// against the raw bytes on disk, across every volume, with no key.
///
/// This is the authority for the scrub verdict's `checksum_errors`. The
/// checksum tree is container metadata keyed by physical block address, and its
/// entries cover the STORED bytes — ciphertext for an encrypted volume — so rot
/// is detectable with no credential and regardless of which volume owns the
/// block. A keyed per-volume walk can only ADD attribution and deep checks on
/// top; it must never be the sole detector, or a locked or non-mirror volume's
/// rot goes unseen (the bug this closes: scrub-with-a-passphrase walked one
/// volume and reported CLEAN over another's rot).
///
/// `own_scan_counters` controls the informational block counters: standalone
/// (the keyless CLI path) it sets blocks_scanned/blocks_verified so the report
/// reflects what it read; as the backbone inside `scrub_resumable` it does NOT,
/// because the per-volume walk there owns those counters and would otherwise
/// double-count the blocks it also reads. Either way this owns
/// `checksum_errors`, `blocks_checksummed` and `transient_retries` — the
/// per-volume walk never touches them, so there is no double-counting of rot.
///
/// Returns the set of block addresses that FAILED, so the keyed walk can
/// attribute each to the inode that holds it.
fn scrub_checksum_tree(
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut ScrubReport,
    own_scan_counters: bool,
) -> std::collections::HashSet<BlockAddress> {
    let mut bad: std::collections::HashSet<BlockAddress> = std::collections::HashSet::new();
    if sb.checksum_tree_root == 0 || sb.checksum_tree_root == BLOCK_ADDR_INVALID {
        return bad;
    }
    let tree = BTree::with_root(sb.checksum_tree_root).plain();
    let mut nodes: Vec<BlockAddress> = Vec::new();
    let walk = tree.walk_all(dev, &mut nodes, |key, value| {
        if key.len() < 8 || value.len() < 4 { return Ok(()) }
        let addr = u64::from_le_bytes(key[..8].try_into().unwrap());
        let expected = u32::from_le_bytes(value[..4].try_into().unwrap());
        let mut block = crate::block::zero_block();
        if dev.read_block_stored(addr, &mut block).is_err() {
            report.checksum_errors += 1;
            bad.insert(addr);
            return Ok(());
        }
        if own_scan_counters {
            report.blocks_verified += 1;
        }
        report.blocks_checksummed += 1;
        if crate::checksum::crc32c(&block) != expected {
            let mut retry = crate::block::zero_block();
            if dev.read_block_stored(addr, &mut retry).is_ok()
                && crate::checksum::crc32c(&retry) == expected
            {
                report.transient_retries += 1;
            } else {
                report.checksum_errors += 1;
                bad.insert(addr);
            }
        }
        if own_scan_counters {
            report.blocks_scanned += 1;
        }
        Ok(())
    });
    if walk.is_err() {
        // A checksum tree we cannot walk is one recorded-vs-stored comparison we
        // cannot make — count it rather than silently pass every scrub.
        report.checksum_errors += 1;
    }
    bad
}

/// Read one data block for readability + attribution.
///
/// The keyless backbone (`scrub_checksum_tree`) owns rot DETECTION and has
/// already verified every block that carries a recorded checksum. This owns the
/// informational `blocks_scanned`/`blocks_verified` counters and attributes a
/// known-bad block to the inode that holds it. Returns true when this block
/// makes its inode "affected".
///
/// A block that the backbone flagged (`bad`) is attributed without re-counting
/// the error. A block with NO recorded checksum that fails to read is an
/// unsampled I/O failure the backbone could not have seen — it is counted here,
/// since nothing else will.
fn scrub_attribute_block(
    dev: &BlockDevice,
    addr: BlockAddress,
    bad: &std::collections::HashSet<BlockAddress>,
    report: &mut ScrubReport,
    attributed_errors: &mut u64,
) -> bool {
    report.blocks_scanned += 1;
    let mut block = crate::block::zero_block();
    if dev.read_block_stored(addr, &mut block).is_err() {
        // An unsampled block with no recorded checksum that will not read is an
        // I/O failure ONLY this keyed walk can see — the backbone never touches
        // it. It is counted here AND tallied into the resumable accumulator, so
        // an interrupt-then-resume past this inode does not silently drop it and
        // report CLEAN over a bad sector the fresh pass flagged.
        if !bad.contains(&addr) {
            report.checksum_errors += 1;
            *attributed_errors += 1;
        }
        return true;
    }
    report.blocks_verified += 1;
    bad.contains(&addr)
}

pub fn scrub_resumable(
    dev: &mut BlockDevice,
    sb: &Superblock,
    full: bool,
    state: Option<ScrubState>,
    sidecar_path: Option<&std::path::Path>,
) -> ScrubReport {
    use crate::inode::Inode;

    let mut report = ScrubReport::default();

    // Root double-checksums (container-level, key-independent).
    verify_root_crc32c(dev, sb, &mut report);

    // The keyless completeness backbone: every recorded checksum vs the stored
    // bytes, across EVERY volume, no key. This is the authority for the
    // verdict's checksum_errors. The per-volume walk below only attributes and
    // deep-checks on top — it can never subtract from what this found, which is
    // what makes scrub complete no matter which one volume a passphrase
    // happened to unlock.
    let bad = scrub_checksum_tree(dev, sb, &mut report, false);

    let mut scrub_state = state.unwrap_or_else(|| ScrubState {
        started_ns: ScrubState::now_ns(),
        ..Default::default()
    });

    // The volumes to attribute against. A multi-volume container is walked one
    // volume at a time on ITS key: a plaintext volume on the container slot, a
    // volume-wide-encrypted volume on slot 1 only when its VEK is actually
    // installed there (checked by the keybag's vek_id receipt, exactly as
    // fsck's per-volume walk does). A volume whose key is not installed is
    // skipped — its rot was already found by the backbone. A legacy
    // single-volume image has no catalog and is walked through the superblock
    // mirror on the default slot, as before.
    struct ScrubVol {
        inode_root: BlockAddress,
        omap_root: BlockAddress,
        next_oid: u64,
        key: crate::block::KeyId,
        volume_id: u64,
    }
    let volumes: Vec<ScrubVol> = if sb.volume_catalog_root != 0
        && sb.volume_catalog_root != BLOCK_ADDR_INVALID
    {
        let container_omap = crate::fuse_fs::load_container_omap(sb);
        let cat = crate::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        match cat.list(dev, &container_omap) {
            Ok(mut vols) => {
                vols.sort_by_key(|r| r.volume_id);
                vols.into_iter()
                    .filter_map(|r| {
                        if r.is_volume_wide_encrypted()
                            && r.encryption_mode >= 3
                            && r.keybag_block != 0
                        {
                            let held = crate::fuse_fs::read_volume_keybag(
                                    dev, r.keybag_block, r.vkb_mirror)
                                .ok()
                                .and_then(|vkb| dev.find_volume_key(
                                    &vkb.volume_uuid, &vkb.vek_id));
                            if held != Some(crate::block::KEY_VOLUME_DEFAULT) {
                                return None;
                            }
                        }
                        if r.inode_tree_root == BLOCK_ADDR_INVALID {
                            return None;
                        }
                        Some(ScrubVol {
                            inode_root: r.inode_tree_root,
                            omap_root: r.omap_root,
                            next_oid: r.next_oid,
                            key: r.key_slot(),
                            volume_id: r.volume_id,
                        })
                    })
                    .collect()
            }
            Err(_) => Vec::new(),
        }
    } else if sb.volume_root != BLOCK_ADDR_INVALID {
        vec![ScrubVol {
            inode_root: sb.volume_root,
            omap_root: sb.omap_root,
            next_oid: sb.next_oid,
            key: crate::block::KEY_VOLUME_DEFAULT,
            volume_id: 1,
        }]
    } else {
        Vec::new()
    };

    // Seed the cumulative ATTRIBUTED counters from resumed state. The backbone
    // above already recomputed the checksum-tree errors fresh and complete, so
    // seeding those would double-count — but the keyed walk detects one class
    // the backbone cannot (unsampled blocks that will not read), and THAT
    // contribution is resumable and must be carried across. `scrub_state
    // .checksum_errors` holds exactly that keyed-walk tally, so it is added on
    // top of the fresh backbone count and grows in place as the walk finds more.
    report.blocks_scanned = scrub_state.blocks_scanned;
    report.blocks_verified = scrub_state.blocks_verified;
    report.affected_inodes = scrub_state.affected_inodes;
    report.checksum_errors += scrub_state.checksum_errors;

    let resume_volume = scrub_state.last_volume_id;
    let resume_inode = scrub_state.last_inode_id;
    let checkpoint_interval = 1000u64;
    let mut any_walk_failed = false;

    let dev_ref: &BlockDevice = dev;

    for vol in &volumes {
        // Resume: whole volumes before the cursor are already done.
        if resume_volume != 0 && vol.volume_id < resume_volume {
            continue;
        }
        // Within the cursor volume (or when the cursor is the legacy 0), skip
        // inodes already verified; volumes past the cursor start from the top.
        let resume_after = if resume_volume == 0 || vol.volume_id == resume_volume {
            resume_inode
        } else {
            0
        };

        let has_omap = vol.omap_root != 0 && vol.omap_root != BLOCK_ADDR_INVALID;
        let inode_tree = BTree::with_root(vol.inode_root).keyed(vol.key);
        let walk_omap = if has_omap {
            Some(ObjectMap::with_root(vol.omap_root, vol.next_oid).keyed(vol.key))
        } else {
            None
        };

        let vol_key = vol.key;
        let vol_id = vol.volume_id;
        let vol_omap_root = vol.omap_root;
        let vol_next_oid = vol.next_oid;
        let mut inodes_since_checkpoint = 0u64;

        let mut visit = |key: &[u8], value: &[u8]| -> Result<(), crate::btree::BTreeError> {
            if key.len() < 8 {
                return Ok(());
            }
            let inode_id = u64::from_le_bytes(key[..8].try_into().unwrap());
            if inode_id <= resume_after {
                return Ok(());
            }

            let (inode, overflow_addr) = match Inode::from_bytes_ext(value) {
                Ok(r) => r,
                Err(_) => return Ok(()),
            };

            if inode.is_dir() {
                scrub_state.last_inode_id = inode_id;
                scrub_state.last_volume_id = vol_id;
                scrub_state.inodes_verified += 1;
                return Ok(());
            }

            let mut inode_has_error = false;
            let is_compressed = inode.is_compressed();

            // Layer 1: readability + attribution of physical data blocks.
            // Compressed inodes hold no per-block CRC footer; layer 2 handles
            // them instead, so their blocks are only read here for readability.
            if !is_compressed {
                for ext in &inode.extents {
                    if ext.is_hole() {
                        continue;
                    }
                    for b in 0..ext.count {
                        if scrub_attribute_block(dev_ref, ext.start + b, &bad, &mut report, &mut scrub_state.checksum_errors) {
                            inode_has_error = true;
                        }
                    }
                }
                if let Some(ov_addr) = overflow_addr {
                    if ov_addr != 0 && ov_addr != BLOCK_ADDR_INVALID {
                        // Overflow chain on the volume's own key.
                        if let Ok((_chain, extents)) =
                            crate::inode::collect_overflow_blocks(dev_ref, ov_addr, vol_key)
                        {
                            for ext in extents {
                                if ext.is_hole() {
                                    continue;
                                }
                                for b in 0..ext.count {
                                    if scrub_attribute_block(dev_ref, ext.start + b, &bad, &mut report, &mut scrub_state.checksum_errors) {
                                        inode_has_error = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Layer 2 deep check: decompress each chunk on the VOLUME's key and
            // verify its recorded uncompressed CRC32C. Reading a volume's
            // compressed data on another volume's slot would decrypt garbage —
            // this is the deferred keying the per-volume walk finally supplies.
            if full && is_compressed {
                let xattr_data = if has_omap {
                    let omap = ObjectMap::with_root(vol_omap_root, vol_next_oid).keyed(vol_key);
                    let store = if inode.xattr_tree_root != 0 {
                        XattrStore::with_root(inode.xattr_tree_root).keyed(vol_key)
                    } else {
                        XattrStore::new()
                    };
                    store.get_with_omap(dev_ref, &omap, COMPRESSION_XATTR_NAME).ok().flatten()
                } else {
                    let store = if inode.xattr_tree_root != 0 {
                        XattrStore::with_root(inode.xattr_tree_root).keyed(vol_key)
                    } else {
                        XattrStore::new()
                    };
                    store.get(dev_ref, COMPRESSION_XATTR_NAME).ok().flatten()
                };

                if let Some(xattr_data) = xattr_data {
                    if let Ok(table) = block_table_from_bytes(&xattr_data) {
                        for (ci, entry) in table.chunks.iter().enumerate() {
                            let chunk_start_offset =
                                ci as u64 * crate::compress::COMPRESSION_CHUNK_SIZE as u64;
                            let chunk_uncompressed_size = std::cmp::min(
                                crate::compress::COMPRESSION_CHUNK_SIZE as u64,
                                table.header.uncompressed_size.saturating_sub(chunk_start_offset),
                            ) as usize;

                            let num_blocks = blocks_needed(entry.compressed_size as u64);
                            let mut compressed_data =
                                Vec::with_capacity(num_blocks as usize * crate::block::BLOCK_SIZE);
                            let mut read_ok = true;
                            for b in 0..num_blocks {
                                let block_addr = entry.physical_start + b;
                                let mut buf = crate::block::zero_block();
                                if dev_ref.read_block_keyed(block_addr, &mut buf, vol_key).is_err() {
                                    read_ok = false;
                                    break;
                                }
                                compressed_data.extend_from_slice(&buf);
                            }
                            if !read_ok {
                                continue;
                            }
                            compressed_data.truncate(entry.compressed_size as usize);

                            let decompressed = if entry.compressed_size as usize
                                == chunk_uncompressed_size
                            {
                                compressed_data
                            } else {
                                match crate::compress::decompress_chunk(
                                    &compressed_data, chunk_uncompressed_size)
                                {
                                    Ok(d) => d,
                                    Err(_) => {
                                        report.compressed_chunk_errors += 1;
                                        inode_has_error = true;
                                        continue;
                                    }
                                }
                            };

                            let actual_crc = crate::checksum::crc32c(&decompressed);
                            report.compressed_chunks_verified += 1;
                            if actual_crc != entry.uncompressed_crc32c {
                                report.compressed_chunk_errors += 1;
                                inode_has_error = true;
                            }
                        }
                    }
                }
            }

            if inode_has_error {
                report.affected_inodes += 1;
            }

            scrub_state.last_inode_id = inode_id;
            scrub_state.last_volume_id = vol_id;
            scrub_state.inodes_verified += 1;
            inodes_since_checkpoint += 1;

            if let Some(path) = sidecar_path {
                if inodes_since_checkpoint >= checkpoint_interval {
                    scrub_state.blocks_scanned = report.blocks_scanned;
                    scrub_state.blocks_verified = report.blocks_verified;
                    scrub_state.affected_inodes = report.affected_inodes;
                    scrub_state.last_checkpoint_ns = ScrubState::now_ns();
                    let _ = scrub_state.save(path);
                    inodes_since_checkpoint = 0;
                }
            }
            Ok(())
        };

        let mut node_blocks: Vec<BlockAddress> = Vec::new();
        let walk_result = if let Some(ref om) = walk_omap {
            inode_tree.walk_all_with_omap(dev_ref, om, &mut node_blocks, &mut visit)
        } else {
            inode_tree.walk_all(dev_ref, &mut node_blocks, &mut visit)
        };
        // A keyed walk that fails (a torn tree, or a wrong key we did not catch)
        // costs only this volume's ATTRIBUTION; detection stays complete via the
        // backbone. Note it so the state is not marked complete, and move on.
        if walk_result.is_err() {
            any_walk_failed = true;
        }
    }

    scrub_state.complete = !any_walk_failed;
    scrub_state.blocks_scanned = report.blocks_scanned;
    scrub_state.blocks_verified = report.blocks_verified;
    scrub_state.affected_inodes = report.affected_inodes;
    // NOT `scrub_state.checksum_errors = report.checksum_errors`: report holds
    // backbone + keyed-walk errors, but the sidecar must carry ONLY the keyed-
    // walk tally so the next resume adds it to a freshly recomputed backbone.
    // The accumulator was maintained in place by scrub_attribute_block.
    scrub_state.last_checkpoint_ns = ScrubState::now_ns();
    if let Some(path) = sidecar_path {
        let _ = scrub_state.save(path);
    }

    report
}

/// Verify double-checksum on critical root nodes.
fn verify_root_crc32c(
    dev: &BlockDevice,
    sb: &Superblock,
    report: &mut ScrubReport,
) {
    use crate::checksum::crc32c;

    // Root CRCs cover the RAW on-disk bytes (read_block_raw): state-
    // independent of any installed VEK, and never through the cache.

    // snapshot_catalog_root is an OID in the container omap, not a block address
    // — resolve it, or the check reads an unrelated block and always fails.
    let snap_phys = if sb.container_omap_root != 0 {
        let om = crate::omap::ObjectMap::with_root(sb.container_omap_root, sb.container_omap_next_oid).plain();
        crate::fuse_fs::resolve_catalog_root(dev, &om, sb.snapshot_catalog_root)
    } else {
        sb.snapshot_catalog_root
    };

    let volcat_phys = if sb.container_omap_root != 0 {
        let om = crate::omap::ObjectMap::with_root(sb.container_omap_root, sb.container_omap_next_oid).plain();
        crate::fuse_fs::resolve_catalog_root(dev, &om, sb.volume_catalog_root)
    } else {
        sb.volume_catalog_root
    };

    let roots = [
        (sb.omap_root, sb.omap_root_crc32c, "omap_root"),
        (sb.refcount_tree_root, sb.refcount_root_crc32c, "refcount_tree_root"),
        (snap_phys, sb.snapshot_catalog_root_crc32c, "snapshot_catalog_root"),
        (volcat_phys, sb.volume_catalog_root_crc32c, "volume_catalog_root"),
    ];

    for (addr, expected_crc, name) in &roots {
        if *addr == 0 || *addr == BLOCK_ADDR_INVALID {
            continue;
        }
        if *expected_crc == 0 {
            continue; // Not set yet (e.g., pre-Sprint-8b images)
        }
        let mut block = crate::block::zero_block();
        if dev.read_block_raw(*addr, &mut block).is_ok() {
            let computed = crc32c(&block);
            if computed != *expected_crc {
                report.root_checksum_errors += 1;
                log::warn!("scrub: {} double-checksum mismatch at block {} (stored={:#010X}, computed={:#010X})",
                    name, addr, expected_crc, computed);
            }
        }
    }

}

// ── fsck repair ────────────────────────────────────────────────────

/// Report from a repair pass.
#[derive(Debug, Default)]
pub struct FsckRepairReport {
    /// Orphan blocks freed (allocated in bitmap but unreachable).
    pub orphans_freed: u64,
    /// Refcount mismatches corrected (on-disk rc updated to computed rc).
    pub refcounts_fixed: u64,
    /// Bitmap corrections for use-after-free (reachable but not allocated → marked allocated).
    pub bitmap_fixes: u64,
    /// Directories whose B-tree was rebuilt from the entries that still read.
    pub dirs_rebuilt: u64,
    /// Inodes linked into /lost+found because no path reached them.
    pub inodes_relinked: u64,
    /// Volumes whose `used_blocks` was corrected to what they actually reach.
    pub usage_corrected: u64,
    /// Whether a post-repair fsck is clean.
    pub post_repair_clean: bool,
    /// The initial fsck report (before repairs).
    pub initial_report: FsckReport,
}

impl std::fmt::Display for FsckRepairReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "=== Repair Report ===")?;
        writeln!(f, "Orphan blocks freed:     {}", self.orphans_freed)?;
        writeln!(f, "Refcounts corrected:     {}", self.refcounts_fixed)?;
        writeln!(f, "Bitmap fixes:            {}", self.bitmap_fixes)?;
        writeln!(f, "Directories rebuilt:     {}", self.dirs_rebuilt)?;
        writeln!(f, "Inodes into lost+found:  {}", self.inodes_relinked)?;
        writeln!(f, "Volume usage corrected:  {}", self.usage_corrected)?;
        writeln!(f, "Post-repair fsck clean:  {}", if self.post_repair_clean { "YES" } else { "NO" })?;
        Ok(())
    }
}

/// Analyze what repairs would be performed (dry-run).
///
/// Returns the initial fsck report plus a summary of what `fsck_repair()` would fix.
/// Nothing is modified on disk.
pub fn fsck_repair_plan(
    dev: &mut BlockDevice,
    alloc: &Allocator,
    sb: &Superblock,
) -> FsckRepairReport {
    let retained = crate::checkpoint::previous_checkpoint(dev, sb.checkpoint_seq);
    let (report, computed_refs, reachable) =
        fsck_inner_with_retained(dev, alloc, sb, retained.as_ref());

    let mut repair_report = FsckRepairReport::default();

    // Count orphan blocks that would be freed.
    for addr in 0..sb.block_count {
        if let Ok(true) = alloc.is_used(addr) {
            if !reachable.contains(&addr) {
                repair_report.orphans_freed += 1;
            }
        }
    }

    // Count refcount mismatches that would be corrected.
    for (&addr, &expected_rc) in &computed_refs {
        if let Ok(actual_rc) = alloc.refcount(addr) {
            if actual_rc != expected_rc {
                repair_report.refcounts_fixed += 1;
            }
        }
    }

    // Count use-after-free blocks that would get bitmap fix.
    for addr in 0..sb.block_count {
        if let Ok(false) = alloc.is_used(addr) {
            if reachable.contains(&addr) {
                repair_report.bitmap_fixes += 1;
            }
        }
    }

    // What the namespace rebuild would do. Without this the dry-run printed
    // "No repairs needed" over a directory with a hole in it, and the operator
    // never learned there was anything to run with --yes.
    if let Ok(namespace) = plan_namespace(dev, sb) {
        repair_report.dirs_rebuilt = namespace.0;
        repair_report.inodes_relinked = namespace.1;
    }

    repair_report.post_repair_clean = false; // dry-run, unknown
    repair_report.initial_report = report;
    repair_report
}

/// Count what a namespace rebuild would do, without writing anything.
fn plan_namespace(dev: &mut BlockDevice, sb: &Superblock) -> Result<(u64, u64), String> {
    use crate::volume::{Volume, VolumeCatalog, VolumeRecord};

    let names: Vec<String> = if sb.volume_catalog_root != 0 {
        let container_omap = crate::fuse_fs::load_container_omap(sb);
        let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        match catalog.list(dev, &container_omap) {
            Ok(v) => { let v: Vec<VolumeRecord> = v; v.into_iter().map(|r| r.name).collect() }
            Err(_) => vec!["root".to_string()],
        }
    } else {
        vec!["root".to_string()]
    };

    let (mut dirs, mut orphans) = (0u64, 0u64);
    for name in names {
        let Ok((record, omap)) = crate::fuse_fs::load_volume(dev, sb, &name, false) else { continue };
        let vol = Volume::open_versioned(record.clone(), sb.sampling_factor);
        let survey = crate::relink::survey(dev, &vol, &omap, &record);
        dirs += survey.damaged_dirs() as u64;
        orphans += survey.orphan_roots().len() as u64;
    }
    Ok((dirs, orphans))
}

/// Write each volume's recomputed usage back into the catalog.
fn repair_volume_usage(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    sb: &mut Superblock,
) -> Result<u64, String> {
    use crate::volume::{Volume, VolumeCatalog};

    let mut scratch = FsckReport::default();
    let drift = recompute_volume_usage(dev, sb, &mut scratch);
    if drift.is_empty() {
        return Ok(0);
    }

    let mut fixed = 0u64;
    for (name, _reported, actual) in drift {
        let Ok((mut record, mut omap)) = crate::fuse_fs::load_volume(dev, sb, &name, false)
            else { continue };
        record.used_blocks = actual;
        let mut vol = Volume::open_versioned(record.clone(), sb.sampling_factor);
        vol.record.used_blocks = actual;

        // The caller's allocator, so the blocks this rewrite consumes are
        // flushed and committed with everything else. A private one records the
        // new catalog root in the superblock and throws its bitmap away, which
        // leaves the new nodes reachable but marked free.
        let mut container_omap = crate::fuse_fs::load_container_omap(sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        if sb.volume_catalog_root != 0 {
            catalog.update(dev, alloc, &mut container_omap, &vol.record)
                .map_err(|e| format!("repair usage: update catalog: {}", e))?;
            container_omap.flush(dev, alloc)
                .map_err(|e| format!("repair usage: flush container omap: {}", e))?;
            sb.container_omap_root = container_omap.root();
            sb.container_omap_next_oid = container_omap.next_oid();
            sb.volume_catalog_root = catalog.root();
        }
        sb.used_blocks = actual;
        let _ = &mut omap;
        fixed += 1;
    }
    Ok(fixed)
}

/// Rebuild the namespace of every volume in the image.
///
/// Separate from `fsck_repair` because it needs the volume and its object map
/// in scope, which the block-level phases do not. Returns what it managed to
/// put back; a volume that cannot be opened is noted and skipped rather than
/// failing the whole repair, since the other volumes are still repairable.
fn repair_namespace(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    sb: &mut Superblock,
) -> Result<crate::relink::RelinkReport, String> {
    use crate::relink;
    use crate::volume::{Volume, VolumeCatalog, VolumeRecord};

    let names: Vec<String> = if sb.volume_catalog_root != 0 {
        let container_omap = crate::fuse_fs::load_container_omap(sb);
        let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        match catalog.list(dev, &container_omap) {
            Ok(v) => { let v: Vec<VolumeRecord> = v; v.into_iter().map(|r| r.name).collect() }
            Err(_) => vec!["root".to_string()],
        }
    } else {
        vec!["root".to_string()]
    };

    let mut total = relink::RelinkReport::default();
    for name in names {
        let (record, mut omap) = match crate::fuse_fs::load_volume(dev, sb, &name, false) {
            Ok(v) => v,
            Err(e) => {
                total.notes.push(format!("volume '{}' not readable: {}", name, e));
                continue;
            }
        };
        let mut vol = Volume::open_versioned(record.clone(), sb.sampling_factor);

        let survey = relink::survey(dev, &vol, &omap, &record);
        if survey.is_clean() {
            total.notes.extend(survey.notes);
            continue;
        }

        let report = relink::apply(dev, alloc, &mut vol, &mut omap, &survey)?;
        total.dirs_rebuilt += report.dirs_rebuilt;
        total.entries_recovered += report.entries_recovered;
        total.inodes_relinked += report.inodes_relinked;
        total.notes.extend(report.notes);

        // Persist through the shared path: it updates the catalog AND the
        // legacy superblock fields, which several commands have got wrong
        // separately by updating only one of them.
        crate::fuse_fs::commit_volume_state(dev, alloc, sb, &mut vol, &mut omap)?;
    }
    Ok(total)
}

/// Before repair frees an orphan: if it still holds a v1 keybag, zero it
/// (t-2153, #18 residual). A migrate that crashes after its v2 commit, or
/// whose release step fails, leaves the v1 keybag block allocated and
/// unreferenced, and its bytes still unwrap the VEK with the old passphrase,
/// even after a rekey revoked that passphrase in the v2 keybag. Freeing
/// alone would keep those bytes until the block is reused. Nothing reaches
/// an orphan, so overwriting it is safe whenever it is freed.
fn scrub_orphan_keybag(dev: &BlockDevice, addr: u64) -> Result<(), String> {
    let mut raw = crate::block::zero_block();
    if dev.read_block_raw(addr, &mut raw).is_err() {
        return Ok(());
    }
    // The strict test: `Keybag::from_block` accepts any block, and zeroing
    // every orphan destroys what rescue could still carve from it.
    if crate::crypto::Keybag::looks_like_v1_block(&raw) {
        dev.write_block_plain(addr, &crate::block::zero_block())
            .map_err(|e| format!("repair: zero orphaned v1 keybag at block {}: {}", addr, e))?;
    }
    Ok(())
}

/// Categories of Error or Critical findings that mean a walk fell short, so
/// the set of reachable blocks is incomplete and anything freed as an orphan
/// may be live. Sorted, without duplicates.
fn incomplete_walk_categories(report: &FsckReport) -> Vec<&'static str> {
    let mut kinds: Vec<&'static str> = report.findings.iter()
        .filter(|f| matches!(f.severity, Severity::Error | Severity::Critical))
        .filter(|f| matches!(f.category,
            "snapshot" | "container_omap" | "volume_catalog" | "omap"
            | "btree" | "refcount_btree" | "checksum_btree" | "polarity"
            | "unverified" | "cross_volume" | "retained"
            // A live inode, overflow chain, directory or xattr tree that could
            // not be read leaves the blocks behind it unwalked too (#3).
            | "overflow" | "inode" | "directory" | "xattr"))
        .map(|f| f.category)
        .collect();
    kinds.sort_unstable();
    kinds.dedup();
    kinds
}

/// Run fsck, then repair detected issues.
///
/// Repairs:
/// - **Orphan blocks**: allocated in bitmap but unreachable → freed (force_free).
/// - **Refcount mismatches**: on-disk rc != computed rc → corrected.
/// - **Use-after-free bitmap**: reachable but not allocated → marked allocated.
///   The trees are authoritative; the bitmap is derived from them.
///
/// After repairs, flushes allocator and commits a checkpoint.
/// Then re-runs fsck to verify the result.
pub fn fsck_repair(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    sb: &mut Superblock,
) -> Result<FsckRepairReport, String> {
    // Phase 1: detect issues with read-only fsck.
    // Without the retained generation, repair would "reclaim" the previous
    // checkpoint's blocks — the ones that make it recoverable at all.
    let retained = crate::checkpoint::previous_checkpoint(dev, sb.checkpoint_seq);
    let (report, computed_refs, reachable) = fsck_inner_with_retained(
        dev, alloc as &Allocator, sb as &Superblock, retained.as_ref());

    // Everything reachable at the start, S and S-1 (Phase 5b).
    let start_reach = reachable.clone();
    let mut repair_report = FsckRepairReport {
        initial_report: report,
        ..Default::default()
    };

    // Incompleteness is checked BEFORE cleanliness. A walk that fell short —
    // a volume, snapshot or retained generation whose key was not installed —
    // produces no Error findings, so the report reads "clean", but the
    // reachable set is short and any freeing would be blind. Returning "clean,
    // nothing to do" there would be a verdict about half the image; refuse so
    // the operator supplies the missing key (or repairs per volume) instead.
    if repair_report.initial_report.reachable_incomplete {
        return Err(
            "refusing to repair: the reachable set is incomplete (a volume, \
             snapshot or retained generation could not be walked in full — most \
             often a missing key), so anything freed as an orphan may be live. \
             Supply every volume's passphrase, or recover from a checkpoint."
            .to_string());
    }

    // If already clean, nothing to repair, unless the superblock's bitmap
    // digest is stale (E2-avail, t-2153). That is the image a torn newest
    // slot leaves behind: fsck is clean, and every gated read-write entry
    // point refuses with "run fsck --repair". Clean means the bitmap already
    // matches what the trees reach, so committing a checkpoint, which
    // records the digest of that bitmap, is the whole repair. Before, repair
    // committed nothing and the image stayed refused.
    if repair_report.initial_report.is_clean() {
        if alloc.verify_bitmap(sb.bitmap_crc32c).is_err() {
            alloc.flush(dev)
                .map_err(|e| format!("repair: flush allocator: {}", e))?;
            sb.refcount_tree_root = alloc.refcount_tree_root();
            sb.checksum_tree_root = alloc.checksum_tree_root();
            crate::checkpoint::checkpoint_commit(dev, sb, alloc)
                .map_err(|e| format!("repair: checkpoint commit (bitmap digest): {}", e))?;
            repair_report.post_repair_clean = fsck(dev, alloc, sb).is_clean();
            return Ok(repair_report);
        }
        repair_report.post_repair_clean = true;
        return Ok(repair_report);
    }

    // Freeing is only safe when the reachable set is complete. Any walk that
    // failed means whole subtrees were never visited, and every block behind
    // them now looks unreferenced — so "orphan" stops meaning orphan. Refuse
    // rather than act on a set that is known to be short.
    //
    // The failure this closes is not hypothetical in shape: an unreadable
    // snapshot catalog used to contribute nothing and take every block its
    // snapshots held down with it.
    // Error-level walk failures (real corruption) that also leave the set
    // short. The key-absent case is already handled above by
    // `reachable_incomplete`; this catches genuine damage that reports as an
    // Error without necessarily setting that flag.
    let incomplete = incomplete_walk_categories(&repair_report.initial_report);
    if !incomplete.is_empty() {
        let kinds = incomplete;
        return Err(format!(
            "refusing to repair: {} could not be walked in full ({}), so the set \
             of reachable blocks is short and anything freed as an orphan may be \
             live. Fix what is unreadable first, or recover from a checkpoint.",
            if kinds.len() == 1 { "a structure" } else { "structures" },
            kinds.join(", ")));
    }

    // Phase 2: Re-allocate blocks the trees reach that the bitmap calls free.
    //
    // This comes before anything that ALLOCATES. The namespace rebuild below
    // asks the allocator for blocks, and the allocator hands out whatever the
    // bitmap calls free — including, in the use-after-free case, a block a live
    // file still holds. Marking every tree-reachable block used first means the
    // rebuild allocates against a bitmap derived from the trees rather than one
    // known to be wrong. Reachability comes from the committed trees, so
    // over-marking leaks a block while under-marking costs two files.
    for addr in 0..sb.block_count {
        let used = alloc.is_used(addr)
            .map_err(|e| format!("repair: read bitmap for block {}: {}", addr, e))?;
        if !used && reachable.contains(&addr) {
            alloc.reserve(addr)
                .map_err(|e| format!("repair: re-allocate block {}: {}", addr, e))?;
            repair_report.bitmap_fixes += 1;
        }
    }

    // Phase 3: Rebuild the namespace — damaged directories from the entries
    // that still read, and every unreachable inode into /lost+found.
    //
    // Every write here is copy-on-write against a checkpoint that has not been
    // committed, so a run that dies before Phase 5 leaves the image exactly as
    // it was found.
    let namespace = repair_namespace(dev, alloc, sb)?;
    repair_report.dirs_rebuilt = namespace.dirs_rebuilt;
    repair_report.inodes_relinked = namespace.inodes_relinked;

    // Correct each volume's usage counter here, alongside the namespace rebuild
    // and before the re-detect below — rewriting a catalog record allocates,
    // and the sets from Phase 1 do not know about those blocks. Freeing against
    // them would reclaim the record just written.
    repair_report.usage_corrected = repair_volume_usage(dev, alloc, sb)?;


    // Phase 4: Re-detect if the namespace moved. The sets from Phase 1 describe
    // a filesystem that no longer exists: the rebuild allocated new directory
    // trees and abandoned the damaged ones. Freeing against the stale set would
    // reclaim the blocks the rebuild just wrote.
    //
    // Everything reachable at the start (the durable checkpoint S, whose
    // sequence `sb` still carries, and the retained S-1) stays allocated
    // until this repair's own commit (t-2148/t-2153 #16). The re-detect
    // retains only S-1, so the blocks the rebuild replaced, which S still
    // references, were force-freed and the bitmap was flushed before the new
    // slot was written. A crash in between recovered S with live blocks
    // free. After the commit S is the retained generation, so its blocks
    // are kept anyway, and the ones only S holds are released the ordinary
    // way later.
    let (computed_refs, reachable, durable) = if namespace.is_empty() && repair_report.usage_corrected == 0 {
        (computed_refs, reachable, None)
    } else {
        let retained = crate::checkpoint::previous_checkpoint(dev, sb.checkpoint_seq);
        let (recheck, refs, reach) = fsck_inner_with_retained(
            dev, alloc as &Allocator, sb as &Superblock, retained.as_ref());
        // The re-check used to be discarded (`_r`). If the rebuilt state
        // cannot be walked in full, freeing against it is as unsafe as it
        // was in Phase 1. Nothing is committed yet, so refusing here leaves
        // the image as it was found.
        let short = incomplete_walk_categories(&recheck);
        if !short.is_empty() {
            return Err(format!(
                "refusing to repair: after the namespace rebuild {} could not be \
                 walked in full ({}); nothing was committed.",
                if short.len() == 1 { "a structure" } else { "structures" },
                short.join(", ")));
        }
        (refs, reach, Some(reachable))
    };

    // Phase 4b: Free blocks nothing reaches — now including the abandoned
    // directory trees the rebuild replaced.
    for addr in 0..sb.block_count {
        let used = alloc.is_used(addr)
            .map_err(|e| format!("repair: read bitmap for block {}: {}", addr, e))?;
        let held_at_start = durable.as_ref().map_or(false, |d| d.contains(&addr));
        if used && !reachable.contains(&addr) && !held_at_start {
            scrub_orphan_keybag(dev, addr)?;
            alloc.force_free(addr)
                .map_err(|e| format!("repair: force_free orphan block {}: {}", addr, e))?;
            repair_report.orphans_freed += 1;
        }
    }

    // Phase 4c: Repair refcount mismatches (update on-disk to computed value).
    for (&addr, &expected_rc) in &computed_refs {
        let actual_rc = alloc.refcount(addr)
            .map_err(|e| format!("repair: read refcount for block {}: {}", addr, e))?;
        if actual_rc != expected_rc {
            alloc.set_refcount(addr, expected_rc)
                .map_err(|e| format!("repair: set refcount for block {} to {}: {}", addr, expected_rc, e))?;
            repair_report.refcounts_fixed += 1;
        }
    }

    // Phase 5: Flush repairs to disk.
    alloc.flush(dev)
        .map_err(|e| format!("repair: flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    crate::checkpoint::checkpoint_commit(dev, sb, alloc)
        .map_err(|e| format!("repair: checkpoint commit: {}", e))?;

    // Phase 5b: Free what only the old generations held (t-2153, #16
    // follow-up). Phase 4b keeps every block that was reachable when the
    // repair started: from S, the durable checkpoint, and from S-1, the one
    // S retains. Some of them the repaired state S+1 no longer reaches: the
    // trees the rebuild replaced, and blocks only S-1 held (a session that
    // ended without a releasing commit leaves those). S+1 retains S, so they
    // cannot be freed yet. One more commit retains only S+1; then each such
    // block that is still unreachable, by a complete walk, is freed, and a
    // last commit records that. A crash in between leaks them at worst, and
    // the next repair frees them. Before, nothing freed them: the repair
    // reported not-clean, and fsck reported orphans until a second repair.
    let (now, _, reach_now) = fsck_inner_with_retained(dev, alloc as &Allocator, sb as &Superblock, None);
    let mut retire: Vec<u64> = Vec::new();
    if incomplete_walk_categories(&now).is_empty() && !now.reachable_incomplete {
        for &addr in &start_reach {
            if addr < sb.block_count && !reach_now.contains(&addr)
                && alloc.is_used(addr).map_err(|e| format!("repair: read bitmap for block {}: {}", addr, e))?
            {
                retire.push(addr);
            }
        }
    }
    if !retire.is_empty() {
        alloc.flush(dev)
            .map_err(|e| format!("repair: flush allocator: {}", e))?;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        crate::checkpoint::checkpoint_commit(dev, sb, alloc)
            .map_err(|e| format!("repair: checkpoint commit (retire the old generation): {}", e))?;
        let retained = crate::checkpoint::previous_checkpoint(dev, sb.checkpoint_seq);
        let (recheck, _refs, reach) = fsck_inner_with_retained(
            dev, alloc as &Allocator, sb as &Superblock, retained.as_ref());
        // Only against a complete walk; otherwise leave them allocated.
        if incomplete_walk_categories(&recheck).is_empty() && !recheck.reachable_incomplete {
            let mut freed = 0;
            for &addr in &retire {
                let used = alloc.is_used(addr)
                    .map_err(|e| format!("repair: read bitmap for block {}: {}", addr, e))?;
                if used && !reach.contains(&addr) {
                    scrub_orphan_keybag(dev, addr)?;
                    alloc.force_free(addr)
                        .map_err(|e| format!("repair: free retired block {}: {}", addr, e))?;
                    freed += 1;
                }
            }
            if freed > 0 {
                repair_report.orphans_freed += freed;
                alloc.flush(dev)
                    .map_err(|e| format!("repair: flush allocator: {}", e))?;
                sb.refcount_tree_root = alloc.refcount_tree_root();
                sb.checksum_tree_root = alloc.checksum_tree_root();
                crate::checkpoint::checkpoint_commit(dev, sb, alloc)
                    .map_err(|e| format!("repair: checkpoint commit (retired blocks): {}", e))?;
            }
        }
    }

    // Phase 6: Re-run fsck to verify post-repair state.
    let post_report = fsck(dev, alloc, sb);
    repair_report.post_repair_clean = post_report.is_clean();

    Ok(repair_report)
}

#[cfg(test)]
#[path = "fsck_test.rs"]
mod tests;

// ── Encryption polarity audit ───────────────────────────────────────

/// Check that every block is stored in the class its owner meant.
///
/// On a volume-wide encrypted image each block is either container metadata,
/// stored in the clear so recovery can read it with no passphrase, or volume
/// data and metadata, which must be ciphertext. Which one a block is used to
/// be decided at flush time from whether a key happened to be installed — see
/// H22 — and the two failure directions are not symmetric:
///
/// - A container node written encrypted costs availability. Nothing without
///   the passphrase can read it, and `Allocator::load` walks one of these
///   trees at every open, so the image may not open at all.
/// - A volume block written in the clear costs confidentiality, and rewriting
///   it does not undo that. The bytes were on the platter.
///
/// The test is the block's own Fletcher-64: a buffer read in the wrong class
/// fails it with probability 1 - 2^-64, so "parses raw" and "parses decrypted"
/// are a decisive pair rather than a heuristic.
pub fn audit_block_polarity(
    dev: &BlockDevice,
    sb: &Superblock,
    alloc: &Allocator,
    container_nodes: &HashSet<BlockAddress>,
    reachable: Option<&HashSet<BlockAddress>>,
    report: &mut FsckReport,
) {
    use crate::block::zero_block;
    use crate::btree::BTreeNode;

    // Nothing to audit unless the device actually encrypts something: on an
    // unencrypted image every block is plaintext and correctly so.
    if !dev.is_encrypted() {
        return;
    }
    let first = dev.encrypt_start();
    if first == crate::block::BLOCK_ADDR_INVALID || first >= sb.block_count {
        return;
    }

    // The "in the clear" direction assumes every non-container block above
    // the frontier belongs to an encrypted volume. A mixed container breaks
    // that assumption: a plaintext volume's blocks live in the same pool,
    // legitimately readable, and this audit cannot tell whose block is whose
    // without the per-volume walks. One plaintext-looking block from the
    // plaintext volume was enough to report a healthy image as an
    // irreversible confidentiality breach. When such a volume exists, that
    // direction is undecidable per-block and is skipped, said once; the
    // container-metadata direction stays valid either way.
    let mut clear_direction = true;
    if sb.volume_catalog_root != 0 {
        let container_omap = crate::fuse_fs::load_container_omap(sb);
        let catalog = crate::volume::VolumeCatalog::with_root(sb.volume_catalog_root);
        if let Ok(volumes) = catalog.list(dev, &container_omap) {
            if volumes.iter().any(|v| !v.is_volume_wide_encrypted()) {
                clear_direction = false;
                report.add(Severity::Info, "polarity",
                    "container mixes encrypted and plaintext volumes; the \
                     in-the-clear direction of the polarity audit is \
                     undecidable per-block and was skipped".to_string());
            }
        }
    }

    let mut in_the_clear = 0u64;
    let mut encrypted_container = 0u64;
    let mut orphans_in_clear = 0u64;

    for addr in first..sb.block_count {
        if !alloc.is_used(addr).unwrap_or(false) {
            continue;
        }
        let mut raw = zero_block();
        if dev.read_block_raw(addr, &mut raw).is_err() {
            continue;
        }
        let parses_raw = BTreeNode::from_block(&raw, addr).is_ok();
        let is_container = container_nodes.contains(&addr);

        if is_container && !parses_raw {
            encrypted_container += 1;
            if encrypted_container <= 8 {
                report.add(Severity::Error, "polarity", format!(
                    "container block {} is not readable without the passphrase — \
                     it was written encrypted by a build that decided the class \
                     from key state instead of from its owner", addr));
            }
        } else if !is_container && parses_raw && clear_direction
            && reachable.map_or(false, |r| !r.contains(&addr))
        {
            // An orphan: allocated, but no current or retained tree reaches
            // it. Typically an old container node that only a generation now
            // out of retention held, and container nodes are plaintext by
            // design. It is not a live volume block, it is reported as an
            // orphan by the bitmap check, and repair frees it. As an Error
            // here it also read as an incomplete walk, so repair refused, or
            // skipped freeing it after its commit (t-2156).
            orphans_in_clear += 1;
        } else if !is_container && parses_raw && clear_direction {
            // Not corruption. The block is intact and its content is correct;
            // what is wrong is that anyone can read it.
            in_the_clear += 1;
            if in_the_clear <= 8 {
                report.add(Severity::Error, "polarity", format!(
                    "block {} belongs to an encrypted volume but is on disk in \
                     the clear; rewriting it does not take that back", addr));
            }
        }
    }

    if encrypted_container > 8 {
        report.add(Severity::Error, "polarity", format!(
            "... and {} more container blocks unreadable without the passphrase",
            encrypted_container - 8));
    }
    if in_the_clear > 8 {
        report.add(Severity::Error, "polarity", format!(
            "... and {} more volume blocks on disk in the clear", in_the_clear - 8));
    }
    if orphans_in_clear > 0 {
        report.add(Severity::Warning, "polarity", format!(
            "{} unreachable block(s) above the encryption frontier are in the clear; \
             they are orphans (see the bitmap findings), not live volume blocks, \
             and repair frees them", orphans_in_clear));
    }
    if encrypted_container == 0 && in_the_clear == 0 {
        // Precisely what was checked, and nothing more. The test is whether a
        // block parses as a B-tree node, so it covers metadata and says
        // nothing at all about file data: a data block fails that parse in
        // either class, so a volume whose contents are on the platter in the
        // clear passes this pass. Claiming "every block" here would make the
        // report the evidence for a security property it cannot see.
        report.add(Severity::Info, "polarity", format!(
            "every metadata node above block {} is stored in the class its owner \
             declared (file data is not covered — a data block reads the same \
             either way)", first));
    }
}

// ── Container keybag audit ──────────────────────────────────────────

/// Audit the v2 container keybag the superblock points at (FINDING 5).
///
/// Three checks, each against the primary block first:
///
/// - the primary must be readable at all — a lost primary is redundancy loss
///   and stays an error even when the mirror is intact, but the message says
///   which;
/// - when the checkpoint recorded `ckb_crc32c` (every commit since the field
///   exists), the primary's bytes must match it. One mismatch is NOT
///   corruption: a rekey that crashed after its barrier but before the slot
///   write leaves a durable CKB NEWER than the checkpoint that names it. That
///   downgrades to a warning — the keybag parses, its generation is ahead of
///   `sb.ckb_generation`, and any commit re-vouches it. A mismatch at or
///   behind the checkpoint's generation stays the hard error, reported with
///   the mirror named as the fallback, which is what it is for;
/// - at least one of primary or mirror must parse as a `ContainerKeybag`.
///
/// The last failure costs the keybag *locators*, not the volumes: every
/// volume record carries its own `keybag_block`/`vkb_mirror`, so unlock and
/// reachability pinning keep working — the message says so, because "CKB
/// unreadable" otherwise sounds like "your data is gone".
pub fn audit_container_keybag(dev: &BlockDevice, sb: &Superblock, report: &mut FsckReport) {
    use crate::block::zero_block;

    if sb.ckb_block == 0 || sb.ckb_block == BLOCK_ADDR_INVALID {
        return;
    }

    let mut primary = zero_block();
    if dev.read_block_raw(sb.ckb_block, &mut primary).is_err() {
        // Redundancy loss either way — but say whether the fallback is
        // still there, because "check the mirror" and "the locators are
        // gone" are very different afternoons.
        let mirror_ok = sb.ckb_mirror != 0 && sb.ckb_mirror != BLOCK_ADDR_INVALID && {
            let mut mirror = zero_block();
            dev.read_block_raw(sb.ckb_mirror, &mut mirror).is_ok()
                && crate::crypto::ContainerKeybag::from_block(&mirror).is_ok()
        };
        report.add(Severity::Error, "container_keybag", format!(
            "container keybag block {} is unreadable; the mirror at block {} {}",
            sb.ckb_block, sb.ckb_mirror,
            if mirror_ok {
                "still parses — the locators survive, the redundancy does not"
            } else {
                "is also lost"
            }));
        return;
    }

    if sb.ckb_crc32c != 0 {
        let actual = crate::checksum::crc32c(&primary);
        if actual != sb.ckb_crc32c {
            let newer_than_checkpoint = crate::crypto::ContainerKeybag::from_block(&primary)
                .ok()
                .filter(|ckb| ckb.generation() > sb.ckb_generation);
            match newer_than_checkpoint {
                Some(ckb) => report.add(Severity::Warning, "container_keybag", format!(
                    "container keybag at block {} is generation {}, newer than \
                     the checkpoint's generation {} — a rekey crashed after its \
                     keybag writes were durable but before the slot write. The \
                     keybag is intact; any commit re-vouches it",
                    sb.ckb_block, ckb.generation(), sb.ckb_generation)),
                None => report.add(Severity::Error, "container_keybag", format!(
                    "container keybag at block {} does not match the checkpoint \
                     (recorded {:#010x}, found {:#010x}); the mirror at block {} \
                     is the fallback",
                    sb.ckb_block, sb.ckb_crc32c, actual, sb.ckb_mirror)),
            }
        }
    }

    let primary_parses = crate::crypto::ContainerKeybag::from_block(&primary).is_ok();
    let mut mirror_parses = false;
    if sb.ckb_mirror != 0 && sb.ckb_mirror != BLOCK_ADDR_INVALID {
        let mut mirror = zero_block();
        if dev.read_block_raw(sb.ckb_mirror, &mut mirror).is_ok() {
            mirror_parses = crate::crypto::ContainerKeybag::from_block(&mirror).is_ok();
        }
    }
    if !primary_parses && !mirror_parses {
        report.add(Severity::Error, "container_keybag", format!(
            "neither the container keybag at block {} nor its mirror at block \
             {} parses — the per-volume keybag locators are lost. The volumes \
             themselves still open: each volume record carries its own \
             keybag_block and vkb_mirror",
            sb.ckb_block, sb.ckb_mirror));
    }
}
