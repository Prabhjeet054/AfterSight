//! Is the program on the Ollama port Ollama? (ADR 0027, threat T40.)
//!
//! Ollama's API has no authentication, and any program can listen on its
//! port when Ollama is not running. Before each request the provider asks a
//! [`PortOwnerProbe`] (the daemon injects [`PlatformProbe`]: on macOS,
//! `aftersight-platform`'s libproc and code-signing reads) who listens on the pinned
//! address, requires the executable to be the one inside `Ollama.app`, and
//! requires the running process to carry a valid Developer ID signature from
//! team [`OLLAMA_TEAM_ID`] with identifier [`OLLAMA_SIGNING_ID`].
//!
//! This raises the bar; it is not a boundary. Malware running as the same
//! user can still inject into, debug, or replace what Ollama runs (a model
//! file, a library it loads), or answer on another interface Ollama does
//! not bind. And the process could change between the check and the
//! connection. See the residual risk in T40.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use aftersight_core::{PortOwnerProbe, ProcessIdentity};

use crate::error::LlmError;

/// Ollama's Apple Developer team id: "Developer ID Application: Infra
/// Technologies, Inc (3MU9H2V9Y9)", read from the signed 0.40.21 binary.
pub const OLLAMA_TEAM_ID: &str = "3MU9H2V9Y9";

/// The code-signing identifier of the `ollama` server binary.
pub const OLLAMA_SIGNING_ID: &str = "ai.ollama.ollama";

/// Decides whether the program listening on an address may be used.
pub trait ListenerCheck: Send + Sync {
    /// `Ok` when the listener on `addr` is the real runtime.
    ///
    /// # Errors
    ///
    /// [`LlmError::NotOllama`] explaining why not.
    fn verify(&self, addr: SocketAddr) -> Result<(), LlmError>;
}

/// The production check: the listener is the signed `ollama` binary from
/// `Ollama.app`.
pub struct OllamaProcessCheck {
    probe: Arc<dyn PortOwnerProbe>,
    allowed: Vec<PathBuf>,
}

impl std::fmt::Debug for OllamaProcessCheck {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OllamaProcessCheck")
            .field("allowed", &self.allowed)
            .finish_non_exhaustive()
    }
}

impl OllamaProcessCheck {
    /// Allows the server binary of `/Applications/Ollama.app` and
    /// `~/Applications/Ollama.app`. A Homebrew build from source is not
    /// signed by Ollama and is refused.
    #[must_use]
    pub fn new(probe: Arc<dyn PortOwnerProbe>) -> Self {
        let inside = "Ollama.app/Contents/Resources/ollama";
        let mut allowed = vec![PathBuf::from("/Applications").join(inside)];
        if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            allowed.push(PathBuf::from(home).join("Applications").join(inside));
        }
        Self { probe, allowed }
    }

    /// The executables allowed to listen on the Ollama port.
    #[must_use]
    pub fn allowed_paths(&self) -> &[PathBuf] {
        &self.allowed
    }

    fn judge(&self, owner: &ProcessIdentity) -> Result<(), LlmError> {
        let Some(path) = &owner.path else {
            return refuse("the program on the Ollama port could not be identified");
        };
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        let known = self.allowed.iter().any(|allowed| {
            std::fs::canonicalize(allowed).is_ok_and(|allowed| allowed == canonical)
        });
        if !known {
            return Err(LlmError::NotOllama(format!(
                "the program on the Ollama port is {}, not the ollama binary inside \
                 Ollama.app; install Ollama from ollama.com",
                canonical.display()
            )));
        }
        match &owner.signer {
            Some(signer)
                if signer.team_id == OLLAMA_TEAM_ID && signer.identifier == OLLAMA_SIGNING_ID =>
            {
                Ok(())
            }
            _ => refuse(
                "the program on the Ollama port is not signed by Ollama \
                 (Developer ID team 3MU9H2V9Y9, identifier ai.ollama.ollama)",
            ),
        }
    }
}

fn refuse(why: &str) -> Result<(), LlmError> {
    Err(LlmError::NotOllama(why.to_owned()))
}

impl ListenerCheck for OllamaProcessCheck {
    fn verify(&self, addr: SocketAddr) -> Result<(), LlmError> {
        let owners =
            self.probe.owners(addr).map_err(|error| LlmError::NotOllama(error.to_string()))?;
        match owners.as_slice() {
            [] => refuse(
                "no program this user runs is listening on the Ollama port; \
                 start Ollama.app (a listener owned by another user cannot be checked)",
            ),
            [owner] => self.judge(owner),
            _ => refuse("more than one program is listening on the Ollama port"),
        }
    }
}

/// A [`PortOwnerProbe`] over the platform's [`aftersight_platform::ProcessIdentity`]
/// (P2-04): the same probe on every OS that implements the trait. Where the
/// OS cannot list listeners, every listener is refused.
#[derive(Clone)]
pub struct PlatformProbe {
    identity: Arc<dyn aftersight_platform::ProcessIdentity>,
}

