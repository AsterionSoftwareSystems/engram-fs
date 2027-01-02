use super::*;
use crate::block::BLOCK_SIZE;
use tempfile::TempDir;

/// Build a real mkfs-shaped image with content, then destroy every slot in the
/// checkpoint ring — the H14 scenario, where every other tool in this crate
/// refuses to open the image while all of the data is still on disk.
fn ring_destroyed_image(dir: &TempDir) -> std::path::PathBuf {
    let path = dir.path().join("wrecked.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();
    crate::fuse_fs::populate_test_data(img).unwrap();

    let dev = BlockDevice::open(&path).unwrap();
    let zero = zero_block();
    for slot in 0..crate::checkpoint::CHECKPOINT_AREA_BLOCKS {
        dev.write_block(slot, &zero).unwrap();
    }
    dev.sync().unwrap();
    drop(dev);

    // Confirm the fixture really is beyond every normal recovery path, or the
    // test proves nothing.
    let mut check = BlockDevice::open(&path).unwrap();
    assert!(crate::checkpoint::checkpoint_recover(&mut check).is_err(),
        "fixture still has a valid checkpoint — the test would pass trivially");
    path
}

#[test]
fn recovers_files_from_an_image_with_no_valid_checkpoint() {
    let dir = TempDir::new().unwrap();
    let image = ring_destroyed_image(&dir);
    let out = dir.path().join("out");

    let report = rescue(&image, &out, &RescueOptions::default()).unwrap();

    assert!(report.refused.is_none(), "refused: {:?}", report.refused);
    assert_eq!(report.volumes, vec!["root".to_string()]);
    assert!(report.files_written >= 3,
        "expected populate's files back, got {}", report.files_written);

    // populate_test_data writes a known greeting; byte-exact or the recovery
    // is worthless.
    let hello = std::fs::read(out.join("recovered/hello.txt")).expect("hello.txt not recovered");
    assert_eq!(hello, b"Hello from engram-fs!\n");

    // Every recovered file is accounted for in the manifest.
    let manifest = std::fs::read_to_string(out.join("MANIFEST.tsv")).unwrap();
    assert!(manifest.contains("hello.txt"));
    assert_eq!(
        manifest.lines().filter(|l| !l.starts_with('#')).count() as u64,
        report.files_written,
        "manifest and report disagree about how much was recovered");
    // Every manifest path must resolve, or the operator cannot use it.
    for line in manifest.lines().filter(|l| !l.starts_with('#')) {
        let path = line.split('\t').nth(1).unwrap();
        assert!(out.join(path).exists(), "manifest names a path that is not there: {}", path);
    }
}

#[test]
fn multiblock_content_survives_intact() {
    let dir = TempDir::new().unwrap();
    let image = ring_destroyed_image(&dir);
    let out = dir.path().join("out");
    rescue(&image, &out, &RescueOptions::default()).unwrap();

    // Spanning several blocks is where an off-by-one in the extent walk shows
    // up, and where a truncated file would still look plausible.
    let recovered = std::fs::read(out.join("recovered/multiblock.bin")).unwrap();
    assert_eq!(recovered.len(), 10_000, "size must match the inode exactly");
    for (i, b) in recovered.iter().enumerate() {
        assert_eq!(*b, (i % 256) as u8, "byte {} differs", i);
    }
}

/// Without the bitmap there is no way to tell a live structure from a
/// superseded copy, and every candidate looks equally valid. Guessing produces
/// files with the right names and the wrong contents, so the tool must decline.
#[test]
fn refuses_when_the_bitmap_is_gone() {
    let dir = TempDir::new().unwrap();
    let image = ring_destroyed_image(&dir);

    {
        let dev = BlockDevice::open(&image).unwrap();
        let zero = zero_block();
        let n = crate::bitmap::bitmap_blocks_needed(dev.block_count());
        for i in 0..n {
            dev.write_block(FIRST_DATA_BLOCK + i, &zero).unwrap();
        }
        dev.sync().unwrap();
    }

    let out = dir.path().join("out");
    let report = rescue(&image, &out, &RescueOptions::default()).unwrap();
    assert!(report.refused.is_some(), "extracted without a liveness oracle");
    assert_eq!(report.files_written, 0);
    assert!(!out.exists() || std::fs::read_dir(&out).unwrap().next().is_none(),
        "refusing must not leave half-recovered files behind");
}

#[test]
fn never_writes_to_the_image() {
    let dir = TempDir::new().unwrap();
    let image = ring_destroyed_image(&dir);
    let before = std::fs::read(&image).unwrap();

    let out = dir.path().join("out");
    rescue(&image, &out, &RescueOptions::default()).unwrap();

    let after = std::fs::read(&image).unwrap();
    assert!(before == after, "the rescue run modified the image it was salvaging");
}

#[test]
fn report_only_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let image = ring_destroyed_image(&dir);
    let out = dir.path().join("out");

    let opts = RescueOptions { report_only: true, ..Default::default() };
    let report = rescue(&image, &out, &opts).unwrap();

    assert!(report.files_written > 0, "report-only must still count what it found");
    assert!(!out.exists(), "report-only created the output directory");
}

