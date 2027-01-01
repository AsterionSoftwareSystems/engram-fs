/// Snapshot — immutable, point-in-time captures of a volume.
///
/// CONTRACT §9: Snapshots are metadata operations. Near-zero cost to create.
/// Each snapshot must expose its exclusive space cost.
///
/// A snapshot captures (omap_root, volume_root, next_oid, next_inode_id)
/// at a given moment. Mounting a snapshot = read-only FUSE with the frozen
/// omap root, so all OID→physical lookups resolve to the historical state.
///
/// Creating a snapshot ref_block()s ALL referenced blocks (omap nodes,
/// inode tree nodes, data blocks, directory nodes) so that CoW detects
/// rc>1 and never overwrites snapshot data in-place.

use std::collections::HashMap;
use crate::allocator::Allocator;
use crate::block::{BlockAddress, BlockDevice, BLOCK_ADDR_INVALID};
use crate::btree::{BTree, BTreeError};
use crate::inode::{Inode, InodeId, InodeType, ROOT_INODE, collect_overflow_blocks};
use crate::omap::ObjectMap;
use crate::superblock::Superblock;

// ── Errors ────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum SnapshotError {
    BTree(BTreeError),
    NotFound { name: String },
    AlreadyExists { name: String },
    InvalidName(String),
    Format(String),
    Allocator(String),
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnapshotError::BTree(e) => write!(f, "snapshot: btree: {}", e),
            SnapshotError::NotFound { name } => write!(f, "snapshot '{}' not found", name),
            SnapshotError::AlreadyExists { name } => write!(f, "snapshot '{}' already exists", name),
            SnapshotError::InvalidName(msg) => write!(f, "snapshot: invalid name: {}", msg),
            SnapshotError::Format(msg) => write!(f, "snapshot: format: {}", msg),
            SnapshotError::Allocator(msg) => write!(f, "snapshot: allocator: {}", msg),
        }
    }
}

impl std::error::Error for SnapshotError {}

impl From<BTreeError> for SnapshotError {
    fn from(e: BTreeError) -> Self { SnapshotError::BTree(e) }
}

// ── Snapshot catalog ──────────────────────────────────────────────

/// Persistent catalog of named snapshots, backed by an omap-virtualized B-tree.
///
/// Key = snapshot name (bytes), Value = serialized SnapshotRecord.
/// All B-tree nodes are tracked through the container-level omap for
/// transactional consistency with checkpoint rollback.
pub struct SnapshotCatalog {
    tree: BTree,
}

impl SnapshotCatalog {
    /// Create a new empty snapshot catalog (omap-virtualized).
    pub fn new() -> Self {
        SnapshotCatalog { tree: Self::tree(BTree::new_versioned()) }
    }

    /// Load an existing catalog from a known B-tree root OID.
    pub fn with_root(root: BlockAddress) -> Self {
        SnapshotCatalog { tree: Self::tree(BTree::with_root_versioned(root)) }
    }

    /// Container metadata, and it has to be: `checkpoint_missing_blocks` walks
    /// this catalog to decide which blocks a rollback may free, and it runs
    /// offline with no passphrase. A catalog it cannot read contributes no
    /// reachable blocks at all, so the rollback frees data a live snapshot
    /// still holds.
    ///
    /// Older images have it in the other polarity — a mount held the key while
    /// writing one, an offline command did not — so this is the one tree that
    /// tolerates both on read. It heals at the next mutation.
    fn tree(t: BTree) -> BTree {
        t.plain().tolerate_legacy_polarity()
    }

    /// The underlying tree, for the reachability walks that need node
    /// addresses rather than records — with the catalog's own read class,
    /// which is the point of going through here instead of `BTree::with_root`.
    pub fn into_tree(self) -> BTree {
        self.tree
    }

    /// B-tree root OID (resolved through container omap).
    pub fn root(&self) -> BlockAddress {
        self.tree.root()
    }

    /// Insert a new snapshot record. Fails if name already exists.
    pub fn insert(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        record: &SnapshotRecord,
    ) -> Result<(), SnapshotError> {
        let key = record.name.as_bytes().to_vec();
        if self.tree.search_with_omap(dev, omap, &key)?.is_some() {
            return Err(SnapshotError::AlreadyExists { name: record.name.clone() });
        }
        let value = record.to_bytes();
        self.tree.insert_with_omap(dev, alloc, omap, key, value)?;
        Ok(())
    }

    /// Look up a snapshot by name.
    pub fn lookup(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        name: &str,
    ) -> Result<SnapshotRecord, SnapshotError> {
        let key = name.as_bytes().to_vec();
        match self.tree.search_with_omap(dev, omap, &key)? {
            Some(value) => SnapshotRecord::from_bytes(&value)
                .map_err(SnapshotError::Format),
            None => Err(SnapshotError::NotFound { name: name.to_string() }),
        }
    }

    /// List all snapshots (sorted by name, B-tree key order).
    pub fn list(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
    ) -> Result<Vec<SnapshotRecord>, SnapshotError> {
        let mut records = Vec::new();
        self.tree.for_each_with_omap(dev, omap, |_key, value| {
            if let Ok(r) = SnapshotRecord::from_bytes(value) {
                records.push(r);
            }
            true
        })?;
        Ok(records)
    }

