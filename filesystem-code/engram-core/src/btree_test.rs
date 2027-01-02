use super::*;
use crate::allocator::Allocator;
use crate::block::BlockDevice;
use tempfile::TempDir;

/// Helper: create a device and allocator for testing.
/// Reserves blocks 0..reserved for metadata (bitmap, refcount table).
/// The B-tree uses blocks from `reserved` onward.
fn setup(total_blocks: u64) -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let alloc = Allocator::new(0, 2, total_blocks, 0);
    (dir, dev, alloc)
}

/// Mark metadata blocks as used so the B-tree doesn't allocate over them.
fn reserve_metadata(alloc: &mut Allocator, count: u64) {
    for _ in 0..count {
        alloc.alloc().unwrap();
    }
}

#[test]
fn empty_tree_search() {
    let (_dir, mut dev, _alloc) = setup(100);
    let tree = BTree::new();
    assert!(tree.is_empty());
    assert!(tree.search(&mut dev, b"hello").unwrap().is_none());
}

#[test]
fn insert_and_search_single() {
    let (_dir, mut dev, mut alloc) = setup(100);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();
    tree.insert(&mut dev, &mut alloc, b"key1".to_vec(), b"val1".to_vec()).unwrap();

    assert!(!tree.is_empty());
    let result = tree.search(&mut dev, b"key1").unwrap();
    assert_eq!(result, Some(b"val1".to_vec()));
    assert!(tree.search(&mut dev, b"missing").unwrap().is_none());
}

#[test]
fn insert_multiple_sorted_order() {
    let (_dir, mut dev, mut alloc) = setup(200);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();
    // Insert out of order
    tree.insert(&mut dev, &mut alloc, b"charlie".to_vec(), b"3".to_vec()).unwrap();
    tree.insert(&mut dev, &mut alloc, b"alpha".to_vec(), b"1".to_vec()).unwrap();
    tree.insert(&mut dev, &mut alloc, b"bravo".to_vec(), b"2".to_vec()).unwrap();

    assert_eq!(tree.search(&mut dev, b"alpha").unwrap(), Some(b"1".to_vec()));
    assert_eq!(tree.search(&mut dev, b"bravo").unwrap(), Some(b"2".to_vec()));
    assert_eq!(tree.search(&mut dev, b"charlie").unwrap(), Some(b"3".to_vec()));

    // Verify sorted order via iteration
    let mut entries = Vec::new();
    tree.for_each(&mut dev, |k, v| {
        entries.push((k.to_vec(), v.to_vec()));
        true
    }).unwrap();

    assert_eq!(entries[0].0, b"alpha");
    assert_eq!(entries[1].0, b"bravo");
    assert_eq!(entries[2].0, b"charlie");
}

#[test]
fn update_existing_key() {
    let (_dir, mut dev, mut alloc) = setup(100);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();
    tree.insert(&mut dev, &mut alloc, b"key".to_vec(), b"old".to_vec()).unwrap();
    tree.insert(&mut dev, &mut alloc, b"key".to_vec(), b"new".to_vec()).unwrap();

    assert_eq!(tree.search(&mut dev, b"key").unwrap(), Some(b"new".to_vec()));
}

