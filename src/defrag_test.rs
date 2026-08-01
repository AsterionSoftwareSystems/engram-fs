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