    /// Delete a snapshot by name. Returns the removed record.
    pub fn delete(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        name: &str,
    ) -> Result<SnapshotRecord, SnapshotError> {
        let key = name.as_bytes().to_vec();
        match self.tree.search_with_omap(dev, omap, &key)? {
            Some(value) => {
                let record = SnapshotRecord::from_bytes(&value)
                    .map_err(SnapshotError::Format)?;
                self.tree.delete_with_omap(dev, alloc, omap, &key)?;
                Ok(record)
            }
            None => Err(SnapshotError::NotFound { name: name.to_string() }),
        }
    }
}

// ── Snapshot record ───────────────────────────────────────────────

/// Metadata for a single named snapshot.
#[derive(Debug, Clone)]
pub struct SnapshotRecord {
    /// User-visible snapshot name (1–255 bytes UTF-8).
    pub name: String,
    /// Creation timestamp (nanoseconds since epoch).
    pub created: u64,
    /// Frozen omap B-tree root (physical address).
    pub omap_root: BlockAddress,
    /// Frozen inode tree root (OID, resolved via the frozen omap).
    pub volume_root: BlockAddress,
    /// Frozen next OID counter.
    pub next_oid: u64,
    /// Frozen next inode ID counter.
    pub next_inode_id: u64,
    /// Volume used blocks at snapshot time.
    pub used_blocks: u64,
    /// ID of the volume this volume belongs to (0 or missing → defaults to 1).
    pub volume_id: u64,
    /// Non-zero when this snapshot is pinned against deletion.
    ///
    /// A guard rail, not a control: the permission needed to authorise a
    /// deletion is the same permission needed to clear this field, and anyone
    /// who can write to the image file can clear it with `dd`. What it does
    /// buy is protection from the deletions that happen without anyone
    /// deciding — the mount prunes its own auto-snapshots, oldest first, with
    /// no confirmation — and from the wrong name typed after `--yes`.
    /// See docs/SECURITY.md.
    pub locked: u64,
}

impl SnapshotRecord {
    /// Serialize to bytes for B-tree storage.
    ///
    /// Layout: name_len(u16) + name(bytes) + created(u64) + omap_root(u64)
    ///       + volume_root(u64) + next_oid(u64) + next_inode_id(u64)
    ///       + used_blocks(u64) + volume_id(u64) + locked(u64)
    ///
    /// `locked` is appended, so a record written before it existed simply ends
    /// early and reads back unlocked.
    pub fn to_bytes(&self) -> Vec<u8> {
        let name_bytes = self.name.as_bytes();
        let total = 2 + name_bytes.len() + 8 * 8; // 8 u64 fields
        let mut buf = vec![0u8; total];
        let mut pos = 0;

        buf[pos..pos + 2].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        pos += 2;
        buf[pos..pos + name_bytes.len()].copy_from_slice(name_bytes);
        pos += name_bytes.len();
        buf[pos..pos + 8].copy_from_slice(&self.created.to_le_bytes());
        pos += 8;
        buf[pos..pos + 8].copy_from_slice(&self.omap_root.to_le_bytes());
        pos += 8;
        buf[pos..pos + 8].copy_from_slice(&self.volume_root.to_le_bytes());
        pos += 8;
        buf[pos..pos + 8].copy_from_slice(&self.next_oid.to_le_bytes());
        pos += 8;
        buf[pos..pos + 8].copy_from_slice(&self.next_inode_id.to_le_bytes());
        pos += 8;
        buf[pos..pos + 8].copy_from_slice(&self.used_blocks.to_le_bytes());
        pos += 8;
        buf[pos..pos + 8].copy_from_slice(&self.volume_id.to_le_bytes());
        pos += 8;
        buf[pos..pos + 8].copy_from_slice(&self.locked.to_le_bytes());
        buf
    }

    /// Deserialize from bytes.
    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        if data.len() < 2 {
            return Err("snapshot record too short".into());
        }
        let mut pos = 0;

        let read_u64 = |d: &[u8], p: usize| -> u64 {
            u64::from_le_bytes([d[p], d[p+1], d[p+2], d[p+3], d[p+4], d[p+5], d[p+6], d[p+7]])
        };

        let name_len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if pos + name_len + 48 > data.len() {
            return Err("snapshot record truncated".into());
        }
        let name = String::from_utf8(data[pos..pos + name_len].to_vec())
            .map_err(|e| format!("invalid snapshot name: {}", e))?;
        pos += name_len;
        let created = read_u64(data, pos); pos += 8;
        let omap_root = read_u64(data, pos); pos += 8;
        let volume_root = read_u64(data, pos); pos += 8;
        let next_oid = read_u64(data, pos); pos += 8;
        let next_inode_id = read_u64(data, pos); pos += 8;
        let used_blocks = read_u64(data, pos); pos += 8;

        // New field (v7+): volume_id. Default to 1 for old records.
        let volume_id = if pos + 8 <= data.len() {
            let v = read_u64(data, pos);
            pos += 8;
            v
        } else {
            1 // legacy: single-volume mode, default to volume 1
        };
        // Appended after the format shipped: a record written before it
        // existed ends here and reads back unlocked, which is the right
        // default for every snapshot that predates the field.
        let locked = if pos + 8 <= data.len() { read_u64(data, pos) } else { 0 };

