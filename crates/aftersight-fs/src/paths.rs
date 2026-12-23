//! Application directories and the iCloud / Time Machine checks.

use std::path::{Component, Path, PathBuf};

use aftersight_core::CoreError;

use crate::dir::ensure_private_dir;
use crate::os::io_err;

/// Time Machine exclusion attribute set on `data_dir` and `media_dir`.
///
/// The value is the `backupd` marker used by local-first macOS apps. Time Machine
/// skips files and directories that carry it. The attribute is not a substitute
/// for encryption, and a full-disk backup can still copy the ciphertext.
pub const TIME_MACHINE_EXCLUDE_XATTR: &str = "com.apple.metadata:com_apple_backup_excludeItem";

#[cfg(target_os = "macos")]
const TIME_MACHINE_EXCLUDE_VALUE: &[u8] = b"com.apple.backupd";

const SYNCED_LOCATION: &str = "data directory must not live in Documents or Desktop";
#[cfg(windows)]
const ONEDRIVE_LOCATION: &str =
    "data directory must not live in a OneDrive folder; use %LOCALAPPDATA%\\Aftersight";
#[cfg(any(windows, target_os = "linux"))]
const NETWORK_LOCATION: &str = "data directory must be on a local disk, not a network share";
#[cfg(target_os = "linux")]
const FUSE_LOCATION: &str =
    "data directory must not be on a FUSE file system (sshfs, rclone, a sync client); \
     use ~/.local/share/aftersight on a local disk";
#[cfg(target_os = "linux")]
const WORLD_WRITABLE_LOCATION: &str =
    "data directory must not be under a directory other users can write to";

/// The API socket's file name in [`AppPaths::runtime_dir`]: `api.sock` in
/// `$XDG_RUNTIME_DIR/aftersight` on Linux (ADR 0043 As built), the Phase 0
/// `aftersight.sock` elsewhere.
#[cfg(target_os = "linux")]
pub const API_SOCKET_NAME: &str = "api.sock";
/// The API socket's file name in [`AppPaths::runtime_dir`]: `api.sock` in
/// `$XDG_RUNTIME_DIR/aftersight` on Linux (ADR 0043 As built), the Phase 0
/// `aftersight.sock` elsewhere.
#[cfg(not(target_os = "linux"))]
pub const API_SOCKET_NAME: &str = "aftersight.sock";

/// `statfs.f_type` magic numbers of network file systems (Linux).
#[cfg(target_os = "linux")]
const NETWORK_FS_MAGIC: [i64; 8] = [
    0x6969,      // NFS
    0x517B,      // SMB
    0xFF53_4D42, // CIFS
    0xFE53_4D42, // SMB2
    0x7375_7245, // Coda
    0x5346_414F, // AFS
    0x00C3_6400, // Ceph
    0x0102_1997, // 9P
];
/// `statfs.f_type` of FUSE (sshfs, rclone, gocryptfs, sync clients).
#[cfg(target_os = "linux")]
const FUSE_MAGIC: i64 = 0x6573_5546;

/// Resolved Aftersight directories.
///
/// `config_dir` equals `data_dir` so settings stay inside the tree that is kept
/// out of iCloud Drive and marked for Time Machine exclusion. `runtime_dir` is
/// `<data_dir>/run` and is never `/tmp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    data_dir: PathBuf,
    config_dir: PathBuf,
    logs_dir: PathBuf,
    media_dir: PathBuf,
    runtime_dir: PathBuf,
}

