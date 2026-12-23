//! OS-neutral platform traits and their per-OS implementations.
//!
//! # Purpose
//!
//! One home for the operating-system services every other crate needs but
//! must not name directly ([ADR 0041]): the keystore that holds the master key
//! ([`KeyStore`]), owner-only file permissions ([`SecurePerms`]), the local IPC
//! transport ([`IpcTransport`]: Unix socket or named pipe), session state
//! ([`SessionState`]: lock, remote session, fast user switch), the power
//! source ([`PowerSource`]), the identity of a process ([`ProcessIdentity`]),
//! and the login item ([`Autostart`]). `tests/conformance.rs` is the contract
//! every OS backend passes.
//!
//! The free functions ([`keystore`], [`secure_perms`], [`ipc`], ...) return
//! this OS's implementation, chosen at compile time inside this crate only.
//! Traits an OS does not implement yet return a fail-closed stand-in
//! ([`Unsupported`]): no keystore means no key, an unknown session is locked.
//!
//! [ADR 0041]: ../../../docs/adr/0041-platform-abstraction-and-conformance.md
//!
//! # Invariants
//!
//! - OS code lives only in the `macos`, `windows` and `linux` modules, each
//!   compiled only on its own OS, and in `posix` (shared by macOS and Linux,
//!   no `unsafe`). Every other module is portable and has no `unsafe`.
//! - `unsafe` is denied at the root and allowed only on the three OS modules,
//!   which deny `unsafe_op_in_unsafe_fn`; each block carries a `// SAFETY:`
//!   comment and a test.
//! - Every OS call that can hang (a keystore prompt) runs under a deadline.
//! - A locked or missing keystore is reported as such, never replaced by a
//!   new key or a weaker store.
//! - No OS type appears in a trait signature.
//!
//! # Must never
//!
//! - Fall back to a plaintext key file, or to any store weaker than the one
//!   the user configured. The plaintext and in-memory stores exist only
//!   behind the `testing` feature.
//! - Open a network connection.
//! - Read or log captured content.
//! - Depend on any other Aftersight crate above `aftersight-fs`.

#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

mod autostart;
mod deadline;
mod ipc;
mod keystore;
mod perms;
mod power;
mod process;
mod session;
mod unsupported;

#[cfg(unix)]
mod posix;

#[cfg(feature = "testing")]
pub mod testing;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos;

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows;

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux;

#[cfg(target_os = "linux")]
use linux as sys;
#[cfg(target_os = "macos")]
use macos as sys;
#[cfg(target_os = "windows")]
use windows as sys;

use std::path::Path;
use std::sync::Arc;

pub use autostart::{Autostart, AutostartError, AutostartMethod};
pub use ipc::{BoxFuture, IpcError, IpcListener, IpcStream, IpcTransport, PeerIdentity, UserId};
pub use keystore::{
    generate_master, keystore_call, Availability, KeyStore, KeyStoreError, KeyStoreKind,
    MasterSecret, RotationKeys,
};
pub use perms::{PermError, PermReport, SecurePerms, MAX_LISTED};
pub use power::{PowerEvent, PowerEvents, PowerSnapshot, PowerSource, ThermalState};
pub use process::{ProcessError, ProcessIdentity, SignerId};
pub use secrecy::{ExposeSecret, SecretBox, SecretString};
pub use session::{
    capture_pause_reason, PolledSession, SessionEvent, SessionEvents, SessionProbe, SessionState,
    SESSION_POLL_INTERVAL,
};
pub use unsupported::Unsupported;

#[cfg(target_os = "linux")]
pub use linux::{
    core_dumps_disabled, disable_core_dumps, passphrase_blob_path, LinuxKeyStoreMode, LinuxPerms,
    LinuxPower, LinuxProcess, LinuxSessionProbe, PassphraseKeyStore, SecretServiceStore,
    SystemdUnit, XdgAutostart, ARGON2_M_COST_KIB, ARGON2_P_COST, ARGON2_T_COST, MASTER_KEY_APP,
    MASTER_KEY_LABEL, MIN_PASSPHRASE_CHARS, PASSPHRASE_BLOB, SHORT_PASSPHRASE, WRONG_PASSPHRASE,
};
#[cfg(target_os = "macos")]
pub use macos::{
    LaunchAgent, MacKeychain, MacPower, MacProcess, MacSessionProbe, MASTER_KEY_SERVICE,
};
#[cfg(unix)]
pub use posix::{PosixPerms, UnixIpc};
#[cfg(target_os = "windows")]
pub use windows::{
    local_data_dir, LogonTaskAutostart, PipeIpc, RunKeyAutostart, WindowsKeyStore, WindowsPerms,
    WindowsPower, WindowsProcess, WindowsSession, WrapBackend, RUN_KEY,
};

/// This OS's master-key store for the data directory `data_dir`.
///
/// macOS keeps the key in the login keychain and ignores `data_dir`. Windows
/// keeps the TPM- or DPAPI-wrapped key at `data_dir\keys\master.wrapped`
/// ([ADR 0042](../../../docs/adr/0042-windows-keystore.md)).
/// Linux uses the Secret Service, or, when `data_dir` holds
/// `keys/master.passphrase`, the passphrase store (locked until unlocked)
/// ([ADR 0043](../../../docs/adr/0043-linux-keystore-and-passphrase-mode.md)).
#[must_use]
pub fn keystore(data_dir: &Path) -> Arc<dyn KeyStore> {
    sys::keystore(data_dir)
}

/// Whether `data_dir` holds a passphrase-wrapped master key (Linux
/// passphrase mode, ADR 0043), so a client asks for a new passphrase twice.
/// Always `false` on macOS and Windows, which have no passphrase mode.
#[must_use]
pub fn passphrase_key_exists(data_dir: &Path) -> bool {
    sys::passphrase_key_exists(data_dir)
}

/// This OS's owner-only permissions.
#[must_use]
pub fn secure_perms() -> Arc<dyn SecurePerms> {
    sys::secure_perms()
}

/// This OS's IPC transport, with endpoints under `dir` (POSIX: the runtime
/// directory that holds the socket; Windows: unused, pipes are global).
#[must_use]
pub fn ipc(dir: &Path) -> Arc<dyn IpcTransport> {
    sys::ipc(dir)
}

/// This OS's session state.
#[must_use]
pub fn session_state() -> Arc<dyn SessionState> {
    sys::session_state()
}

/// This OS's power and thermal readings.
#[must_use]
pub fn power_source() -> Arc<dyn PowerSource> {
    sys::power_source()
}

/// This OS's process identity.
#[must_use]
pub fn process_identity() -> Arc<dyn ProcessIdentity> {
    sys::process_identity()
}

/// This OS's login item for `program`, named `label` (reverse DNS, such as
/// `com.aftersight.daemon`).
///
/// # Errors
///
/// The label or program path is not acceptable.
pub fn autostart(label: &str, program: &Path) -> Result<Arc<dyn Autostart>, AutostartError> {
    autostart_with(label, program, AutostartMethod::LoginItem)
}

/// [`autostart`] with an explicit method ([`AutostartMethod::LogonTask`] is
/// Windows only).
///
/// # Errors
///
/// The label or program path is not acceptable, or this OS has no such method.
pub fn autostart_with(
    label: &str,
    program: &Path,
    method: AutostartMethod,
) -> Result<Arc<dyn Autostart>, AutostartError> {
    sys::autostart(label, program, method)
}

/// The account this process runs as, when this OS reports it.
#[must_use]
pub fn current_user() -> Option<UserId> {
    sys::current_user()
}
