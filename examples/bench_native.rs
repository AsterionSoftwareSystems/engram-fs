use engram_fs::block::BlockDevice;
use engram_fs::allocator::Allocator;
use engram_fs::volume::Volume;
use engram_fs::omap::ObjectMap;
use engram_fs::checkpoint;
use std::time::Instant;

fn main() {
    let image = "/home/neindev8/Documentos/engram-fs/testdisk-enfs.img";

    // Format via the existing mkfs path
    std::fs::remove_file(image).ok();
    engram_fs::fuse_fs::mkfs(image, 262144).unwrap();

    // Open and recover
    let mut dev = BlockDevice::open(std::path::Path::new(image)).unwrap();
    let mut sb = checkpoint::checkpoint_recover(&mut dev).unwrap();
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).unwrap();
    let record = engram_fs::volume::VolumeRecord {
        volume_id: 1, name: "root".into(),
        inode_tree_root: sb.volume_root, next_inode_id: sb.next_inode_id,
        quota_blocks: 0, reserve_blocks: 0, used_blocks: sb.used_blocks,
        created: 0, modified: 0, omap_root: 0, next_oid: 0,
    encrypted: false,
    keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
    };
    let mut vol = Volume::open_versioned(record, 0);
    let mut omap = ObjectMap::with_root(sb.omap_root, sb.next_oid);

    // Benchmark: create 2000 files
    let root_ino = 1u64;
    let start = Instant::now();
    for i in 0..2000 {
        let name = format!("f_{:05}.txt", i);
        let data = format!("c_{}", i);
        let inode = vol.create_inode_with_omap(
            &mut dev, &mut alloc, &mut omap,
            engram_fs::inode::InodeType::File,
        ).unwrap();
        let ino = inode.id;
        vol.add_dir_entry_with_omap(
            &mut dev, &mut alloc, &mut omap,
            root_ino, &name, ino, engram_fs::inode::InodeType::File,
        ).unwrap();
        vol.write_at_with_omap(
            &mut dev, &mut alloc, &mut omap,
            ino, 0, data.as_bytes(),
        ).unwrap();
    }
    let elapsed = start.elapsed();
    println!("2000 files in {:.2}s = {:.0} files/s (native, no FUSE)",
             elapsed.as_secs_f64(), 2000.0 / elapsed.as_secs_f64());

    // Checkpoint
    let cp_start = Instant::now();
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    alloc.flush(&mut dev).unwrap();
    sb.refcount_tree_root = alloc.refcount_tree_root();
    checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc).unwrap();
    let cp_elapsed = cp_start.elapsed();
    println!("Checkpoint: {:.1}ms", cp_elapsed.as_secs_f64() * 1000.0);
    println!("Cache: {} entries, {} dirty", dev.cache_size(), dev.dirty_count());

    std::fs::remove_file(image).ok();
}
