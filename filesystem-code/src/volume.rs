/// Volume — logical filesystem partition within a container.
///
/// Each volume has its own inode B-tree, independent inode ID space,
/// and optional quota/reserve. Multiple volumes share the container's
/// block pool via the allocator.
///
/// CONTRACT §10: quota enforcement is hard. CoW-induced allocations
/// count against the volume's quota. Reserve and quota are independently
/// configurable per volume.
///
/// DESIGN: Container → Volume model. No fixed partitions — space is
/// allocated on demand with optional per-volume reserve and quota.

use crate::allocator::{Allocator, AllocatorError};
use crate::block::{BlockAddress, BlockDevice, BLOCK_SIZE};
use crate::btree::{BTree, BTreeError};
use crate::compress::{CompressError, COMPRESSION_XATTR_NAME, block_table_from_bytes, read_compressed_range, decompress_full};
use crate::cow::{self, CowError};
use crate::directory::{DirEntry, DirError, Directory};
use crate::xattr::{XattrStore, XattrError};
use crate::omap::ObjectMap;
use crate::inode::{
    Extent, Inode, InodeId, InodeType, Timestamp, now_ns,
    ROOT_INODE, FIRST_USER_INODE,
    write_extent_overflow, read_extent_overflow, free_extent_overflow,
};

/// Worst-case block overhead for a single B-tree mutation (insert/update).
///
/// Accounts for: split cascade up to depth 4 (4 new nodes + 1 new root = 5),
/// plus extent overflow write (up to 3 blocks for large extent lists).
/// Generous upper bound — matches linux-apfs-rw strategy of coarse pre-check (ref only).
/// Worst-case B-tree overhead per mutation (depth of tree × CoW path).
/// A tree with 200+ entries per leaf reaches depth 4-5 for millions of entries.
/// 8 blocks covers depth 8 — generous upper bound.
const BTREE_WRITE_OVERHEAD: u64 = 8;

/// Overhead for delete-type operations (unlink, rmdir).
/// Deletions net-free space, but need temporary CoW blocks for the B-tree path.
/// Uses a tighter bound since the net effect is freeing space.
/// Reference: linux-apfs-rw transaction.c (APFS_TRANS_DEL = 20 blocks).
const BTREE_DELETE_OVERHEAD: u64 = 4;

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum VolumeError {
    Allocator(AllocatorError),
    BTree(BTreeError),
    Cow(CowError),
    /// Inode not found in the volume's inode tree.
    InodeNotFound { id: InodeId },
    /// Inode already exists (duplicate creation).
    InodeExists { id: InodeId },
    /// Operation would exceed the volume's block quota.
    QuotaExceeded { quota: u64, used: u64, requested: u64 },
    /// No space available in the container pool.
    OutOfSpace,
    /// Volume name is invalid (empty or too long).
    InvalidName(String),
    /// Format/serialization error.
    Format(String),
    /// Inode type mismatch (expected file, got dir or vice versa).
    TypeMismatch { id: InodeId, expected: &'static str },
    /// Directory operation error.
    Dir(DirError),
    /// Extended attribute operation error.
    Xattr(XattrError),
    /// Data block CRC32C checksum mismatch.
    DataChecksumMismatch { addr: BlockAddress, expected: u32, computed: u32 },
    /// Compression/decompression error.
    Compress(CompressError),
}

impl std::fmt::Display for VolumeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VolumeError::Allocator(e) => write!(f, "volume: {}", e),
            VolumeError::BTree(e) => write!(f, "volume: {}", e),
            VolumeError::Cow(e) => write!(f, "volume: {}", e),
            VolumeError::InodeNotFound { id } => write!(f, "volume: inode {} not found", id),
            VolumeError::InodeExists { id } => write!(f, "volume: inode {} already exists", id),
            VolumeError::QuotaExceeded { quota, used, requested } => {
                write!(f, "volume: quota exceeded ({} used + {} requested > {} quota)",
                       used, requested, quota)
            }
            VolumeError::OutOfSpace => write!(f, "volume: no space available"),
            VolumeError::InvalidName(s) => write!(f, "volume: invalid name: {}", s),
            VolumeError::Format(s) => write!(f, "volume: format: {}", s),
            VolumeError::TypeMismatch { id, expected } => {
                write!(f, "volume: inode {} type mismatch, expected {}", id, expected)
            }
            VolumeError::Dir(e) => write!(f, "volume: dir: {}", e),
            VolumeError::Xattr(e) => write!(f, "volume: xattr: {}", e),
            VolumeError::DataChecksumMismatch { addr, expected, computed } => {
                write!(f, "volume: data checksum mismatch at block {} (stored={:#010X}, computed={:#010X})",
                       addr, expected, computed)
            }
            VolumeError::Compress(e) => write!(f, "volume: {}", e),
        }
    }
}

impl std::error::Error for VolumeError {}

impl From<AllocatorError> for VolumeError {
    fn from(e: AllocatorError) -> Self { VolumeError::Allocator(e) }
}
impl From<BTreeError> for VolumeError {
    fn from(e: BTreeError) -> Self { VolumeError::BTree(e) }
}
impl From<CowError> for VolumeError {
    fn from(e: CowError) -> Self { VolumeError::Cow(e) }
}
impl From<DirError> for VolumeError {
    fn from(e: DirError) -> Self { VolumeError::Dir(e) }
}
impl From<XattrError> for VolumeError {
    fn from(e: XattrError) -> Self { VolumeError::Xattr(e) }
}
impl From<CompressError> for VolumeError {
    fn from(e: CompressError) -> Self { VolumeError::Compress(e) }
}

// ── Volume Record (serialized in catalog B-tree) ────────────────────

/// Maximum volume name length in bytes.
pub const MAX_VOLUME_NAME: usize = 255;

/// Persistent volume metadata stored in the container's volume catalog.
///
/// Serialization layout:
///   volume_id:        u64
///   name_len:         u16
///   name:             [u8; name_len]
///   inode_tree_root:  u64
///   next_inode_id:    u64
///   quota_blocks:     u64  (0 = unlimited)
///   reserve_blocks:   u64  (0 = no reserve)
///   used_blocks:      u64
///   created:          u64  (timestamp ns)
///   modified:         u64  (timestamp ns)
///   omap_root:        u64  (v7+)
///   next_oid:         u64  (v7+)
///   encrypted:        u8   (v8+)
///   keybag_block:     u64  (v8+)
///   encryption_mode:  u8   (v8b+)
///   volume_uuid:      [u8; 16]  (v8l+)
///   vkb_mirror:       u64  (v8l+)
#[derive(Debug, Clone)]
pub struct VolumeRecord {
    pub volume_id: u64,
    pub name: String,
    pub inode_tree_root: BlockAddress,
    pub next_inode_id: InodeId,
    pub quota_blocks: u64,
    pub reserve_blocks: u64,
    pub used_blocks: u64,
    pub created: Timestamp,
    pub modified: Timestamp,
    /// Root of this volume's Object Map B-tree (0 = no omap / legacy).
    pub omap_root: BlockAddress,
    /// Next available OID for this volume's Object Map.
    pub next_oid: u64,
    /// Whether this volume is encrypted (AES-256-XTS).
    pub encrypted: bool,
    /// Block address of the keybag for this volume (0 = no keybag / not encrypted).
    pub keybag_block: BlockAddress,
    /// Encryption mode: 0=none, 1=volume-wide v1 (all blocks via BlockDevice),
    /// 2=per-file v1 (FEK derived from VEK + per-file encryption_id),
    /// 3=volume-wide v2 (per-volume key hierarchy, keybag located via CKB),
    /// 4=per-file v2. Modes 0/1/2 keep their existing meanings and code paths.
    pub encryption_mode: u8,
    /// Stable volume identity for the v2 key hierarchy. Mixed into every
    /// keybag slot's KDF salt, so key material can never be lifted across
    /// volumes. All-zero on legacy records (pre-8l) = not a v2 volume.
    pub volume_uuid: [u8; 16],
    /// Mirror block of this volume's v2 keybag (0 = no mirror / not v2).
    /// The primary lives at `keybag_block`; the CKB also records both.
    pub vkb_mirror: BlockAddress,
}

impl VolumeRecord {
    /// Whether this volume's blocks are encrypted device-wide, i.e. by the
    /// BlockDevice under a key slot, rather than per-file by the Volume layer.
    ///
    /// Modes 0/1 are v1 volume-wide, 3 is v2 volume-wide. Modes 2 and 4 are
    /// per-file: their VEK goes to the Volume layer to derive per-file FEKs
    /// and is never installed as a device key, so their B-tree nodes, omap
    /// and directory blocks are plaintext on the platter.
    ///
    /// Five sites spelled this predicate out by hand and two of them left out
    /// mode 4, which is how a mode-4 volume would have been treated as
    /// volume-wide by half the codebase and per-file by the other half.
    pub fn is_volume_wide_encrypted(&self) -> bool {
        self.encrypted && self.encryption_mode != 2 && self.encryption_mode != 4
    }

    /// The key slot this volume's trees belong to.
    ///
    /// Volume-wide encryption means slot 1: that is where `unlock_volume`
    /// installs the VEK for whichever single volume this session opened.
    /// Everything else is genuinely plaintext and must say so, because
    /// `load_volume` locks slot 1 as soon as ANY volume in the catalog is
    /// encrypted — a plaintext volume left on the default would have every
    /// write refused in a container that merely contains an encrypted
    /// sibling. That container is representable now that `volume create`
    /// takes a passphrase.
    pub fn key_slot(&self) -> crate::block::KeyId {
        if self.is_volume_wide_encrypted() {
            crate::block::KEY_VOLUME_DEFAULT
        } else {
            crate::block::KEY_CONTAINER
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let name_bytes = self.name.as_bytes();
        // 82 + name_len + 9 (1 encrypted bool + 8 keybag_block) + 1 (encryption_mode)
        // + 16 (volume_uuid) + 8 (vkb_mirror)
        let total = 8 + 2 + name_bytes.len() + 8 * 9 + 1 + 8 + 1 + 16 + 8;
        let mut buf = vec![0u8; total];
        let mut pos = 0;

        buf[pos..pos+8].copy_from_slice(&self.volume_id.to_le_bytes()); pos += 8;
        buf[pos..pos+2].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes()); pos += 2;
        buf[pos..pos+name_bytes.len()].copy_from_slice(name_bytes); pos += name_bytes.len();
        buf[pos..pos+8].copy_from_slice(&self.inode_tree_root.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.next_inode_id.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.quota_blocks.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.reserve_blocks.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.used_blocks.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.created.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.modified.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.omap_root.to_le_bytes()); pos += 8;
        buf[pos..pos+8].copy_from_slice(&self.next_oid.to_le_bytes()); pos += 8;
        buf[pos] = if self.encrypted { 1 } else { 0 }; pos += 1;
        buf[pos..pos+8].copy_from_slice(&self.keybag_block.to_le_bytes()); pos += 8;
        buf[pos] = self.encryption_mode; pos += 1;
        buf[pos..pos+16].copy_from_slice(&self.volume_uuid); pos += 16;
        buf[pos..pos+8].copy_from_slice(&self.vkb_mirror.to_le_bytes());
        buf
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        if data.len() < 10 {
            return Err("volume record too short".into());
        }
        let mut pos = 0;

        let read_u64 = |d: &[u8], p: usize| -> u64 {
            u64::from_le_bytes([d[p], d[p+1], d[p+2], d[p+3], d[p+4], d[p+5], d[p+6], d[p+7]])
        };

        let volume_id = read_u64(data, pos); pos += 8;
        let name_len = u16::from_le_bytes([data[pos], data[pos+1]]) as usize; pos += 2;
        if pos + name_len + 56 > data.len() {
            return Err("volume record truncated".into());
        }
        let name = String::from_utf8(data[pos..pos+name_len].to_vec())
            .map_err(|e| format!("invalid volume name: {}", e))?;
        pos += name_len;
        let inode_tree_root = read_u64(data, pos); pos += 8;
        let next_inode_id = read_u64(data, pos); pos += 8;
        let quota_blocks = read_u64(data, pos); pos += 8;
        let reserve_blocks = read_u64(data, pos); pos += 8;
        let used_blocks = read_u64(data, pos); pos += 8;
        let created = read_u64(data, pos); pos += 8;
        let modified = read_u64(data, pos); pos += 8;

        // New fields (v7+): omap_root and next_oid.
        // Backward compat: default to 0 if data is too short.
        let (omap_root, next_oid) = if pos + 16 <= data.len() {
            let omap_root = read_u64(data, pos); pos += 8;
            let next_oid = read_u64(data, pos); pos += 8;
            (omap_root, next_oid)
        } else {
            (0, 0)
        };

        // New fields (v8+): encrypted flag and keybag_block.
        // Backward compat: default to false/0 if data is too short.
        let (encrypted, keybag_block) = if pos + 9 <= data.len() {
            let enc = data[pos] != 0; pos += 1;
            let kb = read_u64(data, pos); pos += 8;
            (enc, kb)
        } else {
            (false, 0)
        };

        // New field (v8b+): encryption_mode.
        // Backward compat: default based on encrypted flag.
        let encryption_mode = if pos < data.len() {
            let mode = data[pos]; pos += 1;
            mode
        } else if encrypted {
            1 // Legacy volume-wide encryption
        } else {
            0 // No encryption
        };

        // New fields (v8l+): volume_uuid and vkb_mirror.
        // Backward compat: legacy shorter records get a zero uuid and no mirror.
        let (volume_uuid, vkb_mirror) = if pos + 24 <= data.len() {
            let mut uuid = [0u8; 16];
            uuid.copy_from_slice(&data[pos..pos + 16]); pos += 16;
            let mirror = read_u64(data, pos);
            (uuid, mirror)
        } else {
            ([0u8; 16], 0)
        };

        Ok(VolumeRecord {
            volume_id, name, inode_tree_root, next_inode_id,
            quota_blocks, reserve_blocks, used_blocks, created, modified,
            omap_root, next_oid, encrypted, keybag_block, encryption_mode,
            volume_uuid, vkb_mirror,
        })
    }
}

