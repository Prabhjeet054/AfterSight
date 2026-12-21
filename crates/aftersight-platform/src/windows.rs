//! The Windows implementations of the platform traits.
//!
//! The only module of this crate, with its siblings for the other operating
//! systems, where `unsafe` is allowed. Each block has a `// SAFETY:` comment
//! and a test. Until P2-05 every trait is a fail-closed stand-in: no
//! keystore, no endpoint, session reads as locked.

#![deny(unsafe_op_in_unsafe_fn)]

use std::path::Path;
use std::sync::Arc;

use crate::autostart::{Autostart, AutostartError};
use crate::ipc::IpcTransport;
use crate::keystore::KeyStore;
use crate::perms::SecurePerms;
use crate::power::PowerSource;
use crate::process::ProcessIdentity;
use crate::session::SessionState;
use crate::unsupported::Unsupported;

const LATER: Unsupported = Unsupported::new("not implemented on Windows yet (Phase 2 Prompt 05)");

pub(crate) fn keystore() -> Arc<dyn KeyStore> {
    Arc::new(LATER)
}

pub(crate) fn secure_perms() -> Arc<dyn SecurePerms> {
    Arc::new(LATER)
}

pub(crate) fn ipc(_dir: &Path) -> Arc<dyn IpcTransport> {
    Arc::new(LATER)
}

pub(crate) fn session_state() -> Arc<dyn SessionState> {
    Arc::new(LATER)
}

pub(crate) fn power_source() -> Arc<dyn PowerSource> {
    Arc::new(LATER)
}

pub(crate) fn process_identity() -> Arc<dyn ProcessIdentity> {
    Arc::new(LATER)
}

pub(crate) fn autostart(
    _label: &str,
    _program: &Path,
) -> Result<Arc<dyn Autostart>, AutostartError> {
    Ok(Arc::new(LATER))
}

pub(crate) fn current_user() -> Option<crate::ipc::UserId> {
    None
}
