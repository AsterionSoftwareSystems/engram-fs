use super::*;
use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::inode::InodeType;
use tempfile::TempDir;

fn setup() -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.img");
    let dev = BlockDevice::create(&path, 200).unwrap();
    let mut alloc = Allocator::new(0, 2, 200, 0);
    // Reserve metadata blocks
    for _ in 0..4 { alloc.alloc().unwrap(); }
    (dir, dev, alloc)
}

#[test]
fn add_and_lookup() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();

    d.add_entry(&mut dev, &mut alloc, "hello.txt", 100, InodeType::File).unwrap();
    let entry = d.lookup(&mut dev, "hello.txt").unwrap().unwrap();
    assert_eq!(entry.inode_id, 100);
    assert_eq!(entry.entry_type, InodeType::File);
    assert_eq!(entry.name, "hello.txt");
}

#[test]
fn lookup_nonexistent() {
    let (_dir, mut dev, _alloc) = setup();
    let d = Directory::new();
    assert!(d.lookup(&mut dev, "nope").unwrap().is_none());
}

#[test]
fn duplicate_name_fails() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    d.add_entry(&mut dev, &mut alloc, "file.txt", 1, InodeType::File).unwrap();
    let result = d.add_entry(&mut dev, &mut alloc, "file.txt", 2, InodeType::File);
    assert!(result.is_err());
}

#[test]
fn remove_entry() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    d.add_entry(&mut dev, &mut alloc, "a.txt", 1, InodeType::File).unwrap();
    d.add_entry(&mut dev, &mut alloc, "b.txt", 2, InodeType::File).unwrap();

    let removed = d.remove_entry(&mut dev, &mut alloc, "a.txt").unwrap();
    assert_eq!(removed.inode_id, 1);
    assert!(d.lookup(&mut dev, "a.txt").unwrap().is_none());
    assert!(d.lookup(&mut dev, "b.txt").unwrap().is_some());
}

#[test]
fn list_entries_sorted() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    d.add_entry(&mut dev, &mut alloc, "charlie", 3, InodeType::File).unwrap();
    d.add_entry(&mut dev, &mut alloc, "alpha", 1, InodeType::File).unwrap();
    d.add_entry(&mut dev, &mut alloc, "bravo", 2, InodeType::Directory).unwrap();

    let entries = d.list_entries(&mut dev).unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].name, "alpha");
    assert_eq!(entries[1].name, "bravo");
    assert_eq!(entries[2].name, "charlie");
    assert_eq!(entries[1].entry_type, InodeType::Directory);
}

#[test]
fn invalid_names_rejected() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    assert!(d.add_entry(&mut dev, &mut alloc, "", 1, InodeType::File).is_err());
    assert!(d.add_entry(&mut dev, &mut alloc, "a/b", 1, InodeType::File).is_err());
    assert!(d.add_entry(&mut dev, &mut alloc, ".", 1, InodeType::File).is_err());
    assert!(d.add_entry(&mut dev, &mut alloc, "..", 1, InodeType::File).is_err());
}

#[test]
fn remove_nonexistent_fails() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    let result = d.remove_entry(&mut dev, &mut alloc, "ghost");
    assert!(result.is_err());
}


// ── Rename tests ────────────────────────────────────────────────────

#[test]
fn rename_entry_basic() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    d.add_entry(&mut dev, &mut alloc, "old.txt", 42, InodeType::File).unwrap();

    let entry = d.rename_entry(&mut dev, &mut alloc, "old.txt", "new.txt").unwrap();
    assert_eq!(entry.inode_id, 42);
    assert_eq!(entry.name, "new.txt");

    // Old name gone, new name exists.
    assert!(d.lookup(&mut dev, "old.txt").unwrap().is_none());
    let found = d.lookup(&mut dev, "new.txt").unwrap().unwrap();
    assert_eq!(found.inode_id, 42);
}

#[test]
fn rename_same_name_is_noop() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    d.add_entry(&mut dev, &mut alloc, "same.txt", 10, InodeType::File).unwrap();

    let entry = d.rename_entry(&mut dev, &mut alloc, "same.txt", "same.txt").unwrap();
    assert_eq!(entry.inode_id, 10);
    assert!(d.lookup(&mut dev, "same.txt").unwrap().is_some());
}

#[test]
fn rename_to_existing_fails() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    d.add_entry(&mut dev, &mut alloc, "a.txt", 1, InodeType::File).unwrap();
    d.add_entry(&mut dev, &mut alloc, "b.txt", 2, InodeType::File).unwrap();

    let result = d.rename_entry(&mut dev, &mut alloc, "a.txt", "b.txt");
    assert!(result.is_err());

    // Both entries unchanged.
    assert_eq!(d.lookup(&mut dev, "a.txt").unwrap().unwrap().inode_id, 1);
    assert_eq!(d.lookup(&mut dev, "b.txt").unwrap().unwrap().inode_id, 2);
}

#[test]
fn rename_nonexistent_fails() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    let result = d.rename_entry(&mut dev, &mut alloc, "ghost", "new");
    assert!(result.is_err());
}

#[test]
fn rename_preserves_type() {
    let (_dir, mut dev, mut alloc) = setup();
    let mut d = Directory::new();
    d.add_entry(&mut dev, &mut alloc, "subdir", 77, InodeType::Directory).unwrap();

    let entry = d.rename_entry(&mut dev, &mut alloc, "subdir", "renamed_dir").unwrap();
    assert_eq!(entry.entry_type, InodeType::Directory);
    assert_eq!(entry.inode_id, 77);
}
