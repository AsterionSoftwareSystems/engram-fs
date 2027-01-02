/// Object Map — virtual-to-physical address indirection layer.
///
/// The omap is the core enabler for snapshots, rollback, and multi-version
/// consistency. It maps Object IDs (OID) to physical block addresses.
///
/// Performance: mutations (insert, update, delete, alloc_oid) are buffered
/// in an in-memory HashMap. Only `flush()` writes them to the B-tree.
/// Lookups check the buffer first, then fall back to the on-disk B-tree.
/// This eliminates the B-tree cascade during normal operations — the
/// expensive B-tree work happens only at checkpoint boundaries.
///
/// Key properties:
///   - The omap itself is a PHYSICAL object (its B-tree nodes are addressed
///     by physical block address, not through another omap).
///   - Payload trees (inode tree, directory trees) become VIRTUAL objects:
///     their node addresses are OIDs resolved through the omap.
///   - Each checkpoint captures the omap root. Rolling back = restoring
///     an older omap root, which maps OIDs to their historical physical blocks.
///   - On modification: allocate new physical block, update omap entry.
///     Old physical block remains valid for older checkpoints/snapshots.
///
/// On-disk format:
///   Key:   OID (u64 little-endian, 8 bytes)
///   Value: physical BlockAddress (u64 little-endian, 8 bytes)
///
/// The omap B-tree uses the same B-tree implementation as everything else,
/// with CRC32 integrity on every node.

use std::collections::{HashMap, HashSet};
use crate::allocator::Allocator;
use crate::block::{BlockAddress, BlockDevice, BLOCK_ADDR_INVALID};
use crate::btree::{BTree, BTreeError};

/// Object Identifier — virtual address for B-tree nodes and other
/// versioned structures. Resolved to a physical BlockAddress via the omap.
pub type ObjectId = u64;

/// Sentinel value for "no object" / uninitialized OID.
pub const OID_INVALID: ObjectId = u64::MAX;

/// Next OID counter start (0 is reserved for "no omap root" in superblock).
pub const OID_FIRST: ObjectId = 1;

// ── Object Type ─────────────────────────────────────────────────────

/// Runtime classification for objects routed through the omap.
///
/// This is a *tooling* annotation — not stored on disk. Used by fsck,
/// debug dumps, and diagnostics to know what kind of B-tree node (or
/// other structure) a given OID represents.
///
/// The filesystem has two omap scopes:
///   - **Per-volume omap**: routes InodeTree, DirectoryTree, and XattrTree nodes.
///   - **Container omap**: routes SnapshotCatalog and VolumeCatalog nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectType {
    /// A node in the per-volume inode B-tree (maps inode_id → inode data).
    InodeTreeNode,
    /// A node in a per-directory B-tree (maps name → dir_entry).
    DirectoryTreeNode,
    /// A node in a per-inode xattr B-tree (maps xattr_name → value).
    XattrTreeNode,
    /// A node in the snapshot catalog B-tree (container-level, via container omap).
    SnapshotCatalogNode,
    /// A node in the volume catalog B-tree (container-level, via container omap).
    VolumeCatalogNode,
}

impl std::fmt::Display for ObjectType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ObjectType::InodeTreeNode => write!(f, "inode-tree"),
            ObjectType::DirectoryTreeNode => write!(f, "dir-tree"),
            ObjectType::XattrTreeNode => write!(f, "xattr-tree"),
            ObjectType::SnapshotCatalogNode => write!(f, "snap-catalog"),
            ObjectType::VolumeCatalogNode => write!(f, "vol-catalog"),
        }
    }
}

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum OmapError {
    BTree(BTreeError),
    NotFound { oid: ObjectId },
    InvalidMapping { oid: ObjectId, addr: BlockAddress },
}

impl std::fmt::Display for OmapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OmapError::BTree(e) => write!(f, "omap: btree: {}", e),
            OmapError::NotFound { oid } => write!(f, "omap: OID {} not found", oid),
            OmapError::InvalidMapping { oid, addr } =>
                write!(f, "omap: OID {} maps to invalid addr {}", oid, addr),
        }
    }
}

impl std::error::Error for OmapError {}

