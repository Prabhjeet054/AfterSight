//! Who is listening on a local port (ADR 0027).
//!
//! The trait is here so `aftersight-llm` can decide whether the program on
//! the Ollama port is Ollama without linking an OS backend: the macOS
//! implementation lives in `aftersight-capture-macos` and the daemon injects
//! it.

use std::net::SocketAddr;
use std::path::PathBuf;

/// A valid Apple Developer ID signature on a running process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeSigner {
    /// The Developer ID team, such as `3MU9H2V9Y9`.
    pub team_id: String,
    /// The code-signing identifier, such as `ai.ollama.ollama`.
    pub identifier: String,
}

/// One process listening on the probed address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    /// Process id.
    pub pid: i32,
    /// Its executable, when it could be read.
    pub path: Option<PathBuf>,
    /// Set only when the running process's signature is valid and chains to
    /// Apple's Developer ID authority; `None` for unsigned, ad-hoc, invalid
    /// or other code.
    pub signer: Option<CodeSigner>,
    /// Linux, which has no code signer: the system package that owns the
    /// root-controlled executable, as `manager:package` (`dpkg:ollama`).
    /// `None` elsewhere and for anything a user could have replaced.
    pub package: Option<String>,
    /// Linux: the executable and every directory above it are owned by root
    /// and not writable by group or others. `false` elsewhere.
    pub root_controlled: bool,
}

/// Finds the processes listening on an address.
pub trait PortOwnerProbe: Send + Sync {
    /// Processes of this user with a TCP socket listening on `addr`'s port,
    /// bound to `addr`'s address or a wildcard address. Processes of other
    /// users cannot be inspected and are not listed.
    ///
    /// # Errors
    ///
    /// The process table could not be read.
    fn owners(&self, addr: SocketAddr) -> Result<Vec<ProcessIdentity>, ProbeError>;

    /// System accounts of other users listening on `addr`'s port, by name
    /// (`uid:<n>` for root, login accounts and unnamed uids). Only root can
    /// create a system account or run a process as one. Empty where the OS
    /// does not report other users' sockets.
    ///
    /// # Errors
    ///
    /// The socket table could not be read.
    fn listening_accounts(&self, addr: SocketAddr) -> Result<Vec<String>, ProbeError> {
        let _ = addr;
        Ok(Vec::new())
    }
}

/// The process table could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeError;

impl std::fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the process table could not be read")
    }
}

impl std::error::Error for ProbeError {}
