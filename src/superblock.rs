/// Superblock — the root anchor of the entire container.
///
/// Stored at a fixed, known location (block 0 of the device).
/// Contains the minimum information needed to locate everything else:
/// bitmap, refcount table, volume roots, checkpoint state.
///
/// On-disk layout (fits in one block):
///   magic:              u32  (0x454E4653 = "ENFS")
///   version:            u32
///   block_size:         u32
///   block_count:        u64
///   bitmap_start:       u64
///   bitmap_block_count: u64
///   refcount_start:     u64
///   refcount_block_count: u64
///   next_free_block:    u64  (hint, not authoritative — bitmap is truth)
///   checkpoint_seq:     u64  (monotonically increasing sequence number)
///   volume_root:        u64  (block address of the volume B-tree root)
///   next_inode_id:      u64  (next available inode ID for the volume)
///   used_blocks:        u64  (blocks used by the volume)
///   used_blocks:        u64  (blocks used by the volume)
///   omap_root:          u64  (block address of the object map B-tree root, 0 = none)
///   next_oid:           u64  (next available object ID for omap allocations)
///   _reserved:          padding to BLOCK_SIZE

use crate::block::{Block, BlockAddress, BlockDevice, BlockError, BLOCK_SIZE, BLOCK_ADDR_INVALID, zero_block};

const SUPERBLOCK_MAGIC: u32 = 0x454E4653; // "ENFS"
pub const SUPERBLOCK_VERSION: u32 = 8;

/// Sub-version this build writes: 0 = "8", 1 = "8a" ... 9 = "8i".
/// Bumped whenever the on-disk layout gains a field; readers use it to tell a
/// newer image apart from a corrupt one.
pub const CURRENT_SUB_VERSION: u8 = 12;
const SUPERBLOCK_ADDR: BlockAddress = 0;

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum SuperblockError {
    InvalidMagic,
    UnsupportedVersion { found: u32 },
    /// Parsed cleanly but the values contradict the device or each other.
    Inconsistent(String),
    BlockIo(BlockError),
}

impl std::fmt::Display for SuperblockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SuperblockError::InvalidMagic => write!(f, "superblock: invalid magic"),
            SuperblockError::UnsupportedVersion { found } => {
                write!(f, "superblock: unsupported version {}", found)
            }
            SuperblockError::Inconsistent(what) => write!(f, "superblock: inconsistent: {}", what),
            SuperblockError::BlockIo(e) => write!(f, "superblock: I/O: {}", e),
        }
    }
}

impl std::error::Error for SuperblockError {}

impl From<BlockError> for SuperblockError {
    fn from(e: BlockError) -> Self { SuperblockError::BlockIo(e) }
}

/// Fixed byte offset of `checksum_tree_root`, chosen to sit past the
/// length-prefixed container label (max 203 + 1 + 255 = 459 bytes).
const SB_OFF_CHECKSUM_TREE: usize = 460;

/// Fixed byte offset of `bitmap_crc32c`. Pre-8i images read 0, which means
/// "not recorded" and skips verification.
const SB_OFF_BITMAP_CRC: usize = 468;

/// Fixed byte offset of the container-keybag locator quad
/// (`ckb_block`, `ckb_mirror`, `ckb_generation`, `ckb_crc32c` — 28 bytes,
/// 472..500). Sits right after `bitmap_crc32c`: the label ends at 459 at the
/// latest, the checksum tree root owns 460..468, the bitmap CRC 468..472, so
/// 472..500 is the first free span. Pre-8l images read all zeros = no CKB.
pub const SB_OFF_CKB: usize = 472;