impl From<BTreeError> for OmapError {
    fn from(e: BTreeError) -> Self { OmapError::BTree(e) }
}

// ── Object Map ──────────────────────────────────────────────────────

/// Object Map — maps OIDs to physical block addresses.
///
/// Wraps a B-tree with typed key/value serialization and an in-memory
/// write buffer for high-performance batched mutations.
pub struct ObjectMap {
    tree: BTree,
    /// Next OID to allocate.
    next_oid: ObjectId,
    /// Buffered inserts/updates: OID → physical address.
    /// Written to B-tree only on flush().
    /// Buffered mappings: OID -> (physical address, transaction that wrote it).
    /// The xid rides along so `flush` can persist it without a second pass.
    pending: HashMap<ObjectId, (BlockAddress, u64)>,
    /// OIDs deleted since last flush. Removed from B-tree on flush().
    deleted: HashSet<ObjectId>,
    /// Physical blocks made stale by CoW rewrites (old_phys from omap.update).
    /// These blocks are allocated+reachable in no current mapping and can be
    /// freed once the new state is persisted. Drained and unref'd in flush().
    stale_blocks: Vec<BlockAddress>,
}

impl ObjectMap {
    /// Create a new empty object map.
    pub fn new(next_oid: ObjectId) -> Self {
        ObjectMap {
            tree: BTree::new_versioned().typed(crate::btree::NodeType::Omap),
            next_oid,
            pending: HashMap::new(),
            deleted: HashSet::new(),
            stale_blocks: Vec::new(),
        }
    }

    /// Declare this omap's nodes as container metadata, stored in the clear.
    ///
    /// Only the CONTAINER omap. A per-volume omap indexes the volume's own
    /// trees and is encrypted with them; the two wear the same `NodeType` and
    /// cannot be told apart by inspection, which is why the caller declares it.
    /// Bind this omap to a volume's key slot. The CONTAINER omap uses
    /// `.plain()`; a per-volume omap indexes that volume's own trees and is
    /// encrypted with them, so it must carry the volume's key or its nodes
    /// are written under one key and read under another.
    pub fn keyed(mut self, key: crate::block::KeyId) -> Self {
        self.tree = self.tree.keyed(key);
        self
    }

    pub fn plain(mut self) -> Self {
        self.tree = self.tree.plain();
        self
    }

    /// Load an existing object map from a known B-tree root.
    pub fn with_root(root: BlockAddress, next_oid: ObjectId) -> Self {
        ObjectMap {
            tree: BTree::with_root_versioned(root).typed(crate::btree::NodeType::Omap),
            next_oid,
            pending: HashMap::new(),
            deleted: HashSet::new(),
            stale_blocks: Vec::new(),
        }
    }

    /// Physical block address of the omap B-tree root.
    pub fn root(&self) -> BlockAddress {
        self.tree.root()
    }

    /// Current next_oid counter.
    pub fn next_oid(&self) -> ObjectId {
        self.next_oid
    }

    /// Allocate a new OID and map it to a physical address.
    /// Buffered — no B-tree I/O until flush().
    pub fn alloc_oid(
        &mut self,
        _dev: &BlockDevice,
        alloc: &mut Allocator,
        physical_addr: BlockAddress,
    ) -> Result<ObjectId, OmapError> {
        let oid = self.next_oid;
        self.next_oid += 1;
        self.pending.insert(oid, (physical_addr, alloc.transaction_id()));
        self.deleted.remove(&oid);
        Ok(oid)
    }

    /// Insert or update a mapping: OID → physical block address.
    /// Buffered — no B-tree I/O until flush().
    pub fn insert(
        &mut self,
        _dev: &BlockDevice,
        alloc: &mut Allocator,
        oid: ObjectId,
        physical_addr: BlockAddress,
    ) -> Result<(), OmapError> {
        self.pending.insert(oid, (physical_addr, alloc.transaction_id()));
        self.deleted.remove(&oid);
        Ok(())
    }

