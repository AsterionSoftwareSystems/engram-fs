/// CoW-friendly B-tree — universal index structure for all metadata.
///
/// Each node occupies exactly one block (4096 bytes).
/// Nodes are either leaf (hold key-value pairs) or internal (hold keys + child pointers).
///
/// CoW integration: before modifying any node, the caller must ensure
/// refcount = 1 (via the allocator). If shared, allocate a new block,
/// copy, modify the copy. The allocator enforces this — the B-tree
/// does not bypass it.
///
/// On-disk layout per node:
///   [Header: 16 bytes]
///   [Entries: variable]
///   [Unused space: padding to BLOCK_SIZE]
///
/// Header:
///   magic:     u32  (0x42545245 = "BTRE")
///   flags:     u32  (bit 0: is_leaf)
///   num_keys:  u32
///   _reserved: u32
///
/// Leaf entry:
///   key_len:   u16
///   val_len:   u16
///   key_data:  [u8; key_len]
///   val_data:  [u8; val_len]
///
/// Internal entry:
///   child_addr: u64  (block address of child — leftmost child)
///   Then N keys, each followed by a child_addr:
///   key_len:   u16
///   key_data:  [u8; key_len]
///   child_addr: u64  (right child of this key)


use crate::block::{Block, BlockAddress, BlockError, BLOCK_SIZE, BLOCK_ADDR_INVALID, zero_block};
use crate::checksum::fletcher64;
use crate::omap::ObjectMap;

/// Node magic. Written little-endian, so on disk the bytes read "ERTB" — a
/// byte-grep for "BTRE" finds nothing.
pub const BTREE_MAGIC: u32 = 0x42545245;

/// Magic for a node carrying an object trailer. A separate magic rather than a
/// flag inside the header, because `from_block` has no access to the superblock
/// at any of its call sites and so cannot be told which format to expect: the
/// node has to say what it is. Every pre-trailer image keeps reading byte for
/// byte under the old magic.
pub const BTREE_MAGIC_V2: u32 = 0x32545245;
const HEADER_SIZE: usize = 16;

/// Ceiling on tree height. A B-tree over a 2^64-block container never comes
/// close; anything deeper means a child pointer loops back to an ancestor.
/// Without this, descent recurses (or spins) until the stack dies — and a
/// stack overflow is a SIGSEGV, not something fsck can report.
const MAX_BTREE_DEPTH: u32 = 64;
const FLAG_LEAF: u32 = 1;

/// Size of the Fletcher-64 footer at the end of each B-tree node block.
const CHECKSUM_SIZE: usize = 8;
/// Byte offset where the Fletcher-64 checksum is stored within the node block.
const CHECKSUM_OFFSET: usize = BLOCK_SIZE - CHECKSUM_SIZE;
/// Object trailer: who this node is and which transaction wrote it.
///
/// Fletcher-64 proves a block's bytes are the bytes that were written. It says
/// nothing about *when* they were written or *where they belong*, so an older
/// generation of a node is, to every check this filesystem had, identical in
/// kind to the current one — and writing one over the other loses a file while
/// fsck reports the image CLEAN. That is reproduced in
/// `faultdev_test.rs::a_superseded_node_substituted_for_a_live_one_is_not_detected`.
///
/// Laid out immediately before the checksum so the checksum still covers it.
const TRAILER_SIZE: usize = 24;
const TRAILER_OFFSET: usize = BLOCK_SIZE - CHECKSUM_SIZE - TRAILER_SIZE;

/// Maximum usable space for node data (header + entries), excluding checksum footer.
const USABLE_SIZE: usize = BLOCK_SIZE - CHECKSUM_SIZE;
/// The same, for a node that carries an object trailer.
const USABLE_SIZE_V2: usize = BLOCK_SIZE - CHECKSUM_SIZE - TRAILER_SIZE;

/// The limit every split decision uses: the smaller of the two, unconditionally.
///
/// A node does not know at split time whether it will be stamped — that is
/// decided by the writer, several frames up. Splitting against the tighter
/// bound means a node that fits always fits, whichever format it lands in. The
/// cost is 24 bytes of capacity on a pre-trailer image and nothing else.
const SPLIT_LIMIT: usize = USABLE_SIZE_V2;

/// What kind of tree a node belongs to, so a node cannot be read as something
/// it is not. A file's data block that happens to look like a leaf has no
/// trailer at all; a leaf from another tree has the wrong type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum NodeType {
    Unknown = 0,
    Omap = 1,
    InodeTree = 2,
    Directory = 3,
    Xattr = 4,
    Refcount = 5,
    Checksum = 6,
    VolumeCatalog = 7,
    SnapshotCatalog = 8,
}

impl NodeType {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => NodeType::Omap,
            2 => NodeType::InodeTree,
            3 => NodeType::Directory,
            4 => NodeType::Xattr,
            5 => NodeType::Refcount,
            6 => NodeType::Checksum,
            7 => NodeType::VolumeCatalog,
            8 => NodeType::SnapshotCatalog,
            _ => NodeType::Unknown,
        }
    }
}

/// The identity stamped into a node when it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeIdentity {
    /// Where this node belongs: its OID for an omap-routed tree, its block
    /// address for a physical one. A node read from anywhere else is a
    /// misdirected write, which is otherwise entirely undetectable.
    pub oid: u64,
    /// The transaction that wrote it. A node from an older transaction than the
    /// checkpoint that references it is stale, whatever its checksum says.
    pub xid: u64,
    pub node_type: NodeType,
}

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum BTreeError {
    /// Node block has invalid magic number.
    InvalidMagic { addr: BlockAddress },
    /// Fletcher-64 checksum mismatch on a node block — metadata corruption detected.
    /// CONTRACT §11: failed checksum is a hard error, not a warning.
    ChecksumMismatch { addr: BlockAddress, expected: u64, found: u64 },
    /// Node data does not fit in a single block.
    NodeOverflow,
    /// Key not found in tree.
    KeyNotFound,
    /// Tree is empty (no root).
    EmptyTree,
    /// Serialization/deserialization error.
    Format(String),
    /// Underlying block I/O error.
    BlockIo(BlockError),
    /// Keys within a B-tree node are not in strictly ascending order — structural corruption.
    KeyOrderingViolation { addr: BlockAddress, index: usize },
    /// Internal node has mismatched children count (expected keys + 1).
    ChildCountMismatch { addr: BlockAddress, keys: usize, children: usize },
    /// The node at this address belongs to an earlier transaction than the one
    /// the object map records — a superseded generation standing in for the
    /// current one. Undetectable before nodes carried a transaction id.
    StaleNode { addr: BlockAddress, oid: u64, expected: u64, found: u64 },
    /// The node at this address says it is a different object. A misdirected
    /// write: the bytes are intact and in the wrong place.
    MisdirectedNode { addr: BlockAddress, expected: u64, found: u64 },
}

impl std::fmt::Display for BTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BTreeError::InvalidMagic { addr } => write!(f, "btree: invalid magic at block {}", addr),
            BTreeError::ChecksumMismatch { addr, expected, found } => {
                write!(f, "btree: fletcher64 mismatch at block {}: expected {:016x}, found {:016x}", addr, expected, found)
            }
            BTreeError::NodeOverflow => write!(f, "btree: node data exceeds block size"),
            BTreeError::KeyNotFound => write!(f, "btree: key not found"),
            BTreeError::EmptyTree => write!(f, "btree: tree is empty"),
            BTreeError::Format(s) => write!(f, "btree: format error: {}", s),
            BTreeError::BlockIo(e) => write!(f, "btree: block I/O: {}", e),
            BTreeError::KeyOrderingViolation { addr, index } =>
                write!(f, "btree: key ordering violation at block {}, index {}", addr, index),
            BTreeError::ChildCountMismatch { addr, keys, children } =>
                write!(f, "btree: child count mismatch at block {}: {} keys but {} children (expected {})",
                    addr, keys, children, keys + 1),
            BTreeError::StaleNode { addr, oid, expected, found } => write!(f,
                "block {} holds OID {} from transaction {}, but the object map \
                 says that OID was last written in transaction {} — a superseded \
                 generation is standing in for the current one",
                addr, oid, found, expected),
            BTreeError::MisdirectedNode { addr, expected, found } => write!(f,
                "block {} holds OID {} but was reached as OID {} — a misdirected write",
                addr, found, expected),
        }
    }
}

impl std::error::Error for BTreeError {}

impl From<BlockError> for BTreeError {
    fn from(e: BlockError) -> Self { BTreeError::BlockIo(e) }
}

// ── B-tree Node (in-memory) ─────────────────────────────────────────

/// A B-tree node loaded into memory.
/// Can be leaf (key-value pairs) or internal (keys + child pointers).
#[derive(Clone, Debug)]
pub struct BTreeNode {
    /// Whether this is a leaf node.
    pub is_leaf: bool,
    /// Keys stored in this node (sorted).
    pub keys: Vec<Vec<u8>>,
    /// Values — only present in leaf nodes (same length as keys).
    pub values: Vec<Vec<u8>>,
    /// Child block addresses — only present in internal nodes.
    /// Length = keys.len() + 1 for internal nodes.
    pub children: Vec<BlockAddress>,
    /// Present when this node was read from, or is being written in, the
    /// trailer format. `None` means a pre-trailer node: readable, but nothing
    /// can be said about which transaction wrote it.
    pub identity: Option<NodeIdentity>,
}

impl BTreeNode {
    /// Create a new empty leaf node.
    pub fn new_leaf() -> Self {
        BTreeNode {
            is_leaf: true,
            keys: Vec::new(),
            values: Vec::new(),
            children: Vec::new(),
            identity: None,
        }
    }