#[test]
fn delete_from_leaf() {
    let (_dir, mut dev, mut alloc) = setup(100);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();
    tree.insert(&mut dev, &mut alloc, b"a".to_vec(), b"1".to_vec()).unwrap();
    tree.insert(&mut dev, &mut alloc, b"b".to_vec(), b"2".to_vec()).unwrap();

    let val = tree.delete(&mut dev, &mut alloc, b"a").unwrap();
    assert_eq!(val, Some(b"1".to_vec()));
    assert!(tree.search(&mut dev, b"a").unwrap().is_none());
    assert_eq!(tree.search(&mut dev, b"b").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn delete_nonexistent() {
    let (_dir, mut dev, mut alloc) = setup(100);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();
    tree.insert(&mut dev, &mut alloc, b"a".to_vec(), b"1".to_vec()).unwrap();

    let val = tree.delete(&mut dev, &mut alloc, b"z").unwrap();
    assert_eq!(val, None);
}

#[test]
fn delete_last_key_empties_tree() {
    let (_dir, mut dev, mut alloc) = setup(100);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();
    tree.insert(&mut dev, &mut alloc, b"only".to_vec(), b"1".to_vec()).unwrap();

    tree.delete(&mut dev, &mut alloc, b"only").unwrap();
    assert!(tree.is_empty());
}

#[test]
fn node_serialization_roundtrip_leaf() {
    let mut node = BTreeNode::new_leaf();
    node.leaf_insert(b"hello".to_vec(), b"world".to_vec());
    node.leaf_insert(b"foo".to_vec(), b"bar".to_vec());

    let block = node.to_block().unwrap();
    let restored = BTreeNode::from_block(&block, 0).unwrap();

    assert!(restored.is_leaf);
    assert_eq!(restored.num_keys(), 2);
    assert_eq!(restored.keys[0], b"foo");
    assert_eq!(restored.values[0], b"bar");
    assert_eq!(restored.keys[1], b"hello");
    assert_eq!(restored.values[1], b"world");
}

#[test]
fn many_inserts_triggers_split() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();

    // Insert enough entries to force at least one split.
    // With 4096-byte blocks and ~20 byte keys+values, a leaf holds ~200 entries.
    for i in 0..300u32 {
        let key = format!("key_{:05}", i).into_bytes();
        let val = format!("val_{:05}", i).into_bytes();
        tree.insert(&mut dev, &mut alloc, key, val).unwrap();
    }

    // Verify all entries are findable
    for i in 0..300u32 {
        let key = format!("key_{:05}", i).into_bytes();
        let val = format!("val_{:05}", i).into_bytes();
        let result = tree.search(&mut dev, &key).unwrap();
        assert_eq!(result, Some(val), "missing key_{:05}", i);
    }
}

#[test]
fn for_each_no_duplicates_after_splits() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();
    let count = 300u32;

    for i in 0..count {
        let key = format!("key_{:05}", i).into_bytes();
        let val = format!("val_{:05}", i).into_bytes();
        tree.insert(&mut dev, &mut alloc, key, val).unwrap();
    }

    // for_each must visit exactly `count` entries — no duplicates from
    // internal node separator keys (B+ tree: all data in leaves).
    let mut entries = Vec::new();
    tree.for_each(&mut dev, |k, v| {
        entries.push((k.to_vec(), v.to_vec()));
        true
    }).unwrap();

    assert_eq!(entries.len(), count as usize,
        "expected {} entries, got {} (duplicates from internal nodes?)",
        count, entries.len());

    // Verify sorted order and correct values.
    for i in 0..count as usize {
        let expected_key = format!("key_{:05}", i).into_bytes();
        let expected_val = format!("val_{:05}", i).into_bytes();
        assert_eq!(entries[i].0, expected_key, "wrong key at position {}", i);
        assert_eq!(entries[i].1, expected_val, "wrong value at position {}", i);
    }
}

#[test]
fn for_each_early_stop_across_splits() {
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();
    for i in 0..300u32 {
        let key = format!("key_{:05}", i).into_bytes();
        let val = format!("val_{:05}", i).into_bytes();
        tree.insert(&mut dev, &mut alloc, key, val).unwrap();
    }

    // Stop after collecting 5 entries.
    let mut entries = Vec::new();
    tree.for_each(&mut dev, |k, _v| {
        entries.push(k.to_vec());
        entries.len() < 5
    }).unwrap();

    assert_eq!(entries.len(), 5);
    // Must be the first 5 in sorted order.
    for i in 0..5 {
        let expected = format!("key_{:05}", i).into_bytes();
        assert_eq!(entries[i], expected);
    }
}

#[test]
fn checksum_roundtrip_leaf() {
    // A node serialized with to_block includes valid Fletcher-64.
    // from_block must accept it without error.
    let mut node = BTreeNode::new_leaf();
    node.leaf_insert(b"k1".to_vec(), b"v1".to_vec());
    node.leaf_insert(b"k2".to_vec(), b"v2".to_vec());

    let block = node.to_block().unwrap();

    // Verify checksum is non-zero (real checksum, not padding)
    let stored = u64::from_le_bytes([
        block[BLOCK_SIZE - 8], block[BLOCK_SIZE - 7],
        block[BLOCK_SIZE - 6], block[BLOCK_SIZE - 5],
        block[BLOCK_SIZE - 4], block[BLOCK_SIZE - 3],
        block[BLOCK_SIZE - 2], block[BLOCK_SIZE - 1],
    ]);
    assert_ne!(stored, 0, "fletcher64 should be non-zero for valid node");

    // from_block must succeed
    let restored = BTreeNode::from_block(&block, 42).unwrap();
    assert_eq!(restored.num_keys(), 2);
}