// ── Superblock ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Superblock {
    pub block_size: u32,
    pub block_count: u64,
    pub bitmap_start: BlockAddress,
    pub bitmap_block_count: u64,
    pub refcount_start: BlockAddress,
    pub refcount_block_count: u64,
    pub checkpoint_seq: u64,
    pub volume_root: BlockAddress,
    /// Next available inode ID for the single volume (MVP).
    /// Moves to volume catalog when multi-volume is implemented.
    pub next_inode_id: u64,
    /// Blocks used by the volume's data (MVP).
    pub used_blocks: u64,
    /// Object map B-tree root (physical address). 0 = no omap.
    pub omap_root: BlockAddress,
    /// Next available Object ID for omap allocations.
    pub next_oid: u64,
    /// Snapshot catalog B-tree root (physical address). 0 = no snapshots.
    pub snapshot_catalog_root: BlockAddress,
    /// Refcount B-tree root (physical address). 0 = no shared blocks.
    /// Replaces the flat refcount table in v2.
    pub refcount_tree_root: BlockAddress,
    /// Data block CRC32C sampling factor. 0 = disabled, 1 = all, 64 = default (~1.5%).
    pub sampling_factor: u64,
    /// CRC32C of the omap root node block. 0 = not set.
    pub omap_root_crc32c: u32,
    /// CRC32C of the refcount B-tree root node block. 0 = not set.
    pub refcount_root_crc32c: u32,
    /// CRC32C of the snapshot catalog root node block. 0 = not set.
    pub snapshot_catalog_root_crc32c: u32,
    /// CIB (Chunk Information Block) start address. 0 = no CIB.
    pub cib_start: BlockAddress,
    /// Number of CIB blocks on disk.
    pub cib_block_count: u64,
    /// Volume catalog B-tree root (physical address). 0 = single-volume legacy mode.
    pub volume_catalog_root: BlockAddress,
    /// CRC32C of the volume catalog root node block. 0 = not set.
    pub volume_catalog_root_crc32c: u32,
    /// CAB (CIB Address Block) start address. 0 = no CAB (flat CIB scan).
    /// CAB is a two-level index over CIB blocks for >2TB volumes.
    pub cab_start: BlockAddress,
    /// Number of CAB blocks on disk.
    pub cab_block_count: u64,
    /// Container-level omap root (physical address of omap B-tree root). 0 = none.
    /// Routes snapshot catalog and volume catalog nodes through omap for
    /// transactional consistency with checkpoint rollback.
    pub container_omap_root: BlockAddress,
    /// Next available OID for container-level omap allocations.
    pub container_omap_next_oid: u64,
    /// Persisted integrity escalation level (0=Normal, 1=Elevated, 2=Full, 3=ScrubRecommended).
    /// Default 0 on fresh images. Backward-compatible: old images read 0 from padding.
    pub integrity_level: u8,
    /// Sub-version letter: 0 = base (version "8"), 1 = "8a", 2 = "8b", etc.
    /// Backward-compatible: old images read 0 from padding.
    pub sub_version: u8,
    /// Container label (UTF-8, up to 255 bytes). Empty by default.
    /// On-disk format: 1 byte length + up to 255 bytes of UTF-8 data.
    pub container_label: String,
    /// Root of the data-checksum B-tree (physical block address, 0 = none).
    /// Maps block address → CRC32C of the stored block. Out-of-band because a
    /// checksum cannot live inside the block it protects. Written at the fixed
    /// offset SB_OFF_CHECKSUM_TREE, past the label, so old images read 0.
    pub checksum_tree_root: BlockAddress,
    /// CRC32C over every bitmap block, as they were at the last commit.
    /// The bitmap carries no checksum of its own (its blocks are packed bits,
    /// with no room for a footer without changing the layout), so a torn
    /// sector used to be accepted at mount and quietly wrecked allocation for
    /// the rest of the session. 0 = not recorded (older image).
    pub bitmap_crc32c: u32,
    /// Block address of the v2 container keybag (CKB). 0 = no CKB (image
    /// predates the v2 per-volume key hierarchy, or no volume uses it).
    pub ckb_block: BlockAddress,
    /// Mirror block address of the CKB. 0 = no mirror.
    pub ckb_mirror: BlockAddress,
    /// Generation of the CKB the superblock points at — the rollback
    /// watermark: a mounted CKB older than this was rolled back with the
    /// checkpoint and must not be trusted over the current one.
    pub ckb_generation: u64,
    /// CRC32C of the CKB block as written at the last commit. 0 = not recorded.
    pub ckb_crc32c: u32,
}

