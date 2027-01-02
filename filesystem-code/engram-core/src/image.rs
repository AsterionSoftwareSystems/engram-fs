//! Offline/online engine operations moved out of the old `fuse_fs.rs`
//! monolith (t-2149 stage B): mkfs, volume load/create/delete/list, keybags,
//! compress/decompress, trim, defrag, and `populate_test_data`. No `fuser`
//! dependency — mounting lives in the `engram-fs` frontend crate's `mount`
//! module, which calls into this module to build the `EngramFs` session.

use std::time::{SystemTime, UNIX_EPOCH};

use log::{debug, warn};

use crate::allocator::Allocator;
use crate::allocator::refcount_blocks_needed;
use crate::bitmap::bitmap_blocks_needed;
use crate::block::{BlockAddress, BlockDevice, BLOCK_SIZE};
use crate::checkpoint;
use crate::checkpoint::FIRST_DATA_BLOCK;
use crate::omap::ObjectMap;
use crate::snapshot::{SnapshotCatalog, snapshot_delete_keyed};
use crate::spaceherd::{cib_blocks_needed, cab_blocks_needed};
use crate::superblock::Superblock;
use crate::volume::{Volume, VolumeCatalog, VolumeRecord};

// ── Public API ──────────────────────────────────────────────────────

/// A torn bitmap block is not a cosmetic mismatch: the bits it lost read as
/// free, so the very next allocation hands out storage another file is still
/// using, and the damage lands in two files at once. Every mutating entry
/// point goes through here. Read-only paths and fsck do not — repair has to be
/// able to open exactly this image.
pub fn require_trusted_bitmap(alloc: &Allocator, sb: &Superblock) -> Result<(), String> {
    alloc.verify_bitmap(sb.bitmap_crc32c).map_err(|e| format!(
        "{}\n\
         Writing now would allocate blocks that other files still hold. \
         Run 'engram-fs fsck --repair <image>' to rebuild the bitmap from the \
         checkpoint, then retry. A read-only mount works meanwhile.", e))
}

/// Format a new container image with a single volume.
///
/// Creates the image file, sets up allocator, formats the volume with a root
/// directory, commits a checkpoint, and flushes all metadata to disk.
///
/// Returns Ok(()) on success. The image is ready for `mount_readonly`.
/// Format an image whose data blocks are ALL checksummed.
///
/// The default samples one block in 64, so a scrub proves almost nothing about
/// data — a torn sector in an unsampled block reads back as wrong bytes with
/// every check reporting CLEAN. Full coverage closes that, at the cost of one
/// checksum-tree entry per block (~12 bytes per 4 KiB, so ~0.3% of capacity).
pub fn mkfs_checksummed(image_path: &str, block_count: u64) -> Result<(), String> {
    mkfs_with_sampling(image_path, block_count, 1)
}

pub fn mkfs(image_path: &str, block_count: u64) -> Result<(), String> {
    mkfs_with_sampling(image_path, block_count, crate::integrity::DEFAULT_SAMPLING_FACTOR)
}

fn mkfs_with_sampling(image_path: &str, block_count: u64, sampling_factor: u64) -> Result<(), String> {
    if block_count < 64 {
        return Err("minimum 64 blocks required".into());
    }

    let mut dev = BlockDevice::create(
        std::path::Path::new(image_path), block_count,
    ).map_err(|e| format!("create device: {}", e))?;

    // Layout: [checkpoint:64][bitmap:N][CIB:M][CAB:K][data...]
    let bitmap_start = FIRST_DATA_BLOCK; // after checkpoint ring
    let bitmap_blocks = bitmap_blocks_needed(block_count);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(block_count);
    let cab_blks = cab_blocks_needed(cib_blocks);
    let cab_start_addr = if cab_blks > 0 { cib_start + cib_blocks } else { 0 };
    let refcount_start = cib_start + cib_blocks + cab_blks; // legacy param, unused
    let refcount_blocks = refcount_blocks_needed(block_count);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + cab_blks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, block_count, cib_start);

    // Reserve metadata blocks (checkpoint slots + bitmap + CIB + CAB + refcount).
    // By address: these live at fixed offsets, and alloc() would spread them
    // across chunks, leaving the real metadata region marked free.
    for addr in 0..metadata_blocks {
        alloc.reserve(addr).map_err(|e| format!("reserve metadata: {}", e))?;
    }

    // Set up CAB if volume is large enough.
    if cab_blks > 0 {
        alloc.setup_cab(cab_start_addr, cab_blks);
    }

    // Format single volume (id=1, "root", no quota/reserve).
    // Each volume gets its own omap for independent snapshots.
    let mut vol_omap = ObjectMap::new(crate::omap::OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut vol_omap, 1, "root", 0, 0)
        .map_err(|e| format!("format volume: {}", e))?;
    vol.sync_record();

    // Flush per-volume omap to persist B-tree nodes.
    vol_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush volume omap: {}", e))?;

    // Update volume record with per-volume omap state.
    vol.record.omap_root = vol_omap.root();
    vol.record.next_oid = vol_omap.next_oid();

    // Create container-level omap for catalog B-trees.
    let mut container_omap = ObjectMap::new(crate::omap::OID_FIRST).plain();

    // Create volume catalog and register the root volume.
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record)
        .map_err(|e| format!("insert volume into catalog: {}", e))?;

    // Flush container omap to persist catalog node mappings.
    container_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // Build superblock.
    let mut sb = Superblock::new(
        block_count, bitmap_start, bitmap_blocks,
        refcount_start, refcount_blocks,
    );
    // Legacy single-volume fields (backward compat).
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = vol_omap.root();
    sb.next_oid = vol_omap.next_oid();
    // Multi-volume catalog.
    sb.volume_catalog_root = catalog.root();
    // Container omap.
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.cab_start = cab_start_addr;
    sb.cab_block_count = cab_blks;
    sb.sampling_factor = sampling_factor;

    // Flush allocator (bitmap + refcount tree + CIB) to disk.
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();

    // Commit checkpoint (writes to both slots on first format).
    checkpoint::checkpoint_format(&mut dev, &sb)
        .map_err(|e| format!("checkpoint: {}", e))?;

    dev.sync().map_err(|e| format!("sync: {}", e))?;

    Ok(())
}

