use super::*;
use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::inode::{Extent, InodeType, ROOT_INODE};
use crate::omap::{ObjectMap, OID_FIRST};
use crate::volume::Volume;
use tempfile::TempDir;

/// Set up a test image with a formatted volume.
fn setup_volume(block_count: u64) -> (
    TempDir,
    BlockDevice,
    Allocator,
    Volume,
    ObjectMap,
    crate::superblock::Superblock,
) {
    use crate::bitmap::bitmap_blocks_needed;
    use crate::spaceherd::cib_blocks_needed;
    use crate::allocator::refcount_blocks_needed;
    use crate::checkpoint::FIRST_DATA_BLOCK;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("defrag.img");
    let mut dev = BlockDevice::create(&path, block_count).unwrap();

    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(block_count);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(block_count);
    let refcount_start = cib_start + cib_blocks;
    let refcount_blocks = refcount_blocks_needed(block_count);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, block_count, cib_start);

    for _ in 0..metadata_blocks {
        alloc.alloc().unwrap();
    }

    let mut omap = ObjectMap::new(OID_FIRST);
    let vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut omap, 1, "root", 0, 0).unwrap();

    let mut sb = crate::superblock::Superblock::new(
        block_count, bitmap_start, refcount_start,
        vol.inode_tree_root(), vol.record.next_inode_id,
    );
    sb.cib_start = cib_start;
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    sb.sampling_factor = 64;

    (dir, dev, alloc, vol, omap, sb)
}

/// Helper: create a file via the proper API, then update its extents manually.
fn create_fragmented_file(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    name: &str,
    extents: Vec<Extent>,
    data_blocks: &[(BlockAddress, &[u8; BLOCK_SIZE])],
) -> InodeId {
    let file = vol.create_inode_with_omap(dev, alloc, omap, InodeType::File).unwrap();
    vol.add_dir_entry_with_omap(dev, alloc, omap, ROOT_INODE, name, file.id, InodeType::File).unwrap();

    // Write data to the allocated blocks.
    for &(addr, buf) in data_blocks {
        dev.write_block(addr, buf).unwrap();
    }

    // Update inode with custom extents.
    let mut updated = file;
    let total_blocks: u64 = extents.iter().map(|e| e.count).sum();
    updated.extents = extents;
    updated.size = total_blocks * BLOCK_SIZE as u64;
    vol.update_inode_with_omap(dev, alloc, omap, &updated).unwrap();

    updated.id
}

// ── Analysis tests ──────────────────────────────────────────────────

#[test]
fn analyze_empty_volume() {
    let (_dir, dev, _alloc, vol, omap, _sb) = setup_volume(512);
    let report = analyze_fragmentation(&dev, vol.inode_tree_root(), &omap, DEFAULT_THRESHOLD).unwrap();
    assert_eq!(report.total_files, 0);
    assert_eq!(report.fragmented_files, 0);
    assert_eq!(report.total_extents, 0);
}

#[test]
fn analyze_contiguous_file() {
    let (_dir, dev, mut alloc, mut vol, mut omap, _sb) = setup_volume(1024);

    // Single contiguous extent of 20 blocks.
    let run = alloc.alloc_run(20).unwrap();
    let extents: Vec<Extent> = run.iter().map(|&(s, c)| Extent { start: s, count: c }).collect();
    create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap, "contig.dat", extents, &[]);

    let report = analyze_fragmentation(&dev, vol.inode_tree_root(), &omap, DEFAULT_THRESHOLD).unwrap();
    assert_eq!(report.total_files, 1);
    assert_eq!(report.fragmented_files, 0);
}

#[test]
fn analyze_fragmented_file() {
    let (_dir, dev, mut alloc, mut vol, mut omap, _sb) = setup_volume(2048);

    // 20 separate single-block extents.
    let mut extents = Vec::new();
    for _ in 0..20 {
        let addr = alloc.alloc().unwrap();
        extents.push(Extent { start: addr, count: 1 });
    }
    create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap, "frag.dat", extents, &[]);

    let report = analyze_fragmentation(&dev, vol.inode_tree_root(), &omap, DEFAULT_THRESHOLD).unwrap();
    assert_eq!(report.total_files, 1);
    assert_eq!(report.fragmented_files, 1);
    assert_eq!(report.total_extents, 20);
    assert!(!report.top_fragmented.is_empty());
    assert_eq!(report.top_fragmented[0].extent_count, 20);
}

