//! The one error shape every command returns to the webview.

use aftersight_api::ClientError;
use serde::Serialize;

/// A stable `code` for the UI to branch on and a sentence to show.
///
/// Never carries a token, a path under the user's home, or captured text: the
/// message is either ours or the daemon's fixed sentence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandError {
    /// One of `invalid_input`, `daemon_unavailable`, `denied`, `unauthorized`,
    /// `forbidden`, `not_found`, `needs_confirmation`, `busy`,
    /// `rejected`, `protocol`, `service`.
    pub code: &'static str,
    /// A sentence for the user.
    pub message: String,
}

impl CommandError {
    /// The webview sent a value outside the documented bounds.
    #[must_use]
    pub fn invalid(message: &str) -> Self {
        Self { code: "invalid_input", message: message.to_owned() }
    }

    /// The background service could not be changed.
    #[must_use]
    pub fn service(message: &str) -> Self {
        Self { code: "service", message: message.to_owned() }
    }
}

impl From<ClientError> for CommandError {
    fn from(error: ClientError) -> Self {
        let message = error.to_string();
        let code = match &error {
            ClientError::Unavailable(_) => "daemon_unavailable",
            ClientError::Denied => "denied",
            ClientError::Protocol(_) => "protocol",
            // A 409 is a change that needs the user's confirmation: one that
            // weakens privacy, `always` mode, or an audio step taken before
            // "I understand". The message says which.
            ClientError::Api { status, .. } => match *status {
                401 => "unauthorized",
                403 => "forbidden",
                404 => "not_found",
                409 => "needs_confirmation",
                429 | 503 => "busy",
                _ => "rejected",
            },
        };
        Self { code, message }
    }
}

#[cfg(test)]
mod tests {
    use aftersight_api::ClientError;

    use super::CommandError;

    #[test]
    fn api_statuses_map_to_stable_codes() {
        let api = |status, code: &str| ClientError::Api {
            status,
            code: code.to_owned(),
            message: "m".to_owned(),
            hint: None,
            cloud_code: None,
        };
        assert_eq!(CommandError::from(api(401, "AS-API-401")).code, "unauthorized");
        assert_eq!(CommandError::from(api(409, "AS-API-409")).code, "needs_confirmation");
        assert_eq!(CommandError::from(api(503, "AS-API-503")).code, "busy");
        assert_eq!(CommandError::from(ClientError::Unavailable("x")).code, "daemon_unavailable");
    }
}