/// Format a new encrypted container image with a single "root" volume.
///
/// Same as `mkfs` but generates a VEK and a volume UUID, wraps the VEK into
/// slot 0 of a v2 per-volume keybag (`VolumeKeybag`, `encryption_mode = 3`),
/// and records the keybag's whereabouts in the container keybag (CKB) the
/// superblock points at. Four blocks carry the hierarchy: VKB primary +
/// mirror, CKB primary + mirror — a torn write takes out at most one copy of
/// either, and the CKB holds no key material, only locators and the VEK
/// receipt. The VEK is installed into BlockDevice before writing volume data
/// blocks, so all data blocks are encrypted transparently on disk.
pub fn mkfs_encrypted(image_path: &str, block_count: u64, passphrase: &[u8]) -> Result<(), String> {
    use crate::crypto::{vek_id, CkbEntry, ContainerKeybag, VolumeKeybag, Vek,
                        SLOT_KIND_PASSPHRASE};
    use rand::RngCore;

    if block_count < 128 {
        return Err("minimum 128 blocks required for encrypted images".into());
    }

    let mut dev = BlockDevice::create(
        std::path::Path::new(image_path), block_count,
    ).map_err(|e| format!("create device: {}", e))?;

    // Layout: [checkpoint:64][bitmap:N][CIB:M][CAB:K][data...]
    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(block_count);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(block_count);
    let cab_blks = cab_blocks_needed(cib_blocks);
    let cab_start_addr = if cab_blks > 0 { cib_start + cib_blocks } else { 0 };
    let refcount_start = cib_start + cib_blocks + cab_blks;
    let refcount_blocks = refcount_blocks_needed(block_count);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + cab_blks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, block_count, cib_start);

    // Reserve metadata blocks (checkpoint slots + bitmap + CIB + CAB + refcount).
    // By address: these live at fixed offsets, and alloc() would spread them
    // across chunks, leaving the real metadata region marked free.
    for addr in 0..metadata_blocks {
        alloc.reserve(addr).map_err(|e| format!("reserve metadata: {}", e))?;
    }

    // Set up CAB if volume is large enough.
    if cab_blks > 0 {
        alloc.setup_cab(cab_start_addr, cab_blks);
    }

    // Create the v2 key hierarchy: a fresh VEK and volume UUID, the VEK
    // wrapped into slot 0 of a VolumeKeybag under the passphrase. The volume
    // UUID salts every slot's KDF, so key material can never be lifted across
    // volumes.
    let vek = Vek::generate();
    let mut volume_uuid = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut volume_uuid);
    let mut vkb = VolumeKeybag::new(volume_uuid);
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    vkb.slots_mut()[0]
        .fill(&volume_uuid, &vek, passphrase, SLOT_KIND_PASSPHRASE, b"", created)
        .map_err(|e| format!("create keybag: {}", e))?;
    vkb.vek_id = vek_id(&volume_uuid, &vek);
    vkb.set_generation(1);

    // Allocate four blocks: VKB primary + mirror, CKB primary + mirror. They
    // are in the data area, so they would be encrypted when written through
    // the volume slot. We write them BEFORE installing the VEK (and via the
    // container slot) so the keybags are stored as plaintext on disk —
    // readable without the key, which is the whole point of a keybag.
    let keybag_block = alloc.alloc().map_err(|e| format!("alloc keybag block: {}", e))?;
    let vkb_mirror = alloc.alloc().map_err(|e| format!("alloc keybag mirror: {}", e))?;
    let ckb_block = alloc.alloc().map_err(|e| format!("alloc container keybag: {}", e))?;
    let ckb_mirror = alloc.alloc().map_err(|e| format!("alloc container keybag mirror: {}", e))?;

    // Write both VKB copies (plaintext — no VEK installed yet).
    let vkb_data = vkb.to_block();
    dev.write_block_plain(keybag_block, &vkb_data)
        .map_err(|e| format!("write keybag: {}", e))?;
    dev.write_block_plain(vkb_mirror, &vkb_data)
        .map_err(|e| format!("write keybag mirror: {}", e))?;

    // The container keybag: one entry locating this volume's VKB pair plus
    // the VEK receipt. Written to both of its blocks.
    let mut ckb = ContainerKeybag::new();
    ckb.set_generation(1);
    ckb.upsert(CkbEntry {
        volume_uuid,
        vkb_block: keybag_block,
        vkb_mirror,
        vkb_generation: vkb.generation(),
        vek_id: vkb.vek_id,
        flags: 0,
    });
    let ckb_data = ckb.to_block();
    dev.write_block_plain(ckb_block, &ckb_data)
        .map_err(|e| format!("write container keybag: {}", e))?;
    dev.write_block_plain(ckb_mirror, &ckb_data)
        .map_err(|e| format!("write container keybag mirror: {}", e))?;

    // Encryption boundary: the container-layout frontier — the first block
    // past the fixed metadata region. The four keybag blocks live at or above
    // it (pool allocations) and went out through the container slot
    // (`write_block_plain`), so neither the cross-check nor the polarity
    // audit has anything to say about them; everything below the frontier is
    // container metadata by construction. Deriving it from the keybag block
    // instead would tie the boundary to wherever the allocator happened to
    // put the VKB — the migrated-volume bug `container_data_frontier`
    // documents. The boundary feeds only the transitional cross-check and
    // the polarity audit — no I/O decision reads it (the key ring decides).
    let encrypt_start = metadata_blocks;
    debug_assert_eq!(encrypt_start, container_data_frontier(block_count),
        "mkfs reserves exactly the fixed region the frontier recomputes");

    // Install VEK so all subsequent volume-class writes are encrypted.
    dev.set_encryption_key(vek, encrypt_start);

    // Format single volume (id=1, "root", no quota/reserve, encrypted).
    let mut vol_omap = ObjectMap::new(crate::omap::OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut vol_omap, 1, "root", 0, 0)
        .map_err(|e| format!("format volume: {}", e))?;
    vol.sync_record();

    // Flush per-volume omap.
    vol_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush volume omap: {}", e))?;

    // Update volume record with omap state + encryption.
    vol.record.omap_root = vol_omap.root();
    vol.record.next_oid = vol_omap.next_oid();
    vol.record.encrypted = true;
    vol.record.keybag_block = keybag_block;
    vol.record.encryption_mode = 3;
    vol.record.volume_uuid = volume_uuid;
    vol.record.vkb_mirror = vkb_mirror;

    dev.sync().map_err(|e| format!("sync encrypted data: {}", e))?;

    // Create container-level omap for catalog B-trees.
    let mut container_omap = ObjectMap::new(crate::omap::OID_FIRST).plain();

    // Create volume catalog and register the root volume.
    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record)
        .map_err(|e| format!("insert volume into catalog: {}", e))?;

    // Flush container omap to persist catalog node mappings.
    container_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // Build superblock (always unencrypted — block 0).
    let mut sb = Superblock::new(
        block_count, bitmap_start, bitmap_blocks,
        refcount_start, refcount_blocks,
    );
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = vol_omap.root();
    sb.next_oid = vol_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.cab_start = cab_start_addr;
    sb.cab_block_count = cab_blks;
    // The container-keybag locator: where the CKB lives, which generation the
    // checkpoint vouches for, and the CRC of its bytes — the audit in fsck
    // checks this on every run.
    sb.ckb_block = ckb_block;
    sb.ckb_mirror = ckb_mirror;
    sb.ckb_generation = ckb.generation();
    sb.ckb_crc32c = crate::checksum::crc32c(&ckb_data);

    // Flush allocator (writes bitmap + CIB + CAB blocks as plaintext).
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();

    // Commit checkpoint (written to blocks 0..63 — always unencrypted).
    checkpoint::checkpoint_format(&mut dev, &sb)
        .map_err(|e| format!("checkpoint: {}", e))?;

    dev.sync().map_err(|e| format!("sync: {}", e))?;

    Ok(())
}

/// Format a new engram-fs image with per-file encryption.
///
/// Like `mkfs_encrypted()` but sets `encryption_mode = 2`. Each file gets its
/// own encryption key (FEK) derived from the volume VEK + a random per-file
/// encryption_id. Data blocks are NOT encrypted at the BlockDevice layer —
/// encryption/decryption happens at the Volume read/write layer instead.
pub fn mkfs_per_file_encrypted(image_path: &str, block_count: u64, passphrase: &[u8]) -> Result<(), String> {
    use crate::crypto::Keybag;

    if block_count < 128 {
        return Err("minimum 128 blocks required for encrypted images".into());
    }

    let mut dev = BlockDevice::create(
        std::path::Path::new(image_path), block_count,
    ).map_err(|e| format!("create device: {}", e))?;

    // Layout: [checkpoint:64][bitmap:N][CIB:M][CAB:K][data...]
    let bitmap_start = FIRST_DATA_BLOCK;
    let bitmap_blocks = bitmap_blocks_needed(block_count);
    let cib_start = bitmap_start + bitmap_blocks;
    let cib_blocks = cib_blocks_needed(block_count);
    let cab_blks = cab_blocks_needed(cib_blocks);
    let cab_start_addr = if cab_blks > 0 { cib_start + cib_blocks } else { 0 };
    let refcount_start = cib_start + cib_blocks + cab_blks;
    let refcount_blocks = refcount_blocks_needed(block_count);
    let metadata_blocks = FIRST_DATA_BLOCK + bitmap_blocks + cib_blocks + cab_blks + refcount_blocks;

    let mut alloc = Allocator::new(bitmap_start, refcount_start, block_count, cib_start);

    // Reserve metadata blocks (fixed layout — see mkfs()).
    for addr in 0..metadata_blocks {
        alloc.reserve(addr).map_err(|e| format!("reserve metadata: {}", e))?;
    }

    if cab_blks > 0 {
        alloc.setup_cab(cab_start_addr, cab_blks);
    }

    // Create keybag: generate VEK, encrypt with passphrase.
    let (keybag, _vek) = Keybag::create(passphrase)
        .map_err(|e| format!("create keybag: {}", e))?;

    // Allocate keybag block. Written as plaintext (no device-level encryption).
    let keybag_block = alloc.alloc().map_err(|e| format!("alloc keybag block: {}", e))?;
    let keybag_data = keybag.to_block();
    dev.write_block_plain(keybag_block, &keybag_data)
        .map_err(|e| format!("write keybag: {}", e))?;

    // NOTE: No dev.set_encryption_key() — per-file mode does NOT use
    // device-level encryption. Each file encrypts at the Volume layer.

    // Format single volume (id=1, "root", no quota/reserve).
    let mut vol_omap = ObjectMap::new(crate::omap::OID_FIRST);
    let mut vol = Volume::format_with_omap(&mut dev, &mut alloc, &mut vol_omap, 1, "root", 0, 0)
        .map_err(|e| format!("format volume: {}", e))?;
    vol.sync_record();

    vol_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush volume omap: {}", e))?;

    // Mark volume as per-file encrypted.
    vol.record.omap_root = vol_omap.root();
    vol.record.next_oid = vol_omap.next_oid();
    vol.record.encrypted = true;
    vol.record.keybag_block = keybag_block;
    vol.record.encryption_mode = 2;

    // Create container-level omap for catalog B-trees.
    let mut container_omap = ObjectMap::new(crate::omap::OID_FIRST).plain();

    let mut catalog = VolumeCatalog::new();
    catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record)
        .map_err(|e| format!("insert volume into catalog: {}", e))?;

    container_omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // Build superblock (always unencrypted — block 0).
    let mut sb = Superblock::new(
        block_count, bitmap_start, bitmap_blocks,
        refcount_start, refcount_blocks,
    );
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = vol_omap.root();
    sb.next_oid = vol_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.cib_start = cib_start;
    sb.cib_block_count = cib_blocks;
    sb.cab_start = cab_start_addr;
    sb.cab_block_count = cab_blks;

    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();

    checkpoint::checkpoint_format(&mut dev, &sb)
        .map_err(|e| format!("checkpoint: {}", e))?;

    dev.sync().map_err(|e| format!("sync: {}", e))?;

    Ok(())
}

/// Unlock an encrypted volume by reading its keybag and deriving the VEK.
///
/// If the volume is not encrypted, does nothing and returns Ok(None).
/// If encrypted with volume-wide mode (encryption_mode 1 or 3), installs the
/// VEK into the BlockDevice for transparent I/O encryption and returns
/// Ok(None). If encrypted with per-file mode (encryption_mode 2 or 4), returns
/// Ok(Some(vek)) so the caller can install it into the Volume via
/// `set_per_file_vek()`.
///
/// Modes 0/1/2 read the v1 single-credential keybag; modes 3/4 the v2
/// per-volume hierarchy (`unlock_v2`).
pub fn unlock_volume(
    dev: &BlockDevice,
    record: &VolumeRecord,
    passphrase: &[u8],
) -> Result<Option<crate::crypto::Vek>, String> {
    use crate::crypto::Keybag;
    use crate::block::zero_block;

    if !record.encrypted || record.keybag_block == 0 {
        return Ok(None);
    }

    if record.encryption_mode >= 3 {
        return unlock_v2(dev, record, passphrase);
    }

    // Volume-wide mode encrypts through the device, so the device has to know
    // the image is encrypted whether or not this call succeeds — a wrong
    // passphrase must not leave it willing to write volume data in the clear.
    if record.encryption_mode != 2 {
        dev.register_volume_locked(&record.name, record.keybag_block + 1);
    }

    // Read keybag block (plaintext — keybag is never encrypted on disk).
    let mut kb_block = zero_block();
    dev.read_block_plain(record.keybag_block, &mut kb_block)
        .map_err(|e| format!("read keybag: {}", e))?;

    let keybag = Keybag::from_block(&kb_block)
        .map_err(|e| format!("parse keybag: {}", e))?;

    let vek = keybag.unlock(passphrase)
        .map_err(|e| format!("unlock keybag: {}", e))?;

    if record.encryption_mode == 2 {
        // Per-file encryption: return VEK for the caller to install in Volume.
        // No BlockDevice encryption — each file encrypts/decrypts at the Volume layer.
        Ok(Some(vek))
    } else {
        // Volume-wide encryption: install VEK in BlockDevice.
        let encrypt_start = record.keybag_block + 1;
        dev.set_encryption_key(vek, encrypt_start);
        Ok(None)
    }
}

