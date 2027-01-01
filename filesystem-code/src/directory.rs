/// Directory operations — CRUD over directory entries using a B-tree.
///
/// A directory entry maps a name (bytes) to an inode ID.
/// The directory's B-tree stores entries sorted by name.
///
/// Key:   filename bytes
/// Value: DirEntry serialized (inode_id + entry type)

use crate::allocator::Allocator;
use crate::block::{BlockAddress, BlockDevice};
use crate::btree::{BTree, BTreeError};
use crate::inode::{InodeId, InodeType};
use crate::omap::ObjectMap;

// ── Directory Entry ─────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub inode_id: InodeId,
    pub entry_type: InodeType,
    pub name: String,
}

impl DirEntry {
    /// Serialize: inode_id(8) + type(1) = 9 bytes.
    pub fn to_value(&self) -> Vec<u8> {
        let mut buf = vec![0u8; 9];
        buf[0..8].copy_from_slice(&self.inode_id.to_le_bytes());
        buf[8] = self.entry_type as u8;
        buf
    }

    /// Deserialize from B-tree value bytes + key (name).
    pub fn from_kv(name: &[u8], value: &[u8]) -> Result<Self, String> {
        if value.len() < 9 {
            return Err("dir entry too short".into());
        }
        let inode_id = u64::from_le_bytes([
            value[0], value[1], value[2], value[3],
            value[4], value[5], value[6], value[7],
        ]);
        let entry_type = InodeType::from_u8(value[8])
            .ok_or_else(|| "invalid entry type".to_string())?;
        let name = String::from_utf8(name.to_vec())
            .map_err(|e| format!("invalid name: {}", e))?;
        Ok(DirEntry { inode_id, entry_type, name })
    }
}

// ── Errors ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum DirError {
    /// Entry with this name already exists.
    AlreadyExists { name: String },
    /// Entry not found.
    NotFound { name: String },
    /// Name is empty or invalid.
    InvalidName(String),
    /// Underlying B-tree error.
    BTree(BTreeError),
    /// Format error.
    Format(String),
}

impl std::fmt::Display for DirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DirError::AlreadyExists { name } => write!(f, "dir: '{}' already exists", name),
            DirError::NotFound { name } => write!(f, "dir: '{}' not found", name),
            DirError::InvalidName(s) => write!(f, "dir: invalid name: {}", s),
            DirError::BTree(e) => write!(f, "dir: btree: {}", e),
            DirError::Format(s) => write!(f, "dir: format: {}", s),
        }
    }
}

impl std::error::Error for DirError {}

impl From<BTreeError> for DirError {
    fn from(e: BTreeError) -> Self { DirError::BTree(e) }
}

// ── Directory ───────────────────────────────────────────────────────

/// A directory backed by a B-tree.
/// The B-tree root address is stored in the directory's inode.
pub struct Directory {
    pub tree: BTree,
}

impl Directory {
    /// Create a new empty directory (no B-tree root yet).
    pub fn new() -> Self {
        Directory { tree: BTree::new().typed(crate::btree::NodeType::Directory) }
    }

