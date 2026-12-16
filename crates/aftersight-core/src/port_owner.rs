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
