//! Types the CLI may construct, and the Unix-socket call that creates a token.
//!
//! `create_token_local` does not read the secrets database or the keychain. The
//! bearer it returns is for the caller to print once. This module does not log it.

use std::path::PathBuf;
use std::time::Duration;

use aftersight_platform::ExposeSecret as _;
use http::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::scope::{Grant, Scope};
use crate::wire::{
    CreatedToken, DoctorReport, ExportRequest, ExportStarted, ForgetRequest, Forgotten, FrameBoxes,
    FrameResponse, Health, PauseRequest, PauseState, Ping, Revoked, SearchPage, SessionClient,
    SessionRequest, SessionToken, TokenList,
};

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
    /// `keyword`, `semantic`, or `hybrid`. Absent keeps the server default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// `screen`, `audio`, or `screen,audio`. Absent is screen only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<String>,
    /// Transcript speaker id. Used by transcript search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<i64>,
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
    /// `frame` when the hit came from hybrid search. Absent on a timeline page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub source: Option<String>,
    /// `keyword`, `semantic`, or both. Empty on a timeline page.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(required = false, max_items = 2)]
    pub matched_by: Vec<String>,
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
    /// The grant as stored: `read`, `control`, `admin`, or scopes joined by
    /// commas such as `read,read_audio`.
    #[schema(value_type = crate::scope::Grant)]
    pub scope: String,
    /// When the token was created, Unix milliseconds.
    pub created_at: i64,
    /// Last successful use, Unix milliseconds.
    #[schema(required = true)]
    pub last_used_at: Option<i64>,
}

/// `runtime_dir/aftersight.sock` for this user (`api.sock` on Linux).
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
    if !(1..=64).contains(&name.len()) {
        return Err(aftersight_core::CoreError::api("the token request is invalid"));
    }
    let Some(scope) = Grant::parse(scope) else {
        return Err(aftersight_core::CoreError::api("the token request is invalid"));
    };
    match LocalClient::new(socket).create_token(name, scope).await {
        Ok(created) => Ok(created.token),
        Err(ClientError::Unavailable(_) | ClientError::Denied) => {
            Err(aftersight_core::CoreError::io("the daemon socket is not available"))
        }
        Err(ClientError::Api { .. }) => {
            Err(aftersight_core::CoreError::api("the daemon refused the token request"))
        }
        Err(ClientError::Protocol(_)) => {
            Err(aftersight_core::CoreError::api("the daemon response was not a token"))
        }
    }
}

/// Largest response [`LocalClient`] reads. A frame image is at most 20 MiB.
pub const MAX_RESPONSE_BYTES: usize = 24 * 1024 * 1024;
/// Client-side deadline for one request. The daemon's own is 5 to 10 s.
pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a [`LocalClient`] call failed. No variant carries the bearer.
#[derive(Debug)]
pub enum ClientError {
    /// The socket is missing or refused, or the connection broke.
    Unavailable(&'static str),
    /// The socket exists but this user may not open it.
    Denied,
    /// The daemon answered with a documented `{code, message}` error.
    Api {
        /// HTTP status.
        status: u16,
        /// Stable code such as `AS-API-403`.
        code: String,
        /// The daemon's fixed sentence.
        message: String,
        /// Optional machine hint such as `enable_chat`. Never captured text.
        hint: Option<String>,
        /// The stable cloud error code on the cloud provider routes, such
        /// as `cloud_auth`.
        cloud_code: Option<String>,
    },
    /// The answer did not match the API contract.
    Protocol(&'static str),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(why) | Self::Protocol(why) => formatter.write_str(why),
            Self::Denied => formatter.write_str("permission denied on the daemon socket"),
            Self::Api { code, message, .. } => write!(formatter, "{message} ({code})"),
        }
    }
}

impl std::error::Error for ClientError {}

/// Typed calls over the daemon's Unix socket. One connection per call.
///
/// The bearer is held in memory, wiped on drop, sent only in `Authorization`,
/// and left out of `Debug`.
pub struct LocalClient {
    pub(crate) socket: PathBuf,
    pub(crate) token: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for LocalClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalClient")
            .field("socket", &self.socket)
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

pub(crate) enum Body {
    None,
    Json(Vec<u8>),
}

impl LocalClient {
    /// A client with no bearer. Only ping, token create, and session work without one.
    #[must_use]
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self { socket: socket.into(), token: None }
    }

    /// Uses `token` as the bearer for every later call.
    #[must_use]
    pub fn with_token(mut self, token: String) -> Self {
        self.token = Some(Zeroizing::new(token));
        self
    }

    /// The socket this client talks to.
    #[must_use]
    pub fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    /// `GET /v1/ping`. Sends no bearer.
    pub async fn ping(&self) -> Result<Ping, ClientError> {
        self.json(Method::GET, "/v1/ping".to_owned(), Body::None, false).await
    }

    /// `GET /v1/health`.
    pub async fn health(&self) -> Result<Health, ClientError> {
        self.json(Method::GET, "/v1/health".to_owned(), Body::None, true).await
    }