#[test]
fn refuses_a_non_empty_output_directory() {
    let dir = TempDir::new().unwrap();
    let image = ring_destroyed_image(&dir);
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("someone-elses-file"), b"do not mix me in").unwrap();

    let err = rescue(&image, &out, &RescueOptions::default()).unwrap_err();
    assert!(err.contains("not empty"), "unexpected error: {}", err);

    // …unless the operator says that is what they want.
    let opts = RescueOptions { into_existing: true, ..Default::default() };
    let report = rescue(&image, &out, &opts).unwrap();
    assert!(report.files_written > 0);
    assert!(out.join("someone-elses-file").exists(), "clobbered pre-existing content");
}

/// Xattr leaves have the identical shape to directory leaves — raw-byte key,
/// raw-byte value — so any xattr whose value happens to be 9 bytes with a
/// plausible type byte would be read as a directory entry pointing at an
/// arbitrary inode. The exact-length test is what separates them.
#[test]
fn a_nine_byte_value_is_the_only_thing_read_as_a_directory_entry() {
    let mut value = 42u64.to_le_bytes().to_vec();
    value.push(InodeType::File as u8);
    assert!(as_dir_entry(b"notes.txt", &value).is_some());

    // One byte longer: an xattr, not an entry.
    let mut longer = value.clone();
    longer.push(0);
    assert!(as_dir_entry(b"user.something", &longer).is_none());

    // Right length, impossible type byte.
    let mut bad_type = 42u64.to_le_bytes().to_vec();
    bad_type.push(7);
    assert!(as_dir_entry(b"notes.txt", &bad_type).is_none());
}

/// A volume-catalog leaf also has an 8-byte key, so the discriminator for an
/// inode leaf is that the key equals the id stored inside the value.
#[test]
fn an_inode_entry_must_agree_with_its_own_key() {
    let inode = Inode::new_file(64);
    let value = inode.to_bytes();

    assert!(as_inode_entry(&64u64.to_le_bytes(), &value).is_some());
    assert!(as_inode_entry(&65u64.to_le_bytes(), &value).is_none(),
        "a value whose id contradicts its key is not an inode entry");
    assert!(as_inode_entry(b"short", &value).is_none());
}

/// Names come from raw leaves in a damaged image and get created on the host
/// filesystem. Nothing else in this crate does that, and the live path's own
/// name validation is bypassed by reading leaves directly.
#[test]
fn recovered_names_cannot_escape_the_output_directory() {
    assert_eq!(safe_name("passwd"), "passwd");
    assert!(!safe_name("../../etc/passwd").contains('/'));
    assert!(!safe_name("a/b").contains('/'));
    assert!(safe_name("..").starts_with('_'));
    assert!(safe_name(".").starts_with('_'));
    assert!(safe_name("").starts_with('_'));
}

