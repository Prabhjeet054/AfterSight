//! `SecurePerms` with POSIX modes: directories `0700`, files `0600`.

use std::fs::{self, Metadata};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};

use crate::perms::{PermError, PermReport, SecurePerms, MAX_LISTED};

/// Entries `verify` walks under one directory before it stops counting.
const MAX_WALK: usize = 200_000;

/// Owner-only POSIX permissions.
#[derive(Clone, Copy, Debug, Default)]
pub struct PosixPerms;

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Group or other may read, write or search.
fn shared(meta: &Metadata) -> bool {
    meta.mode() & 0o077 != 0
}

impl SecurePerms for PosixPerms {
    fn secure_dir(&self, path: &Path) -> Result<(), PermError> {
        aftersight_fs::ensure_private_dir(path).map_err(|err| match err.message() {
            "directory is owned by another user" => PermError::NotOwner,
            "directory path is a symlink" => PermError::NotPlain("the directory is a symlink"),
            "path is not a directory" => PermError::NotPlain("the path is not a directory"),
            _ => PermError::Io("the directory could not be made private"),
        })
    }

    fn secure_file(&self, path: &Path) -> Result<(), PermError> {
        // O_NOFOLLOW: a symlink planted at `path` is refused, not followed.
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|err| {
            if err == rustix::io::Errno::LOOP {
                PermError::NotPlain("the file is a symlink")
            } else {
                PermError::Io("the file could not be opened")
            }
        })?;
        let stat =
            rustix::fs::fstat(&fd).map_err(|_| PermError::Io("the file could not be read"))?;
        if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
            return Err(PermError::NotPlain("the path is not a regular file"));
        }
        if stat.st_uid != me() {
            return Err(PermError::NotOwner);
        }
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o600))
            .map_err(|_| PermError::Io("the file mode could not be set"))
    }

    fn verify(&self, path: &Path) -> PermReport {
        let mut report = PermReport::default();
        let Ok(meta) = fs::symlink_metadata(path) else {
            return report;
        };
        report.exists = true;
        report.is_symlink = meta.file_type().is_symlink();
        report.owned_by_current_user = meta.uid() == me();
        report.owner_only = !report.is_symlink && !shared(&meta);
        report.inherited_entries = None;
        report.writable_ancestor = writable_ancestor(path);
        report.network_mount = crate::sys::network_mount(path);
        // No cloud-sync detection on POSIX yet: iCloud Drive and Dropbox are
        // ordinary local folders to the file system.
        report.synced_folder = None;
        if meta.is_dir() {
            report.loose_entries = loose_entries(path);
        }
        report
    }
}

/// The nearest ancestor of `path` that someone else could use to swap it:
/// writable by group or other without the sticky bit, or owned by a user other
/// than this one and root.
fn writable_ancestor(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    // Resolve symlinked ancestors (`/var` -> `/private/var`), so the modes
    // checked are those of the directories actually walked.
    let parent = absolute.parent()?;
    let resolved = fs::canonicalize(parent).ok()?;
    let uid = me();
    for ancestor in resolved.ancestors() {
        let Ok(meta) = fs::metadata(ancestor) else {
            continue;
        };
        let mode = meta.permissions().mode();
        let others_write = mode & 0o022 != 0 && mode & 0o1000 == 0;
        let foreign_owner = meta.uid() != uid && meta.uid() != 0;
        if others_write || foreign_owner {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// Entries under `dir` that are shared, owned by someone else, or symlinks.
fn loose_entries(dir: &Path) -> Vec<PathBuf> {
    let uid = me();
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut walked = 0_usize;
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            walked += 1;
            if walked > MAX_WALK || found.len() >= MAX_LISTED {
                return found;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let symlink = meta.file_type().is_symlink();
            if symlink || shared(&meta) || meta.uid() != uid {
                found.push(path.strip_prefix(dir).map_or_else(|_| path.clone(), Path::to_path_buf));
            }
            if meta.is_dir() && !symlink {
                stack.push(path);
            }
        }
    }
    found
}
