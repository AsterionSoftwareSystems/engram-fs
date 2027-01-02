//! Put the namespace back together after a directory tree is damaged.
//!
//! A directory entry is nine bytes — a child inode id and a type — with no
//! parent id in it, and an inode carries no parent pointer. The only thing
//! binding an entry to its directory is which tree it was found in. So when a
//! directory's B-tree loses a node, the **names** in that node are gone for
//! good; nothing on the disk records them. What survives untouched is the
//! inodes themselves and every block of their data.
//!
//! This module recovers what is recoverable. It rebuilds each damaged directory
//! from the entries that still read, so the directory becomes usable again
//! instead of carrying a hole that every future operation descends into, and it
//! links every inode that no path reaches into `/lost+found` under a synthetic
//! name. The file comes back with its contents, its size, its permissions and
//! its timestamps; only what it was called is lost.
//!
//! This is the in-image counterpart to `crate::rescue`, which does the same
//! reconstruction from outside for an image that will not open at all.

use std::collections::{HashMap, HashSet};

use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::btree::{BTree, WalkDamage};
use crate::directory::DirEntry;
use crate::inode::{Inode, InodeId, InodeType, ROOT_INODE};
use crate::omap::ObjectMap;
use crate::volume::{Volume, VolumeRecord};

/// Where recovered inodes are linked. The name matches the convention every
/// operator already knows from fsck on other filesystems.
pub const LOST_FOUND: &str = "lost+found";

#[derive(Debug, Default)]
pub struct RelinkReport {
    /// Directories whose tree was replaced with the entries that still read.
    pub dirs_rebuilt: u64,
    /// Entries carried across into the rebuilt directories.
    pub entries_recovered: u64,
    /// Inodes linked into `/lost+found` because no path reached them.
    pub inodes_relinked: u64,
    /// Reasons this could not do more. Empty is the good case.
    pub notes: Vec<String>,
}

impl RelinkReport {
    pub fn is_empty(&self) -> bool {
        self.dirs_rebuilt == 0 && self.inodes_relinked == 0
    }
}

impl std::fmt::Display for RelinkReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Directories rebuilt:     {}", self.dirs_rebuilt)?;
        writeln!(f, "Entries preserved:       {}", self.entries_recovered)?;
        writeln!(f, "Inodes into lost+found:  {}", self.inodes_relinked)?;
        for n in &self.notes {
            writeln!(f, "  note: {}", n)?;
        }
        Ok(())
    }
}

/// What a read-only pass over one volume found. Nothing here has been written.
pub struct Survey {
    /// Every inode the inode tree still yields.
    inodes: HashMap<InodeId, InodeType>,
    /// Directories whose tree could not be walked in full, with the entries
    /// that survived. Rebuilding one costs nothing that was not already lost.
    damaged: Vec<(InodeId, Vec<DirEntry>)>,
    /// Every inode some surviving directory entry points at.
    referenced: HashSet<InodeId>,
    /// True when the inode tree itself could not be read in full, in which case
    /// the orphan set is a guess and must not be acted on.
    inode_tree_damaged: bool,
    pub notes: Vec<String>,
}

impl Survey {
    /// Inodes no surviving entry names, so no path reaches them.
    ///
    /// Only the top of each orphaned subtree is returned: linking an orphaned
    /// directory brings its children back with it, and linking those children
    /// separately would give one file two homes.
    pub fn orphan_roots(&self) -> Vec<(InodeId, InodeType)> {
        if self.inode_tree_damaged {
            return Vec::new();
        }
        let mut out: Vec<(InodeId, InodeType)> = self.inodes.iter()
            .filter(|(id, _)| **id != ROOT_INODE && !self.referenced.contains(id))
            .map(|(id, t)| (*id, *t))
            .collect();
        out.sort_by_key(|(id, _)| *id);
        out
    }

    pub fn damaged_dirs(&self) -> usize {
        self.damaged.len()
    }

    /// True when there is nothing for `apply` to do.
    pub fn is_clean(&self) -> bool {
        self.damaged.is_empty() && self.orphan_roots().is_empty()
    }
}

