//! A trivial, read-only, in-memory `FileSystemContext`: a root directory
//! containing exactly one file. This is a toolchain spike (t-2149) proving
//! the WinFsp build+mount+read path works, not a port of engram-fs's real
//! FUSE callbacks -- that adaptation comes after the core workspace split.

use std::ffi::c_void;

use widestring::{U16CStr, u16cstr};
use windows::Win32::Foundation::{STATUS_END_OF_FILE, STATUS_OBJECT_NAME_NOT_FOUND};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
};
use winfsp::filesystem::{
    DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo, VolumeInfo,
    WideNameInfo,
};
use winfsp::host::VolumeParams;
use winfsp::{FspError, Result};

const ROOT_PATH: &U16CStr = u16cstr!("\\");
const FILE_PATH: &U16CStr = u16cstr!("\\hello.txt");
const FILE_NAME: &U16CStr = u16cstr!("hello.txt");
pub const FILE_CONTENTS: &[u8] = b"hello from engram-winfsp (t-2149 toolchain spike)\n";

/// An open handle: either the root directory, or the single file.
pub enum Handle {
    Root,
    File,
}

fn root_info() -> FileInfo {
    FileInfo {
        file_attributes: FILE_ATTRIBUTE_DIRECTORY.0,
        ..Default::default()
    }
}

fn file_info() -> FileInfo {
    FileInfo {
        file_attributes: (FILE_ATTRIBUTE_ARCHIVE.0 | FILE_ATTRIBUTE_READONLY.0),
        file_size: FILE_CONTENTS.len() as u64,
        allocation_size: FILE_CONTENTS.len() as u64,
        ..Default::default()
    }
}

/// Build the [`VolumeParams`] for mounting this trivial, read-only volume.
pub fn volume_params() -> VolumeParams {
    let mut params = VolumeParams::new();
    params
        .sector_size(512)
        .sectors_per_allocation_unit(1)
        .file_info_timeout(u32::MAX)
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .persistent_acls(false)
        .read_only_volume(true)
        .filesystem_name("engram-winfsp");
    params
}

#[derive(Default)]
pub struct TrivialFs;

impl FileSystemContext for TrivialFs {
    type FileContext = Handle;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        // No ACLs are stored or enforced (persistent_acls(false) above), so there is
        // never anything to copy into `security_descriptor`.
        let _ = security_descriptor;
        if file_name == ROOT_PATH {
            Ok(FileSecurity {
                reparse: false,
                sz_security_descriptor: 0,
                attributes: root_info().file_attributes,
            })
        } else if file_name == FILE_PATH {
            Ok(FileSecurity {
                reparse: false,
                sz_security_descriptor: 0,
                attributes: file_info().file_attributes,
            })
        } else {
            Err(FspError::NTSTATUS(STATUS_OBJECT_NAME_NOT_FOUND.0))
        }
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        file_info_out: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        if file_name == ROOT_PATH {
            *file_info_out.as_mut() = root_info();
            Ok(Handle::Root)
        } else if file_name == FILE_PATH {
            *file_info_out.as_mut() = file_info();
            Ok(Handle::File)
        } else {
            Err(FspError::NTSTATUS(STATUS_OBJECT_NAME_NOT_FOUND.0))
        }
    }

    fn close(&self, _context: Self::FileContext) {}

    fn get_file_info(&self, context: &Self::FileContext, out: &mut FileInfo) -> Result<()> {
        *out = match context {
            Handle::Root => root_info(),
            Handle::File => file_info(),
        };
        Ok(())
    }

    fn read(&self, context: &Self::FileContext, buffer: &mut [u8], offset: u64) -> Result<u32> {
        match context {
            Handle::Root => Err(FspError::NTSTATUS(STATUS_OBJECT_NAME_NOT_FOUND.0)),
            Handle::File => {
                let offset = offset as usize;
                if offset >= FILE_CONTENTS.len() {
                    return Err(FspError::NTSTATUS(STATUS_END_OF_FILE.0));
                }
                let end = (offset + buffer.len()).min(FILE_CONTENTS.len());
                let len = end - offset;
                buffer[..len].copy_from_slice(&FILE_CONTENTS[offset..end]);
                Ok(len as u32)
            }
        }
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> Result<u32> {
        if !matches!(context, Handle::Root) {
            return Err(FspError::NTSTATUS(STATUS_OBJECT_NAME_NOT_FOUND.0));
        }
        let mut cursor = 0u32;
        // The root has a single child and no further pages, so any non-empty
        // marker means the one entry was already returned.
        if marker.is_none() {
            let mut dir_info: DirInfo<255> = DirInfo::new();
            *dir_info.file_info_mut() = file_info();
            dir_info.set_name_raw(FILE_NAME.as_slice())?;
            if !dir_info.append_to_buffer(buffer, &mut cursor) {
                return Ok(cursor);
            }
        }
        DirInfo::<255>::finalize_buffer(buffer, &mut cursor);
        Ok(cursor)
    }

    fn get_volume_info(&self, out: &mut VolumeInfo) -> Result<()> {
        out.total_size = FILE_CONTENTS.len() as u64;
        out.free_size = 0;
        out.set_volume_label("engram-winfsp");
        Ok(())
    }
}