        Ok(SnapshotRecord {
            name, created, omap_root, volume_root, next_oid, next_inode_id,
            used_blocks, volume_id, locked,
        })
    }
}

// ── Snapshot open (for read-only mount) ──────────────────────────

/// Open a snapshot for read-only access.
///
/// Returns (ObjectMap, Volume) constructed from the frozen record.
/// The ObjectMap is rooted at the snapshot's omap_root.
/// The Volume uses the snapshot's frozen volume_root.
/// `sampling_factor` comes from the superblock; it decides which data blocks
/// get their recorded checksum verified when this frozen view is read. A
/// snapshot read with 0 verifies nothing, which is how `send` used to copy
/// unverified bytes into a backup stream.
pub fn snapshot_open(
    record: &SnapshotRecord,
    sampling_factor: u64,
) -> (ObjectMap, crate::volume::Volume) {
    snapshot_open_as(record, sampling_factor, None)
}

/// Open a snapshot inheriting the parent volume's encryption fields.
///
/// A snapshot freezes an encrypted volume's trees AS ciphertext, so the
/// synthetic record this builds must say so. Hardcoding `encrypted: false`
/// here made every per-file read through a snapshot skip FEK resolution —
/// the frozen inode's `engram.fek_id` was there, and nothing looked at it.
pub fn snapshot_open_as(
    record: &SnapshotRecord,
    sampling_factor: u64,
    parent: Option<&crate::volume::VolumeRecord>,
) -> (ObjectMap, crate::volume::Volume) {
    // The snapshot's trees live on the slot of the volume they froze. With
    // the parent record in hand that is `key_slot()`; without it, slot 1 —
    // where the session's unlock installs the key of the one volume it
    // opened. NOT the synthesized record's `key_slot()`: that record says
    // `encrypted: false` below, which means "this caller did not know", and
    // deriving "plaintext" from "did not know" sent every snapshot read on
    // an encrypted image to the container slot — restore returned
    // ciphertext, history and path lookup reported files as missing.
    let key = match parent {
        Some(p) => p.key_slot(),
        None => crate::block::KEY_VOLUME_DEFAULT,
    };
    let omap = ObjectMap::with_root(record.omap_root, record.next_oid).keyed(key);
    let (encrypted, keybag_block, encryption_mode, volume_uuid, vkb_mirror) = match parent {
        Some(p) => (p.encrypted, p.keybag_block, p.encryption_mode, p.volume_uuid, p.vkb_mirror),
        None => (false, 0, 0, [0; 16], 0),
    };
    let vol_record = crate::volume::VolumeRecord {
        volume_id: record.volume_id,
        name: format!("snapshot:{}", record.name),
        inode_tree_root: record.volume_root,
        next_inode_id: record.next_inode_id,
        quota_blocks: 0,
        reserve_blocks: 0,
        used_blocks: record.used_blocks,
        created: record.created,
        modified: record.created,
        omap_root: 0,
        next_oid: 0,
        encrypted,
        keybag_block,
        encryption_mode,
        volume_uuid,
        vkb_mirror,
    };
    let mut vol = crate::volume::Volume::open(vol_record, sampling_factor);
    vol.set_key_id(key);
    (omap, vol)
}

// ── Snapshot create ───────────────────────────────────────────────

/// Create a snapshot of the current volume state.
///
/// Freezes the filesystem by:
///   1. Walking all omap B-tree nodes and calling ref_block() on each
///   2. Walking omap entries — ref_block() each physical block (inode tree nodes)
///   3. Walking the inode tree (via omap) to ref all data blocks, dir nodes,
///      and overflow blocks
///   4. Inserting a SnapshotRecord into the catalog
///
/// After this, any live CoW operation on these blocks will detect rc > 1
/// and allocate new blocks instead of writing in-place.
///
/// This is O(total referenced blocks), which is necessary because
/// cow_write() writes in-place when rc=1, which would destroy snapshot data.
pub fn snapshot_create(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    omap: &ObjectMap,
    sb: &Superblock,
    catalog: &mut SnapshotCatalog,
    container_omap: &mut ObjectMap,
    name: &str,
    volume_id: u64,
) -> Result<SnapshotRecord, SnapshotError> {
    // Validate name
    if name.is_empty() || name.len() > 255 {
        return Err(SnapshotError::InvalidName(
            "name must be 1–255 bytes".into(),
        ));
    }
    // Check duplicate
    if catalog.lookup(dev, container_omap, name).is_ok() {
        return Err(SnapshotError::AlreadyExists { name: name.to_string() });
    }

    let omap_root = omap.root();
    if omap_root != 0 && omap_root != BLOCK_ADDR_INVALID {
        ref_all_blocks(dev, alloc, omap, sb)?;
    }

    let record = SnapshotRecord {
        name: name.to_string(),
        created: crate::inode::now_ns(),
        omap_root,
        volume_root: sb.volume_root,
        next_oid: omap.next_oid(),
        next_inode_id: sb.next_inode_id,
        used_blocks: sb.used_blocks,
        volume_id,
        locked: 0,
    };
    catalog.insert(dev, alloc, container_omap, &record)?;
    Ok(record)
}