    /// `GET /v1/search`. Hit text is captured data.
    pub async fn search(&self, query: &SearchQuery) -> Result<SearchPage, ClientError> {
        self.json(Method::GET, page_path("/v1/search", query, true), Body::None, true).await
    }

    /// `GET /v1/timeline`. `query.q` is ignored.
    pub async fn timeline(&self, query: &SearchQuery) -> Result<SearchPage, ClientError> {
        self.json(Method::GET, page_path("/v1/timeline", query, false), Body::None, true).await
    }

    /// `GET /v1/frames/{id}`.
    pub async fn frame(&self, id: i64) -> Result<FrameResponse, ClientError> {
        self.json(Method::GET, format!("/v1/frames/{id}"), Body::None, true).await
    }

    /// `GET /v1/frames/{id}/boxes`.
    pub async fn frame_boxes(&self, id: i64) -> Result<FrameBoxes, ClientError> {
        self.json(Method::GET, format!("/v1/frames/{id}/boxes"), Body::None, true).await
    }

    /// `GET /v1/frames/{id}/image`. JPEG bytes. Audited by the daemon.
    pub async fn frame_image(&self, id: i64) -> Result<Vec<u8>, ClientError> {
        let (headers, bytes) =
            self.send(Method::GET, format!("/v1/frames/{id}/image"), Body::None, true).await?;
        if media_type(&headers) != "image/jpeg" {
            return Err(ClientError::Protocol("the daemon did not return a JPEG"));
        }
        Ok(bytes)
    }

    /// `GET /v1/audio/chunks/{id}/stream`. Ogg/Opus bytes, at most 4 MiB. Audited.
    pub async fn audio_chunk(&self, id: i64) -> Result<Vec<u8>, ClientError> {
        if id <= 0 {
            return Err(ClientError::Protocol("the chunk id must be positive"));
        }
        let (headers, bytes) = self
            .send(Method::GET, format!("/v1/audio/chunks/{id}/stream"), Body::None, true)
            .await?;
        if media_type(&headers) != "audio/ogg" {
            return Err(ClientError::Protocol("the daemon did not return audio"));
        }
        if bytes.len() > 4 * 1024 * 1024 {
            return Err(ClientError::Protocol("the audio chunk is larger than 4 MiB"));
        }
        Ok(bytes)
    }

    /// `GET /v1/egress/status`: Offline mode and the kill switch.
    pub async fn egress_status(&self) -> Result<crate::EgressState, ClientError> {
        self.json(Method::GET, "/v1/egress/status".to_owned(), Body::None, true).await
    }

    /// `POST /v1/egress/offline`. Off also clears "Stop all network activity".
    pub async fn egress_offline(&self, on: bool) -> Result<crate::EgressState, ClientError> {
        let body = to_body(&crate::EgressOfflineRequest { on })?;
        self.json(Method::POST, "/v1/egress/offline".to_owned(), body, true).await
    }

    /// `POST /v1/egress/panic-stop`: stop all network activity now.
    pub async fn egress_panic_stop(&self) -> Result<crate::EgressState, ClientError> {
        self.json(Method::POST, "/v1/egress/panic-stop".to_owned(), Body::None, true).await
    }