// ── Volume (in-memory working state) ────────────────────────────────

/// An open volume within the container.
///
/// The volume owns its inode B-tree and tracks used blocks.
/// All inode and data block operations go through this struct,
/// which enforces quota before delegating to the allocator.
pub struct Volume {
    pub record: VolumeRecord,
    /// The volume's inode B-tree (inode_id → serialized Inode).
    inode_tree: BTree,
    /// Data block CRC32C sampling factor. 0 = disabled. Set from superblock on mount.
    pub sampling_factor: u64,
    /// Per-file encryption VEK (set when volume with encryption_mode=2 is unlocked).
    /// Used to derive per-file FEKs via `derive_fek(vek, encryption_id)`.
    pub per_file_vek: Option<crate::crypto::Vek>,
    /// Which device key slot this volume's blocks are written under.
    ///
    /// One container can now hold several independently-keyed volumes, so
    /// "the volume key" stopped being a property of the device and became a
    /// property of the volume. Defaults to the single-tenant slot; a
    /// multi-volume mount assigns each volume its own.
    key: crate::block::KeyId,
}

impl Volume {
    /// Format a new volume: create the inode tree and root directory.
    ///
    /// Returns a Volume ready for use. The caller must persist the
    /// VolumeRecord in the container's volume catalog.
    pub fn format(
        dev: &BlockDevice,
        alloc: &mut Allocator,
        volume_id: u64,
        name: &str,
        quota_blocks: u64,
        reserve_blocks: u64,
    ) -> Result<Self, VolumeError> {
        Self::format_inner(dev, alloc, volume_id, name, quota_blocks, reserve_blocks, false)
    }

    /// Format a new volume with always-CoW B-tree (for omap-backed rollback).
    pub fn format_versioned(
        dev: &BlockDevice,
        alloc: &mut Allocator,
        volume_id: u64,
        name: &str,
        quota_blocks: u64,
        reserve_blocks: u64,
    ) -> Result<Self, VolumeError> {
        Self::format_inner(dev, alloc, volume_id, name, quota_blocks, reserve_blocks, true)
    }

    /// Format a new volume routing inode tree creation through the omap.
    /// The inode tree root becomes an OID (not a physical address).
    pub fn format_with_omap(
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        volume_id: u64,
        name: &str,
        quota_blocks: u64,
        reserve_blocks: u64,
    ) -> Result<Self, VolumeError> {
        Self::format_with_omap_keyed(
            dev, alloc, omap, volume_id, name, quota_blocks, reserve_blocks,
            crate::block::KEY_VOLUME_DEFAULT,
        )
    }

    /// Format a volume whose trees belong to key slot `key` from their first
    /// block.
    ///
    /// This exists instead of a `set_key_id` after the fact because format
    /// WRITES: the root inode goes into the inode tree here, and a block's
    /// key is bound when it enters the cache, not when it is flushed. A
    /// volume formatted on the default slot and rebound afterwards has
    /// already handed its first node to the wrong key.
    pub fn format_with_omap_keyed(
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        volume_id: u64,
        name: &str,
        quota_blocks: u64,
        reserve_blocks: u64,
        key: crate::block::KeyId,
    ) -> Result<Self, VolumeError> {
        if name.is_empty() || name.len() > MAX_VOLUME_NAME {
            return Err(VolumeError::InvalidName(
                format!("name must be 1-{} bytes", MAX_VOLUME_NAME),
            ));
        }

        let ts = now_ns();
        let mut inode_tree = BTree::new_versioned()
            .typed(crate::btree::NodeType::InodeTree)
            .keyed(key);

        // Create root directory inode via omap.
        let root_inode = Inode::new_directory(ROOT_INODE);
        let root_key = ROOT_INODE.to_le_bytes().to_vec();
        let value = root_inode.to_bytes();
        inode_tree.insert_with_omap(dev, alloc, omap, root_key, value)?;

        let record = VolumeRecord {
            volume_id,
            name: name.to_string(),
            inode_tree_root: inode_tree.root(),
            next_inode_id: FIRST_USER_INODE,
            quota_blocks,
            reserve_blocks,
            used_blocks: 0,
            created: ts,
            modified: ts,
            omap_root: 0,
            next_oid: 0,
        encrypted: false,
        keybag_block: 0,
        encryption_mode: 0,
        volume_uuid: [0; 16],
        vkb_mirror: 0,
        };

        Ok(Volume { record, inode_tree, sampling_factor: 0, per_file_vek: None, key })
    }

    fn format_inner(
        dev: &BlockDevice,
        alloc: &mut Allocator,
        volume_id: u64,
        name: &str,
        quota_blocks: u64,
        reserve_blocks: u64,
        versioned: bool,
    ) -> Result<Self, VolumeError> {
        // Validate name.
        if name.is_empty() || name.len() > MAX_VOLUME_NAME {
            return Err(VolumeError::InvalidName(
                format!("name must be 1-{} bytes", MAX_VOLUME_NAME),
            ));
        }

        let ts = now_ns();
        let mut inode_tree = if versioned {
            BTree::new_versioned().typed(crate::btree::NodeType::InodeTree)
        } else {
            BTree::new()
        };

        // Create root directory inode (id = ROOT_INODE).
        let root_inode = Inode::new_directory(ROOT_INODE);
        let key = ROOT_INODE.to_le_bytes().to_vec();
        let value = root_inode.to_bytes();
        inode_tree.insert(dev, alloc, key, value)?;

        let record = VolumeRecord {
            volume_id,
            name: name.to_string(),
            inode_tree_root: inode_tree.root(),
            next_inode_id: FIRST_USER_INODE,
            quota_blocks,
            reserve_blocks,
            used_blocks: 0,
            created: ts,
            modified: ts,
            omap_root: 0,
            next_oid: 0,
        encrypted: false,
        keybag_block: 0,
        encryption_mode: 0,
        volume_uuid: [0; 16],
        vkb_mirror: 0,
        };

        Ok(Volume { record, inode_tree, sampling_factor: 0, per_file_vek: None, key: crate::block::KEY_VOLUME_DEFAULT })
    }

    /// Open an existing volume from its persisted record.
    ///
    /// `sampling_factor` comes from the superblock and decides which data
    /// blocks get a recorded checksum on write and get it verified on read.
    /// It is a required argument because it used to default to 0 — meaning
    /// "checksum nothing" — and only the FUSE mount path ever overrode it.
    /// Every offline command therefore wrote data with no integrity record at
    /// all, including images formatted with `mkfs --checksum-all`, and scrub
    /// then had nothing to compare. Passing it here makes forgetting a compile
    /// error. Use 0 only where there is genuinely no superblock in reach.
    pub fn open(record: VolumeRecord, sampling_factor: u64) -> Self {
        let key = record.key_slot();
        let inode_tree = BTree::with_root(record.inode_tree_root).keyed(key);
        Volume { record, inode_tree, sampling_factor, per_file_vek: None, key }
    }

    /// Open an existing volume with always-CoW B-tree (for omap-backed
    /// rollback). See `open` for `sampling_factor`.
    pub fn open_versioned(record: VolumeRecord, sampling_factor: u64) -> Self {
        let key = record.key_slot();
        let inode_tree = BTree::with_root_versioned(record.inode_tree_root)
            .typed(crate::btree::NodeType::InodeTree)
            .keyed(key);
        Volume { record, inode_tree, sampling_factor, per_file_vek: None, key }
    }

    /// Sync the in-memory state back to the record (for persistence).
    pub fn sync_record(&mut self) {
        self.record.inode_tree_root = self.inode_tree.root();
        self.record.modified = now_ns();
    }

    // ── Inode operations ────────────────────────────────────────────

    /// Allocate a new inode ID and create the inode in the tree.
    ///
    /// Pre-checks space for inode B-tree insert (may require CoW + split).
    pub fn create_inode(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode_type: InodeType,
    ) -> Result<Inode, VolumeError> {
        // Pre-check: inode B-tree insert may CoW path + split.
        alloc.ensure_available(BTREE_WRITE_OVERHEAD)?;

        let id = self.record.next_inode_id;
        self.record.next_inode_id += 1;

        let inode = match inode_type {
            InodeType::File => Inode::new_file(id),
            InodeType::Directory => Inode::new_directory(id),
            InodeType::Symlink => Inode::new_symlink(id, crate::inode::default_uid(), crate::inode::default_gid()),
        };

        let key = id.to_le_bytes().to_vec();
        self.inode_tree.insert(dev, alloc, key, inode.to_bytes())?;
        Ok(inode)
    }

    /// Read an inode from the tree.
    pub fn get_inode(
        &self,
        dev: &BlockDevice,
        id: InodeId,
    ) -> Result<Inode, VolumeError> {
        let key = id.to_le_bytes().to_vec();
        let data = self.inode_tree.search(dev, &key)?
            .ok_or(VolumeError::InodeNotFound { id })?;
        // _checked, not _ext: this is the read that feeds `truncate_tail`,
        // whose returned vector holds one entry per physical block removed.
        // A corrupt extent count reaching it is an unsurvivable allocation,
        // not a wrong answer.
        let (mut inode, overflow_addr) = Inode::from_bytes_checked(&data, dev.block_count())
            .map_err(|e| VolumeError::Format(e))?;
        if let Some(addr) = overflow_addr {
            inode.extents = read_extent_overflow(dev, addr, self.key)
                .map_err(|e| VolumeError::Format(e))?;
        }
        Ok(inode)
    }

    /// Update an existing inode in the tree.
    /// Handles extent overflow transparently: if the inode has too many
    /// extents for inline storage, they are written to overflow blocks.
    pub fn update_inode(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode: &Inode,
    ) -> Result<(), VolumeError> {
        let key = inode.id.to_le_bytes().to_vec();
        // Check if old version used overflow — need to free those blocks.
        let old_data = self.inode_tree.search(dev, &key)?;
        if let Some(ref raw) = old_data {
            let (_, old_overflow) = Inode::from_bytes_ext(raw)
                .map_err(|e| VolumeError::Format(e))?;
            if let Some(addr) = old_overflow {
                free_extent_overflow(dev, alloc, addr, self.key)
                    .map_err(|e| VolumeError::Format(e))?;
            }
        } else {
            return Err(VolumeError::InodeNotFound { id: inode.id });
        }

        let value = if inode.needs_overflow() {
            let (first, _addrs) = write_extent_overflow(dev, alloc, &inode.extents, self.key)
                .map_err(|e| VolumeError::Format(e))?;
            inode.to_bytes_for_storage(Some(first))
        } else {
            inode.to_bytes_for_storage(None)
        };
        self.inode_tree.insert(dev, alloc, key, value)?;
        Ok(())
    }

    /// Delete an inode from the tree. Returns the removed inode.
    /// Frees overflow blocks if present.
    /// Does NOT free data blocks — the caller must handle that.
    ///
    /// Pre-checks space for B-tree CoW path before mutation.
    pub fn delete_inode(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        id: InodeId,
    ) -> Result<Inode, VolumeError> {
        // Pre-check: inode B-tree delete needs CoW on path to leaf.
        alloc.ensure_available_for_free(BTREE_DELETE_OVERHEAD)?;

        let key = id.to_le_bytes().to_vec();
        let data = self.inode_tree.delete(dev, alloc, &key)?
            .ok_or(VolumeError::InodeNotFound { id })?;
        // Deletion frees every block these extents name, one per iteration.
        let (mut inode, overflow_addr) = Inode::from_bytes_checked(&data, dev.block_count())
            .map_err(|e| VolumeError::Format(e))?;
        if let Some(addr) = overflow_addr {
            inode.extents = read_extent_overflow(dev, addr, self.key)
                .map_err(|e| VolumeError::Format(e))?;
            free_extent_overflow(dev, alloc, addr, self.key)
                .map_err(|e| VolumeError::Format(e))?;
        }
        Ok(inode)
    }

    // ── Directory entry operations ──────────────────────────────────

    /// Load a Directory handle from a directory inode.
    ///
    /// Convention: directory B-tree root is stored in extents[0].start.
    /// Empty directory (no entries yet) has empty extents → new BTree.
    fn load_dir(&self, inode: &Inode) -> Directory {
        if inode.extents.is_empty() {
            Directory::new().keyed(self.key)
        } else {
            Directory::with_root(inode.extents[0].start).keyed(self.key)
        }
    }

