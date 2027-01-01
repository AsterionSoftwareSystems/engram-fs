/// Extended attribute store — per-inode xattr B-tree.
///
/// Each inode (file, directory, or symlink) can have its own xattr B-tree.
/// The B-tree root address is stored in `Inode.xattr_tree_root` (0 = none).
///
/// Key:   attribute name bytes (UTF-8, same sort semantics as directory names)
/// Value: raw attribute value bytes (inline only, max 65536 bytes)
///
/// POSIX setxattr flags:
///   0:             create or replace (upsert)
///   XATTR_CREATE:  fail if attribute already exists
///   XATTR_REPLACE: fail if attribute does NOT exist

use crate::allocator::Allocator;
use crate::block::{BlockAddress, BlockDevice};
use crate::btree::{BTree, BTreeError};
use crate::omap::ObjectMap;

/// Maximum attribute name length (bytes). Matches Linux XATTR_NAME_MAX.
pub const XATTR_NAME_MAX: usize = 255;

/// Maximum attribute value size (bytes). Matches Linux XATTR_SIZE_MAX.
pub const XATTR_VALUE_MAX: usize = 65536;

/// POSIX setxattr flag: fail if attribute already exists.
pub const XATTR_CREATE: u32 = 1;

/// POSIX setxattr flag: fail if attribute does NOT exist.
pub const XATTR_REPLACE: u32 = 2;

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum XattrError {
    /// Attribute with this name already exists (XATTR_CREATE).
    AlreadyExists { name: String },
    /// Attribute not found (XATTR_REPLACE or remove).
    NotFound { name: String },
    /// Name is empty, contains NUL, or exceeds XATTR_NAME_MAX.
    InvalidName(String),
    /// Value exceeds XATTR_VALUE_MAX.
    ValueTooLarge { size: usize },
    /// Underlying B-tree error.
    BTree(BTreeError),
}

impl std::fmt::Display for XattrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            XattrError::AlreadyExists { name } => write!(f, "xattr: '{}' already exists", name),
            XattrError::NotFound { name } => write!(f, "xattr: '{}' not found", name),
            XattrError::InvalidName(s) => write!(f, "xattr: invalid name: {}", s),
            XattrError::ValueTooLarge { size } => {
                write!(f, "xattr: value too large ({} bytes, max {})", size, XATTR_VALUE_MAX)
            }
            XattrError::BTree(e) => write!(f, "xattr: btree: {}", e),
        }
    }
}

impl std::error::Error for XattrError {}

impl From<BTreeError> for XattrError {
    fn from(e: BTreeError) -> Self { XattrError::BTree(e) }
}

// ── XattrStore ──────────────────────────────────────────────────────

/// An extended attribute store backed by a B-tree.
/// The B-tree root address is stored in the inode's xattr_tree_root field.
pub struct XattrStore {
    pub tree: BTree,
}

impl XattrStore {
    /// Create a new empty xattr store (no B-tree root yet).
    pub fn new() -> Self {
        XattrStore { tree: BTree::new() }
    }

    /// Load an xattr store with a known B-tree root.
    pub fn with_root(root: BlockAddress) -> Self {
        XattrStore { tree: BTree::with_root(root) }
    }

    /// Bind this tree to a volume's key slot.
    ///
    /// Volume-class trees default to the single-tenant slot; a volume in a
    /// multi-key container must say which key its nodes belong to, or its
    /// directory entries are written under one key and read under another —
    /// which AES-XTS reports as nothing at all.
    pub fn keyed(mut self, key: crate::block::KeyId) -> Self {
        self.tree = self.tree.keyed(key);
        self
    }

    /// Get the B-tree root address (for storing in inode).
    pub fn root(&self) -> BlockAddress {
        self.tree.root()
    }

    fn validate_name(name: &str) -> Result<(), XattrError> {
        if name.is_empty() {
            return Err(XattrError::InvalidName("name cannot be empty".into()));
        }
        if name.len() > XATTR_NAME_MAX {
            return Err(XattrError::InvalidName(format!(
                "name too long ({} bytes, max {})", name.len(), XATTR_NAME_MAX
            )));
        }
        if name.contains('\0') {
            return Err(XattrError::InvalidName("name contains NUL byte".into()));
        }
        Ok(())
    }