impl Superblock {
    /// Create a new superblock for a freshly formatted container.
    pub fn new(block_count: u64, bitmap_start: BlockAddress, bitmap_block_count: u64,
               refcount_start: BlockAddress, refcount_block_count: u64) -> Self {
        Superblock {
            block_size: BLOCK_SIZE as u32,
            block_count,
            bitmap_start,
            bitmap_block_count,
            refcount_start,
            refcount_block_count,
            checkpoint_seq: 1,
            volume_root: BLOCK_ADDR_INVALID,
            next_inode_id: 0,
            used_blocks: 0,
            omap_root: 0,
            next_oid: 1, // OID 0 is reserved (no-omap sentinel)
            snapshot_catalog_root: 0,
            refcount_tree_root: 0,
            sampling_factor: crate::integrity::DEFAULT_SAMPLING_FACTOR,
            omap_root_crc32c: 0,
            refcount_root_crc32c: 0,
            snapshot_catalog_root_crc32c: 0,
            cib_start: 0,
            cib_block_count: 0,
            volume_catalog_root: 0,
            volume_catalog_root_crc32c: 0,
            cab_start: 0,
            cab_block_count: 0,
            container_omap_root: 0,
            container_omap_next_oid: 1,
            integrity_level: 0,
            sub_version: CURRENT_SUB_VERSION,
            container_label: String::new(),
            checksum_tree_root: 0,
            bitmap_crc32c: 0,
            ckb_block: 0,
            ckb_mirror: 0,
            ckb_generation: 0,
            ckb_crc32c: 0,
        }
    }

