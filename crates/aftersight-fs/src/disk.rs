//! Free space for the capture supervisor.

use std::fs;
use std::path::Path;

use aftersight_core::CoreError;

use crate::os::{free_bytes, io_err};

/// Bytes available to this user on the filesystem that contains `path`.
///
/// Uses `statvfs` `f_bavail` times `f_frsize` (Windows: `GetDiskFreeSpaceExW`
/// free bytes available to the caller), which is the space an unprivileged
/// process can still allocate. `path` must exist and must not be a symlink, so a
/// link cannot report a different volume. A full disk returns `0`.
pub fn disk_free_bytes(path: &Path) -> Result<u64, CoreError> {
    let meta = fs::symlink_metadata(path).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::io("refusing to stat a symlink"));
    }
    free_bytes(path)
}

/// Bytes `meta`'s file occupies on disk: allocated 512-byte blocks on POSIX
/// (a sparse or compressed file can be smaller than its length); the length
/// on Windows.
#[must_use]
pub fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}