    /// Save directory B-tree root back into the inode and persist it.
    fn save_dir(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode: &mut Inode,
        dir: &Directory,
    ) -> Result<(), VolumeError> {
        if dir.tree.is_empty() {
            inode.extents.clear();
        } else {
            if inode.extents.is_empty() {
                inode.extents.push(Extent { start: dir.root(), count: 1 });
            } else {
                inode.extents[0].start = dir.root();
            }
        }
        let ts = now_ns();
        inode.modified = ts;
        inode.changed = ts;
        self.update_inode(dev, alloc, inode)
    }

    /// Add an entry to a directory.
    ///
    /// Pre-checks space for directory B-tree insert + inode update.
    pub fn add_dir_entry(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        parent_id: InodeId,
        name: &str,
        child_id: InodeId,
        entry_type: InodeType,
    ) -> Result<(), VolumeError> {
        // Pre-check: dir B-tree insert (may split) + parent inode update.
        alloc.ensure_available(BTREE_WRITE_OVERHEAD)?;

        let mut parent = self.get_inode(dev, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let mut dir = self.load_dir(&parent);
        dir.add_entry(dev, alloc, name, child_id, entry_type)?;
        self.save_dir(dev, alloc, &mut parent, &dir)
    }

    /// Look up an entry by name in a directory.
    pub fn lookup_dir_entry(
        &self,
        dev: &BlockDevice,
        parent_id: InodeId,
        name: &str,
    ) -> Result<Option<DirEntry>, VolumeError> {
        let parent = self.get_inode(dev, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let dir = self.load_dir(&parent);
        Ok(dir.lookup(dev, name)?)
    }

    /// List all entries in a directory (sorted by name).
    pub fn list_dir_entries(
        &self,
        dev: &BlockDevice,
        parent_id: InodeId,
    ) -> Result<Vec<DirEntry>, VolumeError> {
        let parent = self.get_inode(dev, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let dir = self.load_dir(&parent);
        Ok(dir.list_entries(dev)?)
    }

    /// Remove an entry from a directory. Returns the removed DirEntry.
    ///
    /// Pre-checks space for B-tree CoW before any mutation.
    /// Delete-type operations need temporary blocks before freeing space.
    pub fn remove_dir_entry(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        parent_id: InodeId,
        name: &str,
    ) -> Result<DirEntry, VolumeError> {
        // Pre-check: dir B-tree delete CoW + inode update CoW
        alloc.ensure_available_for_free(2 * BTREE_DELETE_OVERHEAD)?;

        let mut parent = self.get_inode(dev, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let mut dir = self.load_dir(&parent);
        let entry = dir.remove_entry(dev, alloc, name)?;
        self.save_dir(dev, alloc, &mut parent, &dir)?;
        Ok(entry)
    }

    /// Rename an entry within a directory.
    ///
    /// Rename = delete old key + insert new key in the dir B-tree.
    /// Pre-checks space for both operations before any mutation.
    pub fn rename_dir_entry(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        parent_id: InodeId,
        old_name: &str,
        new_name: &str,
    ) -> Result<DirEntry, VolumeError> {
        // Pre-check: dir B-tree delete + insert + inode update.
        // Rename may trigger split on insert even if delete freed a slot.
        alloc.ensure_available(2 * BTREE_WRITE_OVERHEAD)?;

        let mut parent = self.get_inode(dev, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let mut dir = self.load_dir(&parent);
        let entry = dir.rename_entry(dev, alloc, old_name, new_name)?;
        self.save_dir(dev, alloc, &mut parent, &dir)?;
        Ok(entry)
    }

    /// Create an inode and add it to a parent directory in one operation.
    ///
    /// Returns the new inode. This is the primary way to create files/dirs
    /// within the directory hierarchy.
    pub fn create_entry(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        parent_id: InodeId,
        name: &str,
        inode_type: InodeType,
    ) -> Result<Inode, VolumeError> {
        // Pre-check: inode creation + directory insert, each may split the B-tree.
        alloc.ensure_available(2 * BTREE_WRITE_OVERHEAD)?;

        let inode = self.create_inode(dev, alloc, inode_type)?;
        if let Err(e) = self.add_dir_entry(dev, alloc, parent_id, name, inode.id, inode_type) {
            // Rollback: remove the inode we just created.
            let _ = self.delete_inode(dev, alloc, inode.id);
            return Err(e);
        }
        Ok(inode)
    }

    // ── Block allocation with quota enforcement ─────────────────────

    /// Allocate a block for this volume, enforcing quota.
    ///
    /// CONTRACT §10: no operation may exceed the volume's quota,
    /// including CoW-induced allocations.
    pub fn alloc_block(
        &mut self,
        alloc: &mut Allocator,
    ) -> Result<BlockAddress, VolumeError> {
        self.check_quota(1)?;
        let addr = alloc.alloc().map_err(|e| match e {
            AllocatorError::Bitmap(crate::bitmap::BitmapError::NoFreeBlocks) => {
                VolumeError::OutOfSpace
            }
            other => VolumeError::Allocator(other),
        })?;
        self.record.used_blocks += 1;
        Ok(addr)
    }

    /// Release a block from this volume (unref). Updates used count if freed.
    pub fn release_block(
        &mut self,
        alloc: &mut Allocator,
        addr: BlockAddress,
    ) -> Result<u32, VolumeError> {
        let new_rc = cow::release_block(alloc, addr)?;
        if new_rc == 0 {
            self.record.used_blocks = self.record.used_blocks.saturating_sub(1);
        }
        Ok(new_rc)
    }

    /// Before a deferred-release CoW of `addr` (the truncate tail): whether
    /// it will relocate, with the quota checked for the new block if so.
    ///
    /// The rule is `cow_write_deferred`'s: only a sole owner's block allocated
    /// in this transaction is rewritten in place. On relocation the new block
    /// is this volume's (+1, charged by the caller once the CoW succeeded) and
    /// the old one goes back through `release_block` (-1 only if it reaches
    /// rc 0). So a shared tail nets +1 and a committed sole-owner tail nets 0
    /// (t-2148 #7; before, the first was 0 and the second -1).
    fn charge_deferred_cow(&self, alloc: &Allocator, addr: BlockAddress) -> Result<bool, VolumeError> {
        let rc = alloc.refcount(addr).map_err(|e| VolumeError::Cow(CowError::from(e)))?;
        let relocates = !(rc == 1 && alloc.is_txn_block(addr));
        if relocates {
            self.check_quota(1)?;
        }
        Ok(relocates)
    }

    /// Check if allocating `count` blocks would exceed the quota.
    fn check_quota(&self, count: u64) -> Result<(), VolumeError> {
        if self.record.quota_blocks == 0 {
            return Ok(()); // No quota set — unlimited.
        }
        if self.record.used_blocks + count > self.record.quota_blocks {
            return Err(VolumeError::QuotaExceeded {
                quota: self.record.quota_blocks,
                used: self.record.used_blocks,
                requested: count,
            });
        }
        Ok(())
    }

    // ── File data operations (CoW-aware) ────────────────────────────

    /// Write data to a file inode, replacing all content.
    ///
    /// Convenience wrapper: truncates to 0, then writes data at offset 0.
    /// Returns the updated inode.
    pub fn write_file(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode_id: InodeId,
        data: &[u8],
    ) -> Result<Inode, VolumeError> {
        self.truncate(dev, alloc, inode_id, 0)?;
        if !data.is_empty() {
            self.write_at(dev, alloc, inode_id, 0, data)?;
        }
        self.get_inode(dev, inode_id)
    }

    /// Read all data from a file inode.
    pub fn read_file(
        &self,
        dev: &BlockDevice,
        inode_id: InodeId,
    ) -> Result<Vec<u8>, VolumeError> {
        let inode = self.get_inode(dev, inode_id)?;
        if inode.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: inode_id, expected: "file or symlink",
            });
        }

        let mut result = Vec::with_capacity(inode.size as usize);
        let mut remaining = inode.size as usize;

        for ext in &inode.extents {
            if ext.is_hole() {
                // Sparse gap: emit zeros.
                let hole_bytes = (ext.count as usize) * BLOCK_SIZE;
                let to_fill = remaining.min(hole_bytes);
                result.resize(result.len() + to_fill, 0);
                remaining = remaining.saturating_sub(hole_bytes);
                continue;
            }
            for i in 0..ext.count {
                let mut block = crate::block::zero_block();
                dev.read_block_keyed(ext.start + i, &mut block, self.key)
                    .map_err(|e| VolumeError::Cow(CowError::BlockIo(e)))?;
                let to_read = remaining.min(BLOCK_SIZE);
                result.extend_from_slice(&block[..to_read]);
                remaining = remaining.saturating_sub(BLOCK_SIZE);
            }
        }

        result.truncate(inode.size as usize);
        Ok(result)
    }

    // ── Byte-level file operations (FUSE-ready) ───────────────────

    /// Bulk-read file data using batch-resolved physical block addresses.
    ///
    /// Resolves the entire logical block range in a single O(extents) pass via
    /// `resolve_block_range()`, then reads each block through the existing
    /// `dev.read_block()` cache/encryption layer.
    ///
    /// Blocks with a recorded checksum (sampling: most have none) are verified
    /// against their STORED form — the platter bytes, or for a dirty cache
    /// entry the bytes its flush will produce — because that is what the
    /// recorded CRC covers: ciphertext on an encrypted volume, deliberately,
    /// so keyless scrub can check the same bytes. Verifying the decrypted
    /// buffer instead would report every intact block of an encrypted volume
    /// as rot, and would certify ciphertext the disk never checksummed.
    ///
    /// This replaces the per-block `resolve_block()` loop — the main win is
    /// eliminating O(extents) extent walks per block for large sequential reads.
    fn read_data_bulk(
        dev: &BlockDevice,
        alloc: &Allocator,
        inode: &Inode,
        offset: u64,
        len: u64,
        file_fek: Option<&crate::crypto::Vek>,
        key: crate::block::KeyId,
    ) -> Result<Vec<u8>, VolumeError> {
        let bs = BLOCK_SIZE as u64;
        let effective_len = len.min(inode.size.saturating_sub(offset)) as usize;
        if effective_len == 0 {
            return Ok(Vec::new());
        }

        let first_block = offset / bs;
        let end_byte = offset + effective_len as u64;
        let last_block = (end_byte - 1) / bs;
        let block_count = last_block - first_block + 1;

        // Single O(extents) pass to resolve all physical addresses.
        let runs = inode.resolve_block_range(first_block, block_count);

        // effective_len derives from inode.size, which comes off disk. Reserve
        // only what the file's actual extents can produce, so a crafted size of
        // 2^63 cannot ask the allocator for exabytes before the first read.
        let capacity_bound = (inode.logical_blocks().saturating_mul(bs)) as usize;
        let mut result = Vec::with_capacity(effective_len.min(capacity_bound));
        let mut byte_pos = offset;
        let mut remaining = effective_len;

        for run in &runs {
            let (run_start, run_len) = *run;
            for i in 0..run_len {
                if remaining == 0 {
                    break;
                }
                let off_in_block = (byte_pos % bs) as usize;
                let to_read = (BLOCK_SIZE - off_in_block).min(remaining);

                if run_start == 0 {
                    // Hole (sparse gap): emit zeros without reading disk.
                    result.resize(result.len() + to_read, 0);
                } else {
                    let phys_addr = run_start + i;

                    // Under the volume's OWN slot. The write side has taken
                    // it since the slot was threaded; a read left on the
                    // device default decrypts another volume's key over this
                    // volume's ciphertext, which AES-XTS reports as nothing at
                    // all — whole-file garbage, and the recorded checksum
                    // covers the stored bytes so scrub still calls it clean.
                    let mut block = crate::block::zero_block();
                    dev.read_block_keyed(phys_addr, &mut block, key)
                        .map_err(|e| VolumeError::Cow(CowError::BlockIo(e)))?;
                    // Verify BEFORE the bytes are decrypted or handed to a
                    // caller: a rotted block must surface as EIO, not as
                    // silent garbage. No recorded entry (the common case
                    // under sampling) skips this entirely.
                    // Verify BEFORE the bytes are handed to a caller.
                    verify_data_block(dev, alloc, phys_addr, file_fek, key)?;
                    // Per-file decryption: decrypt after reading from disk.
                    if let Some(fek) = file_fek {
                        crate::crypto::aes_xts_decrypt_block(fek, phys_addr, &mut block);
                    }
                    result.extend_from_slice(&block[off_in_block..off_in_block + to_read]);
                }

                byte_pos += to_read as u64;
                remaining -= to_read;
            }
        }

        // If runs didn't cover all requested blocks (sparse tail), zero-fill.
        if remaining > 0 {
            result.resize(result.len() + remaining, 0);
        }

        Ok(result)
    }

    /// Read `len` bytes from a file starting at `offset`.
    ///
    /// POSIX semantics: if offset >= file size, returns empty Vec.
    /// If offset + len > size, returns only up to EOF.
    ///
    /// ATIME POLICY: `accessed` timestamp is NOT updated on read.
    /// This matches Linux `noatime` behavior and avoids write amplification
    /// (each read would require CoW on the inode block). FUSE mount can
    /// override this with `relatime` semantics if needed.
    pub fn read_at(
        &self,
        dev: &BlockDevice,
        alloc: &Allocator,
        inode_id: InodeId,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, VolumeError> {
        let inode = self.get_inode(dev, inode_id)?;
        if inode.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: inode_id, expected: "file or symlink",
            });
        }

        // Compressed file: transparent decompression via block table.
        if inode.is_compressed() {
            return self.read_at_compressed(dev, &inode, offset, len);
        }

        if offset >= inode.size {
            return Ok(Vec::new());
        }

        let fek = self.resolve_fek(dev, &inode);
        Self::read_data_bulk(dev, alloc, &inode, offset, len, fek.as_ref(), self.key)
    }