    /// Serialize to a block.
    pub fn to_block(&self) -> Block {
        let mut buf = zero_block();
        let mut pos = 0;

        // magic
        buf[pos..pos+4].copy_from_slice(&SUPERBLOCK_MAGIC.to_le_bytes()); pos += 4;
        // version
        buf[pos..pos+4].copy_from_slice(&SUPERBLOCK_VERSION.to_le_bytes()); pos += 4;
        // block_size
        buf[pos..pos+4].copy_from_slice(&self.block_size.to_le_bytes()); pos += 4;
        // padding to align u64
        pos += 4;
        // block_count
        buf[pos..pos+8].copy_from_slice(&self.block_count.to_le_bytes()); pos += 8;
        // bitmap_start
        buf[pos..pos+8].copy_from_slice(&self.bitmap_start.to_le_bytes()); pos += 8;
        // bitmap_block_count
        buf[pos..pos+8].copy_from_slice(&self.bitmap_block_count.to_le_bytes()); pos += 8;
        // refcount_start
        buf[pos..pos+8].copy_from_slice(&self.refcount_start.to_le_bytes()); pos += 8;
        // refcount_block_count
        buf[pos..pos+8].copy_from_slice(&self.refcount_block_count.to_le_bytes()); pos += 8;
        // checkpoint_seq
        buf[pos..pos+8].copy_from_slice(&self.checkpoint_seq.to_le_bytes()); pos += 8;
        // volume_root
        buf[pos..pos+8].copy_from_slice(&self.volume_root.to_le_bytes()); pos += 8;
        // next_inode_id
        buf[pos..pos+8].copy_from_slice(&self.next_inode_id.to_le_bytes()); pos += 8;
        // used_blocks
        buf[pos..pos+8].copy_from_slice(&self.used_blocks.to_le_bytes()); pos += 8;
        // omap_root
        buf[pos..pos+8].copy_from_slice(&self.omap_root.to_le_bytes()); pos += 8;
        // next_oid
        buf[pos..pos+8].copy_from_slice(&self.next_oid.to_le_bytes()); pos += 8;
        // snapshot_catalog_root
        buf[pos..pos+8].copy_from_slice(&self.snapshot_catalog_root.to_le_bytes()); pos += 8;
        // refcount_tree_root
        buf[pos..pos+8].copy_from_slice(&self.refcount_tree_root.to_le_bytes()); pos += 8;
        // sampling_factor
        buf[pos..pos+8].copy_from_slice(&self.sampling_factor.to_le_bytes()); pos += 8;
        // omap_root_crc32c
        buf[pos..pos+4].copy_from_slice(&self.omap_root_crc32c.to_le_bytes()); pos += 4;
        // refcount_root_crc32c
        buf[pos..pos+4].copy_from_slice(&self.refcount_root_crc32c.to_le_bytes()); pos += 4;
        // snapshot_catalog_root_crc32c
        buf[pos..pos+4].copy_from_slice(&self.snapshot_catalog_root_crc32c.to_le_bytes()); pos += 4;
        // cib_start
        buf[pos..pos+8].copy_from_slice(&self.cib_start.to_le_bytes()); pos += 8;
        // cib_block_count
        buf[pos..pos+8].copy_from_slice(&self.cib_block_count.to_le_bytes()); pos += 8;
        // volume_catalog_root
        buf[pos..pos+8].copy_from_slice(&self.volume_catalog_root.to_le_bytes()); pos += 8;
        // volume_catalog_root_crc32c
        buf[pos..pos+4].copy_from_slice(&self.volume_catalog_root_crc32c.to_le_bytes()); pos += 4;
        // cab_start
        buf[pos..pos+8].copy_from_slice(&self.cab_start.to_le_bytes()); pos += 8;
        // cab_block_count
        buf[pos..pos+8].copy_from_slice(&self.cab_block_count.to_le_bytes()); pos += 8;
        // container_omap_root
        buf[pos..pos+8].copy_from_slice(&self.container_omap_root.to_le_bytes()); pos += 8;
        // container_omap_next_oid
        buf[pos..pos+8].copy_from_slice(&self.container_omap_next_oid.to_le_bytes()); pos += 8;
        // integrity_level (1 byte, uses existing padding)
        buf[pos] = self.integrity_level; pos += 1;
        // sub_version (1 byte)
        buf[pos] = self.sub_version; pos += 1;
        // container_label: length-prefixed (1 byte len + up to 255 bytes UTF-8)
        let label_bytes = self.container_label.as_bytes();
        let label_len = label_bytes.len().min(255) as u8;
        buf[pos] = label_len; pos += 1;
        if label_len > 0 {
            buf[pos..pos + label_len as usize].copy_from_slice(&label_bytes[..label_len as usize]);
        }
        let _ = pos; // suppress unused warning

        buf[SB_OFF_CHECKSUM_TREE..SB_OFF_CHECKSUM_TREE + 8]
            .copy_from_slice(&self.checksum_tree_root.to_le_bytes());
        buf[SB_OFF_BITMAP_CRC..SB_OFF_BITMAP_CRC + 4]
            .copy_from_slice(&self.bitmap_crc32c.to_le_bytes());
        buf[SB_OFF_CKB..SB_OFF_CKB + 8]
            .copy_from_slice(&self.ckb_block.to_le_bytes());
        buf[SB_OFF_CKB + 8..SB_OFF_CKB + 16]
            .copy_from_slice(&self.ckb_mirror.to_le_bytes());
        buf[SB_OFF_CKB + 16..SB_OFF_CKB + 24]
            .copy_from_slice(&self.ckb_generation.to_le_bytes());
        buf[SB_OFF_CKB + 24..SB_OFF_CKB + 28]
            .copy_from_slice(&self.ckb_crc32c.to_le_bytes());

        buf
    }