#[test]
fn checksum_detects_corruption() {
    // Corrupt a single byte in the node data — Fletcher-64 must catch it.
    let mut node = BTreeNode::new_leaf();
    node.leaf_insert(b"key".to_vec(), b"value".to_vec());

    let mut block = node.to_block().unwrap();

    // Flip a bit in the value area (byte 20-ish)
    block[20] ^= 0x01;

    let result = BTreeNode::from_block(&block, 99);
    match result {
        Err(BTreeError::ChecksumMismatch { addr, .. }) => {
            assert_eq!(addr, 99, "error must report correct block address");
        }
        Err(e) => panic!("expected ChecksumMismatch, got: {}", e),
        Ok(_) => panic!("corrupted block should not parse successfully"),
    }
}

#[test]
fn checksum_detects_zeroed_footer() {
    // A legacy block with zero checksum footer must fail verification.
    let mut node = BTreeNode::new_leaf();
    node.leaf_insert(b"test".to_vec(), b"data".to_vec());

    let mut block = node.to_block().unwrap();

    // Zero out the Fletcher-64 footer (simulates legacy/unprotected node)
    for i in 0..8 {
        block[BLOCK_SIZE - 8 + i] = 0;
    }

    assert!(BTreeNode::from_block(&block, 0).is_err());
}

#[test]
fn checksum_survives_tree_operations() {
    // Full tree with splits — every node read must pass Fletcher-64 verification.
    let (_dir, mut dev, mut alloc) = setup(500);
    reserve_metadata(&mut alloc, 4);

    let mut tree = BTree::new();
    for i in 0..300u32 {
        let key = format!("key_{:05}", i).into_bytes();
        let val = format!("val_{:05}", i).into_bytes();
        tree.insert(&mut dev, &mut alloc, key, val).unwrap();
    }

    // Every search traverses internal + leaf nodes — all checksums verified
    for i in 0..300u32 {
        let key = format!("key_{:05}", i).into_bytes();
        let val = format!("val_{:05}", i).into_bytes();
        assert_eq!(tree.search(&mut dev, &key).unwrap(), Some(val));
    }

    // Deletion also reads nodes with checksum verification
    for i in 0..50u32 {
        let key = format!("key_{:05}", i).into_bytes();
        assert!(tree.delete(&mut dev, &mut alloc, &key).unwrap().is_some());
    }

    // Verify remaining entries still accessible (checksums intact after CoW)
    for i in 50..300u32 {
        let key = format!("key_{:05}", i).into_bytes();
        assert!(tree.search(&mut dev, &key).unwrap().is_some());
    }
}

// ── B2: Key ordering validation tests ───────────────────────────────

#[test]
fn validate_ordering_detects_unsorted_keys() {
    let mut node = BTreeNode::new_leaf();
    node.keys = vec![b"bravo".to_vec(), b"alpha".to_vec()];
    node.values = vec![b"2".to_vec(), b"1".to_vec()];

    match node.validate_ordering(42) {
        Err(BTreeError::KeyOrderingViolation { addr: 42, index: 0 }) => {}
        other => panic!("expected KeyOrderingViolation at index 0, got: {:?}", other),
    }
}

#[test]
fn validate_ordering_detects_duplicate_keys() {
    let mut node = BTreeNode::new_leaf();
    node.keys = vec![b"same".to_vec(), b"same".to_vec()];
    node.values = vec![b"1".to_vec(), b"2".to_vec()];

    assert!(matches!(
        node.validate_ordering(10),
        Err(BTreeError::KeyOrderingViolation { .. })
    ));
}

#[test]
fn validate_ordering_detects_child_count_mismatch() {
    let mut node = BTreeNode::new_internal();
    node.keys = vec![b"mid".to_vec()];
    node.children = vec![1, 2, 3]; // should be 2 for 1 key

    match node.validate_ordering(5) {
        Err(BTreeError::ChildCountMismatch { addr: 5, keys: 1, children: 3 }) => {}
        other => panic!("expected ChildCountMismatch, got: {:?}", other),
    }
}

