use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};
use std::ptr;
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_DIR_NOT_EMPTY};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_RENAME_INFO, FILE_RENAME_INFO_0, FileRenameInfo, FileRenameInfoEx,
    SetFileInformationByHandle,
};

pub(super) fn publish_destination(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let name = path.as_os_str();
    // Apply the same verbatim prefixes as std's Windows filesystem operations
    // after normalization. The skipped prefix characters are all ASCII.
    let (prefix, skip) = match name.as_encoded_bytes() {
        [_, b':', b'\\', ..] => (r"\\?\", 0),
        bytes if bytes.starts_with(br"\\?\") || bytes.starts_with(br"\??\") => return Ok(path),
        bytes if bytes.starts_with(br"\\.\") => (r"\\?\", 4),
        bytes if bytes.starts_with(br"\\") => (r"\\?\UNC\", 2),
        _ => return Ok(path),
    };
    let verbatim: Vec<_> = prefix
        .encode_utf16()
        .chain(name.encode_wide().skip(skip))
        .collect();
    Ok(OsString::from_wide(&verbatim).into())
}

#[allow(unsafe_code)]
pub(super) fn publish(file: &File, destination: &Path) -> io::Result<()> {
    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 1;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 2;

    let mut name: Vec<u16> = destination.as_os_str().encode_wide().collect();
    let invalid_name =
        |_| io::Error::new(io::ErrorKind::InvalidInput, "reftable list path too long");
    let name_length = u32::try_from(size_of_val(name.as_slice())).map_err(invalid_name)?;
    name.push(0);

    // FILE_RENAME_INFO ends in a variable-length UTF-16 filename.
    let name_offset = offset_of!(FILE_RENAME_INFO, FileName);
    let size = (name_offset + size_of_val(name.as_slice())).max(size_of::<FILE_RENAME_INFO>());
    let buffer_length = u32::try_from(size).map_err(invalid_name)?;
    let mut buffer = vec![0_usize; size.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();

    let rename = |class, flags| {
        // SAFETY: The buffer is pointer-aligned and holds the initialized C
        // header and the full UTF-16 name. The API borrows both the buffer and
        // the live file handle with DELETE access for this synchronous call.
        let success = unsafe {
            (*info).Anonymous = FILE_RENAME_INFO_0 { Flags: flags };
            (*info).RootDirectory = ptr::null_mut();
            (*info).FileNameLength = name_length;
            let filename = info.cast::<u8>().add(name_offset).cast::<u16>();
            ptr::copy_nonoverlapping(name.as_ptr(), filename, name.len());
            SetFileInformationByHandle(file.as_raw_handle(), class, info.cast(), buffer_length)
        };
        if success == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };

    match rename(FileRenameInfo, FILE_RENAME_FLAG_REPLACE_IF_EXISTS) {
        Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            // Match std::fs::rename's Windows fallback on the same handle.
            rename(
                FileRenameInfoEx,
                FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS,
            )
            .map_err(|fallback| {
                if fallback.raw_os_error() == Some(ERROR_DIR_NOT_EMPTY as i32) {
                    fallback
                } else {
                    err
                }
            })
        }
        result => result,
    }
}
