/// Refcount B-tree — scalable on-disk reference count storage.
///
/// Wraps a `BTree` with refcount semantics. Only blocks with `rc >= 2`
/// have entries in the tree. Blocks not found are implicitly `rc = 1`
/// (if allocated) or `rc = 0` (if free, determined externally by bitmap).
///
/// This is the on-disk backing store for the Allocator's refcount data.
/// In Bloque 5, the Allocator will use this as its persistent refcount
/// storage, replacing the flat `RefcountTable`.
///
/// Space efficiency: a 1TB volume with 256M blocks but only 100 shared
/// blocks stores just ~100 B-tree entries instead of 1GB of flat array.

use crate::allocator::Allocator;
use crate::block::{BlockAddress, BlockDevice};
use crate::btree::{BTree, BTreeError};

// ── Errors ──────────────────────────────────────────────────────────

/// Errors specific to refcount B-tree operations.
#[derive(Debug)]
pub enum RefcountBTreeError {
    BTree(BTreeError),
}

impl std::fmt::Display for RefcountBTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefcountBTreeError::BTree(e) => write!(f, "refcount_btree: {}", e),
        }
    }
}

impl std::error::Error for RefcountBTreeError {}

impl From<BTreeError> for RefcountBTreeError {
    fn from(e: BTreeError) -> Self {
        RefcountBTreeError::BTree(e)
    }
}

// ── RefcountBTree ───────────────────────────────────────────────────

/// A B-tree with refcount semantics.
///
/// Keys are `BlockAddress` encoded as 8-byte little-endian.
/// Values are `u32` refcounts encoded as 4-byte little-endian.
///
/// Invariants:
/// - Only entries with `rc >= 2` exist in the tree.
/// - A missing entry means `rc = 1` (implicit, block is allocated but not shared).
/// - `decrement()` on `rc = 1` returns 0 (block should be freed) — no entry to delete.
/// - `decrement()` on `rc = 2` deletes the entry (returns to implicit `rc = 1`).
pub struct RefcountBTree {
    tree: BTree,
}

impl RefcountBTree {
    /// Create a new, empty refcount B-tree (physical, not versioned).
    pub fn new() -> Self {
        RefcountBTree { tree: BTree::new() }
    }

    /// Reload a refcount B-tree from an existing on-disk root.
    pub fn with_root(root: BlockAddress) -> Self {
        RefcountBTree { tree: BTree::with_root(root) }
    }

    /// Get the on-disk root block address.
    pub fn root(&self) -> BlockAddress {
        self.tree.root()
    }

    /// Check if the tree is empty (no shared blocks).
    pub fn is_empty(&self) -> bool {
        self.tree.is_empty()
    }

    // ── Core operations ─────────────────────────────────────────────

    /// Get the refcount for a block.
    ///
    /// Returns `1` if the block has no entry (implicit sole owner).
    /// Returns the stored value if `rc >= 2`.
    pub fn get(
        &self,
        dev: &mut BlockDevice,
        addr: BlockAddress,
    ) -> Result<u32, RefcountBTreeError> {
        let key = addr.to_le_bytes().to_vec();
        match self.tree.search(dev, &key)? {
            Some(val) => {
                let rc = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
                Ok(rc)
            }
            None => Ok(1), // Implicit: not in tree → rc = 1.
        }
    }

    /// Increment the refcount for a block. Returns the new refcount.
    ///
    /// - If `rc = 1` (not in tree): inserts entry with `rc = 2`.
    /// - If `rc >= 2` (in tree): updates entry with `rc + 1`.
    pub fn increment(
        &mut self,
        dev: &mut BlockDevice,
        alloc: &mut Allocator,
        addr: BlockAddress,
    ) -> Result<u32, RefcountBTreeError> {
        let key = addr.to_le_bytes().to_vec();
        let current = self.get(dev, addr)?;
        let new_rc = current + 1;
        let val = new_rc.to_le_bytes().to_vec();
        self.tree.insert(dev, alloc, key, val)?;
        Ok(new_rc)
    }

    /// Decrement the refcount for a block. Returns the new refcount.
    ///
    /// - If `rc > 2` (in tree): updates entry with `rc - 1`.
    /// - If `rc = 2` (in tree): **deletes** entry (returns to implicit `rc = 1`).
    /// - If `rc = 1` (not in tree): returns `0` (block should be freed externally).
    pub fn decrement(
        &mut self,
        dev: &mut BlockDevice,
        alloc: &mut Allocator,
        addr: BlockAddress,
    ) -> Result<u32, RefcountBTreeError> {
        let key = addr.to_le_bytes().to_vec();
        let current = self.get(dev, addr)?;
        if current <= 1 {
            // rc = 1 → decrement to 0. No entry to delete.
            return Ok(0);
        }
        let new_rc = current - 1;
        if new_rc == 1 {
            // rc = 2 → 1: remove entry (back to implicit).
            self.tree.delete(dev, alloc, &key)?;
        } else {
            // rc > 2: update in place.
            let val = new_rc.to_le_bytes().to_vec();
            self.tree.insert(dev, alloc, key, val)?;
        }
        Ok(new_rc)
    }

    /// Set the refcount to an explicit value.
    ///
    /// - If `value >= 2`: inserts or updates the entry.
    /// - If `value < 2`: deletes the entry (back to implicit).
    pub fn set(
        &mut self,
        dev: &mut BlockDevice,
        alloc: &mut Allocator,
        addr: BlockAddress,
        value: u32,
    ) -> Result<(), RefcountBTreeError> {
        let key = addr.to_le_bytes().to_vec();
        if value >= 2 {
            let val = value.to_le_bytes().to_vec();
            self.tree.insert(dev, alloc, key, val)?;
        } else {
            // value < 2: ensure no entry exists.
            let _ = self.tree.delete(dev, alloc, &key);
        }
        Ok(())
    }

    /// Check if a block is shared (refcount > 1).
    ///
    /// Equivalent to checking whether an entry exists in the tree.
    pub fn is_shared(
        &self,
        dev: &mut BlockDevice,
        addr: BlockAddress,
    ) -> Result<bool, RefcountBTreeError> {
        let key = addr.to_le_bytes().to_vec();
        Ok(self.tree.search(dev, &key)?.is_some())
    }

    /// Iterate over all entries in the tree.
    ///
    /// Calls `func(addr, refcount)` for each shared block (rc >= 2).
    /// Return `false` from `func` to stop early.
    pub fn for_each<F>(
        &self,
        dev: &mut BlockDevice,
        mut func: F,
    ) -> Result<(), RefcountBTreeError>
    where
        F: FnMut(BlockAddress, u32) -> bool,
    {
        self.tree.for_each(dev, |key, val| {
            let addr = u64::from_le_bytes([
                key[0], key[1], key[2], key[3],
                key[4], key[5], key[6], key[7],
            ]);
            let rc = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
            func(addr, rc)
        })?;
        Ok(())
    }

    /// No-op flush — the B-tree already persists mutations via CoW on each
    /// insert/delete. Provided for API symmetry with the flat RefcountTable.
    pub fn flush(&self, _dev: &mut BlockDevice) -> Result<(), RefcountBTreeError> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "refcount_btree_test.rs"]
mod tests;