/// Read a v2 volume keybag, mirror-resilient: both blocks are tried, a copy
/// that does not read or parse is skipped, and when BOTH parse the
/// HIGHER-generation keybag wins (ties go to the primary). Highest-generation
/// wins is the same rule `VolumeKeybag::from_block` applies across the
/// in-block copies, and it has to hold across blocks too: a rekey crash can
/// persist any subset of the four keybag blocks, and first-valid-wins would
/// resurrect the older keybag whenever the primary survived. Every v2
/// consumer (unlock, rekey, `key status`) goes through here so the rule lives
/// in exactly one place (FINDING 2).
pub fn read_volume_keybag(
    dev: &BlockDevice,
    primary: BlockAddress,
    mirror: BlockAddress,
) -> Result<crate::crypto::VolumeKeybag, String> {
    use crate::block::zero_block;
    use crate::crypto::VolumeKeybag;

    let mut best: Option<VolumeKeybag> = None;
    for addr in [primary, mirror] {
        if addr == 0 || addr == crate::block::BLOCK_ADDR_INVALID {
            continue;
        }
        let mut block = zero_block();
        if dev.read_block_plain(addr, &mut block).is_err() {
            continue;
        }
        if let Ok(parsed) = VolumeKeybag::from_block(&block) {
            let replace = match &best {
                None => true,
                Some(b) => parsed.generation() > b.generation(),
            };
            if replace {
                best = Some(parsed);
            }
        }
    }
    best.ok_or_else(|| format!(
        "parse keybag: no valid copy at primary {} or mirror {}",
        primary, mirror))
}

/// Read the container keybag the superblock points at, mirror-resilient with
/// the same highest-generation-wins rule as `read_volume_keybag`: a rekey
/// crash can leave `sb.ckb_block` and `sb.ckb_mirror` a generation apart, and
/// the watermark check in `unlock_v2` is only as strong as the NEWER of them.
pub fn read_container_keybag(
    dev: &BlockDevice,
    sb: &Superblock,
) -> Result<crate::crypto::ContainerKeybag, String> {
    use crate::block::zero_block;
    use crate::crypto::ContainerKeybag;

    let mut best: Option<ContainerKeybag> = None;
    for addr in [sb.ckb_block, sb.ckb_mirror] {
        if addr == 0 || addr == crate::block::BLOCK_ADDR_INVALID {
            continue;
        }
        let mut block = zero_block();
        if dev.read_block_plain(addr, &mut block).is_err() {
            continue;
        }
        if let Ok(parsed) = ContainerKeybag::from_block(&block) {
            let replace = match &best {
                None => true,
                Some(b) => parsed.generation() > b.generation(),
            };
            if replace {
                best = Some(parsed);
            }
        }
    }
    best.ok_or_else(|| format!(
        "parse container keybag: no valid copy at primary {} or mirror {}",
        sb.ckb_block, sb.ckb_mirror))
}

/// The encryption boundary for a v2 (`encryption_mode >= 3`) volume: the
/// first block past the fixed container-metadata region
/// [checkpoint | bitmap | CIB | CAB | refcount] — the same formula mkfs
/// reserves as `metadata_blocks`.
///
/// Mode 3 must derive the boundary from the container LAYOUT, never from the
/// keybag block: `run_migrate` allocates the VKB from the free pool, so
/// `keybag_block + 1` lands mid-data-area, above blocks that already hold
/// volume data (debug builds then trip the fixed-plaintext-region
/// cross-check on ordinary writes, and the polarity audit scans the wrong
/// range in every build). The load-bearing invariant is that NO pool block
/// sits below the frontier: mkfs reserves `0..metadata_blocks`, so every
/// block a volume can ever own — including the v1 keybag block migrate frees
/// back into the pool — is at or above it, and the frontier is stable across
/// migrate because the fixed region never moves. On single-chunk v1-shaped
/// layouts (up to 32768 blocks) the v1 keybag is in fact the FIRST pool
/// allocation, making the frontier exactly `keybag_block`, one below v1's
/// old `keybag_block + 1` boundary; on larger images `best_chunk` may place
/// it higher, and only the universal invariant carries.
///
/// The boundary feeds only the transitional cross-check in
/// `BlockDevice::flush_dirty_locked` and fsck's polarity audit; no I/O
/// decision reads it (the key ring decides).
pub fn container_data_frontier(block_count: u64) -> u64 {
    let cib_blocks = cib_blocks_needed(block_count);
    FIRST_DATA_BLOCK
        + bitmap_blocks_needed(block_count)
        + cib_blocks
        + cab_blocks_needed(cib_blocks)
        + refcount_blocks_needed(block_count)
}

/// Unlock a v2 (encryption_mode >= 3) volume through its `VolumeKeybag`.
///
/// A record whose `volume_uuid` is known and disagrees with the keybag's is
/// rejected: the locator pointed at another volume's keybag, and silently
/// deriving a key from it would decrypt to garbage rather than fail.
///
/// The CKB entry's `vkb_generation` is a rollback WATERMARK, enforced here:
/// a VKB older than the watermark was rolled back (an old backup restored,
/// or writes lost), and the passphrase it still honours is a revoked one.
/// The check is skipped when the CKB cannot be read or carries no entry for
/// this volume — by design a volume still opens through its record when the
/// container keybag is lost, and fsck reports that loss.
///
/// The wrong-passphrase error starts with "unlock keybag" so ctl maps it to
/// ENG-E-0803 exactly like the v1 path; the rollback refusal deliberately
/// does NOT — a rolled-back keybag is not a wrong passphrase.
fn unlock_v2(
    dev: &BlockDevice,
    record: &VolumeRecord,
    passphrase: &[u8],
) -> Result<Option<crate::crypto::Vek>, String> {
    // The committed superblock, recovered once: it carries the CKB locator
    // the watermark check needs, and its `block_count` — not the device's —
    // sizes the layout frontier, so a device/image size disagreement cannot
    // silently shift the boundary. Recovery failure falls back to the
    // device's count; the frontier is advisory (the key ring decides I/O).
    let sb = crate::checkpoint::checkpoint_recover(dev).ok();
    let frontier = container_data_frontier(match &sb {
        Some(sb) => sb.block_count,
        None => dev.block_count(),
    });

    // Same rule as the v1 path: the device must learn the volume is locked
    // whether or not the unlock succeeds.
    if record.encryption_mode != 4 {
        dev.register_volume_locked(&record.name, frontier);
    }

    let vkb = read_volume_keybag(dev, record.keybag_block, record.vkb_mirror)?;

    if record.volume_uuid != [0; 16] && vkb.volume_uuid != record.volume_uuid {
        return Err(format!(
            "parse keybag: keybag at {} belongs to a different volume",
            record.keybag_block));
    }

    // The watermark.
    if record.volume_uuid != [0; 16] {
        let watermark = sb.as_ref()
            .and_then(|sb| read_container_keybag(dev, sb).ok())
            .and_then(|ckb| ckb.find(&record.volume_uuid)
                .map(|(_, e)| e.vkb_generation));
        if let Some(watermark) = watermark {
            if vkb.generation() < watermark {
                return Err(format!(
                    "keybag at block {} is generation {} but the container \
                     keybag records generation {} for this volume: the keybag \
                     was rolled back (an old backup or lost writes) and the \
                     passphrase it still honours is revoked. Restore the \
                     newer keybag; the volume stays closed until then",
                    record.keybag_block, vkb.generation(), watermark));
            }
        }
    }

    let (_slot, vek) = vkb.unlock(passphrase)
        .map_err(|e| format!("unlock keybag: {}", e))?;

    if record.encryption_mode == 4 {
        // Per-file v2: return the VEK for the Volume layer, as in mode 2.
        Ok(Some(vek))
    } else {
        // Volume-wide v2: install in the BlockDevice. The frontier feeds only
        // the transitional cross-check and the polarity audit; encryption
        // itself is decided by the key ring.
        dev.set_encryption_key(vek, frontier);
        Ok(None)
    }
}

/// Load or create the container-level omap from superblock fields.
///
/// The container omap routes snapshot catalog and volume catalog B-tree nodes.
/// If the superblock has no container_omap_root (freshly formatted or pre-v8),
/// returns a new empty omap.
pub fn load_container_omap(sb: &Superblock) -> ObjectMap {
    // Container metadata: the mount enumerates volumes through this omap
    // before it has a passphrase to unlock any of them with.
    if sb.container_omap_root != 0 {
        ObjectMap::with_root(sb.container_omap_root, sb.container_omap_next_oid).plain()
    } else {
        ObjectMap::new(crate::omap::OID_FIRST).plain()
    }
}

/// Compute the sum of reserve_blocks for all volumes other than `exclude_id`.
/// Returns 0 if no catalog exists or on error.
pub fn compute_other_reserves(dev: &BlockDevice, sb: &Superblock, exclude_id: u64) -> u64 {
    if sb.volume_catalog_root == 0 {
        return 0;
    }
    let container_omap = load_container_omap(sb);
    let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    match catalog.list(dev, &container_omap) {
        Ok(vols) => vols.iter()
            .filter(|v| v.volume_id != exclude_id)
            .map(|v| v.reserve_blocks)
            .sum(),
        Err(_) => 0,
    }
}

