use super::*;
use crate::block::{zero_block, BlockAddress};
use crate::btree::BTreeNode;
use crate::superblock::Superblock;
use tempfile::TempDir;

/// Build an image with a wide directory, then zero one leaf of its B-tree.
/// Returns (path, entries the torn leaf held, entries that survive).
fn torn_directory_image(dir: &TempDir, files: u32) -> (std::path::PathBuf, usize, usize) {
    let path = dir.path().join("torn.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 8000).unwrap();

    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);

        let wide = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap,
            InodeType::Directory).unwrap();
        vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, ROOT_INODE,
            "wide", wide.id, InodeType::Directory).unwrap();
        for i in 0..files {
            let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap,
                InodeType::File).unwrap();
            vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id,
                format!("contents of file {}\n", i).as_bytes()).unwrap();
            vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, wide.id,
                &format!("f-{:04}", i), f.id, InodeType::File).unwrap();
        }
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }

    // Tear a leaf the LIVE directory actually walks. Scanning the disk for
    // "the biggest directory-shaped leaf" mostly finds superseded copies, and
    // tearing one of those damages nothing.
    let (dev, _a, _sb, vol, omap, _rec) = open_volume(&path);
    let wide = vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "wide")
        .unwrap().expect("wide missing");
    let wide_inode = vol.get_inode_with_omap(&dev, &omap, wide.inode_id).unwrap();
    let dir_root = wide_inode.extents[0].start;
    let tree = crate::btree::BTree::with_root_versioned(dir_root);
    let mut nodes = Vec::new();
    tree.walk_all_with_omap(&dev, &omap, &mut nodes, |_, _| Ok(())).unwrap();

    let mut victim: Option<(BlockAddress, usize)> = None;
    for &addr in &nodes {
        let mut buf = zero_block();
        if dev.read_block(addr, &mut buf).is_err() { continue }
        let Ok(node) = BTreeNode::from_block(&buf, addr) else { continue };
        if node.is_leaf && victim.map_or(true, |(_, n)| node.keys.len() > n) {
            victim = Some((addr, node.keys.len()));
        }
    }
    let (addr, lost) = victim.expect("no directory leaf found");
    dev.write_block(addr, &zero_block()).unwrap();
    dev.sync().unwrap();
    drop(dev);

    (path, lost, files as usize - lost)
}

fn open_volume(path: &std::path::Path)
    -> (BlockDevice, crate::allocator::Allocator, Superblock, Volume, ObjectMap, VolumeRecord)
{
    let mut dev = BlockDevice::open(path).unwrap();
    let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    let (record, omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
    let vol = Volume::open_versioned(record.clone(), sb.sampling_factor);
    (dev, alloc, sb, vol, omap, record)
}

/// Every file must come back: the ones whose names survived under their names,
/// and the ones whose names died in the torn leaf under their inode numbers.
#[test]
fn every_file_comes_back_after_a_directory_leaf_is_destroyed() {
    let dir = TempDir::new().unwrap();
    let (path, lost, survived) = torn_directory_image(&dir, 400);
    assert!(lost > 0 && survived > 0, "the fixture must lose some and keep some");

    let (mut dev, mut alloc, mut sb, mut vol, mut omap, record) = open_volume(&path);

    let plan = survey(&dev, &vol, &omap, &record);
    assert!(!plan.is_clean(), "the damage was not detected");
    assert_eq!(plan.damaged_dirs(), 1);
    assert_eq!(plan.orphan_roots().len(), lost,
        "expected {} orphans, found {}", lost, plan.orphan_roots().len());

    let report = apply(&dev, &mut alloc, &mut vol, &mut omap, &plan).unwrap();
    assert_eq!(report.dirs_rebuilt, 1);
    assert_eq!(report.inodes_relinked as usize, lost);
    crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();

    // The rebuilt directory lists its survivors, with no damage left.
    let wide = vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, "wide")
        .unwrap().expect("wide is gone");
    let (entries, damage) = vol
        .list_dir_entries_tolerant_with_omap(&dev, &omap, wide.inode_id).unwrap();
    assert!(damage.is_clean(), "the rebuilt directory is still damaged: {:?}", damage);
    assert_eq!(entries.len(), survived);

    // lost+found holds exactly the inodes whose names died, and their contents
    // are intact — the whole point is that the data was never damaged.
    let lf = vol.lookup_dir_entry_with_omap(&dev, &omap, ROOT_INODE, LOST_FOUND)
        .unwrap().expect("lost+found was not created");
    let (found, _) = vol.list_dir_entries_tolerant_with_omap(&dev, &omap, lf.inode_id).unwrap();
    assert_eq!(found.len(), lost);

    let mut bodies = Vec::new();
    for e in entries.iter().chain(found.iter()) {
        let inode = vol.get_inode_with_omap(&dev, &omap, e.inode_id).unwrap();
        let data = vol.read_at_with_omap(&mut dev, &alloc, &omap, e.inode_id, 0, inode.size).unwrap();
        bodies.push(String::from_utf8_lossy(&data).trim().to_string());
    }
    bodies.sort();
    bodies.dedup();
    assert_eq!(bodies.len(), 400, "files were lost or duplicated: {} distinct", bodies.len());
    for b in &bodies {
        assert!(b.starts_with("contents of file "), "garbled content: {:?}", b);
    }
}

