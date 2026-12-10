//! CLI session bearers. The daemon seals one per scope in `secrets.db` at start
//! and hands them to the API, which returns them to a same-uid peer on the Unix
//! socket. The CLI never opens `secrets.db` or the keychain.

use std::collections::HashMap;
use std::sync::Arc;

use zeroize::Zeroizing;

use crate::scope::Scope;

/// Secret-store name of the CLI session bearer for `scope`.
#[must_use]
pub const fn session_secret_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Read => "cli.read",
        Scope::Control => "cli.control",
        Scope::Admin => "cli.admin",
    }
}

/// Token label (the `api_tokens.name`) of the CLI session bearer for `scope`.
#[must_use]
pub const fn session_token_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Read => "cli-session-read",
        Scope::Control => "cli-session-control",
        Scope::Admin => "cli-session-admin",
    }
}

/// Session bearers by scope. Cheap to clone. Values are wiped on drop.
#[derive(Clone, Default)]
pub struct SessionBearers {
    inner: Arc<HashMap<Scope, Zeroizing<String>>>,
}

impl SessionBearers {
    /// Builds the set. A later entry for the same scope replaces an earlier one.
    #[must_use]
    pub fn new(entries: impl IntoIterator<Item = (Scope, String)>) -> Self {
        let map =
            entries.into_iter().map(|(scope, bearer)| (scope, Zeroizing::new(bearer))).collect();
        Self { inner: Arc::new(map) }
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
        formatter.debug_struct("SessionBearers").field("scopes", &scopes).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::SessionBearers;
    use crate::scope::Scope;

    #[test]
    fn debug_names_scopes_and_never_the_bearer() {
        let bearers = SessionBearers::new([(Scope::Read, "as_read_1_SECRET".to_owned())]);
        assert_eq!(bearers.get(Scope::Read), Some("as_read_1_SECRET"));
        assert_eq!(bearers.get(Scope::Admin), None);
        let shown = format!("{bearers:?}");
        assert!(shown.contains("read") && !shown.contains("SECRET"), "{shown}");
    }
}
