//! engram-winfsp: a Windows/WinFsp toolchain spike (t-2149).
//!
//! Mounts a trivial, read-only, in-memory volume exposing a single file
//! (`hello.txt`) so CI can prove the build+mount+read path works before
//! engram-fs's real FUSE core is adapted to WinFsp.

mod fs;

use std::env;

use winfsp::host::FileSystemHost;
use winfsp::service::FileSystemServiceBuilder;
use winfsp::winfsp_init_or_die;

use fs::TrivialFs;

struct Mounted {
    host: FileSystemHost<TrivialFs>,
}

fn svc_start() -> winfsp::Result<Mounted> {
    let mountpoint = env::args().nth(1).unwrap_or_else(|| "M:".to_string());
    // Pin the guard-strategy type parameter (defaults to FineGuard) up front:
    // otherwise `host.start()` below is ambiguous between the FineGuard and
    // CoarseGuard inherent impls until the whole function's inference settles.
    let mut host: FileSystemHost<TrivialFs> = FileSystemHost::new(fs::volume_params(), TrivialFs)?;
    host.mount(mountpoint)?;
    host.start()?;
    Ok(Mounted { host })
}

fn svc_stop(mounted: Option<&mut Mounted>) -> winfsp::Result<()> {
    if let Some(mounted) = mounted {
        mounted.host.stop();
    }
    Ok(())
}

fn main() {
    let init = winfsp_init_or_die();
    let mut fsp = FileSystemServiceBuilder::new()
        .with_start(svc_start)
        .with_stop(svc_stop)
        .build("engram-winfsp", init)
        .expect("failed to build fsp service");

    fsp.start().expect("failed to start fsp service");
    let _ = fsp.join();
}