    /// `GET /v1/egress/ledger`: what left, oldest first. Never a payload.
    pub async fn egress_ledger(
        &self,
        from: Option<i64>,
        purpose: Option<&str>,
        limit: u32,
    ) -> Result<crate::EgressLedgerList, ClientError> {
        use std::fmt::Write as _;

        let mut path = format!("/v1/egress/ledger?limit={limit}");
        if let Some(from) = from {
            let _ = write!(path, "&from={from}");
        }
        if let Some(purpose) = purpose {
            if !purpose.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':') {
                return Err(ClientError::Protocol("the purpose is not valid"));
            }
            let _ = write!(path, "&purpose={purpose}");
        }
        self.json(Method::GET, path, Body::None, true).await
    }

    /// `GET /v1/previews`: cloud requests waiting for the user.
    pub async fn previews(&self) -> Result<crate::PreviewList, ClientError> {
        self.json(Method::GET, "/v1/previews".to_owned(), Body::None, true).await
    }

    /// `GET /v1/previews/{id}`: exactly what a waiting request would send.
    pub async fn preview(&self, id: u64) -> Result<crate::PreviewView, ClientError> {
        self.json(Method::GET, format!("/v1/previews/{id}"), Body::None, true).await
    }

    /// `POST /v1/previews/{id}/trim`: the preview without `removed_items`.
    pub async fn trim_preview(
        &self,
        id: u64,
        removed_items: Vec<u32>,
    ) -> Result<crate::PreviewView, ClientError> {
        let body = to_body(&crate::PreviewTrimRequest { removed_items })?;
        self.json(Method::POST, format!("/v1/previews/{id}/trim"), body, true).await
    }

    /// `POST /v1/previews/{id}/approve`: send exactly the bytes whose hash is
    /// `payload_sha256`. Desktop app only.
    pub async fn approve_preview(
        &self,
        id: u64,
        removed_items: Vec<u32>,
        payload_sha256: String,
    ) -> Result<crate::PreviewDecided, ClientError> {
        let body = to_body(&crate::PreviewApproveRequest { removed_items, payload_sha256 })?;
        self.json(Method::POST, format!("/v1/previews/{id}/approve"), body, true).await
    }

    /// `POST /v1/previews/{id}/cancel`: send nothing. Desktop app only.
    pub async fn cancel_preview(&self, id: u64) -> Result<crate::PreviewDecided, ClientError> {
        self.json(Method::POST, format!("/v1/previews/{id}/cancel"), Body::None, true).await
    }

    /// `GET /v1/cloud/grants`: every standing grant.
    pub async fn grants(&self) -> Result<crate::GrantList, ClientError> {
        self.json(Method::GET, "/v1/cloud/grants".to_owned(), Body::None, true).await
    }

    /// `POST /v1/cloud/grants`: a standing grant. Desktop app only.
    pub async fn create_grant(
        &self,
        grant: &crate::GrantCreateRequest,
    ) -> Result<crate::GrantView, ClientError> {
        let body = to_body(grant)?;
        self.json(Method::POST, "/v1/cloud/grants".to_owned(), body, true).await
    }

    /// `DELETE /v1/cloud/grants/{id}`: revoke a grant now.
    pub async fn revoke_grant(&self, id: i64) -> Result<crate::GrantRevoked, ClientError> {
        self.json(Method::DELETE, format!("/v1/cloud/grants/{id}"), Body::None, true).await
    }

    /// `GET /v1/cloud/budget`: this month's estimated spend and the budget.
    pub async fn cloud_budget(&self) -> Result<crate::CloudBudget, ClientError> {
        self.json(Method::GET, "/v1/cloud/budget".to_owned(), Body::None, true).await
    }

    /// `GET /v1/cloud/providers`.
    pub async fn cloud_providers(&self) -> Result<crate::CloudProviderList, ClientError> {
        self.json(Method::GET, "/v1/cloud/providers".to_owned(), Body::None, true).await
    }

    /// `PUT /v1/cloud/providers/{id}/key`: the daemon checks the key with the
    /// provider's model list before storing it. The key is in the request
    /// body only (encoded straight from the secret, with no other copy), on
    /// the owner-only socket.
    pub async fn set_cloud_key(
        &self,
        id: i64,
        key: &crate::SecretString,
    ) -> Result<crate::CloudKeyStored, ClientError> {
        #[derive(Serialize)]
        struct KeyBody<'a> {
            key: &'a str,
        }
        let body = serde_json::to_vec(&KeyBody { key: key.expose_secret() })
            .map_err(|_| ClientError::Protocol("the request could not be encoded"))?;
        let limit = crate::route::CLOUD_CHECK_TIMEOUT + Duration::from_secs(5);
        self.json_within(
            limit,
            Method::PUT,
            format!("/v1/cloud/providers/{id}/key"),
            Body::Json(body),
            true,
        )
        .await
    }

    /// `POST /v1/update/manifest`: the release manifest, fetched by the daemon
    /// through the egress broker. Untrusted until the package verifies.
    pub async fn update_manifest(&self) -> Result<crate::UpdateManifest, ClientError> {
        let limit = crate::route::UPDATE_MANIFEST_TIMEOUT + Duration::from_secs(5);
        self.json_within(limit, Method::POST, "/v1/update/manifest".to_owned(), Body::None, true)
            .await
    }

    /// `POST /v1/update/package`: package bytes from the updater host,
    /// fetched by the daemon through the egress broker. Not verified: the
    /// caller checks the signature before installing anything.
    pub async fn update_package(&self, url: &str) -> Result<Vec<u8>, ClientError> {
        let body = to_body(&crate::UpdatePackageRequest { url: url.to_owned() })?;
        let limit = crate::route::UPDATE_PACKAGE_TIMEOUT + Duration::from_secs(30);
        let max = 512 * 1024 * 1024;
        let (headers, bytes) = tokio::time::timeout(
            limit,
            self.exchange_limited(Method::POST, "/v1/update/package".to_owned(), body, true, max),
        )
        .await
        .map_err(|_| ClientError::Unavailable("the daemon did not answer in time"))??;
        if media_type(&headers) != "application/octet-stream" {
            return Err(ClientError::Protocol("the daemon did not return a package"));
        }
        Ok(bytes)
    }

    /// `POST /v1/capture/pause`.
    pub async fn pause(&self, minutes: Option<u32>) -> Result<PauseState, ClientError> {
        let body = to_body(&PauseRequest { minutes })?;
        self.json(Method::POST, "/v1/capture/pause".to_owned(), body, true).await
    }

    /// `POST /v1/capture/resume`.
    pub async fn resume(&self) -> Result<PauseState, ClientError> {
        self.json(Method::POST, "/v1/capture/resume".to_owned(), Body::Json(b"{}".to_vec()), true)
            .await
    }

    /// `POST /v1/index/rebuild`. Drops the semantic index; it is rebuilt in
    /// the background.
    pub async fn reindex(&self) -> Result<crate::wire::Reindexed, ClientError> {
        self.json(Method::POST, "/v1/index/rebuild".to_owned(), Body::Json(b"{}".to_vec()), true)
            .await
    }

    /// `POST /v1/forget`. Deletes frames permanently.
    pub async fn forget(&self, request: &ForgetRequest) -> Result<Forgotten, ClientError> {
        self.json(Method::POST, "/v1/forget".to_owned(), to_body(request)?, true).await
    }

    /// `GET /v1/tokens`.
    pub async fn list_tokens(&self) -> Result<TokenList, ClientError> {
        self.json(Method::GET, "/v1/tokens".to_owned(), Body::None, true).await
    }

    /// `POST /v1/tokens`. Without a bearer this is the same-uid bootstrap.
    pub async fn create_token(
        &self,
        name: &str,
        scope: Grant,
    ) -> Result<CreatedToken, ClientError> {
        let body = to_body(&serde_json::json!({ "name": name, "scope": scope }))?;
        self.json(Method::POST, "/v1/tokens".to_owned(), body, self.token.is_some()).await
    }

    /// `DELETE /v1/tokens/{id}`.
    pub async fn revoke_token(&self, id: i64) -> Result<Revoked, ClientError> {
        self.json(Method::DELETE, format!("/v1/tokens/{id}"), Body::Json(Vec::new()), true).await
    }

    /// `POST /v1/session`. Sends no bearer: the peer uid is the credential.
    pub async fn session(&self, scope: Scope) -> Result<SessionToken, ClientError> {
        let body = to_body(&SessionRequest { scope, client: SessionClient::Cli })?;
        self.json(Method::POST, "/v1/session".to_owned(), body, false).await
    }

    /// `POST /v1/session` with `client: desktop`. The desktop app's admin
    /// bearer. Sends no bearer: the peer uid is the credential.
    pub async fn desktop_session(&self) -> Result<SessionToken, ClientError> {
        let body =
            to_body(&SessionRequest { scope: Scope::Admin, client: SessionClient::Desktop })?;
        self.json(Method::POST, "/v1/session".to_owned(), body, false).await
    }

    /// `GET /v1/apps`.
    pub async fn apps(&self) -> Result<crate::wire::AppList, ClientError> {
        self.json(Method::GET, "/v1/apps".to_owned(), Body::None, true).await
    }

    /// `GET /v1/settings`.
    pub async fn settings(&self) -> Result<aftersight_config::Settings, ClientError> {
        self.json(Method::GET, "/v1/settings".to_owned(), Body::None, true).await
    }

    /// `PATCH /v1/settings`. A weakening change needs `confirm_weaken`.
    pub async fn update_settings(
        &self,
        patch: &crate::wire::SettingsPatch,
    ) -> Result<aftersight_config::Settings, ClientError> {
        self.json(Method::PATCH, "/v1/settings".to_owned(), to_body(patch)?, true).await
    }

    /// `GET /v1/permissions`.
    pub async fn permissions(&self) -> Result<crate::PermissionGrants, ClientError> {
        self.json(Method::GET, "/v1/permissions".to_owned(), Body::None, true).await
    }

    /// `POST /v1/permissions/request`. Shows a system prompt. Audited.
    pub async fn request_permission(
        &self,
        kind: crate::PermissionKind,
    ) -> Result<crate::PermissionGrants, ClientError> {
        let body = to_body(&crate::PermissionRequest { kind })?;
        self.json(Method::POST, "/v1/permissions/request".to_owned(), body, true).await
    }

    /// `GET /v1/audio`.
    pub async fn audio_status(&self) -> Result<crate::AudioStatus, ClientError> {
        self.json(Method::GET, "/v1/audio".to_owned(), Body::None, true).await
    }

    /// `GET /v1/audio/jurisdictions`.
    pub async fn audio_jurisdictions(&self) -> Result<crate::JurisdictionList, ClientError> {
        self.json(Method::GET, "/v1/audio/jurisdictions".to_owned(), Body::None, true).await
    }

    /// `POST /v1/audio/consent`: "I understand". Prompts nothing. Audited.
    pub async fn audio_consent(
        &self,
        request: &crate::AudioConsentRequest,
    ) -> Result<crate::AudioConsentWindow, ClientError> {
        self.json(Method::POST, "/v1/audio/consent".to_owned(), to_body(request)?, true).await
    }

    /// `GET /v1/audio/permissions`. Never prompts.
    pub async fn audio_permissions(&self) -> Result<crate::AudioGrants, ClientError> {
        self.json(Method::GET, "/v1/audio/permissions".to_owned(), Body::None, true).await
    }

    /// `POST /v1/audio/permissions/request`. Shows a system prompt and waits
    /// for the answer. Needs an open consent window. Audited.
    pub async fn audio_request_permission(
        &self,
        kind: crate::AudioPermissionKind,
    ) -> Result<crate::AudioGrants, ClientError> {
        let body = to_body(&crate::AudioPermissionRequest { kind })?;
        let limit = crate::route::AUDIO_PERMISSION_TIMEOUT + Duration::from_secs(5);
        let path = "/v1/audio/permissions/request".to_owned();
        self.json_within(limit, Method::POST, path, body, true).await
    }

    /// `POST /v1/audio/models/install`. Needs an open consent window. Audited.
    pub async fn audio_install_models(&self) -> Result<crate::AudioStatus, ClientError> {
        let body = Body::Json(b"{}".to_vec());
        self.json(Method::POST, "/v1/audio/models/install".to_owned(), body, true).await
    }

    /// `POST /v1/audio/enable`. Audited.
    pub async fn audio_enable(&self) -> Result<crate::AudioStatus, ClientError> {
        let body = Body::Json(b"{}".to_vec());
        self.json(Method::POST, "/v1/audio/enable".to_owned(), body, true).await
    }

    /// `POST /v1/audio/disable`. Audited.
    pub async fn audio_disable(&self) -> Result<crate::AudioStatus, ClientError> {
        let body = Body::Json(b"{}".to_vec());
        self.json(Method::POST, "/v1/audio/disable".to_owned(), body, true).await
    }

    /// `POST /v1/audio/mode`. `always` needs `confirm_always`. Audited.
    pub async fn audio_mode(
        &self,
        request: &crate::AudioModeRequest,
    ) -> Result<crate::AudioStatus, ClientError> {
        self.json(Method::POST, "/v1/audio/mode".to_owned(), to_body(request)?, true).await
    }

    /// `POST /v1/audio/jurisdiction`. Audited.
    pub async fn audio_jurisdiction(
        &self,
        request: &crate::JurisdictionRequest,
    ) -> Result<crate::AudioStatus, ClientError> {
        self.json(Method::POST, "/v1/audio/jurisdiction".to_owned(), to_body(request)?, true).await
    }

    /// `POST /v1/audio/meeting-notice`. Audited.
    pub async fn audio_meeting_notice(
        &self,
        request: &crate::MeetingNoticeRequest,
    ) -> Result<crate::AudioStatus, ClientError> {
        let body = to_body(request)?;
        self.json(Method::POST, "/v1/audio/meeting-notice".to_owned(), body, true).await
    }

    /// `POST /v1/audio/mute`. Audited.
    pub async fn audio_mute(&self, muted: bool) -> Result<crate::MuteState, ClientError> {
        self.audio_mute_for(muted, None).await
    }

    /// `POST /v1/audio/mute` for a limited number of minutes. Audited.
    ///
    /// `minutes` is 1 to 1440. `None` mutes until unmute.
    pub async fn audio_mute_for(
        &self,
        muted: bool,
        minutes: Option<u32>,
    ) -> Result<crate::MuteState, ClientError> {
        let body = to_body(&crate::MuteRequest { muted, minutes })?;
        self.json(Method::POST, "/v1/audio/mute".to_owned(), body, true).await
    }

    /// `POST /v1/audio/preview`. A scrubbed sample, after the consent window is open.
    pub async fn audio_preview(&self) -> Result<crate::AudioPreviewBody, ClientError> {
        self.json(Method::POST, "/v1/audio/preview".to_owned(), Body::Json(b"{}".to_vec()), true)
            .await
    }

    /// `GET /v1/audio/consents`. Acknowledgement rows, with no transcript text.
    pub async fn audio_consents(&self) -> Result<crate::ConsentAckList, ClientError> {
        self.json(Method::GET, "/v1/audio/consents".to_owned(), Body::None, true).await
    }

    /// `POST /v1/meetings/current/decision`. Audited.
    pub async fn meeting_decision(
        &self,
        decision: crate::MeetingDecision,
    ) -> Result<crate::MeetingDecisionResult, ClientError> {
        let body = to_body(&crate::MeetingDecisionRequest { decision })?;
        self.json(Method::POST, "/v1/meetings/current/decision".to_owned(), body, true).await
    }

    /// `POST /v1/meetings/current/cloud-stt`. Audited (P2-14).
    pub async fn meeting_cloud_stt(
        &self,
        request: crate::MeetingCloudSttRequest,
    ) -> Result<crate::MeetingCloudStt, ClientError> {
        let body = to_body(&request)?;
        self.json(Method::POST, "/v1/meetings/current/cloud-stt".to_owned(), body, true).await
    }

    /// `GET /v1/storage`. Data folder usage against the storage cap.
    pub async fn storage(&self) -> Result<crate::Storage, ClientError> {
        self.json(Method::GET, "/v1/storage".to_owned(), Body::None, true).await
    }

    /// `POST /v1/data/delete-all`. Destroys the master key and every captured
    /// byte; the daemon then restarts with capture off. `confirm` must be
    /// [`crate::DELETE_ALL_PHRASE`].
    pub async fn delete_all_data(&self, confirm: &str) -> Result<crate::DeletedAll, ClientError> {
        self.delete_all_data_with(confirm, false).await
    }

    /// [`LocalClient::delete_all_data`]. Models stay unless `remove_models`.
    pub async fn delete_all_data_with(
        &self,
        confirm: &str,
        remove_models: bool,
    ) -> Result<crate::DeletedAll, ClientError> {
        let body =
            to_body(&crate::DeleteAllRequest { confirm: confirm.to_owned(), remove_models })?;
        self.json(Method::POST, "/v1/data/delete-all".to_owned(), body, true).await
    }

    /// `POST /v1/capture/test`. Captures and stores one frame. Audited.
    pub async fn test_capture(&self) -> Result<crate::TestCapture, ClientError> {
        let body = Body::Json(b"{}".to_vec());
        let limit = crate::route::TEST_CAPTURE_TIMEOUT + Duration::from_secs(5);
        self.json_within(limit, Method::POST, "/v1/capture/test".to_owned(), body, true).await
    }

    /// `GET /v1/doctor`.
    pub async fn doctor(&self) -> Result<DoctorReport, ClientError> {
        self.json(Method::GET, "/v1/doctor".to_owned(), Body::None, true).await
    }

    /// `POST /v1/export`. Records the export in the audit log.
    pub async fn start_export(
        &self,
        from: i64,
        to: i64,
        include_audio: bool,
    ) -> Result<ExportStarted, ClientError> {
        let body = to_body(&ExportRequest { from, to, include_audio })?;
        self.json(Method::POST, "/v1/export".to_owned(), body, true).await
    }

    /// `POST /v1/mcp/search`. Read scope exactly. Audited by the daemon.
    pub async fn mcp_search(
        &self,
        request: &crate::McpSearchRequest,
    ) -> Result<crate::McpSearchResult, ClientError> {
        self.json(Method::POST, "/v1/mcp/search".to_owned(), to_body(request)?, true).await
    }

    /// `POST /v1/mcp/frame-text`. Read scope exactly. Audited by the daemon.
    pub async fn mcp_frame_text(
        &self,
        request: &crate::McpFrameTextRequest,
    ) -> Result<crate::McpFrameText, ClientError> {
        self.json(Method::POST, "/v1/mcp/frame-text".to_owned(), to_body(request)?, true).await
    }

    /// `POST /v1/mcp/recent-activity`. Read scope exactly. Audited by the daemon.
    pub async fn mcp_recent_activity(
        &self,
        request: &crate::McpActivityRequest,
    ) -> Result<crate::McpActivity, ClientError> {
        self.json(Method::POST, "/v1/mcp/recent-activity".to_owned(), to_body(request)?, true).await
    }

    /// `POST /v1/mcp/apps`. Read scope exactly. Audited by the daemon.
    pub async fn mcp_apps(
        &self,
        request: &crate::McpAppsRequest,
    ) -> Result<crate::McpApps, ClientError> {
        self.json(Method::POST, "/v1/mcp/apps".to_owned(), to_body(request)?, true).await
    }

    /// `POST /v1/mcp/transcripts`. Needs `read_audio`. Audited by the daemon.
    pub async fn mcp_transcripts(
        &self,
        request: &crate::McpTranscriptSearchRequest,
    ) -> Result<crate::McpTranscriptSearch, ClientError> {
        self.json(Method::POST, "/v1/mcp/transcripts".to_owned(), to_body(request)?, true).await
    }

    /// `POST /v1/mcp/meetings`. Needs `read_audio`. Audited by the daemon.
    pub async fn mcp_meetings(
        &self,
        request: &crate::McpMeetingsRequest,
    ) -> Result<crate::McpMeetings, ClientError> {
        self.json(Method::POST, "/v1/mcp/meetings".to_owned(), to_body(request)?, true).await
    }

    /// `POST /v1/mcp/meetings/transcript`. Needs `read_audio`. Audited by the daemon.
    pub async fn mcp_meeting_transcript(
        &self,
        request: &crate::McpMeetingTranscriptRequest,
    ) -> Result<crate::McpMeetingTranscript, ClientError> {
        self.json(Method::POST, "/v1/mcp/meetings/transcript".to_owned(), to_body(request)?, true)
            .await
    }

    pub(crate) async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: String,
        body: Body,
        auth: bool,
    ) -> Result<T, ClientError> {
        self.json_within(CLIENT_TIMEOUT, method, path, body, auth).await
    }

    async fn json_within<T: DeserializeOwned>(
        &self,
        limit: Duration,
        method: Method,
        path: String,
        body: Body,
        auth: bool,
    ) -> Result<T, ClientError> {
        let (headers, bytes) = tokio::time::timeout(limit, self.exchange(method, path, body, auth))
            .await
            .map_err(|_| ClientError::Unavailable("the daemon did not answer in time"))??;
        if media_type(&headers) != "application/json" {
            return Err(ClientError::Protocol("the daemon did not return JSON"));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| ClientError::Protocol("the daemon response did not match the API"))
    }

    async fn send(
        &self,
        method: Method,
        path: String,
        body: Body,
        auth: bool,
    ) -> Result<(http::HeaderMap, Vec<u8>), ClientError> {
        tokio::time::timeout(CLIENT_TIMEOUT, self.exchange(method, path, body, auth))
            .await
            .map_err(|_| ClientError::Unavailable("the daemon did not answer in time"))?
    }

    async fn exchange(
        &self,
        method: Method,
        path: String,
        body: Body,
        auth: bool,
    ) -> Result<(http::HeaderMap, Vec<u8>), ClientError> {
        self.exchange_limited(method, path, body, auth, MAX_RESPONSE_BYTES).await
    }

    async fn exchange_limited(
        &self,
        method: Method,
        path: String,
        body: Body,
        auth: bool,
        max_bytes: usize,
    ) -> Result<(http::HeaderMap, Vec<u8>), ClientError> {
        let stream = connect(&self.socket).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                .await
                .map_err(|_| ClientError::Unavailable("the daemon closed the connection"))?;
        let driver = tokio::spawn(connection);
        let mut builder = http::Request::builder()
            .method(method)
            .uri(path)
            .header(http::header::HOST, "localhost")
            .header(http::header::ACCEPT, "application/json, image/jpeg");
        if auth {
            if let Some(token) = &self.token {
                let mut value = http::HeaderValue::from_str(&format!("Bearer {}", token.as_str()))
                    .map_err(|_| ClientError::Protocol("the token is not a valid header value"))?;
                value.set_sensitive(true);
                builder = builder.header(http::header::AUTHORIZATION, value);
            }
        }
        let payload = match body {
            Body::Json(bytes) => {
                builder = builder.header(http::header::CONTENT_TYPE, "application/json");
                bytes
            }
            Body::None => Vec::new(),
        };
        let request = builder
            .body(http_body_util::Full::new(bytes::Bytes::from(payload)))
            .map_err(|_| ClientError::Protocol("the request could not be built"))?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|_| ClientError::Unavailable("the daemon closed the connection"))?;
        let (parts, incoming) = response.into_parts();
        let limited = http_body_util::Limited::new(incoming, max_bytes);
        let collected = http_body_util::BodyExt::collect(limited)
            .await
            .map_err(|_| ClientError::Protocol("the daemon response was too large or cut short"))?
            .to_bytes()
            .to_vec();
        driver.abort();
        if parts.status.is_success() {
            return Ok((parts.headers, collected));
        }
        Err(api_error(parts.status.as_u16(), &collected))
    }

    /// Reads a successful body in chunks. An error status becomes [`ClientError::Api`].
    pub(crate) async fn each_chunk<F>(
        &self,
        limit: Duration,
        method: Method,
        path: String,
        body: Body,
        mut on_chunk: F,
    ) -> Result<(), ClientError>
    where
        F: FnMut(&[u8]) -> Result<(), ClientError>,
    {
        let stream = connect(&self.socket).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                .await
                .map_err(|_| ClientError::Unavailable("the daemon closed the connection"))?;
        let driver = tokio::spawn(connection);
        let mut builder = http::Request::builder()
            .method(method)
            .uri(path)
            .header(http::header::HOST, "localhost")
            .header(http::header::ACCEPT, "text/event-stream, application/json");
        if let Some(token) = &self.token {
            let mut value = http::HeaderValue::from_str(&format!("Bearer {}", token.as_str()))
                .map_err(|_| ClientError::Protocol("the token is not a valid header value"))?;
            value.set_sensitive(true);
            builder = builder.header(http::header::AUTHORIZATION, value);
        }
        let payload = match body {
            Body::Json(bytes) => {
                builder = builder.header(http::header::CONTENT_TYPE, "application/json");
                bytes
            }
            Body::None => Vec::new(),
        };
        let request = builder
            .body(http_body_util::Full::new(bytes::Bytes::from(payload)))
            .map_err(|_| ClientError::Protocol("the request could not be built"))?;
        let response = tokio::time::timeout(limit, sender.send_request(request))
            .await
            .map_err(|_| ClientError::Unavailable("the daemon did not answer in time"))?
            .map_err(|_| ClientError::Unavailable("the daemon closed the connection"))?;
        let (parts, mut incoming) = response.into_parts();
        if !parts.status.is_success() {
            let limited = http_body_util::Limited::new(incoming, MAX_RESPONSE_BYTES);
            let collected = http_body_util::BodyExt::collect(limited)
                .await
                .map_err(|_| {
                    ClientError::Protocol("the daemon response was too large or cut short")
                })?
                .to_bytes();
            driver.abort();
            return Err(api_error(parts.status.as_u16(), &collected));
        }
        let mut seen = 0_usize;
        let outcome = async {
            while let Some(frame) = http_body_util::BodyExt::frame(&mut incoming).await {
                let frame = frame.map_err(|_| {
                    ClientError::Protocol("the daemon response was too large or cut short")
                })?;
                if let Some(data) = frame.data_ref() {
                    seen = seen.saturating_add(data.len());
                    if seen > MAX_RESPONSE_BYTES {
                        return Err(ClientError::Protocol(
                            "the daemon response was too large or cut short",
                        ));
                    }
                    on_chunk(data)?;
                }
            }
            Ok(())
        };
        let result = tokio::time::timeout(limit, outcome)
            .await
            .map_err(|_| ClientError::Unavailable("the daemon did not answer in time"))?;
        driver.abort();
        result
    }
}