/// Load a volume and its omap from the container.
///
/// If `volume_catalog_root != 0`, loads from the volume catalog by name.
/// Otherwise falls back to legacy superblock fields (single-volume mode).
/// `versioned`: if true, opens volume with always-CoW B-tree (for read-write).
pub fn load_volume(
    dev: &BlockDevice,
    sb: &Superblock,
    volume_name: &str,
    _versioned: bool,
) -> Result<(VolumeRecord, ObjectMap), String> {
    if sb.volume_catalog_root != 0 {
        // Multi-volume mode: look up by name in catalog.
        let container_omap = load_container_omap(sb);
        let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        let record = catalog.lookup_by_name(dev, &container_omap, volume_name)
            .map_err(|e| format!("volume lookup '{}': {}", volume_name, e))?;

        // The device learns the container is encrypted from the CATALOG, not
        // from a successful unlock. Any volume in it being encrypted is
        // enough: `encrypt_start` is device-wide, so a tool that opens the
        // image and writes without unlocking would otherwise put volume-class
        // blocks on the platter in the clear and report success. It now hits
        // KeyMissing at the flush instead.
        //
        // This is how `volume create` on an encrypted container was writing
        // the new volume's omap and directory nodes unencrypted: it takes no
        // passphrase, so nothing ever called unlock_volume.
        if let Ok(all) = catalog.list(dev, &container_omap) {
            // Per-file modes (v1 mode 2, v2 mode 4) are excluded like
            // `volume_wide_encrypted_volumes` in main.rs: their VEK is handed
            // to the Volume layer and never installed in the device
            // (`unlock_v2` calls no `set_encryption_key` for mode 4), so a
            // device slot registered Locked here would stay Locked forever.
            // Mode 4 has no producer yet — the predicate must agree anyway.
            if let Some(enc) = all.iter().find(|r| r.encrypted
                && r.encryption_mode != 2 && r.encryption_mode != 4)
            {
                // v2 volumes bound the fixed region by the container layout
                // (`container_data_frontier`, sized from the superblock's
                // block_count — the value the layout was actually built
                // from) — their keybag block sits in the data pool and says
                // nothing about the boundary. v1 keeps its historical
                // `keybag_block + 1`.
                let boundary = if enc.encryption_mode >= 3 {
                    container_data_frontier(sb.block_count)
                } else {
                    enc.keybag_block + 1
                };
                dev.register_volume_locked(&enc.name, boundary);
            }
        }

        // The omap on the volume's own slot, like the Volume built from this
        // record. This is the long-lived omap `set_key_id`'s doc says its
        // holder must bind — and no holder did: in a mixed container the
        // plaintext volume's inode tree sat on the container slot while its
        // omap nodes entered the cache on slot 1, which `register_volume_locked`
        // above had just locked for the encrypted sibling. The flush pre-scan
        // then refused every checkpoint, so a FUSE session accepted writes,
        // served them back, and lost all of them at unmount.
        let omap = if record.omap_root != 0 {
            ObjectMap::with_root(record.omap_root, record.next_oid).keyed(record.key_slot())
        } else {
            ObjectMap::new(crate::omap::OID_FIRST).keyed(record.key_slot())
        };
        Ok((record, omap))
    } else {
        // Legacy single-volume mode: reconstruct from superblock fields.
        let record = VolumeRecord {
            volume_id: 1,
            name: "root".to_string(),
            inode_tree_root: sb.volume_root,
            next_inode_id: sb.next_inode_id,
            quota_blocks: 0,
            reserve_blocks: 0,
            used_blocks: sb.used_blocks,
            created: 0,
            modified: 0,
            omap_root: sb.omap_root,
            next_oid: sb.next_oid,
        encrypted: false,
        keybag_block: 0,
    encryption_mode: 0,
    volume_uuid: [0; 16],
    vkb_mirror: 0,
        };
        let omap = if sb.omap_root != 0 {
            ObjectMap::with_root(sb.omap_root, sb.next_oid)
        } else {
            ObjectMap::new(crate::omap::OID_FIRST)
        };
        Ok((record, omap))
    }
}

/// Populate a container image with test files for FUSE validation.
///
/// Opens an existing image (created by `mkfs`), adds test files and
/// a subdirectory, then commits a clean checkpoint.
///
/// Creates:
///   /hello.txt          — small text file (< 1 block)
///   /multiblock.bin     — 10KB file (spans 3 blocks)
///   /exact.bin          — exactly 1 block (4096 bytes)
///   /docs/              — subdirectory
///   /docs/readme.txt    — file inside subdirectory
pub fn populate_test_data(image_path: &str) -> Result<(), String> {
    use crate::inode::InodeType;

    let mut dev = BlockDevice::open(std::path::Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;

    let sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;

    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    // Load volume from catalog or legacy superblock.
    let (record, omap) = load_volume(&dev, &sb, "root", false)?;
    // Versioned tree: every omap-routed mutation must CoW its nodes, or the
    // old ones are freed while the volume catalog still points at them.
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let mut omap = omap;

    // 1) /hello.txt — small text file
    let hello = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File)
        .map_err(|e| format!("create hello.txt inode: {}", e))?;
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, hello.id, b"Hello from engram-fs!\n")
        .map_err(|e| format!("write hello.txt: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "hello.txt", hello.id, InodeType::File)
        .map_err(|e| format!("add hello.txt entry: {}", e))?;
    // Xattr so the kernel driver's getxattr/listxattr have something to read.
    vol.set_xattr_with_omap(&mut dev, &mut alloc, &mut omap, hello.id,
        "user.demo", b"kernel-xattr-test", 0)
        .map_err(|e| format!("set hello.txt xattr: {}", e))?;
    eprintln!("  created /hello.txt (inode {}, xattr user.demo)", hello.id);

    // 2) /multiblock.bin — 10KB pattern file (3 blocks)
    let multi = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File)
        .map_err(|e| format!("create multiblock.bin inode: {}", e))?;
    let mut pattern = Vec::with_capacity(10_000);
    for i in 0..10_000u32 {
        pattern.push((i % 256) as u8);
    }
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, multi.id, &pattern)
        .map_err(|e| format!("write multiblock.bin: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "multiblock.bin", multi.id, InodeType::File)
        .map_err(|e| format!("add multiblock.bin entry: {}", e))?;
    eprintln!("  created /multiblock.bin (inode {}, {} bytes)", multi.id, pattern.len());

    // 3) /exact.bin — exactly 1 block
    let exact = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File)
        .map_err(|e| format!("create exact.bin inode: {}", e))?;
    let exact_data = vec![0xEEu8; BLOCK_SIZE];
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, exact.id, &exact_data)
        .map_err(|e| format!("write exact.bin: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "exact.bin", exact.id, InodeType::File)
        .map_err(|e| format!("add exact.bin entry: {}", e))?;
    eprintln!("  created /exact.bin (inode {}, {} bytes)", exact.id, BLOCK_SIZE);

    // 4) /docs/ — subdirectory
    let docs = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::Directory)
        .map_err(|e| format!("create docs dir inode: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, crate::inode::ROOT_INODE,
        "docs", docs.id, InodeType::Directory)
        .map_err(|e| format!("add docs entry: {}", e))?;
    eprintln!("  created /docs/ (inode {})", docs.id);

    // 5) /docs/readme.txt — file in subdirectory
    let readme = vol.create_inode_with_omap(&mut dev, &mut alloc, &mut omap, InodeType::File)
        .map_err(|e| format!("create readme.txt inode: {}", e))?;
    vol.write_file_with_omap(&mut dev, &mut alloc, &mut omap, readme.id,
        b"This is the readme inside /docs.\nLine 2.\n")
        .map_err(|e| format!("write readme.txt: {}", e))?;
    vol.add_dir_entry_with_omap(&mut dev, &mut alloc, &mut omap, docs.id,
        "readme.txt", readme.id, InodeType::File)
        .map_err(|e| format!("add docs/readme.txt entry: {}", e))?;
    eprintln!("  created /docs/readme.txt (inode {})", readme.id);

    // Persist: sync volume record, flush allocator, checkpoint.
    vol.sync_record();

    let mut sb = sb; // make mutable for checkpoint update
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    omap.flush(&mut dev, &mut alloc)
        .map_err(|e| format!("flush omap: {}", e))?;
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();

    // The volume catalog is the authority on multi-volume images: leaving it
    // pointing at the pre-mutation roots makes those blocks reachable to fsck
    // while the omap flush has already freed them (use-after-free), and the
    // written data invisible on the next mount.
    if sb.volume_catalog_root != 0 {
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut container_omap = load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record)
            .map_err(|e| format!("update volume catalog: {}", e))?;
        container_omap.flush(&dev, &mut alloc)
            .map_err(|e| format!("flush container omap: {}", e))?;
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
    }

    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    dev.sync().map_err(|e| format!("sync: {}", e))?;

    eprintln!("Populate complete. Checkpoint committed.");
    Ok(())
}

// ── Volume management (create / delete / list) ──────────────────────