#[test]
fn analyze_threshold_filtering() {
    let (_dir, dev, mut alloc, mut vol, mut omap, _sb) = setup_volume(2048);

    // 3 extents, 20 blocks total.
    let mut extents = Vec::new();
    for blocks in [8u64, 6, 6] {
        let run = alloc.alloc_run(blocks).unwrap();
        for &(start, count) in &run {
            extents.push(Extent { start, count });
        }
    }
    create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap, "mild.dat", extents, &[]);

    // Threshold 4: NOT fragmented (3 < 4).
    let report = analyze_fragmentation(&dev, vol.inode_tree_root(), &omap, 4).unwrap();
    assert_eq!(report.fragmented_files, 0);

    // Threshold 2: IS fragmented (3 >= 2).
    let report = analyze_fragmentation(&dev, vol.inode_tree_root(), &omap, 2).unwrap();
    assert_eq!(report.fragmented_files, 1);
}

// ── Defrag engine tests ─────────────────────────────────────────────

#[test]
fn defrag_reduces_extents() {
    let (_dir, dev, mut alloc, mut vol, mut omap, sb) = setup_volume(4096);

    // Allocate interleaved file + gap blocks to force fragmentation.
    let mut file_addrs = Vec::new();
    let mut gap_addrs = Vec::new();
    for _ in 0..20 {
        let file_block = alloc.alloc().unwrap();
        file_addrs.push(file_block);
        let gap = alloc.alloc().unwrap();
        gap_addrs.push(gap);
    }
    // Free gaps to create holes.
    for addr in gap_addrs {
        alloc.unref_block(addr).unwrap();
    }

    let extents: Vec<Extent> = file_addrs.iter().map(|&a| Extent { start: a, count: 1 }).collect();

    // Write data to each block.
    for (i, &addr) in file_addrs.iter().enumerate() {
        let mut buf = crate::block::zero_block();
        buf[0] = 0xAA;
        buf[1] = i as u8;
        dev.write_block(addr, &buf).unwrap();
    }

    let file_id = create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap, "frag.dat", extents, &[]);

    // Defrag.
    let result = defrag_file(&dev, &mut alloc, &mut vol, &mut omap,
        file_id, sb.sampling_factor, false).unwrap();

    assert!(!result.skipped);
    assert_eq!(result.old_extents, 20);
    assert!(result.new_extents < result.old_extents, "should have fewer extents after defrag");
    assert_eq!(result.blocks_moved, 20);

    // Verify data integrity.
    let defragged = vol.get_inode_with_omap(&dev, &omap, file_id).unwrap();
    let new_addrs: Vec<BlockAddress> = defragged.all_block_addrs().collect();
    assert_eq!(new_addrs.len(), 20);
    for (i, &addr) in new_addrs.iter().enumerate() {
        let mut buf = crate::block::zero_block();
        dev.read_block(addr, &mut buf).unwrap();
        assert_eq!(buf[0], 0xAA, "block {} data mismatch byte 0", i);
        assert_eq!(buf[1], i as u8, "block {} data mismatch byte 1", i);
    }
}

#[test]
fn defrag_skips_contiguous_file() {
    let (_dir, dev, mut alloc, mut vol, mut omap, sb) = setup_volume(1024);

    let run = alloc.alloc_run(10).unwrap();
    let extents: Vec<Extent> = run.iter().map(|&(s, c)| Extent { start: s, count: c }).collect();
    let file_id = create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap, "clean.dat", extents, &[]);

    let result = defrag_file(&dev, &mut alloc, &mut vol, &mut omap,
        file_id, sb.sampling_factor, false).unwrap();
    assert!(result.skipped);
    assert_eq!(result.reason, Some("already contiguous".into()));
}

#[test]
fn defrag_dry_run_no_side_effects() {
    let (_dir, dev, mut alloc, mut vol, mut omap, sb) = setup_volume(2048);

    let mut extents = Vec::new();
    for _ in 0..20 {
        let addr = alloc.alloc().unwrap();
        extents.push(Extent { start: addr, count: 1 });
    }
    let file_id = create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap, "dry.dat", extents, &[]);

    let free_before = alloc.free_count();

    let result = defrag_file(&dev, &mut alloc, &mut vol, &mut omap,
        file_id, sb.sampling_factor, true).unwrap();

    assert!(!result.skipped);
    assert_eq!(result.old_extents, 20);
    assert_eq!(result.new_extents, 1);
    assert_eq!(alloc.free_count(), free_before);
}