    /// The address for an OID *and* the transaction that last wrote it.
    ///
    /// The xid is what makes a stale node detectable. Two generations of one
    /// node share an OID — copy-on-write moves the block but keeps the name —
    /// so the address alone cannot say which is current, and a Fletcher-64
    /// covering the block's own bytes cannot either. Recording the transaction
    /// here gives the reader something to compare the node's trailer against.
    ///
    /// An xid of 0 means the mapping predates the trailer format: readable, and
    /// nothing can be concluded about freshness.
    pub fn lookup_versioned(
        &self,
        dev: &BlockDevice,
        oid: ObjectId,
    ) -> Result<(BlockAddress, u64), OmapError> {
        if self.deleted.contains(&oid) {
            return Err(OmapError::NotFound { oid });
        }
        if let Some(&(addr, xid)) = self.pending.get(&oid) {
            if addr == BLOCK_ADDR_INVALID {
                return Err(OmapError::InvalidMapping { oid, addr });
            }
            return Ok((addr, xid));
        }
        let key = oid.to_le_bytes().to_vec();
        match self.tree.search(dev, &key)? {
            Some(value) if value.len() >= 8 => {
                let addr = u64::from_le_bytes(value[..8].try_into().unwrap());
                // 16-byte values carry the xid; 8-byte ones predate it.
                let xid = if value.len() >= 16 {
                    u64::from_le_bytes(value[8..16].try_into().unwrap())
                } else {
                    0
                };
                if addr == BLOCK_ADDR_INVALID {
                    return Err(OmapError::InvalidMapping { oid, addr });
                }
                Ok((addr, xid))
            }
            Some(_) => Err(OmapError::InvalidMapping { oid, addr: 0 }),
            None => Err(OmapError::NotFound { oid }),
        }
    }

    /// Look up the physical address for an OID.
    /// Checks in-memory buffer first, falls back to B-tree.
    pub fn lookup(
        &self,
        dev: &BlockDevice,
        oid: ObjectId,
    ) -> Result<BlockAddress, OmapError> {
        // Deleted in this session — not found
        if self.deleted.contains(&oid) {
            return Err(OmapError::NotFound { oid });
        }
        // Pending insert/update — return from memory (zero I/O)
        if let Some(&(addr, _xid)) = self.pending.get(&oid) {
            if addr == BLOCK_ADDR_INVALID {
                return Err(OmapError::InvalidMapping { oid, addr });
            }
            return Ok(addr);
        }
        // Fall back to on-disk B-tree
        let key = oid.to_le_bytes().to_vec();
        match self.tree.search(dev, &key)? {
            Some(value) => {
                if value.len() < 8 {
                    return Err(OmapError::InvalidMapping { oid, addr: 0 });
                }
                let addr = u64::from_le_bytes(value[..8].try_into().unwrap());
                if addr == BLOCK_ADDR_INVALID {
                    return Err(OmapError::InvalidMapping { oid, addr });
                }
                Ok(addr)
            }
            None => Err(OmapError::NotFound { oid }),
        }
    }

    /// Update an existing mapping to point to a new physical address.
    /// Buffered — no B-tree I/O until flush().
    ///
    /// The old physical address is automatically registered as stale.
    /// It will be freed (unref'd) when flush() is called, after the new
    /// mapping is persisted to the B-tree.
    pub fn update(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        oid: ObjectId,
        new_physical_addr: BlockAddress,
    ) -> Result<BlockAddress, OmapError> {
        let old_addr = self.lookup(dev, oid)?;
        self.pending.insert(oid, (new_physical_addr, alloc.transaction_id()));
        self.deleted.remove(&oid);
        self.stale_blocks.push(old_addr);
        Ok(old_addr)
    }

    /// Register a physical block address as stale (superseded by CoW).
    /// The block will be freed when flush() persists the new state.
    ///
    /// Used by B-tree omap operations to track old physical blocks that
    /// are no longer referenced after a CoW rewrite.
    pub fn register_stale(&mut self, addr: BlockAddress) {
        self.stale_blocks.push(addr);
    }

    /// Remove a mapping. Returns the physical address that was mapped.
    /// Buffered — actual B-tree delete happens on flush().
    pub fn delete(
        &mut self,
        dev: &BlockDevice,
        _alloc: &mut Allocator,
        oid: ObjectId,
    ) -> Result<BlockAddress, OmapError> {
        let old_addr = self.lookup(dev, oid)?;
        self.pending.remove(&oid);
        self.deleted.insert(oid);
        Ok(old_addr)
    }