#[test]
fn validate_ordering_accepts_sorted_node() {
    let mut node = BTreeNode::new_leaf();
    node.leaf_insert(b"alpha".to_vec(), b"1".to_vec());
    node.leaf_insert(b"bravo".to_vec(), b"2".to_vec());
    node.leaf_insert(b"charlie".to_vec(), b"3".to_vec());

    assert!(node.validate_ordering(0).is_ok());
}

// ── Corruption robustness ───────────────────────────────────────────

/// A child pointer looping back to its own node must be an error, not a
/// spin (search) or a stack overflow (walk). Both are unrecoverable in a
/// FUSE worker: the first wedges the mount, the second SIGSEGVs the process.
#[test]
fn cyclic_child_pointer_is_rejected() {
    let (_dir, dev, mut alloc) = setup(100);
    reserve_metadata(&mut alloc, 4);

    // Internal node at `addr` whose leftmost child is itself.
    let mut node = BTreeNode::new_internal();
    node.keys = vec![b"mid".to_vec()];
    let addr = alloc.alloc().unwrap();
    node.children = vec![addr, addr];
    dev.write_block(addr, &node.to_block().unwrap()).unwrap();

    let mut tree = BTree::new();
    tree.root = addr;

    assert!(tree.search(&dev, b"anything").is_err(), "search must not spin");
    assert!(tree.for_each(&dev, |_, _| true).is_err(), "for_each must not recurse forever");
    let mut blocks = Vec::new();
    assert!(tree.walk_all(&dev, &mut blocks, |_, _| Ok(())).is_err(), "walk_all must not recurse forever");
}