    /// Create a new empty internal node.
    pub fn new_internal() -> Self {
        BTreeNode {
            is_leaf: false,
            keys: Vec::new(),
            values: Vec::new(),
            children: Vec::new(),
            identity: None,
        }
    }

    /// Number of keys in this node.
    pub fn num_keys(&self) -> usize {
        self.keys.len()
    }

    /// Calculate serialized size of this node.
    pub fn serialized_size(&self) -> usize {
        let mut size = HEADER_SIZE;
        if self.is_leaf {
            // Leaf: each entry is key_len(2) + val_len(2) + key_data + val_data
            for i in 0..self.keys.len() {
                size += 4 + self.keys[i].len() + self.values[i].len();
            }
        } else {
            // Internal: first child(8), then N * (key_len(2) + key_data + child(8))
            size += 8; // leftmost child
            for key in &self.keys {
                size += 2 + key.len() + 8;
            }
        }
        size
    }

    /// Check if adding one more entry would overflow the block.
    pub fn would_overflow(&self, key: &[u8], value: &[u8]) -> bool {
        let extra = if self.is_leaf {
            4 + key.len() + value.len()
        } else {
            2 + key.len() + 8
        };
        self.serialized_size() + extra > SPLIT_LIMIT
    }

    /// Serialize this node into a block with CRC32 integrity footer.
    ///
    /// Layout: [Header + Entries | unused padding | CRC32 (4 bytes)]
    /// CRC32 covers bytes [0..BLOCK_SIZE-4).
    pub fn to_block(&self) -> Result<Block, BTreeError> {
        self.to_block_with(self.identity)
    }

    /// Serialize, stamping `identity` rather than the node's own.
    ///
    /// The stamp is decided by the writer, several frames above the node, and
    /// building a stamped copy meant cloning every key and value on every node
    /// write — hundreds of allocations per node, on the hottest path the
    /// filesystem has.
    pub fn to_block_with(&self, identity: Option<NodeIdentity>) -> Result<Block, BTreeError> {
        let size = self.serialized_size();
        // A node with an identity spends 24 bytes on it, so it splits slightly
        // sooner. Nothing else changes.
        let limit = if identity.is_some() { USABLE_SIZE_V2 } else { USABLE_SIZE };
        if size > limit {
            return Err(BTreeError::NodeOverflow);
        }

        let mut buf = zero_block();
        let mut pos = 0;

        // Header
        let magic = if identity.is_some() { BTREE_MAGIC_V2 } else { BTREE_MAGIC };
        buf[pos..pos + 4].copy_from_slice(&magic.to_le_bytes());
        pos += 4;
        let flags = if self.is_leaf { FLAG_LEAF } else { 0 };
        buf[pos..pos + 4].copy_from_slice(&flags.to_le_bytes());
        pos += 4;
        buf[pos..pos + 4].copy_from_slice(&(self.keys.len() as u32).to_le_bytes());
        pos += 4;
        pos += 4; // reserved

        if self.is_leaf {
            for i in 0..self.keys.len() {
                let kl = self.keys[i].len() as u16;
                let vl = self.values[i].len() as u16;
                buf[pos..pos + 2].copy_from_slice(&kl.to_le_bytes());
                pos += 2;
                buf[pos..pos + 2].copy_from_slice(&vl.to_le_bytes());
                pos += 2;
                buf[pos..pos + kl as usize].copy_from_slice(&self.keys[i]);
                pos += kl as usize;
                buf[pos..pos + vl as usize].copy_from_slice(&self.values[i]);
                pos += vl as usize;
            }
        } else {
            // Leftmost child
            if !self.children.is_empty() {
                buf[pos..pos + 8].copy_from_slice(&self.children[0].to_le_bytes());
            }
            pos += 8;
            for i in 0..self.keys.len() {
                let kl = self.keys[i].len() as u16;
                buf[pos..pos + 2].copy_from_slice(&kl.to_le_bytes());
                pos += 2;
                buf[pos..pos + kl as usize].copy_from_slice(&self.keys[i]);
                pos += kl as usize;
                buf[pos..pos + 8].copy_from_slice(&self.children[i + 1].to_le_bytes());
                pos += 8;
            }
        }

        // Object trailer, immediately before the checksum so the checksum
        // covers it too — an identity a torn write could rewrite unnoticed
        // would be worse than none.
        if let Some(id) = identity {
            buf[TRAILER_OFFSET..TRAILER_OFFSET + 8].copy_from_slice(&id.oid.to_le_bytes());
            buf[TRAILER_OFFSET + 8..TRAILER_OFFSET + 16].copy_from_slice(&id.xid.to_le_bytes());
            buf[TRAILER_OFFSET + 16..TRAILER_OFFSET + 20]
                .copy_from_slice(&(id.node_type as u32).to_le_bytes());
            buf[TRAILER_OFFSET + 20..TRAILER_OFFSET + 24].copy_from_slice(&0u32.to_le_bytes());
        }

        // Fletcher-64 footer: covers bytes [0..CHECKSUM_OFFSET)
        let checksum = fletcher64(&buf[..CHECKSUM_OFFSET]);
        buf[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 8].copy_from_slice(&checksum.to_le_bytes());

        Ok(buf)
    }

    /// Deserialize a node from a block with Fletcher-64 verification.
    ///
    /// CONTRACT §11: checksum verification is mandatory on read.
    /// A failed checksum is a hard error, not a warning.
    pub fn from_block(buf: &Block, addr: BlockAddress) -> Result<Self, BTreeError> {
        // Verify Fletcher-64 before parsing anything
        let stored = u64::from_le_bytes([
            buf[CHECKSUM_OFFSET], buf[CHECKSUM_OFFSET + 1],
            buf[CHECKSUM_OFFSET + 2], buf[CHECKSUM_OFFSET + 3],
            buf[CHECKSUM_OFFSET + 4], buf[CHECKSUM_OFFSET + 5],
            buf[CHECKSUM_OFFSET + 6], buf[CHECKSUM_OFFSET + 7],
        ]);
        let computed = fletcher64(&buf[..CHECKSUM_OFFSET]);
        if stored != computed {
            return Err(BTreeError::ChecksumMismatch {
                addr,
                expected: computed,
                found: stored,
            });
        }

        let mut pos = 0;

        let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        // The magic is what says whether a trailer is there, so a pre-trailer
        // image keeps parsing exactly as it did.
        let identity = if magic == BTREE_MAGIC_V2 {
            let rd8 = |o: usize| u64::from_le_bytes(buf[o..o + 8].try_into().unwrap());
            let rd4 = |o: usize| u32::from_le_bytes(buf[o..o + 4].try_into().unwrap());
            Some(NodeIdentity {
                oid: rd8(TRAILER_OFFSET),
                xid: rd8(TRAILER_OFFSET + 8),
                node_type: NodeType::from_u32(rd4(TRAILER_OFFSET + 16)),
            })
        } else {
            None
        };
        if magic != BTREE_MAGIC && magic != BTREE_MAGIC_V2 {
            return Err(BTreeError::Format("invalid magic".into()));
        }
        pos += 4;

        let flags = u32::from_le_bytes([buf[pos], buf[pos+1], buf[pos+2], buf[pos+3]]);
        pos += 4;
        let is_leaf = (flags & FLAG_LEAF) != 0;

        let num_keys = u32::from_le_bytes([buf[pos], buf[pos+1], buf[pos+2], buf[pos+3]]) as usize;
        pos += 4;
        pos += 4; // reserved

        // A block cannot hold more entries than it has bytes for (4 bytes of
        // length prefixes minimum per leaf entry). Without this, a corrupt
        // num_keys reserves gigabytes and aborts the process before the
        // per-entry truncation checks below ever run.
        // Entries end where the node's usable area ends: before the checksum,
        // and before the identity trailer on a V2 node. Bounding them by
        // BLOCK_SIZE let a crafted V2 entry reach into the trailer and parse
        // the trailer bytes as key or value (finding 9 on the Rust reader,
        // Jim's t-2144 residual 3). The writer uses the same limit.
        let limit = if identity.is_some() { USABLE_SIZE_V2 } else { USABLE_SIZE };
        let max_entries = (limit - HEADER_SIZE) / 4;
        if num_keys > max_entries {
            return Err(BTreeError::Format(format!(
                "num_keys {} exceeds block capacity {}", num_keys, max_entries)));
        }

        let mut keys = Vec::with_capacity(num_keys);
        let mut values = Vec::new();
        let mut children = Vec::new();

        if is_leaf {
            values.reserve(num_keys);
            for _ in 0..num_keys {
                if pos + 4 > limit {
                    return Err(BTreeError::Format("leaf entry truncated".into()));
                }
                let kl = u16::from_le_bytes([buf[pos], buf[pos+1]]) as usize;
                pos += 2;
                let vl = u16::from_le_bytes([buf[pos], buf[pos+1]]) as usize;
                pos += 2;
                if pos + kl + vl > limit {
                    return Err(BTreeError::Format("leaf data truncated".into()));
                }
                keys.push(buf[pos..pos + kl].to_vec());
                pos += kl;
                values.push(buf[pos..pos + vl].to_vec());
                pos += vl;
            }
        } else {
            // Leftmost child
            if pos + 8 > limit {
                return Err(BTreeError::Format("internal node truncated".into()));
            }
            let child = u64::from_le_bytes([
                buf[pos], buf[pos+1], buf[pos+2], buf[pos+3],
                buf[pos+4], buf[pos+5], buf[pos+6], buf[pos+7],
            ]);
            children.push(child);
            pos += 8;

            for _ in 0..num_keys {
                if pos + 2 > limit {
                    return Err(BTreeError::Format("internal key truncated".into()));
                }
                let kl = u16::from_le_bytes([buf[pos], buf[pos+1]]) as usize;
                pos += 2;
                if pos + kl + 8 > limit {
                    return Err(BTreeError::Format("internal entry truncated".into()));
                }
                keys.push(buf[pos..pos + kl].to_vec());
                pos += kl;
                let child = u64::from_le_bytes([
                    buf[pos], buf[pos+1], buf[pos+2], buf[pos+3],
                    buf[pos+4], buf[pos+5], buf[pos+6], buf[pos+7],
                ]);
                children.push(child);
                pos += 8;
            }
        }

        Ok(BTreeNode { is_leaf, keys, values, children, identity })
    }

