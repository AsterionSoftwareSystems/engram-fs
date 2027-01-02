use super::*;
use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::checkpoint::FIRST_DATA_BLOCK;
use tempfile::TempDir;

fn setup(total_blocks: u64) -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("omap_test.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    // Reserve metadata blocks
    for _ in 0..FIRST_DATA_BLOCK + 2 {
        let _ = alloc.alloc();
    }
    (dir, dev, alloc)
}

#[test]
fn alloc_and_lookup() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut omap = ObjectMap::new(OID_FIRST);

    let oid = omap.alloc_oid(&mut dev, &mut alloc, 100).unwrap();
    assert_eq!(oid, 1);
    assert_eq!(omap.next_oid(), 2);

    let addr = omap.lookup(&mut dev, oid).unwrap();
    assert_eq!(addr, 100);
}

#[test]
fn lookup_nonexistent_fails() {
    let (_dir, mut dev, _alloc) = setup(200);
    let omap = ObjectMap::new(OID_FIRST);

    let result = omap.lookup(&mut dev, 999);
    assert!(matches!(result, Err(OmapError::NotFound { oid: 999 })));
}

#[test]
fn update_mapping() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut omap = ObjectMap::new(OID_FIRST);

    let oid = omap.alloc_oid(&mut dev, &mut alloc, 100).unwrap();

    // Update to new physical address
    let old = omap.update(&mut dev, &mut alloc, oid, 200).unwrap();
    assert_eq!(old, 100);

    let new_addr = omap.lookup(&mut dev, oid).unwrap();
    assert_eq!(new_addr, 200);
}

#[test]
fn delete_mapping() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut omap = ObjectMap::new(OID_FIRST);

    let oid = omap.alloc_oid(&mut dev, &mut alloc, 100).unwrap();
    let freed = omap.delete(&mut dev, &mut alloc, oid).unwrap();
    assert_eq!(freed, 100);

    // Lookup after delete should fail
    assert!(matches!(omap.lookup(&mut dev, oid), Err(OmapError::NotFound { .. })));
}

#[test]
fn multiple_mappings() {
    let (_dir, mut dev, mut alloc) = setup(300);
    let mut omap = ObjectMap::new(OID_FIRST);

    let mut oids = Vec::new();
    for i in 0..50 {
        let oid = omap.alloc_oid(&mut dev, &mut alloc, 1000 + i).unwrap();
        oids.push(oid);
    }

    // Verify all mappings
    for (i, &oid) in oids.iter().enumerate() {
        let addr = omap.lookup(&mut dev, oid).unwrap();
        assert_eq!(addr, 1000 + i as u64);
    }

    assert_eq!(omap.count(&mut dev).unwrap(), 50);
}

#[test]
fn for_each_iterates_all() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut omap = ObjectMap::new(OID_FIRST);

    for i in 0..10u64 {
        omap.alloc_oid(&mut dev, &mut alloc, 500 + i).unwrap();
    }

    let mut entries = Vec::new();
    omap.for_each(&mut dev, |oid, addr| {
        entries.push((oid, addr));
        true
    }).unwrap();

    assert_eq!(entries.len(), 10);
    // Should be sorted by OID (B-tree key order)
    for i in 0..10 {
        assert_eq!(entries[i].0, OID_FIRST + i as u64);
        assert_eq!(entries[i].1, 500 + i as u64);
    }
}

#[test]
fn reload_from_root() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut omap = ObjectMap::new(OID_FIRST);

    let oid1 = omap.alloc_oid(&mut dev, &mut alloc, 100).unwrap();
    let oid2 = omap.alloc_oid(&mut dev, &mut alloc, 200).unwrap();
    omap.flush(&mut dev, &mut alloc).unwrap();
    let root = omap.root();
    let next = omap.next_oid();

    // Recreate from root — simulates recovery
    let omap2 = ObjectMap::with_root(root, next);
    assert_eq!(omap2.lookup(&mut dev, oid1).unwrap(), 100);
    assert_eq!(omap2.lookup(&mut dev, oid2).unwrap(), 200);
}