    /// Flush all buffered mutations to the on-disk B-tree and free stale blocks.
    ///
    /// Must be called before checkpoint commit to ensure the omap B-tree
    /// reflects all pending changes. After flush, `root()` returns the
    /// updated B-tree root for the checkpoint superblock.
    ///
    /// DURABILITY BARRIER: stale block freeing happens AFTER the new B-tree
    /// state is written. Do NOT reorder — freeing before persist would leave
    /// the previous checkpoint pointing at freed blocks, breaking rollback.
    ///
    /// Stale blocks (old physical blocks superseded by CoW rewrites) are
    /// freed via `unref_block()` after the new B-tree state is persisted.
    /// This is safe because:
    ///   - The new omap B-tree already contains the updated mappings
    ///   - The stale blocks are no longer reachable from any current mapping
    ///   - If crash recovery is needed, `recover_orphans()` handles any
    ///     blocks freed here but not yet checkpointed
    pub fn flush(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
    ) -> Result<(), OmapError> {
        // Apply pending inserts/updates. Each entry leaves `pending` only once
        // its insert succeeded: draining first lost every mapping after the
        // one that failed (ENOSPC on a nearly full container), and the next
        // successful commit made a volume whose OIDs resolve to nothing
        // durable (t-2148 #2). A retry re-applies what is left.
        let mut pending: Vec<(ObjectId, (BlockAddress, u64))> =
            self.pending.iter().map(|(o, v)| (*o, *v)).collect();
        pending.sort_unstable_by_key(|(oid, _)| *oid);
        for (oid, (addr, xid)) in pending {
            let key = oid.to_le_bytes().to_vec();
            // 16 bytes once a transaction is being stamped, 8 otherwise, so an
            // image that predates the trailer keeps its exact on-disk shape.
            let mut value = addr.to_le_bytes().to_vec();
            if xid != 0 {
                value.extend_from_slice(&xid.to_le_bytes());
            }
            self.tree.insert(dev, alloc, key, value)?;
            self.pending.remove(&oid);
        }
        // Apply pending deletes, with the same rule. A key that is not in the
        // tree (a pending-only entry) is Ok(None), not an error; any real
        // error is returned and the delete stays queued.
        let mut deleted: Vec<ObjectId> = self.deleted.iter().copied().collect();
        deleted.sort_unstable();
        for oid in deleted {
            let key = oid.to_le_bytes().to_vec();
            match self.tree.delete(dev, alloc, &key) {
                Ok(_) | Err(BTreeError::KeyNotFound) => { self.deleted.remove(&oid); }
                Err(e) => return Err(e.into()),
            }
        }
        // ── DURABILITY BARRIER ──────────────────────────────────────
        // New B-tree state is now on disk. Safe to free stale blocks.
        //
        // Collect from two sources:
        // 1. Payload stale blocks (old physical blocks from omap.update() calls)
        // 2. Omap B-tree internal stale blocks (old nodes from always_cow rewrites
        //    during the tree.insert/delete calls above)
        let mut all_stale: Vec<BlockAddress> = self.stale_blocks.drain(..).collect();
        all_stale.append(&mut self.tree.stale_blocks);

        // Deduplicate: a block could appear twice if different code paths
        // register the same address (defensive against future refactors).
        all_stale.sort_unstable();
        all_stale.dedup();

        // Free all stale blocks — unreachable from any current mapping.
        for addr in all_stale {
            alloc.unref_block(addr)
                .map_err(|e| OmapError::BTree(
                    BTreeError::Format(format!("unref stale block {}: {}", addr, e))
                ))?;
        }
        Ok(())
    }

    /// Number of pending (unflushed) mutations.
    pub fn pending_count(&self) -> usize {
        self.pending.len() + self.deleted.len()
    }