    /// Load a directory with a known B-tree root.
    pub fn with_root(root: BlockAddress) -> Self {
        Directory { tree: BTree::with_root(root).typed(crate::btree::NodeType::Directory) }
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

    fn validate_name(name: &str) -> Result<(), DirError> {
        if name.is_empty() {
            return Err(DirError::InvalidName("name cannot be empty".into()));
        }
        if name.contains('/') || name.contains('\0') {
            return Err(DirError::InvalidName("name contains invalid characters".into()));
        }
        if name == "." || name == ".." {
            return Err(DirError::InvalidName("reserved name".into()));
        }
        Ok(())
    }

    /// Add an entry to the directory.
    pub fn add_entry(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        name: &str,
        inode_id: InodeId,
        entry_type: InodeType,
    ) -> Result<(), DirError> {
        Self::validate_name(name)?;

        // Check if name already exists
        let existing = self.tree.search(dev, name.as_bytes())?;
        if existing.is_some() {
            return Err(DirError::AlreadyExists { name: name.to_string() });
        }

        let entry = DirEntry { inode_id, entry_type, name: name.to_string() };
        self.tree.insert(dev, alloc, name.as_bytes().to_vec(), entry.to_value())?;
        Ok(())
    }

    /// Remove an entry from the directory. Returns the removed entry.
    pub fn remove_entry(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        name: &str,
    ) -> Result<DirEntry, DirError> {
        Self::validate_name(name)?;

        let value = self.tree.delete(dev, alloc, name.as_bytes())?
            .ok_or_else(|| DirError::NotFound { name: name.to_string() })?;

        DirEntry::from_kv(name.as_bytes(), &value)
            .map_err(|e| DirError::Format(e))
    }

    /// Look up an entry by name.
    pub fn lookup(
        &self,
        dev: &BlockDevice,
        name: &str,
    ) -> Result<Option<DirEntry>, DirError> {
        let value = self.tree.search(dev, name.as_bytes())?;
        match value {
            None => Ok(None),
            Some(v) => {
                let entry = DirEntry::from_kv(name.as_bytes(), &v)
                    .map_err(|e| DirError::Format(e))?;
                Ok(Some(entry))
            }
        }
    }

    /// List all entries in the directory (sorted by name).
    pub fn list_entries(&self, dev: &BlockDevice) -> Result<Vec<DirEntry>, DirError> {
        let mut entries = Vec::new();
        self.tree.for_each(dev, |k, v| {
            if let Ok(entry) = DirEntry::from_kv(k, v) {
                entries.push(entry);
            }
            true
        })?;
        Ok(entries)
    }

    /// Rename an entry within this directory.
    ///
    /// Atomic: if the new name already exists, fails without modifying anything.
    /// If the insert succeeds but the old entry removal fails, the insert is
    /// rolled back (best-effort — the old entry is restored).
    pub fn rename_entry(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        old_name: &str,
        new_name: &str,
    ) -> Result<DirEntry, DirError> {
        Self::validate_name(old_name)?;
        Self::validate_name(new_name)?;

        if old_name == new_name {
            // No-op rename: just return the existing entry.
            return self.lookup(dev, old_name)?
                .ok_or_else(|| DirError::NotFound { name: old_name.to_string() });
        }

        // Check target doesn't exist.
        if self.tree.search(dev, new_name.as_bytes())?.is_some() {
            return Err(DirError::AlreadyExists { name: new_name.to_string() });
        }

        // Look up old entry.
        let old_value = self.tree.search(dev, old_name.as_bytes())?
            .ok_or_else(|| DirError::NotFound { name: old_name.to_string() })?;
        let entry = DirEntry::from_kv(old_name.as_bytes(), &old_value)
            .map_err(|e| DirError::Format(e))?;

        // Insert under new name first (safer order: duplicate is recoverable,
        // missing entry is not).
        self.tree.insert(dev, alloc, new_name.as_bytes().to_vec(), old_value.clone())?;

        // Remove old name. If this fails, roll back the insert.
        if let Err(e) = self.tree.delete(dev, alloc, old_name.as_bytes()) {
            // Best-effort rollback: remove the new entry.
            let _ = self.tree.delete(dev, alloc, new_name.as_bytes());
            return Err(e.into());
        }

        Ok(DirEntry {
            inode_id: entry.inode_id,
            entry_type: entry.entry_type,
            name: new_name.to_string(),
        })
    }

    /// Check if the directory is empty.
    pub fn is_empty(&self, dev: &BlockDevice) -> Result<bool, DirError> {
        Ok(self.tree.is_empty() || self.list_entries(dev)?.is_empty())
    }
}

// ── Omap-aware Directory operations ──────────────────────────────────
//
// These methods route all B-tree I/O through the Object Map, so every node
// mutation allocates a new physical block (old blocks survive for rollback).

impl Directory {
    /// Add an entry, resolving B-tree nodes through the omap.
    pub fn add_entry_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        name: &str,
        inode_id: InodeId,
        entry_type: InodeType,
    ) -> Result<(), DirError> {
        Self::validate_name(name)?;

        let existing = self.tree.search_with_omap(dev, omap, name.as_bytes())?;
        if existing.is_some() {
            return Err(DirError::AlreadyExists { name: name.to_string() });
        }

        let entry = DirEntry { inode_id, entry_type, name: name.to_string() };
        self.tree.insert_with_omap(dev, alloc, omap, name.as_bytes().to_vec(), entry.to_value())?;
        Ok(())
    }

