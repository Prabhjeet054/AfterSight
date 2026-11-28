//! Same-directory temporary file, fsync, rename, and parent fsync.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use aftersight_core::CoreError;

use crate::unix_util::{current_user_owns, io_err, set_mode, FILE_MODE, O_NOFOLLOW};

const TMP_MARKER: &[u8] = b".tmp.";

/// Writes `bytes` to `path` by renaming a mode-`0600` temporary file over it.
///
/// The temporary name is `<file>.tmp.<random>` in the same directory. The file
/// is synced before the rename, and the directory is synced after it. When
/// `path` is a symlink, this returns an error and does not change the symlink
/// or its target. The parent directory must already exist and belong to the
/// current user.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    let parent = parent_directory(path)?;
    require_private_parent(&parent)?;
    destination_allows_replace(path)?;
    let file_name = path.file_name().ok_or(CoreError::io("path has no file name"))?;

    let mut temp_name = file_name.to_os_string();
    temp_name.push(".tmp.");
    temp_name.push(random_hex()?);
    let temp_path = parent.join(&temp_name);
    let mut cleanup = TempCleanup { path: &temp_path, keep: false };

    let mut file = open_new_private(&temp_path)?;
    file.write_all(bytes).map_err(io_err)?;
    set_mode(&temp_path, FILE_MODE)?;
    file.sync_all().map_err(io_err)?;
    drop(file);

    destination_allows_replace(path)?;
    fs::rename(&temp_path, path).map_err(io_err)?;
    cleanup.keep = true;
    sync_dir(&parent)
}

/// Removes regular files in `dir` whose names contain `.tmp.` and whose age is
/// greater than `older_than`.
///
/// Symlinks are left in place. A temporary file owned by another user is an
/// error and is not deleted. Finished files must not use `.tmp.` in the name.
pub fn cleanup_stale_tmp(dir: &Path, older_than: Duration) -> Result<(), CoreError> {
    let meta = fs::symlink_metadata(dir).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::io("refusing to clean a symlink"));
    }
    if !meta.is_dir() {
        return Err(CoreError::io("path is not a directory"));
    }
    if !current_user_owns(&meta) {
        return Err(CoreError::io("directory is owned by another user"));
    }
    let now = SystemTime::now();
    for entry in fs::read_dir(dir).map_err(io_err)? {
        let entry = entry.map_err(io_err)?;
        if !is_tmp_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(io_err)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if !current_user_owns(&meta) {
            return Err(CoreError::io("temporary file is owned by another user"));
        }
        let modified = meta.modified().map_err(io_err)?;
        let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
        if age > older_than {
            fs::remove_file(&path).map_err(io_err)?;
        }
    }
    Ok(())
}

struct TempCleanup<'a> {
    path: &'a Path,
    keep: bool,
}

impl Drop for TempCleanup<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(self.path);
        }
    }
}

fn parent_directory(path: &Path) -> Result<PathBuf, CoreError> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Ok(parent.to_path_buf()),
        Some(_) => Ok(PathBuf::from(".")),
        None => Err(CoreError::io("path has no parent directory")),
    }
}

fn require_private_parent(parent: &Path) -> Result<(), CoreError> {
    let meta = match fs::symlink_metadata(parent) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(CoreError::io("parent directory is missing"));
        }
        Err(err) => return Err(io_err(err)),
    };
    if meta.file_type().is_symlink() {
        return Err(CoreError::io("parent directory is a symlink"));
    }
    if !meta.is_dir() {
        return Err(CoreError::io("path is not a directory"));
    }
    if !current_user_owns(&meta) {
        return Err(CoreError::io("parent directory is owned by another user"));
    }
    Ok(())
}

fn destination_allows_replace(path: &Path) -> Result<(), CoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(CoreError::io("destination is a symlink")),
        Ok(meta) if !meta.is_file() => Err(CoreError::io("destination is not a regular file")),
        Ok(meta) if !current_user_owns(&meta) => {
            Err(CoreError::io("destination is owned by another user"))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_err(err)),
    }
}

fn open_new_private(path: &Path) -> Result<File, CoreError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    options.mode(FILE_MODE);
    options.custom_flags(O_NOFOLLOW);
    options.open(path).map_err(io_err)
}

fn sync_dir(dir: &Path) -> Result<(), CoreError> {
    let file = File::open(dir).map_err(io_err)?;
    file.sync_all().map_err(io_err)
}

fn random_hex() -> Result<String, CoreError> {
    let mut bytes = [0u8; 16];
    let mut file = File::open("/dev/urandom").map_err(io_err)?;
    file.read_exact(&mut bytes).map_err(io_err)?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(hex)
}

fn is_tmp_name(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().windows(TMP_MARKER.len()).any(|window| window == TMP_MARKER)
}