    // ── Compressed read helpers ────────────────────────────────────

    /// Read from a compressed file (non-omap path).
    fn read_at_compressed(
        &self,
        dev: &BlockDevice,
        inode: &Inode,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, VolumeError> {
        // Load the compression block table from the inode's xattr tree.
        let xattr_data = if inode.xattr_tree_root != 0 {
            let store = XattrStore::with_root(inode.xattr_tree_root).keyed(self.key);
            store.get(dev, COMPRESSION_XATTR_NAME)?
        } else {
            None
        };
        let xattr_data = xattr_data.ok_or(CompressError::MissingXattr)?;
        let table = block_table_from_bytes(&xattr_data)?;
        let data = read_compressed_range(dev, &table, offset, len)?;
        Ok(data)
    }

    /// Read from a compressed file (omap path).
    fn read_at_compressed_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        inode: &Inode,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, VolumeError> {
        // Load the compression block table from the inode's xattr tree.
        let xattr_data = if inode.xattr_tree_root != 0 {
            let store = XattrStore::with_root(inode.xattr_tree_root).keyed(self.key);
            store.get_with_omap(dev, omap, COMPRESSION_XATTR_NAME)?
        } else {
            None
        };
        let xattr_data = xattr_data.ok_or(CompressError::MissingXattr)?;
        let table = block_table_from_bytes(&xattr_data)?;
        let data = read_compressed_range(dev, &table, offset, len)?;
        Ok(data)
    }

    // ── Decompress-on-write helpers ───────────────────────────────

    /// Decompress a compressed file in place (non-omap path).
    ///
    /// Reads all compressed data, decompresses it (verifying per-chunk CRC32C),
    /// frees old compressed blocks, allocates new blocks, writes uncompressed
    /// data with CRC32C stamping, clears the COMPRESSED flag, and removes the
    /// compression xattr.
    fn decompress_inode(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode_id: InodeId,
    ) -> Result<(), VolumeError> {
        let inode = self.get_inode(dev, inode_id)?;

        // Load block table from xattr
        let xattr_data = if inode.xattr_tree_root != 0 {
            let store = XattrStore::with_root(inode.xattr_tree_root).keyed(self.key);
            store.get(dev, COMPRESSION_XATTR_NAME)?
        } else {
            None
        };
        let xattr_data = xattr_data.ok_or(CompressError::MissingXattr)?;
        let table = block_table_from_bytes(&xattr_data)?;

        // Decompress all data (verifies per-chunk CRC32C)
        let uncompressed = decompress_full(dev, &table)?;

        // Decompression GROWS the file — make sure the new blocks fit before
        // touching anything. Freeing the compressed blocks first (the old
        // order) meant an ENOSPC halfway left the inode pointing at freed
        // blocks: use-after-free once they were reallocated.
        let new_blocks_needed =
            (uncompressed.len() as u64 + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
        alloc.ensure_available(new_blocks_needed + BTREE_WRITE_OVERHEAD)?;

        // Write uncompressed data to new blocks
        let mut new_inode = inode.clone();
        new_inode.extents.clear();
        new_inode.set_compressed(false);
        new_inode.size = uncompressed.len() as u64;

        if !uncompressed.is_empty() {
            let bs = BLOCK_SIZE as u64;
            let total_blocks = (uncompressed.len() as u64 + bs - 1) / bs;

            // Write uncompressed data block by block using alloc_and_write
            // (stamps CRC32C on sampled blocks only — same as normal write path)
            let mut block_addrs = Vec::with_capacity(total_blocks as usize);
            for i in 0..total_blocks as usize {
                let start = i * BLOCK_SIZE;
                let end = std::cmp::min(start + BLOCK_SIZE, uncompressed.len());
                let mut block = crate::block::zero_block();
                block[..end - start].copy_from_slice(&uncompressed[start..end]);
                let addr = cow::alloc_and_write(dev, alloc, &block, self.sampling_factor, self.key)?;
                block_addrs.push(addr);
            }

            // Build extent list from allocated blocks
            let mut ext_start = block_addrs[0];
            let mut ext_count: u64 = 1;
            for i in 1..block_addrs.len() {
                if block_addrs[i] == ext_start + ext_count {
                    ext_count += 1;
                } else {
                    new_inode.extents.push(Extent { start: ext_start, count: ext_count });
                    ext_start = block_addrs[i];
                    ext_count = 1;
                }
            }
            new_inode.extents.push(Extent { start: ext_start, count: ext_count });
        }

        // Update inode first
        self.update_inode(dev, alloc, &new_inode)?;

        // Free old compressed blocks LAST — after the inode no longer
        // references them (crash-safe order; failures here only leak).
        for ext in &inode.extents {
            if ext.is_hole() { continue; }
            for b in 0..ext.count {
                let _ = alloc.unref_block(ext.start + b);
            }
        }

        // Remove compression xattr
        let mut xattrs = self.load_xattrs(&new_inode);
        let _ = xattrs.remove(dev, alloc, COMPRESSION_XATTR_NAME);
        self.save_xattrs(dev, alloc, &mut new_inode, &xattrs)?;

        Ok(())
    }

    /// Decompress a compressed file in place (omap path).
    fn decompress_inode_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode_id: InodeId,
    ) -> Result<(), VolumeError> {
        let inode = self.get_inode_with_omap(dev, omap, inode_id)?;

        // Load block table from xattr
        let xattr_data = if inode.xattr_tree_root != 0 {
            let store = XattrStore::with_root(inode.xattr_tree_root).keyed(self.key);
            store.get_with_omap(dev, omap, COMPRESSION_XATTR_NAME)?
        } else {
            None
        };
        let xattr_data = xattr_data.ok_or(CompressError::MissingXattr)?;
        let table = block_table_from_bytes(&xattr_data)?;

        // Decompress all data (verifies per-chunk CRC32C)
        let uncompressed = decompress_full(dev, &table)?;

        // Decompression GROWS the file — make sure the new blocks fit before
        // touching anything. Freeing the compressed blocks first (the old
        // order) meant an ENOSPC halfway left the inode pointing at freed
        // blocks: use-after-free once they were reallocated.
        let new_blocks_needed =
            (uncompressed.len() as u64 + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
        alloc.ensure_available(new_blocks_needed + BTREE_WRITE_OVERHEAD)?;

        // Write uncompressed data to new blocks
        let mut new_inode = inode.clone();
        new_inode.extents.clear();
        new_inode.set_compressed(false);
        new_inode.size = uncompressed.len() as u64;

        if !uncompressed.is_empty() {
            let bs = BLOCK_SIZE as u64;
            let total_blocks = (uncompressed.len() as u64 + bs - 1) / bs;

            let mut block_addrs = Vec::with_capacity(total_blocks as usize);
            for i in 0..total_blocks as usize {
                let start = i * BLOCK_SIZE;
                let end = std::cmp::min(start + BLOCK_SIZE, uncompressed.len());
                let mut block = crate::block::zero_block();
                block[..end - start].copy_from_slice(&uncompressed[start..end]);
                let addr = cow::alloc_and_write(dev, alloc, &block, self.sampling_factor, self.key)?;
                block_addrs.push(addr);
            }

            let mut ext_start = block_addrs[0];
            let mut ext_count: u64 = 1;
            for i in 1..block_addrs.len() {
                if block_addrs[i] == ext_start + ext_count {
                    ext_count += 1;
                } else {
                    new_inode.extents.push(Extent { start: ext_start, count: ext_count });
                    ext_start = block_addrs[i];
                    ext_count = 1;
                }
            }
            new_inode.extents.push(Extent { start: ext_start, count: ext_count });
        }

        // Update inode first
        self.update_inode_with_omap(dev, alloc, omap, &new_inode)?;

        // Free old compressed blocks LAST — after the inode no longer
        // references them (crash-safe order; failures here only leak).
        for ext in &inode.extents {
            if ext.is_hole() { continue; }
            for b in 0..ext.count {
                let _ = alloc.unref_block(ext.start + b);
            }
        }

        // Remove compression xattr
        let mut xattrs = self.load_xattrs(&new_inode);
        let _ = xattrs.remove_with_omap(dev, alloc, omap, COMPRESSION_XATTR_NAME);
        self.save_xattrs_with_omap(dev, alloc, omap, &mut new_inode, &xattrs)?;

        Ok(())
    }

    /// Fast path: truncate(0) on compressed file — skip decompression.
    /// Free all compressed blocks, clear flag, remove xattr, set size=0.
    fn truncate_compressed_to_zero(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode_id: InodeId,
    ) -> Result<(), VolumeError> {
        let mut inode = self.get_inode(dev, inode_id)?;

        // Free all compressed blocks (skip holes)
        for ext in &inode.extents {
            if ext.is_hole() { continue; }
            for b in 0..ext.count {
                alloc.unref_block(ext.start + b)?;
            }
        }

        inode.extents.clear();
        inode.size = 0;
        inode.set_compressed(false);
        inode.set_sparse(false);
        inode.modified = crate::inode::now_ns();
        inode.changed = inode.modified;
        self.update_inode(dev, alloc, &inode)?;

        // Remove compression xattr
        let mut xattrs = self.load_xattrs(&inode);
        let _ = xattrs.remove(dev, alloc, COMPRESSION_XATTR_NAME);
        self.save_xattrs(dev, alloc, &mut inode, &xattrs)?;

        Ok(())
    }

    /// Fast path: truncate(0) on compressed file (omap path).
    fn truncate_compressed_to_zero_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode_id: InodeId,
    ) -> Result<(), VolumeError> {
        let mut inode = self.get_inode_with_omap(dev, omap, inode_id)?;

        for ext in &inode.extents {
            if ext.is_hole() { continue; }
            for b in 0..ext.count {
                alloc.unref_block(ext.start + b)?;
            }
        }

        inode.extents.clear();
        inode.size = 0;
        inode.set_compressed(false);
        inode.modified = crate::inode::now_ns();
        inode.changed = inode.modified;
        self.update_inode_with_omap(dev, alloc, omap, &inode)?;

        let mut xattrs = self.load_xattrs(&inode);
        let _ = xattrs.remove_with_omap(dev, alloc, omap, COMPRESSION_XATTR_NAME);
        self.save_xattrs_with_omap(dev, alloc, omap, &mut inode, &xattrs)?;

        Ok(())
    }

    /// Bulk CoW write using batch-resolved physical block addresses.
    ///
    /// Resolves the entire logical block range in a single O(extents) pass,
    /// applies per-block CoW (fundamental to refcount semantics), then does
    /// a single batch extent replacement via `replace_blocks()` + `merge_all_extents()`.
    ///
    /// For hole extents: allocates fresh blocks (hole-fill). Returns the number
    /// of newly allocated blocks (holes filled) so the caller can update used_blocks.
    fn write_data_bulk(
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode: &mut Inode,
        offset: u64,
        data: &[u8],
        sampling_factor: u64,
        file_fek: Option<&crate::crypto::Vek>,
        key: crate::block::KeyId,
    ) -> Result<u64, VolumeError> {
        if data.is_empty() {
            return Ok(0);
        }

        let bs = BLOCK_SIZE as u64;
        let mut holes_filled: u64 = 0;
        let first_block = offset / bs;
        let end_byte = offset + data.len() as u64;
        let last_block = (end_byte - 1) / bs;
        let block_count = last_block - first_block + 1;

        // Single O(extents) pass to resolve all physical addresses.
        let runs = inode.resolve_block_range(first_block, block_count);

        let mut replacements: Vec<(u64, BlockAddress)> = Vec::new();
        let mut byte_pos = offset;
        let mut data_off: usize = 0;
        let mut logical = first_block;

        for &(run_start, run_len) in &runs {
            for i in 0..run_len {
                if data_off >= data.len() {
                    break;
                }
                let off_in_block = (byte_pos % bs) as usize;
                let to_write = (BLOCK_SIZE - off_in_block).min(data.len() - data_off);

                let src_start = data_off;
                let src_end = data_off + to_write;

                if run_start == 0 {
                    // Hole: allocate a fresh block and write data into it.
                    let mut block = crate::block::zero_block();
                    block[off_in_block..off_in_block + to_write]
                        .copy_from_slice(&data[src_start..src_end]);
                    // Encrypted files: the write-then-reencrypt dance used to
                    // put plaintext on disk transiently AND record a checksum
                    // of the plaintext — every sampled hole-filled block then
                    // scrubbed as corrupt. Encrypt with the final address
                    // before anything touches the device.
                    let new_addr = match file_fek {
                        Some(fek) => cow::alloc_and_write_encrypted(
                            dev, alloc, &block, sampling_factor, fek, key)?,
                        None => cow::alloc_and_write(dev, alloc, &block, sampling_factor, key)?,
                    };
                    replacements.push((logical, new_addr));
                    holes_filled += 1;
                } else {
                    let old_addr = run_start + i;
                    // A block someone else still holds (a clone, a snapshot)
                    // stays allocated after this CoW, so the relocation is a
                    // new block for this volume and counts against its quota
                    // like a filled hole (t-2148 #7). A sole owner's block is
                    // released by the CoW: no net change.
                    let shared = alloc.refcount(old_addr)
                        .map_err(|e| VolumeError::Cow(CowError::from(e)))? > 1;
                    // Encrypted files need the encryption-aware CoW: the tweak
                    // is the block address, and re-encrypting with old_addr
                    // before a CoW relocation stored ciphertext that decrypts
                    // to garbage at its new home.
                    let splice = |block: &mut crate::block::Block| {
                        block[off_in_block..off_in_block + to_write]
                            .copy_from_slice(&data[src_start..src_end]);
                    };
                    let new_addr = match file_fek {
                        Some(fek) => cow::cow_modify_encrypted(
                            dev, alloc, old_addr, fek, splice, sampling_factor, key)?,
                        None => cow::cow_modify(
                            dev, alloc, old_addr, splice, sampling_factor, key)?,
                    };

                    // Only record if address actually changed (rc>1 CoW).
                    if new_addr != old_addr {
                        replacements.push((logical, new_addr));
                        if shared {
                            holes_filled += 1;
                        }
                    }
                }

                byte_pos += to_write as u64;
                data_off += to_write;
                logical += 1;
            }
        }

        // Single batch extent update + merge pass.
        if !replacements.is_empty() {
            inode.replace_blocks(&replacements)
                .map_err(VolumeError::Format)?;
        }

        Ok(holes_filled)
    }

    /// Write `data` to a file at byte `offset`. Extends file if needed.
    ///
    /// Sparse-aware: gaps between EOF and the write offset are filled with
    /// hole extents (no physical allocation). The write itself allocates blocks
    /// only for the bytes actually written. `write_data_bulk()` handles
    /// hole-fill for blocks that overlap the write range.
    /// CoW is applied per block — shared blocks are never modified in place.
    /// Returns the number of bytes written (always == data.len() on success).
    pub fn write_at(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode_id: InodeId,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VolumeError> {
        if data.is_empty() {
            return Ok(0);
        }

        // Decompress-on-write: transparently decompress before writing.
        {
            let inode = self.get_inode(dev, inode_id)?;
            if inode.is_compressed() {
                self.decompress_inode(dev, alloc, inode_id)?;
            }
        }

        let mut inode = self.get_inode(dev, inode_id)?;
        if inode.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: inode_id, expected: "file or symlink",
            });
        }

