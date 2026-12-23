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
//! Linux has no code signer (ADR 0043 As built). There the executable must
//! be `/usr/bin/ollama` (distribution packages) or `/usr/local/bin/ollama`
//! (Ollama's `install.sh`), root-owned in root-owned directories so that no
//! process of this user can have replaced it. When a package owns it, the
//! package must be `ollama` or `ollama-*` (`dpkg`, `rpm`, `pacman`).
//!
//! Both install Ollama as a system service running as the `ollama` system
//! account, whose process this user cannot inspect. A listener owned by a
//! system account named [`LINUX_SERVICE_ACCOUNT`] is accepted when no
//! process of this user also listens: only root can create that account
//! or run a program as it.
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

/// Where Linux distribution packages install the server binary.
pub const LINUX_PACKAGE_PATH: &str = "/usr/bin/ollama";

/// Where Ollama's Linux `install.sh` installs the server binary.
pub const LINUX_INSTALL_SCRIPT_PATH: &str = "/usr/local/bin/ollama";

/// The system account the Linux Ollama service runs as (`install.sh` and
/// the distribution packages).
pub const LINUX_SERVICE_ACCOUNT: &str = "ollama";

/// A package name that is Ollama: `ollama`, or a build variant such as
/// Arch's `ollama-cuda` / `ollama-rocm`, under any package manager.
fn is_ollama_package(package: &str) -> bool {
    let name = package.split_once(':').map_or(package, |(_, name)| name);
    name == "ollama" || name.strip_prefix("ollama-").is_some_and(|rest| !rest.is_empty())
}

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
    /// `~/Applications/Ollama.app` (signed by Ollama), and on Linux the
    /// root-controlled `/usr/bin/ollama` and `/usr/local/bin/ollama`. A
    /// Homebrew build from source is not signed by Ollama and is refused.
    #[must_use]
    pub fn new(probe: Arc<dyn PortOwnerProbe>) -> Self {
        let inside = "Ollama.app/Contents/Resources/ollama";
        let mut allowed = vec![PathBuf::from("/Applications").join(inside)];
        if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            allowed.push(PathBuf::from(home).join("Applications").join(inside));
        }
        allowed.push(PathBuf::from(LINUX_PACKAGE_PATH));
        allowed.push(PathBuf::from(LINUX_INSTALL_SCRIPT_PATH));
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
                 Ollama.app or the root-installed {LINUX_PACKAGE_PATH} or \
                 {LINUX_INSTALL_SCRIPT_PATH}; install Ollama from ollama.com",
                canonical.display()
            )));
        }
        if owner.root_controlled {
            // Linux: only root can have put this file there. A package that
            // owns it must be Ollama's; `install.sh` leaves it unowned.
            return match owner.package.as_deref() {
                None => Ok(()),
                Some(package) if is_ollama_package(package) => Ok(()),
                Some(_) => {
                    refuse("the program on the Ollama port belongs to a package that is not ollama")
                }
            };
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
            [] => {
                let accounts = self
                    .probe
                    .listening_accounts(addr)
                    .map_err(|error| LlmError::NotOllama(error.to_string()))?;
                match accounts.as_slice() {
                    [account] if account == LINUX_SERVICE_ACCOUNT => Ok(()),
                    [] => refuse(
                        "no program is listening on the Ollama port that this user can \
                         check; start Ollama (Ollama.app, the ollama service, or `ollama serve`)",
                    ),
                    [_] => refuse(
                        "the Ollama port is held by another user's program, not the \
                         ollama system service",
                    ),
                    _ => refuse("more than one other user listens on the Ollama port"),
                }
            }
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
                let path = self.identity.exe_path(pid).ok();
                Some(ProcessIdentity {
                    pid: i32::try_from(pid).ok()?,
                    package: path.as_deref().and_then(|path| self.identity.package_owner(path)),
                    root_controlled: path
                        .as_deref()
                        .is_some_and(|path| self.identity.root_controlled(path)),
                    path,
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

    fn listening_accounts(
        &self,
        addr: SocketAddr,
    ) -> Result<Vec<String>, aftersight_core::ProbeError> {
        self.identity.tcp_listener_accounts(addr).map_err(|_| aftersight_core::ProbeError)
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

    struct Fixed(Result<Vec<ProcessIdentity>, ProbeError>, Vec<String>);

    impl PortOwnerProbe for Fixed {
        fn owners(&self, _addr: SocketAddr) -> Result<Vec<ProcessIdentity>, ProbeError> {
            self.0.clone()
        }

        fn listening_accounts(&self, _addr: SocketAddr) -> Result<Vec<String>, ProbeError> {
            Ok(self.1.clone())
        }
    }

    fn ollama_signer() -> CodeSigner {
        CodeSigner { team_id: OLLAMA_TEAM_ID.to_owned(), identifier: OLLAMA_SIGNING_ID.to_owned() }
    }

    fn check(owners: Result<Vec<ProcessIdentity>, ProbeError>) -> Result<(), LlmError> {
        check_with(owners, &[])
    }

    fn check_with(
        owners: Result<Vec<ProcessIdentity>, ProbeError>,
        accounts: &[&str],
    ) -> Result<(), LlmError> {
        let accounts = accounts.iter().map(|&name| name.to_owned()).collect();
        let mut check = OllamaProcessCheck::new(Arc::new(Fixed(owners, accounts)));
        // A real file stands in for the install location, so the path
        // comparison runs on canonical paths as it does in production.
        check.allowed = vec![std::env::current_exe().expect("exe")];
        check.verify(SocketAddr::from(([127, 0, 0, 1], 11434)))
    }

    fn owner(path: Option<PathBuf>, signer: Option<CodeSigner>) -> ProcessIdentity {
        ProcessIdentity { pid: 42, path, signer, package: None, root_controlled: false }
    }

    fn packaged(package: &str) -> ProcessIdentity {
        ProcessIdentity {
            pid: 42,
            path: std::env::current_exe().ok(),
            signer: None,
            package: Some(package.to_owned()),
            root_controlled: true,
        }
    }

    #[test]
    fn a_package_owned_binary_at_a_known_path_is_accepted_on_linux() {
        for package in ["dpkg:ollama", "rpm:ollama", "pacman:ollama-cuda"] {
            assert_eq!(check(Ok(vec![packaged(package)])), Ok(()), "{package}");
        }
        for package in ["dpkg:not-ollama", "pacman:ollama-", "dpkg:ollamax"] {
            assert!(check(Ok(vec![packaged(package)])).is_err(), "{package}");
        }
        let elsewhere = ProcessIdentity {
            path: Some(PathBuf::from("/usr/local/bin/ollama")),
            ..packaged("dpkg:ollama")
        };
        assert!(check(Ok(vec![elsewhere])).is_err(), "an unknown path is refused even packaged");
        let allowed = OllamaProcessCheck::new(Arc::new(NoProbe));
        assert!(allowed.allowed_paths().contains(&PathBuf::from(LINUX_PACKAGE_PATH)));
        assert!(allowed.allowed_paths().contains(&PathBuf::from(LINUX_INSTALL_SCRIPT_PATH)));
    }

    #[test]
    fn a_root_installed_binary_without_a_package_is_accepted_on_linux() {
        let me = std::env::current_exe().ok();
        let installed = ProcessIdentity { root_controlled: true, ..owner(me.clone(), None) };
        assert_eq!(check(Ok(vec![installed])), Ok(()));
        // The same file writable by this user (not root-controlled) is not.
        assert!(check(Ok(vec![owner(me, None)])).is_err());
    }

    #[test]
    fn only_the_ollama_system_account_is_trusted_without_a_process() {
        assert_eq!(check_with(Ok(vec![]), &["ollama"]), Ok(()));
        for accounts in [&[][..], &["uid:0"], &["uid:1001"], &["postgres"], &["ollama", "uid:0"]] {
            assert!(check_with(Ok(vec![]), accounts).is_err(), "{accounts:?}");
        }
        // A program of this user on the port is judged, whatever else listens.
        assert!(check_with(Ok(vec![owner(None, None)]), &["ollama"]).is_err());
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
