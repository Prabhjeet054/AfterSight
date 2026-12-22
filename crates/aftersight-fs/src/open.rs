//! Reads that refuse symlinks and files owned by someone else.

use std::fs::{self, File, OpenOptions};
use std::path::Path;

use aftersight_core::CoreError;

use crate::os::{current_user_owns, current_user_owns_file, io_err, no_follow};

/// Opens `path` for reading.
///
/// A symlink is refused before `open`. The descriptor is opened with
/// `O_NOFOLLOW` (Windows: `FILE_FLAG_OPEN_REPARSE_POINT`), then checked again so a replacement between the check and the
/// open cannot hand back another user's inode.
pub fn secure_open_read(path: &Path) -> Result<File, CoreError> {
    let meta = fs::symlink_metadata(path).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::io("refusing to read a symlink"));
    }
    if !meta.is_file() {
        return Err(CoreError::io("path is not a regular file"));
    }
    if !current_user_owns(path, &meta) {
        return Err(CoreError::io("file is owned by another user"));
    }

    let mut options = OpenOptions::new();
    options.read(true);
    no_follow(&mut options, false);
    let file = options.open(path).map_err(io_err)?;
    let opened = file.metadata().map_err(io_err)?;
    if opened.file_type().is_symlink() || !opened.is_file() {
        return Err(CoreError::io("path is not a regular file"));
    }
    if !current_user_owns_file(&file, &opened) {
        return Err(CoreError::io("file is owned by another user"));
    }
    Ok(file)
}
