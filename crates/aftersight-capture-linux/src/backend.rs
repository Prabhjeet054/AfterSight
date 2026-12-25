//! Which capture backend runs: `platform.linux.capture_backend`.
//!
//! `auto` picks the portal on a Wayland session and X11 on an X11 session.
//! The session type comes from `XDG_SESSION_TYPE` (set by the display
//! manager through logind), then from `WAYLAND_DISPLAY` / `DISPLAY`. A
//! Wayland session also has `DISPLAY` when Xwayland runs, so `DISPLAY`
//! alone never means X11 when a Wayland socket is present: X11 calls there
//! would see only Xwayland clients and could not exclude native ones.

use crate::model::Backend;

/// The setting, as plain data so this module needs no config crate.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Choice {
    /// Portal on Wayland, X11 on X11.
    #[default]
    Auto,
    /// Always the portal.
    Portal,
    /// Always X11.
    X11,
}

/// What kind of graphical session this process runs in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionKind {
    /// A Wayland compositor.
    Wayland,
    /// An X server.
    X11,
    /// Neither could be found (a TTY, SSH, a service without the session's
    /// environment).
    None,
}

/// The session environment, read once.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionEnv {
    /// `XDG_SESSION_TYPE`.
    pub session_type: Option<String>,
    /// `WAYLAND_DISPLAY`.
    pub wayland_display: Option<String>,
    /// `DISPLAY`.
    pub display: Option<String>,
}

impl SessionEnv {
    /// From this process's environment.
    #[must_use]
    pub fn from_process() -> Self {
        let read = |key: &str| std::env::var(key).ok().filter(|value| !value.is_empty());
        Self {
            session_type: read("XDG_SESSION_TYPE"),
            wayland_display: read("WAYLAND_DISPLAY"),
            display: read("DISPLAY"),
        }
    }

    /// The session kind.
    #[must_use]
    pub fn kind(&self) -> SessionKind {
        match self.session_type.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("wayland") => return SessionKind::Wayland,
            Some("x11") => {
                // A display manager may say x11 while the user started a
                // Wayland compositor by hand; the socket wins.
                if self.wayland_display.is_none() {
                    return SessionKind::X11;
                }
                return SessionKind::Wayland;
            }
            _ => {}
        }
        if self.wayland_display.is_some() {
            SessionKind::Wayland
        } else if self.display.is_some() {
            SessionKind::X11
        } else {
            SessionKind::None
        }
    }
}

/// Why no backend can run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoBackend {
    /// No graphical session in this process's environment.
    NoSession,
    /// `x11` was chosen in a Wayland session: an X11 grab there sees only
    /// Xwayland windows and cannot apply exclusions to native ones, so it
    /// is refused rather than run with gaps.
    X11OnWayland,
}

impl NoBackend {
    /// Fixed text for logs and the start failure.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NoSession => {
                "no graphical session: start the service from the desktop session (systemctl --user import-environment WAYLAND_DISPLAY DISPLAY XDG_SESSION_TYPE)"
            }
            Self::X11OnWayland => {
                "capture_backend = \"x11\" cannot run in a Wayland session; use \"auto\" or \"portal\""
            }
        }
    }
}

/// The backend for `choice` in a session of kind `kind`.
///
/// # Errors
///
/// [`NoBackend`] as documented there. `portal` on X11 is allowed: some X11
/// desktops run xdg-desktop-portal with a `ScreenCast` backend.
pub fn select(choice: Choice, kind: SessionKind) -> Result<Backend, NoBackend> {
    match (choice, kind) {
        (_, SessionKind::None) => Err(NoBackend::NoSession),
        (Choice::X11, SessionKind::Wayland) => Err(NoBackend::X11OnWayland),
        (Choice::Auto | Choice::Portal, SessionKind::Wayland)
        | (Choice::Portal, SessionKind::X11) => Ok(Backend::Portal),
        (Choice::Auto | Choice::X11, SessionKind::X11) => Ok(Backend::X11),
    }
}

#[cfg(test)]
mod tests {
    use super::{select, Choice, NoBackend, SessionEnv, SessionKind};
    use crate::model::Backend;

    fn env(session: Option<&str>, wayland: bool, display: bool) -> SessionEnv {
        SessionEnv {
            session_type: session.map(str::to_owned),
            wayland_display: wayland.then(|| "wayland-0".to_owned()),
            display: display.then(|| ":0".to_owned()),
        }
    }

    #[test]
    fn the_session_kind_prefers_the_logind_type_then_the_wayland_socket() {
        assert_eq!(env(Some("wayland"), true, true).kind(), SessionKind::Wayland);
        assert_eq!(env(Some("x11"), false, true).kind(), SessionKind::X11);
        assert_eq!(env(Some("x11"), true, true).kind(), SessionKind::Wayland, "socket wins");
        assert_eq!(env(Some("tty"), false, false).kind(), SessionKind::None);
        assert_eq!(env(None, true, true).kind(), SessionKind::Wayland, "Xwayland is not X11");
        assert_eq!(env(None, false, true).kind(), SessionKind::X11);
        assert_eq!(env(None, false, false).kind(), SessionKind::None);
    }

    #[test]
    fn auto_follows_the_session_and_x11_is_refused_on_wayland() {
        assert_eq!(select(Choice::Auto, SessionKind::Wayland), Ok(Backend::Portal));
        assert_eq!(select(Choice::Auto, SessionKind::X11), Ok(Backend::X11));
        assert_eq!(select(Choice::Portal, SessionKind::X11), Ok(Backend::Portal));
        assert_eq!(select(Choice::X11, SessionKind::X11), Ok(Backend::X11));
        assert_eq!(select(Choice::X11, SessionKind::Wayland), Err(NoBackend::X11OnWayland));
        assert_eq!(select(Choice::Auto, SessionKind::None), Err(NoBackend::NoSession));
    }
}
