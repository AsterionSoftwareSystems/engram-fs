# engram-winfsp

A toolchain spike (t-2149, stage A): proves the Windows/WinFsp build, mount,
and read path works before engram-fs's real FUSE core is adapted to it.

`src/fs.rs` implements `winfsp::filesystem::FileSystemContext` for a
hardcoded, read-only, in-memory volume: a root directory containing exactly
one file, `hello.txt`. It is not a port of engram-fs's actual filesystem
logic -- that adaptation is later work, once the core workspace split
(Jim's design doc, `research/engram-fs/winfsp-design-jim.md`, stage 1) has
landed.

## Why this directory, not `engram-core`/`engram-winfsp` siblings yet

Jim's design proposes splitting the workspace into `engram-core` /
`engram-fs` / `engram-winfsp` / `engramctl` (stage 1 of that doc). That
split is explicitly deferred: another engineer is actively changing
`filesystem-code/src` on a separate PR, and restructuring the workspace now
would collide with that work. This crate is placed as a sibling directory
under `filesystem-code/` -- `filesystem-code/engram-winfsp/` -- with its own
independent `Cargo.toml` and no dependency on `engram-fs` at all:

- `filesystem-code/Cargo.toml` has no `[workspace]` table (it's a plain
  `[package]`), so `cargo build`/`cargo test` run from `filesystem-code/`
  only ever build that one package. A sibling directory with its own
  `Cargo.toml` is invisible to it -- **no changes to `filesystem-code/Cargo.toml`
  or `filesystem-code/src` were needed** to keep this crate out of the
  existing Linux CI job.
- This also means the crate can be deleted or moved wholesale once the real
  workspace split happens, with no churn to the existing crate's manifest.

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