        let end = offset + data.len() as u64;
        let bs = BLOCK_SIZE as u64;
        let current_logical = inode.logical_blocks();
        let needed_logical = (end + bs - 1) / bs;

        // ── Pre-check: ensure enough space for blocks we'll actually write ──
        // Holes don't need allocation. We need space for:
        // 1. Blocks in the write range that are currently holes (hole-fill)
        // 2. Blocks in the write range that are physical and might need CoW
        // 3. B-tree overhead
        let first_write_block = offset / bs;
        let last_write_block = (end - 1) / bs;
        let write_block_count = last_write_block - first_write_block + 1;
        // Worst case: every write block needs a fresh allocation (hole-fill or CoW).
        let total_demand = write_block_count + BTREE_WRITE_OVERHEAD;
        self.check_quota(write_block_count)?;
        alloc.ensure_available(total_demand)?;

        // Extend with hole extents if needed (sparse — no block allocation).
        if needed_logical > current_logical {
            let gap = needed_logical - current_logical;
            inode.insert_hole(gap);
            inode.set_sparse(true);
        }

        // Resolve per-file encryption key for the write path.
        let fek = self.resolve_fek(dev, &inode);

        // Bulk CoW write: single extent resolution + batch replacement.
        // Holes within the write range are filled with freshly allocated blocks.
        let holes_filled = Self::write_data_bulk(dev, alloc, &mut inode, offset, data,
            self.sampling_factor, fek.as_ref(), self.key)?;
        self.record.used_blocks += holes_filled;

        if end > inode.size {
            inode.size = end;
        }

        inode.modified = now_ns();
        inode.changed = inode.modified;
        inode.sync_sparse_flag();
        self.update_inode(dev, alloc, &inode)?;

        Ok(data.len())
    }

    /// Resize a file to `new_size` bytes.
    ///
    /// Shrink: releases blocks beyond new_size, zeroes tail of last block.
    /// Extend: inserts hole extents (sparse — no block allocation).
    pub fn truncate(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode_id: InodeId,
        new_size: u64,
    ) -> Result<(), VolumeError> {
        // Decompress-on-truncate: transparently decompress first.
        // Optimization: truncate(0) on compressed file skips decompression —
        // just free all compressed blocks, clear flag, remove xattr.
        {
            let inode = self.get_inode(dev, inode_id)?;
            if inode.is_compressed() {
                if new_size == 0 {
                    return self.truncate_compressed_to_zero(dev, alloc, inode_id);
                }
                self.decompress_inode(dev, alloc, inode_id)?;
            }
        }

        let mut inode = self.get_inode(dev, inode_id)?;
        if inode.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: inode_id, expected: "file or symlink",
            });
        }

        let old_size = inode.size;
        let mut to_release: Vec<BlockAddress> = Vec::new();

        if new_size < old_size {
            // ── Shrink ──────────────────────────────────────────────
            let needed_logical = if new_size == 0 {
                0
            } else {
                (new_size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64
            };

            // No credit for the blocks this frees: releases are deferred to
            // the commit, so none of them can serve the tail CoW or the
            // B-tree update below (t-2148 #6).
            let removed = inode.truncate_tail(needed_logical);
            let alloc_needed = 1 + BTREE_WRITE_OVERHEAD; // tail CoW + B-tree
            alloc.ensure_available_for_free(alloc_needed)?;
            // Released only once the inode that no longer points at them is
            // stored: a failure on the way would otherwise leave the file
            // pointing at blocks with no refcount, reused two commits later.
            to_release = removed;

            // Zero tail of last block to avoid leaking old data past EOF.
            if needed_logical > 0 {
                let tail_off = (new_size % BLOCK_SIZE as u64) as usize;
                if tail_off > 0 {
                    let last_logical = needed_logical - 1;
                    // If the last block is a hole, no zeroing needed.
                    if let Some(old_addr) = inode.resolve_block(last_logical) {
                        self.charge_deferred_cow(alloc, old_addr)?;
                        let (new_addr, old) = cow::cow_modify_deferred(dev, alloc, old_addr, |block| {
                            block[tail_off..].fill(0);
                        }, self.sampling_factor, self.key)?;
                        if old.is_some() {
                            self.record.used_blocks += 1;
                        }
                        to_release.extend(old);
                        inode.replace_block(last_logical, new_addr)
                            .map_err(VolumeError::Format)?;
                    }
                }
            }
            inode.sync_sparse_flag();
        } else if new_size > old_size {
            // ── Extend (sparse — insert hole extents) ───────────────
            let current_logical = inode.logical_blocks();
            let needed_logical = (new_size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;

            if needed_logical > current_logical {
                let gap = needed_logical - current_logical;
                inode.insert_hole(gap);
                inode.set_sparse(true);
                // No allocation, no quota charge, no used_blocks increment.
            }
            // B-tree overhead for update_inode still needed.
            alloc.ensure_available(BTREE_WRITE_OVERHEAD)?;
        }

        inode.size = new_size;
        inode.modified = now_ns();
        inode.changed = inode.modified;
        self.update_inode(dev, alloc, &inode)?;
        for addr in to_release {
            self.release_block(alloc, addr)?;
        }

        Ok(())
    }

    // ── Space reporting ─────────────────────────────────────────────

    /// Blocks used by this volume.
    pub fn used_blocks(&self) -> u64 {
        self.record.used_blocks
    }

    /// Quota in blocks (0 = unlimited).
    pub fn quota_blocks(&self) -> u64 {
        self.record.quota_blocks
    }

    /// Reserve in blocks.
    pub fn reserve_blocks(&self) -> u64 {
        self.record.reserve_blocks
    }

    /// Free blocks available within this volume's quota.
    /// If no quota, returns the container's total free blocks.
    pub fn free_in_quota(&self, alloc: &Allocator) -> u64 {
        if self.record.quota_blocks == 0 {
            alloc.free_count()
        } else {
            self.record.quota_blocks.saturating_sub(self.record.used_blocks)
        }
    }

    /// Volume ID.
    pub fn volume_id(&self) -> u64 {
        self.record.volume_id
    }

    /// Volume name.
    pub fn name(&self) -> &str {
        &self.record.name
    }

    /// Current inode tree root (for snapshot capture).
    pub fn inode_tree_root(&self) -> BlockAddress {
        self.inode_tree.root()
    }

    // ── Per-file encryption ─────────────────────────────────────────

    /// Install the volume VEK for per-file encryption (mode=2).
    /// The device key slot this volume's blocks belong to.
    pub fn key_id(&self) -> crate::block::KeyId {
        self.key
    }

    /// Bind this volume to a key slot.
    ///
    /// The inode tree is rebound here because the Volume owns it. Its other
    /// tree families — directories, xattr stores, the per-volume omap — are
    /// constructed on demand and pick the slot up from `self.key` at that
    /// moment (`Directory::keyed`, `XattrStore::keyed`, `ObjectMap::keyed`),
    /// which is why this is safe to call after those have been used: the next
    /// construction gets the new slot. Callers holding a LONG-LIVED omap must
    /// rebind it themselves; `set_key_id` cannot reach it.
    pub fn set_key_id(&mut self, key: crate::block::KeyId) {
        self.key = key;
        self.inode_tree.set_key_id(key);
    }

    pub fn set_per_file_vek(&mut self, vek: crate::crypto::Vek) {
        self.per_file_vek = Some(vek);
    }

    /// Derive the per-file encryption key (FEK) for an inode.
    ///
    /// Returns `None` if the inode is not encrypted, or if the volume VEK is
    /// not available (volume not unlocked). Reads the `"engram.fek_id"` xattr
    /// to obtain the file's encryption_id, then derives the FEK via SHA-512.
    pub fn resolve_fek(
        &self,
        dev: &BlockDevice,
        inode: &Inode,
    ) -> Option<crate::crypto::Vek> {
        if !inode.is_encrypted() { return None; }
        let vek = self.per_file_vek.as_ref()?;

        // Read the encryption_id xattr.
        if inode.xattr_tree_root == 0 { return None; }
        let store = XattrStore::with_root(inode.xattr_tree_root).keyed(self.key);
        let id_bytes = match store.get(dev, crate::crypto::FEK_XATTR_NAME) {
            Ok(Some(v)) if v.len() == crate::crypto::FEK_ID_SIZE => v,
            _ => return None,
        };
        let mut id = [0u8; crate::crypto::FEK_ID_SIZE];
        id.copy_from_slice(&id_bytes);
        Some(crate::crypto::derive_fek(vek, &id))
    }

    /// Resolve FEK using the omap for xattr tree resolution.
    pub fn resolve_fek_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        inode: &Inode,
    ) -> Option<crate::crypto::Vek> {
        if !inode.is_encrypted() { return None; }
        let vek = self.per_file_vek.as_ref()?;

        let store = self.load_xattrs(inode);
        let id_bytes = match store.get_with_omap(dev, omap, crate::crypto::FEK_XATTR_NAME) {
            Ok(Some(v)) if v.len() == crate::crypto::FEK_ID_SIZE => v,
            _ => return None,
        };
        let mut id = [0u8; crate::crypto::FEK_ID_SIZE];
        id.copy_from_slice(&id_bytes);
        Some(crate::crypto::derive_fek(vek, &id))
    }

    /// Mark an existing inode as per-file encrypted: set the flag, generate
    /// an encryption_id, and store it in the inode's xattr tree.
    pub fn encrypt_inode_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode_id: InodeId,
    ) -> Result<(), VolumeError> {
        let mut inode = self.get_inode_with_omap(dev, omap, inode_id)?;
        inode.set_encrypted(true);

        let id = crate::crypto::generate_encryption_id();
        self.set_xattr_with_omap(dev, alloc, omap, inode_id,
            crate::crypto::FEK_XATTR_NAME, &id, 0)?;

        // Re-read inode to pick up xattr_tree_root change.
        let mut updated = self.get_inode_with_omap(dev, omap, inode_id)?;
        updated.set_encrypted(true);
        self.update_inode_with_omap(dev, alloc, omap, &updated)?;
        Ok(())
    }
}

// ── Omap-aware Volume methods ───────────────────────────────────────
//
// These mirror the regular methods but route all B-tree I/O through the
// Object Map. Every node mutation allocates a new physical block so that
// old blocks survive for checkpoint rollback and future snapshots.
//
// Read-only methods take `&ObjectMap`; mutating methods take `&mut ObjectMap`.

