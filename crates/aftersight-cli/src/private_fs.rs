//! Owner-only files and directories for `doctor` and `export`, on every OS.
//!
//! POSIX: modes (`0700` directories, `0600` files) and the owner uid.
//! Windows: the platform's protected owner-only DACL
//! (`aftersight_api::secure_perms`, ADR 0042), which is what "mode 0700"
//! means there; there is no socket file (the API is a named pipe).
//!
//! Nothing here deletes or replaces an existing file.

use std::fs::File;
use std::io;
use std::path::Path;

/// What a path is, for the doctor's checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dir,
    Socket,
    Other,
}

/// One inspected path.
#[derive(Clone, Debug)]
pub struct Entry {
    pub kind: Kind,
    /// Owned by the user running the CLI.
    pub mine: bool,
    /// Someone other than the owner has access (POSIX: any group or other
    /// bit set that `want` does not allow; Windows: not owner-only).
    pub loose: bool,
    /// The POSIX mode bits, for messages; `None` on Windows.
    pub mode: Option<u32>,
}

impl Entry {
    /// "mode 0755" on POSIX, "access for other users" on Windows.
    #[must_use]
    pub fn describe(&self) -> String {
        match self.mode {
            Some(mode) => format!("mode {:04o}", mode & 0o7777),
            None => "access for other users".to_owned(),
        }
    }
}

#[cfg(unix)]
mod os {
    use std::fs::{DirBuilder, File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{
        DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
    };
    use std::path::Path;

    use super::{Entry, Kind};

    pub fn inspect(path: &Path, loose_bits: u32) -> Option<Entry> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        let kind = if meta.is_dir() {
            Kind::Dir
        } else if meta.file_type().is_socket() {
            Kind::Socket
        } else {
            Kind::Other
        };
        Some(Entry {
            kind,
            mine: meta.uid() == aftersight_api::current_uid(),
            loose: meta.mode() & loose_bits != 0,
            mode: Some(meta.mode()),
        })
    }

    pub fn make_private_dir(path: &Path) -> io::Result<()> {
        DirBuilder::new().mode(0o700).create(path)
    }

    pub fn tighten(path: &Path, dir: bool) -> io::Result<()> {
        let mode = if dir { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }

    pub fn create_private_file(path: &Path) -> io::Result<File> {
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
    }
}

#[cfg(windows)]
mod os {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::path::Path;

    use super::{Entry, Kind};

    pub fn inspect(path: &Path, _loose_bits: u32) -> Option<Entry> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        let kind = if meta.is_dir() { Kind::Dir } else { Kind::Other };
        let report = aftersight_api::secure_perms().verify(path);
        Some(Entry {
            kind,
            mine: report.owned_by_current_user,
            loose: !report.owner_only,
            mode: None,
        })
    }

    fn denied(_: aftersight_api::PermError) -> io::Error {
        io::Error::from(io::ErrorKind::PermissionDenied)
    }

    pub fn make_private_dir(path: &Path) -> io::Result<()> {
        std::fs::create_dir(path)?;
        aftersight_api::secure_perms().secure_dir(path).map_err(denied)
    }

    pub fn tighten(path: &Path, dir: bool) -> io::Result<()> {
        let perms = aftersight_api::secure_perms();
        if dir { perms.secure_dir(path) } else { perms.secure_file(path) }.map_err(denied)
    }

    /// The file is created empty, made owner-only, and only then returned
    /// for writing: no byte is written while it carries inherited access.
    pub fn create_private_file(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        aftersight_api::secure_perms().secure_file(path).map_err(denied)?;
        Ok(file)
    }
}

/// Inspects `path` without following a symlink. `loose_bits` are the POSIX
/// mode bits that count as too open (`0o077` for a directory, `0o177` for
/// the socket); Windows asks whether the DACL is owner-only.
#[must_use]
pub fn inspect(path: &Path, loose_bits: u32) -> Option<Entry> {
    os::inspect(path, loose_bits)
}

/// Creates one directory (not its parents), owner-only from the start on
/// POSIX, tightened right after creation on Windows.
///
/// # Errors
///
/// It exists already, the parent is missing, or access could not be set.
pub fn make_private_dir(path: &Path) -> io::Result<()> {
    os::make_private_dir(path)
}

/// Makes an existing directory (`dir`) or file owner-only.
///
/// # Errors
///
/// The permissions could not be changed.
pub fn tighten(path: &Path, dir: bool) -> io::Result<()> {
    os::tighten(path, dir)
}

/// Creates a new owner-only file; never opens an existing one.
///
/// # Errors
///
/// It exists already, or it could not be created or protected.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    os::create_private_file(path)
}