/// A healthy volume must not be touched. A repair that invents work on a sound
/// filesystem is worse than one that does nothing.
#[test]
fn a_healthy_volume_is_left_alone() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("healthy.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();
    crate::fuse_fs::populate_test_data(img).unwrap();

    let (dev, _alloc, _sb, vol, omap, record) = open_volume(&path);
    let plan = survey(&dev, &vol, &omap, &record);

    assert!(plan.is_clean(), "a healthy volume was reported as damaged");
    assert_eq!(plan.damaged_dirs(), 0);
    assert!(plan.orphan_roots().is_empty(),
        "well-linked inodes were called orphans: {:?}", plan.orphan_roots());
}

/// If the inode tree itself is unreadable the list of inodes is incomplete, so
/// an inode missing from it cannot be told from one that is genuinely
/// unlinked. Acting on that would sweep a working filesystem into lost+found.
#[test]
fn a_damaged_inode_tree_produces_no_orphans() {
    let dir = TempDir::new().unwrap();
    let (path, _, _) = torn_directory_image(&dir, 400);

    {
        // Tear a node the volume's own inode tree walks, rather than the first
        // inode-shaped block on disk — most of those are superseded copies.
        let (dev, _a, _sb, _v, omap, record) = open_volume(&path);
        let tree = crate::btree::BTree::with_root_versioned(record.inode_tree_root);
        let mut nodes = Vec::new();
        tree.walk_all_with_omap(&dev, &omap, &mut nodes, |_, _| Ok(())).unwrap();
        let victim = *nodes.iter().find(|&&a| {
            let mut buf = zero_block();
            dev.read_block(a, &mut buf).unwrap();
            BTreeNode::from_block(&buf, a).map(|n| n.is_leaf).unwrap_or(false)
        }).expect("no inode leaf in the tree");
        dev.write_block(victim, &zero_block()).unwrap();
        dev.sync().unwrap();
    }

    let (dev, _alloc, _sb, vol, omap, record) = open_volume(&path);
    let plan = survey(&dev, &vol, &omap, &record);

    assert!(plan.orphan_roots().is_empty(),
        "orphans were computed against an incomplete inode list");
    assert!(plan.notes.iter().any(|n| n.contains("inode tree")),
        "the reason must be reported, not silent: {:?}", plan.notes);
}

/// Linking an orphaned directory brings its children with it. Linking those
/// children separately as well would give one file two homes.
#[test]
fn only_the_top_of_an_orphaned_subtree_is_linked() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("subtree.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();

    let orphan_dir;
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let mut sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut vol = Volume::open_versioned(record, sb.sampling_factor);

        // A directory with children, linked nowhere: exactly the shape left
        // behind when the entry naming it dies.
        let d = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap,
            InodeType::Directory).unwrap();
        orphan_dir = d.id;
        for i in 0..5 {
            let f = vol.create_inode_with_omap(&dev, &mut alloc, &mut omap,
                InodeType::File).unwrap();
            vol.write_file_with_omap(&dev, &mut alloc, &mut omap, f.id, b"child").unwrap();
            vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut omap, d.id,
                &format!("child-{}", i), f.id, InodeType::File).unwrap();
        }
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }

    let (dev, _alloc, _sb, vol, omap, record) = open_volume(&path);
    let plan = survey(&dev, &vol, &omap, &record);
    let orphans = plan.orphan_roots();

    assert_eq!(orphans.len(), 1, "the children were linked separately: {:?}", orphans);
    assert_eq!(orphans[0].0, orphan_dir);
    assert_eq!(orphans[0].1, InodeType::Directory);
}