pub(crate) fn api_error(status: u16, body: &[u8]) -> ClientError {
    #[derive(Deserialize)]
    struct Wire {
        code: String,
        message: String,
        #[serde(default)]
        hint: Option<String>,
        #[serde(default)]
        cloud_code: Option<String>,
    }
    match serde_json::from_slice::<Wire>(body) {
        Ok(wire)
            if (wire.code.starts_with("AS-API-") || wire.code.starts_with("AS-MODEL-"))
                && wire.message.len() <= 256 =>
        {
            ClientError::Api {
                status,
                code: wire.code,
                message: wire.message,
                hint: wire.hint,
                cloud_code: wire.cloud_code.filter(|code| {
                    code.len() <= 32 && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                }),
            }
        }
        _ => ClientError::Protocol("the daemon returned an error that did not match the API"),
    }
}

pub(crate) fn to_body<T: Serialize>(value: &T) -> Result<Body, ClientError> {
    serde_json::to_vec(value)
        .map(Body::Json)
        .map_err(|_| ClientError::Protocol("the request could not be encoded"))
}

fn media_type(headers: &http::HeaderMap) -> String {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map_or_else(String::new, |value| value.trim().to_ascii_lowercase())
}

fn page_path(base: &str, query: &SearchQuery, with_q: bool) -> String {
    let mut pairs: Vec<(&str, String)> = Vec::new();
    if with_q && !query.q.is_empty() {
        pairs.push(("q", query.q.clone()));
    }
    if let Some(from) = query.from {
        pairs.push(("from", from.to_string()));
    }
    if let Some(to) = query.to {
        pairs.push(("to", to.to_string()));
    }
    if let Some(app) = &query.app {
        pairs.push(("app", app.clone()));
    }
    pairs.push(("limit", query.limit.to_string()));
    if let Some(cursor) = &query.cursor {
        pairs.push(("cursor", cursor.clone()));
    }
    if let Some(mode) = &query.mode {
        pairs.push(("mode", mode.clone()));
    }
    if let Some(sources) = &query.sources {
        pairs.push(("sources", sources.clone()));
    }
    if let Some(speaker) = query.speaker {
        pairs.push(("speaker", speaker.to_string()));
    }
    let encoded: Vec<String> =
        pairs.into_iter().map(|(key, value)| format!("{key}={}", percent_encode(&value))).collect();
    format!("{base}?{}", encoded.join("&"))
}

