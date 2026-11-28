//! Mode bits, ownership, and `O_NOFOLLOW` for macOS and Linux.

use std::fs::{self, Metadata};
use std::io;
use std::path::Path;

use aftersight_core::CoreError;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// Private directory mode: owner can read, write, and search.
pub(crate) const DIR_MODE: u32 = 0o700;

/// Private file mode: owner can read and write.
pub(crate) const FILE_MODE: u32 = 0o600;

/// macOS `O_NOFOLLOW`.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) const O_NOFOLLOW: i32 = 0x100;

/// Linux `O_NOFOLLOW` (`0400000` octal).
#[cfg(target_os = "linux")]
pub(crate) const O_NOFOLLOW: i32 = 0x20000;

pub(crate) fn io_err(err: io::Error) -> CoreError {
    CoreError::from_io(&err)
}

pub(crate) fn rustix_err(err: rustix::io::Errno) -> CoreError {
    CoreError::from_io(&io::Error::from(err))
}

/// True when the inode belongs to the current effective user.
pub(crate) fn current_user_owns(meta: &Metadata) -> bool {
    meta.uid() == rustix::process::getuid().as_raw()
}

/// True when group, other, setuid, setgid, or sticky bits are present.
pub(crate) fn looser_than_private_dir(meta: &Metadata) -> bool {
    meta.mode() & 0o7777 & !DIR_MODE != 0
}

/// Sets the permission bits. The path must already be a non-symlink we created or own.
pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<(), CoreError> {
    let mut permissions = fs::symlink_metadata(path).map_err(io_err)?.permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions).map_err(io_err)
}