    /// Count the number of mappings (B-tree + pending, minus deleted).
    pub fn count(&self, dev: &BlockDevice) -> Result<u64, OmapError> {
        let mut n = 0u64;
        self.tree.for_each(dev, |key, _v| {
            if key.len() >= 8 {
                let oid = u64::from_le_bytes(key[..8].try_into().unwrap());
                if !self.deleted.contains(&oid) {
                    n += 1;
                }
            }
            true
        })?;
        // Add pending entries not already in B-tree
        // (some may be updates to existing entries, but count is approximate)
        for oid in self.pending.keys() {
            // Only count if not already counted from B-tree walk
            let key = oid.to_le_bytes().to_vec();
            if self.tree.search(dev, &key).ok().flatten().is_none() {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Iterate all mappings (OID, physical addr), merging pending buffer.
    pub fn for_each<F>(
        &self,
        dev: &BlockDevice,
        mut f: F,
    ) -> Result<(), OmapError>
    where
        F: FnMut(ObjectId, BlockAddress) -> bool,
    {
        // Track which OIDs we've seen from the B-tree
        let mut seen = HashSet::new();
        let mut cont = true;
        self.tree.for_each(dev, |key, value| {
            if !cont { return false; }
            if key.len() >= 8 && value.len() >= 8 {
                let oid = u64::from_le_bytes(key[..8].try_into().unwrap());
                if self.deleted.contains(&oid) {
                    return true; // skip deleted
                }
                seen.insert(oid);
                // Use pending value if it overrides the B-tree value
                let addr = if let Some(&(paddr, _)) = self.pending.get(&oid) {
                    paddr
                } else {
                    u64::from_le_bytes(value[..8].try_into().unwrap())
                };
                cont = f(oid, addr);
            }
            true
        })?;
        // Emit pending entries not seen in B-tree (new inserts), sorted by OID
        if cont {
            let mut pending_new: Vec<(ObjectId, BlockAddress)> = self.pending.iter()
                .filter(|(oid, _)| !seen.contains(oid))
                .map(|(&oid, &(addr, _))| (oid, addr))
                .collect();
            pending_new.sort_by_key(|(oid, _)| *oid);
            for (oid, addr) in pending_new {
                if !f(oid, addr) { break; }
            }
        }
        Ok(())
    }

    /// Collect all (OID, physical address) mappings in sorted order.
    /// Used by `omap_diff()` to build a sorted snapshot for merge-diff.
    fn collect_sorted(
        &self,
        dev: &BlockDevice,
    ) -> Result<Vec<(ObjectId, BlockAddress)>, OmapError> {
        let mut entries = Vec::new();
        self.for_each(dev, |oid, addr| {
            entries.push((oid, addr));
            true
        })?;
        Ok(entries)
    }

    /// Walk all B-tree nodes in the omap (for fsck/delete reachable set).
    /// Returns the physical block addresses of all internal and leaf nodes.
    pub fn walk_nodes(
        &self,
        dev: &BlockDevice,
    ) -> Result<Vec<BlockAddress>, OmapError> {
        let mut nodes = Vec::new();
        if self.tree.root() == 0 {
            return Ok(nodes);
        }
        self.tree.walk_all(dev, &mut nodes, |_key, _value| {
            Ok(())
        })?;
        Ok(nodes)
    }
}

// ── Omap Diff ────────────────────────────────────────────────────────

/// A single change detected between two omap snapshots.
///
/// Variants carry the physical block addresses from the respective sides:
/// - `Added::physical` comes from omap_b.
/// - `Deleted::physical` comes from omap_a.
/// - `Modified` carries both `old_physical` (omap_a) and `new_physical` (omap_b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OmapChange {
    /// OID present in omap_b but not in omap_a — new object.
    Added { oid: ObjectId, physical: BlockAddress },
    /// OID present in omap_a but not in omap_b — removed object.
    Deleted { oid: ObjectId, physical: BlockAddress },
    /// OID present in both omaps but mapped to different physical blocks.
    Modified { oid: ObjectId, old_physical: BlockAddress, new_physical: BlockAddress },
}

impl OmapChange {
    /// The OID affected by this change.
    pub fn oid(&self) -> ObjectId {
        match self {
            OmapChange::Added { oid, .. } => *oid,
            OmapChange::Deleted { oid, .. } => *oid,
            OmapChange::Modified { oid, .. } => *oid,
        }
    }

    /// True if this is an `Added` variant.
    pub fn is_added(&self) -> bool { matches!(self, OmapChange::Added { .. }) }

    /// True if this is a `Deleted` variant.
    pub fn is_deleted(&self) -> bool { matches!(self, OmapChange::Deleted { .. }) }

    /// True if this is a `Modified` variant.
    pub fn is_modified(&self) -> bool { matches!(self, OmapChange::Modified { .. }) }
}

/// Summary statistics for a diff result.
///
/// Lightweight aggregate — intended for CLI display and higher-level
/// wrappers (snapshot_diff, history). Does not duplicate the change list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmapDiffSummary {
    pub added: usize,
    pub deleted: usize,
    pub modified: usize,
}

impl OmapDiffSummary {
    /// Compute summary from a change list.
    pub fn from_changes(changes: &[OmapChange]) -> Self {
        let mut s = OmapDiffSummary { added: 0, deleted: 0, modified: 0 };
        for c in changes {
            match c {
                OmapChange::Added { .. } => s.added += 1,
                OmapChange::Deleted { .. } => s.deleted += 1,
                OmapChange::Modified { .. } => s.modified += 1,
            }
        }
        s
    }