    /// Deserialize from a block.
    pub fn from_block(buf: &Block) -> Result<Self, SuperblockError> {
        let mut pos = 0;

        let magic = u32::from_le_bytes([buf[pos], buf[pos+1], buf[pos+2], buf[pos+3]]);
        if magic != SUPERBLOCK_MAGIC {
            return Err(SuperblockError::InvalidMagic);
        }
        pos += 4;

        let version = u32::from_le_bytes([buf[pos], buf[pos+1], buf[pos+2], buf[pos+3]]);
        if version != SUPERBLOCK_VERSION {
            return Err(SuperblockError::UnsupportedVersion { found: version });
        }
        pos += 4;

        let block_size = u32::from_le_bytes([buf[pos], buf[pos+1], buf[pos+2], buf[pos+3]]);
        pos += 4;
        pos += 4; // padding

        let read_u64 = |b: &[u8], p: usize| -> u64 {
            u64::from_le_bytes([b[p], b[p+1], b[p+2], b[p+3], b[p+4], b[p+5], b[p+6], b[p+7]])
        };

        let block_count = read_u64(buf, pos); pos += 8;
        let bitmap_start = read_u64(buf, pos); pos += 8;
        let bitmap_block_count = read_u64(buf, pos); pos += 8;
        let refcount_start = read_u64(buf, pos); pos += 8;
        let refcount_block_count = read_u64(buf, pos); pos += 8;
        let checkpoint_seq = read_u64(buf, pos); pos += 8;
        let volume_root = read_u64(buf, pos); pos += 8;
        let next_inode_id = read_u64(buf, pos); pos += 8;
        let used_blocks = read_u64(buf, pos); pos += 8;
        let omap_root = read_u64(buf, pos); pos += 8;
        let next_oid = read_u64(buf, pos); pos += 8;
        let snapshot_catalog_root = read_u64(buf, pos); pos += 8;
        let refcount_tree_root = read_u64(buf, pos); pos += 8;
        let sampling_factor = read_u64(buf, pos); pos += 8;

        let read_u32 = |b: &[u8], p: usize| -> u32 {
            u32::from_le_bytes([b[p], b[p+1], b[p+2], b[p+3]])
        };
        let omap_root_crc32c = read_u32(buf, pos); pos += 4;
        let refcount_root_crc32c = read_u32(buf, pos); pos += 4;
        let snapshot_catalog_root_crc32c = read_u32(buf, pos); pos += 4;
        let cib_start = read_u64(buf, pos); pos += 8;
        let cib_block_count = read_u64(buf, pos); pos += 8;
        let volume_catalog_root = read_u64(buf, pos); pos += 8;
        let volume_catalog_root_crc32c = read_u32(buf, pos); pos += 4;
        let cab_start = read_u64(buf, pos); pos += 8;
        let cab_block_count = read_u64(buf, pos); pos += 8;
        let container_omap_root = read_u64(buf, pos); pos += 8;
        let container_omap_next_oid = read_u64(buf, pos); pos += 8;
        // integrity_level (1 byte, backward-compatible: old images have 0 from padding)
        let integrity_level = buf[pos]; pos += 1;
        // sub_version (1 byte, backward-compatible: old images have 0 from padding)
        let sub_version = buf[pos]; pos += 1;
        // container_label: length-prefixed (1 byte len + up to 255 bytes UTF-8)
        let label_len = buf[pos] as usize; pos += 1;
        let container_label = if label_len > 0 && label_len <= 255 {
            String::from_utf8_lossy(&buf[pos..pos + label_len]).to_string()
        } else {
            String::new()
        };
        let _ = pos; // suppress unused warning

        // Fixed offset, past the label. Pre-8h images have zeros here → no tree.
        let checksum_tree_root = read_u64(buf, SB_OFF_CHECKSUM_TREE);
        let bitmap_crc32c = read_u32(buf, SB_OFF_BITMAP_CRC);
        // Fixed offset, right after the bitmap CRC. Pre-8l images have zeros
        // here → no container keybag.
        let ckb_block = read_u64(buf, SB_OFF_CKB);
        let ckb_mirror = read_u64(buf, SB_OFF_CKB + 8);
        let ckb_generation = read_u64(buf, SB_OFF_CKB + 16);
        let ckb_crc32c = read_u32(buf, SB_OFF_CKB + 24);

        Ok(Superblock {
            block_size,
            block_count,
            bitmap_start,
            bitmap_block_count,
            refcount_start,
            refcount_block_count,
            checkpoint_seq,
            volume_root,
            next_inode_id,
            used_blocks,
            omap_root,
            next_oid,
            snapshot_catalog_root,
            refcount_tree_root,
            sampling_factor,
            omap_root_crc32c,
            refcount_root_crc32c,
            snapshot_catalog_root_crc32c,
            cib_start,
            cib_block_count,
            volume_catalog_root,
            volume_catalog_root_crc32c,
            cab_start,
            cab_block_count,
            container_omap_root,
            container_omap_next_oid,
            integrity_level,
            sub_version,
            container_label,
            checksum_tree_root,
            bitmap_crc32c,
            ckb_block,
            ckb_mirror,
            ckb_generation,
            ckb_crc32c,
        })
    }