// ── What the analysis could not see ─────────────────────────────────

/// A file past `MAX_INLINE_EXTENTS` keeps its extent list in overflow blocks,
/// and the inode record itself then carries none. The analysis read that
/// record and stopped, so the worst-fragmented file on the volume reported
/// zero extents over zero blocks and fell out of every filter downstream —
/// certified as nothing to do, precisely because there was too much to do.
#[test]
fn a_file_with_more_extents_than_fit_inline_is_still_measured() {
    use crate::inode::MAX_INLINE_EXTENTS;

    let (_d, dev, mut alloc, mut vol, mut omap, _sb) = setup_volume(4096);

    let count = MAX_INLINE_EXTENTS + 50;
    let mut extents = Vec::with_capacity(count);
    let buf = [0xABu8; BLOCK_SIZE];
    for _ in 0..count {
        let addr = alloc.alloc().unwrap();
        dev.write_block(addr, &buf).unwrap();
        extents.push(Extent { start: addr, count: 1 });
    }

    let id = create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap,
        "shattered", extents, &[]);

    let report = analyze_fragmentation(&dev, vol.inode_tree_root(), &omap, DEFAULT_THRESHOLD).unwrap();

    assert_eq!(report.fragmented_files, 1, "the file must count as fragmented");
    assert_eq!(report.unanalyzable, 0, "its overflow chain is intact and readable");
    let info = report.top_fragmented.iter().find(|f| f.inode_id == id)
        .expect("the most fragmented file must appear in the listing");
    assert!(info.analyzed);
    assert_eq!(info.extent_count, count, "every extent counts, not just the inline ones");
    assert_eq!(info.total_blocks, count as u64);
}

/// The listing feeds `defrag_volume`, so capping it at 20 capped how many
/// files one pass would ever repair — silently, while reporting success.
#[test]
fn the_listing_is_not_truncated_to_twenty_files() {
    let (_d, dev, mut alloc, mut vol, mut omap, _sb) = setup_volume(4096);

    let buf = [0x5Au8; BLOCK_SIZE];
    for n in 0..25 {
        let mut extents = Vec::new();
        for _ in 0..DEFAULT_THRESHOLD.max(4) + 1 {
            let start = alloc.alloc_run(4).unwrap()[0].0;
            for o in 0..4 { dev.write_block(start + o, &buf).unwrap(); }
            extents.push(Extent { start, count: 4 });
        }
        create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap,
            &format!("frag-{}", n), extents, &[]);
    }

    let report = analyze_fragmentation(&dev, vol.inode_tree_root(), &omap, DEFAULT_THRESHOLD).unwrap();
    assert_eq!(report.fragmented_files, 25);
    assert_eq!(report.top_fragmented.len(), 25, "all 25 candidates, not the first 20");
}

/// Defragmenting a file whose blocks a snapshot also holds copies the data to
/// a fresh run while the snapshot keeps the original where it is. Nothing
/// moves and the volume stores the file twice, so the compaction tool spends
/// space instead of reclaiming it.
#[test]
fn a_file_sharing_blocks_is_left_alone() {
    let (_d, dev, mut alloc, mut vol, mut omap, _sb) = setup_volume(4096);

    let buf = [0x11u8; BLOCK_SIZE];
    let mut extents = Vec::new();
    for _ in 0..5 {
        let start = alloc.alloc_run(4).unwrap()[0].0;
        for o in 0..4 { dev.write_block(start + o, &buf).unwrap(); }
        extents.push(Extent { start, count: 4 });
    }
    let shared_addr = extents[0].start;
    let id = create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap,
        "cloned", extents, &[]);

    // A second reference, as a snapshot or a reflink clone would take.
    alloc.ref_block(shared_addr).unwrap();
    let before = alloc.refcount(shared_addr).unwrap();

    let r = defrag_file(&dev, &mut alloc, &mut vol, &mut omap, id, 64, false).unwrap();
    assert!(r.skipped, "a shared file must not be rewritten");
    assert_eq!(r.blocks_moved, 0);
    assert_eq!(alloc.refcount(shared_addr).unwrap(), before, "the sharing is untouched");
}

