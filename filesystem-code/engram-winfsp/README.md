# engram-winfsp

A toolchain spike (t-2149, stage A): proves the Windows/WinFsp build, mount,
and read path works before engram-fs's real FUSE core is adapted to it.

`src/fs.rs` implements `winfsp::filesystem::FileSystemContext` for a
hardcoded, read-only, in-memory volume: a root directory containing exactly
one file, `hello.txt`. It is not a port of engram-fs's actual filesystem
logic -- that adaptation is later work, once the core workspace split
(Jim's design doc, `research/engram-fs/winfsp-design-jim.md`, stage 1) has
landed.

## Workspace membership

Jim's design proposed splitting the workspace into `engram-core` /
`engram-fs` / `engram-winfsp` / `engramctl` (stage 1 of that doc). That
split has now landed (t-2149 stage B): `filesystem-code/Cargo.toml` is a
`[workspace]` manifest and this crate is a member of it, alongside the
other three. It still has no dependency on `engram-core`/`engram-fs` --
it is still the standalone, hardcoded `hello.txt` mount described above.
Wiring it to the real engine is later work.

## Building

This crate only compiles on Windows (`winfsp` itself is `#[cfg(windows)]`
throughout). From Linux, cross-check with:

```sh
cargo check --target x86_64-pc-windows-gnu
```

On Windows, with [WinFsp](https://winfsp.dev) installed:

```sh
cargo build
cargo run -- M:
```

Then, from another shell, `Get-Content M:\hello.txt` should print the
greeting, and `(Get-Item M:\hello.txt).Length` should match its byte length.
