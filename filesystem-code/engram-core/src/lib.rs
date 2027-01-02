pub mod checksum;
pub mod keywrap;
pub mod block;
pub mod bitmap;
pub mod allocator;
pub mod btree;
pub mod superblock;
pub mod inode;
pub mod directory;
pub mod xattr;
pub mod integrity;
pub mod spaceherd;
pub mod cow;
pub mod checkpoint;
pub mod volume;
pub mod clone;
pub mod session;
pub mod image;
pub mod names;
pub mod errors;
pub mod imagelock;
pub mod migrate;
#[cfg(test)]
pub mod faultdev;
pub mod fsck;
pub mod relink;
pub mod rescue;
pub mod omap;
pub mod snapshot;
pub mod compress;
pub mod crypto;
pub mod defrag;
pub mod sendrecv;
pub mod ctl;

/// Compatibility shim (t-2149 stage B): every call site that used to say
/// `crate::fuse_fs::X` when `fuse_fs.rs` was one file now says
/// `crate::fuse_fs::X` still — it just resolves through here into
/// [`session`] and [`image`], the two modules the engine half of the old
/// file actually split into. Avoids a 300+ site rename for code that stays
/// inside this crate; the `engram-fs` frontend (which moved out) imports
/// `session`/`image`/`names` directly instead.
pub mod fuse_fs {
    pub use crate::session::*;
    pub use crate::image::*;
    pub use crate::names::*;
    pub use crate::errors::*;
    #[cfg(test)]
    pub(crate) use crate::clone::{delete_then_release, DeleteError};
}

#[cfg(test)]
mod crash_test;
#[cfg(test)]
mod dataloss_test;
#[cfg(test)]
mod batch3_test;
#[cfg(test)]
mod t2150_e2_test;
#[cfg(test)]
mod t2150_susp_test;