    fn validate_value(value: &[u8]) -> Result<(), XattrError> {
        if value.len() > XATTR_VALUE_MAX {
            return Err(XattrError::ValueTooLarge { size: value.len() });
        }
        Ok(())
    }

    // ── Non-omap operations ─────────────────────────────────────────

    /// Get an extended attribute by name.
    pub fn get(
        &self,
        dev: &BlockDevice,
        name: &str,
    ) -> Result<Option<Vec<u8>>, XattrError> {
        Self::validate_name(name)?;
        let value = self.tree.search(dev, name.as_bytes())?;
        Ok(value)
    }

    /// Set an extended attribute.
    ///
    /// flags: 0 = upsert, XATTR_CREATE = fail if exists, XATTR_REPLACE = fail if missing.
    pub fn set(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        name: &str,
        value: &[u8],
        flags: u32,
    ) -> Result<(), XattrError> {
        Self::validate_name(name)?;
        Self::validate_value(value)?;

        let existing = self.tree.search(dev, name.as_bytes())?;

        if flags == XATTR_CREATE && existing.is_some() {
            return Err(XattrError::AlreadyExists { name: name.to_string() });
        }
        if flags == XATTR_REPLACE && existing.is_none() {
            return Err(XattrError::NotFound { name: name.to_string() });
        }

        // Upsert: delete old if exists, then insert new.
        if existing.is_some() {
            self.tree.delete(dev, alloc, name.as_bytes())?;
        }
        self.tree.insert(dev, alloc, name.as_bytes().to_vec(), value.to_vec())?;
        Ok(())
    }

    /// List all extended attribute names.
    pub fn list(
        &self,
        dev: &BlockDevice,
    ) -> Result<Vec<String>, XattrError> {
        let mut names = Vec::new();
        self.tree.for_each(dev, |k, _v| {
            if let Ok(name) = String::from_utf8(k.to_vec()) {
                names.push(name);
            }
            true
        })?;
        Ok(names)
    }

    /// Remove an extended attribute by name.
    pub fn remove(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        name: &str,
    ) -> Result<(), XattrError> {
        Self::validate_name(name)?;

        let removed = self.tree.delete(dev, alloc, name.as_bytes())?;
        if removed.is_none() {
            return Err(XattrError::NotFound { name: name.to_string() });
        }
        Ok(())
    }

    // ── Omap-aware operations ───────────────────────────────────────

    /// Get an extended attribute by name, resolving through omap.
    pub fn get_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        name: &str,
    ) -> Result<Option<Vec<u8>>, XattrError> {
        Self::validate_name(name)?;
        let value = self.tree.search_with_omap(dev, omap, name.as_bytes())?;
        Ok(value)
    }

    /// Set an extended attribute, resolving through omap.
    pub fn set_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        name: &str,
        value: &[u8],
        flags: u32,
    ) -> Result<(), XattrError> {
        Self::validate_name(name)?;
        Self::validate_value(value)?;

        let existing = self.tree.search_with_omap(dev, omap, name.as_bytes())?;

        if flags == XATTR_CREATE && existing.is_some() {
            return Err(XattrError::AlreadyExists { name: name.to_string() });
        }
        if flags == XATTR_REPLACE && existing.is_none() {
            return Err(XattrError::NotFound { name: name.to_string() });
        }

        if existing.is_some() {
            self.tree.delete_with_omap(dev, alloc, omap, name.as_bytes())?;
        }
        self.tree.insert_with_omap(dev, alloc, omap, name.as_bytes().to_vec(), value.to_vec())?;
        Ok(())
    }

    /// List all extended attribute names, resolving through omap.
    pub fn list_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
    ) -> Result<Vec<String>, XattrError> {
        let mut names = Vec::new();
        self.tree.for_each_with_omap(dev, omap, |k, _v| {
            if let Ok(name) = String::from_utf8(k.to_vec()) {
                names.push(name);
            }
            true
        })?;
        Ok(names)
    }

    /// Remove an extended attribute by name, resolving through omap.
    pub fn remove_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        name: &str,
    ) -> Result<(), XattrError> {
        Self::validate_name(name)?;

        let removed = self.tree.delete_with_omap(dev, alloc, omap, name.as_bytes())?;
        if removed.is_none() {
            return Err(XattrError::NotFound { name: name.to_string() });
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "xattr_test.rs"]
mod tests;
