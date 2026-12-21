//! CLI session bearers. The daemon seals one per scope in `secrets.db` at start
//! and hands them to the API, which returns them to a same-uid peer on the Unix
//! socket. The CLI never opens `secrets.db` or the keychain.

use std::collections::HashMap;
use std::sync::Arc;

use zeroize::Zeroizing;

use crate::scope::Scope;

/// The scopes the CLI holds a session bearer for. `aftersight mcp` uses the
/// `read` one, so it never carries audio or chat (ADR 0026); CLI commands
/// that read audio use `admin`.
pub const CLI_SESSION_SCOPES: [Scope; 3] = [Scope::Read, Scope::Control, Scope::Admin];

/// Secret-store name of the CLI session bearer for `scope`, if it has one.
#[must_use]
pub const fn session_secret_name(scope: Scope) -> Option<&'static str> {
    match scope {
        Scope::Read => Some("cli.read"),
        Scope::Control => Some("cli.control"),
        Scope::Admin => Some("cli.admin"),
        Scope::ReadAudio | Scope::ReadMemory | Scope::Chat | Scope::ChatCloud => None,
    }
}

/// Token label (the `api_tokens.name`) of the CLI session bearer for `scope`,
/// if it has one.
#[must_use]
pub const fn session_token_name(scope: Scope) -> Option<&'static str> {
    match scope {
        Scope::Read => Some("cli-session-read"),
        Scope::Control => Some("cli-session-control"),
        Scope::Admin => Some("cli-session-admin"),
        Scope::ReadAudio | Scope::ReadMemory | Scope::Chat | Scope::ChatCloud => None,
    }
}

/// Session bearers by scope, and the desktop app's admin bearer. Cheap to
/// clone. Values are wiped on drop.
#[derive(Clone, Default)]
pub struct SessionBearers {
    inner: Arc<HashMap<Scope, Zeroizing<String>>>,
    desktop: Option<Arc<Zeroizing<String>>>,
}

impl SessionBearers {
    /// Builds the set. A later entry for the same scope replaces an earlier one.
    #[must_use]
    pub fn new(entries: impl IntoIterator<Item = (Scope, String)>) -> Self {
        let map =
            entries.into_iter().map(|(scope, bearer)| (scope, Zeroizing::new(bearer))).collect();
        Self { inner: Arc::new(map), desktop: None }
    }

    /// Adds the desktop app's admin bearer (`desktop.admin` in `secrets.db`).
    #[must_use]
    pub fn with_desktop(mut self, bearer: String) -> Self {
        self.desktop = Some(Arc::new(Zeroizing::new(bearer)));
        self
    }

    /// The desktop app's admin bearer, if the daemon loaded one.
    #[must_use]
    pub fn desktop(&self) -> Option<&str> {
        self.desktop.as_deref().map(|bearer| bearer.as_str())
    }

    /// The bearer for `scope`, if the daemon loaded one.
    #[must_use]
    pub fn get(&self, scope: Scope) -> Option<&str> {
        self.inner.get(&scope).map(|bearer| bearer.as_str())
    }
}

impl std::fmt::Debug for SessionBearers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut scopes: Vec<&str> = self.inner.keys().map(|scope| scope.as_str()).collect();
        scopes.sort_unstable();
        formatter
            .debug_struct("SessionBearers")
            .field("scopes", &scopes)
            .field("desktop", &self.desktop.is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::SessionBearers;
    use crate::scope::Scope;

    #[test]
    fn debug_names_scopes_and_never_the_bearer() {
        let bearers = SessionBearers::new([(Scope::Read, "as_read_1_SECRET".to_owned())])
            .with_desktop("as_admin_2_DESKTOP".to_owned());
        assert_eq!(bearers.get(Scope::Read), Some("as_read_1_SECRET"));
        assert_eq!(bearers.get(Scope::Admin), None);
        assert_eq!(bearers.desktop(), Some("as_admin_2_DESKTOP"));
        let shown = format!("{bearers:?}");
        assert!(shown.contains("read") && !shown.contains("SECRET"), "{shown}");
        assert!(shown.contains("desktop: true") && !shown.contains("DESKTOP"), "{shown}");
    }
}