/// Create a new volume in the container.
///
/// Opens the image offline, allocates a new per-volume omap + inode tree,
/// inserts the record into the VolumeCatalog, then checkpoints.
///
/// Reserve enforcement: `sum(all_reserves) + new_reserve <= total_data_blocks`.
pub fn volume_create(
    image_path: &str,
    name: &str,
    quota_blocks: u64,
    reserve_blocks: u64,
    passphrase: Option<&[u8]>,
) -> Result<(), String> {
    use std::path::Path;

    let mut dev = BlockDevice::open(Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let mut sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    // Require multi-volume mode (volume_catalog_root != 0).
    if sb.volume_catalog_root == 0 {
        return Err("image has no volume catalog — reformat with latest mkfs".into());
    }

    let mut container_omap = load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);

    // Refuse a PLAINTEXT volume inside an encrypted container, rather than
    // quietly adding one. `--passphrase` is the way past this now: it gives
    // the new volume its own VEK and keybag, which is what the paragraph
    // below said was the real fix.
    //
    // This command takes no passphrase and has no encryption path: it builds a
    // VolumeRecord with `encrypted: false` and no keybag, so the new volume's
    // omap, directory nodes and user data all went to the platter in the
    // clear, in an image whose whole point is that they do not. Measured on a
    // fresh `mkfs --encrypt`: volume 1's omap root reads as ciphertext, volume
    // 2's reads as a plain B-tree node.
    //
    // It got worse downstream. The device key comes from the root volume's
    // keybag, so fsck cannot walk the new volume at all, counts its live
    // blocks as orphans, and `fsck --repair --yes` frees them — 24 blocks in
    // one measured case, 165 in a three-volume image, whose volumes then
    // returned EIO on every access.
    //
    // Giving the volume its own keybag is the real fix and it is a feature,
    // not a guard — `--passphrase` is that feature. Without one, this still
    // says so.
    if passphrase.is_none() {
        if let Ok(existing) = catalog.list(&dev, &container_omap) {
            if let Some(enc) = existing.iter().find(|r| r.encrypted && r.encryption_mode != 2) {
                return Err(format!(
                    "cannot add a plaintext volume to an encrypted container: volume \
                     '{}' uses volume-wide encryption, so '{}' would be written in \
                     the clear inside it. Pass --passphrase to give '{}' its own key",
                    enc.name, name, name));
            }
        }
    } else {
        // An encrypted volume needs the v2 hierarchy, and creating one plants
        // a container keybag. On a container still on v1 that CKB is a trap:
        // `migrate` reads sb.ckb_block != 0 as "already migrated" and refuses
        // forever, locking the v1 volume out of the upgrade path. Demand the
        // migration first — it is one command and it keeps the container in
        // exactly one key regime at a time.
        if let Ok(existing) = catalog.list(&dev, &container_omap) {
            if let Some(v1) = existing.iter().find(|r|
                r.encrypted && r.encryption_mode < 2 && r.keybag_block != 0)
            {
                return Err(format!(
                    "volume '{}' still uses the v1 key hierarchy; run \
                     `engram-fs migrate` first, then create '{}'",
                    v1.name, name));
            }
        }
        // The CKB holds 16 entries and this refusal must land before a single
        // block is written: the full-table failure used to be discovered by
        // `upsert` returning None AFTER the volume existed, which left it
        // created, reported as encrypted, and permanently absent from the
        // rollback watermark.
        if sb.ckb_block != 0 {
            let ckb = read_container_keybag(&dev, &sb)?;
            let used = ckb.entries().iter().filter(|e| !e.is_empty()).count();
            if used >= crate::crypto::CKB_MAX_ENTRIES {
                return Err(format!(
                    "container keybag is full ({} of {} entries): no more \
                     encrypted volumes can be added to this container",
                    used, crate::crypto::CKB_MAX_ENTRIES));
            }
        }
    }

    // Check for duplicate name.
    if catalog.lookup_by_name(&dev, &container_omap, name).is_ok() {
        return Err(format!("volume '{}' already exists", name));
    }

    // Reserve enforcement: sum of all existing reserves + new must fit.
    if reserve_blocks > 0 {
        let volumes = catalog.list(&dev, &container_omap)
            .map_err(|e| format!("list volumes: {}", e))?;
        let total_reserves: u64 = volumes.iter().map(|v| v.reserve_blocks).sum();
        // Reserves must fit within the total block pool.
        if total_reserves + reserve_blocks > sb.block_count {
            return Err(format!(
                "reserve over-commitment: existing reserves ({}) + new ({}) > total blocks ({})",
                total_reserves, reserve_blocks, sb.block_count,
            ));
        }
    }

    let next_id = catalog.next_volume_id(&dev, &container_omap)
        .map_err(|e| format!("next volume id: {}", e))?;

    // The new volume's key, decided BEFORE anything of the volume is written.
    // A volume's blocks carry the key they were written under; there is no
    // rebinding a tree after its first node exists.
    //
    // The VEK is fresh random and belongs to this volume alone. Two volumes
    // created with the same passphrase get different VEKs: the passphrase
    // opens a keyslot, the keyslot unwraps a KEK, the KEK unwraps the VEK,
    // and each of those is generated per volume. Sharing a credential is not
    // sharing a key.
    let mut new_keybag = None;
    let vol_key = match passphrase {
        // Unchanged: a plaintext volume in a plaintext container. The ring is
        // empty there, so slot 1 and the container slot are the same thing —
        // this stays on the default so nothing about the existing path moves.
        None => crate::block::KEY_VOLUME_DEFAULT,
        Some(pass) => {
            use rand::RngCore;
            if pass.is_empty() {
                return Err("passphrase must not be empty".into());
            }
            let mut volume_uuid = [0u8; 16];
            rand::rngs::OsRng.fill_bytes(&mut volume_uuid);
            let vek = crate::crypto::Vek::generate();
            let created = crate::inode::now_ns();

            let mut vkb = crate::crypto::VolumeKeybag::new(volume_uuid);
            vkb.set_generation(1);
            vkb.slots_mut()[0]
                .fill(&volume_uuid, &vek, pass,
                      crate::crypto::SLOT_KIND_PASSPHRASE, b"", created)
                .map_err(|e| format!("fill keyslot: {}", e))?;
            vkb.vek_id = crate::crypto::vek_id(&volume_uuid, &vek);

            // Keybags are plaintext on disk by construction — a keybag you
            // need the key to read is not a keybag.
            let vkb_block = alloc.alloc().map_err(|e| format!("alloc keybag: {}", e))?;
            let vkb_mirror = alloc.alloc().map_err(|e| format!("alloc keybag mirror: {}", e))?;
            let vkb_data = vkb.to_block();
            dev.write_block_plain(vkb_block, &vkb_data)
                .map_err(|e| format!("write keybag: {}", e))?;
            dev.write_block_plain(vkb_mirror, &vkb_data)
                .map_err(|e| format!("write keybag mirror: {}", e))?;

            new_keybag = Some((volume_uuid, vkb_block, vkb_mirror, vkb.generation(), vkb.vek_id));
            dev.add_volume_key(name, vek)
        }
    };

    // Create per-volume omap.
    let mut vol_omap = ObjectMap::new(crate::omap::OID_FIRST).keyed(vol_key);

    // Format volume with its own inode tree routed through the omap.
    let mut vol = Volume::format_with_omap_keyed(
        &dev, &mut alloc, &mut vol_omap, next_id, name, quota_blocks, reserve_blocks,
        vol_key,
    ).map_err(|e| format!("format volume: {}", e))?;
    if let Some((volume_uuid, vkb_block, vkb_mirror, _, _)) = new_keybag {
        vol.record.encrypted = true;
        // 3 = volume-wide v2. Per-file (4) is not offered here: it needs the
        // Volume layer to hold the VEK, which this offline path does not.
        vol.record.encryption_mode = 3;
        vol.record.volume_uuid = volume_uuid;
        vol.record.keybag_block = vkb_block;
        vol.record.vkb_mirror = vkb_mirror;
    }
    vol.sync_record();

    // Flush per-volume omap to persist B-tree nodes.
    vol_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush volume omap: {}", e))?;

    // Update volume record with omap state.
    vol.record.omap_root = vol_omap.root();
    vol.record.next_oid = vol_omap.next_oid();

    // Insert into catalog.
    catalog.insert(&dev, &mut alloc, &mut container_omap, &vol.record)
        .map_err(|e| format!("insert into catalog: {}", e))?;

    // Flush container omap.
    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // The container keybag: the index that says which VKB pair belongs to
    // which volume, and the generation watermark that makes a rolled-back
    // VKB detectable. It holds no key material, so it is created on demand
    // here — a plaintext container gaining its first encrypted volume needs
    // one, and there is nothing secret about making it.
    //
    // The updated CKB goes to a FRESH block pair, never over the old one.
    // The old pair is what the committed checkpoint's `ckb_block`/`ckb_crc32c`
    // point at: overwrite it, crash before the commit below, and recovery
    // rolls back to a superblock whose CKB bytes no longer match its recorded
    // CRC — fsck reports the container keybag corrupt on an image that never
    // had anything wrong with it. Same rule `migrate` follows for the same
    // reason. The superseded pair is unreferenced after the commit and the
    // next fsck reclaims it.
    let old_ckb_pair = if new_keybag.is_some() && sb.ckb_block != 0 {
        Some((sb.ckb_block, sb.ckb_mirror))
    } else {
        None
    };
    if let Some((volume_uuid, vkb_block, vkb_mirror, vkb_generation, receipt)) = new_keybag {
        let mut ckb = if sb.ckb_block != 0 {
            read_container_keybag(&dev, &sb)?
        } else {
            crate::crypto::ContainerKeybag::new()
        };
        if ckb.upsert(crate::crypto::CkbEntry {
            volume_uuid,
            vkb_block,
            vkb_mirror,
            vkb_generation,
            vek_id: receipt,
            flags: 0,
        }).is_none() {
            // Unreachable after the early capacity check; kept because the
            // failure it would otherwise cause — a volume created, reported
            // encrypted, and absent from the watermark — is silent.
            return Err("container keybag is full".into());
        }
        ckb.set_generation(ckb.generation() + 1);
        sb.ckb_block = alloc.alloc()
            .map_err(|e| format!("alloc container keybag: {}", e))?;
        sb.ckb_mirror = alloc.alloc()
            .map_err(|e| format!("alloc container keybag mirror: {}", e))?;
        let ckb_data = ckb.to_block();
        dev.write_block_plain(sb.ckb_block, &ckb_data)
            .map_err(|e| format!("write container keybag: {}", e))?;
        dev.write_block_plain(sb.ckb_mirror, &ckb_data)
            .map_err(|e| format!("write container keybag mirror: {}", e))?;
        // The keybags durable before the checkpoint that points at them: a
        // crash in between leaves allocated-but-unreferenced blocks, which
        // fsck reclaims, rather than a catalog entry citing a keybag that
        // never landed.
        dev.sync().map_err(|e| format!("sync keybags: {}", e))?;
        sb.ckb_generation = ckb.generation();
        sb.ckb_crc32c = crate::checksum::crc32c(&ckb_data);
    }

    // Checkpoint.
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    dev.sync().map_err(|e| format!("sync: {}", e))?;

    // AFTER the commit: release the superseded CKB pair, migrate's janitor
    // rule — the volume exists either way, so a failure here is a warning
    // about two reclaimable blocks, not a failed create.
    if let Some((old_ckb, old_mirror)) = old_ckb_pair {
        let release = (|| -> Result<(), String> {
            alloc.unref_block(old_ckb)
                .map_err(|e| format!("release old container keybag: {}", e))?;
            alloc.unref_block(old_mirror)
                .map_err(|e| format!("release old container keybag mirror: {}", e))?;
            alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
            sb.refcount_tree_root = alloc.refcount_tree_root();
            sb.checksum_tree_root = alloc.checksum_tree_root();
            checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
                .map_err(|e| format!("commit: {}", e))?;
            Ok(())
        })();
        if let Err(e) = release {
            eprintln!("volume create: '{}' IS created — only releasing the \
                       superseded container keybag pair failed ({}); fsck \
                       will reclaim it.", name, e);
        }
    }

    if new_keybag.is_some() {
        eprintln!("Created encrypted volume '{}' (id={}, quota={}, reserve={}) \
                   with its own key", name, next_id, quota_blocks, reserve_blocks);
    } else {
        eprintln!("Created volume '{}' (id={}, quota={}, reserve={})",
            name, next_id, quota_blocks, reserve_blocks);
    }
    Ok(())
}

