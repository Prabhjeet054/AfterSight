//! Who a process is: the `ProcessIdentity` trait (executable, code signer,
//! and which processes listen on a local TCP port).
//!
//! Used by the Ollama listener check (ADR 0027): `aftersight-llm` decides
//! what is acceptable; implementations only report.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// A verified code signer.
///
/// macOS: the Developer ID team id and signing identifier, read only after the
/// running process's signature was checked against Apple's Developer ID chain.
/// Windows: the Authenticode subject (`team_id`) and the file's product name.
/// Linux has no code signer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignerId {
    /// Team id (macOS) or certificate subject (Windows).
    pub team_id: String,
    /// Signing identifier (macOS) or product (Windows).
    pub identifier: String,
}

/// The process table could not be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessError {
    /// No such process, or it belongs to another user and cannot be inspected.
    NotFound,
    /// The OS refused the read.
    Unreadable,
    /// This OS has no implementation yet.
    Unsupported,
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFound => "the process was not found",
            Self::Unreadable => "the process table could not be read",
            Self::Unsupported => "process identity is not available on this OS",
        })
    }
}

impl std::error::Error for ProcessError {}

/// Executable and signer of a process.
pub trait ProcessIdentity: Send + Sync {
    /// The executable of `pid`.
    ///
    /// # Errors
    ///
    /// The process does not exist or cannot be inspected.
    fn exe_path(&self, pid: u32) -> Result<PathBuf, ProcessError>;

    /// The verified signer of the running process `pid`; `None` when it is
    /// unsigned, the signature is invalid, or the OS has no code signing.
    fn code_signer(&self, pid: u32) -> Option<SignerId>;

    /// Processes of this user with a TCP socket listening on `addr`'s port,
    /// bound to `addr`'s address or a wildcard. Processes of other users
    /// cannot be inspected and are not listed.
    ///
    /// # Errors
    ///
    /// The process table could not be read.
    fn tcp_listeners(&self, addr: SocketAddr) -> Result<Vec<u32>, ProcessError>;

    /// The system package that installed the executable `path`, as
    /// `manager:package` (`dpkg:ollama`, `rpm:ollama`, `pacman:ollama`).
    ///
    /// Linux only, where there is no code signer: reported only when the file
    /// and every directory above it are owned by root and not writable by
    /// group or others, so no process of this user can have replaced it.
    /// `None` on macOS and Windows, which report [`code_signer`](Self::code_signer).
    fn package_owner(&self, path: &Path) -> Option<String> {
        let _ = path;
        None
    }

    /// `path` is a file that only root can have put there: it and every
    /// directory above it are owned by root and not writable by group or
    /// others. Always `false` on macOS and Windows.
    fn root_controlled(&self, path: &Path) -> bool {
        let _ = path;
        false
    }

    /// System accounts other than this user's that hold a TCP socket
    /// listening on `addr`'s port (bound to `addr`'s address or a wildcard),
    /// by account name. A system account (uid below the login UID_MIN, not
    /// root) can only be created and run as by root, so its name says who
    /// started the listener even though the process cannot be inspected.
    /// Empty on macOS and Windows.
    ///
    /// # Errors
    ///
    /// The socket table could not be read.
    fn tcp_listener_accounts(&self, addr: SocketAddr) -> Result<Vec<String>, ProcessError> {
        let _ = addr;
        Ok(Vec::new())
    }
}
