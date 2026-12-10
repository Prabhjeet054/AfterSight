//! Types the CLI may construct, and the Unix-socket call that creates a token.
//!
//! `create_token_local` does not read the secrets database or the keychain. The
//! bearer it returns is for the caller to print once. This module does not log it.

use serde::{Deserialize, Serialize};

/// A search the CLI sends. Captured text in the response is untrusted data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchQuery {
    /// Query string. Empty lists the timeline.
    pub q: String,
    /// Inclusive start, Unix milliseconds.
    pub from: Option<i64>,
    /// Inclusive end, Unix milliseconds.
    pub to: Option<i64>,
    /// Bundle id filter.
    pub app: Option<String>,
    /// Page size.
    pub limit: u32,
    /// Opaque cursor from the previous page.
    pub cursor: Option<String>,
}

/// One search hit. `window_title` and `snippet` are scrubbed captured text.
#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchHit {
    /// Frame id.
    #[schema(minimum = 1)]
    pub frame_id: i64,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// App display name.
    pub app: String,
    /// Scrubbed window title.
    #[schema(required = true)]
    pub window_title: Option<String>,
    /// Scrubbed snippet.
    pub snippet: String,
    /// Rank from the search index.
    pub rank: f64,
}

/// Frame metadata. Text fields are scrubbed captured data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FrameMeta {
    /// Frame id.
    pub id: i64,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// Scrubbed window title.
    pub window_title: Option<String>,
    /// Scrubbed URL.
    pub url: Option<String>,
    /// Scrubbed text.
    pub text: String,
}

/// A token as listed. The bearer secret is not included.
#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TokenSummary {
    /// Row id.
    #[schema(minimum = 1)]
    pub id: i64,
    /// Label.
    #[schema(min_length = 1, max_length = 64)]
    pub name: String,
    /// `read`, `control`, or `admin`.
    #[schema(value_type = crate::scope::Scope)]
    pub scope: String,
    /// When the token was created, Unix milliseconds.
    pub created_at: i64,
    /// Last successful use, Unix milliseconds.
    #[schema(required = true)]
    pub last_used_at: Option<i64>,
}

/// `runtime_dir/aftersight.sock` for this user.
///
/// # Errors
///
/// [`CoreError`](aftersight_core::CoreError) when the path roots cannot be resolved.
pub fn default_socket_path() -> Result<std::path::PathBuf, aftersight_core::CoreError> {
    Ok(aftersight_fs::AppPaths::system()?.runtime_dir().join(crate::SOCKET_NAME))
}

/// `POST /v1/tokens` on a Unix socket, with no bearer.
///
/// The daemon accepts this only from a peer with the same uid. The returned
/// string is the bearer. It is not written to a file here.
///
/// # Errors
///
/// [`CoreError`](aftersight_core::CoreError) when the name or scope is invalid,
/// the socket cannot be used, or the daemon does not return a token.
pub async fn create_token_local(
    socket: &std::path::Path,
    name: &str,
    scope: &str,
) -> Result<String, aftersight_core::CoreError> {
    if !(1..=64).contains(&name.len()) || !matches!(scope, "read" | "control" | "admin") {
        return Err(aftersight_core::CoreError::api("the token request is invalid"));
    }
    let body = serde_json::json!({ "name": name, "scope": scope }).to_string();
    let request = format!(
        "POST /v1/tokens HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = tokio::net::UnixStream::connect(socket)
        .await
        .map_err(|_| aftersight_core::CoreError::io("the daemon socket is not available"))?;
    tokio::io::AsyncWriteExt::write_all(&mut stream, request.as_bytes())
        .await
        .map_err(|_| aftersight_core::CoreError::io("the daemon socket is not available"))?;
    let mut response = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response)
        .await
        .map_err(|_| aftersight_core::CoreError::io("the daemon socket is not available"))?;
    if response.len() > 8 * 1024 {
        return Err(aftersight_core::CoreError::api("the daemon response was not a token"));
    }
    let text = String::from_utf8(response)
        .map_err(|_| aftersight_core::CoreError::api("the daemon response was not a token"))?;
    let (head, payload) = text
        .split_once("\r\n\r\n")
        .ok_or(aftersight_core::CoreError::api("the daemon response was not a token"))?;
    let status = head.lines().next().unwrap_or("");
    if !status.starts_with("HTTP/1.1 200") && !status.starts_with("HTTP/1.0 200") {
        return Err(aftersight_core::CoreError::api("the daemon refused the token request"));
    }
    let value: serde_json::Value = serde_json::from_str(payload)
        .map_err(|_| aftersight_core::CoreError::api("the daemon response was not a token"))?;
    value
        .get("token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| token.starts_with("as_"))
        .map(str::to_owned)
        .ok_or(aftersight_core::CoreError::api("the daemon response was not a token"))
}