/// Increment refcount on ALL blocks referenced by the current volume state.
///
/// Mirrors the walk pattern from recover_orphans() in checkpoint.rs but
/// calls ref_block() instead of inserting into a reachable set.
fn ref_all_blocks(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    omap: &ObjectMap,
    sb: &Superblock,
) -> Result<(), SnapshotError> {
    let omap_root = omap.root();

    // Step 1: Walk omap B-tree nodes (physical), ref each
    let omap_tree = BTree::with_root(omap_root);
    let mut omap_node_addrs: Vec<BlockAddress> = Vec::new();
    omap_tree.walk_all(dev, &mut omap_node_addrs, |_k, _v| Ok(()))?;
    for addr in &omap_node_addrs {
        alloc.ref_block(*addr)
            .map_err(|e| SnapshotError::Allocator(format!("ref omap node {}: {}", addr, e)))?;
    }

    // Step 2: Walk inode tree via omap — collect node addresses + data blocks.
    // walk_all_with_omap collects physical node addresses (the same blocks that
    // omap entries map to), so we don't need a separate omap entry walk.
    if sb.volume_root != BLOCK_ADDR_INVALID {
        let inode_tree = BTree::with_root(sb.volume_root);
        let mut inode_node_addrs: Vec<BlockAddress> = Vec::new();
        let mut data_addrs: Vec<BlockAddress> = Vec::new();
        let mut overflow_addrs: Vec<BlockAddress> = Vec::new();
        let mut dir_roots: Vec<BlockAddress> = Vec::new();
        let mut xattr_roots: Vec<BlockAddress> = Vec::new();

        inode_tree.walk_all_with_omap(dev, omap, &mut inode_node_addrs, |_key, value| {
            if let Ok((inode, ov_addr)) = Inode::from_bytes_ext(value) {
                match inode.inode_type {
                    InodeType::File | InodeType::Symlink => {
                        for ext in &inode.extents {
                            if ext.is_hole() { continue; }
                            for b in 0..ext.count {
                                data_addrs.push(ext.start + b);
                            }
                        }
                    }
                    InodeType::Directory => {
                        if let Some(ext) = inode.extents.first() {
                            if ext.start != BLOCK_ADDR_INVALID {
                                dir_roots.push(ext.start);
                            }
                        }
                    }
                }
                if inode.xattr_tree_root != 0 {
                    xattr_roots.push(inode.xattr_tree_root);
                }
                if let Some(addr) = ov_addr {
                    if addr != 0 {
                        overflow_addrs.push(addr);
                    }
                }
            }
            Ok(())
        })?;

        // Ref inode tree node blocks (resolved physical addresses)
        for addr in &inode_node_addrs {
            alloc.ref_block(*addr)
                .map_err(|e| SnapshotError::Allocator(
                    format!("ref inode node {}: {}", addr, e),
                ))?;
        }

        // Ref file data blocks
        for addr in &data_addrs {
            alloc.ref_block(*addr)
                .map_err(|e| SnapshotError::Allocator(
                    format!("ref data block {}: {}", addr, e),
                ))?;
        }

        // Ref directory B-tree nodes (walk each dir tree via omap)
        for dir_root in dir_roots {
            let dir_tree = BTree::with_root(dir_root);
            let mut dir_node_blocks: Vec<BlockAddress> = Vec::new();
            dir_tree.walk_all_with_omap(dev, omap, &mut dir_node_blocks, |_k, _v| Ok(()))?;
            for addr in dir_node_blocks {
                alloc.ref_block(addr)
                    .map_err(|e| SnapshotError::Allocator(
                        format!("ref dir node {}: {}", addr, e),
                    ))?;
            }
        }

        // Ref xattr B-tree nodes (walk each xattr tree via omap)
        for xattr_root in xattr_roots {
            let xattr_tree = BTree::with_root(xattr_root);
            let mut xattr_node_blocks: Vec<BlockAddress> = Vec::new();
            xattr_tree.walk_all_with_omap(dev, omap, &mut xattr_node_blocks, |_k, _v| Ok(()))?;
            for addr in xattr_node_blocks {
                alloc.ref_block(addr)
                    .map_err(|e| SnapshotError::Allocator(
                        format!("ref xattr node {}: {}", addr, e),
                    ))?;
            }
        }

        // Ref overflow chain blocks and their extents.
        // Slot 1 like every other read in this walk: this function predates
        // per-volume slots and reads the whole volume on the default. A
        // snapshot of a volume NOT on slot 1 (plaintext beside an encrypted
        // sibling) needs the key threaded through this walk — same work as
        // fsck's per-volume keys, not a one-line patch here.
        for ov_addr in overflow_addrs {
            if let Ok((chain_blocks, extents)) = collect_overflow_blocks(dev, ov_addr, crate::block::KEY_VOLUME_DEFAULT) {
                for addr in chain_blocks {
                    alloc.ref_block(addr)
                        .map_err(|e| SnapshotError::Allocator(
                            format!("ref overflow block {}: {}", addr, e),
                        ))?;
                }
                for ext in extents {
                    // Holes own no physical blocks. Without this guard a
                    // sparse file with overflow extents made snapshot_create
                    // ref blocks 0..count — the checkpoint ring — while
                    // snapshot_delete (correctly) skipped them: permanent
                    // refcount inflation.
                    if ext.is_hole() { continue; }
                    for b in 0..ext.count {
                        alloc.ref_block(ext.start + b)
                            .map_err(|e| SnapshotError::Allocator(
                                format!("ref overflow data {}: {}", ext.start + b, e),
                            ))?;
                    }
                }
            }
        }
    }
    Ok(())
}

