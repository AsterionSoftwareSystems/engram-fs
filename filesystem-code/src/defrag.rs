/// Defragmentation analysis and engine.
///
/// Analyzes extent fragmentation across all file inodes in a volume
/// and provides offline defragmentation (extent consolidation).
///
/// Design: offline-only, matching the compression model (Sprint 10).
/// Compressed files are skipped (layout is already optimal).
/// Shared blocks (snapshots/clones, rc > 1) are handled naturally
/// by CoW semantics — old blocks stay for other references.

use crate::allocator::Allocator;
use crate::block::{BlockAddress, BlockDevice, BLOCK_SIZE};
use crate::btree::BTree;
use crate::inode::{read_extent_overflow, Inode, InodeId, InodeType};
use crate::omap::ObjectMap;

// ── Analysis types ──────────────────────────────────────────────────

/// Fragmentation info for a single file.
#[derive(Debug, Clone)]
pub struct FragInfo {
    pub inode_id: InodeId,
    pub total_blocks: u64,
    pub extent_count: usize,
    pub is_compressed: bool,
    /// False when the extent list could not be read in full, so nothing here
    /// describes the file's real layout. A file whose overflow chain is
    /// damaged has an unknown number of extents, never zero.
    pub analyzed: bool,
}

/// Fragmentation report for an entire volume.
#[derive(Debug)]
pub struct FragReport {
    pub total_files: u64,
    pub fragmented_files: u64,
    pub total_extents: u64,
    pub ideal_extents: u64,
    pub compressed_skipped: u64,
    /// Files whose layout could not be determined. Counted apart from
    /// `fragmented_files` because "not measured" is not "fine".
    pub unanalyzable: u64,
    /// Every file worth defragmenting, most fragmented first — not a top-N.
    /// `Display` shows the head of it; `defrag_volume` walks all of it.
    pub top_fragmented: Vec<FragInfo>,
}

/// How many entries the printed report lists. Only the printing is capped.
const REPORT_ROWS: usize = 20;

impl std::fmt::Display for FragReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Fragmentation Report")?;
        writeln!(f, "  Total files:           {}", self.total_files)?;
        writeln!(f, "  Fragmented files:      {} (>{} extents)", self.fragmented_files, DEFAULT_THRESHOLD)?;
        writeln!(f, "  Total extents:         {}", self.total_extents)?;
        writeln!(f, "  Ideal extents:         {}", self.ideal_extents)?;
        writeln!(f, "  Compressed (skipped):  {}", self.compressed_skipped)?;
        if self.unanalyzable > 0 {
            writeln!(f, "  Layout unreadable:     {} (extent list damaged — run fsck)", self.unanalyzable)?;
        }
        if !self.top_fragmented.is_empty() {
            writeln!(f, "  Most fragmented files ({} of {}):",
                self.top_fragmented.len().min(REPORT_ROWS), self.top_fragmented.len())?;
            for info in self.top_fragmented.iter().take(REPORT_ROWS) {
                if !info.analyzed {
                    writeln!(f, "    inode {:>6}: extents unknown, layout unreadable", info.inode_id)?;
                    continue;
                }
                writeln!(f, "    inode {:>6}: {} extents, {} blocks{}",
                    info.inode_id, info.extent_count, info.total_blocks,
                    if info.is_compressed { " [compressed]" } else { "" })?;
            }
        }
        Ok(())
    }
}

/// Default threshold: files with >= 4 extents and >= 16 blocks.
pub const DEFAULT_THRESHOLD: usize = 4;
const MIN_BLOCKS_FOR_DEFRAG: u64 = 16;

// ── Analysis engine ─────────────────────────────────────────────────

