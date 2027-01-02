//! Migrate a v1-encrypted volume to the v2 key hierarchy. Moved here from
//! the engram-fs binary (t-2153) so a crash-point sweep can drive it.

/// Migrate a v1-encrypted volume (`encryption_mode` 0 or 1) to the v2
/// per-volume key hierarchy, keeping the SAME VEK: no data block is
/// re-encrypted or moved.
///
/// Crash safety (FINDING 1) is the whole shape of this function. The v1
/// keybag block is NEVER overwritten and never freed before the commit:
///
/// 1. The passphrase is proven against the v1 keybag (the VEK is recovered)
///    BEFORE anything is written.
/// 2. Four FRESH blocks are allocated for the v2 hierarchy (VKB primary +
///    mirror, CKB primary + mirror) and written.
/// 3. Only then does one commit flip the volume record (mode 3, new keybag
///    block, volume UUID) and the superblock's `ckb_*` locator. This commit
///    is the ONLY point of no return.
/// 4. After the commit, the old v1 keybag block is zeroed and unref'd, and
///    a second commit persists the free. Losing the second commit to a
///    crash leaves an allocated-but-unreferenced block still holding the v1
///    keybag; `fsck --repair` zeroes such a block before it frees it (#18).
///
/// Every crash state is therefore either a valid v1 image (old keybag block
/// and old record intact) or a valid v2 image — never something in between.
///
/// Returns how the post-commit release of the v1 keybag went: the volume
/// is migrated either way once this returns Ok.
pub fn migrate_v1_to_v2(
    dev: &mut crate::block::BlockDevice,
    alloc: &mut crate::allocator::Allocator,
    sb: &mut crate::superblock::Superblock,
    passphrase: &str,
) -> Result<Result<(), String>, String> {
    use crate::block::zero_block;
    use crate::checkpoint::checkpoint_commit;
    use crate::crypto::{vek_id, CkbEntry, ContainerKeybag, Keybag, VolumeKeybag,
                            SLOT_KIND_PASSPHRASE};
    use crate::volume::VolumeCatalog;
    use rand::RngCore;


    if sb.ckb_block != 0 {
        return Err("image already has a container keybag — it is already on \
                    the v2 key hierarchy".into());
    }

    let (record, _) = crate::fuse_fs::load_volume(dev, sb, "root", false)?;
    // The same predicate the other v1 keybag paths use — `encrypted` with a
    // keybag block — narrowed to the v1 volume-wide family: mode 2 (per-file)
    // has no volume-wide target to migrate to, and modes >= 3 are v2 already.
    if !record.encrypted || record.keybag_block == 0 {
        return Err("volume is not encrypted — nothing to migrate".into());
    }
    if record.encryption_mode >= 3 {
        return Err("volume already uses the v2 key hierarchy".into());
    }
    if record.encryption_mode == 2 {
        return Err("volume uses per-file v1 encryption — migrate covers \
                    volume-wide v1 (modes 0/1) only".into());
    }

    // Proof BEFORE any write: the passphrase must recover the VEK from the
    // v1 keybag, or nothing below may happen.
    let mut kb_block = zero_block();
    dev.read_block_plain(record.keybag_block, &mut kb_block)
        .map_err(|e| format!("read keybag: {}", e))?;
    let keybag = Keybag::from_block(&kb_block)
        .map_err(|e| format!("parse keybag: {}", e))?;
    let vek = keybag.unlock(passphrase.as_bytes())
        .map_err(|e| format!("unlock keybag: {}", e))?;

    // Build the v2 volume keybag around that SAME VEK, under a fresh random
    // volume UUID (the salt input that binds the slot to this volume).
    let mut volume_uuid = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut volume_uuid);
    let mut vkb = VolumeKeybag::new(volume_uuid);
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    vkb.slots_mut()[0]
        .fill(&volume_uuid, &vek, passphrase.as_bytes(), SLOT_KIND_PASSPHRASE, b"", created)
        .map_err(|e| format!("create keybag: {}", e))?;
    vkb.vek_id = vek_id(&volume_uuid, &vek);
    vkb.set_generation(1);

    // Four FRESH blocks. record.keybag_block is never reused — overwriting
    // the v1 keybag before the commit is what made the first cut of this
    // unrecoverable (FINDING 1).
    let vkb_block = alloc.alloc().map_err(|e| format!("alloc keybag block: {}", e))?;
    let vkb_mirror = alloc.alloc().map_err(|e| format!("alloc keybag mirror: {}", e))?;
    let ckb_block = alloc.alloc().map_err(|e| format!("alloc container keybag: {}", e))?;
    let ckb_mirror = alloc.alloc().map_err(|e| format!("alloc container keybag mirror: {}", e))?;

    let vkb_data = vkb.to_block();
    dev.write_block_plain(vkb_block, &vkb_data)
        .map_err(|e| format!("write keybag: {}", e))?;
    dev.write_block_plain(vkb_mirror, &vkb_data)
        .map_err(|e| format!("write keybag mirror: {}", e))?;

    let mut ckb = ContainerKeybag::new();
    ckb.set_generation(1);
    ckb.upsert(CkbEntry {
        volume_uuid,
        vkb_block,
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
    // The keybags must be durable before the checkpoint that points at them.
    dev.sync().map_err(|e| format!("sync keybags: {}", e))?;

    // ── POINT OF NO RETURN ───────────────────────────────────────────
    // The record flip + the superblock locator, in one commit. Before it:
    // a valid v1 image. After it: a valid v2 image.
    let mut updated = record.clone();
    updated.encryption_mode = 3;
    updated.volume_uuid = volume_uuid;
    updated.keybag_block = vkb_block;
    updated.vkb_mirror = vkb_mirror;

    let mut container_omap = crate::fuse_fs::load_container_omap(sb);
    let mut catalog = VolumeCatalog::with_root(sb.volume_catalog_root);
    catalog.update(dev, alloc, &mut container_omap, &updated)
        .map_err(|e| format!("update volume record: {}", e))?;
    container_omap.flush(dev, alloc)
        .map_err(|e| format!("flush container omap: {}", e))?;

    sb.container_omap_root = container_omap.root();
    sb.container_omap_next_oid = container_omap.next_oid();
    sb.volume_catalog_root = catalog.root();
    sb.ckb_block = ckb_block;
    sb.ckb_mirror = ckb_mirror;
    sb.ckb_generation = ckb.generation();
    sb.ckb_crc32c = crate::checksum::crc32c(&ckb_data);
    alloc.flush(dev).map_err(|e| format!("flush allocator: {}", e))?;
    sb.refcount_tree_root = alloc.refcount_tree_root();
    sb.checksum_tree_root = alloc.checksum_tree_root();
    checkpoint_commit(dev, sb, alloc).map_err(|e| format!("commit: {}", e))?;

    // AFTER the commit: release the v1 keybag block. A crash losing this
    // second commit leaves an allocated-but-unreferenced block — the next
    // fsck reports and reclaims it; the volume is already fully v2. The same
    // is true of an ERROR here: the point of no return is behind us, the
    // image is fully v2 and re-migrate would be refused, so a janitorial
    // failure is reported as success-with-a-warning, not "migrate failed".
    let release_old_keybag = (|| -> Result<(), String> {
        // Zeroed before it is freed, in the same commit (t-2153, #18). A
        // freed block keeps its bytes until it is reused, and a v1 keybag
        // still unwraps the VEK with the old passphrase, even after a rekey
        // has revoked it in the v2 keybag.
        dev.write_block_plain(record.keybag_block, &crate::block::zero_block())
            .map_err(|e| format!("zero v1 keybag block: {}", e))?;
        alloc.unref_block(record.keybag_block)
            .map_err(|e| format!("release v1 keybag block: {}", e))?;
        alloc.flush(dev).map_err(|e| format!("flush allocator: {}", e))?;
        sb.refcount_tree_root = alloc.refcount_tree_root();
        sb.checksum_tree_root = alloc.checksum_tree_root();
        checkpoint_commit(dev, sb, alloc)
            .map_err(|e| format!("commit: {}", e))?;
        Ok(())
    })();
    Ok(release_old_keybag)
}
