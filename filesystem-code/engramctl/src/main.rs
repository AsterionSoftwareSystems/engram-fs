//! engramctl — ENGRAM-fs operator interface. See docs/ENGRAMCTL-SPEC.md.

use engram_core::ctl::session::MountBackend;

/// Delegates `session mount` to the real (fuser-backed) mount functions in
/// the `engram-fs` frontend crate (t-2149 stage B) — see
/// `engram_core::ctl::session::MountBackend` for why `engram-core` cannot
/// call them directly.
struct EngramFsMountBackend;

impl MountBackend for EngramFsMountBackend {
    fn mount_snapshot(&self, image_path: &str, mountpoint: &str, snapshot_name: &str)
        -> Result<(), String>
    {
        engram_fs::mount::mount_snapshot(image_path, mountpoint, snapshot_name)
    }

    fn mount_readonly_volume_with_passphrase(
        &self, image_path: &str, mountpoint: &str, volume_name: &str,
        passphrase: Option<&[u8]>,
    ) -> Result<(), String> {
        engram_fs::mount::mount_readonly_volume_with_passphrase(
            image_path, mountpoint, volume_name, passphrase,
        )
    }

    fn mount_readwrite_with_prune(
        &self, image_path: &str, mountpoint: &str, volume_name: &str,
        passphrase: Option<&[u8]>, auto_snapshot: bool, max_auto_snapshots: usize,
    ) -> Result<(), String> {
        engram_fs::mount::mount_readwrite_with_prune(
            image_path, mountpoint, volume_name, passphrase, auto_snapshot, max_auto_snapshots,
        )
    }
}

static BACKEND: EngramFsMountBackend = EngramFsMountBackend;

fn main() {
    engram_core::ctl::session::set_mount_backend(&BACKEND);
    let argv: Vec<String> = std::env::args().collect();
    std::process::exit(engram_core::ctl::main(argv));
}