/// Analyze fragmentation across all file inodes in a volume.
///
/// Walks the inode B-tree via omap, counts extents per file,
/// and builds a report with the top-N most fragmented files.
pub fn analyze_fragmentation(
    dev: &BlockDevice,
    inode_tree_root: BlockAddress,
    omap: &ObjectMap,
    threshold: usize,
) -> Result<FragReport, String> {
    let tree = BTree::with_root(inode_tree_root);
    let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut node_blocks: Vec<BlockAddress> = Vec::new();

    tree.walk_all_with_omap(dev, omap, &mut node_blocks, |key, value| {
        entries.push((key.to_vec(), value.to_vec()));
        Ok(())
    }).map_err(|e| format!("inode tree walk: {}", e))?;

    let mut total_files: u64 = 0;
    let mut fragmented_files: u64 = 0;
    let mut total_extents: u64 = 0;
    let mut ideal_extents: u64 = 0;
    let mut compressed_skipped: u64 = 0;
    let mut unanalyzable: u64 = 0;
    let mut all_frag: Vec<FragInfo> = Vec::new();

    for (key, value) in &entries {
        if key.len() < 8 {
            continue;
        }
        let inode_id = u64::from_le_bytes(key[..8].try_into().unwrap());

        let (mut inode, overflow) = match Inode::from_bytes_ext(value) {
            Ok(r) => r,
            Err(_) => continue,
        };

        // Only analyze regular files.
        if inode.inode_type != InodeType::File {
            continue;
        }

        total_files += 1;

        // Past MAX_INLINE_EXTENTS the extent list lives in a chain of overflow
        // blocks and `from_bytes_ext` hands back an inode with *no* extents.
        // Reading that as the layout reported the single most fragmented file
        // on the volume as zero extents over zero blocks: excluded from the
        // fragmented count, excluded from the listing by the `>= 2` filter,
        // and never picked up by `defrag_volume`. The analysis was blind
        // exactly where it mattered most.
        let mut analyzed = true;
        if let Some(addr) = overflow {
            // The analysis walk reads whatever slot the tree it was handed
            // lives on — same class as the walk itself, which this function's
            // `BTree::with_root` puts on the default. A volume off slot 1
            // needs the key threaded through analyze_fragmentation's callers.
            match read_extent_overflow(dev, addr, crate::block::KEY_VOLUME_DEFAULT) {
                Ok(exts) => inode.extents = exts,
                // The chain is unreadable — bad magic, a broken checksum, a
                // loop. The file's layout is unknown, which is not the same as
                // optimal, so it is reported and left alone rather than
                // silently passing as contiguous.
                Err(_) => analyzed = false,
            }
        }

        if !analyzed {
            unanalyzable += 1;
            all_frag.push(FragInfo {
                inode_id,
                total_blocks: 0,
                extent_count: 0,
                is_compressed: inode.is_compressed(),
                analyzed: false,
            });
            continue;
        }
        // Count only physical extents (exclude holes) for fragmentation analysis.
        let ext_count = inode.extents.iter().filter(|e| !e.is_hole()).count();
        let blocks = inode.total_blocks();
        total_extents += ext_count as u64;

        // Ideal: 1 extent per file (if it has data).
        if blocks > 0 {
            ideal_extents += 1;
        }

        let compressed = inode.is_compressed();
        if compressed {
            compressed_skipped += 1;
        }

        let info = FragInfo {
            inode_id,
            total_blocks: blocks,
            extent_count: ext_count,
            is_compressed: compressed,
            analyzed: true,
        };

        // Count as fragmented if above threshold and large enough.
        if ext_count >= threshold && blocks >= MIN_BLOCKS_FOR_DEFRAG && !compressed {
            fragmented_files += 1;
        }

        all_frag.push(info);
    }

    // Unmeasured files first, then by extent count. `defrag_volume` consumes
    // this whole list: truncating it here to 20 quietly capped how many files
    // one defrag pass would ever touch, however many needed it.
    all_frag.sort_by(|a, b| a.analyzed.cmp(&b.analyzed).then(b.extent_count.cmp(&a.extent_count)));
    let top_fragmented: Vec<FragInfo> = all_frag.into_iter()
        .filter(|f| !f.analyzed || (f.extent_count >= 2 && f.total_blocks > 0))
        .collect();

    Ok(FragReport {
        total_files,
        fragmented_files,
        total_extents,
        ideal_extents,
        compressed_skipped,
        unanalyzable,
        top_fragmented,
    })
}

// ── Defragmentation types ───────────────────────────────────────────

/// Result of defragmenting a single file.
#[derive(Debug)]
pub struct DefragResult {
    pub inode_id: InodeId,
    pub old_extents: usize,
    pub new_extents: usize,
    pub blocks_moved: u64,
    pub skipped: bool,
    pub reason: Option<String>,
}

/// Result of defragmenting all qualifying files in a volume.
#[derive(Debug)]
pub struct DefragVolumeReport {
    pub files_analyzed: u64,
    pub files_defragged: u64,
    pub files_skipped: u64,
    pub total_blocks_moved: u64,
    pub total_old_extents: u64,
    pub total_new_extents: u64,
    pub results: Vec<DefragResult>,
}

impl std::fmt::Display for DefragVolumeReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Defragmentation Report")?;
        writeln!(f, "  Files analyzed:        {}", self.files_analyzed)?;
        writeln!(f, "  Files defragmented:    {}", self.files_defragged)?;
        writeln!(f, "  Files skipped:         {}", self.files_skipped)?;
        writeln!(f, "  Blocks moved:          {} ({} bytes)",
            self.total_blocks_moved, self.total_blocks_moved * BLOCK_SIZE as u64)?;
        writeln!(f, "  Extents before:        {}", self.total_old_extents)?;
        writeln!(f, "  Extents after:         {}", self.total_new_extents)?;
        Ok(())
    }
}