    /// Find the position where `key` should be inserted (binary search).
    /// Returns (index, found). If found=true, keys[index] == key.
    pub fn search_key(&self, key: &[u8]) -> (usize, bool) {
        match self.keys.binary_search_by(|k| k.as_slice().cmp(key)) {
            Ok(i) => (i, true),
            Err(i) => (i, false),
        }
    }

    /// Validate that keys are in strictly ascending lexicographic order
    /// and that internal nodes have `children.len() == keys.len() + 1`.
    pub fn validate_ordering(&self, addr: BlockAddress) -> Result<(), BTreeError> {
        for i in 0..self.keys.len().saturating_sub(1) {
            if self.keys[i].as_slice() >= self.keys[i + 1].as_slice() {
                return Err(BTreeError::KeyOrderingViolation { addr, index: i });
            }
        }
        if !self.is_leaf && !self.keys.is_empty() {
            if self.children.len() != self.keys.len() + 1 {
                return Err(BTreeError::ChildCountMismatch {
                    addr,
                    keys: self.keys.len(),
                    children: self.children.len(),
                });
            }
        }
        Ok(())
    }

    /// Insert a key-value pair into a leaf at the correct sorted position.
    /// Does NOT check overflow — caller must verify with `would_overflow` first.
    pub fn leaf_insert(&mut self, key: Vec<u8>, value: Vec<u8>) {
        let (idx, found) = self.search_key(&key);
        if found {
            // Update existing key
            self.values[idx] = value;
        } else {
            self.keys.insert(idx, key);
            self.values.insert(idx, value);
        }
    }

    /// Remove a key-value pair from a leaf. Returns the value if found.
    pub fn leaf_remove(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        let (idx, found) = self.search_key(key);
        if found {
            self.keys.remove(idx);
            Some(self.values.remove(idx))
        } else {
            None
        }
    }

    /// Split a leaf node in two.
    /// Returns (right_node, promoted_key). `self` becomes the left half.
    ///
    /// The count midpoint is used whenever both halves fit, which is every
    /// split a tree of short keys ever makes. When it does not (a few long
    /// names), the split point is chosen by bytes instead. Either way, both
    /// halves must fit a node and the promoted key must fit an internal node;
    /// if no split point does, this fails with NodeOverflow and leaves `self`
    /// untouched, before anything is written (t-2148 H1: a midpoint split whose
    /// right half overflowed used to lose that half after writing the left).
    pub fn split_leaf(&mut self) -> Result<(BTreeNode, Vec<u8>), BTreeError> {
        let mid = {
            let sizes: Vec<usize> = self.keys.iter().zip(&self.values)
                .map(|(k, v)| 4 + k.len() + v.len()).collect();
            pick_split(&sizes, |i| internal_entry_fits(self.keys[i].len()), false)
        }.ok_or(BTreeError::NodeOverflow)?;
        let right_keys = self.keys.split_off(mid);
        let right_values = self.values.split_off(mid);
        let promoted = right_keys[0].clone();
        let right = BTreeNode {
            is_leaf: true,
            keys: right_keys,
            values: right_values,
            children: Vec::new(),
            // A split half is stamped by whoever writes it, like any new node.
            identity: self.identity,
        };
        Ok((right, promoted))
    }

    /// Split an internal node at the midpoint.
    /// Returns (right_node, promoted_key).
    /// `self` becomes the left half. The promoted key is removed from both halves.
    ///
    /// Midpoint when both halves fit, else by bytes (see split_leaf). With every
    /// key short enough for an internal node (the insert entry check), a
    /// byte-balanced split point always exists.
    pub fn split_internal(&mut self) -> Result<(BTreeNode, Vec<u8>), BTreeError> {
        let mid = {
            let sizes: Vec<usize> = self.keys.iter().map(|k| 2 + k.len() + 8).collect();
            pick_split(&sizes, |_| true, true)
        }.ok_or(BTreeError::NodeOverflow)?;
        let promoted = self.keys[mid].clone();

        // Right gets keys after mid, and children after mid
        let right_keys = self.keys.split_off(mid + 1);
        let right_children = self.children.split_off(mid + 1);
        // Remove the promoted key from self
        self.keys.pop();

        let right = BTreeNode {
            is_leaf: false,
            keys: right_keys,
            values: Vec::new(),
            children: right_children,
            identity: self.identity,
        };
        Ok((right, promoted))
    }
}

/// Room for entries in a node (what a V2 node has left after its header).
const ENTRY_CAPACITY: usize = SPLIT_LIMIT - HEADER_SIZE;

/// Whether a key of `klen` bytes fits an internal node on its own: leftmost
/// child (8) plus one entry (2 + key + 8).
fn internal_entry_fits(klen: usize) -> bool {
    8 + 2 + klen + 8 <= ENTRY_CAPACITY
}

/// Whether one leaf entry fits a node on its own. Checked before an insert
/// touches anything (t-2148 H1). Whether its key can be promoted is split_leaf's
/// concern: it only picks split points whose promoted key fits.
pub(crate) fn entry_fits(key: &[u8], value: &[u8]) -> bool {
    4 + key.len() + value.len() <= ENTRY_CAPACITY
}

/// Choose where to split a node whose entries have these `sizes`.
///
/// Leaf (`internal == false`): entries `[..i]` go left, `[i..]` right.
/// Internal: entry `i` is promoted, `[..i]` left, `[i+1..]` right, and each
/// half also carries a child pointer (8). `promotable(i)` vetoes a point.
/// The count midpoint wins when it fits; otherwise the fitting point with the
/// smaller larger half; None if nothing fits.
fn pick_split(sizes: &[usize], promotable: impl Fn(usize) -> bool, internal: bool) -> Option<usize> {
    let n = sizes.len();
    let total: usize = sizes.iter().sum();
    let extra = if internal { 8 } else { 0 };
    let halves = |i: usize, left: usize| {
        let right = total - left - if internal { sizes[i] } else { 0 };
        (left + extra, right + extra)
    };
    let fits = |i: usize, left: usize| {
        let (l, r) = halves(i, left);
        // A leaf keeps at least one entry on each side; an internal node
        // promotes entry i, so any i < n leaves both halves a child.
        i < n && (internal || i > 0) && l <= ENTRY_CAPACITY && r <= ENTRY_CAPACITY
            && promotable(i)
    };
    let mid = n / 2;
    if fits(mid, sizes[..mid].iter().sum()) {
        return Some(mid);
    }
    let mut best: Option<(usize, usize)> = None;
    let mut left = 0;
    for i in 0..n {
        if fits(i, left) {
            let (l, r) = halves(i, left);
            if best.map_or(true, |(_, w)| l.max(r) < w) { best = Some((i, l.max(r))); }
        }
        left += sizes[i];
    }
    best.map(|(i, _)| i)
}

// ── B-tree (disk-backed) ────────────────────────────────────────────

use crate::block::BlockDevice;
use crate::allocator::Allocator;
use crate::bitmap::Bitmap;

/// A disk-backed B-tree using the block allocator for CoW semantics.
///
/// The tree does not cache nodes — each operation reads/writes through
/// the block device. Caching is a future optimization.
pub struct BTree {
    /// Block address of the root node. BLOCK_ADDR_INVALID if empty.
    root: BlockAddress,
    /// When true, write_node always allocates a new block — never in-place.
    /// Required for checkpoint rollback: old physical blocks must survive
    /// so that previous checkpoints can still reference them.
    always_cow: bool,
    /// Blocks made stale by always_cow rewrites. When always_cow is true,
    /// write_node allocates a new block but cannot free the old one immediately
    /// (it may be needed by previous checkpoints). These addresses are collected
    /// here and drained by the owner (e.g., ObjectMap) when it's safe to free them.
    pub stale_blocks: Vec<BlockAddress>,
    /// Whether this tree's nodes are stored in the clear.
    ///
    /// Container metadata has to be readable before anyone has supplied a
    /// passphrase — the mount loads the allocator and enumerates volumes
    /// before it can unlock anything. That is a property of which tree this
    /// is, so the tree carries it and every node it writes inherits it. It
    /// used to be inferred at flush time from whether a key happened to be
    /// installed, which is H22.
    /// Which key this tree's nodes are written under. `KEY_CONTAINER` is the
    /// clear-stored container class; a volume slot means that volume's key.
    ///
    /// A KeyId rather than the old bool because a container can now hold
    /// several independently-keyed volumes, and "which key" stopped being
    /// answerable by one bit. `.plain()` still reads as before at the ~30 call
    /// sites that only ever meant "container".
    key: crate::block::KeyId,
    /// Whether to fall back to the other polarity when a node will not parse.
    /// See `tolerate_legacy_polarity`.
    probe_legacy: bool,
    /// What this tree is, stamped into every node it writes. `Unknown` leaves
    /// nodes unstamped, which is how a tree that has not been told its own kind
    /// keeps producing the pre-trailer format instead of a wrong one.
    node_type: NodeType,
}

