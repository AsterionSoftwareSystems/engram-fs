use super::*;
use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::checkpoint::FIRST_DATA_BLOCK;
use tempfile::TempDir;

fn setup(total_blocks: u64) -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test_rcbt.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    // Reserve metadata blocks.
    for _ in 0..(FIRST_DATA_BLOCK + 2) {
        alloc.alloc().unwrap();
    }
    (dir, dev, alloc)
}

// ── Default refcount is 1 (implicit) ────────────────────────────────

#[test]
fn refcount_btree_default_is_one() {
    let (_dir, mut dev, _alloc) = setup(200);
    let rbt = RefcountBTree::new();

    // Any block not in the tree returns rc = 1.
    assert_eq!(rbt.get(&mut dev, 50).unwrap(), 1);
    assert_eq!(rbt.get(&mut dev, 100).unwrap(), 1);
    assert_eq!(rbt.get(&mut dev, 0).unwrap(), 1);

    // is_shared returns false for implicit rc = 1.
    assert!(!rbt.is_shared(&mut dev, 50).unwrap());
}

// ── Increment from 1 → 2 creates entry ─────────────────────────────

#[test]
fn refcount_btree_increment_creates_entry() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut rbt = RefcountBTree::new();

    // Block 42: implicit rc = 1.
    assert_eq!(rbt.get(&mut dev, 42).unwrap(), 1);
    assert!(!rbt.is_shared(&mut dev, 42).unwrap());

    // Increment → rc = 2 (entry created in tree).
    let new_rc = rbt.increment(&mut dev, &mut alloc, 42).unwrap();
    assert_eq!(new_rc, 2);
    assert_eq!(rbt.get(&mut dev, 42).unwrap(), 2);
    assert!(rbt.is_shared(&mut dev, 42).unwrap());
}

// ── Increment above 2 updates entry ────────────────────────────────

#[test]
fn refcount_btree_increment_above_two() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut rbt = RefcountBTree::new();

    rbt.increment(&mut dev, &mut alloc, 10).unwrap(); // 1 → 2
    let rc3 = rbt.increment(&mut dev, &mut alloc, 10).unwrap(); // 2 → 3
    assert_eq!(rc3, 3);

    let rc4 = rbt.increment(&mut dev, &mut alloc, 10).unwrap(); // 3 → 4
    assert_eq!(rc4, 4);
    assert_eq!(rbt.get(&mut dev, 10).unwrap(), 4);
}

// ── Decrement from 2 → 1 removes entry ─────────────────────────────

#[test]
fn refcount_btree_decrement_to_one_removes() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut rbt = RefcountBTree::new();

    // Build up to rc = 2.
    rbt.increment(&mut dev, &mut alloc, 77).unwrap();
    assert!(rbt.is_shared(&mut dev, 77).unwrap());

    // Decrement → rc = 1: entry removed.
    let new_rc = rbt.decrement(&mut dev, &mut alloc, 77).unwrap();
    assert_eq!(new_rc, 1);
    assert!(!rbt.is_shared(&mut dev, 77).unwrap());
    assert_eq!(rbt.get(&mut dev, 77).unwrap(), 1); // back to implicit
}

// ── Decrement from 1 → 0 returns zero ──────────────────────────────

#[test]
fn refcount_btree_decrement_to_zero() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut rbt = RefcountBTree::new();

    // Block 33 is at implicit rc = 1 (not in tree).
    let rc = rbt.decrement(&mut dev, &mut alloc, 33).unwrap();
    assert_eq!(rc, 0);
}

// ── is_shared: true for rc >= 2, false for rc = 1 ──────────────────

#[test]
fn refcount_btree_is_shared() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut rbt = RefcountBTree::new();

    // Initially not shared.
    assert!(!rbt.is_shared(&mut dev, 20).unwrap());

    // Increment to 2 → shared.
    rbt.increment(&mut dev, &mut alloc, 20).unwrap();
    assert!(rbt.is_shared(&mut dev, 20).unwrap());

    // Increment to 3 → still shared.
    rbt.increment(&mut dev, &mut alloc, 20).unwrap();
    assert!(rbt.is_shared(&mut dev, 20).unwrap());

    // Decrement to 2 → still shared.
    rbt.decrement(&mut dev, &mut alloc, 20).unwrap();
    assert!(rbt.is_shared(&mut dev, 20).unwrap());

    // Decrement to 1 → not shared.
    rbt.decrement(&mut dev, &mut alloc, 20).unwrap();
    assert!(!rbt.is_shared(&mut dev, 20).unwrap());
}

// ── set() creates and removes entries explicitly ────────────────────