// ── Defrag engine ───────────────────────────────────────────────────

/// Defragment a single file by consolidating its extents.
///
/// Algorithm:
/// 1. Load inode. Skip if compressed, directory, symlink, or <= 1 extent.
/// 2. Allocate contiguous run(s) for total_blocks.
/// 3. Copy data from old extents to new contiguous blocks.
/// 4. Replace inode's extents with new list.
/// 5. Unref old block addresses (rc > 1 keeps them for snapshots).
/// 6. Store updated inode.
pub fn defrag_file(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut crate::volume::Volume,
    omap: &mut ObjectMap,
    inode_id: InodeId,
    sampling_factor: u64,
    dry_run: bool,
) -> Result<DefragResult, String> {
    use crate::block::zero_block;
    use crate::inode::Extent;

    let inode = vol.get_inode_with_omap(dev, omap, inode_id)
        .map_err(|e| format!("get inode {}: {}", inode_id, e))?;

    // Skip non-files.
    if inode.inode_type != InodeType::File {
        return Ok(DefragResult {
            inode_id,
            old_extents: inode.extents.len(),
            new_extents: inode.extents.len(),
            blocks_moved: 0,
            skipped: true,
            reason: Some("not a file".into()),
        });
    }

    // Skip compressed files.
    if inode.is_compressed() {
        return Ok(DefragResult {
            inode_id,
            old_extents: inode.extents.len(),
            new_extents: inode.extents.len(),
            blocks_moved: 0,
            skipped: true,
            reason: Some("compressed".into()),
        });
    }

    // Skip per-file-encrypted files: the XTS tweak is the block address, so a
    // raw block copy to a new address stores ciphertext that decrypts to
    // garbage. Defragmenting these would corrupt the whole file.
    if inode.is_encrypted() {
        return Ok(DefragResult {
            inode_id,
            old_extents: inode.extents.len(),
            new_extents: inode.extents.len(),
            blocks_moved: 0,
            skipped: true,
            reason: Some("encrypted".into()),
        });
    }

    // Skip sparse files (hole extents can't be defragmented).
    if inode.is_sparse() {
        return Ok(DefragResult {
            inode_id,
            old_extents: inode.extents.len(),
            new_extents: inode.extents.len(),
            blocks_moved: 0,
            skipped: true,
            reason: Some("sparse".into()),
        });
    }

    // Skip files sharing blocks with a snapshot or a clone. Copying those to a
    // fresh contiguous run and unreffing the originals does not move them: the
    // other reference holds them where they are, so the volume ends up storing
    // the data twice. A defragmenter that doubles the space a file occupies is
    // not one, and the caller asked to compact, not to unshare.
    if inode.all_block_addrs().any(|a| alloc.is_shared(a).unwrap_or(false)) {
        return Ok(DefragResult {
            inode_id,
            old_extents: inode.extents.len(),
            new_extents: inode.extents.len(),
            blocks_moved: 0,
            skipped: true,
            reason: Some("shared with a snapshot or clone".into()),
        });
    }

    let old_extents = inode.extents.len();
    let total_blocks = inode.total_blocks();

    // Skip if already contiguous or empty.
    if old_extents <= 1 || total_blocks == 0 {
        return Ok(DefragResult {
            inode_id,
            old_extents,
            new_extents: old_extents,
            blocks_moved: 0,
            skipped: true,
            reason: Some("already contiguous".into()),
        });
    }

    if dry_run {
        return Ok(DefragResult {
            inode_id,
            old_extents,
            new_extents: 1, // ideal
            blocks_moved: total_blocks,
            skipped: false,
            reason: None,
        });
    }

    // Collect all old block addresses.
    let old_addrs: Vec<BlockAddress> = inode.all_block_addrs().collect();

    // Verify every source block against its recorded CRC before anything
    // moves. The copy below records a fresh CRC of what it read, so copying
    // a rotted block laundered the rot into a new block that then verified
    // clean (t-2153). On a mismatch the file stays as it is, where a read or
    // a scrub still reports the damage. It is a skip, not an error, so one
    // damaged file does not end the pass for every file after it (Jim's
    // review of PR #10).
    for &old_addr in &old_addrs {
        if let Err(e) = crate::volume::verify_data_block(dev, alloc, old_addr, None, vol.key_id()) {
            return Ok(DefragResult {
                inode_id,
                old_extents: inode.extents.len(),
                new_extents: inode.extents.len(),
                blocks_moved: 0,
                skipped: true,
                reason: Some(format!("block {} failed verification: {}", old_addr, e)),
            });
        }
    }

    // Allocate contiguous run(s).
    let runs = alloc.alloc_run(total_blocks)
        .map_err(|e| format!("alloc_run for inode {}: {}", inode_id, e))?;

    // Build flat list of new addresses.
    let mut new_addrs: Vec<BlockAddress> = Vec::with_capacity(total_blocks as usize);
    for &(start, count) in &runs {
        for offset in 0..count {
            new_addrs.push(start + offset);
        }
    }

    // Copy data from old blocks to new blocks.
    // Copy each block verbatim — data blocks carry no checksum footer.
    // Both ends of the copy are this volume's blocks, so both use its key.
    // Reading through another slot would decrypt with the wrong key and write
    // the garbage back under the right one — a defragmenter that destroys the
    // file it is tidying.
    let key = vol.key_id();
    for (i, &old_addr) in old_addrs.iter().enumerate() {
        let mut buf = zero_block();
        dev.read_block_keyed(old_addr, &mut buf, key)
            .map_err(|e| format!("read block {}: {}", old_addr, e))?;

        let new_addr = new_addrs[i];
        dev.write_block_keyed(new_addr, &buf, key)
            .map_err(|e| format!("write block {}: {}", new_addr, e))?;

        // Data checksums are recorded out-of-band, keyed by address, so moving
        // a block moves which address must be covered. Writing the block raw
        // left the sampled subset describing where the data used to be: the
        // new address either had no entry, or — worse — still carried one from
        // whatever previously lived at that block, which scrub would report as
        // corruption of a file that is perfectly intact.
        crate::cow::record_block_checksum(dev, alloc, new_addr, &buf, sampling_factor, key);
    }

    // Build new extent list from allocated runs.
    let new_extents: Vec<Extent> = runs.iter()
        .map(|&(start, count)| Extent { start, count })
        .collect();
    let new_extent_count = new_extents.len();

    // Update inode with new extents.
    let mut updated = inode.clone();
    updated.extents = new_extents;

    // Store updated inode.
    vol.update_inode_with_omap(dev, alloc, omap, &updated)
        .map_err(|e| format!("update inode {}: {}", inode_id, e))?;

    // Unref old blocks. If shared (rc > 1), they stay for snapshots/clones.
    for &old_addr in &old_addrs {
        alloc.unref_block(old_addr)
            .map_err(|e| format!("unref block {}: {}", old_addr, e))?;
    }

    Ok(DefragResult {
        inode_id,
        old_extents,
        new_extents: new_extent_count,
        blocks_moved: total_blocks,
        skipped: false,
        reason: None,
    })
}