/// Read one volume and work out what could be put back. Writes nothing.
pub fn survey(
    dev: &BlockDevice,
    vol: &Volume,
    omap: &ObjectMap,
    record: &VolumeRecord,
) -> Survey {
    let mut notes = Vec::new();

    // Every inode in the volume, whether or not a path reaches it. This is the
    // set the orphan calculation is made against, so if it is incomplete the
    // calculation is wrong in the most damaging direction — it would call
    // perfectly well-linked files orphans and pile them into lost+found.
    let mut inodes: HashMap<InodeId, InodeType> = HashMap::new();
    let inode_tree = BTree::with_root_versioned(record.inode_tree_root);
    let inode_damage = inode_tree.for_each_tolerant_with_omap(dev, omap, |key, value| {
        if key.len() != 8 {
            return;
        }
        let id = u64::from_le_bytes(key.try_into().unwrap());
        if let Ok(inode) = Inode::from_bytes(value) {
            if inode.id == id {
                inodes.insert(id, inode.inode_type);
            }
        }
    });

    let inode_tree_damaged = !inode_damage.is_clean();
    if inode_tree_damaged {
        notes.push(format!(
            "the inode tree itself is damaged ({} unreadable subtree(s){}); \
             the list of inodes is incomplete, so nothing is treated as an orphan — \
             an incomplete list would sweep well-linked files into lost+found",
            inode_damage.unreadable_nodes,
            inode_damage.first_error.as_deref()
                .map(|e| format!(", first: {}", e)).unwrap_or_default()));
    }

    // Walk each directory separately and record the edges as they are found.
    // Harvesting entries loose and guessing at which directory they came from
    // would be a guess presented as a recovery, which is worse than the EIO it
    // replaces.
    let mut referenced: HashSet<InodeId> = HashSet::new();
    let mut damaged: Vec<(InodeId, Vec<DirEntry>)> = Vec::new();

    let dir_ids: Vec<InodeId> = inodes.iter()
        .filter(|(_, t)| **t == InodeType::Directory)
        .map(|(id, _)| *id)
        .collect();

    for dir_id in dir_ids {
        let (entries, damage): (Vec<DirEntry>, WalkDamage) =
            match vol.list_dir_entries_tolerant_with_omap(dev, omap, dir_id) {
                Ok(pair) => pair,
                Err(e) => {
                    notes.push(format!("directory inode {} unreadable: {}", dir_id, e));
                    continue;
                }
            };
        for e in &entries {
            referenced.insert(e.inode_id);
        }
        if !damage.is_clean() {
            notes.push(format!(
                "directory inode {}: {} unreadable subtree(s), {} entries survived{}",
                dir_id, damage.unreadable_nodes, entries.len(),
                damage.first_error.as_deref()
                    .map(|e| format!(" (first: {})", e)).unwrap_or_default()));
            damaged.push((dir_id, entries));
        }
    }

    Survey { inodes, damaged, referenced, inode_tree_damaged, notes }
}

/// Rebuild the damaged directories and link the orphans. Mutates the volume.
///
/// Ordering matters because this runs on an already-damaged image. Directories
/// are rebuilt first, so a run that dies partway leaves usable directories
/// rather than a half-populated lost+found pointing into a tree that still has
/// a hole in it. Every write is copy-on-write and nothing is durable until the
/// caller commits, so an interruption before that leaves the image exactly as
/// it was.
pub fn apply(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    survey: &Survey,
) -> Result<RelinkReport, String> {
    let mut report = RelinkReport { notes: survey.notes.clone(), ..Default::default() };

    for (dir_id, entries) in &survey.damaged {
        vol.rebuild_directory_with_omap(dev, alloc, omap, *dir_id, entries)
            .map_err(|e| format!("rebuild directory inode {}: {}", dir_id, e))?;
        report.dirs_rebuilt += 1;
        report.entries_recovered += entries.len() as u64;
    }

    let orphans = survey.orphan_roots();
    if orphans.is_empty() {
        return Ok(report);
    }

    let lost_found = ensure_lost_found(dev, alloc, vol, omap)?;
    for (id, itype) in orphans {
        // The name it had is not recoverable — it lived in the node that died.
        // The inode number is the one thing that is both stable and unique, so
        // it is what the file comes back as.
        let name = format!("inode-{:012}", id);
        match vol.add_dir_entry_with_omap(dev, alloc, omap, lost_found, &name, id, itype) {
            Ok(()) => report.inodes_relinked += 1,
            Err(e) => report.notes.push(format!("could not link inode {}: {}", id, e)),
        }
    }

    Ok(report)
}

/// The `/lost+found` directory, created if this is the first time it is needed.
fn ensure_lost_found(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
) -> Result<InodeId, String> {
    if let Ok(Some(entry)) = vol.lookup_dir_entry_with_omap(dev, omap, ROOT_INODE, LOST_FOUND) {
        if entry.entry_type == InodeType::Directory {
            return Ok(entry.inode_id);
        }
        return Err(format!(
            "/{} exists and is not a directory; move it aside and re-run", LOST_FOUND));
    }

    let inode = vol.create_inode_with_omap(dev, alloc, omap, InodeType::Directory)
        .map_err(|e| format!("create /{}: {}", LOST_FOUND, e))?;
    vol.add_dir_entry_with_omap(dev, alloc, omap, ROOT_INODE, LOST_FOUND,
                                inode.id, InodeType::Directory)
        .map_err(|e| format!("link /{}: {}", LOST_FOUND, e))?;
    Ok(inode.id)
}

#[cfg(test)]
#[path = "relink_test.rs"]
mod tests;