    /// Write the superblock to disk at block 0.
    pub fn write(&self, dev: &mut BlockDevice) -> Result<(), SuperblockError> {
        let buf = self.to_block();
        dev.write_block_plain(SUPERBLOCK_ADDR, &buf)?;
        dev.sync()?;
        Ok(())
    }

    /// Read the superblock from disk at block 0.
    pub fn read(dev: &mut BlockDevice) -> Result<Self, SuperblockError> {
        let mut buf = zero_block();
        dev.read_block_plain(SUPERBLOCK_ADDR, &mut buf)?;
        Self::from_block(&buf)
    }

    /// Sanity-check the superblock against the real device size.
    ///
    /// Fletcher-64 proves a checkpoint slot was written intact, not that its
    /// contents are sane — a truncated, resized or crafted image passes the
    /// checksum. Every field below feeds an allocation, a loop bound or a slice
    /// index downstream, so a bogus value turns into a panic or an OOM abort
    /// instead of a rejected image.
    pub fn validate(&self, dev_blocks: u64) -> Result<(), SuperblockError> {
        let bad = |what: &str| Err(SuperblockError::Inconsistent(what.to_string()));

        if self.block_size as usize != BLOCK_SIZE {
            return bad(&format!("block_size {} != {}", self.block_size, BLOCK_SIZE));
        }
        if self.block_count == 0 || self.block_count > dev_blocks {
            return bad(&format!(
                "block_count {} outside device ({} blocks)", self.block_count, dev_blocks));
        }
        if self.bitmap_block_count != crate::bitmap::bitmap_blocks_needed(self.block_count) {
            return bad(&format!(
                "bitmap_block_count {} does not match block_count {}",
                self.bitmap_block_count, self.block_count));
        }
        // Every on-disk region must fit inside the container, sit past the
        // checkpoint ring, and not overlap the others. A checksummed slot
        // claiming bitmap_start=0 would otherwise mount fine and overwrite
        // the superblock + ring on the first bitmap flush (and, as a bonus,
        // disable the unref guard that keys on bitmap_start >= 64).
        let regions = [
            ("bitmap", self.bitmap_start, self.bitmap_block_count),
            ("refcount", self.refcount_start, self.refcount_block_count),
            ("cib", self.cib_start, self.cib_block_count),
            ("cab", self.cab_start, self.cab_block_count),
        ];
        for (name, start, count) in regions {
            if count == 0 {
                continue; // absent region (cab on small images)
            }
            if start < crate::checkpoint::CHECKPOINT_AREA_BLOCKS {
                return bad(&format!("{} region starts at {} inside the checkpoint ring",
                                    name, start));
            }
            match start.checked_add(count) {
                Some(end) if end <= self.block_count => {}
                _ => return bad(&format!("{} region {}+{} exceeds block_count {}",
                                         name, start, count, self.block_count)),
            }
        }
        for (i, (name_a, start_a, count_a)) in regions.iter().enumerate() {
            for (name_b, start_b, count_b) in regions.iter().skip(i + 1) {
                if *count_a == 0 || *count_b == 0 {
                    continue;
                }
                let overlap = *start_a < start_b + count_b && *start_b < start_a + count_a;
                if overlap {
                    return bad(&format!("{} and {} regions overlap", name_a, name_b));
                }
            }
        }
        if self.sub_version as u32 > 26 {
            return bad(&format!("sub_version {}", self.sub_version));
        }
        Ok(())
    }

    /// Format the version string with sub-version letter.
    /// Returns "8" if sub_version is 0, "8a" if 1, "8b" if 2, etc.
    pub fn version_display(&self) -> String {
        if self.sub_version == 0 {
            format!("{}", SUPERBLOCK_VERSION)
        } else {
            let letter = (b'a' + self.sub_version - 1) as char;
            format!("{}{}", SUPERBLOCK_VERSION, letter)
        }
    }

    /// Increment checkpoint sequence and write to disk.
    pub fn checkpoint(&mut self, dev: &mut BlockDevice) -> Result<(), SuperblockError> {
        self.checkpoint_seq += 1;
        self.write(dev)
    }
}

#[cfg(test)]
#[path = "superblock_test.rs"]
mod tests;