/// Delete a volume from the container.
///
/// The volume must be empty (only the root inode). Walks the volume's omap
/// and inode tree to verify emptiness, then removes from the catalog and
/// checkpoints. Refuses to delete the last remaining volume.
pub fn volume_delete(
    image_path: &str,
    name: &str,
    passphrase: Option<&[u8]>,
) -> Result<(), String> {
    use std::path::Path;
    use crate::inode::ROOT_INODE;

    let mut dev = BlockDevice::open(Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let mut sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    if sb.volume_catalog_root == 0 {
        return Err("image has no volume catalog — reformat with latest mkfs".into());
    }

    let mut container_omap = load_container_omap(&sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);

    // Look up the volume.
    let record = catalog.lookup_by_name(&dev, &container_omap, name)
        .map_err(|e| format!("{}", e))?;

    // Refuse to delete the last volume.
    let all_volumes = catalog.list(&dev, &container_omap)
        .map_err(|e| format!("list volumes: {}", e))?;
    if all_volumes.len() <= 1 {
        return Err("cannot delete the last volume in the container".into());
    }

    // The emptiness check below READS the volume's trees, so an encrypted
    // volume needs its key first. Without this the walk decrypted nothing
    // and the refusal surfaced as "fletcher64 mismatch" — a key problem
    // reported as corruption, on an image with nothing wrong.
    let vol_key = if record.is_volume_wide_encrypted() {
        if record.encryption_mode < 3 {
            // v1 containers hold exactly one volume (v1 `volume create`
            // refused more) and the last volume cannot be deleted, so this
            // arm is defensive, not a supported path.
            return Err(format!(
                "volume '{}' uses the v1 key hierarchy; run `engram-fs \
                 migrate` first", name));
        }
        let pass = passphrase.ok_or_else(|| format!(
            "volume '{}' is encrypted: deleting it walks its trees, which \
             needs its passphrase (--passphrase)", name))?;
        let vkb = read_volume_keybag(&dev, record.keybag_block, record.vkb_mirror)?;
        if record.volume_uuid != [0; 16] && vkb.volume_uuid != record.volume_uuid {
            return Err(format!(
                "parse keybag: keybag at {} belongs to a different volume",
                record.keybag_block));
        }
        let (_slot, vek) = vkb.unlock(pass)
            .map_err(|e| format!("unlock keybag: {}", e))?;
        dev.add_volume_key(name, vek)
    } else {
        record.key_slot()
    };

    // Verify volume is empty: only root inode, no directory entries.
    let omap = if record.omap_root != 0 {
        ObjectMap::with_root(record.omap_root, record.next_oid).keyed(vol_key)
    } else {
        ObjectMap::new(crate::omap::OID_FIRST).keyed(vol_key)
    };
    let mut vol = Volume::open_versioned(record.clone(), sb.sampling_factor);
    vol.set_key_id(vol_key);
    let vol = vol;

    // Check if root dir has any entries.
    let entries = vol.list_dir_entries_with_omap(&dev, &omap, ROOT_INODE)
        .map_err(|e| format!("list root dir: {}", e))?;
    if !entries.is_empty() {
        return Err(format!(
            "volume '{}' is not empty ({} entries in root directory)",
            name, entries.len(),
        ));
    }

    // Take the volume's snapshots with it, in the SAME transaction as the
    // volume. Mounting auto-creates snapshots (auto-*, unmount-*), so a volume
    // that was ever mounted carries history that holds blocks; leaving those
    // records behind orphans them in the catalog, pointing at a volume that no
    // longer exists. For a plaintext volume that is only untidy — fsck warns
    // and the refcounts still hold the blocks. For an encrypted one it is a
    // trap: this delete frees the volume's keybag pair below, so an orphaned
    // snapshot's key is GONE and it becomes permanently unverifiable AND
    // undeletable, since nothing can walk its ciphertext to free its blocks.
    // They go now, while the volume's key is still installed on `vol_key`.
    //
    // A LOCKED snapshot is never swept silently — the lock means "do not delete
    // without deciding", the same contract the mount's auto-pruning and the CLI
    // honour. Refuse and name it; nothing has been written yet, so the image is
    // untouched.
    if sb.snapshot_catalog_root != 0 {
        let mut snap_catalog = SnapshotCatalog::with_root(sb.snapshot_catalog_root);
        let mine: Vec<_> = snap_catalog.list(&dev, &container_omap)
            .map_err(|e| format!("list snapshots: {}", e))?
            .into_iter()
            .filter(|s| s.volume_id == record.volume_id)
            .collect();
        if let Some(locked) = mine.iter().find(|s| s.locked != 0) {
            return Err(format!(
                "volume '{}' has a locked snapshot '{}'; unlock it first with \
                 `engram-fs snapshot unlock {}`, then retry the delete",
                name, locked.name, locked.name));
        }
        for snap in &mine {
            // The filter above matched by numeric volume_id, which is reused
            // (max-live + 1) and carries no uuid on the record. A snapshot left
            // orphaned by an OLDER `volume_delete` — one that froze a since-
            // deleted volume whose keybag is gone — can share this id. Its trees
            // are ciphertext under that dead key; walking them under `vol_key`
            // would fail the btree checksum and abort the whole delete, leaving
            // a healthy empty volume permanently undeletable. So confirm each
            // one actually decrypts under this volume's key before touching it.
            // A stranger is left exactly as it was (already orphaned, already
            // unfixable — its key died with its volume); it is not ours to free.
            if !crate::snapshot::snapshot_decrypts_under(&dev, snap, vol_key) {
                eprintln!("volume delete: snapshot '{}' shares volume '{}'s id but \
                           does not decrypt under its key — a stale orphan of a \
                           reused id; left untouched.", snap.name, name);
                continue;
            }
            // Keyed with the volume's slot: a snapshot froze this volume's
            // trees, so on an encrypted volume its nodes are ciphertext under
            // `vol_key`. All deletions land in the same in-memory allocator and
            // container omap as the volume removal below, and nothing is durable
            // until the one commit — so a failure here returns Err and leaves
            // the image exactly as it was.
            snapshot_delete_keyed(&dev, &mut alloc, &mut snap_catalog,
                &mut container_omap, &snap.name, vol_key)
                .map_err(|e| format!("delete snapshot '{}' of volume '{}': {}",
                    snap.name, name, e))?;
        }
        sb.snapshot_catalog_root = snap_catalog.root();
    }

    // Volume is empty — free its inode tree nodes and omap nodes.
    // Walk omap to find all physical blocks it maps.
    if record.omap_root != 0 {
        let omap_nodes = omap.walk_nodes(&dev)
            .map_err(|e| format!("walk omap nodes: {}", e))?;
        for addr in &omap_nodes {
            alloc.unref_block(*addr)
                .map_err(|e| format!("unref omap node {}: {}", addr, e))?;
        }
    }

    // The inode tree root is a virtual OID — resolve via omap to get physical addr.
    // For an empty volume, this is just the root node containing only the root inode.
    if record.inode_tree_root != 0 {
        let phys_addr = omap.lookup(&dev, record.inode_tree_root);
        if let Ok(addr) = phys_addr {
            alloc.unref_block(addr)
                .map_err(|e| format!("unref inode tree root {}: {}", addr, e))?;
        }
    }

    // The volume's keybag pair goes with it, same transaction as its trees.
    if record.encryption_mode >= 3 && record.keybag_block != 0 {
        alloc.unref_block(record.keybag_block)
            .map_err(|e| format!("unref volume keybag {}: {}", record.keybag_block, e))?;
        if record.vkb_mirror != 0 && record.vkb_mirror != crate::block::BLOCK_ADDR_INVALID {
            alloc.unref_block(record.vkb_mirror)
                .map_err(|e| format!("unref keybag mirror {}: {}", record.vkb_mirror, e))?;
        }
    }

    // Remove from catalog.
    catalog.delete(&dev, &mut alloc, &mut container_omap, record.volume_id)
        .map_err(|e| format!("delete from catalog: {}", e))?;

    // Flush container omap.
    container_omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    // Drop the volume's CKB entry — a fresh pair, never over the committed
    // one, for the same crash-window reason as `volume_create`. The freed
    // seat is reusable; a stale entry would instead pin a dead volume's
    // watermark and keybag locator forever.
    let old_ckb_pair = if record.encryption_mode >= 3
        && record.volume_uuid != [0; 16]
        && sb.ckb_block != 0
    {
        let mut ckb = read_container_keybag(&dev, &sb)?;
        if ckb.remove(&record.volume_uuid) {
            ckb.set_generation(ckb.generation() + 1);
            let pair = (sb.ckb_block, sb.ckb_mirror);
            sb.ckb_block = alloc.alloc()
                .map_err(|e| format!("alloc container keybag: {}", e))?;
            sb.ckb_mirror = alloc.alloc()
                .map_err(|e| format!("alloc container keybag mirror: {}", e))?;
            let ckb_data = ckb.to_block();
            dev.write_block_plain(sb.ckb_block, &ckb_data)
                .map_err(|e| format!("write container keybag: {}", e))?;
            dev.write_block_plain(sb.ckb_mirror, &ckb_data)
                .map_err(|e| format!("write container keybag mirror: {}", e))?;
            dev.sync().map_err(|e| format!("sync keybags: {}", e))?;
            sb.ckb_generation = ckb.generation();
            sb.ckb_crc32c = crate::checksum::crc32c(&ckb_data);
            Some(pair)
        } else {
            None
        }
    } else {
        None
    };

    // Checkpoint.
    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    dev.sync().map_err(|e| format!("sync: {}", e))?;

    // Janitor, after the point of no return — as in create and migrate.
    if let Some((old_ckb, old_mirror)) = old_ckb_pair {
        let release = (|| -> Result<(), String> {
            alloc.unref_block(old_ckb)
                .map_err(|e| format!("release old container keybag: {}", e))?;
            alloc.unref_block(old_mirror)
                .map_err(|e| format!("release old container keybag mirror: {}", e))?;
            alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
            sb.refcount_tree_root = alloc.refcount_tree_root();
            sb.checksum_tree_root = alloc.checksum_tree_root();
            checkpoint::checkpoint_commit(&mut dev, &mut sb, &mut alloc)
                .map_err(|e| format!("commit: {}", e))?;
            Ok(())
        })();
        if let Err(e) = release {
            eprintln!("volume delete: '{}' IS deleted — only releasing the \
                       superseded container keybag pair failed ({}); fsck \
                       will reclaim it.", name, e);
        }
    }

    eprintln!("Deleted volume '{}'.", name);
    Ok(())
}

/// List all volumes in the container.
pub fn volume_list(
    image_path: &str,
) -> Result<(), String> {
    use std::path::Path;

    let mut dev = BlockDevice::open(Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;

    if sb.volume_catalog_root == 0 {
        // Legacy single-volume mode: show what we can from superblock.
        eprintln!("1 volume(s) (legacy single-volume mode):");
        eprintln!("  {:>4}  {:<20}  {:>10}  {:>10}  {:>10}  {:>12}",
            "ID", "NAME", "USED", "QUOTA", "RESERVE", "OMAP_ROOT");
        eprintln!("  {:>4}  {:<20}  {:>10}  {:>10}  {:>10}  {:>12}",
            1, "root", sb.used_blocks, 0, 0, sb.omap_root);
        return Ok(());
    }

    let container_omap = load_container_omap(&sb);
    let catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    let volumes = catalog.list(&dev, &container_omap)
        .map_err(|e| format!("list volumes: {}", e))?;

    eprintln!("{} volume(s):", volumes.len());
    eprintln!("  {:>4}  {:<20}  {:>10}  {:>10}  {:>10}  {:>12}",
        "ID", "NAME", "USED", "QUOTA", "RESERVE", "OMAP_ROOT");
    for v in &volumes {
        eprintln!("  {:>4}  {:<20}  {:>10}  {:>10}  {:>10}  {:>12}",
            v.volume_id, v.name, v.used_blocks, v.quota_blocks, v.reserve_blocks, v.omap_root);
    }

    Ok(())
}

// ── Offline compression CLI ─────────────────────────────────────────

/// Compress a file offline inside a container image.
///
/// Opens the image, resolves `path` to an inode, compresses the file
/// data using zstd, stores the block table as xattr, then checkpoints.
///
/// Returns `CompressionStats` with compression ratio and block counts.
pub fn compress_file(
    image_path: &str,
    path: &str,
    level: i32,
) -> Result<crate::compress::CompressionStats, String> {
    use crate::compress::compress_file_offline;
    use crate::volume::Volume;
    use crate::checkpoint::checkpoint_commit;

    let mut dev = BlockDevice::open(std::path::Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let mut sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    let (record, omap) = load_volume(&dev, &sb, "root", true)?;
    let mut omap = omap;
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);

    // Resolve path to inode ID
    let inode_id = vol.resolve_path_with_omap(&dev, &omap, path)
        .map_err(|e| format!("resolve path '{}': {}", path, e))?;

    let stats = compress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, inode_id, level)
        .map_err(|e| format!("compress: {}", e))?;

    // Only checkpoint if the file was actually compressed (ratio < 1.0 or empty file)
    if stats.blocks_after < stats.blocks_before || stats.original_size == 0 {
        // Flush omap and checkpoint
        vol.sync_record();
        omap.flush(&dev, &mut alloc)
            .map_err(|e| format!("flush omap: {}", e))?;
        sb.volume_root = vol.inode_tree_root();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        // Update volume catalog if multi-volume.
        if sb.volume_catalog_root != 0 {
            vol.record.omap_root = omap.root();
            vol.record.next_oid = omap.next_oid();
            let mut container_omap = load_container_omap(&sb);
            let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
            catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record)
                .map_err(|e| format!("update volume catalog: {}", e))?;
            container_omap.flush(&dev, &mut alloc)
                .map_err(|e| format!("flush container omap: {}", e))?;
            sb.container_omap_root = container_omap.root();
            sb.container_omap_next_oid = container_omap.next_oid();
            sb.volume_catalog_root = catalog.root();
        }
        alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        checkpoint_commit(&mut dev, &mut sb, &mut alloc)
            .map_err(|e| format!("checkpoint: {}", e))?;
        dev.sync().map_err(|e| format!("sync: {}", e))?;
    }

    Ok(stats)
}

