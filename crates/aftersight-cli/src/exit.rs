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
    /// The feature is turned off or still needs setup (a 409 the user must finish).
    Disabled,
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
            Self::Disabled => 5,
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
const CONSENT_FIX: &str = "The CLI cannot acknowledge audio consent. Open Aftersight and finish \
                           the audio consent flow, then run `aftersight audio enable` again.";
const CHAT_FIX: &str =
    "Turn chat on in Settings and choose a local model, then run `aftersight ask` again.";
const AUDIO_FIX: &str = "Run `aftersight audio enable` after the desktop consent flow, then retry.";
const MIC_FIX: &str = "Allow Microphone for Aftersight in System Settings, then retry.";
const MODEL_FIX: &str = "Run `aftersight models install` for the audio models, then retry.";

fn disabled(message: &str) -> Option<(&'static str, Exit)> {
    if message.contains("acknowledge the audio notice") {
        Some((CONSENT_FIX, Exit::Disabled))
    } else if message.contains("chat is turned off") || message.contains("no chat model") {
        Some((CHAT_FIX, Exit::Disabled))
    } else if message.contains("audio is not running") {
        Some((AUDIO_FIX, Exit::Disabled))
    } else if message.contains("microphone permission") {
        Some((MIC_FIX, Exit::Disabled))
    } else if message.contains("audio models are not installed") {
        Some((MODEL_FIX, Exit::Disabled))
    } else {
        None
    }
}

/// Exit and fix for the stable cloud error codes the provider routes return.
fn cloud(code: &str) -> Option<(&'static str, Exit)> {
    match code {
        "cloud_auth" => Some((
            "The provider refused the key. Check it, then run `aftersight cloud set-key` again.",
            Exit::Permission,
        )),
        "cloud_offline" => {
            Some(("Offline mode is on. Turn it off in the desktop app first.", Exit::Disabled))
        }
        "cloud_rate_limited" | "cloud_timeout" | "cloud_provider_error" => {
            Some(("The provider could not answer now. Try again later.", Exit::Unavailable))
        }
        _ => None,
    }
}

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
            ClientError::Api { status, code, message, cloud_code, .. } => {
                let (exit, fix) = if let Some((fix, exit)) = cloud_code.as_deref().and_then(cloud) {
                    (exit, Some(fix))
                } else if let Some((fix, exit)) =
                    (status == 409).then(|| disabled(&message)).flatten()
                {
                    (exit, Some(fix))
                } else {
                    match status {
                        401 | 403 => (Exit::Permission, Some(TOKEN_FIX)),
                        503 => (Exit::Unavailable, Some("Run `aftersight doctor` to see why.")),
                        400 | 413 | 415 => (Exit::Usage, None),
                        _ => (Exit::Error, None),
                    }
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
            hint: None,
            cloud_code: None,
        })
    }

    #[test]
    fn cloud_codes_choose_the_exit() {
        let failure = |cloud_code: &str| {
            Failure::from(ClientError::Api {
                status: 409,
                code: "AS-API-409".to_owned(),
                message: "m".to_owned(),
                hint: None,
                cloud_code: Some(cloud_code.to_owned()),
            })
            .exit
        };
        assert_eq!(failure("cloud_auth"), Exit::Permission);
        assert_eq!(failure("cloud_offline"), Exit::Disabled);
        assert_eq!(failure("cloud_timeout"), Exit::Unavailable);
        assert_eq!(failure("cloud_rejected"), Exit::Error);
    }

    #[test]
    fn exit_codes_match_the_documented_table() {
        let codes: Vec<u8> = [
            Exit::Ok,
            Exit::Error,
            Exit::Usage,
            Exit::Unavailable,
            Exit::Permission,
            Exit::Disabled,
        ]
        .iter()
        .map(|exit| exit.code())
        .collect();
        assert_eq!(codes, [0, 1, 2, 3, 4, 5]);
        assert_eq!(
            Failure::from(ClientError::Api {
                status: 409,
                code: "AS-API-409".to_owned(),
                message: "acknowledge the audio notice first".to_owned(),
                hint: None,
                cloud_code: None,
            })
            .exit,
            Exit::Disabled
        );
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