/// Defragment all qualifying files in a volume.
pub fn defrag_volume(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut crate::volume::Volume,
    omap: &mut ObjectMap,
    threshold: usize,
    sampling_factor: u64,
    dry_run: bool,
) -> Result<DefragVolumeReport, String> {
    // First, analyze to find fragmented files.
    let report = analyze_fragmentation(dev, vol.inode_tree_root(), omap, threshold)?;

    let mut vol_report = DefragVolumeReport {
        files_analyzed: report.total_files,
        files_defragged: 0,
        files_skipped: 0,
        total_blocks_moved: 0,
        total_old_extents: 0,
        total_new_extents: 0,
        results: Vec::new(),
    };

    // Defrag files that exceed threshold.
    for info in &report.top_fragmented {
        // A file whose extent list would not read is not a defrag candidate;
        // its zeroed counters mean "unknown", and rewriting a layout nobody
        // could measure is how a repair tool loses data.
        if !info.analyzed {
            vol_report.files_skipped += 1;
            continue;
        }
        if info.is_compressed || info.extent_count < threshold || info.total_blocks < MIN_BLOCKS_FOR_DEFRAG {
            continue;
        }

        let result = defrag_file(dev, alloc, vol, omap, info.inode_id, sampling_factor, dry_run)?;

        if result.skipped {
            vol_report.files_skipped += 1;
        } else {
            vol_report.files_defragged += 1;
            vol_report.total_blocks_moved += result.blocks_moved;
            vol_report.total_old_extents += result.old_extents as u64;
            vol_report.total_new_extents += result.new_extents as u64;
        }

        vol_report.results.push(result);
    }

    Ok(vol_report)
}

#[cfg(test)]
#[path = "defrag_test.rs"]
mod tests;
