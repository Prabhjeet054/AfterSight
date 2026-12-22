//! Mode bits, ownership, and `O_NOFOLLOW` for macOS and Linux. `win_util.rs`
//! has the same functions for Windows.

use std::fs::{self, Metadata};
use std::io;
use std::path::Path;

use aftersight_core::CoreError;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// Private directory mode: owner can read, write, and search.
const DIR_MODE: u32 = 0o700;

/// Private file mode: owner can read and write.
const FILE_MODE: u32 = 0o600;

/// macOS `O_NOFOLLOW`.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const O_NOFOLLOW: i32 = 0x100;

/// Linux `O_NOFOLLOW` (`0400000` octal).
#[cfg(target_os = "linux")]
const O_NOFOLLOW: i32 = 0x20000;

pub(crate) fn io_err(err: io::Error) -> CoreError {
    CoreError::from_io(&err)
}

pub(crate) fn rustix_err(err: rustix::io::Errno) -> CoreError {
    CoreError::from_io(&io::Error::from(err))
}

/// True when the inode belongs to the current effective user.
pub(crate) fn current_user_owns(_path: &Path, meta: &Metadata) -> bool {
    meta.uid() == rustix::process::getuid().as_raw()
}

/// [`current_user_owns`] for an open file.
pub(crate) fn current_user_owns_file(_file: &fs::File, meta: &Metadata) -> bool {
    meta.uid() == rustix::process::getuid().as_raw()
}

/// True when group, other, setuid, setgid, or sticky bits are present.
pub(crate) fn looser_than_private_dir(_path: &Path, meta: &Metadata) -> bool {
    meta.mode() & 0o7777 & !DIR_MODE != 0
}

/// Mode `0700` for a directory this crate created or tightens.
pub(crate) fn make_private_dir(path: &Path) -> Result<(), CoreError> {
    set_mode(path, DIR_MODE)
}

/// Mode `0600` for a file this crate wrote.
pub(crate) fn make_private_file(path: &Path) -> Result<(), CoreError> {
    set_mode(path, FILE_MODE)
}

/// A `DirBuilder` that creates mode-`0700` directories.
pub(crate) fn private_dir_builder() -> fs::DirBuilder {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.mode(DIR_MODE);
    builder
}

/// Refuses a final symlink at open, and creates files at mode `0600`.
pub(crate) fn no_follow(options: &mut fs::OpenOptions, create: bool) {
    use std::os::unix::fs::OpenOptionsExt;
    if create {
        options.mode(FILE_MODE);
    }
    options.custom_flags(O_NOFOLLOW);
}

/// Syncs a directory so a rename inside it is durable.
pub(crate) fn sync_dir(dir: &Path) -> Result<(), CoreError> {
    let file = fs::File::open(dir).map_err(io_err)?;
    file.sync_all().map_err(io_err)
}

/// Fills `bytes` from the kernel's random source.
pub(crate) fn random_bytes(bytes: &mut [u8]) -> Result<(), CoreError> {
    use std::io::Read;
    let mut file = fs::File::open("/dev/urandom").map_err(io_err)?;
    file.read_exact(bytes).map_err(io_err)
}

/// Bytes an unprivileged process may still allocate (`statvfs`
/// `f_bavail * f_frsize`).
pub(crate) fn free_bytes(path: &Path) -> Result<u64, CoreError> {
    let stat = rustix::fs::statvfs(path).map_err(rustix_err)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Sets the permission bits. The path must already be a non-symlink we created or own.
fn set_mode(path: &Path, mode: u32) -> Result<(), CoreError> {
    let mut permissions = fs::symlink_metadata(path).map_err(io_err)?.permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions).map_err(io_err)
}