/// A hole is `start == 0`, not block 0 — block 0 is a checkpoint slot, and
/// reading it would splice ring metadata into the middle of a user's file.
#[test]
fn holes_read_back_as_zeros_not_as_block_zero() {
    let dir = TempDir::new().unwrap();
    let dev = BlockDevice::create(&dir.path().join("sparse.img"), 200).unwrap();
    let mut slot = zero_block();
    slot[..4].copy_from_slice(b"ENFS");
    dev.write_block(0, &slot).unwrap();
    dev.sync().unwrap();

    let mut inode = Inode::new_file(64);
    inode.size = 2 * BLOCK_SIZE as u64;
    inode.extents = vec![crate::inode::Extent { start: 0, count: 2 }];

    let out = dir.path().join("sparse.out");
    let mut f = std::fs::File::create(&out).unwrap();
    let note = write_file_content(&dev, &inode, None, &no_sums(), &mut Verification::default(), &mut f).unwrap();
    drop(f);

    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(bytes.len(), 2 * BLOCK_SIZE);
    assert!(bytes.iter().all(|&b| b == 0), "a hole produced non-zero bytes");
    assert!(note.is_none(), "a fully covered sparse file is not partial: {:?}", note);
}

/// A hole's block count is unbounded by the container and `size` is unbounded
/// by anything, so materialising either used to abort the whole run: a corrupt
/// inode claiming 2^63 bytes killed the process, and with it the manifest that
/// would have said what had already been recovered.
#[test]
fn an_absurd_size_produces_a_sparse_file_instead_of_a_crash() {
    let dir = TempDir::new().unwrap();
    let dev = BlockDevice::create(&dir.path().join("absurd.img"), 200).unwrap();

    let mut inode = Inode::new_file(64);
    inode.size = 1 << 62;
    inode.extents = vec![crate::inode::Extent { start: 0, count: u64::MAX / BLOCK_SIZE as u64 }];

    let out = dir.path().join("absurd.out");
    let mut f = std::fs::File::create(&out).unwrap();
    // The point is that this returns rather than aborting the process.
    let note = write_file_content(&dev, &inode, None, &no_sums(), &mut Verification::default(), &mut f)
        .expect("an implausible size must not fail the whole run");
    drop(f);
    assert!(note.unwrap().starts_with("PARTIAL"),
        "an implausible size must be reported, not silently accepted");

    // A size the host CAN represent produces a sparse file rather than
    // materialising it.
    let mut ok_inode = Inode::new_file(65);
    ok_inode.size = 1 << 30;
    ok_inode.extents = vec![crate::inode::Extent { start: 0, count: 1 << 18 }];
    let out2 = dir.path().join("sparse-big.out");
    let mut f2 = std::fs::File::create(&out2).unwrap();
    write_file_content(&dev, &ok_inode, None, &no_sums(), &mut Verification::default(), &mut f2).unwrap();
    drop(f2);
    let meta = std::fs::metadata(&out2).unwrap();
    assert_eq!(meta.len(), 1 << 30);
    use std::os::unix::fs::MetadataExt;
    assert!(meta.blocks() < 1024, "the sparse file was materialised: {} blocks", meta.blocks());
}

/// An extent running past the end of the image means the pointer is damaged.
/// Zero-filling the rest under the correct filename would be indistinguishable
/// from real data, so the shortfall is reported.
#[test]
fn an_out_of_range_extent_is_reported_not_silently_zeroed() {
    let dir = TempDir::new().unwrap();
    let dev = BlockDevice::create(&dir.path().join("oob.img"), 200).unwrap();

    let mut inode = Inode::new_file(64);
    inode.size = 4 * BLOCK_SIZE as u64;
    inode.extents = vec![crate::inode::Extent { start: 190, count: 50 }];

    let out = dir.path().join("oob.out");
    let mut f = std::fs::File::create(&out).unwrap();
    let note = write_file_content(&dev, &inode, None, &no_sums(), &mut Verification::default(), &mut f).unwrap();
    drop(f);

    assert_eq!(std::fs::metadata(&out).unwrap().len(), 4 * BLOCK_SIZE as u64);
    let note = note.expect("a damaged extent must be reported");
    assert!(note.starts_with("TRUNCATED"), "unexpected note: {}", note);
}