impl Volume {
    // ── Inode operations (omap) ─────────────────────────────────────

    /// Read an inode from the inode tree, resolving nodes through the omap.
    pub fn get_inode_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        id: InodeId,
    ) -> Result<Inode, VolumeError> {
        let key = id.to_le_bytes().to_vec();
        let data = self.inode_tree.search_with_omap(dev, omap, &key)?
            .ok_or(VolumeError::InodeNotFound { id })?;
        // See `get_inode`: the container bound is what makes `truncate_tail`
        // safe to call on whatever this returns.
        let (mut inode, overflow_addr) = Inode::from_bytes_checked(&data, dev.block_count())
            .map_err(|e| VolumeError::Format(e))?;
        if let Some(addr) = overflow_addr {
            inode.extents = read_extent_overflow(dev, addr, self.key)
                .map_err(|e| VolumeError::Format(e))?;
        }
        Ok(inode)
    }

    /// Create a new inode, inserting into inode tree via omap.
    pub fn create_inode_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode_type: InodeType,
    ) -> Result<Inode, VolumeError> {
        alloc.ensure_available(BTREE_WRITE_OVERHEAD)?;

        let id = self.record.next_inode_id;
        self.record.next_inode_id += 1;

        let inode = match inode_type {
            InodeType::File => Inode::new_file(id),
            InodeType::Directory => Inode::new_directory(id),
            InodeType::Symlink => Inode::new_symlink(id, crate::inode::default_uid(), crate::inode::default_gid()),
        };

        let key = id.to_le_bytes().to_vec();
        self.inode_tree.insert_with_omap(dev, alloc, omap, key, inode.to_bytes())?;
        Ok(inode)
    }

    /// Update an existing inode in the tree via omap.
    pub fn update_inode_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode: &Inode,
    ) -> Result<(), VolumeError> {
        let key = inode.id.to_le_bytes().to_vec();
        // Check for old overflow blocks to free.
        let old_data = self.inode_tree.search_with_omap(dev, omap, &key)?;
        if let Some(ref raw) = old_data {
            let (_, old_overflow) = Inode::from_bytes_ext(raw)
                .map_err(|e| VolumeError::Format(e))?;
            if let Some(addr) = old_overflow {
                free_extent_overflow(dev, alloc, addr, self.key)
                    .map_err(|e| VolumeError::Format(e))?;
            }
        } else {
            return Err(VolumeError::InodeNotFound { id: inode.id });
        }

        let value = if inode.needs_overflow() {
            let (first, _addrs) = write_extent_overflow(dev, alloc, &inode.extents, self.key)
                .map_err(|e| VolumeError::Format(e))?;
            inode.to_bytes_for_storage(Some(first))
        } else {
            inode.to_bytes_for_storage(None)
        };
        self.inode_tree.insert_with_omap(dev, alloc, omap, key, value)?;
        Ok(())
    }

    /// Free every node of an inode's xattr B-tree: live omap entry removed,
    /// physical block unref'd (snapshot-shared nodes survive at rc >= 1).
    ///
    /// Without this, every deleted file that had xattrs leaked its whole
    /// xattr tree — which is EVERY file on a per-file-encrypted volume
    /// (engram.fek_id) and every compressed file (engram.compression).
    fn free_xattr_tree_with_omap(
        &self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        root_oid: u64,
    ) -> Result<(), VolumeError> {
        use crate::btree::BTreeNode;
        let mut stack = vec![root_oid];
        let mut seen = std::collections::HashSet::new();
        let mut nodes: Vec<(u64, BlockAddress)> = Vec::new();
        while let Some(oid) = stack.pop() {
            if oid == 0 || oid == crate::block::BLOCK_ADDR_INVALID || !seen.insert(oid) {
                continue; // absent root, or corrupt cycle — skip, never loop
            }
            let phys = match omap.lookup(dev, oid) {
                Ok(p) => p,
                Err(_) => continue, // dangling mapping: nothing to free
            };
            // Xattr trees are this volume's, so they read under its slot.
            let mut buf = crate::block::zero_block();
            if dev.read_block_keyed(phys, &mut buf, self.key).is_err() {
                continue;
            }
            match BTreeNode::from_block(&buf, phys) {
                Ok(node) => {
                    if !node.is_leaf {
                        stack.extend(node.children.iter().copied());
                    }
                    nodes.push((oid, phys));
                }
                Err(_) => continue, // corrupt node: leave it for fsck
            }
        }
        for (oid, phys) in nodes {
            let _ = omap.delete(dev, alloc, oid);
            let _ = alloc.unref_block(phys);
        }
        Ok(())
    }

    /// Delete an inode from the tree via omap.
    pub fn delete_inode_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        id: InodeId,
    ) -> Result<Inode, VolumeError> {
        alloc.ensure_available_for_free(BTREE_DELETE_OVERHEAD)?;

        let inode = self.get_inode_with_omap(dev, omap, id)?;

        // Free the xattr tree BEFORE the inode record disappears.
        if inode.xattr_tree_root != 0 {
            self.free_xattr_tree_with_omap(dev, alloc, omap, inode.xattr_tree_root)?;
        }

        // Free overflow blocks if present.
        let key = id.to_le_bytes().to_vec();
        if let Some(raw) = self.inode_tree.search_with_omap(dev, omap, &key)? {
            let (_, overflow_addr) = Inode::from_bytes_ext(&raw)
                .map_err(|e| VolumeError::Format(e))?;
            if let Some(addr) = overflow_addr {
                free_extent_overflow(dev, alloc, addr, self.key)
                    .map_err(|e| VolumeError::Format(e))?;
            }
        }

        self.inode_tree.delete_with_omap(dev, alloc, omap, &key)?;
        Ok(inode)
    }

    // ── Directory helpers (omap) ────────────────────────────────────

    /// Save directory B-tree root back into the inode and persist via omap.
    fn save_dir_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode: &mut Inode,
        dir: &Directory,
    ) -> Result<(), VolumeError> {
        if dir.tree.is_empty() {
            inode.extents.clear();
        } else {
            if inode.extents.is_empty() {
                inode.extents.push(Extent { start: dir.root(), count: 1 });
            } else {
                inode.extents[0].start = dir.root();
            }
        }
        let ts = now_ns();
        inode.modified = ts;
        inode.changed = ts;
        self.update_inode_with_omap(dev, alloc, omap, inode)
    }

    // ── Directory entry operations (omap) ───────────────────────────

    /// Add a directory entry, routing all B-tree I/O through omap.
    pub fn add_dir_entry_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        parent_id: InodeId,
        name: &str,
        child_id: InodeId,
        entry_type: InodeType,
    ) -> Result<(), VolumeError> {
        alloc.ensure_available(BTREE_WRITE_OVERHEAD)?;

        let mut parent = self.get_inode_with_omap(dev, omap, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let mut dir = self.load_dir(&parent);
        dir.add_entry_with_omap(dev, alloc, omap, name, child_id, entry_type)?;
        self.save_dir_with_omap(dev, alloc, omap, &mut parent, &dir)
    }

    /// Replace a directory's entries wholesale with the ones given.
    ///
    /// For repairing a directory whose B-tree has an unreadable node: the old
    /// tree cannot be edited, because every insert descends through the damage,
    /// so the only way back to a usable directory is a fresh tree holding the
    /// entries that could still be read. The abandoned tree's blocks become
    /// unreachable and the next fsck reclaims them.
    ///
    /// Nothing is lost by this that was not already lost. A lookup descends a
    /// single path, so anything under the unreadable node was unreachable to
    /// the mount as well; the survivors are exactly what still resolved.
    pub fn rebuild_directory_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        dir_id: InodeId,
        entries: &[DirEntry],
    ) -> Result<(), VolumeError> {
        alloc.ensure_available(BTREE_WRITE_OVERHEAD * (entries.len() as u64 + 1))?;

        let mut inode = self.get_inode_with_omap(dev, omap, dir_id)?;
        if !inode.is_dir() {
            return Err(VolumeError::TypeMismatch { id: dir_id, expected: "directory" });
        }

        let mut dir = Directory::new().keyed(self.key);
        for e in entries {
            dir.add_entry_with_omap(dev, alloc, omap, &e.name, e.inode_id, e.entry_type)?;
        }
        self.save_dir_with_omap(dev, alloc, omap, &mut inode, &dir)
    }

    /// Look up a directory entry, resolving through omap.
    pub fn lookup_dir_entry_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        parent_id: InodeId,
        name: &str,
    ) -> Result<Option<DirEntry>, VolumeError> {
        let parent = self.get_inode_with_omap(dev, omap, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let dir = self.load_dir(&parent);
        Ok(dir.lookup_with_omap(dev, omap, name)?)
    }

    /// List all entries in a directory, resolving through omap.
    pub fn list_dir_entries_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        parent_id: InodeId,
    ) -> Result<Vec<DirEntry>, VolumeError> {
        let parent = self.get_inode_with_omap(dev, omap, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let dir = self.load_dir(&parent);
        Ok(dir.list_entries_with_omap(dev, omap)?)
    }

    /// List a directory, surviving damage to its B-tree.
    ///
    /// Returns whatever entries can still be read plus a description of what
    /// could not, instead of failing the whole listing on the first unreadable
    /// node. Callers that must not paper over corruption — fsck — look at the
    /// damage; callers that exist to show the user their files — readdir —
    /// show what there is and say the rest is missing.
    pub fn list_dir_entries_tolerant_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        parent_id: InodeId,
    ) -> Result<(Vec<DirEntry>, crate::btree::WalkDamage), VolumeError> {
        let parent = self.get_inode_with_omap(dev, omap, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let dir = self.load_dir(&parent);
        Ok(dir.list_entries_tolerant_with_omap(dev, omap))
    }

    /// Resolve a path to an inode ID, routing through omap.
    ///
    /// Walks the directory tree from ROOT_INODE, splitting on `/`.
    /// Returns the InodeId of the final path component.
    pub fn resolve_path_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        path: &str,
    ) -> Result<InodeId, VolumeError> {
        use crate::inode::ROOT_INODE;

        let mut current = ROOT_INODE;
        for component in path.split('/').filter(|c| !c.is_empty()) {
            let entry = self.lookup_dir_entry_with_omap(dev, omap, current, component)?;
            match entry {
                Some(e) => current = e.inode_id,
                None => return Err(VolumeError::InodeNotFound { id: current }),
            }
        }
        Ok(current)
    }

    /// Remove a directory entry, routing through omap.
    pub fn remove_dir_entry_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        parent_id: InodeId,
        name: &str,
    ) -> Result<DirEntry, VolumeError> {
        alloc.ensure_available_for_free(2 * BTREE_DELETE_OVERHEAD)?;

        let mut parent = self.get_inode_with_omap(dev, omap, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let mut dir = self.load_dir(&parent);
        let entry = dir.remove_entry_with_omap(dev, alloc, omap, name)?;
        self.save_dir_with_omap(dev, alloc, omap, &mut parent, &dir)?;
        Ok(entry)
    }

    /// Rename a directory entry, routing through omap.
    pub fn rename_dir_entry_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        parent_id: InodeId,
        old_name: &str,
        new_name: &str,
    ) -> Result<DirEntry, VolumeError> {
        alloc.ensure_available(2 * BTREE_WRITE_OVERHEAD)?;

        let mut parent = self.get_inode_with_omap(dev, omap, parent_id)?;
        if !parent.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: parent_id, expected: "directory",
            });
        }
        let mut dir = self.load_dir(&parent);
        let entry = dir.rename_entry_with_omap(dev, alloc, omap, old_name, new_name)?;
        self.save_dir_with_omap(dev, alloc, omap, &mut parent, &dir)?;
        Ok(entry)
    }

    // ── File I/O (omap) ─────────────────────────────────────────────

    /// Read `len` bytes from a file at `offset`, resolving inode via omap.
    /// Data blocks are physical — only inode tree lookup goes through omap.
    pub fn read_at_with_omap(
        &self,
        dev: &BlockDevice,
        alloc: &Allocator,
        omap: &ObjectMap,
        inode_id: InodeId,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, VolumeError> {
        let inode = self.get_inode_with_omap(dev, omap, inode_id)?;
        if inode.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: inode_id, expected: "file or symlink",
            });
        }

        // Compressed file: transparent decompression via block table.
        if inode.is_compressed() {
            return self.read_at_compressed_with_omap(dev, omap, &inode, offset, len);
        }

        if offset >= inode.size {
            return Ok(Vec::new());
        }

        let fek = self.resolve_fek_with_omap(dev, omap, &inode);
        Self::read_data_bulk(dev, alloc, &inode, offset, len, fek.as_ref(), self.key)
    }

    /// Write `data` to a file at `offset`, routing inode tree I/O through omap.
    /// Data blocks use physical CoW as before.
    pub fn write_at_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode_id: InodeId,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VolumeError> {
        if data.is_empty() {
            return Ok(0);
        }

        // Decompress-on-write: transparently decompress before writing.
        {
            let inode = self.get_inode_with_omap(dev, omap, inode_id)?;
            if inode.is_compressed() {
                self.decompress_inode_with_omap(dev, alloc, omap, inode_id)?;
            }
        }

        let mut inode = self.get_inode_with_omap(dev, omap, inode_id)?;
        if inode.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: inode_id, expected: "file or symlink",
            });
        }

        let end = offset + data.len() as u64;
        let bs = BLOCK_SIZE as u64;
        let current_logical = inode.logical_blocks();
        let needed_logical = (end + bs - 1) / bs;

        // Pre-check: blocks in the write range (hole-fill + CoW).
        let first_write_block = offset / bs;
        let last_write_block = (end - 1) / bs;
        let write_block_count = last_write_block - first_write_block + 1;
        let total_demand = write_block_count + BTREE_WRITE_OVERHEAD;
        self.check_quota(write_block_count)?;
        alloc.ensure_available(total_demand)?;

        // Extend with hole extents if needed (sparse — no block allocation).
        if needed_logical > current_logical {
            let gap = needed_logical - current_logical;
            inode.insert_hole(gap);
            inode.set_sparse(true);
        }

        // Resolve per-file encryption key for the write path.
        let fek = self.resolve_fek_with_omap(dev, omap, &inode);

        // Bulk CoW write: single extent resolution + batch replacement.
        // Holes within the write range are filled with freshly allocated blocks.
        let holes_filled = Self::write_data_bulk(dev, alloc, &mut inode, offset, data,
            self.sampling_factor, fek.as_ref(), self.key)?;
        self.record.used_blocks += holes_filled;

        if end > inode.size {
            inode.size = end;
        }

        inode.modified = now_ns();
        inode.changed = inode.modified;
        inode.sync_sparse_flag();
        self.update_inode_with_omap(dev, alloc, omap, &inode)?;

        Ok(data.len())
    }

    /// Resize a file via omap. Inode tree I/O goes through omap;
    /// data block allocation/release is physical.
    /// Write entire file content (omap-aware).
    pub fn write_file_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode_id: InodeId,
        data: &[u8],
    ) -> Result<Inode, VolumeError> {
        self.truncate_with_omap(dev, alloc, omap, inode_id, 0)?;
        if !data.is_empty() {
            self.write_at_with_omap(dev, alloc, omap, inode_id, 0, data)?;
        }
        self.get_inode_with_omap(dev, omap, inode_id)
    }

    pub fn truncate_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode_id: InodeId,
        new_size: u64,
    ) -> Result<(), VolumeError> {
        // Decompress-on-truncate
        {
            let inode = self.get_inode_with_omap(dev, omap, inode_id)?;
            if inode.is_compressed() {
                if new_size == 0 {
                    return self.truncate_compressed_to_zero_with_omap(dev, alloc, omap, inode_id);
                }
                self.decompress_inode_with_omap(dev, alloc, omap, inode_id)?;
            }
        }

        let mut inode = self.get_inode_with_omap(dev, omap, inode_id)?;
        if inode.is_dir() {
            return Err(VolumeError::TypeMismatch {
                id: inode_id, expected: "file or symlink",
            });
        }

        let old_size = inode.size;
        let mut to_release: Vec<BlockAddress> = Vec::new();

        if new_size < old_size {
            let needed_logical = if new_size == 0 {
                0
            } else {
                (new_size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64
            };

            // No credit for the blocks this frees: releases are deferred to
            // the commit, so none of them can serve the tail CoW or the
            // B-tree update below (t-2148 #6).
            let removed = inode.truncate_tail(needed_logical);
            let alloc_needed = 1 + BTREE_WRITE_OVERHEAD; // tail CoW + B-tree
            alloc.ensure_available_for_free(alloc_needed)?;
            // Released only once the inode that no longer points at them is
            // stored: a failure on the way would otherwise leave the file
            // pointing at blocks with no refcount, reused two commits later.
            to_release = removed;

            if needed_logical > 0 {
                let tail_off = (new_size % BLOCK_SIZE as u64) as usize;
                if tail_off > 0 {
                    let last_logical = needed_logical - 1;
                    if let Some(old_addr) = inode.resolve_block(last_logical) {
                        // Encrypted files: zeroing the tail of raw ciphertext
                        // corrupts the whole block on decrypt — the zeroing
                        // must happen on plaintext, re-encrypted with the
                        // destination address as tweak.
                        let fek = self.resolve_fek_with_omap(dev, omap, &inode);
                        self.charge_deferred_cow(alloc, old_addr)?;
                        let zero_tail = |block: &mut crate::block::Block| {
                            block[tail_off..].fill(0);
                        };
                        let (new_addr, old) = match fek.as_ref() {
                            Some(fek) => cow::cow_modify_encrypted_deferred(
                                dev, alloc, old_addr, fek, zero_tail, self.sampling_factor, self.key)?,
                            None => cow::cow_modify_deferred(
                                dev, alloc, old_addr, zero_tail, self.sampling_factor, self.key)?,
                        };
                        if old.is_some() {
                            self.record.used_blocks += 1;
                        }
                        to_release.extend(old);
                        inode.replace_block(last_logical, new_addr)
                            .map_err(VolumeError::Format)?;
                    }
                }
            }
            inode.sync_sparse_flag();
        } else if new_size > old_size {
            let current_logical = inode.logical_blocks();
            let needed_logical = (new_size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;

            if needed_logical > current_logical {
                let gap = needed_logical - current_logical;
                inode.insert_hole(gap);
                inode.set_sparse(true);
            }
            alloc.ensure_available(BTREE_WRITE_OVERHEAD)?;
        }

        inode.size = new_size;
        inode.modified = now_ns();
        inode.changed = inode.modified;
        self.update_inode_with_omap(dev, alloc, omap, &inode)?;
        for addr in to_release {
            self.release_block(alloc, addr)?;
        }

        Ok(())
    }

    // ── Extended attribute helpers ───────────────────────────────────

    fn load_xattrs(&self, inode: &Inode) -> XattrStore {
        if inode.xattr_tree_root == 0 {
            XattrStore::new().keyed(self.key)
        } else {
            XattrStore::with_root(inode.xattr_tree_root).keyed(self.key)
        }
    }

    fn save_xattrs(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode: &mut Inode,
        xattrs: &XattrStore,
    ) -> Result<(), VolumeError> {
        if xattrs.tree.is_empty() {
            inode.xattr_tree_root = 0;
        } else {
            inode.xattr_tree_root = xattrs.root();
        }
        inode.changed = now_ns();
        self.update_inode(dev, alloc, inode)
    }

    fn save_xattrs_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode: &mut Inode,
        xattrs: &XattrStore,
    ) -> Result<(), VolumeError> {
        if xattrs.tree.is_empty() {
            inode.xattr_tree_root = 0;
        } else {
            inode.xattr_tree_root = xattrs.root();
        }
        inode.changed = now_ns();
        self.update_inode_with_omap(dev, alloc, omap, inode)
    }

    // ── Extended attribute operations (non-omap) ────────────────────

    /// Get an extended attribute value.
    pub fn get_xattr(
        &self,
        dev: &BlockDevice,
        inode_id: InodeId,
        name: &str,
    ) -> Result<Option<Vec<u8>>, VolumeError> {
        let inode = self.get_inode(dev, inode_id)?;
        let xattrs = self.load_xattrs(&inode);
        Ok(xattrs.get(dev, name)?)
    }

    /// Set an extended attribute.
    pub fn set_xattr(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode_id: InodeId,
        name: &str,
        value: &[u8],
        flags: u32,
    ) -> Result<(), VolumeError> {
        alloc.ensure_available(BTREE_WRITE_OVERHEAD)?;
        let mut inode = self.get_inode(dev, inode_id)?;
        let mut xattrs = self.load_xattrs(&inode);
        xattrs.set(dev, alloc, name, value, flags)?;
        self.save_xattrs(dev, alloc, &mut inode, &xattrs)
    }

    /// List all extended attribute names.
    pub fn list_xattrs(
        &self,
        dev: &BlockDevice,
        inode_id: InodeId,
    ) -> Result<Vec<String>, VolumeError> {
        let inode = self.get_inode(dev, inode_id)?;
        let xattrs = self.load_xattrs(&inode);
        Ok(xattrs.list(dev)?)
    }

    /// Remove an extended attribute.
    pub fn remove_xattr(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        inode_id: InodeId,
        name: &str,
    ) -> Result<(), VolumeError> {
        let mut inode = self.get_inode(dev, inode_id)?;
        let mut xattrs = self.load_xattrs(&inode);
        xattrs.remove(dev, alloc, name)?;
        self.save_xattrs(dev, alloc, &mut inode, &xattrs)
    }

    // ── Extended attribute operations (omap) ────────────────────────

    /// Get an extended attribute value, resolving through omap.
    pub fn get_xattr_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        inode_id: InodeId,
        name: &str,
    ) -> Result<Option<Vec<u8>>, VolumeError> {
        let inode = self.get_inode_with_omap(dev, omap, inode_id)?;
        let xattrs = self.load_xattrs(&inode);
        Ok(xattrs.get_with_omap(dev, omap, name)?)
    }

    /// Set an extended attribute, resolving through omap.
    pub fn set_xattr_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode_id: InodeId,
        name: &str,
        value: &[u8],
        flags: u32,
    ) -> Result<(), VolumeError> {
        alloc.ensure_available(BTREE_WRITE_OVERHEAD)?;
        let mut inode = self.get_inode_with_omap(dev, omap, inode_id)?;
        let mut xattrs = self.load_xattrs(&inode);
        xattrs.set_with_omap(dev, alloc, omap, name, value, flags)?;
        self.save_xattrs_with_omap(dev, alloc, omap, &mut inode, &xattrs)
    }

    /// List all extended attribute names, resolving through omap.
    pub fn list_xattrs_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        inode_id: InodeId,
    ) -> Result<Vec<String>, VolumeError> {
        let inode = self.get_inode_with_omap(dev, omap, inode_id)?;
        let xattrs = self.load_xattrs(&inode);
        Ok(xattrs.list_with_omap(dev, omap)?)
    }

    /// Remove an extended attribute, resolving through omap.
    pub fn remove_xattr_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        inode_id: InodeId,
        name: &str,
    ) -> Result<(), VolumeError> {
        let mut inode = self.get_inode_with_omap(dev, omap, inode_id)?;
        let mut xattrs = self.load_xattrs(&inode);
        xattrs.remove_with_omap(dev, alloc, omap, name)?;
        self.save_xattrs_with_omap(dev, alloc, omap, &mut inode, &xattrs)
    }
}