    /// Total number of changes.
    pub fn total(&self) -> usize {
        self.added + self.deleted + self.modified
    }

    /// True when the diff is empty (no changes).
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// Compute the diff between two frozen omap B-trees.
///
/// Walks both omaps in sorted OID order and emits changes:
/// - `Added`: OID exists in omap_b but not omap_a
/// - `Deleted`: OID exists in omap_a but not omap_b
/// - `Modified`: OID exists in both but points to different physical blocks
/// - Unchanged entries (same OID, same physical) are skipped.
///
/// **Contracts**:
/// - Output is sorted by OID in ascending order (guaranteed by merge-diff
///   over two sorted inputs from `for_each()`).
/// - This is a pure read-only operation: no allocations, no mutations to
///   the omaps or the block device, no side effects.
/// - Both omaps should be frozen (e.g. loaded via `ObjectMap::with_root()`
///   from snapshot records). Pending buffers are respected but are typically
///   empty on frozen omaps.
/// - An empty omap (root == 0, no pending) is valid and produces the
///   expected additions/deletions when diffed against a non-empty omap.
pub fn omap_diff(
    dev: &BlockDevice,
    omap_a: &ObjectMap,
    omap_b: &ObjectMap,
) -> Result<Vec<OmapChange>, OmapError> {
    let entries_a = omap_a.collect_sorted(dev)?;
    let entries_b = omap_b.collect_sorted(dev)?;

    let mut changes = Vec::new();
    let mut ia = 0;
    let mut ib = 0;

    while ia < entries_a.len() && ib < entries_b.len() {
        let (oid_a, phys_a) = entries_a[ia];
        let (oid_b, phys_b) = entries_b[ib];

        if oid_a < oid_b {
            // OID in A but not in B → deleted
            changes.push(OmapChange::Deleted { oid: oid_a, physical: phys_a });
            ia += 1;
        } else if oid_a > oid_b {
            // OID in B but not in A → added
            changes.push(OmapChange::Added { oid: oid_b, physical: phys_b });
            ib += 1;
        } else {
            // Same OID — check if physical address changed
            if phys_a != phys_b {
                changes.push(OmapChange::Modified {
                    oid: oid_a,
                    old_physical: phys_a,
                    new_physical: phys_b,
                });
            }
            ia += 1;
            ib += 1;
        }
    }

    // Remaining in A → deleted
    while ia < entries_a.len() {
        let (oid, physical) = entries_a[ia];
        changes.push(OmapChange::Deleted { oid, physical });
        ia += 1;
    }

    // Remaining in B → added
    while ib < entries_b.len() {
        let (oid, physical) = entries_b[ib];
        changes.push(OmapChange::Added { oid, physical });
        ib += 1;
    }

    Ok(changes)
}

#[cfg(test)]
#[path = "omap_test.rs"]
mod tests;