/// Data checksums are keyed by block address, so relocating a block has to
/// carry its checksum to the new address. Writing the copy raw left the
/// recorded set pointing at where the data used to be.
#[test]
fn a_moved_block_takes_its_checksum_with_it() {
    use crate::integrity::is_sampled;

    let (_d, dev, mut alloc, mut vol, mut omap, _sb) = setup_volume(4096);

    let buf = [0x77u8; BLOCK_SIZE];
    let mut extents = Vec::new();
    for _ in 0..6 {
        let start = alloc.alloc_run(4).unwrap()[0].0;
        for o in 0..4 { dev.write_block(start + o, &buf).unwrap(); }
        extents.push(Extent { start, count: 4 });
    }
    let id = create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap,
        "moved", extents, &[]);

    let r = defrag_file(&dev, &mut alloc, &mut vol, &mut omap, id, 1, false).unwrap();
    assert!(!r.skipped);

    let inode = vol.get_inode_with_omap(&dev, &omap, id).unwrap();
    let want = crate::checksum::crc32c(&buf);
    let mut checked = 0;
    for addr in inode.all_block_addrs() {
        assert!(is_sampled(addr, 1));
        assert_eq!(alloc.block_checksum(&dev, addr), Some(want),
            "block {} moved without its checksum", addr);
        checked += 1;
    }
    assert_eq!(checked, 24);
}

/// t-2153 (Jim's PR #7 residual (c)): defrag copied blocks without checking
/// them and recorded a fresh CRC of what it read, so a rotted block came out
/// of defrag "clean". Rot here is a block whose bytes no longer match its
/// recorded CRC. Defrag must leave that file alone, and a read must still
/// report the damage afterwards.
#[test]
fn defrag_does_not_launder_a_rotted_block() {
    let (_dir, dev, mut alloc, mut vol, mut omap, sb) = setup_volume(4096);
    let mut file_addrs = Vec::new();
    let mut gap_addrs = Vec::new();
    for _ in 0..8 {
        file_addrs.push(alloc.alloc().unwrap());
        gap_addrs.push(alloc.alloc().unwrap());
    }
    for addr in gap_addrs { alloc.unref_block(addr).unwrap(); }
    let extents: Vec<Extent> = file_addrs.iter().map(|&a| Extent { start: a, count: 1 }).collect();
    for (i, &addr) in file_addrs.iter().enumerate() {
        let mut buf = crate::block::zero_block();
        buf[0] = 0xAA; buf[1] = i as u8;
        dev.write_block(addr, &buf).unwrap();
        let crc = crate::checksum::crc32c(&buf);
        // Block 3 has rotted since its CRC was recorded.
        alloc.record_checksum(addr, if i == 3 { crc ^ 1 } else { crc });
    }
    dev.sync().unwrap();
    let file_id = create_fragmented_file(&dev, &mut alloc, &mut vol, &mut omap, "rot.dat", extents, &[]);
    let size = vol.get_inode_with_omap(&dev, &omap, file_id).unwrap().size;
    assert!(vol.read_at_with_omap(&dev, &alloc, &omap, file_id, 0, size).is_err(), "rot must show before defrag");

    let r = defrag_file(&dev, &mut alloc, &mut vol, &mut omap, file_id, sb.sampling_factor, false);
    let after = vol.get_inode_with_omap(&dev, &omap, file_id).unwrap();
    // A skip, so the pass goes on with the next file.
    let r = r.expect("a rotted file is skipped, not an error that ends the pass");
    assert!(r.skipped && r.blocks_moved == 0, "defrag moved a file with a rotted block: {:?}", r.blocks_moved);
    assert!(r.reason.as_deref().map_or(false, |m| m.contains("failed verification")), "{:?}", r.reason);
    assert_eq!(after.all_block_addrs().collect::<Vec<_>>(), file_addrs, "extents changed");
    assert!(matches!(vol.read_at_with_omap(&dev, &alloc, &omap, file_id, 0, size),
        Err(crate::volume::VolumeError::DataChecksumMismatch { .. })), "the rot was laundered");
}
