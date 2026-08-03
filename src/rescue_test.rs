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
    let hello = std::fs::read(out.join("hello.txt")).expect("hello.txt not recovered");
    assert_eq!(hello, b"Hello from engram-fs!\n");

    // Every recovered file is accounted for in the manifest.
    let manifest = std::fs::read_to_string(out.join("MANIFEST.tsv")).unwrap();
    assert!(manifest.contains("hello.txt"));
    assert_eq!(
        manifest.lines().filter(|l| !l.starts_with('#')).count() as u64,
        report.files_written,
        "manifest and report disagree about how much was recovered");
}

#[test]
fn multiblock_content_survives_intact() {
    let dir = TempDir::new().unwrap();
    let image = ring_destroyed_image(&dir);
    let out = dir.path().join("out");
    rescue(&image, &out, &RescueOptions::default()).unwrap();

    // Spanning several blocks is where an off-by-one in the extent walk shows
    // up, and where a truncated file would still look plausible.
    let recovered = std::fs::read(out.join("multiblock.bin")).unwrap();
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
    let path = dir.path().join("sparse.img");
    let dev = BlockDevice::create(&path, 200).unwrap();
    // Put a recognisable pattern in block 0, the way a real ring slot would be.
    let mut slot = zero_block();
    slot[..4].copy_from_slice(b"ENFS");
    dev.write_block(0, &slot).unwrap();
    dev.sync().unwrap();

    let mut inode = Inode::new_file(64);
    inode.size = 2 * BLOCK_SIZE as u64;
    inode.extents = vec![crate::inode::Extent { start: 0, count: 2 }];

    let (bytes, note) = read_file(&dev, &inode, None, &RecordedChecksums { by_block: Default::default() }, &mut Verification::default());
    assert_eq!(bytes.len(), 2 * BLOCK_SIZE);
    assert!(bytes.iter().all(|&b| b == 0), "a hole produced non-zero bytes");
    assert!(note.is_none(), "a fully covered sparse file is not partial: {:?}", note);
}

/// A hole's block count is deliberately unbounded by the container, so trusting
/// it would let a corrupt extent fill the operator's disk.
#[test]
fn an_absurd_hole_is_clamped_to_the_files_own_size() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("absurd.img");
    let dev = BlockDevice::create(&path, 200).unwrap();

    let mut inode = Inode::new_file(64);
    inode.size = 100;
    inode.extents = vec![crate::inode::Extent { start: 0, count: u64::MAX / BLOCK_SIZE as u64 }];

    let (bytes, _) = read_file(&dev, &inode, None, &RecordedChecksums { by_block: Default::default() }, &mut Verification::default());
    assert_eq!(bytes.len(), 100);
}

/// An extent running past the end of the image means the pointer is damaged.
/// Zero-filling the rest under the correct filename would be indistinguishable
/// from real data, so the shortfall is reported.
#[test]
fn an_out_of_range_extent_is_reported_not_silently_zeroed() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("oob.img");
    let dev = BlockDevice::create(&path, 200).unwrap();

    let mut inode = Inode::new_file(64);
    inode.size = 4 * BLOCK_SIZE as u64;
    inode.extents = vec![crate::inode::Extent { start: 190, count: 50 }];

    let (bytes, note) = read_file(&dev, &inode, None, &RecordedChecksums { by_block: Default::default() }, &mut Verification::default());
    assert_eq!(bytes.len(), 4 * BLOCK_SIZE);
    let note = note.expect("a damaged extent must be reported");
    assert!(note.starts_with("TRUNCATED"), "unexpected note: {}", note);
}

/// The checksum B-tree and the refcount B-tree are indistinguishable by shape,
/// so the checksum tree is identified by asking a leaf to prove itself: its
/// values are the CRC32Cs of the blocks it names. That recovers, from a
/// superblock-less image, the only bit-level evidence about file *content* —
/// and with it the ability to say which recovered files are trustworthy.
#[test]
fn recorded_checksums_are_recovered_and_catch_tampering() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("summed.img");
    let img = path.to_str().unwrap();
    crate::fuse_fs::mkfs_checksummed(img, 4000).unwrap();
    crate::fuse_fs::populate_test_data(img).unwrap();

    // Flip a byte inside multiblock.bin's data, then destroy the ring.
    let dev = BlockDevice::open(&path).unwrap();
    let mut victim = None;
    for addr in 0..dev.block_count() {
        let mut buf = zero_block();
        if dev.read_block(addr, &mut buf).is_err() { continue }
        // multiblock.bin is a 0,1,2,… ramp: its first data block starts at 0.
        if buf[0] == 0 && buf[1] == 1 && buf[2] == 2 && buf[3] == 3 && buf[300] == 44 {
            victim = Some((addr, buf));
            break;
        }
    }
    let (victim_addr, mut buf) = victim.expect("multiblock.bin data block not found");
    buf[100] ^= 0xFF;
    dev.write_block(victim_addr, &buf).unwrap();
    let zero = zero_block();
    for slot in 0..crate::checkpoint::CHECKPOINT_AREA_BLOCKS {
        dev.write_block(slot, &zero).unwrap();
    }
    dev.sync().unwrap();
    drop(dev);

    let out = dir.path().join("out");
    let report = rescue(&path, &out, &RescueOptions::default()).unwrap();

    assert!(report.recorded_checksums > 0,
        "the checksum tree was not recovered, so nothing could be verified");

    let manifest = std::fs::read_to_string(out.join("MANIFEST.tsv")).unwrap();
    let multi = manifest.lines().find(|l| l.contains("multiblock.bin")).unwrap();
    assert!(multi.starts_with("CORRUPT"),
        "a block that fails its own recorded checksum was reported as sound: {}", multi);

    // An untouched file in the same image must still come back clean, or the
    // check is just noise.
    let hello = manifest.lines().find(|l| l.contains("hello.txt")).unwrap();
    assert!(hello.starts_with("OK") && hello.contains("matched their recorded checksum"),
        "an intact file was not verified: {}", hello);
}