// ── Snapshot delete & space ───────────────────────────────────────

/// Report from a snapshot deletion.
#[derive(Debug, Default)]
pub struct SnapshotDeleteReport {
    /// Omap tree nodes freed (rc reached 0).
    pub omap_nodes_freed: u64,
    /// Data/inode/dir blocks freed (rc reached 0).
    pub data_blocks_freed: u64,
    /// Total blocks freed.
    pub total_blocks_freed: u64,
}

/// Pin a snapshot against deletion, or release the pin.
///
/// The lock lives in the snapshot record, so it survives unmount and travels
/// with the image. It stops the deletions that happen without anyone deciding —
/// the mount prunes its own auto-snapshots oldest-first with no confirmation —
/// and the wrong name typed after `--yes`. It is not a security boundary:
/// clearing the field needs exactly the write access that deleting the snapshot
/// needs. See docs/SECURITY.md.
pub fn snapshot_set_lock(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    catalog: &mut SnapshotCatalog,
    container_omap: &mut ObjectMap,
    name: &str,
    locked: bool,
) -> Result<(), SnapshotError> {
    let mut record = catalog.lookup(dev, container_omap, name)?;
    record.locked = if locked { 1 } else { 0 };
    catalog.delete(dev, alloc, container_omap, name)?;
    catalog.insert(dev, alloc, container_omap, &record)?;
    Ok(())
}

/// Delete a snapshot and reclaim exclusive space.
///
/// Inverse of snapshot_create: unref_block() on every block that was
/// ref'd during creation. Blocks reaching rc=0 are freed immediately
/// (CONTRACT §1).
pub fn snapshot_delete(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    catalog: &mut SnapshotCatalog,
    container_omap: &mut ObjectMap,
    name: &str,
) -> Result<SnapshotDeleteReport, SnapshotError> {
    // The default slot. Correct for a plaintext volume (no key installed, so
    // every read is plaintext) and for the mount's own auto-pruning, which
    // holds the volume unlocked on slot 1. A snapshot of an encrypted volume
    // whose key is NOT on slot 1 must use `snapshot_delete_keyed`.
    snapshot_delete_keyed(dev, alloc, catalog, container_omap, name,
        crate::block::KEY_VOLUME_DEFAULT)
}

/// Whether a snapshot's frozen trees decrypt under `key` — i.e. whether it
/// really belongs to the volume that owns that key.
///
/// `volume_id` is reused (`next_volume_id` is max-live + 1) and a
/// `SnapshotRecord` carries no `volume_uuid`, so a snapshot record left orphaned
/// by an older `volume_delete` that did not cascade can share the numeric id of
/// a later, unrelated volume. Its trees are ciphertext under the ORIGINAL
/// volume's key, so a walk under the new volume's key fails the btree checksum.
/// A caller sweeping snapshots by id uses this to tell "mine" from "a stranger
/// that recycled my id": a genuine snapshot's omap root walks clean under the
/// key; the stranger's does not. Plaintext volumes have no key, so every read
/// is plaintext and this is trivially true — which is correct, a same-id
/// plaintext orphan is safe to reclaim.
pub fn snapshot_decrypts_under(
    dev: &BlockDevice,
    record: &SnapshotRecord,
    key: crate::block::KeyId,
) -> bool {
    if record.omap_root == 0 || record.omap_root == BLOCK_ADDR_INVALID {
        return true;
    }
    let omap_tree = BTree::with_root(record.omap_root).keyed(key);
    let mut nodes: Vec<BlockAddress> = Vec::new();
    omap_tree.walk_all(dev, &mut nodes, |_k, _v| Ok(())).is_ok()
}

