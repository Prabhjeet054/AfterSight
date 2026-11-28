//! Private directory creation and tightening.

use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use aftersight_core::CoreError;

use crate::unix_util::{current_user_owns, io_err, looser_than_private_dir, set_mode, DIR_MODE};

/// Creates `path` and any missing parents at mode `0700`.
///
/// An existing directory with group or other permission bits is tightened to
/// `0700` and a warning is logged. Ancestors that already existed are left
/// alone, so this never changes the mode of `/tmp` or the home directory.
/// A final path that is a symlink, or a directory owned by another user, is an
/// error. Symlink ancestors such as `/var` -> `/private/var` are followed only
/// for lookup; the directory this function creates is not a symlink.
pub fn ensure_private_dir(path: &Path) -> Result<(), CoreError> {
    if path.as_os_str().is_empty() {
        return Err(CoreError::io("directory path is empty"));
    }
    let mut prefix = PathBuf::new();
    let components: Vec<_> = path.components().collect();
    for (index, component) in components.iter().enumerate() {
        prefix.push(component);
        let is_final = index + 1 == components.len();
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() && is_final => {
                return Err(CoreError::io("directory path is a symlink"));
            }
            Ok(meta) if meta.file_type().is_symlink() => {}
            Ok(meta) if !meta.is_dir() => {
                return Err(CoreError::io("path is not a directory"));
            }
            Ok(meta) if is_final => {
                if !current_user_owns(&meta) {
                    return Err(CoreError::io("directory is owned by another user"));
                }
                tighten_if_loose(&prefix, &meta)?;
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => create_dir_0700(&prefix)?,
            Err(err) => return Err(io_err(err)),
        }
    }
    Ok(())
}

fn create_dir_0700(path: &Path) -> Result<(), CoreError> {
    let mut builder = DirBuilder::new();
    builder.mode(DIR_MODE);
    match builder.create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
        Err(err) => return Err(io_err(err)),
    }
    let meta = fs::symlink_metadata(path).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::io("directory path is a symlink"));
    }
    if !meta.is_dir() {
        return Err(CoreError::io("path is not a directory"));
    }
    if !current_user_owns(&meta) {
        return Err(CoreError::io("directory is owned by another user"));
    }
    set_mode(path, DIR_MODE)
}

fn tighten_if_loose(path: &Path, meta: &fs::Metadata) -> Result<(), CoreError> {
    if !looser_than_private_dir(meta) {
        return Ok(());
    }
    set_mode(path, DIR_MODE)?;
    tracing::warn!(
        path_under_home = %path.display(),
        "tightened directory permissions to 0700"
    );
    Ok(())
}
