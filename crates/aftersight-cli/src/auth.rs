//! Where the socket and the bearer come from.
//!
//! The bearer is `AFTERSIGHT_TOKEN` when set. Otherwise the CLI asks the daemon
//! for its stored CLI session over the Unix socket (ADR 0016). The CLI never
//! takes a token on argv and never opens `secrets.db` or the keychain.

use std::path::PathBuf;

use aftersight_api::{default_socket_path, parse_token, LocalClient, Scope};

use crate::exit::Failure;

/// Environment variable for a bearer. Read once; never printed.
pub const TOKEN_ENV: &str = "AFTERSIGHT_TOKEN";
/// Environment variable for the socket path.
pub const SOCKET_ENV: &str = "AFTERSIGHT_SOCKET";

/// The daemon socket: `AFTERSIGHT_SOCKET`, else `<runtime dir>/aftersight.sock` (`api.sock` on Linux).
pub fn socket_path() -> Result<PathBuf, Failure> {
    match std::env::var_os(SOCKET_ENV) {
        Some(path) if !path.is_empty() => Ok(PathBuf::from(path)),
        _ => Ok(default_socket_path()?),
    }
}

/// A client with no bearer.
pub fn anonymous() -> Result<LocalClient, Failure> {
    Ok(LocalClient::new(socket_path()?))
}

/// A client whose bearer has at least `scope`, or `AFTERSIGHT_TOKEN` as given.
pub async fn client(scope: Scope) -> Result<LocalClient, Failure> {
    let base = anonymous()?;
    if let Some(token) = env_token()? {
        return Ok(base.with_token(token));
    }
    let session = base.session(scope).await?;
    Ok(base.with_token(session.token))
}

/// `AFTERSIGHT_TOKEN`, checked for shape. The value is never echoed.
pub fn env_token() -> Result<Option<String>, Failure> {
    match std::env::var(TOKEN_ENV) {
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => {
            if parse_token(&value).is_some() {
                Ok(Some(value))
            } else {
                Err(Failure::usage("AFTERSIGHT_TOKEN is not an Aftersight token")
                    .with_fix("Unset it to use the daemon's CLI session."))
            }
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(Failure::usage("AFTERSIGHT_TOKEN is not an Aftersight token"))
        }
    }
}
