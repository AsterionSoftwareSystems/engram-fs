//! A platform-neutral error classification (t-2149 stage B), so frontends
//! map it to their own native error type (errno on Linux/macOS, NTSTATUS on
//! Windows) instead of the engine depending on `libc` for this.

use crate::volume::VolumeError;

/// Platform-neutral classification of an engine error. Each frontend maps
/// this to its own native error type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    Quota,
    NoSpace,
    InvalidName,
    NoData,
    TooBig,
    NameTooLong,
    NotEmpty,
    ReadOnly,
    Io,
}

/// Classify a [`VolumeError`]. Mirrors the old `fuse_fs::vol_err_to_errno`
/// match exactly, one level removed from the POSIX errno it used to return
/// directly — the errno mapping itself now lives in the `engram-fs` frontend.
pub fn classify_volume_error(e: &VolumeError) -> FsError {
    match e {
        VolumeError::InodeNotFound { .. } => FsError::NotFound,
        VolumeError::InodeExists { .. } => FsError::Exists,
        VolumeError::TypeMismatch { expected: "directory", .. } => FsError::NotDir,
        VolumeError::TypeMismatch { .. } => FsError::IsDir,
        VolumeError::QuotaExceeded { .. } => FsError::Quota,
        VolumeError::OutOfSpace => FsError::NoSpace,
        VolumeError::InvalidName(_) => FsError::InvalidName,
        VolumeError::Dir(ref de) => {
            use crate::directory::DirError;
            match de {
                DirError::NotFound { .. } => FsError::NotFound,
                DirError::AlreadyExists { .. } => FsError::Exists,
                DirError::InvalidName(_) => FsError::InvalidName,
                _ => FsError::Io,
            }
        }
        VolumeError::Allocator(ref ae) => {
            use crate::allocator::AllocatorError;
            match ae {
                AllocatorError::OutOfSpace => FsError::NoSpace,
                _ => FsError::Io,
            }
        }
        VolumeError::Xattr(ref xe) => {
            use crate::xattr::XattrError;
            match xe {
                XattrError::NotFound { .. } => FsError::NoData,
                XattrError::AlreadyExists { .. } => FsError::Exists,
                XattrError::InvalidName(_) => FsError::InvalidName,
                XattrError::ValueTooLarge { .. } => FsError::TooBig,
                _ => FsError::Io,
            }
        }
        VolumeError::BTree(_)
            | VolumeError::Cow(_) | VolumeError::Format(_) => FsError::Io,
        VolumeError::DataChecksumMismatch { .. } => FsError::Io,
        VolumeError::Compress(_) => FsError::Io,
    }
}