#[test]
fn cow_update_preserves_old_physical_block() {
    // Simulates the core CoW workflow:
    // 1. OID 1 → physical block A
    // 2. Modify → allocate block B, update omap: OID 1 → B
    // 3. Old block A still exists (for snapshots/rollback)
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut omap = ObjectMap::new(OID_FIRST);

    let block_a = alloc.alloc().unwrap();
    let oid = omap.alloc_oid(&mut dev, &mut alloc, block_a).unwrap();

    // Write data to block A
    let mut data_a = crate::block::zero_block();
    data_a[0..5].copy_from_slice(b"old_v");
    dev.write_block(block_a, &data_a).unwrap();

    // "CoW": allocate new block, write new data, update omap
    let block_b = alloc.alloc().unwrap();
    let mut data_b = crate::block::zero_block();
    data_b[0..5].copy_from_slice(b"new_v");
    dev.write_block(block_b, &data_b).unwrap();

    let old = omap.update(&mut dev, &mut alloc, oid, block_b).unwrap();
    assert_eq!(old, block_a);

    // Current mapping points to new data
    let current = omap.lookup(&mut dev, oid).unwrap();
    assert_eq!(current, block_b);
    let mut read_buf = crate::block::zero_block();
    dev.read_block(current, &mut read_buf).unwrap();
    assert_eq!(&read_buf[0..5], b"new_v");

    // Old block still has original data (snapshot could reference it)
    dev.read_block(block_a, &mut read_buf).unwrap();
    assert_eq!(&read_buf[0..5], b"old_v");
}

// ── omap_diff tests ──────────────────────────────────────────────────

/// Helper: build an omap with the given (oid, phys_addr) pairs, flush to disk,
/// return the frozen root and next_oid for loading via `with_root()`.
fn build_frozen_omap(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    mappings: &[(ObjectId, BlockAddress)],
) -> (BlockAddress, ObjectId) {
    let next_oid = mappings.iter().map(|(oid, _)| oid + 1).max().unwrap_or(OID_FIRST);
    let mut omap = ObjectMap::new(OID_FIRST);
    // Force next_oid high enough so alloc_oid won't collide — use insert directly
    for &(oid, addr) in mappings {
        omap.insert(dev, alloc, oid, addr).unwrap();
    }
    omap.flush(dev, alloc).unwrap();
    (omap.root(), next_oid)
}

#[test]
fn omap_diff_identical_omaps() {
    let (_dir, dev, mut alloc) = setup(400);

    let mappings = vec![(1, 100), (2, 200), (3, 300)];
    let (root_a, next_a) = build_frozen_omap(&dev, &mut alloc, &mappings);
    let (root_b, next_b) = build_frozen_omap(&dev, &mut alloc, &mappings);

    let omap_a = ObjectMap::with_root(root_a, next_a);
    let omap_b = ObjectMap::with_root(root_b, next_b);

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();
    assert!(changes.is_empty(), "identical omaps should produce no diff");
}

#[test]
fn omap_diff_added_nodes() {
    let (_dir, dev, mut alloc) = setup(400);

    // A has OIDs 1,2; B has OIDs 1,2,3,4
    let (root_a, next_a) = build_frozen_omap(&dev, &mut alloc, &[(1, 100), (2, 200)]);
    let (root_b, next_b) = build_frozen_omap(
        &dev, &mut alloc, &[(1, 100), (2, 200), (3, 300), (4, 400)],
    );

    let omap_a = ObjectMap::with_root(root_a, next_a);
    let omap_b = ObjectMap::with_root(root_b, next_b);

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0], OmapChange::Added { oid: 3, physical: 300 });
    assert_eq!(changes[1], OmapChange::Added { oid: 4, physical: 400 });
}

#[test]
fn omap_diff_deleted_nodes() {
    let (_dir, dev, mut alloc) = setup(400);

    // A has OIDs 1,2,3; B has OID 2 only
    let (root_a, next_a) = build_frozen_omap(
        &dev, &mut alloc, &[(1, 100), (2, 200), (3, 300)],
    );
    let (root_b, next_b) = build_frozen_omap(&dev, &mut alloc, &[(2, 200)]);

    let omap_a = ObjectMap::with_root(root_a, next_a);
    let omap_b = ObjectMap::with_root(root_b, next_b);

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0], OmapChange::Deleted { oid: 1, physical: 100 });
    assert_eq!(changes[1], OmapChange::Deleted { oid: 3, physical: 300 });
}

