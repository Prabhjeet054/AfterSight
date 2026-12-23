//! `SecurePerms` on Linux: the POSIX modes (`0700` / `0600`), and data
//! directories refused where the modes do not protect them.
//!
//! `secure_dir` refuses, with [`PermError::Location`]:
//!
//! - a network or FUSE file system (`statfs` magic: NFS, SMB/CIFS, Coda,
//!   AFS, Ceph, 9P, FUSE): the server or the FUSE daemon sees every byte,
//!   and modes there are advisory;
//! - a directory under a world-writable ancestor without the sticky bit:
//!   another user could rename it away and put their own in its place.
//!
//! The data directory itself is `$XDG_DATA_HOME/aftersight` (default
//! `~/.local/share/aftersight`) and the API socket's directory is
//! `$XDG_RUNTIME_DIR/aftersight` (`aftersight_fs::AppPaths`).

use std::path::Path;

use crate::perms::{PermError, PermReport, SecurePerms};
use crate::posix::PosixPerms;

/// POSIX modes plus the Linux location checks.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxPerms;

const NETWORK: &str = "the directory is on a network or FUSE file system; \
                       keep Aftersight data on a local disk (~/.local/share/aftersight)";
const WORLD_WRITABLE: &str =
    "the directory is under a directory other users can write to; choose a private location";

/// Why `path` is refused, if it is.
pub(crate) fn refused(path: &Path) -> Option<&'static str> {
    if aftersight_fs::network_mount(path) == Some(true) {
        return Some(NETWORK);
    }
    world_writable_ancestor(path).then_some(WORLD_WRITABLE)
}

/// An existing ancestor of `path` (symlinks resolved) is other-writable
/// without the sticky bit.
fn world_writable_ancestor(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(existing) = path.ancestors().skip(1).find(|ancestor| ancestor.exists()) else {
        return false;
    };
    let Ok(resolved) = existing.canonicalize() else { return false };
    resolved.ancestors().any(|ancestor| {
        std::fs::metadata(ancestor).is_ok_and(|meta| {
            meta.permissions().mode() & 0o002 != 0 && meta.permissions().mode() & 0o1000 == 0
        })
    })
}

impl SecurePerms for LinuxPerms {
    fn secure_dir(&self, path: &Path) -> Result<(), PermError> {
        if let Some(why) = refused(path) {
            return Err(PermError::Location(why));
        }
        PosixPerms.secure_dir(path)
    }

    fn secure_file(&self, path: &Path) -> Result<(), PermError> {
        PosixPerms.secure_file(path)
    }

    fn verify(&self, path: &Path) -> PermReport {
        PosixPerms.verify(path)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_dir_under_a_world_writable_parent_is_refused_but_sticky_tmp_is_not() {
        let temp = tempfile::tempdir().expect("temp");
        let open = temp.path().join("open");
        std::fs::create_dir(&open).expect("dir");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let inside = open.join("aftersight");
        assert_eq!(LinuxPerms.secure_dir(&inside), Err(PermError::Location(WORLD_WRITABLE)));
        assert!(!inside.exists(), "nothing created");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).expect("chmod");
        LinuxPerms.secure_dir(&inside).expect("sticky parent is fine");
        let mode = std::fs::metadata(&inside).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
