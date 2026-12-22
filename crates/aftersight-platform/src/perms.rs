//! Owner-only files and directories: the `SecurePerms` trait and its report.

use std::path::{Path, PathBuf};

/// A permission failure. Messages contain no path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PermError {
    /// The path is a symlink, or a component that must be a directory is not one.
    NotPlain(&'static str),
    /// The path is owned by another user.
    NotOwner,
    /// The OS refused the change.
    Io(&'static str),
    /// The path is somewhere Aftersight refuses to keep data: a network share
    /// or a cloud-synced folder (OneDrive). The message says what to do.
    Location(&'static str),
    /// This OS has no implementation yet.
    Unsupported(&'static str),
}

impl std::fmt::Display for PermError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPlain(what)
            | Self::Io(what)
            | Self::Location(what)
            | Self::Unsupported(what) => f.write_str(what),
            Self::NotOwner => f.write_str("the path is owned by another user"),
        }
    }
}

impl std::error::Error for PermError {}

/// What [`SecurePerms::verify`] found. `None` means "this OS cannot tell".
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PermReport {
    /// The path exists.
    pub exists: bool,
    /// The path itself is a symlink.
    pub is_symlink: bool,
    /// The current user owns the path.
    pub owned_by_current_user: bool,
    /// Only the owner (and, on Windows, SYSTEM) has any access to the path.
    pub owner_only: bool,
    /// Entries under a directory that are not owner-only or not owned by the
    /// current user, relative to the path. At most [`MAX_LISTED`] are listed.
    pub loose_entries: Vec<PathBuf>,
    /// Access control entries inherited from a parent (Windows). `None` where
    /// the OS has no inheritance (POSIX modes).
    pub inherited_entries: Option<bool>,
    /// The nearest ancestor that another user or group can write to without a
    /// sticky bit: someone else could swap the path.
    pub writable_ancestor: Option<PathBuf>,
    /// The path is on a network file system (NFS, SMB, AFP, WebDAV, FUSE) or
    /// a Windows network share.
    pub network_mount: Option<bool>,
    /// The path is inside a cloud-synced folder (OneDrive on Windows), which
    /// would upload the encrypted data and break atomic renames. `None` where
    /// this OS cannot tell.
    pub synced_folder: Option<bool>,
    /// Broad groups granted access to the path itself (Windows: `Everyone`,
    /// `Users`, `Authenticated Users`, `Guests`). Empty when none, or where
    /// this OS has no such entries (POSIX reports group and other access
    /// through `owner_only`).
    pub broad_access: Vec<String>,
}

/// The most loose entries a report lists.
pub const MAX_LISTED: usize = 64;

impl PermReport {
    /// True when nothing in the report weakens owner-only access. A field the
    /// OS cannot tell (`None`) does not fail the check.
    #[must_use]
    pub fn is_secure(&self) -> bool {
        self.exists
            && !self.is_symlink
            && self.owned_by_current_user
            && self.owner_only
            && self.loose_entries.is_empty()
            && self.inherited_entries != Some(true)
            && self.writable_ancestor.is_none()
            && self.network_mount != Some(true)
            && self.synced_folder != Some(true)
            && self.broad_access.is_empty()
    }
}

/// Owner-only access for the data directory and every file in it.
pub trait SecurePerms: Send + Sync {
    /// Creates `path` (and missing parents) owner-only, or tightens an existing
    /// directory the current user owns. A symlink or a directory owned by
    /// another user is refused.
    ///
    /// # Errors
    ///
    /// The path is unsafe or the OS refused.
    fn secure_dir(&self, path: &Path) -> Result<(), PermError>;

    /// Makes an existing file owner-only. A symlink or a file owned by another
    /// user is refused.
    ///
    /// # Errors
    ///
    /// The path is unsafe or the OS refused.
    fn secure_file(&self, path: &Path) -> Result<(), PermError>;

    /// Reports on `path`, and on every entry under it when it is a directory
    /// (symlinks are reported, never followed). Never changes anything.
    fn verify(&self, path: &Path) -> PermReport;
}