#[test]
fn omap_diff_modified_nodes() {
    let (_dir, dev, mut alloc) = setup(400);

    // Same OIDs, different physical addresses for OID 2 and OID 3
    let (root_a, next_a) = build_frozen_omap(
        &dev, &mut alloc, &[(1, 100), (2, 200), (3, 300)],
    );
    let (root_b, next_b) = build_frozen_omap(
        &dev, &mut alloc, &[(1, 100), (2, 250), (3, 350)],
    );

    let omap_a = ObjectMap::with_root(root_a, next_a);
    let omap_b = ObjectMap::with_root(root_b, next_b);

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(
        changes[0],
        OmapChange::Modified { oid: 2, old_physical: 200, new_physical: 250 }
    );
    assert_eq!(
        changes[1],
        OmapChange::Modified { oid: 3, old_physical: 300, new_physical: 350 }
    );
}

// ── omap_diff edge-case tests ────────────────────────────────────────

#[test]
fn omap_diff_both_empty() {
    let (_dir, dev, _alloc) = setup(200);

    let omap_a = ObjectMap::new(OID_FIRST);
    let omap_b = ObjectMap::new(OID_FIRST);

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();
    assert!(changes.is_empty());
    let summary = OmapDiffSummary::from_changes(&changes);
    assert!(summary.is_empty());
    assert_eq!(summary.total(), 0);
}

#[test]
fn omap_diff_empty_vs_nonempty() {
    let (_dir, dev, mut alloc) = setup(400);

    let omap_a = ObjectMap::new(OID_FIRST); // empty
    let (root_b, next_b) = build_frozen_omap(
        &dev, &mut alloc, &[(1, 100), (2, 200), (3, 300)],
    );
    let omap_b = ObjectMap::with_root(root_b, next_b);

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();
    assert_eq!(changes.len(), 3);
    assert!(changes.iter().all(|c| c.is_added()));
    assert_eq!(changes[0], OmapChange::Added { oid: 1, physical: 100 });
    assert_eq!(changes[1], OmapChange::Added { oid: 2, physical: 200 });
    assert_eq!(changes[2], OmapChange::Added { oid: 3, physical: 300 });

    let summary = OmapDiffSummary::from_changes(&changes);
    assert_eq!(summary.added, 3);
    assert_eq!(summary.deleted, 0);
    assert_eq!(summary.modified, 0);
}

#[test]
fn omap_diff_nonempty_vs_empty() {
    let (_dir, dev, mut alloc) = setup(400);

    let (root_a, next_a) = build_frozen_omap(
        &dev, &mut alloc, &[(1, 100), (2, 200)],
    );
    let omap_a = ObjectMap::with_root(root_a, next_a);
    let omap_b = ObjectMap::new(OID_FIRST); // empty

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();
    assert_eq!(changes.len(), 2);
    assert!(changes.iter().all(|c| c.is_deleted()));
    assert_eq!(changes[0], OmapChange::Deleted { oid: 1, physical: 100 });
    assert_eq!(changes[1], OmapChange::Deleted { oid: 2, physical: 200 });
}

#[test]
fn omap_diff_interleaved_oids() {
    // A has odd OIDs, B has even OIDs — completely disjoint sets
    let (_dir, dev, mut alloc) = setup(400);

    let (root_a, next_a) = build_frozen_omap(
        &dev, &mut alloc, &[(1, 10), (3, 30), (5, 50)],
    );
    let (root_b, next_b) = build_frozen_omap(
        &dev, &mut alloc, &[(2, 20), (4, 40), (6, 60)],
    );

    let omap_a = ObjectMap::with_root(root_a, next_a);
    let omap_b = ObjectMap::with_root(root_b, next_b);

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();
    // 3 deletes (1,3,5) + 3 adds (2,4,6) = 6, interleaved by OID order
    assert_eq!(changes.len(), 6);
    assert_eq!(changes[0], OmapChange::Deleted { oid: 1, physical: 10 });
    assert_eq!(changes[1], OmapChange::Added  { oid: 2, physical: 20 });
    assert_eq!(changes[2], OmapChange::Deleted { oid: 3, physical: 30 });
    assert_eq!(changes[3], OmapChange::Added  { oid: 4, physical: 40 });
    assert_eq!(changes[4], OmapChange::Deleted { oid: 5, physical: 50 });
    assert_eq!(changes[5], OmapChange::Added  { oid: 6, physical: 60 });
}

