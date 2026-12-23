//! The Windows implementations of the platform traits.
//!
//! The only module of this crate, with its siblings for the other operating
//! systems, where `unsafe` is allowed. Each block has a `// SAFETY:` comment
//! and a test (P2-05). API names and signatures (the `windows` crate 0.101)
//! are recorded in ADR 0042 "As built".

#![deny(unsafe_op_in_unsafe_fn)]

mod autostart;
mod dpapi;
mod keystore;
mod perms;
mod pipe;
mod power;
mod process;
mod session;
mod tpm;
mod util;

pub use autostart::{LogonTaskAutostart, RunKeyAutostart, RUN_KEY};
pub use keystore::{WindowsKeyStore, WrapBackend};
pub use perms::WindowsPerms;
pub use pipe::PipeIpc;
pub use power::WindowsPower;
pub use process::WindowsProcess;
pub use session::WindowsSession;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::autostart::{Autostart, AutostartError, AutostartMethod};
use crate::ipc::IpcTransport;
use crate::keystore::KeyStore;
use crate::perms::SecurePerms;
use crate::power::PowerSource;
use crate::process::ProcessIdentity;
use crate::session::SessionState;

pub(crate) fn keystore(data_dir: &Path) -> Arc<dyn KeyStore> {
    Arc::new(WindowsKeyStore::new(data_dir))
}

/// `testing::make_symlink`. Needs Developer Mode or the symlink privilege.
#[cfg(feature = "testing")]
pub(crate) fn make_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

pub(crate) fn passphrase_key_exists(_data_dir: &Path) -> bool {
    false
}

pub(crate) fn secure_perms() -> Arc<dyn SecurePerms> {
    Arc::new(WindowsPerms::new())
}

pub(crate) fn ipc(_dir: &Path) -> Arc<dyn IpcTransport> {
    Arc::new(PipeIpc::new())
}

pub(crate) fn session_state() -> Arc<dyn SessionState> {
    Arc::new(WindowsSession)
}

pub(crate) fn power_source() -> Arc<dyn PowerSource> {
    Arc::new(WindowsPower)
}

pub(crate) fn process_identity() -> Arc<dyn ProcessIdentity> {
    Arc::new(WindowsProcess)
}

pub(crate) fn autostart(
    label: &str,
    program: &Path,
    method: AutostartMethod,
) -> Result<Arc<dyn Autostart>, AutostartError> {
    Ok(match method {
        AutostartMethod::LoginItem => Arc::new(RunKeyAutostart::new(label, program)?),
        AutostartMethod::LogonTask => Arc::new(LogonTaskAutostart::new(label, program)?),
    })
}

pub(crate) fn current_user() -> Option<crate::ipc::UserId> {
    util::current_user_sid().map(crate::ipc::UserId::Sid)
}

/// `%LOCALAPPDATA%\Aftersight`: the per-machine, never-roaming data folder.
/// Roaming profiles would copy the encrypted data and the DPAPI blob to other
/// PCs at logon, where neither belongs.
#[must_use]
pub fn local_data_dir() -> Option<PathBuf> {
    util::local_app_data().map(|base| base.join("Aftersight"))
}