/// [`snapshot_delete`] on the parent volume's key slot.
///
/// Freeing a snapshot's blocks means walking its frozen trees to find them,
/// and on an encrypted volume those trees are ciphertext under the volume's
/// key. Reading them on the wrong slot does not just fail — it can decrypt to
/// plausible garbage and hand `unref_block` addresses that belong to something
/// else. The key is the caller's to supply because only it knows which volume
/// this snapshot froze and which slot that volume was unlocked onto.
pub fn snapshot_delete_keyed(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    catalog: &mut SnapshotCatalog,
    container_omap: &mut ObjectMap,
    name: &str,
    key: crate::block::KeyId,
) -> Result<SnapshotDeleteReport, SnapshotError> {
    // The one chokepoint. Every delete path — the CLI, engramctl, and the
    // mount's own auto-pruning — comes through here, so the check belongs here
    // rather than in each caller, where the next caller would forget it.
    if let Ok(existing) = catalog.lookup(dev, container_omap, name) {
        if existing.locked != 0 {
            return Err(SnapshotError::Format(format!(
                "snapshot '{}' is locked against deletion; unlock it first with \
                 `engram-fs snapshot unlock {}`", name, name)));
        }
    }

    // Remove record from catalog first
    let record = catalog.delete(dev, alloc, container_omap, name)?;

    let mut report = SnapshotDeleteReport::default();

    let omap_root = record.omap_root;
    if omap_root == 0 || omap_root == BLOCK_ADDR_INVALID {
        return Ok(report);
    }

    // Collect all blocks referenced by this snapshot, on the parent's key.
    let blocks = collect_all_referenced_blocks(dev, &record, key)?;

    // Unref omap tree nodes
    for addr in &blocks.omap_nodes {
        let new_rc = alloc.unref_block(*addr)
            .map_err(|e| SnapshotError::Allocator(format!("unref omap node {}: {}", addr, e)))?;
        if new_rc == 0 {
            report.omap_nodes_freed += 1;
            report.total_blocks_freed += 1;
        }
    }

    // Unref omap physical entries (inode tree nodes)
    for addr in &blocks.omap_phys {
        let new_rc = alloc.unref_block(*addr)
            .map_err(|e| SnapshotError::Allocator(format!("unref inode node {}: {}", addr, e)))?;
        if new_rc == 0 {
            report.data_blocks_freed += 1;
            report.total_blocks_freed += 1;
        }
    }

    // Unref data blocks, dir nodes, overflow blocks
    for addr in &blocks.data_blocks {
        let new_rc = alloc.unref_block(*addr)
            .map_err(|e| SnapshotError::Allocator(format!("unref data block {}: {}", addr, e)))?;
        if new_rc == 0 {
            report.data_blocks_freed += 1;
            report.total_blocks_freed += 1;
        }
    }

    Ok(report)
}

/// Calculate the exclusive space cost of a snapshot.
///
/// CONTRACT §9: each snapshot must expose its exclusive space cost.
/// Exclusive = blocks whose refcount == 1, meaning only this snapshot
/// references them. Deleting this snapshot would free exactly these blocks.
///
/// Returns (exclusive_blocks, exclusive_bytes).
pub fn snapshot_exclusive_space(
    dev: &BlockDevice,
    alloc: &Allocator,
    catalog: &SnapshotCatalog,
    container_omap: &ObjectMap,
    name: &str,
) -> Result<(u64, u64), SnapshotError> {
    let record = catalog.lookup(dev, container_omap, name)?;

    let omap_root = record.omap_root;
    if omap_root == 0 || omap_root == BLOCK_ADDR_INVALID {
        return Ok((0, 0));
    }

    // Exclusive-space accounting keeps the historical default slot; a keyed
    // variant would follow the same pattern as `snapshot_delete_keyed` if a
    // caller ever needs the cost of an encrypted snapshot off the mount path.
    let blocks = collect_all_referenced_blocks(dev, &record, crate::block::KEY_VOLUME_DEFAULT)?;

    let mut exclusive = 0u64;
    for addr in blocks.all_addrs() {
        let rc = alloc.refcount(addr)
            .map_err(|e| SnapshotError::Allocator(format!("refcount {}: {}", addr, e)))?;
        if rc == 1 {
            exclusive += 1;
        }
    }

    Ok((exclusive, exclusive * crate::block::BLOCK_SIZE as u64))
}

/// All block addresses referenced by a snapshot, categorized.
struct ReferencedBlocks {
    omap_nodes: Vec<BlockAddress>,
    omap_phys: Vec<BlockAddress>,
    data_blocks: Vec<BlockAddress>,
}

impl ReferencedBlocks {
    /// Iterator over all unique addresses.
    fn all_addrs(&self) -> Vec<BlockAddress> {
        let mut all = Vec::new();
        all.extend_from_slice(&self.omap_nodes);
        all.extend_from_slice(&self.omap_phys);
        all.extend_from_slice(&self.data_blocks);
        all
    }
}