impl PlatformProbe {
    /// A probe reading `identity`.
    #[must_use]
    pub fn new(identity: Arc<dyn aftersight_platform::ProcessIdentity>) -> Self {
        Self { identity }
    }

    /// This OS's probe.
    #[must_use]
    pub fn system() -> Self {
        Self::new(aftersight_platform::process_identity())
    }
}

impl std::fmt::Debug for PlatformProbe {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("PlatformProbe").finish_non_exhaustive()
    }
}

impl PortOwnerProbe for PlatformProbe {
    fn owners(
        &self,
        addr: SocketAddr,
    ) -> Result<Vec<ProcessIdentity>, aftersight_core::ProbeError> {
        let pids = self.identity.tcp_listeners(addr).map_err(|_| aftersight_core::ProbeError)?;
        Ok(pids
            .into_iter()
            .filter_map(|pid| {
                Some(ProcessIdentity {
                    pid: i32::try_from(pid).ok()?,
                    path: self.identity.exe_path(pid).ok(),
                    signer: self.identity.code_signer(pid).map(|signer| {
                        aftersight_core::CodeSigner {
                            team_id: signer.team_id,
                            identifier: signer.identifier,
                        }
                    }),
                })
            })
            .collect())
    }
}

/// For platforms without a probe: every listener is refused.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoProbe;

impl PortOwnerProbe for NoProbe {
    fn owners(
        &self,
        _addr: SocketAddr,
    ) -> Result<Vec<ProcessIdentity>, aftersight_core::ProbeError> {
        Err(aftersight_core::ProbeError)
    }
}

#[cfg(test)]
mod tests {
    use aftersight_core::{CodeSigner, ProbeError};

    use super::*;

    struct Fixed(Result<Vec<ProcessIdentity>, ProbeError>);

    impl PortOwnerProbe for Fixed {
        fn owners(&self, _addr: SocketAddr) -> Result<Vec<ProcessIdentity>, ProbeError> {
            self.0.clone()
        }
    }

    fn ollama_signer() -> CodeSigner {
        CodeSigner { team_id: OLLAMA_TEAM_ID.to_owned(), identifier: OLLAMA_SIGNING_ID.to_owned() }
    }

    fn check(owners: Result<Vec<ProcessIdentity>, ProbeError>) -> Result<(), LlmError> {
        let mut check = OllamaProcessCheck::new(Arc::new(Fixed(owners)));
        // A real file stands in for the install location, so the path
        // comparison runs on canonical paths as it does in production.
        check.allowed = vec![std::env::current_exe().expect("exe")];
        check.verify(SocketAddr::from(([127, 0, 0, 1], 11434)))
    }

    fn owner(path: Option<PathBuf>, signer: Option<CodeSigner>) -> ProcessIdentity {
        ProcessIdentity { pid: 42, path, signer }
    }

    #[test]
    fn the_signed_binary_at_a_known_path_is_accepted() {
        let me = std::env::current_exe().ok();
        assert_eq!(check(Ok(vec![owner(me, Some(ollama_signer()))])), Ok(()));
    }

    #[test]
    fn everything_else_is_refused_with_a_reason() {
        let me = std::env::current_exe().ok();
        let other_team = Some(CodeSigner {
            team_id: "ABCDE12345".to_owned(),
            identifier: OLLAMA_SIGNING_ID.to_owned(),
        });
        let other_id = Some(CodeSigner {
            team_id: OLLAMA_TEAM_ID.to_owned(),
            identifier: "ai.ollama.app".to_owned(),
        });
        let cases = [
            ("nobody listening", Ok(vec![])),
            ("table unreadable", Err(ProbeError)),
            (
                "two listeners",
                Ok(vec![
                    owner(me.clone(), Some(ollama_signer())),
                    owner(me.clone(), Some(ollama_signer())),
                ]),
            ),
            (
                "unknown path",
                Ok(vec![owner(Some(PathBuf::from("/tmp/ollama")), Some(ollama_signer()))]),
            ),
            ("no path", Ok(vec![owner(None, Some(ollama_signer()))])),
            ("unsigned", Ok(vec![owner(me.clone(), None)])),
            ("another team", Ok(vec![owner(me.clone(), other_team)])),
            ("another identifier", Ok(vec![owner(me.clone(), other_id)])),
        ];
        for (name, owners) in cases {
            let outcome = check(owners);
            assert!(
                matches!(&outcome, Err(LlmError::NotOllama(why)) if !why.is_empty()),
                "{name}: {outcome:?}"
            );
        }
    }

    #[test]
    fn no_probe_refuses() {
        let check = OllamaProcessCheck::new(Arc::new(NoProbe));
        assert!(matches!(
            check.verify(SocketAddr::from(([127, 0, 0, 1], 11434))),
            Err(LlmError::NotOllama(_))
        ));
    }
}