#[test]
fn refcount_btree_set_explicit() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut rbt = RefcountBTree::new();

    // Set to 5 → creates entry.
    rbt.set(&mut dev, &mut alloc, 60, 5).unwrap();
    assert_eq!(rbt.get(&mut dev, 60).unwrap(), 5);
    assert!(rbt.is_shared(&mut dev, 60).unwrap());

    // Set to 1 → removes entry (back to implicit).
    rbt.set(&mut dev, &mut alloc, 60, 1).unwrap();
    assert_eq!(rbt.get(&mut dev, 60).unwrap(), 1);
    assert!(!rbt.is_shared(&mut dev, 60).unwrap());

    // Set to 0 → also removes entry.
    rbt.set(&mut dev, &mut alloc, 60, 0).unwrap();
    assert_eq!(rbt.get(&mut dev, 60).unwrap(), 1); // still implicit 1 from tree's perspective
}

// ── Many shared blocks ──────────────────────────────────────────────

#[test]
fn refcount_btree_many_shared() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut rbt = RefcountBTree::new();

    // Increment 200 different blocks to rc = 2.
    for i in 0u64..200 {
        rbt.increment(&mut dev, &mut alloc, i).unwrap();
    }

    // All should be readable with rc = 2.
    for i in 0u64..200 {
        assert_eq!(rbt.get(&mut dev, i).unwrap(), 2,
            "block {} should have rc = 2", i);
        assert!(rbt.is_shared(&mut dev, i).unwrap());
    }

    // Blocks beyond 200 are still implicit rc = 1.
    assert_eq!(rbt.get(&mut dev, 200).unwrap(), 1);
    assert_eq!(rbt.get(&mut dev, 300).unwrap(), 1);
}

// ── Persist and reload via root ─────────────────────────────────────

#[test]
fn refcount_btree_persist_reload() {
    let (_dir, mut dev, mut alloc) = setup(500);

    let root;
    {
        let mut rbt = RefcountBTree::new();

        // Create some shared entries.
        rbt.increment(&mut dev, &mut alloc, 10).unwrap(); // rc = 2
        rbt.increment(&mut dev, &mut alloc, 10).unwrap(); // rc = 3
        rbt.increment(&mut dev, &mut alloc, 50).unwrap(); // rc = 2
        rbt.set(&mut dev, &mut alloc, 99, 7).unwrap();    // rc = 7

        root = rbt.root();
        assert_ne!(root, crate::block::BLOCK_ADDR_INVALID,
            "tree should have a valid root after inserts");
    }

    // Reload from the saved root.
    let rbt2 = RefcountBTree::with_root(root);

    assert_eq!(rbt2.get(&mut dev, 10).unwrap(), 3);
    assert_eq!(rbt2.get(&mut dev, 50).unwrap(), 2);
    assert_eq!(rbt2.get(&mut dev, 99).unwrap(), 7);

    // Untracked blocks still implicit rc = 1.
    assert_eq!(rbt2.get(&mut dev, 0).unwrap(), 1);
    assert_eq!(rbt2.get(&mut dev, 200).unwrap(), 1);

    assert!(rbt2.is_shared(&mut dev, 10).unwrap());
    assert!(!rbt2.is_shared(&mut dev, 0).unwrap());
}

// ── Empty tree has zero overhead ────────────────────────────────────

#[test]
fn refcount_btree_empty_zero_overhead() {
    let (_dir, mut dev, _alloc) = setup(200);
    let rbt = RefcountBTree::new();

    // Empty tree: root should be INVALID.
    assert!(rbt.is_empty());
    assert_eq!(rbt.root(), crate::block::BLOCK_ADDR_INVALID);

    // Iterating over empty tree yields nothing.
    let mut count = 0;
    rbt.for_each(&mut dev, |_addr, _rc| {
        count += 1;
        true
    }).unwrap();
    assert_eq!(count, 0);
}

// ── Survives checkpoint-like reload cycle ────────────────────────────

#[test]
fn refcount_btree_survives_checkpoint() {
    let (_dir, mut dev, mut alloc) = setup(500);
    let mut rbt = RefcountBTree::new();

    // Session 1: create some shared entries.
    for i in 0u64..10 {
        rbt.increment(&mut dev, &mut alloc, i * 5).unwrap();
    }
    let root1 = rbt.root();

    // Session 2: reload and modify.
    let mut rbt2 = RefcountBTree::with_root(root1);
    // Increment some more.
    rbt2.increment(&mut dev, &mut alloc, 0).unwrap(); // 0: 2→3
    rbt2.decrement(&mut dev, &mut alloc, 5).unwrap(); // 5: 2→1 (removed)
    let root2 = rbt2.root();

    // Session 3: reload and verify.
    let rbt3 = RefcountBTree::with_root(root2);
    assert_eq!(rbt3.get(&mut dev, 0).unwrap(), 3);
    assert_eq!(rbt3.get(&mut dev, 5).unwrap(), 1);  // removed
    assert_eq!(rbt3.get(&mut dev, 10).unwrap(), 2); // unchanged
    assert_eq!(rbt3.get(&mut dev, 45).unwrap(), 2); // unchanged
    assert_eq!(rbt3.get(&mut dev, 50).unwrap(), 1); // was never shared
}
