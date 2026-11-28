//! Temporary file, fsync, then rename. Mode `0600`. `aftersight-fs` replaces this later.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use aftersight_core::CoreError;

use crate::error::{ConfigError, Rejection};
use crate::settings::Settings;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

/// macOS `O_NOFOLLOW`.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const O_NOFOLLOW: i32 = 0x100;

/// Linux `O_NOFOLLOW` (`0400000` octal).
#[cfg(target_os = "linux")]
const O_NOFOLLOW: i32 = 0x20000;

impl Settings {
    /// Writes `<config_dir>/settings.toml` if [`Settings::validate`] is empty.
    ///
    /// The directory is created mode `0700`. The file is created mode `0600`
    /// beside the destination and renamed into place. A symlink at the
    /// destination is refused.
    pub fn save(&self, config_dir: &Path) -> Result<(), ConfigError> {
        let violations = self.validate();
        if !violations.is_empty() {
            return Err(ConfigError::rejected(
                violations.into_iter().map(|violation| Rejection::Invalid { violation }).collect(),
            ));
        }
        let bytes = self.to_toml()?;
        atomic_write(config_dir, bytes.as_bytes())
    }
}

fn atomic_write(dir: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    if is_symlink(dir) {
        return Err(io_message("settings directory is a symlink"));
    }
    fs::create_dir_all(dir).map_err(|error| ConfigError::Io(CoreError::from_io(&error)))?;
    set_dir_mode(dir)?;
    let dest = dir.join("settings.toml");
    if is_symlink(&dest) {
        return Err(io_message("settings path is a symlink"));
    }
    let tmp = dir.join(tmp_name());
    let write_result = write_private(&tmp, bytes);
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
        return write_result;
    }
    if let Err(error) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(ConfigError::Io(CoreError::from_io(&error)));
    }
    set_file_mode(&dest)?;
    sync_dir(dir)?;
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    if is_symlink(path) {
        return Err(io_message("settings path is a symlink"));
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
        options.custom_flags(O_NOFOLLOW);
    }
    let mut file =
        options.open(path).map_err(|error| ConfigError::Io(CoreError::from_io(&error)))?;
    file.write_all(bytes).map_err(|error| ConfigError::Io(CoreError::from_io(&error)))?;
    file.sync_all().map_err(|error| ConfigError::Io(CoreError::from_io(&error)))?;
    set_file_mode(path)
}

fn sync_dir(dir: &Path) -> Result<(), ConfigError> {
    let file = File::open(dir).map_err(|error| ConfigError::Io(CoreError::from_io(&error)))?;
    file.sync_all().map_err(|error| ConfigError::Io(CoreError::from_io(&error)))
}

fn tmp_name() -> String {
    let nanos =
        SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_nanos()).unwrap_or(0);
    format!("settings.toml.tmp.{}.{}", std::process::id(), nanos)
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).map(|meta| meta.file_type().is_symlink()).unwrap_or(false)
}

fn io_message(message: &'static str) -> ConfigError {
    ConfigError::Io(CoreError::io(message))
}

#[cfg(unix)]
fn set_dir_mode(path: &Path) -> Result<(), ConfigError> {
    let mut permissions = fs::metadata(path)
        .map_err(|error| ConfigError::Io(CoreError::from_io(&error)))?
        .permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(path, permissions)
        .map_err(|error| ConfigError::Io(CoreError::from_io(&error)))
}

#[cfg(unix)]
fn set_file_mode(path: &Path) -> Result<(), ConfigError> {
    let mut permissions = fs::metadata(path)
        .map_err(|error| ConfigError::Io(CoreError::from_io(&error)))?
        .permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(path, permissions)
        .map_err(|error| ConfigError::Io(CoreError::from_io(&error)))
}

#[cfg(not(unix))]
fn set_dir_mode(_path: &Path) -> Result<(), ConfigError> {
    Err(io_message("private settings require a unix platform"))
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path) -> Result<(), ConfigError> {
    Err(io_message("private settings require a unix platform"))
}