// ── Cross-Volume Move ──────────────────────────────────────────────

/// Error type for cross-volume move operations.
#[derive(Debug)]
pub enum MoveError {
    /// Source or destination is a directory (not supported).
    IsDirectory { id: InodeId },
    /// Source has multiple hard links (not safe to move).
    HardLinked { id: InodeId, link_count: u32 },
    /// The source and destination are the same volume.
    SameVolume,
    /// Underlying volume error.
    Volume(VolumeError),
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MoveError::IsDirectory { id } =>
                write!(f, "inode {} is a directory; cross-volume move supports files and symlinks only", id),
            MoveError::HardLinked { id, link_count } =>
                write!(f, "inode {} has link_count={}; cross-volume move rejects hardlinks", id, link_count),
            MoveError::SameVolume =>
                write!(f, "source and destination are on the same volume; use rename instead"),
            MoveError::Volume(e) => write!(f, "{}", e),
        }
    }
}

impl From<VolumeError> for MoveError {
    fn from(e: VolumeError) -> Self { MoveError::Volume(e) }
}

/// Move a file or symlink between two volumes (copy+unlink semantics).
///
/// The file is first fully created in the destination (data + xattrs + dir entry),
/// then removed from the source. On failure: file exists in both (safe) or only
/// in the source (safe), never lost.
///
/// Compressed files are read transparently (decompressed) and written
/// uncompressed to the destination.
///
/// Rejects directories and inodes with link_count > 1.
pub fn move_file_cross_volume(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    src_vol: &mut Volume,
    src_omap: &mut ObjectMap,
    dst_vol: &mut Volume,
    dst_omap: &mut ObjectMap,
    src_parent: InodeId,
    src_name: &str,
    dst_parent: InodeId,
    dst_name: &str,
) -> Result<InodeId, MoveError> {
    // The copy path reads and writes through read_at/write_at on DIFFERENT
    // volumes: the destination has its own VEK (or none), so the bytes would
    // land as plaintext in an encrypted volume, or as undecryptable ciphertext.
    // Refuse instead of silently stripping encryption.
    if src_vol.record.encrypted || dst_vol.record.encrypted {
        return Err(MoveError::Volume(VolumeError::Format(
            "cross-volume move involving an encrypted volume is not supported \
             (source and destination hold different keys)".into())));
    }
    // Reject same-volume moves.
    if src_vol.volume_id() == dst_vol.volume_id() {
        return Err(MoveError::SameVolume);
    }

    // 1. Look up source dir entry.
    let src_entry = src_vol.lookup_dir_entry_with_omap(dev, src_omap, src_parent, src_name)?
        .ok_or(MoveError::Volume(VolumeError::InodeNotFound { id: src_parent }))?;

    let src_inode = src_vol.get_inode_with_omap(dev, src_omap, src_entry.inode_id)?;

    // 2. Reject directories.
    if src_inode.is_dir() {
        return Err(MoveError::IsDirectory { id: src_inode.id });
    }

    // 2b. Reject encrypted files: the copy below goes through read_at/write_at
    // on two different volumes, and the destination cannot derive the source's
    // FEK — the bytes would land as plaintext or as undecryptable ciphertext.
    if src_inode.is_encrypted() {
        return Err(MoveError::Volume(VolumeError::Format(
            "cannot move an encrypted file across volumes (key does not travel)".into())));
    }

    // 3. Reject hardlinks (link_count > 1).
    if src_inode.link_count > 1 {
        return Err(MoveError::HardLinked { id: src_inode.id, link_count: src_inode.link_count });
    }

    // 4. Read all file data (transparent decompression for compressed files).
    let data = src_vol.read_at_with_omap(dev, alloc, src_omap, src_inode.id, 0, src_inode.size)?;

    // 5. Collect all xattrs from source (skip compression xattr — data is already decompressed).
    let xattr_names = src_vol.list_xattrs_with_omap(dev, src_omap, src_inode.id)?;
    let mut xattrs: Vec<(String, Vec<u8>)> = Vec::new();
    for name in &xattr_names {
        if name == crate::compress::COMPRESSION_XATTR_NAME && src_inode.is_compressed() {
            continue; // Skip — we've decompressed the data.
        }
        if let Some(val) = src_vol.get_xattr_with_omap(dev, src_omap, src_inode.id, name)? {
            xattrs.push((name.clone(), val));
        }
    }

    // ── Create in destination (Phase 1: safe — source untouched) ──

    // 6. Create new inode in destination.
    let mut dst_inode = dst_vol.create_inode_with_omap(dev, alloc, dst_omap, src_inode.inode_type)?;

    // 7. Write file data.
    if !data.is_empty() {
        dst_vol.write_file_with_omap(dev, alloc, dst_omap, dst_inode.id, &data)?;
        dst_inode = dst_vol.get_inode_with_omap(dev, dst_omap, dst_inode.id)?;
    }

    // 8. Copy metadata (mode, uid, gid).
    dst_inode.mode = src_inode.mode;
    dst_inode.uid = src_inode.uid;
    dst_inode.gid = src_inode.gid;
    dst_vol.update_inode_with_omap(dev, alloc, dst_omap, &dst_inode)?;

    // 9. Copy xattrs.
    for (name, val) in &xattrs {
        dst_vol.set_xattr_with_omap(dev, alloc, dst_omap, dst_inode.id, name, val, 0)?;
    }

    // 10. Add dir entry in destination parent.
    dst_vol.add_dir_entry_with_omap(
        dev, alloc, dst_omap, dst_parent, dst_name, dst_inode.id, src_inode.inode_type,
    )?;

    // ── Remove from source (Phase 2: safe — file already in dest) ──

    // 11. Remove the source dir entry, then delete the source inode and
    // only then release its blocks. Releasing first (as before) left a
    // failed step with a source inode, linked or orphaned, naming rc-0
    // blocks (t-2148, Jim's residual on PR #7).
    src_vol.remove_dir_entry_with_omap(dev, alloc, src_omap, src_parent, src_name)?;
    crate::clone::delete_then_release(dev, alloc, src_vol, src_omap, &src_inode)
        .map_err(|e| match e {
            crate::clone::DeleteError::Delete(e) => MoveError::Volume(e),
            crate::clone::DeleteError::Release(e) => MoveError::Volume(VolumeError::Format(e)),
        })?;

    Ok(dst_inode.id)
}

