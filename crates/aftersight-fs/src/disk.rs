//! Free space for the capture supervisor.

use std::fs;
use std::path::Path;

use aftersight_core::CoreError;

use crate::unix_util::{io_err, rustix_err};

/// Bytes available to this user on the filesystem that contains `path`.
///
/// Uses `statvfs` `f_bavail` times `f_frsize`, which is the space an unprivileged
/// process can still allocate. `path` must exist and must not be a symlink, so a
/// link cannot report a different volume. A full disk returns `0`.
pub fn disk_free_bytes(path: &Path) -> Result<u64, CoreError> {
    let meta = fs::symlink_metadata(path).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::io("refusing to stat a symlink"));
    }
    let stat = rustix::fs::statvfs(path).map_err(rustix_err)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}
