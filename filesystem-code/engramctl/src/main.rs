//! engramctl — ENGRAM-fs operator interface. See docs/ENGRAMCTL-SPEC.md.

use engram_core::ctl::session::MountBackend;

/// Delegates `session mount` to the real (fuser-backed) mount functions in
/// the `engram-fs` frontend crate (t-2149 stage B) — see
/// `engram_core::ctl::session::MountBackend` for why `engram-core` cannot
/// call them directly. Unix-only: `engram-fs` depends on `fuser`, which does
/// not build on Windows; `engram-winfsp` supplies a Windows backend in a
/// later stage (see `WindowsMountBackend` below, used until then).
#[cfg(unix)]
struct EngramFsMountBackend;

#[cfg(unix)]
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

#[cfg(unix)]
static BACKEND: EngramFsMountBackend = EngramFsMountBackend;

/// Placeholder until `engram-winfsp` supplies a real Windows backend
/// (t-2149, a later stage): every `session mount*` call fails with a clear,
/// specific error instead of engramctl refusing to build at all on Windows.
#[cfg(not(unix))]
struct WindowsMountBackend;

#[cfg(not(unix))]
impl MountBackend for WindowsMountBackend {
    fn mount_snapshot(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err(unsupported())
    }

    fn mount_readonly_volume_with_passphrase(
        &self, _: &str, _: &str, _: &str, _: Option<&[u8]>,
    ) -> Result<(), String> {
        Err(unsupported())
    }

    fn mount_readwrite_with_prune(
        &self, _: &str, _: &str, _: &str, _: Option<&[u8]>, _: bool, _: usize,
    ) -> Result<(), String> {
        Err(unsupported())
    }
}

#[cfg(not(unix))]
fn unsupported() -> String {
    "mount is not supported on this OS yet (t-2149: engram-winfsp doesn't supply a \
     MountBackend until a later stage)".to_string()
}

#[cfg(not(unix))]
static BACKEND: WindowsMountBackend = WindowsMountBackend;

fn main() {
    engram_core::ctl::session::set_mount_backend(&BACKEND);
    let argv: Vec<String> = std::env::args().collect();
    std::process::exit(engram_core::ctl::main(argv));
}
