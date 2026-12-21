//! Fail-closed stand-ins for a trait an OS does not implement yet.
//!
//! Each refuses rather than guesses: no keystore means no key (never a
//! plaintext file), an unknown session counts as locked, and so on.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::autostart::{Autostart, AutostartError};
use crate::ipc::{BoxFuture, IpcError, IpcListener, IpcStream, IpcTransport};
use crate::keystore::{Availability, KeyStore, KeyStoreError, KeyStoreKind, MasterSecret};
use crate::perms::{PermError, PermReport, SecurePerms};
use crate::power::{PowerSource, ThermalState};
use crate::process::{ProcessError, ProcessIdentity, SignerId};
use crate::session::{SessionEvents, SessionState};

/// The stand-in for every trait. `reason` names the prompt that adds the
/// real implementation.
#[derive(Clone, Copy, Debug)]
pub struct Unsupported {
    reason: &'static str,
}

impl Unsupported {
    /// A stand-in that reports `reason`.
    #[must_use]
    pub const fn new(reason: &'static str) -> Self {
        Self { reason }
    }
}

impl KeyStore for Unsupported {
    fn kind(&self) -> KeyStoreKind {
        KeyStoreKind::Unsupported
    }

    fn is_available(&self) -> Availability {
        Availability::Unsupported { reason: self.reason.to_owned() }
    }

    fn load_master(&self, _deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        Err(KeyStoreError::Unsupported(self.reason.to_owned()))
    }

    fn load_or_create_master(&self, _deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        Err(KeyStoreError::Unsupported(self.reason.to_owned()))
    }

    fn delete_master(&self) -> Result<(), KeyStoreError> {
        Err(KeyStoreError::Unsupported(self.reason.to_owned()))
    }
}

impl SecurePerms for Unsupported {
    fn secure_dir(&self, _path: &Path) -> Result<(), PermError> {
        Err(PermError::Unsupported(self.reason))
    }

    fn secure_file(&self, _path: &Path) -> Result<(), PermError> {
        Err(PermError::Unsupported(self.reason))
    }

    /// An empty report, which is never secure.
    fn verify(&self, _path: &Path) -> PermReport {
        PermReport::default()
    }
}

impl IpcTransport for Unsupported {
    fn bind(&self, _name: &str) -> Result<IpcListener, IpcError> {
        Err(IpcError::Unsupported(self.reason))
    }

    fn connect<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, Result<IpcStream, IpcError>> {
        let reason = self.reason;
        Box::pin(async move { Err(IpcError::Unsupported(reason)) })
    }
}

impl SessionState for Unsupported {
    /// Locked: capture never runs on an unknown session.
    fn is_locked(&self) -> bool {
        true
    }

    fn is_remote_session(&self) -> bool {
        false
    }

    /// Switched away: capture never runs on an unknown session.
    fn is_fast_user_switched_away(&self) -> bool {
        true
    }

    /// A stream that ends at once.
    fn events(&self) -> SessionEvents {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        crate::session::stream_of(rx)
    }
}

impl PowerSource for Unsupported {
    fn on_battery(&self) -> Option<bool> {
        None
    }

    fn battery_pct(&self) -> Option<u8> {
        None
    }

    fn low_power_mode(&self) -> bool {
        false
    }

    fn thermal(&self) -> ThermalState {
        ThermalState::Unknown
    }
}

impl ProcessIdentity for Unsupported {
    fn exe_path(&self, _pid: u32) -> Result<PathBuf, ProcessError> {
        Err(ProcessError::Unsupported)
    }

    fn code_signer(&self, _pid: u32) -> Option<SignerId> {
        None
    }

    fn tcp_listeners(&self, _addr: std::net::SocketAddr) -> Result<Vec<u32>, ProcessError> {
        Err(ProcessError::Unsupported)
    }
}

impl Autostart for Unsupported {
    fn install(&self) -> Result<(), AutostartError> {
        Err(AutostartError::Unsupported(self.reason))
    }

    fn uninstall(&self) -> Result<(), AutostartError> {
        Err(AutostartError::Unsupported(self.reason))
    }

    fn is_installed(&self) -> bool {
        false
    }
}
