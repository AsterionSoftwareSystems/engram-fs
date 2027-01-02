//! The Linux/macOS FUSE frontend's library half (t-2149 stage B): just
//! enough to let `engramctl` reach `mount_*` without duplicating them —
//! `engramctl` has no `fuser` dependency of its own (see
//! `engram_core::ctl::session::MountBackend`). The CLI binary (`src/main.rs`)
//! is the rest of this package.

pub mod fuse_adapter;
pub mod mount;
