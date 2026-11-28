//! Reads that refuse symlinks and files owned by someone else.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use aftersight_core::CoreError;

use crate::unix_util::{current_user_owns, io_err, O_NOFOLLOW};

/// Opens `path` for reading.
///
/// A symlink is refused before `open`. The descriptor is opened with
/// `O_NOFOLLOW`, then checked again so a replacement between the check and the
/// open cannot hand back another user's inode.
pub fn secure_open_read(path: &Path) -> Result<File, CoreError> {
    let meta = fs::symlink_metadata(path).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::io("refusing to read a symlink"));
    }
    if !meta.is_file() {
        return Err(CoreError::io("path is not a regular file"));
    }
    if !current_user_owns(&meta) {
        return Err(CoreError::io("file is owned by another user"));
    }

    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(O_NOFOLLOW);
    let file = options.open(path).map_err(io_err)?;
    let opened = file.metadata().map_err(io_err)?;
    if !opened.is_file() {
        return Err(CoreError::io("path is not a regular file"));
    }
    if !current_user_owns(&opened) {
        return Err(CoreError::io("file is owned by another user"));
    }
    Ok(file)
}
