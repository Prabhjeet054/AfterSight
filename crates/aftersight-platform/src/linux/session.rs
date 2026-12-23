//! Session state from logind, with the screen saver as the fallback.
//!
//! - **Locked**: logind `LockedHint` is true, or the screen saver reports
//!   active (`ActiveChanged`; some desktops lock without setting the hint).
//!   Either read as false means unlocked; nothing readable means locked.
//! - **Switched away**: logind `Active` is false (another session is in the
//!   foreground on this seat: a fast user switch or a VT switch). Unread
//!   means switched away.
//! - **Remote**: logind `Remote` (sessions opened over SSH or xrdp's PAM
//!   stack), a non-empty `RemoteHost`, or an xrdp / VNC session variable in
//!   this process's environment (`XRDP_SESSION`, `VNCDESKTOP`). Not
//!   detectable: a VNC or RDP server that mirrors the local console session
//!   (x11vnc, wayvnc, GNOME Remote Desktop's screen sharing); the
//!   session is local to logind then. Documented in PLATFORM_SUPPORT.md.
//!
//! Without logind (no systemd-logind or elogind on the system bus) the
//! session reads as switched away, so capture stays paused: Aftersight
//! requires logind on Linux.

use std::sync::Arc;

use super::bus::{watcher, Facts, Watcher, FIRST_READ};
use crate::session::SessionProbe;

/// Reads the shared D-Bus watcher's snapshot.
#[derive(Clone)]
pub struct LinuxSessionProbe {
    watcher: Arc<Watcher>,
}

impl std::fmt::Debug for LinuxSessionProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxSessionProbe").finish_non_exhaustive()
    }
}

impl Default for LinuxSessionProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxSessionProbe {
    /// Starts (once per process) the D-Bus watcher and waits up to
    /// [`FIRST_READ`] for its first snapshot.
    #[must_use]
    pub fn new() -> Self {
        let watcher = watcher();
        watcher.wait_first(FIRST_READ);
        Self { watcher }
    }

    fn facts(&self) -> Option<Facts> {
        self.watcher.facts().fresh()
    }
}

/// Locked from a snapshot: see the module docs.
pub(crate) fn locked(facts: Option<&Facts>) -> bool {
    let Some(facts) = facts else { return true };
    match (facts.locked_hint, facts.screensaver_active) {
        (Some(true), _) | (_, Some(true)) => true,
        (Some(false), _) | (_, Some(false)) => false,
        (None, None) => true,
    }
}

/// Switched away from a snapshot.
pub(crate) fn switched_away(facts: Option<&Facts>) -> bool {
    facts.and_then(|facts| facts.active).is_none_or(|active| !active)
}

/// Remote from a snapshot and the environment.
pub(crate) fn remote(facts: Option<&Facts>, env: &dyn Fn(&str) -> bool) -> bool {
    let logind = facts.is_some_and(|facts| {
        facts.remote == Some(true)
            || facts.remote_host.as_deref().is_some_and(|host| !host.is_empty())
    });
    logind || env("XRDP_SESSION") || env("VNCDESKTOP")
}

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

impl SessionProbe for LinuxSessionProbe {
    fn locked(&self) -> bool {
        locked(self.facts().as_ref())
    }

    fn remote(&self) -> bool {
        remote(self.facts().as_ref(), &env_set)
    }

    fn switched_away(&self) -> bool {
        switched_away(self.facts().as_ref())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn facts(locked_hint: Option<bool>, saver: Option<bool>, active: Option<bool>) -> Facts {
        Facts {
            at: Some(Instant::now()),
            locked_hint,
            screensaver_active: saver,
            active,
            ..Facts::default()
        }
    }

    #[test]
    fn unread_state_fails_closed_and_either_source_can_lock() {
        assert!(locked(None));
        assert!(switched_away(None));
        assert!(locked(Some(&facts(None, None, Some(true)))));
        assert!(locked(Some(&facts(Some(true), Some(false), Some(true)))));
        assert!(locked(Some(&facts(Some(false), Some(true), Some(true)))), "screen saver fallback");
        assert!(locked(Some(&facts(None, Some(true), Some(true)))));
        assert!(!locked(Some(&facts(Some(false), None, Some(true)))));
        assert!(!locked(Some(&facts(None, Some(false), Some(true)))));
        assert!(switched_away(Some(&facts(Some(false), None, Some(false)))));
        assert!(switched_away(Some(&facts(Some(false), None, None))));
        assert!(!switched_away(Some(&facts(Some(false), None, Some(true)))));
        let stale = Facts {
            at: Some(Instant::now() - super::super::bus::STALE_AFTER * 2),
            ..facts(Some(false), None, Some(true))
        };
        assert_eq!(stale.fresh(), None, "a stale snapshot is unread");
    }

    #[test]
    fn remote_sessions_are_reported_where_detectable() {
        let none = |_: &str| false;
        let mut remote_facts = facts(Some(false), None, Some(true));
        assert!(!remote(Some(&remote_facts), &none));
        assert!(!remote(None, &none));
        remote_facts.remote = Some(true);
        assert!(remote(Some(&remote_facts), &none));
        remote_facts.remote = Some(false);
        remote_facts.remote_host = Some("10.0.0.2".to_owned());
        assert!(remote(Some(&remote_facts), &none));
        assert!(remote(None, &|name| name == "XRDP_SESSION"));
        assert!(remote(None, &|name| name == "VNCDESKTOP"));
    }
}