impl AppPaths {
    /// Directories under the current user's home.
    ///
    /// `data_dir` is `~/Library/Application Support/Aftersight`. `logs_dir` is
    /// `~/Library/Logs/Aftersight`. Fails when `HOME` is unset or when the data
    /// directory would sit inside `~/Documents` or `~/Desktop`.
    ///
    /// On Linux `data_dir` is `$XDG_DATA_HOME/aftersight` (only when that is
    /// an absolute path, as the XDG spec requires), else
    /// `~/.local/share/aftersight`; `logs_dir` is `<data_dir>/logs`; and
    /// `runtime_dir` (the API socket) is `$XDG_RUNTIME_DIR/aftersight`, or
    /// `<data_dir>/run` when the session has no runtime directory (a
    /// headless login without `pam_systemd`). Network, FUSE and
    /// world-writable locations are refused ([`reject_synced_location`]).
    ///
    /// On Windows `data_dir` is `%LOCALAPPDATA%\Aftersight` (never roaming)
    /// and `logs_dir` is `<data_dir>\logs`.
    pub fn system() -> Result<Self, CoreError> {
        #[cfg(windows)]
        {
            let local = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty());
            let Some(local) = local else {
                return Err(CoreError::io("LOCALAPPDATA is not set"));
            };
            let paths = Self::windows_layout(&lexical_absolute(Path::new(&local))?);
            reject_synced_location(&paths.data_dir)?;
            Ok(paths)
        }
        #[cfg(target_os = "linux")]
        {
            let absolute_env = |name: &str| {
                std::env::var_os(name)
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|path| normalize(&path))
            };
            let data_home = match absolute_env("XDG_DATA_HOME") {
                Some(data_home) => data_home,
                None => home_dir()?.join(".local").join("share"),
            };
            let mut paths = Self::linux_layout(&data_home);
            if let Some(runtime) = absolute_env("XDG_RUNTIME_DIR") {
                paths.runtime_dir = runtime.join("aftersight");
            }
            reject_synced_location(&paths.data_dir)?;
            Ok(paths)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
            let Some(home) = home else {
                return Err(CoreError::io("home directory is not set"));
            };
            Self::from_root(home)
        }
    }

    /// Directories under `root`, laid out like a home directory.
    ///
    /// Tests pass a temporary root. `root/Documents/...` and `root` values that
    /// resolve into the real `~/Documents` or `~/Desktop` are refused.
    pub fn from_root(root: impl AsRef<Path>) -> Result<Self, CoreError> {
        let root = lexical_absolute(root.as_ref())?;
        let paths = Self::layout(root);
        reject_synced_location(&paths.data_dir)?;
        Ok(paths)
    }

    /// Creates every directory at mode `0700` and excludes data and media from Time Machine.
    ///
    /// Runs the iCloud location check again so a symlink planted after construction
    /// is still refused.
    pub fn prepare(&self) -> Result<(), CoreError> {
        reject_synced_location(&self.data_dir)?;
        ensure_private_dir(&self.data_dir)?;
        ensure_private_dir(&self.config_dir)?;
        ensure_private_dir(&self.logs_dir)?;
        ensure_private_dir(&self.media_dir)?;
        ensure_private_dir(&self.runtime_dir)?;
        exclude_from_time_machine(&self.data_dir)?;
        exclude_from_time_machine(&self.media_dir)?;
        Ok(())
    }

    /// Database, settings, and captured metadata.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Settings file directory. This is the same path as [`Self::data_dir`].
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Log directory (`~/Library/Logs/Aftersight` for the system layout).
    pub fn logs_dir(&self) -> &Path {
        &self.logs_dir
    }

    /// Encrypted frame bytes (`<data_dir>/media`).
    pub fn media_dir(&self) -> &Path {
        &self.media_dir
    }

    /// Unix socket directory (`<data_dir>/run`).
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    #[cfg(windows)]
    fn layout(root: PathBuf) -> Self {
        Self::windows_layout(&root.join("AppData").join("Local"))
    }

    #[cfg(windows)]
    fn windows_layout(local_app_data: &Path) -> Self {
        let data_dir = local_app_data.join("Aftersight");
        Self {
            config_dir: data_dir.clone(),
            media_dir: data_dir.join("media"),
            runtime_dir: data_dir.join("run"),
            logs_dir: data_dir.join("logs"),
            data_dir,
        }
    }

    /// `root` is a home directory: `<root>/.local/share/aftersight`, with the
    /// runtime directory inside it (tests; [`system`](Self::system) moves it
    /// to `$XDG_RUNTIME_DIR`).
    #[cfg(target_os = "linux")]
    fn layout(root: PathBuf) -> Self {
        Self::linux_layout(&root.join(".local").join("share"))
    }

    #[cfg(target_os = "linux")]
    fn linux_layout(data_home: &Path) -> Self {
        let data_dir = data_home.join("aftersight");
        Self {
            config_dir: data_dir.clone(),
            media_dir: data_dir.join("media"),
            runtime_dir: data_dir.join("run"),
            logs_dir: data_dir.join("logs"),
            data_dir,
        }
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn layout(root: PathBuf) -> Self {
        let data_dir = root.join("Library").join("Application Support").join("Aftersight");
        let logs_dir = root.join("Library").join("Logs").join("Aftersight");
        Self {
            config_dir: data_dir.clone(),
            media_dir: data_dir.join("media"),
            runtime_dir: data_dir.join("run"),
            data_dir,
            logs_dir,
        }
    }
}

/// Refuses a data directory inside `~/Documents` or `~/Desktop`.
///
/// The check uses the lexical path and, when the path exists, the symlink-resolved
/// path. On macOS the folder names are compared without case, because the default
/// volume is case-insensitive. `HOME` must be set; a missing home fails closed.
pub fn reject_synced_location(data_dir: &Path) -> Result<(), CoreError> {
    let absolute = lexical_absolute(data_dir)?;
    #[cfg(windows)]
    reject_windows_location(&absolute)?;
    #[cfg(target_os = "linux")]
    reject_linux_location(&absolute)?;
    if location_is_synced(&absolute)? {
        return Err(CoreError::io(SYNCED_LOCATION));
    }
    if let Ok(canonical) = absolute.canonicalize() {
        if location_is_synced(&canonical)? {
            return Err(CoreError::io(SYNCED_LOCATION));
        }
    }
    Ok(())
}

