//! Exit codes and the one error type every command returns.

use aftersight_api::ClientError;
use serde::Serialize;

/// Process exit codes. Documented in `docs/CLI.md`; scripts depend on them.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Exit {
    /// Success.
    Ok,
    /// Any other failure, including a check that failed in `doctor`.
    Error,
    /// Bad arguments, a rejected request body, or a missing `--yes`.
    Usage,
    /// The daemon socket is missing, refused the connection, timed out, or answered 503.
    Unavailable,
    /// 401 or 403 from the daemon, or the socket is not ours to open.
    Permission,
}

impl Exit {
    /// The numeric code.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Error => 1,
            Self::Usage => 2,
            Self::Unavailable => 3,
            Self::Permission => 4,
        }
    }
}

/// A failed command. `message` never contains a token or captured text.
#[derive(Debug)]
pub struct Failure {
    /// How the process exits.
    pub exit: Exit,
    /// One sentence for stderr.
    pub message: String,
    /// What to try next, when there is something.
    pub fix: Option<&'static str>,
    /// Daemon error code such as `AS-API-403`.
    pub code: Option<String>,
}

impl Failure {
    pub fn new(exit: Exit, message: impl Into<String>) -> Self {
        Self { exit, message: message.into(), fix: None, code: None }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::new(Exit::Error, message)
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(Exit::Usage, message)
    }

    #[must_use]
    pub fn with_fix(mut self, fix: &'static str) -> Self {
        self.fix = Some(fix);
        self
    }
}

const START_FIX: &str =
    "Run `aftersight start`, or set AFTERSIGHT_SOCKET if the daemon uses another socket.";
const TOKEN_FIX: &str = "Unset AFTERSIGHT_TOKEN to use the daemon's CLI session, or use a token \
                         with a higher scope (`aftersight token create`).";

impl From<ClientError> for Failure {
    fn from(err: ClientError) -> Self {
        match err {
            ClientError::Unavailable(why) => Self::new(Exit::Unavailable, why).with_fix(START_FIX),
            ClientError::Denied => Self::new(
                Exit::Permission,
                "permission denied on the daemon socket",
            )
            .with_fix(
                "The socket belongs to another user. Run the CLI as the user who runs Aftersight.",
            ),
            ClientError::Protocol(why) => Self::error(why),
            ClientError::Api { status, code, message } => {
                let (exit, fix) = match status {
                    401 | 403 => (Exit::Permission, Some(TOKEN_FIX)),
                    503 => (Exit::Unavailable, Some("Run `aftersight doctor` to see why.")),
                    400 | 413 | 415 => (Exit::Usage, None),
                    _ => (Exit::Error, None),
                };
                Self { exit, message, fix, code: Some(code) }
            }
        }
    }
}

impl From<aftersight_core::CoreError> for Failure {
    fn from(err: aftersight_core::CoreError) -> Self {
        Self::error(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{Exit, Failure};
    use aftersight_api::ClientError;

    fn api(status: u16) -> Failure {
        Failure::from(ClientError::Api {
            status,
            code: format!("AS-API-{status}"),
            message: "m".to_owned(),
        })
    }

    #[test]
    fn exit_codes_match_the_documented_table() {
        let codes: Vec<u8> =
            [Exit::Ok, Exit::Error, Exit::Usage, Exit::Unavailable, Exit::Permission]
                .iter()
                .map(|exit| exit.code())
                .collect();
        assert_eq!(codes, [0, 1, 2, 3, 4]);
        assert_eq!(api(401).exit, Exit::Permission);
        assert_eq!(api(403).exit, Exit::Permission);
        assert_eq!(api(503).exit, Exit::Unavailable);
        assert_eq!(api(400).exit, Exit::Usage);
        assert_eq!(api(404).exit, Exit::Error);
        assert_eq!(api(500).exit, Exit::Error);
        assert_eq!(Failure::from(ClientError::Unavailable("x")).exit, Exit::Unavailable);
        assert_eq!(Failure::from(ClientError::Denied).exit, Exit::Permission);
        assert_eq!(Failure::from(ClientError::Protocol("x")).exit, Exit::Error);
    }
}
