//! Directory-entry name limits (t-2149 stage B): moved out of the old
//! `fuse_fs.rs` monolith unchanged, including the POSIX-errno-flavored
//! return type — both frontends (FUSE today, WinFsp later) still need the
//! exact same 255-byte limit and the same two name classes.

use std::ffi::OsStr;

/// Longest directory entry name, in bytes: what statfs advertises (namelen).
pub const MAX_NAME_LEN: usize = 255;

/// A name a handler is about to CREATE (create, mkdir, symlink, link, the new
/// name of rename). The kernel's FUSE layer passes names up to 1024 bytes
/// (FUSE_NAME_MAX), not the 255 this filesystem advertises, so the limit is
/// enforced here (t-2148 H1).
///
/// Only for new names: a longer name that already exists (created before the
/// limit) must stay reachable, so lookup, unlink, rmdir and the old name of
/// rename take `existing_name`. Refusing those stranded the file: listed by
/// readdir, but impossible to open, rename or remove.
pub fn entry_name(name: &OsStr) -> Result<&str, i32> {
    let s = name.to_str().ok_or(libc::EINVAL)?;
    if s.len() > MAX_NAME_LEN {
        return Err(libc::ENAMETOOLONG);
    }
    Ok(s)
}

/// A name that refers to an entry that may already exist: no length limit.
pub fn existing_name(name: &OsStr) -> Result<&str, i32> {
    name.to_str().ok_or(libc::EINVAL)
}