/// Collect all blocks referenced by a snapshot's frozen state.
///
/// `key` is the slot the snapshot's parent volume lives on. A snapshot froze
/// its parent's trees, so on an encrypted volume every node here is ciphertext
/// under that key; reading them on the default slot returns AES noise, and the
/// walk then either fails outright or — worse — silently collects garbage
/// addresses to unref. Threaded explicitly rather than assumed from the
/// ambient ring: "which key" is a property of the volume, never of where the
/// caller happened to install one.
fn collect_all_referenced_blocks(
    dev: &BlockDevice,
    record: &SnapshotRecord,
    key: crate::block::KeyId,
) -> Result<ReferencedBlocks, SnapshotError> {
    let mut blocks = ReferencedBlocks {
        omap_nodes: Vec::new(),
        omap_phys: Vec::new(),
        data_blocks: Vec::new(),
    };

    let snap_omap = ObjectMap::with_root(record.omap_root, record.next_oid).keyed(key);

    // Omap B-tree nodes
    let omap_tree = BTree::with_root(record.omap_root).keyed(key);
    omap_tree.walk_all(dev, &mut blocks.omap_nodes, |_k, _v| Ok(()))?;

    // Inode tree: walk_all_with_omap collects physical node addresses
    // (same blocks that omap entries map to) — no separate omap entry walk needed.
    if record.volume_root != BLOCK_ADDR_INVALID {
        let inode_tree = BTree::with_root(record.volume_root).keyed(key);
        let mut dir_roots: Vec<BlockAddress> = Vec::new();
        let mut xattr_roots: Vec<BlockAddress> = Vec::new();
        let mut overflow_addrs: Vec<BlockAddress> = Vec::new();

        inode_tree.walk_all_with_omap(dev, &snap_omap, &mut blocks.omap_phys, |_key, value| {
            if let Ok((inode, ov_addr)) = Inode::from_bytes_ext(value) {
                match inode.inode_type {
                    InodeType::File | InodeType::Symlink => {
                        for ext in &inode.extents {
                            if ext.is_hole() { continue; } // no physical blocks
                            for b in 0..ext.count {
                                blocks.data_blocks.push(ext.start + b);
                            }
                        }
                    }
                    InodeType::Directory => {
                        if let Some(ext) = inode.extents.first() {
                            if ext.start != BLOCK_ADDR_INVALID {
                                dir_roots.push(ext.start);
                            }
                        }
                    }
                }
                if inode.xattr_tree_root != 0 {
                    xattr_roots.push(inode.xattr_tree_root);
                }
                if let Some(addr) = ov_addr {
                    if addr != 0 {
                        overflow_addrs.push(addr);
                    }
                }
            }
            Ok(())
        })?;

        // Directory B-tree nodes
        for dir_root in dir_roots {
            let dir_tree = BTree::with_root(dir_root).keyed(key);
            let mut dir_node_blocks: Vec<BlockAddress> = Vec::new();
            dir_tree.walk_all_with_omap(dev, &snap_omap, &mut dir_node_blocks, |_k, _v| Ok(()))?;
            blocks.data_blocks.extend(dir_node_blocks);
        }

        // Xattr B-tree nodes
        for xattr_root in xattr_roots {
            let xattr_tree = BTree::with_root(xattr_root).keyed(key);
            let mut xattr_node_blocks: Vec<BlockAddress> = Vec::new();
            xattr_tree.walk_all_with_omap(dev, &snap_omap, &mut xattr_node_blocks, |_k, _v| Ok(()))?;
            blocks.data_blocks.extend(xattr_node_blocks);
        }

        // Overflow chains — the parent volume's key, same reach and same
        // ceiling as the walk in `ref_all_blocks` above.
        for ov_addr in overflow_addrs {
            if let Ok((chain_blocks, extents)) = collect_overflow_blocks(dev, ov_addr, key) {
                blocks.data_blocks.extend(chain_blocks);
                for ext in extents {
                    if ext.is_hole() { continue; }
                    for b in 0..ext.count {
                        blocks.data_blocks.push(ext.start + b);
                    }
                }
            }
        }
    }

    Ok(blocks)
}

// ── Snapshot diff ─────────────────────────────────────────────────

/// Type of change for a snapshot diff entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeType {
    /// Inode exists in snapshot B but not in snapshot A.
    Added,
    /// Inode exists in snapshot A but not in snapshot B.
    Deleted,
    /// Inode exists in both but its content changed (different size,
    /// different data blocks, or different modification timestamp).
    Modified,
}

impl std::fmt::Display for ChangeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChangeType::Added => write!(f, "A"),
            ChangeType::Deleted => write!(f, "D"),
            ChangeType::Modified => write!(f, "M"),
        }
    }
}

/// A single inode-level change between two snapshots.
///
/// Produced by `snapshot_diff()`. Contains enough information for
/// human-readable display (name, sizes, change type) and for
/// downstream consumers (inode_id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotDiffEntry {
    /// Inode ID of the changed object.
    pub inode_id: InodeId,
    /// Best-effort name (from directory listing). May be `"<unknown>"` if
    /// the inode is not reachable from the root directory.
    pub name: String,
    /// What kind of change this is.
    pub change: ChangeType,
    /// Size in snapshot A (None if Added).
    pub old_size: Option<u64>,
    /// Size in snapshot B (None if Deleted).
    pub new_size: Option<u64>,
    /// Type of the inode (File, Directory, Symlink).
    /// For Deleted entries, from the old snapshot. For Added/Modified, from the new.
    pub inode_type: InodeType,
}

