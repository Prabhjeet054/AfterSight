//! The app's connection to aftersightd over its Unix socket.
//!
//! The bearer is the `desktop.admin` token, issued by `POST /v1/session` to a
//! caller whose socket peer is this user. It lives only in this process's
//! memory, in a zeroizing buffer, and is never returned to the webview, written
//! to disk, put in the environment or argv, or logged. The app never opens the
//! secrets store or the keychain.

use std::future::Future;
use std::path::PathBuf;

use aftersight_api::{ClientError, LocalClient};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::error::CommandError;

/// One socket path and, once fetched, the desktop bearer.
pub struct Daemon {
    socket: PathBuf,
    bearer: Mutex<Option<Zeroizing<String>>>,
}

impl Daemon {
    /// Talks to `socket`. Nothing is opened until the first call.
    #[must_use]
    pub fn new(socket: PathBuf) -> Self {
        Self { socket, bearer: Mutex::new(None) }
    }

    /// Runs `call` with an authenticated client. A 401 (the daemon restarted
    /// and rotated the token) clears the bearer and retries once.
    ///
    /// # Errors
    ///
    /// The daemon's error, mapped to a [`CommandError`].
    pub async fn call<T, F, Fut>(&self, call: F) -> Result<T, CommandError>
    where
        F: Fn(LocalClient) -> Fut,
        Fut: Future<Output = Result<T, ClientError>>,
    {
        let client = self.client().await?;
        match call(client).await {
            Err(ClientError::Api { status: 401, .. }) => {
                self.forget_bearer().await;
                let client = self.client().await?;
                call(client).await.map_err(CommandError::from)
            }
            other => other.map_err(CommandError::from),
        }
    }

    /// True when the daemon answers `GET /v1/ping`.
    pub async fn reachable(&self) -> bool {
        LocalClient::new(&self.socket).ping().await.is_ok()
    }

    async fn client(&self) -> Result<LocalClient, CommandError> {
        let mut slot = self.bearer.lock().await;
        if slot.is_none() {
            let session = LocalClient::new(&self.socket).desktop_session().await?;
            *slot = Some(Zeroizing::new(session.token));
        }
        let bearer = slot.as_ref().map_or_default(|bearer| bearer.as_str().to_owned());
        Ok(LocalClient::new(&self.socket).with_token(bearer))
    }

    /// Drops the bearer, so the next call asks the daemon for a new one.
    pub async fn forget_bearer(&self) {
        *self.bearer.lock().await = None;
    }
}

impl std::fmt::Debug for Daemon {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Daemon").field("socket", &self.socket).finish_non_exhaustive()
    }
}