/// RFC 3986 unreserved characters pass; every other byte is `%XX`.
pub(crate) fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    out
}

/// Connects to the daemon's local endpoint through the platform transport.
pub(crate) async fn connect(
    socket: &std::path::Path,
) -> Result<aftersight_platform::IpcStream, ClientError> {
    let (Some(dir), Some(name)) =
        (socket.parent(), socket.file_name().and_then(std::ffi::OsStr::to_str))
    else {
        return Err(ClientError::Unavailable("the daemon socket is not available"));
    };
    aftersight_platform::ipc(dir).connect(name).await.map_err(|err| match err {
        aftersight_platform::IpcError::Io(io)
            if io.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            ClientError::Denied
        }
        // A fake or foreign server (Windows pipe checks): say why the token
        // was withheld instead of "not available".
        aftersight_platform::IpcError::Unsafe(why) => ClientError::Unavailable(why),
        _ => ClientError::Unavailable("the daemon socket is not available"),
    })
}

#[cfg(test)]
mod tests {
    use super::{page_path, percent_encode, LocalClient, SearchQuery};

    #[test]
    fn queries_are_percent_encoded_and_debug_hides_the_bearer() {
        assert_eq!(percent_encode("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
        let query = SearchQuery {
            q: "x y".to_owned(),
            from: Some(1),
            to: None,
            app: Some("com.example".to_owned()),
            limit: 20,
            cursor: None,
            mode: None,
            sources: None,
            speaker: None,
        };
        assert_eq!(
            page_path("/v1/search", &query, true),
            "/v1/search?q=x%20y&from=1&app=com.example&limit=20"
        );
        assert_eq!(
            page_path("/v1/timeline", &query, false),
            "/v1/timeline?from=1&app=com.example&limit=20"
        );
        let client = LocalClient::new("/tmp/x.sock").with_token("as_admin_1_SECRET".to_owned());
        assert!(!format!("{client:?}").contains("SECRET"));
    }
}