fn no_sums() -> RecordedChecksums {
    RecordedChecksums { by_block: Default::default() }
}

/// Build a valid B-tree leaf holding one volume record — the shape a forged
/// catalog entry takes when it is smuggled in as ordinary file content.
fn forged_catalog_leaf(volume_id: u64, omap_root: BlockAddress) -> [u8; BLOCK_SIZE] {
    let record = VolumeRecord {
        volume_id,
        name: "root".to_string(),
        inode_tree_root: 1,
        next_inode_id: 64,
        quota_blocks: 0,
        reserve_blocks: 0,
        used_blocks: 0,
        created: 0,
        modified: 0,
        omap_root,
        next_oid: 64,
        encrypted: false,
        keybag_block: 0,
        encryption_mode: 0,
        volume_uuid: [0; 16],
        vkb_mirror: 0,
    };
    let node = BTreeNode {
        is_leaf: true,
        keys: vec![volume_id.to_le_bytes().to_vec()],
        values: vec![record.to_bytes()],
        children: vec![],
        identity: None,
    };
    node.to_block().unwrap()
}

/// A user file is raw bytes, so a 4 KiB file whose contents are a valid B-tree
/// leaf is indistinguishable from a catalog node by shape alone — and it can be
/// placed at a lower address than the real catalog, which is how "first one
/// wins" handed the whole recovery to a forgery. The same thing happens with no
/// attacker at all when an engram image is stored as a backup file inside
/// another one. Metadata is reached through an object map; file data never is,
/// and that is the difference the tool now tests.
#[test]
fn a_catalog_leaf_sitting_in_file_data_is_not_a_volume() {
    let dir = TempDir::new().unwrap();
    let image = ring_destroyed_image(&dir);

    // Overwrite a data block with a forged catalog leaf pointing nowhere real.
    let dev = BlockDevice::open(&image).unwrap();
    let live = LiveMap::read(&dev).unwrap();
    let targets = omap_targets(&dev, &live);
    let victim = (FIRST_DATA_BLOCK + 4..dev.block_count())
        .find(|a| live.is_live(*a) && !targets.contains(a)
                  && live_node(&dev, &live, *a).is_none())
        .expect("no plain data block to overwrite");
    dev.write_block(victim, &forged_catalog_leaf(1, 12345)).unwrap();
    dev.sync().unwrap();
    drop(dev);

    let out = dir.path().join("out");
    let report = rescue(&image, &out, &RescueOptions::default()).unwrap();

    assert!(report.refused.is_none(), "the forgery caused a refusal: {:?}", report.refused);
    let hello = std::fs::read(out.join("recovered/hello.txt"))
        .expect("the real volume was not recovered");
    assert_eq!(hello, b"Hello from engram-fs!\n",
        "recovery followed the forged catalog instead of the real one");
}

/// An extended attribute's key is its raw name and its value is arbitrary
/// bytes, so `user.abc` — the shortest legal name, exactly eight bytes — has
/// the same leaf shape as a catalog entry, and the xattr tree IS reached
/// through the object map. One setfattr from anyone with write access could
/// inject a volume, and with `encrypted` set it vetoed the entire recovery.
#[test]
fn an_extended_attribute_cannot_become_a_volume() {
    // The key is printable ASCII and the id it implies is astronomically far
    // outside the range the catalog ever hands out.
    let key = b"user.abc";
    let implied = u64::from_le_bytes(*key);
    assert!(!plausible_volume_id(implied),
        "an xattr name read as an id must not look like a volume id");
    assert!(!plausible_volume_key(key),
        "an all-printable key must not be accepted as a volume key");

    // A genuine catalog key is a small integer: mostly zero bytes.
    assert!(plausible_volume_key(&1u64.to_le_bytes()));
    assert!(plausible_volume_id(1));
    assert!(!plausible_volume_id(0));
}

