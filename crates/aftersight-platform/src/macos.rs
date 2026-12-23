//! The macOS implementations of the platform traits.
//!
//! The only module of this crate, with its siblings for the other operating
//! systems, where `unsafe` is allowed. Each block has a `// SAFETY:` comment
//! and a test. Moved here in P2-04 with no behaviour change: the Keychain
//! store from `aftersight-crypto`, the lock probe, the IOKit and
//! `NSProcessInfo` power readers and the libproc / Security.framework process
//! probe from `aftersight-capture-macos`. Permissions and the Unix socket are
//! the shared POSIX code in `crate::posix`.

#![deny(unsafe_op_in_unsafe_fn)]

mod autostart;
mod cf;
mod keychain;
mod power;
mod process;
mod session;

use std::path::{Path, PathBuf};

pub use autostart::LaunchAgent;
pub use keychain::{MacKeychain, MASTER_KEY_SERVICE};
pub use power::MacPower;
pub use process::MacProcess;
pub use session::MacSessionProbe;

use std::sync::Arc;

use crate::autostart::{Autostart, AutostartError};
use crate::ipc::IpcTransport;
use crate::keystore::KeyStore;
use crate::perms::SecurePerms;
use crate::posix::{PosixPerms, UnixIpc};
use crate::power::PowerSource;
use crate::process::ProcessIdentity;
use crate::session::{PolledSession, SessionState, SESSION_POLL_INTERVAL};

/// `MNT_LOCAL` in `statfs.f_flags`: the file system is on a local device.
const MNT_LOCAL: u32 = 0x0000_1000;

/// `Some(true)` when `path` is on a file system that is not local (NFS, SMB,
/// AFP, WebDAV). Walks up to the nearest existing ancestor.
pub(crate) fn network_mount(path: &Path) -> Option<bool> {
    let existing = path.ancestors().find(|ancestor| ancestor.exists())?;
    let stat = rustix::fs::statfs(existing).ok()?;
    Some(stat.f_flags & MNT_LOCAL == 0)
}

/// The executable of `pid` (libproc).
pub(crate) fn exe_path(pid: u32) -> Option<PathBuf> {
    process::pid_path(i32::try_from(pid).ok()?)
}

pub(crate) fn keystore(_data_dir: &Path) -> Arc<dyn KeyStore> {
    Arc::new(MacKeychain::new())
}

/// `testing::make_symlink`.
#[cfg(feature = "testing")]
pub(crate) fn make_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

pub(crate) fn passphrase_key_exists(_data_dir: &Path) -> bool {
    false
}

pub(crate) fn secure_perms() -> Arc<dyn SecurePerms> {
    Arc::new(PosixPerms)
}

pub(crate) fn ipc(dir: &Path) -> Arc<dyn IpcTransport> {
    Arc::new(UnixIpc::new(dir))
}

pub(crate) fn session_state() -> Arc<dyn SessionState> {
    Arc::new(PolledSession::new(MacSessionProbe, SESSION_POLL_INTERVAL))
}

pub(crate) fn power_source() -> Arc<dyn PowerSource> {
    Arc::new(MacPower)
}

pub(crate) fn process_identity() -> Arc<dyn ProcessIdentity> {
    Arc::new(MacProcess)
}

pub(crate) fn autostart(
    label: &str,
    program: &Path,
    method: crate::AutostartMethod,
) -> Result<Arc<dyn Autostart>, AutostartError> {
    match method {
        crate::AutostartMethod::LoginItem => Ok(Arc::new(LaunchAgent::new(label, program)?)),
        crate::AutostartMethod::LogonTask => {
            Err(AutostartError::Unsupported("logon tasks are a Windows method"))
        }
    }
}

pub(crate) fn current_user() -> Option<crate::ipc::UserId> {
    crate::posix::current_user()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_temp_dir_is_local_and_a_missing_path_uses_its_ancestor() {
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(network_mount(dir.path()), Some(false));
        assert_eq!(network_mount(&dir.path().join("not/yet")), Some(false));
    }
}