#[test]
fn omap_diff_output_sorted_by_oid() {
    // Mixed changes: verify output is strictly ascending by OID
    let (_dir, dev, mut alloc) = setup(400);

    // A: 1,2,3,5,7    B: 2,3,4,5,6
    // Expected: Del(1), Mod?(2), Mod?(3), Add(4), unchanged(5), Add(6), Del(7)
    let (root_a, next_a) = build_frozen_omap(
        &dev, &mut alloc,
        &[(1, 100), (2, 200), (3, 300), (5, 500), (7, 700)],
    );
    let (root_b, next_b) = build_frozen_omap(
        &dev, &mut alloc,
        &[(2, 200), (3, 350), (4, 400), (5, 500), (6, 600)],
    );

    let omap_a = ObjectMap::with_root(root_a, next_a);
    let omap_b = ObjectMap::with_root(root_b, next_b);

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();

    // OID 2 unchanged (200==200), OID 5 unchanged (500==500)
    // Changes: Del(1), Mod(3,300→350), Add(4), Add(6), Del(7)
    assert_eq!(changes.len(), 5);
    assert_eq!(changes[0], OmapChange::Deleted  { oid: 1, physical: 100 });
    assert_eq!(changes[1], OmapChange::Modified { oid: 3, old_physical: 300, new_physical: 350 });
    assert_eq!(changes[2], OmapChange::Added    { oid: 4, physical: 400 });
    assert_eq!(changes[3], OmapChange::Added    { oid: 6, physical: 600 });
    assert_eq!(changes[4], OmapChange::Deleted  { oid: 7, physical: 700 });

    // Verify strict ascending OID order
    for w in changes.windows(2) {
        assert!(w[0].oid() < w[1].oid(), "output must be sorted by OID");
    }
}

#[test]
fn omap_diff_moderate_volume() {
    // 200 OIDs: test with a mix of unchanged, added, deleted, modified
    let (_dir, dev, mut alloc) = setup(2000);

    let mut mappings_a: Vec<(ObjectId, BlockAddress)> = Vec::new();
    let mut mappings_b: Vec<(ObjectId, BlockAddress)> = Vec::new();

    for oid in 1..=200u64 {
        match oid % 4 {
            0 => {
                // Present in both, same physical → unchanged
                mappings_a.push((oid, oid * 10));
                mappings_b.push((oid, oid * 10));
            }
            1 => {
                // Present in both, different physical → modified
                mappings_a.push((oid, oid * 10));
                mappings_b.push((oid, oid * 10 + 1));
            }
            2 => {
                // Only in A → deleted
                mappings_a.push((oid, oid * 10));
            }
            3 => {
                // Only in B → added
                mappings_b.push((oid, oid * 10));
            }
            _ => unreachable!(),
        }
    }

    let (root_a, next_a) = build_frozen_omap(&dev, &mut alloc, &mappings_a);
    let (root_b, next_b) = build_frozen_omap(&dev, &mut alloc, &mappings_b);

    let omap_a = ObjectMap::with_root(root_a, next_a);
    let omap_b = ObjectMap::with_root(root_b, next_b);

    let changes = omap_diff(&dev, &omap_a, &omap_b).unwrap();
    let summary = OmapDiffSummary::from_changes(&changes);

    // 50 of each category (200/4)
    assert_eq!(summary.added, 50);
    assert_eq!(summary.deleted, 50);
    assert_eq!(summary.modified, 50);
    assert_eq!(summary.total(), 150);
    assert!(!summary.is_empty());

    // Verify OID order
    for w in changes.windows(2) {
        assert!(w[0].oid() < w[1].oid(), "output must be sorted by OID");
    }
}
