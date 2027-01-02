use super::*;
use crate::block::BlockDevice;
use crate::allocator::Allocator;
use crate::checkpoint::FIRST_DATA_BLOCK;
use tempfile::TempDir;

fn setup(total_blocks: u64) -> (TempDir, BlockDevice, Allocator) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("xattr_test.img");
    let dev = BlockDevice::create(&path, total_blocks).unwrap();
    let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, total_blocks, 0);
    // Reserve metadata blocks.
    for _ in 0..(FIRST_DATA_BLOCK + 2) {
        alloc.alloc().unwrap();
    }
    (dir, dev, alloc)
}

#[test]
fn xattr_set_and_get() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut store = XattrStore::new();

    store.set(&mut dev, &mut alloc, "user.test", b"hello", 0).unwrap();
    let val = store.get(&mut dev, "user.test").unwrap();
    assert_eq!(val, Some(b"hello".to_vec()));
}

#[test]
fn xattr_overwrite_existing() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut store = XattrStore::new();

    store.set(&mut dev, &mut alloc, "user.key", b"v1", 0).unwrap();
    store.set(&mut dev, &mut alloc, "user.key", b"v2", 0).unwrap();
    let val = store.get(&mut dev, "user.key").unwrap();
    assert_eq!(val, Some(b"v2".to_vec()));
}

#[test]
fn xattr_create_flag_rejects_existing() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut store = XattrStore::new();

    store.set(&mut dev, &mut alloc, "user.dup", b"first", 0).unwrap();
    let err = store.set(&mut dev, &mut alloc, "user.dup", b"second", XATTR_CREATE);
    assert!(err.is_err());
    match err.unwrap_err() {
        XattrError::AlreadyExists { .. } => {}
        other => panic!("expected AlreadyExists, got: {}", other),
    }
}

#[test]
fn xattr_replace_flag_rejects_missing() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut store = XattrStore::new();

    let err = store.set(&mut dev, &mut alloc, "user.missing", b"val", XATTR_REPLACE);
    assert!(err.is_err());
    match err.unwrap_err() {
        XattrError::NotFound { .. } => {}
        other => panic!("expected NotFound, got: {}", other),
    }
}

#[test]
fn xattr_remove_basic() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut store = XattrStore::new();

    store.set(&mut dev, &mut alloc, "user.rm", b"gone", 0).unwrap();
    store.remove(&mut dev, &mut alloc, "user.rm").unwrap();
    let val = store.get(&mut dev, "user.rm").unwrap();
    assert_eq!(val, None);
}

#[test]
fn xattr_remove_nonexistent_fails() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut store = XattrStore::new();

    let err = store.remove(&mut dev, &mut alloc, "user.nope");
    assert!(err.is_err());
    match err.unwrap_err() {
        XattrError::NotFound { .. } => {}
        other => panic!("expected NotFound, got: {}", other),
    }
}

#[test]
fn xattr_list_multiple() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut store = XattrStore::new();

    store.set(&mut dev, &mut alloc, "user.alpha", b"a", 0).unwrap();
    store.set(&mut dev, &mut alloc, "user.beta", b"b", 0).unwrap();
    store.set(&mut dev, &mut alloc, "user.gamma", b"c", 0).unwrap();

    let mut names = store.list(&mut dev).unwrap();
    names.sort();
    assert_eq!(names, vec!["user.alpha", "user.beta", "user.gamma"]);
}

#[test]
fn xattr_list_empty() {
    let (_dir, mut dev, _alloc) = setup(200);
    let store = XattrStore::new();
    let names = store.list(&mut dev).unwrap();
    assert!(names.is_empty());
}

#[test]
fn xattr_name_validation() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut store = XattrStore::new();

    // Empty name
    assert!(store.set(&mut dev, &mut alloc, "", b"val", 0).is_err());

    // NUL in name
    assert!(store.set(&mut dev, &mut alloc, "user.\0bad", b"val", 0).is_err());

    // Name too long (>255 bytes)
    let long_name = "x".repeat(256);
    assert!(store.set(&mut dev, &mut alloc, &long_name, b"val", 0).is_err());

    // Valid 255-byte name should work
    let max_name = "x".repeat(255);
    assert!(store.set(&mut dev, &mut alloc, &max_name, b"ok", 0).is_ok());
}

#[test]
fn xattr_value_size_limit() {
    let (_dir, mut dev, mut alloc) = setup(200);
    let mut store = XattrStore::new();

    // Value exceeding limit should fail
    let too_big = vec![0u8; XATTR_VALUE_MAX + 1];
    assert!(store.set(&mut dev, &mut alloc, "user.big", &too_big, 0).is_err());
}
