//! The Linux implementations of the platform traits (P2-08, ADR 0043).
//!
//! The only module of this crate, with its siblings for the other operating
//! systems, where `unsafe` is allowed. Each block has a `// SAFETY:` comment
//! and a test (`locked`: the `mlock`ed key page).
//!
//! | Trait | Implementation |
//! |---|---|
//! | `KeyStore` | [`SecretServiceStore`] (default, `oo7`), or [`PassphraseKeyStore`] (explicit; Argon2id) |
//! | `SecurePerms` | [`LinuxPerms`]: POSIX `0700`/`0600`, refuses network/FUSE and world-writable locations |
//! | `IpcTransport` | `UnixIpc` in `$XDG_RUNTIME_DIR/aftersight` (`api.sock`), peer uid from `SO_PEERCRED` |
//! | `SessionState` | [`LinuxSessionProbe`] (logind, screen saver fallback) polled every second |
//! | `PowerSource` | [`LinuxPower`] (UPower, power-profiles-daemon, sysfs thermal, logind sleep) |
//! | `ProcessIdentity` | [`LinuxProcess`] (`/proc`; no code signer; package owner) |
//! | `Autostart` | [`SystemdUnit`] (daemon) and [`XdgAutostart`] (tray app) |
#![deny(unsafe_op_in_unsafe_fn)]

mod autostart;
mod bus;
mod locked;
mod passphrase;
mod perms;
mod power;
mod process;
mod secret_service;
mod session;

use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use autostart::{SystemdUnit, XdgAutostart};
pub use locked::{core_dumps_disabled, disable_core_dumps};
pub use passphrase::{
    blob_path as passphrase_blob_path, PassphraseKeyStore, ARGON2_M_COST_KIB, ARGON2_P_COST,
    ARGON2_T_COST, MIN_PASSPHRASE_CHARS, PASSPHRASE_BLOB, SHORT_PASSPHRASE, WRONG_PASSPHRASE,
};
pub use perms::LinuxPerms;
pub use power::LinuxPower;
pub use process::LinuxProcess;
pub use secret_service::{SecretServiceStore, MASTER_KEY_APP, MASTER_KEY_LABEL};
pub use session::LinuxSessionProbe;

use crate::autostart::{Autostart, AutostartError};
use crate::ipc::IpcTransport;
use crate::keystore::KeyStore;
use crate::perms::SecurePerms;
use crate::posix::UnixIpc;
use crate::power::PowerSource;
use crate::process::ProcessIdentity;
use crate::session::{PolledSession, SessionState, SESSION_POLL_INTERVAL};

/// Which Linux keystore holds the master key (setting
/// `platform.linux.keystore`; switching is an explicit re-wrap, never
/// automatic).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinuxKeyStoreMode {
    /// The Secret Service (default).
    SecretService,
    /// The passphrase-wrapped blob in the data directory.
    Passphrase,
}

impl LinuxKeyStoreMode {
    /// The mode `data_dir` is in: passphrase when it holds a
    /// passphrase-wrapped key, else Secret Service.
    #[must_use]
    pub fn of(data_dir: &Path) -> Self {
        if PassphraseKeyStore::exists(data_dir) {
            Self::Passphrase
        } else {
            Self::SecretService
        }
    }

    /// The mode the daemon opens for `data_dir` when the user chose
    /// `preferred`: a passphrase-wrapped key already there always wins (the
    /// data is keyed with it; switching would orphan it), else `preferred`.
    #[must_use]
    pub fn for_data_dir(data_dir: &Path, preferred: Self) -> Self {
        match Self::of(data_dir) {
            Self::Passphrase => Self::Passphrase,
            Self::SecretService => preferred,
        }
    }

    /// The key store of this mode for `data_dir`. A passphrase store starts
    /// locked: every call is `Locked` until the desktop app unlocks it.
    #[must_use]
    pub fn store(self, data_dir: &Path) -> Arc<dyn KeyStore> {
        match self {
            Self::Passphrase => Arc::new(PassphraseKeyStore::new(data_dir)),
            Self::SecretService => Arc::new(SecretServiceStore::new()),
        }
    }
}

/// `Some(true)` when `path` is on a network or FUSE file system.
pub(crate) fn network_mount(path: &Path) -> Option<bool> {
    aftersight_fs::network_mount(path)
}

/// The executable of `pid`, from `/proc/<pid>/exe`.
pub(crate) fn exe_path(pid: u32) -> Option<PathBuf> {
    process::exe_path(pid)
}

/// The store for `data_dir`'s mode ([`LinuxKeyStoreMode::of`]). A daemon in
/// passphrase mode builds a [`PassphraseKeyStore`] itself, to unlock it.
pub(crate) fn keystore(data_dir: &Path) -> Arc<dyn KeyStore> {
    LinuxKeyStoreMode::of(data_dir).store(data_dir)
}

/// `testing::make_symlink`.
#[cfg(feature = "testing")]
pub(crate) fn make_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

pub(crate) fn passphrase_key_exists(data_dir: &Path) -> bool {
    PassphraseKeyStore::exists(data_dir)
}

pub(crate) fn secure_perms() -> Arc<dyn SecurePerms> {
    Arc::new(LinuxPerms)
}

pub(crate) fn ipc(dir: &Path) -> Arc<dyn IpcTransport> {
    Arc::new(UnixIpc::new(dir))
}

pub(crate) fn session_state() -> Arc<dyn SessionState> {
    Arc::new(PolledSession::new(LinuxSessionProbe::new(), SESSION_POLL_INTERVAL))
}

pub(crate) fn power_source() -> Arc<dyn PowerSource> {
    Arc::new(LinuxPower::new())
}

pub(crate) fn process_identity() -> Arc<dyn ProcessIdentity> {
    Arc::new(LinuxProcess)
}

pub(crate) fn autostart(
    label: &str,
    program: &Path,
    method: crate::AutostartMethod,
) -> Result<Arc<dyn Autostart>, AutostartError> {
    match method {
        crate::AutostartMethod::LoginItem => Ok(Arc::new(SystemdUnit::new(label, program)?)),
        crate::AutostartMethod::LogonTask => {
            Err(AutostartError::Unsupported("a logon task exists only on Windows"))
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
    fn this_process_has_a_proc_exe_and_the_temp_dir_is_local() {
        let me = exe_path(std::process::id()).expect("/proc/self/exe");
        assert_eq!(
            std::fs::canonicalize(me).expect("canonical"),
            std::fs::canonicalize(std::env::current_exe().expect("exe")).expect("canonical")
        );
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(network_mount(dir.path()), Some(false));
    }

    #[test]
    fn the_mode_follows_the_blob() {
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(LinuxKeyStoreMode::of(dir.path()), LinuxKeyStoreMode::SecretService);
        assert_eq!(keystore(dir.path()).kind(), crate::KeyStoreKind::SecretService);
        let blob = passphrase::blob_path(dir.path());
        std::fs::create_dir_all(blob.parent().expect("dir")).expect("dir");
        std::fs::write(&blob, b"x").expect("blob");
        assert_eq!(LinuxKeyStoreMode::of(dir.path()), LinuxKeyStoreMode::Passphrase);
        assert_eq!(keystore(dir.path()).kind(), crate::KeyStoreKind::Passphrase);
    }
}