// ── Volume Catalog ─────────────────────────────────────────────────

/// Persistent catalog of volumes within a container, backed by an omap-virtualized B-tree.
///
/// Key = volume_id (u64 LE, 8 bytes), Value = serialized VolumeRecord.
/// All B-tree nodes are tracked through the container-level omap for
/// transactional consistency with checkpoint rollback.
pub struct VolumeCatalog {
    tree: BTree,
}

impl VolumeCatalog {
    /// Create a new empty volume catalog (omap-virtualized).
    pub fn new() -> Self {
        VolumeCatalog { tree: BTree::new_versioned().typed(crate::btree::NodeType::VolumeCatalog).plain() }
    }

    /// Load an existing catalog from a known B-tree root OID.
    pub fn with_root(root: BlockAddress) -> Self {
        VolumeCatalog { tree: BTree::with_root_versioned(root).typed(crate::btree::NodeType::VolumeCatalog).plain() }
    }

    /// B-tree root OID (resolved through container omap).
    pub fn root(&self) -> BlockAddress {
        self.tree.root()
    }

    /// Insert a new volume record. Fails if volume_id already exists.
    pub fn insert(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        record: &VolumeRecord,
    ) -> Result<(), VolumeError> {
        let key = record.volume_id.to_le_bytes().to_vec();
        if self.tree.search_with_omap(dev, omap, &key)?.is_some() {
            return Err(VolumeError::Format(
                format!("volume id {} already exists in catalog", record.volume_id),
            ));
        }
        let value = record.to_bytes();
        self.tree.insert_with_omap(dev, alloc, omap, key, value)?;
        Ok(())
    }

    /// Look up a volume by its ID.
    pub fn lookup(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        volume_id: u64,
    ) -> Result<VolumeRecord, VolumeError> {
        let key = volume_id.to_le_bytes().to_vec();
        match self.tree.search_with_omap(dev, omap, &key)? {
            Some(value) => VolumeRecord::from_bytes(&value)
                .map_err(VolumeError::Format),
            None => Err(VolumeError::Format(
                format!("volume id {} not found in catalog", volume_id),
            )),
        }
    }

    /// Look up a volume by name (linear scan over all entries).
    pub fn lookup_by_name(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        name: &str,
    ) -> Result<VolumeRecord, VolumeError> {
        let mut found: Option<VolumeRecord> = None;
        self.tree.for_each_with_omap(dev, omap, |_key, value| {
            if let Ok(rec) = VolumeRecord::from_bytes(value) {
                if rec.name == name {
                    found = Some(rec);
                    return false; // stop iteration
                }
            }
            true
        })?;
        found.ok_or_else(|| VolumeError::Format(
            format!("volume '{}' not found in catalog", name),
        ))
    }

    /// List all volumes (sorted by volume_id, B-tree key order).
    pub fn list(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
    ) -> Result<Vec<VolumeRecord>, VolumeError> {
        let mut records = Vec::new();
        self.tree.for_each_with_omap(dev, omap, |_key, value| {
            if let Ok(r) = VolumeRecord::from_bytes(value) {
                records.push(r);
            }
            true
        })?;
        Ok(records)
    }

    /// Delete a volume by its ID. Returns the removed record.
    pub fn delete(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        volume_id: u64,
    ) -> Result<VolumeRecord, VolumeError> {
        let key = volume_id.to_le_bytes().to_vec();
        match self.tree.search_with_omap(dev, omap, &key)? {
            Some(value) => {
                let record = VolumeRecord::from_bytes(&value)
                    .map_err(VolumeError::Format)?;
                self.tree.delete_with_omap(dev, alloc, omap, &key)?;
                Ok(record)
            }
            None => Err(VolumeError::Format(
                format!("volume id {} not found in catalog", volume_id),
            )),
        }
    }

    /// Update a volume record (delete old + re-insert). Used during checkpoint sync.
    pub fn update(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        record: &VolumeRecord,
    ) -> Result<(), VolumeError> {
        let key = record.volume_id.to_le_bytes().to_vec();
        // Delete if exists (ignore not-found — first insert case).
        let _ = self.tree.delete_with_omap(dev, alloc, omap, &key);
        let value = record.to_bytes();
        self.tree.insert_with_omap(dev, alloc, omap, key, value)?;
        Ok(())
    }

    /// Rename a volume. Checks that the new name is not already in use.
    pub fn rename(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), VolumeError> {
        // Check new name not taken.
        if self.lookup_by_name(dev, omap, new_name).is_ok() {
            return Err(VolumeError::Format(
                format!("volume '{}' already exists", new_name),
            ));
        }
        let mut record = self.lookup_by_name(dev, omap, old_name)?;
        record.name = new_name.to_string();
        self.update(dev, alloc, omap, &record)
    }

    /// Set a volume's quota (0 = unlimited).
    pub fn set_quota(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        name: &str,
        quota_blocks: u64,
    ) -> Result<(), VolumeError> {
        let mut record = self.lookup_by_name(dev, omap, name)?;
        if quota_blocks > 0 && record.used_blocks > quota_blocks {
            return Err(VolumeError::QuotaExceeded {
                quota: quota_blocks,
                used: record.used_blocks,
                requested: 0,
            });
        }
        record.quota_blocks = quota_blocks;
        self.update(dev, alloc, omap, &record)
    }

    /// Set a volume's reserve. Validates total reserves don't exceed block_count.
    pub fn set_reserve(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        name: &str,
        reserve_blocks: u64,
        total_block_count: u64,
    ) -> Result<(), VolumeError> {
        let record = self.lookup_by_name(dev, omap, name)?;
        // Sum all reserves except this volume's current reserve.
        let volumes = self.list(dev, omap)?;
        let other_reserves: u64 = volumes.iter()
            .filter(|v| v.volume_id != record.volume_id)
            .map(|v| v.reserve_blocks)
            .sum();
        if other_reserves + reserve_blocks > total_block_count {
            return Err(VolumeError::Format(format!(
                "reserve over-commitment: other reserves ({}) + new ({}) > total blocks ({})",
                other_reserves, reserve_blocks, total_block_count,
            )));
        }
        let mut record = record;
        record.reserve_blocks = reserve_blocks;
        self.update(dev, alloc, omap, &record)
    }

    /// Determine the next available volume ID by scanning existing records.
    pub fn next_volume_id(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
    ) -> Result<u64, VolumeError> {
        let mut max_id: u64 = 0;
        self.tree.for_each_with_omap(dev, omap, |key, _value| {
            if key.len() >= 8 {
                let id = u64::from_le_bytes([
                    key[0], key[1], key[2], key[3],
                    key[4], key[5], key[6], key[7],
                ]);
                if id > max_id {
                    max_id = id;
                }
            }
            true
        })?;
        Ok(max_id + 1)
    }

    /// Walk all B-tree nodes in the catalog (for fsck reachable set).
    pub fn walk_nodes(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
    ) -> Result<Vec<BlockAddress>, VolumeError> {
        let mut nodes = Vec::new();
        if self.tree.root() == 0 {
            return Ok(nodes);
        }
        self.tree.walk_all_with_omap(dev, omap, &mut nodes, |_key, _value| {
            Ok(())
        })?;
        Ok(nodes)
    }
}

#[cfg(test)]
#[path = "volume_test.rs"]
mod tests;

/// Check a data block against its recorded CRC, if it has one (most do not,
/// under sampling). The platter bytes are hashed, not the cache, so a rotted
/// block fails whatever the cache holds. The read path and defrag both call
/// this: defrag copied without it and recorded a fresh CRC of whatever it
/// read, so it laundered rot into a block that then verified clean (t-2153,
/// Jim's PR #7 residual (c)).
pub(crate) fn verify_data_block(
    dev: &BlockDevice,
    alloc: &Allocator,
    phys_addr: BlockAddress,
    file_fek: Option<&crate::crypto::Vek>,
    key: crate::block::KeyId,
) -> Result<(), VolumeError> {
    if let Some(expected) = alloc.block_checksum(dev, phys_addr) {
        let mut stored = crate::block::zero_block();
        dev.read_block_stored(phys_addr, &mut stored)
            .map_err(|e| VolumeError::Cow(CowError::BlockIo(e)))?;
        let computed = crate::checksum::crc32c(&stored);
        // Images written before the ciphertext convention
        // (sub_version < 11) recorded the CRC of the
        // plaintext. Only --rebuild-checksums moves them on,
        // so without this an intact block of such an image
        // was EIO (t-2148 #11). Checked only after a
        // mismatch, against the plaintext as the old writers
        // saw it (device-decrypted, then per-file decrypted),
        // decrypted from the platter bytes just hashed rather
        // than from the cache, so rot still shows.
        // Only on images that can hold such CRCs: on a newer
        // one the fallback was a second 2^-32 chance for rot
        // to pass (t-2153). It decrypts with the volume's
        // own key slot, not slot 1, so a legacy image moved
        // to per-volume keys still reads.
        let legacy_ok = computed != expected
            && dev.may_hold_plaintext_crcs()
            && (dev.is_encrypted() || file_fek.is_some()) && {
            let mut dev_plain = crate::block::zero_block();
            dev.read_block_decrypted_uncached_keyed(phys_addr, &mut dev_plain, key)
                .map_err(|e| VolumeError::Cow(CowError::BlockIo(e)))?;
            let mut plain = dev_plain;
            if let Some(fek) = file_fek {
                crate::crypto::aes_xts_decrypt_block(fek, phys_addr, &mut plain);
            }
            crate::checksum::crc32c(&dev_plain) == expected
                || crate::checksum::crc32c(&plain) == expected
        };
        if computed != expected && !legacy_ok {
            return Err(VolumeError::DataChecksumMismatch {
                addr: phys_addr, expected, computed,
            });
        }
    }
    Ok(())
}