impl BTree {
    /// Create a new empty B-tree (no root yet). Normal CoW mode.
    pub fn new() -> Self {
        BTree { root: BLOCK_ADDR_INVALID, always_cow: false, stale_blocks: Vec::new(), node_type: NodeType::Unknown, key: crate::block::KEY_VOLUME_DEFAULT, probe_legacy: false }
    }

    /// Create a B-tree with a known root address. Normal CoW mode.
    pub fn with_root(root: BlockAddress) -> Self {
        BTree { root, always_cow: false, stale_blocks: Vec::new(), node_type: NodeType::Unknown, key: crate::block::KEY_VOLUME_DEFAULT, probe_legacy: false }
    }

    /// Create a new empty B-tree with always-CoW mode enabled.
    pub fn new_versioned() -> Self {
        BTree { root: BLOCK_ADDR_INVALID, always_cow: true, stale_blocks: Vec::new(), node_type: NodeType::Unknown, key: crate::block::KEY_VOLUME_DEFAULT, probe_legacy: false }
    }

    /// Create a B-tree with a known root and always-CoW mode enabled.
    pub fn with_root_versioned(root: BlockAddress) -> Self {
        BTree { root, always_cow: true, stale_blocks: Vec::new(), node_type: NodeType::Unknown, key: crate::block::KEY_VOLUME_DEFAULT, probe_legacy: false }
    }

    /// Declare what this tree is, so its nodes carry a type a reader can check.
    /// Chainable so a caller can say it at construction:
    /// `BTree::with_root_versioned(r).typed(NodeType::InodeTree)`.
    pub fn typed(mut self, node_type: NodeType) -> Self {
        self.node_type = node_type;
        self
    }

    /// Declare this tree's nodes as container metadata, stored in the clear.
    pub fn plain(mut self) -> Self {
        self.key = crate::block::KEY_CONTAINER;
        self
    }

    /// Bind this tree to a specific volume's key slot.
    pub fn keyed(mut self, key: crate::block::KeyId) -> Self {
        self.key = key;
        self
    }

    /// Rebind an existing tree in place — for a volume told its slot after its
    /// tree was already built (the mount learns the slot only after the
    /// catalog is read).
    pub fn set_key_id(&mut self, key: crate::block::KeyId) {
        self.key = key;
    }

    /// The slot this tree's nodes are written under.
    pub fn key_id(&self) -> crate::block::KeyId {
        self.key
    }

    /// Tolerate nodes written in the other polarity by an older build.
    ///
    /// The single piece of legacy tolerance in this design, and it exists for
    /// exactly one structure: the snapshot catalog, whose on-disk polarity
    /// depends on which tool created the image — a mount held the key when it
    /// wrote one, an offline command did not. Everything else was written the
    /// same way by every version.
    ///
    /// Ordered, never ambiguous: the declared class is always tried first, so
    /// two readers cannot reach different answers about the same block. A
    /// false accept would need a wrong-polarity buffer to pass both the magic
    /// and Fletcher-64. Writes are unconditionally in the declared class, so a
    /// catalog heals itself at the next mutation and this can be deleted once
    /// no image predates the fix.
    pub fn tolerate_legacy_polarity(mut self) -> Self {
        self.probe_legacy = true;
        self
    }

    /// True if this tree's nodes are stored in the clear.
    pub fn is_plain(&self) -> bool {
        self.key == crate::block::KEY_CONTAINER
    }

    /// The two class-aware I/O primitives every node read and write goes
    /// through, so the class is decided in one place instead of ten.
    fn rd(&self, dev: &BlockDevice, addr: BlockAddress, buf: &mut Block) -> Result<(), BlockError> {
        dev.read_block_keyed(addr, buf, self.key)
    }

    fn wr(&self, dev: &BlockDevice, addr: BlockAddress, buf: &Block) -> Result<(), BlockError> {
        dev.write_block_keyed(addr, buf, self.key)
    }

    /// What this tree stamps its nodes as.
    pub fn node_type(&self) -> NodeType {
        self.node_type
    }

    /// Current root address.
    pub fn root(&self) -> BlockAddress {
        self.root
    }

    /// Is the tree empty?
    pub fn is_empty(&self) -> bool {
        self.root == BLOCK_ADDR_INVALID
    }

    /// Read a node from disk with CRC32 verification.
    fn read_node(&self, dev: &BlockDevice, addr: BlockAddress) -> Result<BTreeNode, BTreeError> {
        let mut buf = zero_block();
        self.rd(dev, addr, &mut buf)?;
        self.parse_node(dev, addr, &buf)
    }

    /// Parse a node, falling back to the other polarity only where that has
    /// been asked for. Returns the FIRST error, so a tree that is simply
    /// damaged still reports what is wrong with it rather than what the
    /// fallback thought.
    fn parse_node(&self, dev: &BlockDevice, addr: BlockAddress, buf: &Block)
        -> Result<BTreeNode, BTreeError>
    {
        let first = match BTreeNode::from_block(buf, addr) {
            Ok(node) => return Ok(node),
            Err(e) => e,
        };
        if !(self.probe_legacy && self.is_plain() && dev.is_encrypted()) {
            return Err(first);
        }
        let mut alt = zero_block();
        dev.read_block_decrypted_uncached(addr, &mut alt)?;
        BTreeNode::from_block(&alt, addr).map_err(|_| first)
    }

    /// Write a node to a block. If the block is shared (refcount > 1),
    /// allocates a new block (CoW). Returns the address where the node was written.
    /// Stamp a node with who it is and which transaction is writing it.
    ///
    /// `oid` is the tree's own notion of the node's identity: its block address
    /// for a physical tree, its object id for an omap-routed one. Returns the
    /// node unchanged when no transaction id is set, which is what keeps a
    /// pre-trailer image writing its old format.
    fn stamp(&self, alloc: &Allocator, oid: u64) -> Option<NodeIdentity> {
        let xid = alloc.transaction_id();
        if xid == 0 || self.node_type == NodeType::Unknown {
            return None;
        }
        Some(NodeIdentity { oid, xid, node_type: self.node_type })
    }

    /// As `stamped`, for the raw trees, which carry their own transaction id.
    fn stamp_raw(&self, ctx: &RawTxn, oid: u64) -> Option<NodeIdentity> {
        if ctx.xid == 0 || self.node_type == NodeType::Unknown {
            return None;
        }
        Some(NodeIdentity { oid, xid: ctx.xid, node_type: self.node_type })
    }

    fn write_node(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        addr: BlockAddress,
        node: &BTreeNode,
    ) -> Result<BlockAddress, BTreeError> {
        let shared = alloc.is_shared(addr).map_err(|e| BTreeError::Format(e.to_string()))?;

        // In-place is only sound for blocks allocated in the current
        // transaction; a node from a committed checkpoint must relocate or a
        // crash-rollback would read the mutated node through the old root.
        if self.always_cow || shared || !alloc.is_txn_block(addr) {
            // CoW: allocate new block, write there (metadata zone preferred).
            let new_addr = alloc.alloc_metadata().map_err(|e| BTreeError::Format(e.to_string()))?;
            // A physical tree identifies a node by where it lives, so the stamp
            // has to wait until the address is decided.
            self.wr(dev, new_addr, &node.to_block_with(self.stamp(alloc, new_addr))?)?;
            if !self.always_cow {
                // Normal CoW: unref old block (may free if rc → 0)
                alloc.unref_block(addr).map_err(|e| BTreeError::Format(e.to_string()))?;
            } else {
                // always_cow: track old block as stale for deferred freeing.
                // The owner (e.g., ObjectMap) drains and frees these when safe.
                self.stale_blocks.push(addr);
            }
            Ok(new_addr)
        } else {
            // Sole owner, no versioning: write in place
            self.wr(dev, addr, &node.to_block_with(self.stamp(alloc, addr))?)?;
            Ok(addr)
        }
    }

    /// Allocate a new block and write a node to it.
    fn alloc_node(
        &self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        node: &BTreeNode,
    ) -> Result<BlockAddress, BTreeError> {
        let addr = alloc.alloc_metadata().map_err(|e| BTreeError::Format(e.to_string()))?;
        self.wr(dev, addr, &node.to_block_with(self.stamp(alloc, addr))?)?;
        Ok(addr)
    }