/// Decompress a compressed file offline inside a container image.
///
/// Opens the image, resolves `path` to an inode, decompresses the file
/// data, restores uncompressed blocks, removes the compression xattr,
/// then checkpoints.
pub fn decompress_file(
    image_path: &str,
    path: &str,
) -> Result<(), String> {
    use crate::compress::decompress_file_offline;
    use crate::volume::Volume;
    use crate::checkpoint::checkpoint_commit;

    let mut dev = BlockDevice::open(std::path::Path::new(image_path))
        .map_err(|e| format!("open device: {}", e))?;
    let mut sb = checkpoint::checkpoint_recover(&mut dev)
        .map_err(|e| format!("checkpoint recovery: {}", e))?;
    let mut alloc = Allocator::load(
        &mut dev, sb.checkpoint_seq, sb.bitmap_start, sb.refcount_tree_root, sb.block_count, sb.cib_start,
    ).map_err(|e| format!("load allocator: {}", e))?;
    if sb.cab_start != 0 && sb.cab_block_count > 0 {
        alloc.load_cab(&mut dev, sb.cab_start, sb.cab_block_count)
            .map_err(|e| format!("load CAB: {}", e))?;
    }
    alloc.set_checksum_tree_root(sb.checksum_tree_root);
    // Nodes written from here on belong to the checkpoint this work will land
    // in, which is the next one. That id is what makes a superseded node
    // detectable later.
    alloc.set_transaction_id(sb.checkpoint_seq + 1);
    require_trusted_bitmap(&alloc, &sb)?;

    let (record, omap) = load_volume(&dev, &sb, "root", true)?;
    let mut omap = omap;
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);

    // Resolve path to inode ID
    let inode_id = vol.resolve_path_with_omap(&dev, &omap, path)
        .map_err(|e| format!("resolve path '{}': {}", path, e))?;

    decompress_file_offline(&dev, &mut alloc, &mut vol, &mut omap, inode_id)
        .map_err(|e| format!("decompress: {}", e))?;

    // Flush omap and checkpoint
    vol.sync_record();
    omap.flush(&dev, &mut alloc)
        .map_err(|e| format!("flush omap: {}", e))?;
    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();
    // Update volume catalog if multi-volume.
    if sb.volume_catalog_root != 0 {
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut container_omap = load_container_omap(&sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(&dev, &mut alloc, &mut container_omap, &vol.record)
            .map_err(|e| format!("update volume catalog: {}", e))?;
        container_omap.flush(&dev, &mut alloc)
            .map_err(|e| format!("flush container omap: {}", e))?;
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
    }
    alloc.flush(&mut dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(&mut dev, &mut sb, &mut alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    dev.sync().map_err(|e| format!("sync: {}", e))?;

    Ok(())
}

// ── TRIM ────────────────────────────────────────────────────────────

/// Report from an offline trim operation.
pub struct TrimReport {
    pub blocks_trimmed: u64,
    pub bytes_reclaimed: u64,
    pub runs_punched: u64,
}

/// Invalidate every checkpoint ring slot except the newest valid one.
///
/// The bitmap describes the newest checkpoint only. Older slots in the ring
/// are still fully valid superblocks whose trees reference blocks that have
/// since been freed — those blocks are free in the bitmap, so trim is about to
/// punch them. Recovery falling back to such a slot (newest slot torn) or an
/// explicit `checkpoint rollback` would then mount a checksum-clean superblock
/// over holes and read zeroes as file data, with nothing detecting it.
///
/// Their data is gone either way once the holes are punched, so retire the
/// slots first: an honest "checkpoint not found" beats silent zeroes. Ordering
/// matters — the slots must be durably dead BEFORE the first hole is punched,
/// or a crash mid-trim leaves live slots pointing at punched blocks.
fn retire_stale_checkpoints(dev: &BlockDevice) -> Result<(), String> {
    use crate::block::zero_block;
    use crate::checkpoint::CHECKPOINT_AREA_BLOCKS;
    use crate::checksum::fletcher64;

    const CK_SUM_OFF: usize = BLOCK_SIZE - 8;

    // Mirrors checkpoint::read_slot (private): Fletcher-64 + parse + validate.
    let slot_seq = |slot: BlockAddress| -> Option<u64> {
        let mut buf = zero_block();
        dev.read_block_plain(slot, &mut buf).ok()?;
        let stored = u64::from_le_bytes(buf[CK_SUM_OFF..].try_into().ok()?);
        if stored != fletcher64(&buf[..CK_SUM_OFF]) {
            return None;
        }
        let sb = Superblock::from_block(&buf).ok()?;
        sb.validate(dev.block_count()).ok()?;
        Some(sb.checkpoint_seq)
    };

    let valid: Vec<(BlockAddress, u64)> = (0..CHECKPOINT_AREA_BLOCKS)
        .filter_map(|slot| slot_seq(slot).map(|seq| (slot, seq)))
        .collect();
    let keep = match valid.iter().max_by_key(|&&(_, seq)| seq) {
        Some(&(slot, _)) => slot,
        None => return Ok(()), // nothing valid to protect
    };

    let mut retired = 0u64;
    for &(slot, seq) in &valid {
        if slot == keep {
            continue;
        }
        // A ring slot is container metadata; zeroing it through the volume
        // class would trip the fixed-region cross-check, and rightly.
        dev.write_block_plain(slot, &crate::block::zero_block())
            .map_err(|e| format!("retire checkpoint slot {}: {}", slot, e))?;
        debug!("trim: retired stale checkpoint slot {} (seq {})", slot, seq);
        retired += 1;
    }
    if retired > 0 {
        dev.sync().map_err(|e| format!("sync after retiring checkpoints: {}", e))?;
        warn!("trim: retired {} stale checkpoint(s); only the newest remains \
               recoverable (trim punches the blocks the older ones reference)", retired);
    }
    Ok(())
}


/// Persist a volume's mutated state and commit it.
///
/// Offline commands kept re-deriving this sequence by hand and kept getting it
/// wrong the same way: updating the legacy superblock fields but not the VOLUME
/// CATALOG, which is the authority on a multi-volume image. The omap flush has
/// already freed the previous roots by then, so the catalog is left pointing at
/// freed blocks — fsck reports use-after-free and the work is invisible on the
/// next mount. One function, one order, every caller.
pub fn commit_volume_state(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    sb: &mut Superblock,
    vol: &mut Volume,
    omap: &mut ObjectMap,
) -> Result<(), String> {
    vol.sync_record();
    omap.flush(dev, alloc).map_err(|e| format!("flush omap: {}", e))?;

    sb.volume_root = vol.inode_tree_root();
    sb.next_inode_id = vol.record.next_inode_id;
    sb.used_blocks = vol.used_blocks();
    sb.omap_root = omap.root();
    sb.next_oid = omap.next_oid();

    if sb.volume_catalog_root != 0 {
        vol.record.omap_root = omap.root();
        vol.record.next_oid = omap.next_oid();
        let mut container_omap = load_container_omap(sb);
        let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
        catalog.update(dev, alloc, &mut container_omap, &vol.record)
            .map_err(|e| format!("update volume catalog: {}", e))?;
        container_omap.flush(dev, alloc)
            .map_err(|e| format!("flush container omap: {}", e))?;
        sb.container_omap_root = container_omap.root();
        sb.container_omap_next_oid = container_omap.next_oid();
        sb.volume_catalog_root = catalog.root();
    }

    alloc.flush(dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint::checkpoint_commit(dev, sb, alloc)
        .map_err(|e| format!("checkpoint: {}", e))?;
    Ok(())
}

/// Walk bitmap, find all free blocks, punch holes in the backing file.
///
/// This is the offline trim tool — reclaims backing-file space for blocks
/// that are free in the bitmap but still occupy physical storage.
///
/// Refuses to run against a live read-write mount via the `ensure_not_mounted`
/// gate in the CLI (`mutating_target` routes non-`--dry-run` trim through it).
///
/// Verify-before-destroy: punching a block that fsck classifies as
/// use-after-free (reachable from a live inode, yet marked free in the bitmap)
/// turns recoverable corruption into zeroes with no error path anywhere. The
/// check runs here, at the point of destruction, so every caller inherits it —
/// `force` exists for the operator who has decided the data is already lost.
pub fn trim_image(
    dev: &mut BlockDevice,
    alloc: &Allocator,
    sb: &Superblock,
    dry_run: bool,
    force: bool,
) -> Result<TrimReport, String> {
    if !dry_run && !force {
        let report = crate::fsck::fsck(dev, alloc, sb);
        let uaf = report.findings.iter()
            .filter(|f| f.category == "bitmap" && f.message.contains("use-after-free"))
            .count();
        if uaf > 0 {
            return Err(format!(
                "image has {} block(s) reachable but marked free (use-after-free) — \
                 trimming would zero live data permanently. Run `fsck --repair` \
                 first, or pass --force to trim anyway.", uaf));
        }
    }
    let total = alloc.total_blocks();
    let mut runs: Vec<(BlockAddress, u64)> = Vec::new();
    let mut current_start: Option<BlockAddress> = None;
    let mut current_count: u64 = 0;

    for addr in 0..total {
        let free = alloc.is_free(addr).map_err(|e| format!("check block {}: {}", addr, e))?;
        if free {
            if let Some(start) = current_start {
                if addr == start + current_count {
                    current_count += 1;
                } else {
                    runs.push((start, current_count));
                    current_start = Some(addr);
                    current_count = 1;
                }
            } else {
                current_start = Some(addr);
                current_count = 1;
            }
        }
    }
    if let Some(start) = current_start {
        runs.push((start, current_count));
    }

    let blocks_trimmed: u64 = runs.iter().map(|&(_, c)| c).sum();
    let bytes_reclaimed = blocks_trimmed * BLOCK_SIZE as u64;
    let runs_punched = runs.len() as u64;

    if !dry_run && blocks_trimmed > 0 && dev.trim_supported() {
        retire_stale_checkpoints(dev)?;
        for (start, count) in &runs {
            dev.queue_trim(*start, *count);
        }
        dev.flush_trim().map_err(|e| format!("flush trim: {}", e))?;
    }

    Ok(TrimReport {
        blocks_trimmed,
        bytes_reclaimed,
        runs_punched,
    })
}

// ── Defragmentation wrappers ────────────────────────────────────────

/// Analyze fragmentation on a volume.
pub fn defrag_analyze(
    dev: &BlockDevice,
    sb: &Superblock,
    volume_name: &str,
    threshold: usize,
) -> Result<crate::defrag::FragReport, String> {
    let (record, _) = load_volume(dev, sb, volume_name, false)?;
    let omap = ObjectMap::with_root(record.omap_root, record.next_oid);
    crate::defrag::analyze_fragmentation(dev, record.inode_tree_root, &omap, threshold)
}

/// Run offline defragmentation on a volume and PERSIST the result.
///
/// Defrag rewrites inodes through the omap; the previous version of this
/// function dropped the mutated omap/volume on the floor and returned only
/// the report — the caller's commit then released the old data blocks while
/// the on-disk inodes still pointed at them. All persistence (omap flush,
/// catalog update, superblock roots, commit) now happens HERE, atomically
/// with the mutation.
pub fn defrag_run(
    dev: &mut BlockDevice,
    alloc: &mut Allocator,
    sb: &mut Superblock,
    volume_name: &str,
    threshold: usize,
    dry_run: bool,
) -> Result<crate::defrag::DefragVolumeReport, String> {
    use crate::checkpoint::checkpoint_commit;

    let (record, _) = load_volume(dev, sb, volume_name, false)?;
    let mut omap = ObjectMap::with_root(record.omap_root, record.next_oid);
    let mut vol = Volume::open_versioned(record, sb.sampling_factor);
    let report = crate::defrag::defrag_volume(
        dev, alloc, &mut vol, &mut omap, threshold, sb.sampling_factor, dry_run)?;

    if !dry_run && report.files_defragged > 0 {
        vol.sync_record();
        omap.flush(dev, alloc).map_err(|e| format!("flush omap: {}", e))?;
        sb.volume_root = vol.inode_tree_root();
        sb.next_inode_id = vol.record.next_inode_id;
        sb.used_blocks = vol.used_blocks();
        sb.omap_root = omap.root();
        sb.next_oid = omap.next_oid();
        if sb.volume_catalog_root != 0 {
            vol.record.omap_root = omap.root();
            vol.record.next_oid = omap.next_oid();
            let mut container_omap = load_container_omap(sb);
            let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
            catalog.update(dev, alloc, &mut container_omap, &vol.record)
                .map_err(|e| format!("update volume catalog: {}", e))?;
            container_omap.flush(dev, alloc)
                .map_err(|e| format!("flush container omap: {}", e))?;
            sb.container_omap_root = container_omap.root();
            sb.container_omap_next_oid = container_omap.next_oid();
            sb.volume_catalog_root = catalog.root();
        }
        alloc.flush(dev).map_err(|e| format!("flush allocator: {}", e))?;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        checkpoint_commit(dev, sb, alloc).map_err(|e| format!("checkpoint: {}", e))?;
        alloc.punch_trims(dev).map_err(|e| format!("punch trims: {}", e))?;
    }
    Ok(report)
}