/// A corrupt entry count must be rejected before it drives an allocation:
/// num_keys = u32::MAX reserves ~96 GB and aborts the process.
#[test]
fn bogus_num_keys_is_rejected() {
    let mut buf = crate::block::zero_block();
    buf[0..4].copy_from_slice(&BTREE_MAGIC.to_le_bytes());
    buf[4..8].copy_from_slice(&FLAG_LEAF.to_le_bytes());
    buf[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    let checksum = crate::checksum::fletcher64(&buf[..CHECKSUM_OFFSET]);
    buf[CHECKSUM_OFFSET..].copy_from_slice(&checksum.to_le_bytes());

    match BTreeNode::from_block(&buf, 0) {
        Err(BTreeError::Format(msg)) => assert!(msg.contains("num_keys"), "got: {}", msg),
        other => panic!("expected Format error, got {:?}", other),
    }
}

/// Collapsing the root must release the old root's OID *and* its block.
/// While the omap entry survives, fsck reads the block as reachable metadata
/// and the leak is invisible — one block per collapse, for the life of the
/// image.
#[test]
fn delete_with_omap_releases_collapsed_root() {
    let (_dir, dev, mut alloc) = setup(200);
    reserve_metadata(&mut alloc, 8);

    let mut omap = ObjectMap::new(1000);
    let mut tree = BTree::new();
    tree.insert_with_omap(&dev, &mut alloc, &mut omap, b"k".to_vec(), b"v".to_vec()).unwrap();
    let root_oid = tree.root();
    omap.flush(&dev, &mut alloc).unwrap();
    let phys = omap.lookup(&dev, root_oid).unwrap();

    tree.delete_with_omap(&dev, &mut alloc, &mut omap, b"k").unwrap();
    assert!(tree.is_empty(), "removing the only key empties the tree");
    assert!(omap.lookup(&dev, root_oid).is_err(), "collapsed root keeps no mapping");

    omap.flush(&dev, &mut alloc).unwrap();
    assert!(alloc.is_free(phys).unwrap(), "collapsed root block must be freed");
}

/// The ordinary walks propagate the first node error, which throws away every
/// sibling ordered after it. One torn leaf out of several made a directory
/// listing return nothing at all, while the entries in the intact leaves were
/// still perfectly readable — and the files still openable by name, since a
/// lookup descends a single path and never touches the torn node.
#[test]
fn a_tolerant_walk_returns_what_the_intact_leaves_still_hold() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tolerant.img");
    let dev = BlockDevice::create(&path, 2000).unwrap();
    let mut alloc = Allocator::new(
        crate::checkpoint::FIRST_DATA_BLOCK, crate::checkpoint::FIRST_DATA_BLOCK + 1, 2000, 0);
    for _ in 0..(crate::checkpoint::FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(crate::omap::OID_FIRST);

    // Wide enough to need several leaves.
    let mut tree = BTree::new_versioned();
    const N: u32 = 400;
    for i in 0..N {
        let key = format!("entry-{:04}", i).into_bytes();
        tree.insert_with_omap(&dev, &mut alloc, &mut omap, key, vec![i as u8]).unwrap();
    }
    omap.flush(&dev, &mut alloc).unwrap();

    let mut all = 0;
    tree.for_each_with_omap(&dev, &omap, |_, _| { all += 1; true }).unwrap();
    assert_eq!(all, N as usize);

    // Tear one leaf: find a node the walk visits, and zero it.
    let mut nodes: Vec<BlockAddress> = Vec::new();
    tree.walk_all_with_omap(&dev, &omap, &mut nodes, |_, _| Ok(())).unwrap();
    let leaf = *nodes.iter().find(|&&a| {
        let mut buf = zero_block();
        dev.read_block(a, &mut buf).unwrap();
        BTreeNode::from_block(&buf, a).map(|n| n.is_leaf && n.keys.len() > 1).unwrap_or(false)
    }).expect("no leaf found");
    let lost = {
        let mut buf = zero_block();
        dev.read_block(leaf, &mut buf).unwrap();
        BTreeNode::from_block(&buf, leaf).unwrap().keys.len()
    };
    dev.write_block(leaf, &zero_block()).unwrap();
    dev.sync().unwrap();

    // The ordinary walk now yields nothing usable.
    let mut strict = 0;
    let strict_result = tree.for_each_with_omap(&dev, &omap, |_, _| { strict += 1; true });
    assert!(strict_result.is_err(), "the strict walk must still report the damage");

    // The tolerant walk returns every entry the intact leaves hold.
    let mut got = 0;
    let damage = tree.for_each_tolerant_with_omap(&dev, &omap, |_, _| { got += 1; });
    assert_eq!(got, N as usize - lost,
        "expected {} survivors, got {}", N as usize - lost, got);
    assert_eq!(damage.unreadable_nodes, 1);
    assert!(damage.first_error.is_some(), "damage must name what failed");
    assert!(!damage.is_clean());
}

/// A child pointer looping back to an ancestor would cost an exponential number
/// of visits under a depth cap alone. A tool that hangs on the operator's
/// damaged image is no better than one that fails.
#[test]
fn a_cyclic_child_pointer_terminates() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cycle.img");
    let dev = BlockDevice::create(&path, 4000).unwrap();
    let mut alloc = Allocator::new(
        crate::checkpoint::FIRST_DATA_BLOCK, crate::checkpoint::FIRST_DATA_BLOCK + 1, 4000, 0);
    for _ in 0..(crate::checkpoint::FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let mut omap = ObjectMap::new(crate::omap::OID_FIRST);

    let mut tree = BTree::new_versioned();
    for i in 0..600u32 {
        tree.insert_with_omap(&dev, &mut alloc, &mut omap,
            format!("key-that-is-long-enough-{:06}", i).into_bytes(), vec![1]).unwrap();
    }
    omap.flush(&dev, &mut alloc).unwrap();

    // Point the root's first child back at the root.
    let root_phys = omap.lookup(&dev, tree.root()).unwrap();
    let mut buf = zero_block();
    dev.read_block(root_phys, &mut buf).unwrap();
    let mut node = BTreeNode::from_block(&buf, root_phys).unwrap();
    assert!(!node.is_leaf, "test needs a tree with an internal root");
    node.children[0] = tree.root();
    dev.write_block(root_phys, &node.to_block().unwrap()).unwrap();
    dev.sync().unwrap();

    // The point of the test is that this returns at all.
    let mut seen = 0;
    let _ = tree.for_each_tolerant_with_omap(&dev, &omap, |_, _| { seen += 1; });
    assert!(seen > 0, "a cycle must not cost every entry");
}

/// A node written with an identity must read it back unchanged, and a node
/// without one must still parse — every image that predates the trailer stays
/// readable byte for byte.
#[test]
fn the_object_trailer_round_trips_and_legacy_nodes_still_parse() {
    let mut node = BTreeNode::new_leaf();
    node.keys.push(b"k".to_vec());
    node.values.push(b"v".to_vec());

    // Without an identity: the old magic, the old usable size.
    let legacy = node.to_block().unwrap();
    assert_eq!(u32::from_le_bytes(legacy[0..4].try_into().unwrap()), BTREE_MAGIC);
    let back = BTreeNode::from_block(&legacy, 1).unwrap();
    assert!(back.identity.is_none());
    assert_eq!(back.keys, node.keys);

    // With one: the new magic, and the trailer survives the round trip.
    node.identity = Some(NodeIdentity {
        oid: 0xDEAD_BEEF,
        xid: 42,
        node_type: NodeType::InodeTree,
    });
    let stamped = node.to_block().unwrap();
    assert_eq!(u32::from_le_bytes(stamped[0..4].try_into().unwrap()), BTREE_MAGIC_V2);
    let back = BTreeNode::from_block(&stamped, 1).unwrap();
    let id = back.identity.expect("the trailer did not survive");
    assert_eq!(id.oid, 0xDEAD_BEEF);
    assert_eq!(id.xid, 42);
    assert_eq!(id.node_type, NodeType::InodeTree);
    assert_eq!(back.keys, node.keys);
}

/// The trailer sits inside the checksummed range, so an identity cannot be
/// rewritten without the checksum noticing. An identity a torn write could
/// alter unnoticed would be worse than none at all.
#[test]
fn tampering_with_the_trailer_breaks_the_checksum() {
    let mut node = BTreeNode::new_leaf();
    node.keys.push(b"k".to_vec());
    node.values.push(b"v".to_vec());
    node.identity = Some(NodeIdentity { oid: 7, xid: 3, node_type: NodeType::Directory });

    let mut block = node.to_block().unwrap();
    assert!(BTreeNode::from_block(&block, 1).is_ok());

    // Move the transaction forward by one, the way an attacker would to make a
    // stale node look current.
    let off = BLOCK_SIZE - 8 - 24 + 8;
    let xid = u64::from_le_bytes(block[off..off + 8].try_into().unwrap());
    block[off..off + 8].copy_from_slice(&(xid + 1).to_le_bytes());

    assert!(matches!(BTreeNode::from_block(&block, 1),
                     Err(BTreeError::ChecksumMismatch { .. })),
        "the trailer is outside the checksum's coverage");
}

/// Finding 9 on the Rust reader (Jim's t-2144 residual 3, t-2153): a V2 leaf
/// whose last entry runs into the identity trailer, with a valid Fletcher-64,
/// must not parse. The trailer's bytes were read as the entry's value. The
/// same entry ending exactly at the trailer still parses.
#[test]
fn f9r_v2_entry_reaching_into_the_trailer_is_refused() {
    let mut node = BTreeNode::new_leaf();
    node.leaf_insert(b"k".to_vec(), vec![0xAB; 10]);
    let id = NodeIdentity { oid: 77, xid: 5, node_type: NodeType::Directory };
    let good = node.to_block_with(Some(id)).unwrap();
    assert!(BTreeNode::from_block(&good, 0).is_ok());

    let craft = |vl: usize| {
        let mut b = good;
        // header 16, then kl (u16) = 1, vl (u16), key, value
        b[18..20].copy_from_slice(&(vl as u16).to_le_bytes());
        let c = crate::checksum::fletcher64(&b[..CHECKSUM_OFFSET]);
        b[CHECKSUM_OFFSET..].copy_from_slice(&c.to_le_bytes());
        b
    };
    let to_trailer = TRAILER_OFFSET - (HEADER_SIZE + 4 + 1); // ends exactly at the trailer
    assert!(BTreeNode::from_block(&craft(to_trailer), 0).is_ok(), "an entry ending at the trailer is legal");
    let r = BTreeNode::from_block(&craft(to_trailer + 8), 0);
    assert!(r.is_err(), "a V2 entry overlapping the trailer parsed: value len {:?}",
        r.ok().map(|n| n.values[0].len()));
}