    /// Search for a key. Returns the value if found.
    pub fn search(&self, dev: &BlockDevice, key: &[u8]) -> Result<Option<Vec<u8>>, BTreeError> {
        if self.is_empty() {
            return Ok(None);
        }

        let mut addr = self.root;
        for depth in 0.. {
            if depth > MAX_BTREE_DEPTH {
                return Err(BTreeError::Format(format!(
                    "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
            }
            let node = self.read_node(dev, addr)?;
            let (idx, found) = node.search_key(key);

            if node.is_leaf {
                return if found {
                    Ok(Some(node.values[idx].clone()))
                } else {
                    Ok(None)
                };
            }

            // Internal node: descend into the appropriate child.
            addr = if found {
                node.children[idx + 1]
            } else {
                node.children[idx]
            };
        }
        unreachable!("descent loop only exits by return")
    }

    /// Levels from the root to a leaf, following leftmost children (a B+ tree
    /// has every leaf at the same depth). Bounded like the walks.
    fn height(&self, dev: &BlockDevice) -> Result<u64, BTreeError> {
        let mut addr = self.root;
        for h in 1..=MAX_BTREE_DEPTH as u64 + 1 {
            let node = self.read_node(dev, addr)?;
            if node.is_leaf { return Ok(h); }
            addr = *node.children.first().ok_or_else(|| BTreeError::Format(
                format!("internal node {} has no children", addr)))?;
        }
        Err(BTreeError::Format(format!("btree depth exceeds {}", MAX_BTREE_DEPTH)))
    }

    /// Insert result from a recursive insert — may bubble up a split.
    /// If a split occurred, returns (new_key, new_right_addr, possibly_new_addr_for_current).
    /// Insert a key-value pair into the tree.
    pub fn insert(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<(), BTreeError> {
        // Refuse an entry no node can hold before touching anything: it used
        // to allocate (and leak) a block, or split a leaf around it (H1).
        if !entry_fits(&key, &value) {
            return Err(BTreeError::NodeOverflow);
        }
        // And room for the worst case before the first write: a split at every
        // level (two nodes each) plus a new root. A split remaps the node's OID
        // to its left half at once, so running out of space for the parent
        // after that dropped the right half (H1, Jim's review).
        if !self.is_empty() {
            let need = 2 * self.height(dev)? + 1;
            alloc.ensure_available_for_free(need)
                .map_err(|e| BTreeError::Format(e.to_string()))?;
        }
        if self.is_empty() {
            let mut leaf = BTreeNode::new_leaf();
            leaf.leaf_insert(key, value);
            self.root = self.alloc_node(dev, alloc, &leaf)?;
            return Ok(());
        }

        let result = self.insert_recursive(dev, alloc, self.root, key, value, 0)?;

        match result {
            InsertResult::Done(new_addr) => {
                self.root = new_addr;
            }
            InsertResult::Split(new_addr, promoted_key, right_addr) => {
                // Root was split — create a new root
                let mut new_root = BTreeNode::new_internal();
                new_root.keys.push(promoted_key);
                new_root.children.push(new_addr);
                new_root.children.push(right_addr);
                self.root = self.alloc_node(dev, alloc, &new_root)?;
            }
        }
        Ok(())
    }

}

/// Result of a recursive insert operation.
enum InsertResult {
    /// Node was updated in place (or CoW'd). Contains the (possibly new) address.
    Done(BlockAddress),
    /// Node was split. Contains (left_addr, promoted_key, right_addr).
    Split(BlockAddress, Vec<u8>, BlockAddress),
}

impl BTree {
    fn insert_recursive(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        addr: BlockAddress,
        key: Vec<u8>,
        value: Vec<u8>,
        depth: u32,
    ) -> Result<InsertResult, BTreeError> {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        let mut node = self.read_node(dev, addr)?;

        if node.is_leaf {
            node.leaf_insert(key, value);

            if node.serialized_size() <= SPLIT_LIMIT {
                let new_addr = self.write_node(dev, alloc, addr, &node)?;
                Ok(InsertResult::Done(new_addr))
            } else {
                // Split needed
                let (right, promoted) = node.split_leaf()?;
                // The new right half first: until the left half is rewritten
                // nothing points at it, so a failure here loses no entry.
                let right_addr = self.alloc_node(dev, alloc, &right)?;
                let left_addr = self.write_node(dev, alloc, addr, &node)?;
                Ok(InsertResult::Split(left_addr, promoted, right_addr))
            }
        } else {
            // Internal node: find child to descend into
            let (idx, found) = node.search_key(&key);
            let child_idx = if found { idx + 1 } else { idx };
            let child_addr = node.children[child_idx];

            let result = self.insert_recursive(dev, alloc, child_addr, key, value, depth + 1)?;

            match result {
                InsertResult::Done(new_child_addr) => {
                    node.children[child_idx] = new_child_addr;
                    let new_addr = self.write_node(dev, alloc, addr, &node)?;
                    Ok(InsertResult::Done(new_addr))
                }
                InsertResult::Split(left_child, promoted, right_child) => {
                    node.children[child_idx] = left_child;
                    // Insert promoted key and right child
                    node.keys.insert(child_idx, promoted);
                    node.children.insert(child_idx + 1, right_child);

                    if node.serialized_size() <= SPLIT_LIMIT {
                        let new_addr = self.write_node(dev, alloc, addr, &node)?;
                        Ok(InsertResult::Done(new_addr))
                    } else {
                        // Split this internal node too
                        let (right, promoted_up) = node.split_internal()?;
                        // The new right half first: until the left half is rewritten
                        // nothing points at it, so a failure here loses no entry.
                        let right_addr = self.alloc_node(dev, alloc, &right)?;
                        let left_addr = self.write_node(dev, alloc, addr, &node)?;
                        Ok(InsertResult::Split(left_addr, promoted_up, right_addr))
                    }
                }
            }
        }
    }

    /// Delete a key from the tree. Returns the old value if found.
    /// For simplicity in this phase, deletion removes from leaves but does NOT
    /// rebalance (merge/redistribute). Underflow handling is deferred to avoid
    /// complexity before the core path is validated.
    pub fn delete(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, BTreeError> {
        if self.is_empty() {
            return Ok(None);
        }

        let (value, new_root) = self.delete_recursive(dev, alloc, self.root, key, 0)?;
        self.root = new_root;

        // If root became empty internal node, collapse
        if self.root != BLOCK_ADDR_INVALID {
            let root_node = self.read_node(dev, self.root)?;
            if !root_node.is_leaf && root_node.keys.is_empty() && root_node.children.len() == 1 {
                let old_root = self.root;
                self.root = root_node.children[0];
                alloc.unref_block(old_root).map_err(|e| BTreeError::Format(e.to_string()))?;
            }
            // Empty leaf root → tree is now empty
            if root_node.is_leaf && root_node.keys.is_empty() {
                alloc.unref_block(self.root).map_err(|e| BTreeError::Format(e.to_string()))?;
                self.root = BLOCK_ADDR_INVALID;
            }
        }

        Ok(value)
    }

    fn delete_recursive(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        addr: BlockAddress,
        key: &[u8],
        depth: u32,
    ) -> Result<(Option<Vec<u8>>, BlockAddress), BTreeError> {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        let mut node = self.read_node(dev, addr)?;

        if node.is_leaf {
            let value = node.leaf_remove(key);
            let new_addr = self.write_node(dev, alloc, addr, &node)?;
            Ok((value, new_addr))
        } else {
            let (idx, found) = node.search_key(key);
            let child_idx = if found { idx + 1 } else { idx };
            let child_addr = node.children[child_idx];

            let (value, new_child_addr) = self.delete_recursive(dev, alloc, child_addr, key, depth + 1)?;
            node.children[child_idx] = new_child_addr;
            let new_addr = self.write_node(dev, alloc, addr, &node)?;
            Ok((value, new_addr))
        }
    }

    /// Iterate over all key-value pairs in sorted order.
    /// Calls the provided function for each pair. Stops if it returns false.
    pub fn for_each<F>(
        &self,
        dev: &BlockDevice,
        mut func: F,
    ) -> Result<(), BTreeError>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        if self.is_empty() {
            return Ok(());
        }
        self.for_each_recursive(dev, self.root, &mut func, 0, &mut std::collections::HashSet::new())?;
        Ok(())
    }

    fn for_each_recursive<F>(
        &self,
        dev: &BlockDevice,
        addr: BlockAddress,
        func: &mut F,
        depth: u32,
        visited: &mut std::collections::HashSet<u64>,
    ) -> Result<bool, BTreeError>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        // A tree reaches each node once. The depth cap alone does not stop a
        // DAG whose nodes all point at the same child: 16 children per level
        // over 40 levels is 16^40 visits (t-2148 #8).
        if !visited.insert(addr) {
            return Err(BTreeError::Format(format!(
                "btree node {} reached twice — shared or cyclic child pointers", addr)));
        }
        let node = self.read_node(dev, addr)?;

        if node.is_leaf {
            for i in 0..node.keys.len() {
                if !func(&node.keys[i], &node.values[i]) {
                    return Ok(false);
                }
            }
        } else {
            // Internal node keys are routing separators only (B+ tree).
            // All data lives in leaves — do NOT call func on internal keys.
            for child in &node.children {
                if !self.for_each_recursive(dev, *child, func, depth + 1, visited)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Walk the entire tree collecting all node block addresses and leaf entries.
    ///
    /// `node_blocks`: every B-tree node address (internal + leaf) is pushed here.
    /// `leaf_func`: called for each leaf key-value pair.
    ///
    /// Used by crash recovery to build the reachable block set.
    pub fn walk_all<F>(
        &self,
        dev: &BlockDevice,
        node_blocks: &mut Vec<BlockAddress>,
        mut leaf_func: F,
    ) -> Result<(), BTreeError>
    where
        F: FnMut(&[u8], &[u8]) -> Result<(), BTreeError>,
    {
        if self.is_empty() {
            return Ok(());
        }
        self.walk_all_recursive(dev, self.root, node_blocks, &mut leaf_func, 0, &mut std::collections::HashSet::new())
    }

    fn walk_all_recursive<F>(
        &self,
        dev: &BlockDevice,
        addr: BlockAddress,
        node_blocks: &mut Vec<BlockAddress>,
        leaf_func: &mut F,
        depth: u32,
        visited: &mut std::collections::HashSet<u64>,
    ) -> Result<(), BTreeError>
    where
        F: FnMut(&[u8], &[u8]) -> Result<(), BTreeError>,
    {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        // A tree reaches each node once. The depth cap alone does not stop a
        // DAG whose nodes all point at the same child: 16 children per level
        // over 40 levels is 16^40 visits (t-2148 #8).
        if !visited.insert(addr) {
            return Err(BTreeError::Format(format!(
                "btree node {} reached twice — shared or cyclic child pointers", addr)));
        }
        node_blocks.push(addr);
        let node = self.read_node(dev, addr)?;
        node.validate_ordering(addr)?;

        if node.is_leaf {
            for i in 0..node.keys.len() {
                leaf_func(&node.keys[i], &node.values[i])?;
            }
        } else {
            for child in &node.children {
                self.walk_all_recursive(dev, *child, node_blocks, leaf_func, depth + 1, visited)?;
            }
        }
        Ok(())
    }
}

// ── Omap-aware B-tree operations ─────────────────────────────────────
//
// These methods resolve node addresses through the Object Map (OID → physical).
// Used by "virtual" trees (inode tree, directory trees) where every node mutation
// must allocate a new physical block so old blocks survive for checkpoint rollback.
//
// The omap's OWN internal B-tree uses the standard physical methods above.
// No circular dependency: omap tree is Physical, payload trees are Virtual.

impl BTree {
    /// Read a node by resolving its OID through the omap.
    fn read_node_omap(
        &self,
        dev: &BlockDevice,
        oid: u64,
        omap: &ObjectMap,
    ) -> Result<BTreeNode, BTreeError> {
        self.resolve_and_read(dev, oid, omap).map(|(_, node)| node)
    }

    /// Resolve an OID and read the node there, checking it is the node that OID
    /// names and the generation the object map records. Returns the physical
    /// address alongside, because the walkers need it for their block lists.
    fn resolve_and_read(
        &self,
        dev: &BlockDevice,
        oid: u64,
        omap: &ObjectMap,
    ) -> Result<(BlockAddress, BTreeNode), BTreeError> {
        let (phys, expected_xid) = omap.lookup_versioned(dev, oid)
            .map_err(|e| BTreeError::Format(format!("omap resolve OID {}: {}", oid, e)))?;
        let node = self.read_node(dev, phys)?;

        // The block checksummed correctly, so these bytes are the bytes that
        // were written. That says nothing about *which* write they came from:
        // copy-on-write keeps the OID and moves the block, so two generations
        // of one node are identical in kind and an older one placed over the
        // current one loses data with every checksum still passing.
        //
        // The object map remembers which transaction last wrote each OID. A
        // node that disagrees is not this node.
        if let Some(id) = node.identity {
            if expected_xid != 0 && id.xid != expected_xid {
                return Err(BTreeError::StaleNode {
                    addr: phys, oid, expected: expected_xid, found: id.xid,
                });
            }
            if id.oid != oid {
                return Err(BTreeError::MisdirectedNode {
                    addr: phys, expected: oid, found: id.oid,
                });
            }
        }
        Ok((phys, node))
    }

    /// Write a node via omap: always allocate new physical block, update mapping.
    /// Returns the SAME OID (stable identity — only physical mapping changes).
    fn write_node_omap(
        &self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        oid: u64,
        node: &BTreeNode,
        omap: &mut ObjectMap,
    ) -> Result<u64, BTreeError> {
        // An omap-routed tree identifies a node by its OID, not its address:
        // the address changes on every copy-on-write while the OID is the
        // stable name the parent points at. Stamping the OID is what lets a
        // reader tell "this is the node I asked for" from "this is a valid node
        // that happens to live here".
        let new_phys = alloc.alloc_metadata().map_err(|e| BTreeError::Format(e.to_string()))?;
        self.wr(dev, new_phys, &node.to_block_with(self.stamp(alloc, oid))?)?;
        // Update omap: OID now points to new physical block.
        // omap.update() automatically registers old_phys as stale;
        // it will be freed when omap.flush() is called.
        let _old_phys = omap.update(dev, alloc, oid, new_phys)
            .map_err(|e| BTreeError::Format(format!("omap update OID {}: {}", oid, e)))?;
        Ok(oid)
    }

    /// Allocate a new node: physical block + new OID via omap.
    /// Returns the newly allocated OID.
    fn alloc_node_omap(
        &self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        node: &BTreeNode,
        omap: &mut ObjectMap,
    ) -> Result<u64, BTreeError> {
        // The OID does not exist until alloc_oid hands one out, so the block is
        // written twice: once to claim an address, then stamped once its
        // identity is known. Only on node creation, not on every update.
        let phys = alloc.alloc_metadata().map_err(|e| BTreeError::Format(e.to_string()))?;
        self.wr(dev, phys, &node.to_block()?)?;
        let oid = omap.alloc_oid(dev, alloc, phys)
            .map_err(|e| BTreeError::Format(format!("omap alloc_oid: {}", e)))?;
        self.wr(dev, phys, &node.to_block_with(self.stamp(alloc, oid))?)?;
        Ok(oid)
    }

    /// `height` for an omap-routed tree.
    fn height_omap(&self, dev: &BlockDevice, omap: &ObjectMap) -> Result<u64, BTreeError> {
        let mut oid = self.root;
        for h in 1..=MAX_BTREE_DEPTH as u64 + 1 {
            let node = self.read_node_omap(dev, oid, omap)?;
            if node.is_leaf { return Ok(h); }
            oid = *node.children.first().ok_or_else(|| BTreeError::Format(
                format!("internal node OID {} has no children", oid)))?;
        }
        Err(BTreeError::Format(format!("btree depth exceeds {}", MAX_BTREE_DEPTH)))
    }

    /// Search for a key, resolving node addresses through the omap.
    pub fn search_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, BTreeError> {
        if self.is_empty() {
            return Ok(None);
        }
        let mut oid = self.root;
        for depth in 0.. {
            if depth > MAX_BTREE_DEPTH {
                return Err(BTreeError::Format(format!(
                    "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
            }
            let node = self.read_node_omap(dev, oid, omap)?;
            let (idx, found) = node.search_key(key);
            if node.is_leaf {
                return if found {
                    Ok(Some(node.values[idx].clone()))
                } else {
                    Ok(None)
                };
            }
            oid = if found { node.children[idx + 1] } else { node.children[idx] };
        }
        unreachable!("descent loop only exits by return")
    }

    /// Insert a key-value pair, routing all node I/O through the omap.
    pub fn insert_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<(), BTreeError> {
        // Refuse an entry no node can hold before touching anything: it used
        // to allocate (and leak) a block, or split a leaf around it (H1).
        if !entry_fits(&key, &value) {
            return Err(BTreeError::NodeOverflow);
        }
        // And room for the worst case before the first write: a split at every
        // level (two nodes each) plus a new root. A split remaps the node's OID
        // to its left half at once, so running out of space for the parent
        // after that dropped the right half (H1, Jim's review).
        if !self.is_empty() {
            let need = 2 * self.height_omap(dev, omap)? + 1;
            alloc.ensure_available_for_free(need)
                .map_err(|e| BTreeError::Format(e.to_string()))?;
        }
        if self.is_empty() {
            let mut leaf = BTreeNode::new_leaf();
            leaf.leaf_insert(key, value);
            self.root = self.alloc_node_omap(dev, alloc, &leaf, omap)?;
            return Ok(());
        }

        let result = self.insert_recursive_omap(dev, alloc, omap, self.root, key, value, 0)?;
        match result {
            InsertResult::Done(new_oid) => {
                self.root = new_oid;
            }
            InsertResult::Split(left_oid, promoted_key, right_oid) => {
                let mut new_root = BTreeNode::new_internal();
                new_root.keys.push(promoted_key);
                new_root.children.push(left_oid);
                new_root.children.push(right_oid);
                self.root = self.alloc_node_omap(dev, alloc, &new_root, omap)?;
            }
        }
        Ok(())
    }

    fn insert_recursive_omap(
        &self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        oid: u64,
        key: Vec<u8>,
        value: Vec<u8>,
        depth: u32,
    ) -> Result<InsertResult, BTreeError> {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        let mut node = self.read_node_omap(dev, oid, omap)?;

        if node.is_leaf {
            node.leaf_insert(key, value);

            if node.serialized_size() <= SPLIT_LIMIT {
                let new_oid = self.write_node_omap(dev, alloc, oid, &node, omap)?;
                Ok(InsertResult::Done(new_oid))
            } else {
                let (right, promoted) = node.split_leaf()?;
                // The new right half first: until the left half is rewritten
                // nothing points at it, so a failure here loses no entry.
                let right_oid = self.alloc_node_omap(dev, alloc, &right, omap)?;
                let left_oid = self.write_node_omap(dev, alloc, oid, &node, omap)?;
                Ok(InsertResult::Split(left_oid, promoted, right_oid))
            }
        } else {
            let (idx, found) = node.search_key(&key);
            let child_idx = if found { idx + 1 } else { idx };
            let child_oid = node.children[child_idx];

            let result = self.insert_recursive_omap(dev, alloc, omap, child_oid, key, value, depth + 1)?;

            match result {
                InsertResult::Done(new_child_oid) => {
                    node.children[child_idx] = new_child_oid;
                    let new_oid = self.write_node_omap(dev, alloc, oid, &node, omap)?;
                    Ok(InsertResult::Done(new_oid))
                }
                InsertResult::Split(left_child, promoted, right_child) => {
                    node.children[child_idx] = left_child;
                    node.keys.insert(child_idx, promoted);
                    node.children.insert(child_idx + 1, right_child);

                    if node.serialized_size() <= SPLIT_LIMIT {
                        let new_oid = self.write_node_omap(dev, alloc, oid, &node, omap)?;
                        Ok(InsertResult::Done(new_oid))
                    } else {
                        let (right, promoted_up) = node.split_internal()?;
                        // The new right half first: until the left half is rewritten
                        // nothing points at it, so a failure here loses no entry.
                        let right_oid = self.alloc_node_omap(dev, alloc, &right, omap)?;
                        let left_oid = self.write_node_omap(dev, alloc, oid, &node, omap)?;
                        Ok(InsertResult::Split(left_oid, promoted_up, right_oid))
                    }
                }
            }
        }
    }

    /// Delete a key, routing all node I/O through the omap.
    /// Old physical blocks are preserved (not unref'd) for rollback.
    pub fn delete_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, BTreeError> {
        if self.is_empty() {
            return Ok(None);
        }

        let (value, new_root_oid) = self.delete_recursive_omap(dev, alloc, omap, self.root, key, 0)?;
        self.root = new_root_oid;

        // Collapse an empty root — either an internal node down to its only
        // child, or an emptied leaf down to nothing.
        //
        // The old root's OID and its block must be released here. Nothing
        // points at that OID afterwards, but its omap entry still names the
        // block, so fsck counts the block as reachable metadata and the leak
        // is invisible for the life of the image — one block per collapse,
        // forever.
        if self.root != BLOCK_ADDR_INVALID {
            let old_root_oid = self.root;
            let root_node = self.read_node_omap(dev, old_root_oid, omap)?;
            let collapsed_to = if !root_node.is_leaf
                && root_node.keys.is_empty()
                && root_node.children.len() == 1
            {
                Some(root_node.children[0])
            } else if root_node.is_leaf && root_node.keys.is_empty() {
                Some(BLOCK_ADDR_INVALID)
            } else {
                None
            };

            if let Some(new_root) = collapsed_to {
                self.root = new_root;
                // Drop the mapping and queue the block; both land in
                // omap.flush(), i.e. only after the new tree state is durable.
                // Freeing before that point would hand a block the previous
                // checkpoint still reads back to the allocator. unref_block()
                // then picks immediate vs deferred release from the txn set.
                let stale_phys = omap.delete(dev, alloc, old_root_oid)
                    .map_err(|e| BTreeError::Format(
                        format!("omap delete collapsed root OID {}: {}", old_root_oid, e)))?;
                omap.register_stale(stale_phys);
            }
        }

        Ok(value)
    }

    fn delete_recursive_omap(
        &self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        oid: u64,
        key: &[u8],
        depth: u32,
    ) -> Result<(Option<Vec<u8>>, u64), BTreeError> {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        let mut node = self.read_node_omap(dev, oid, omap)?;

        if node.is_leaf {
            let value = node.leaf_remove(key);
            let new_oid = self.write_node_omap(dev, alloc, oid, &node, omap)?;
            Ok((value, new_oid))
        } else {
            let (idx, found) = node.search_key(key);
            let child_idx = if found { idx + 1 } else { idx };
            let child_oid = node.children[child_idx];

            let (value, new_child_oid) = self.delete_recursive_omap(dev, alloc, omap, child_oid, key, depth + 1)?;
            node.children[child_idx] = new_child_oid;
            let new_oid = self.write_node_omap(dev, alloc, oid, &node, omap)?;
            Ok((value, new_oid))
        }
    }

}

/// What a damage-tolerant walk could not read.
///
/// A count rather than a bare flag because "half of one directory" and "one
/// entry" are different situations for the operator, and because it is the
/// only number that says how much of a listing is missing.
#[derive(Debug, Default, Clone)]
pub struct WalkDamage {
    /// Subtrees abandoned because a node would not read: bad checksum, bad
    /// magic, an unresolvable OID, or an address outside the device.
    pub unreadable_nodes: u64,
    /// Nodes whose keys were out of order. Their entries are still harvested —
    /// that node is exactly where the mount's binary-search lookup misses
    /// entries a linear walk still finds — but the tree is not sound.
    pub misordered_nodes: u64,
    /// First failure, for the operator to see rather than a bare count.
    pub first_error: Option<String>,
}

impl WalkDamage {
    pub fn is_clean(&self) -> bool {
        self.unreadable_nodes == 0 && self.misordered_nodes == 0
    }

    fn note(&mut self, msg: String) {
        self.unreadable_nodes += 1;
        if self.first_error.is_none() {
            self.first_error = Some(msg);
        }
    }
}

impl BTree {
    /// Visit every entry this tree can still produce, skipping what it cannot.
    ///
    /// The ordinary walks propagate the first node error, which on a damaged
    /// tree throws away every sibling ordered after it: one torn leaf out of
    /// five made `readdir` return EIO and list nothing, while the entries in
    /// the four intact leaves were still perfectly readable — and still
    /// reachable by name, since a lookup descends one path and never touches
    /// the torn node. That is the worst shape the failure can take, because
    /// the files are all there and nothing can enumerate them.
    ///
    /// Iterative with an explicit stack and a visited set. The depth cap bounds
    /// height, not work: a child pointing back at an ancestor would otherwise
    /// cost an exponential number of visits, and a recovery tool that hangs on
    /// the operator's damaged image is no better than one that fails.
    pub fn for_each_tolerant_with_omap<F>(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        mut func: F,
    ) -> WalkDamage
    where
        F: FnMut(&[u8], &[u8]),
    {
        let mut damage = WalkDamage::default();
        if self.is_empty() {
            return damage;
        }

        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut stack: Vec<(u64, u32)> = vec![(self.root, 0)];

        while let Some((oid, depth)) = stack.pop() {
            if depth > MAX_BTREE_DEPTH {
                damage.note(format!("depth exceeds {} at OID {}", MAX_BTREE_DEPTH, oid));
                continue;
            }
            if oid == 0 || oid == BLOCK_ADDR_INVALID || !seen.insert(oid) {
                continue;
            }
            let phys = match omap.lookup(dev, oid) {
                Ok(p) => p,
                Err(e) => { damage.note(format!("omap resolve OID {}: {}", oid, e)); continue }
            };
            let node = match self.read_node(dev, phys) {
                Ok(n) => n,
                Err(e) => { damage.note(format!("node at block {}: {}", phys, e)); continue }
            };
            if node.validate_ordering(phys).is_err() {
                damage.misordered_nodes += 1;
            }
            if node.is_leaf {
                for i in 0..node.keys.len() {
                    func(&node.keys[i], &node.values[i]);
                }
            } else {
                // Reversed onto the LIFO stack, so the first child is
                // visited first: a directory lists in key order (t-2153).
                for child in node.children.iter().rev() {
                    stack.push((*child, depth + 1));
                }
            }
        }
        damage
    }

    /// Iterate all key-value pairs, resolving addresses through the omap.
    pub fn for_each_with_omap<F>(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        mut func: F,
    ) -> Result<(), BTreeError>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        if self.is_empty() {
            return Ok(());
        }
        self.for_each_recursive_omap(dev, omap, self.root, &mut func, 0, &mut std::collections::HashSet::new())?;
        Ok(())
    }

    fn for_each_recursive_omap<F>(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        oid: u64,
        func: &mut F,
        depth: u32,
        visited: &mut std::collections::HashSet<u64>,
    ) -> Result<bool, BTreeError>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        // A tree reaches each node once. The depth cap alone does not stop a
        // DAG whose nodes all point at the same child: 16 children per level
        // over 40 levels is 16^40 visits (t-2148 #8).
        if !visited.insert(oid) {
            return Err(BTreeError::Format(format!(
                "btree node OID {} reached twice — shared or cyclic child pointers", oid)));
        }
        let node = self.read_node_omap(dev, oid, omap)?;

        if node.is_leaf {
            for i in 0..node.keys.len() {
                if !func(&node.keys[i], &node.values[i]) {
                    return Ok(false);
                }
            }
        } else {
            for child in &node.children {
                if !self.for_each_recursive_omap(dev, omap, *child, func, depth + 1, visited)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Walk all nodes, resolving through omap. Collects PHYSICAL addresses
    /// (for fsck/orphan recovery) and calls leaf_func for each entry.
    pub fn walk_all_with_omap<F>(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        node_blocks: &mut Vec<BlockAddress>,
        mut leaf_func: F,
    ) -> Result<(), BTreeError>
    where
        F: FnMut(&[u8], &[u8]) -> Result<(), BTreeError>,
    {
        if self.is_empty() {
            return Ok(());
        }
        self.walk_all_recursive_omap(dev, omap, self.root, node_blocks, &mut leaf_func, 0, &mut std::collections::HashSet::new())
    }

    fn walk_all_recursive_omap<F>(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        oid: u64,
        node_blocks: &mut Vec<BlockAddress>,
        leaf_func: &mut F,
        depth: u32,
        visited: &mut std::collections::HashSet<u64>,
    ) -> Result<(), BTreeError>
    where
        F: FnMut(&[u8], &[u8]) -> Result<(), BTreeError>,
    {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        // A tree reaches each node once. The depth cap alone does not stop a
        // DAG whose nodes all point at the same child: 16 children per level
        // over 40 levels is 16^40 visits (t-2148 #8).
        if !visited.insert(oid) {
            return Err(BTreeError::Format(format!(
                "btree node OID {} reached twice — shared or cyclic child pointers", oid)));
        }
        // Through resolve_and_read, so a walk sees the same staleness and
        // misdirection checks a lookup does. fsck walks; if the walk skipped
        // them, fsck would keep calling a substituted node clean.
        let (phys, node) = self.resolve_and_read(dev, oid, omap)?;
        node_blocks.push(phys);
        node.validate_ordering(phys)?;

        if node.is_leaf {
            for i in 0..node.keys.len() {
                leaf_func(&node.keys[i], &node.values[i])?;
            }
        } else {
            for child in &node.children {
                self.walk_all_recursive_omap(dev, omap, *child, node_blocks, leaf_func, depth + 1, visited)?;
            }
        }
        Ok(())
    }
}

// ── Raw B-tree operations (bitmap-only node allocation) ─────────────
//
// These methods are used by the Allocator during `flush()` to persist
// refcount entries to the on-disk RefcountBTree. They use `Bitmap`
// directly for node allocation/freeing, avoiding the circular dependency
// where Allocator.flush() → BTree.insert() → Allocator.alloc().
//

// ── Raw transactional context ───────────────────────────────────────

/// Allocation context for the raw B-tree paths (refcount and checksum trees
/// inside `Allocator::flush`). Talks to the bitmap directly — these trees
/// cannot go through the Allocator's refcount machinery (circular dependency)
/// — but keeps the transactional discipline:
///
/// - nodes allocated here join the txn set (in-place writable until commit),
/// - nodes from a committed checkpoint are never overwritten: they relocate
///   and the old address joins the deferred-free list, released only after
///   the next commit is durable. The previous checkpoint's tree stays intact
///   under its old root for crash rollback.
pub struct RawTxn<'a> {
    pub bitmap: &'a mut Bitmap,
    pub txn_blocks: &'a mut std::collections::HashSet<BlockAddress>,
    pub deferred_free: &'a mut Vec<BlockAddress>,
    /// The transaction stamped into nodes written through this context. The raw
    /// trees cannot reach the allocator — that is the whole point of RawTxn —
    /// so the id is handed in with the rest of the borrowed state.
    pub xid: u64,
}

impl<'a> RawTxn<'a> {
    fn alloc(&mut self) -> Result<BlockAddress, BTreeError> {
        let addr = self.bitmap.alloc().map_err(|e| BTreeError::Format(e.to_string()))?;
        self.txn_blocks.insert(addr);
        Ok(addr)
    }

    fn free(&mut self, addr: BlockAddress) -> Result<(), BTreeError> {
        if self.txn_blocks.remove(&addr) {
            // Allocated this transaction — nothing durable references it.
            self.bitmap.set_free(addr).map_err(|e| BTreeError::Format(e.to_string()))
        } else {
            self.deferred_free.push(addr);
            Ok(())
        }
    }

    fn is_txn(&self, addr: BlockAddress) -> bool {
        self.txn_blocks.contains(&addr)
    }
}

// SAFETY: These methods assume `always_cow = false` and that tree nodes
// are never shared (refcount = 1 always). They perform in-place writes.

impl BTree {
    /// Write a node: in place when it was allocated this transaction,
    /// relocated (CoW) when a committed checkpoint still references it.
    /// Returns the address the node lives at now.
    fn write_node_raw(
        &self,
        dev: &BlockDevice,
        ctx: &mut RawTxn,
        addr: BlockAddress,
        node: &BTreeNode,
    ) -> Result<BlockAddress, BTreeError> {
        // The raw trees are physical: identity is the address.
        if ctx.is_txn(addr) {
            self.wr(dev, addr, &node.to_block_with(self.stamp_raw(ctx, addr))?)?;
            Ok(addr)
        } else {
            let new_addr = ctx.alloc()?;
            self.wr(dev, new_addr, &node.to_block_with(self.stamp_raw(ctx, new_addr))?)?;
            ctx.free(addr)?;
            Ok(new_addr)
        }
    }

    /// Allocate a new block from the bitmap and write a node to it.
    fn alloc_node_raw(
        &self,
        dev: &BlockDevice,
        ctx: &mut RawTxn,
        node: &BTreeNode,
    ) -> Result<BlockAddress, BTreeError> {
        let addr = ctx.alloc()?;
        self.wr(dev, addr, &node.to_block_with(self.stamp_raw(ctx, addr))?)?;
        Ok(addr)
    }

    /// Insert a key-value pair using bitmap-only allocation.
    /// Equivalent to `insert()` but uses `Bitmap` directly for node alloc.
    pub fn insert_raw(
        &mut self,
        dev: &BlockDevice,
        ctx: &mut RawTxn,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<(), BTreeError> {
        // Refuse an entry no node can hold before touching anything: it used
        // to allocate (and leak) a block, or split a leaf around it (H1).
        if !entry_fits(&key, &value) {
            return Err(BTreeError::NodeOverflow);
        }
        if self.is_empty() {
            let mut leaf = BTreeNode::new_leaf();
            leaf.leaf_insert(key, value);
            self.root = self.alloc_node_raw(dev, ctx, &leaf)?;
            return Ok(());
        }

        let result = self.insert_recursive_raw(dev, ctx, self.root, key, value, 0)?;
        match result {
            InsertResult::Done(new_addr) => {
                self.root = new_addr;
            }
            InsertResult::Split(new_addr, promoted_key, right_addr) => {
                let mut new_root = BTreeNode::new_internal();
                new_root.keys.push(promoted_key);
                new_root.children.push(new_addr);
                new_root.children.push(right_addr);
                self.root = self.alloc_node_raw(dev, ctx, &new_root)?;
            }
        }
        Ok(())
    }

    fn insert_recursive_raw(
        &mut self,
        dev: &BlockDevice,
        ctx: &mut RawTxn,
        addr: BlockAddress,
        key: Vec<u8>,
        value: Vec<u8>,
        depth: u32,
    ) -> Result<InsertResult, BTreeError> {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        let mut node = self.read_node(dev, addr)?;

        if node.is_leaf {
            node.leaf_insert(key, value);
            if node.serialized_size() <= SPLIT_LIMIT {
                let new_addr = self.write_node_raw(dev, ctx, addr, &node)?;
                Ok(InsertResult::Done(new_addr))
            } else {
                let (right, promoted) = node.split_leaf()?;
                // The new right half first: until the left half is rewritten
                // nothing points at it, so a failure here loses no entry.
                let right_addr = self.alloc_node_raw(dev, ctx, &right)?;
                let left_addr = self.write_node_raw(dev, ctx, addr, &node)?;
                Ok(InsertResult::Split(left_addr, promoted, right_addr))
            }
        } else {
            let (idx, found) = node.search_key(&key);
            let child_idx = if found { idx + 1 } else { idx };
            let child_addr = node.children[child_idx];

            let result = self.insert_recursive_raw(dev, ctx, child_addr, key, value, depth + 1)?;
            match result {
                InsertResult::Done(new_child_addr) => {
                    if new_child_addr == child_addr {
                        // Child unchanged in place — parent needs no rewrite.
                        return Ok(InsertResult::Done(addr));
                    }
                    node.children[child_idx] = new_child_addr;
                    let new_addr = self.write_node_raw(dev, ctx, addr, &node)?;
                    Ok(InsertResult::Done(new_addr))
                }
                InsertResult::Split(left_child, promoted, right_child) => {
                    node.children[child_idx] = left_child;
                    node.keys.insert(child_idx, promoted);
                    node.children.insert(child_idx + 1, right_child);

                    if node.serialized_size() <= SPLIT_LIMIT {
                        let new_addr = self.write_node_raw(dev, ctx, addr, &node)?;
                        Ok(InsertResult::Done(new_addr))
                    } else {
                        let (right, promoted_up) = node.split_internal()?;
                        // The new right half first: until the left half is rewritten
                        // nothing points at it, so a failure here loses no entry.
                        let right_addr = self.alloc_node_raw(dev, ctx, &right)?;
                        let left_addr = self.write_node_raw(dev, ctx, addr, &node)?;
                        Ok(InsertResult::Split(left_addr, promoted_up, right_addr))
                    }
                }
            }
        }
    }

    /// Delete a key using bitmap-only freeing.
    /// Equivalent to `delete()` but uses `Bitmap` directly for node deallocation.
    pub fn delete_raw(
        &mut self,
        dev: &BlockDevice,
        ctx: &mut RawTxn,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, BTreeError> {
        if self.is_empty() {
            return Ok(None);
        }

        let (value, new_root) = self.delete_recursive_raw(dev, ctx, self.root, key, 0)?;
        self.root = new_root;

        if self.root != BLOCK_ADDR_INVALID {
            let root_node = self.read_node(dev, self.root)?;
            if !root_node.is_leaf && root_node.keys.is_empty() && root_node.children.len() == 1 {
                let old_root = self.root;
                self.root = root_node.children[0];
                ctx.free(old_root)?;
            }
            if root_node.is_leaf && root_node.keys.is_empty() {
                ctx.free(self.root)?;
                self.root = BLOCK_ADDR_INVALID;
            }
        }

        Ok(value)
    }

    fn delete_recursive_raw(
        &mut self,
        dev: &BlockDevice,
        ctx: &mut RawTxn,
        addr: BlockAddress,
        key: &[u8],
        depth: u32,
    ) -> Result<(Option<Vec<u8>>, BlockAddress), BTreeError> {
        if depth > MAX_BTREE_DEPTH {
            return Err(BTreeError::Format(format!(
                "btree depth exceeds {} — cycle in child pointers?", MAX_BTREE_DEPTH)));
        }
        let mut node = self.read_node(dev, addr)?;

        if node.is_leaf {
            let value = node.leaf_remove(key);
            if value.is_none() {
                // Nothing removed — node unchanged, no write, no relocation.
                return Ok((None, addr));
            }
            let new_addr = self.write_node_raw(dev, ctx, addr, &node)?;
            Ok((value, new_addr))
        } else {
            let (idx, found) = node.search_key(key);
            let child_idx = if found { idx + 1 } else { idx };
            let child_addr = node.children[child_idx];

            let (value, new_child_addr) = self.delete_recursive_raw(dev, ctx, child_addr, key, depth + 1)?;
            if new_child_addr == child_addr {
                // Child unchanged (in place or no-op) — parent stays as is.
                return Ok((value, addr));
            }
            node.children[child_idx] = new_child_addr;
            let new_addr = self.write_node_raw(dev, ctx, addr, &node)?;
            Ok((value, new_addr))
        }
    }
}

#[cfg(test)]
#[path = "btree_test.rs"]
mod tests;