    /// Remove an entry, resolving B-tree nodes through the omap.
    pub fn remove_entry_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        name: &str,
    ) -> Result<DirEntry, DirError> {
        Self::validate_name(name)?;

        let value = self.tree.delete_with_omap(dev, alloc, omap, name.as_bytes())?
            .ok_or_else(|| DirError::NotFound { name: name.to_string() })?;

        DirEntry::from_kv(name.as_bytes(), &value)
            .map_err(|e| DirError::Format(e))
    }

    /// Look up an entry by name, resolving through omap.
    pub fn lookup_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
        name: &str,
    ) -> Result<Option<DirEntry>, DirError> {
        let value = self.tree.search_with_omap(dev, omap, name.as_bytes())?;
        match value {
            None => Ok(None),
            Some(v) => {
                let entry = DirEntry::from_kv(name.as_bytes(), &v)
                    .map_err(|e| DirError::Format(e))?;
                Ok(Some(entry))
            }
        }
    }

    /// List all entries, resolving through omap.
    pub fn list_entries_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
    ) -> Result<Vec<DirEntry>, DirError> {
        let mut entries = Vec::new();
        self.tree.for_each_with_omap(dev, omap, |k, v| {
            if let Ok(entry) = DirEntry::from_kv(k, v) {
                entries.push(entry);
            }
            true
        })?;
        Ok(entries)
    }

    /// List what this directory can still produce, plus what it could not.
    ///
    /// One torn leaf out of five made the ordinary listing return EIO and show
    /// nothing, while the entries in the intact leaves were still readable and
    /// the files still openable by name. Returning the survivors is strictly
    /// better than returning nothing: it is what `ls`, `cp -r` and every backup
    /// tool need in order to find anything at all.
    pub fn list_entries_tolerant_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
    ) -> (Vec<DirEntry>, crate::btree::WalkDamage) {
        let mut entries = Vec::new();
        let damage = self.tree.for_each_tolerant_with_omap(dev, omap, |k, v| {
            if let Ok(entry) = DirEntry::from_kv(k, v) {
                entries.push(entry);
            }
        });
        (entries, damage)
    }

    /// Rename an entry, resolving through omap.
    pub fn rename_entry_with_omap(
        &mut self,
        dev: &BlockDevice,
        alloc: &mut Allocator,
        omap: &mut ObjectMap,
        old_name: &str,
        new_name: &str,
    ) -> Result<DirEntry, DirError> {
        Self::validate_name(old_name)?;
        Self::validate_name(new_name)?;

        if old_name == new_name {
            return self.lookup_with_omap(dev, omap, old_name)?
                .ok_or_else(|| DirError::NotFound { name: old_name.to_string() });
        }

        if self.tree.search_with_omap(dev, omap, new_name.as_bytes())?.is_some() {
            return Err(DirError::AlreadyExists { name: new_name.to_string() });
        }

        let old_value = self.tree.search_with_omap(dev, omap, old_name.as_bytes())?
            .ok_or_else(|| DirError::NotFound { name: old_name.to_string() })?;
        let entry = DirEntry::from_kv(old_name.as_bytes(), &old_value)
            .map_err(|e| DirError::Format(e))?;

        self.tree.insert_with_omap(dev, alloc, omap, new_name.as_bytes().to_vec(), old_value.clone())?;

        if let Err(e) = self.tree.delete_with_omap(dev, alloc, omap, old_name.as_bytes()) {
            let _ = self.tree.delete_with_omap(dev, alloc, omap, new_name.as_bytes());
            return Err(e.into());
        }

        Ok(DirEntry {
            inode_id: entry.inode_id,
            entry_type: entry.entry_type,
            name: new_name.to_string(),
        })
    }

    /// Check if directory is empty, resolving through omap.
    pub fn is_empty_with_omap(
        &self,
        dev: &BlockDevice,
        omap: &ObjectMap,
    ) -> Result<bool, DirError> {
        Ok(self.tree.is_empty() || self.list_entries_with_omap(dev, omap)?.is_empty())
    }
}

#[cfg(test)]
#[path = "directory_test.rs"]
mod tests;