/// Compute the inode-level diff between two snapshots.
///
/// Opens both snapshot records as frozen `(ObjectMap, Volume)`, walks
/// their inode trees, and emits one `SnapshotDiffEntry` per changed inode.
///
/// **Contracts**:
/// - Read-only: no mutations to the block device or any omap.
/// - Output is sorted by inode_id ascending.
/// - The root inode (id=1) is present in both snapshots and is excluded
///   from the diff (directory metadata changes are not surfaced).
/// - Name resolution is best-effort: walks the directory tree of the
///   snapshot that contains the inode (B for Added, A for Deleted, B for
///   Modified). Orphaned inodes get `"<unknown>"`.
pub fn snapshot_diff(
    dev: &BlockDevice,
    snap_a: &SnapshotRecord,
    snap_b: &SnapshotRecord,
) -> Result<Vec<SnapshotDiffEntry>, SnapshotError> {
    // Open both frozen states. 0 is correct here: a diff compares inode
    // metadata — names, sizes, types — and never reads a data block, so there
    // is no data checksum to verify.
    let (omap_a, vol_a) = snapshot_open(snap_a, 0);
    let (omap_b, vol_b) = snapshot_open(snap_b, 0);

    // Collect inode maps: InodeId → (InodeType, size, modified_timestamp)
    let inodes_a = collect_inode_map(dev, &omap_a, snap_a.volume_root)?;
    let inodes_b = collect_inode_map(dev, &omap_b, snap_b.volume_root)?;

    // Build name maps from directory trees
    let names_a = build_name_map(dev, &omap_a, &vol_a);
    let names_b = build_name_map(dev, &omap_b, &vol_b);

    // Merge-diff by InodeId
    let mut entries = Vec::new();

    // Collect all inode IDs from both sides
    let mut all_ids: Vec<InodeId> = inodes_a.keys().chain(inodes_b.keys()).copied().collect();
    all_ids.sort_unstable();
    all_ids.dedup();

    for id in all_ids {
        // Skip root inode — always present, directory metadata noise
        if id == ROOT_INODE {
            continue;
        }

        match (inodes_a.get(&id), inodes_b.get(&id)) {
            (None, Some(info_b)) => {
                // Added
                let name = names_b.get(&id).cloned()
                    .unwrap_or_else(|| "<unknown>".to_string());
                entries.push(SnapshotDiffEntry {
                    inode_id: id,
                    name,
                    change: ChangeType::Added,
                    old_size: None,
                    new_size: Some(info_b.size),
                    inode_type: info_b.inode_type,
                });
            }
            (Some(info_a), None) => {
                // Deleted
                let name = names_a.get(&id).cloned()
                    .unwrap_or_else(|| "<unknown>".to_string());
                entries.push(SnapshotDiffEntry {
                    inode_id: id,
                    name,
                    change: ChangeType::Deleted,
                    old_size: Some(info_a.size),
                    new_size: None,
                    inode_type: info_a.inode_type,
                });
            }
            (Some(info_a), Some(info_b)) => {
                // Both present — check if actually different
                if info_a.size != info_b.size || info_a.modified != info_b.modified {
                    let name = names_b.get(&id).cloned()
                        .unwrap_or_else(|| "<unknown>".to_string());
                    entries.push(SnapshotDiffEntry {
                        inode_id: id,
                        name,
                        change: ChangeType::Modified,
                        old_size: Some(info_a.size),
                        new_size: Some(info_b.size),
                        inode_type: info_b.inode_type,
                    });
                }
            }
            (None, None) => unreachable!(),
        }
    }

    Ok(entries)
}

/// Lightweight summary of an inode from the B-tree.
struct InodeInfo {
    inode_type: InodeType,
    size: u64,
    modified: u64,
}

/// Walk the inode B-tree of a frozen snapshot, collecting InodeInfo per inode.
fn collect_inode_map(
    dev: &BlockDevice,
    omap: &ObjectMap,
    volume_root: BlockAddress,
) -> Result<HashMap<InodeId, InodeInfo>, SnapshotError> {
    let mut map = HashMap::new();
    if volume_root == 0 || volume_root == BLOCK_ADDR_INVALID {
        return Ok(map);
    }
    let tree = BTree::with_root(volume_root);
    tree.for_each_with_omap(dev, omap, |key, value| {
        if key.len() >= 8 {
            let id = u64::from_le_bytes(key[..8].try_into().unwrap());
            if let Ok((inode, _overflow)) = Inode::from_bytes_ext(value) {
                map.insert(id, InodeInfo {
                    inode_type: inode.inode_type,
                    size: inode.size,
                    modified: inode.modified,
                });
            }
        }
        true
    })?;
    Ok(map)
}

/// Build a mapping from InodeId → path name by walking the directory tree.
///
/// Best-effort: if the walk fails (corrupt tree), returns whatever was
/// collected so far. Orphaned inodes won't appear in the map.
fn build_name_map(
    dev: &BlockDevice,
    omap: &ObjectMap,
    vol: &crate::volume::Volume,
) -> HashMap<InodeId, String> {
    let mut names = HashMap::new();
    // Recursive walk from root
    build_name_map_recursive(dev, omap, vol, ROOT_INODE, "", &mut names, 0);
    names
}

/// Recursively walk directories, building the name map.
/// Depth guard at 128 (same as clone depth limit).
fn build_name_map_recursive(
    dev: &BlockDevice,
    omap: &ObjectMap,
    vol: &crate::volume::Volume,
    dir_id: InodeId,
    prefix: &str,
    names: &mut HashMap<InodeId, String>,
    depth: u32,
) {
    if depth > 128 {
        return;
    }
    let entries = match vol.list_dir_entries_with_omap(dev, omap, dir_id) {
        Ok(e) => e,
        Err(_) => return, // best-effort
    };
    for entry in entries {
        let path = if prefix.is_empty() {
            format!("/{}", entry.name)
        } else {
            format!("{}/{}", prefix, entry.name)
        };
        names.insert(entry.inode_id, path.clone());
        if entry.entry_type == InodeType::Directory {
            build_name_map_recursive(dev, omap, vol, entry.inode_id, &path, names, depth + 1);
        }
    }
}

#[cfg(test)]
#[path = "snapshot_test.rs"]
mod tests;