/// The manifest used to live inside the recovered tree, so a file legitimately
/// named MANIFEST.tsv was overwritten by it and then reported OK — the right
/// name with the wrong bytes.
#[test]
fn a_file_named_like_the_manifest_is_not_clobbered() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("collide.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs(img, 4000).unwrap();
    crate::fuse_fs::populate_test_data(img).unwrap();

    // Add a file whose name is exactly the manifest's.
    {
        let mut dev = BlockDevice::open(&path).unwrap();
        let sb = crate::checkpoint::checkpoint_recover(&mut dev).unwrap();
        let mut alloc = crate::allocator::Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start).unwrap();
        alloc.set_checksum_tree_root(sb.checksum_tree_root);
        let (record, mut omap) = crate::fuse_fs::load_volume(&dev, &sb, "root", false).unwrap();
        let mut vol = crate::volume::Volume::open_versioned(record, sb.sampling_factor);
        let f = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File).unwrap();
        vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, f.id, b"MINE, not the manifest").unwrap();
        vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, ROOT_INODE,
            "MANIFEST.tsv", f.id, InodeType::File).unwrap();
        let mut sb = sb;
        crate::fuse_fs::commit_volume_state(&mut dev, &mut alloc, &mut sb, &mut vol, &mut omap).unwrap();
    }

    let dev = BlockDevice::open(&path).unwrap();
    let zero = zero_block();
    for slot in 0..crate::checkpoint::CHECKPOINT_AREA_BLOCKS {
        dev.write_block(slot, &zero).unwrap();
    }
    dev.sync().unwrap();
    drop(dev);

    let out = dir.path().join("out");
    rescue(&path, &out, &RescueOptions::default()).unwrap();

    let recovered = std::fs::read(out.join("recovered/MANIFEST.tsv")).unwrap();
    assert_eq!(recovered, b"MINE, not the manifest",
        "the rescue manifest overwrote a recovered user file");
    assert!(std::fs::read_to_string(out.join("MANIFEST.tsv")).unwrap().contains("recovered/"),
        "the real manifest is missing or does not use resolvable paths");
}

/// Sprint 13.16 gave extent-overflow blocks a Fletcher-64 footer so a torn one
/// is caught. The reader ignored it, so one flipped bit in an extent address
/// read back as a valid block pointer — for the largest, most fragmented files
/// in the image.
#[test]
fn a_torn_extent_overflow_block_is_rejected() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("ov.img");
    let dev = BlockDevice::create(&path, 300).unwrap();

    let extents: Vec<crate::inode::Extent> = (0..250)
        .map(|i| crate::inode::Extent { start: 100 + i, count: 1 })
        .collect();
    let mut alloc = crate::allocator::Allocator::new(
        crate::checkpoint::FIRST_DATA_BLOCK, crate::checkpoint::FIRST_DATA_BLOCK + 1, 300, 0);
    for _ in 0..(crate::checkpoint::FIRST_DATA_BLOCK + 2) { alloc.alloc().unwrap(); }
    let (first, _) = crate::inode::write_extent_overflow(&dev, &mut alloc, &extents, crate::block::KEY_VOLUME_DEFAULT).unwrap();
    dev.sync().unwrap();

    assert!(collect_overflow_blocks(&dev, first, crate::block::KEY_VOLUME_DEFAULT).is_ok(), "an intact chain must read");

    let mut buf = zero_block();
    dev.read_block(first, &mut buf).unwrap();
    buf[20] ^= 0x01;
    dev.write_block(first, &buf).unwrap();
    dev.sync().unwrap();

    let err = collect_overflow_blocks(&dev, first, crate::block::KEY_VOLUME_DEFAULT)
        .expect_err("a flipped bit in an overflow block must be caught");
    assert!(err.contains("checksum"), "unexpected error: {}", err);
}