/// Marks `path` so Time Machine skips it.
///
/// On macOS this sets [`TIME_MACHINE_EXCLUDE_XATTR`] without following a final
/// symlink. Other platforms have no Time Machine, so the call succeeds and does
/// nothing. The iCloud Documents/Desktop refusal still applies everywhere.
pub fn exclude_from_time_machine(path: &Path) -> Result<(), CoreError> {
    #[cfg(target_os = "macos")]
    {
        mark_excluded(path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn mark_excluded(path: &Path) -> Result<(), CoreError> {
    use crate::os::{current_user_owns, rustix_err};

    let meta = std::fs::symlink_metadata(path).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::io("refusing to mark a symlink for backup exclusion"));
    }
    if !current_user_owns(path, &meta) {
        return Err(CoreError::io("directory is owned by another user"));
    }
    rustix::fs::lsetxattr(
        path,
        TIME_MACHINE_EXCLUDE_XATTR,
        TIME_MACHINE_EXCLUDE_VALUE,
        rustix::fs::XattrFlags::empty(),
    )
    .map_err(rustix_err)?;
    Ok(())
}

fn location_is_synced(data_dir: &Path) -> Result<bool, CoreError> {
    let home = home_dir()?;
    let documents = lexical_absolute(&home.join("Documents"))?;
    let desktop = lexical_absolute(&home.join("Desktop"))?;
    Ok(is_same_or_inside(data_dir, &documents) || is_same_or_inside(data_dir, &desktop))
}

/// Windows: OneDrive folders (the `OneDrive*` variables) and network paths.
#[cfg(windows)]
fn reject_windows_location(absolute: &Path) -> Result<(), CoreError> {
    use std::path::Prefix;
    if let Some(Component::Prefix(prefix)) = absolute.components().next() {
        if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)) {
            return Err(CoreError::io(NETWORK_LOCATION));
        }
    }
    if crate::os::is_remote_drive(absolute) {
        return Err(CoreError::io(NETWORK_LOCATION));
    }
    for name in ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
        let Some(root) = std::env::var_os(name).filter(|value| !value.is_empty()) else {
            continue;
        };
        if is_same_or_inside(absolute, &lexical_absolute(Path::new(&root))?) {
            return Err(CoreError::io(ONEDRIVE_LOCATION));
        }
    }
    Ok(())
}

/// Linux: network and FUSE file systems (`statfs` magic of the nearest
/// existing ancestor), and any existing ancestor that other users can write
/// to without the sticky bit (they could rename the data directory away and
/// put their own in its place). `/tmp` (sticky) is allowed: the directory
/// itself is still created `0700` and owner-checked.
#[cfg(target_os = "linux")]
fn reject_linux_location(absolute: &Path) -> Result<(), CoreError> {
    match statfs_magic(absolute) {
        Some(FUSE_MAGIC) => return Err(CoreError::io(FUSE_LOCATION)),
        Some(magic) if NETWORK_FS_MAGIC.contains(&magic) => {
            return Err(CoreError::io(NETWORK_LOCATION));
        }
        _ => {}
    }
    if world_writable_ancestor(absolute).is_some() {
        return Err(CoreError::io(WORLD_WRITABLE_LOCATION));
    }
    Ok(())
}

/// The `statfs` type of the nearest existing ancestor of `path`.
#[cfg(target_os = "linux")]
fn statfs_magic(path: &Path) -> Option<i64> {
    let existing = path.ancestors().find(|ancestor| ancestor.exists())?;
    let stat = rustix::fs::statfs(existing).ok()?;
    #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
    Some(stat.f_type as i64)
}

/// `Some(true)` when `path` (or its nearest existing ancestor) is on a
/// network or FUSE file system. `None` when nothing could be read.
#[cfg(target_os = "linux")]
#[must_use]
pub fn network_mount(path: &Path) -> Option<bool> {
    let magic = statfs_magic(path)?;
    Some(magic == FUSE_MAGIC || NETWORK_FS_MAGIC.contains(&magic))
}

/// The nearest existing ancestor of `path` (symlinks resolved) that group or
/// other can write to without the sticky bit.
#[cfg(target_os = "linux")]
fn world_writable_ancestor(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let existing = path.ancestors().find(|ancestor| ancestor.exists())?;
    let resolved = existing.canonicalize().ok()?;
    resolved.ancestors().find_map(|ancestor| {
        let mode = std::fs::metadata(ancestor).ok()?.permissions().mode();
        (mode & 0o002 != 0 && mode & 0o1000 == 0).then(|| ancestor.to_path_buf())
    })
}

fn home_dir() -> Result<PathBuf, CoreError> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").filter(|value| !value.is_empty());
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
    let Some(home) = home else {
        return Err(CoreError::io("home directory is not set"));
    };
    lexical_absolute(Path::new(&home))
}

fn lexical_absolute(path: &Path) -> Result<PathBuf, CoreError> {
    let absolute = std::path::absolute(path).map_err(io_err)?;
    Ok(normalize(&absolute))
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_same_or_inside(path: &Path, parent: &Path) -> bool {
    let mut path_components = path.components();
    for component in parent.components() {
        match path_components.next() {
            Some(next) if component_eq(&next, &component) => {}
            _ => return false,
        }
    }
    true
}

fn component_eq(left: &Component<'_>, right: &Component<'_>) -> bool {
    #[cfg(any(target_os = "macos", windows))]
    {
        left.as_os_str().eq_ignore_ascii_case(right.as_os_str())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        left.as_os_str() == right.as_os_str()
    }
}
