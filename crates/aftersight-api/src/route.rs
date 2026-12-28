//! One table of route scope, timeout, and audit requirements.

use std::time::Duration;

use http::Method;

use crate::scope::Scope;

/// How long a request may run.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A cloud provider's key check or model list (its read timeout is 60 s).
pub const CLOUD_CHECK_TIMEOUT: Duration = Duration::from_secs(75);
/// A test capture: grab, accessibility, OCR, scrub, encrypt, and store.
pub const TEST_CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);
/// An audio permission prompt waits for the user's answer.
pub const AUDIO_PERMISSION_TIMEOUT: Duration = Duration::from_secs(90);
/// The update manifest through the egress broker.
pub const UPDATE_MANIFEST_TIMEOUT: Duration = Duration::from_secs(60);
/// An update package through the egress broker (the broker's own total for
/// `update_check` is 15 minutes).
pub const UPDATE_PACKAGE_TIMEOUT: Duration = Duration::from_mins(15);
/// An audio stream: a 30 s chunk at most 4 MiB, read by a player.
pub const AUDIO_STREAM_TIMEOUT: Duration = Duration::from_secs(60);
/// Search is shorter than the general request timeout.
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum JSON body.
pub const BODY_LIMIT: usize = 64 * 1024;
/// In-flight requests across both listeners.
pub const CONCURRENCY_LIMIT: usize = 32;
/// Sustained requests per token.
pub const RATE_PER_SECOND: u32 = 20;
/// Burst per token.
pub const RATE_BURST: u32 = 40;
/// How long the server waits for the request headers.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Which handler a matched route uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteId {
    /// `GET /v1/ping`.
    Ping,
    /// `GET /v1/health`.
    Health,
    /// `GET /v1/search`.
    Search,
    /// `GET /v1/timeline`.
    Timeline,
    /// `GET /v1/frames/{id}`.
    Frame,
    /// `GET /v1/frames/{id}/image`.
    FrameImage,
    /// `GET /v1/frames/{id}/boxes`.
    FrameBoxes,
    /// `GET /v1/apps`.
    Apps,
    /// `GET /v1/events`.
    Events,
    /// `POST /v1/capture/pause`.
    Pause,
    /// `POST /v1/capture/resume`.
    Resume,
    /// `POST /v1/index/rebuild`.
    Reindex,
    /// `POST /v1/forget`.
    Forget,
    /// `GET /v1/tokens`.
    ListTokens,
    /// `POST /v1/tokens`.
    CreateToken,
    /// `DELETE /v1/tokens/{id}`.
    DeleteToken,
    /// `GET /v1/settings`.
    ReadSettings,
    /// `PATCH /v1/settings`.
    UpdateSettings,
    /// `GET /v1/openapi.json`.
    OpenApi,
    /// `POST /v1/session`.
    Session,
    /// `GET /v1/doctor`.
    Doctor,
    /// `POST /v1/export`.
    Export,
    /// `POST /v1/mcp/search`.
    McpSearch,
    /// `POST /v1/mcp/frame-text`.
    McpFrameText,
    /// `POST /v1/mcp/recent-activity`.
    McpRecentActivity,
    /// `POST /v1/mcp/apps`.
    McpApps,
    /// `POST /v1/mcp/transcripts`.
    McpTranscripts,
    /// `POST /v1/mcp/meetings`.
    McpMeetings,
    /// `POST /v1/mcp/meetings/transcript`.
    McpMeetingTranscript,
    /// `GET /v1/permissions`.
    Permissions,
    /// `POST /v1/permissions/request`.
    RequestPermission,
    /// `POST /v1/capture/test`.
    TestCapture,
    /// `GET /v1/storage`
    Storage,
    /// `POST /v1/data/delete-all`
    DeleteAllData,
    /// `GET /v1/audio`.
    AudioStatus,
    /// `GET /v1/audio/jurisdictions`.
    AudioJurisdictions,
    /// `POST /v1/audio/consent`.
    AudioConsent,
    /// `GET /v1/audio/permissions`.
    AudioPermissions,
    /// `POST /v1/audio/permissions/request`.
    AudioRequestPermission,
    /// `POST /v1/audio/models/install`.
    AudioInstallModels,
    /// `POST /v1/audio/enable`.
    AudioEnable,
    /// `POST /v1/audio/disable`.
    AudioDisable,
    /// `POST /v1/audio/mode`.
    AudioMode,
    /// `POST /v1/audio/jurisdiction`.
    AudioJurisdiction,
    /// `POST /v1/audio/meeting-notice`.
    AudioMeetingNotice,
    /// `POST /v1/audio/mute`.
    AudioMute,
    /// `POST /v1/audio/preview`.
    AudioPreview,
    /// `GET /v1/audio/consents`.
    AudioConsents,
    /// `POST /v1/meetings/current/decision`.
    MeetingDecision,
    /// `GET /v1/meetings`.
    Meetings,
    /// `GET /v1/meetings/{id}`.
    Meeting,
    /// `GET /v1/transcripts/search`.
    TranscriptSearch,
    /// `GET /v1/audio/chunks/{id}/stream`.
    AudioStream,
    /// `POST /v1/meetings/{id}/forget`.
    ForgetMeeting,
    /// `POST /v1/meetings/start`.
    StartMeeting,
    /// `POST /v1/meetings/stop`.
    StopMeeting,
    /// `PATCH /v1/speakers/{id}`.
    RenameSpeaker,
    /// `POST /v1/speakers/merge`.
    MergeSpeakers,
    /// `DELETE /v1/speakers/{id}`.
    DeleteSpeaker,
    /// `GET /v1/speakers`.
    ListSpeakers,
    /// `POST /v1/chat/sessions`.
    CreateChatSession,
    /// `GET /v1/chat/sessions`.
    ListChatSessions,
    /// `DELETE /v1/chat/sessions`.
    DeleteChatHistory,
    /// `GET /v1/chat/sessions/{id}`.
    ChatSession,
    /// `DELETE /v1/chat/sessions/{id}`.
    DeleteChatSession,
    /// `POST /v1/chat/sessions/{id}/messages`.
    AskChat,
    /// `GET /v1/models`.
    Models,
    /// `POST /v1/models/verify`.
    VerifyModels,
    /// `POST /v1/models/{id}/install`.
    InstallModel,
    /// `DELETE /v1/models/{id}`.
    DeleteModel,
    /// `GET /v1/llm/models`.
    LlmModels,
    /// `PUT /v1/llm/model`.
    SelectLlmModel,
    /// `POST /v1/update/manifest`.
    UpdateManifest,
    /// `POST /v1/update/package`.
    UpdatePackage,
    /// `GET /v1/egress/status`.
    EgressStatus,
    /// `POST /v1/egress/offline`.
    EgressOffline,
    /// `POST /v1/egress/panic-stop`.
    EgressPanicStop,
    /// `GET /v1/egress/ledger`.
    EgressLedger,
    /// `GET /v1/previews`.
    ListPreviews,
    /// `GET /v1/previews/{id}`.
    GetPreview,
    /// `POST /v1/previews/{id}/trim`.
    TrimPreview,
    /// `POST /v1/previews/{id}/approve`.
    ApprovePreview,
    /// `POST /v1/previews/{id}/cancel`.
    CancelPreview,
    /// `GET /v1/cloud/grants`.
    ListGrants,
    /// `POST /v1/cloud/grants`.
    CreateGrant,
    /// `DELETE /v1/cloud/grants/{id}`.
    RevokeGrant,
    /// `GET /v1/cloud/budget`.
    CloudBudget,
    /// `GET /v1/cloud/providers`.
    ListCloudProviders,
    /// `POST /v1/cloud/providers`.
    CreateCloudProvider,
    /// `DELETE /v1/cloud/providers/{id}`.
    DeleteCloudProvider,
    /// `PUT /v1/cloud/providers/{id}/key`.
    SetCloudProviderKey,
    /// `GET /v1/cloud/providers/{id}/models`.
    CloudProviderModels,
    /// `PUT /v1/cloud/providers/{id}/model`.
    SetCloudProviderModel,
    /// `POST /v1/meetings/current/cloud-stt`.
    MeetingCloudStt,
}

impl RouteId {
    /// The routes `aftersight mcp` calls. They accept only a read-scoped token,
    /// so the process that serves an AI client never holds a bearer that can
    /// change anything, and each handler writes its own `mcp.*` audit row.
    #[must_use]
    pub const fn is_mcp(self) -> bool {
        matches!(
            self,
            Self::McpSearch
                | Self::McpFrameText
                | Self::McpRecentActivity
                | Self::McpApps
                | Self::McpTranscripts
                | Self::McpMeetings
                | Self::McpMeetingTranscript
        )
    }
}

/// Scope, timeout, and audit action for one route.
pub struct RouteSpec {
    /// Handler id.
    pub id: RouteId,
    /// HTTP method.
    pub method: &'static Method,
    /// Axum path, including `{id}` where the route has one.
    pub path: &'static str,
    /// `None` only for [`RouteId::Ping`]. The middleware enforces this one
    /// scope. [`Self::required_scopes`] is the list the contract publishes.
    pub scope: Option<Scope>,
    /// Request deadline.
    pub timeout: Duration,
    /// Audit action. `None` when the route is not audited.
    pub audit: Option<&'static str>,
}

/// Every route the server registers. Scope checks read this table.
pub const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        id: RouteId::Ping,
        method: &Method::GET,
        path: "/v1/ping",
        scope: None,
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Health,
        method: &Method::GET,
        path: "/v1/health",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Search,
        method: &Method::GET,
        path: "/v1/search",
        scope: Some(Scope::Read),
        timeout: SEARCH_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Timeline,
        method: &Method::GET,
        path: "/v1/timeline",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Frame,
        method: &Method::GET,
        path: "/v1/frames/{id}",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::FrameImage,
        method: &Method::GET,
        path: "/v1/frames/{id}/image",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: Some("frames.image"),
    },
    RouteSpec {
        id: RouteId::FrameBoxes,
        method: &Method::GET,
        path: "/v1/frames/{id}/boxes",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Apps,
        method: &Method::GET,
        path: "/v1/apps",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Events,
        method: &Method::GET,
        path: "/v1/events",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Pause,
        method: &Method::POST,
        path: "/v1/capture/pause",
        scope: Some(Scope::Control),
        timeout: REQUEST_TIMEOUT,
        audit: Some("capture.pause"),
    },
    RouteSpec {
        id: RouteId::Resume,
        method: &Method::POST,
        path: "/v1/capture/resume",
        scope: Some(Scope::Control),
        timeout: REQUEST_TIMEOUT,
        audit: Some("capture.resume"),
    },
    RouteSpec {
        id: RouteId::Reindex,
        method: &Method::POST,
        path: "/v1/index/rebuild",
        scope: Some(Scope::Control),
        timeout: REQUEST_TIMEOUT,
        audit: Some("index.rebuild"),
    },
    RouteSpec {
        id: RouteId::Forget,
        method: &Method::POST,
        path: "/v1/forget",
        scope: Some(Scope::Control),
        timeout: REQUEST_TIMEOUT,
        audit: Some("forget"),
    },
    RouteSpec {
        id: RouteId::ListTokens,
        method: &Method::GET,
        path: "/v1/tokens",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("tokens.list"),
    },
    RouteSpec {
        id: RouteId::CreateToken,
        method: &Method::POST,
        path: "/v1/tokens",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("tokens.create"),
    },
    RouteSpec {
        id: RouteId::DeleteToken,
        method: &Method::DELETE,
        path: "/v1/tokens/{id}",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("tokens.delete"),
    },
    RouteSpec {
        id: RouteId::ReadSettings,
        method: &Method::GET,
        path: "/v1/settings",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("settings.read"),
    },
    RouteSpec {
        id: RouteId::UpdateSettings,
        method: &Method::PATCH,
        path: "/v1/settings",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("settings.update"),
    },
    RouteSpec {
        id: RouteId::OpenApi,
        method: &Method::GET,
        path: "/v1/openapi.json",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Session,
        method: &Method::POST,
        path: "/v1/session",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("session.issue"),
    },
    RouteSpec {
        id: RouteId::Doctor,
        method: &Method::GET,
        path: "/v1/doctor",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("doctor"),
    },
    // The handler writes the `export` audit row itself, so the row can carry the range.
    RouteSpec {
        id: RouteId::Export,
        method: &Method::POST,
        path: "/v1/export",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    }, // MCP routes: read scope exactly, and the handler audits with the args hash.
    RouteSpec {
        id: RouteId::McpSearch,
        method: &Method::POST,
        path: "/v1/mcp/search",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::McpFrameText,
        method: &Method::POST,
        path: "/v1/mcp/frame-text",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::McpRecentActivity,
        method: &Method::POST,
        path: "/v1/mcp/recent-activity",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::McpApps,
        method: &Method::POST,
        path: "/v1/mcp/apps",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    // Audio MCP routes stay `read` at the middleware so a read token reaches
    // the handler, which refuses it (403, no transcript) and still writes the
    // audit row. `read_audio` is what the document requires.
    RouteSpec {
        id: RouteId::McpTranscripts,
        method: &Method::POST,
        path: "/v1/mcp/transcripts",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::McpMeetings,
        method: &Method::POST,
        path: "/v1/mcp/meetings",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::McpMeetingTranscript,
        method: &Method::POST,
        path: "/v1/mcp/meetings/transcript",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Permissions,
        method: &Method::GET,
        path: "/v1/permissions",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::RequestPermission,
        method: &Method::POST,
        path: "/v1/permissions/request",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("permissions.request"),
    },
    RouteSpec {
        id: RouteId::TestCapture,
        method: &Method::POST,
        path: "/v1/capture/test",
        scope: Some(Scope::Admin),
        timeout: TEST_CAPTURE_TIMEOUT,
        audit: Some("capture.test"),
    },
    RouteSpec {
        id: RouteId::Storage,
        method: &Method::GET,
        path: "/v1/storage",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::DeleteAllData,
        method: &Method::POST,
        path: "/v1/data/delete-all",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        // The handler writes `data.delete_all` itself, before the erase:
        // afterwards there is no log to write to.
        audit: None,
    },
    // Audio consent and controls (Prompt 12). State changes are audited by
    // their handler (or the audio runtime), with the new value as target.
    RouteSpec {
        id: RouteId::AudioStatus,
        method: &Method::GET,
        path: "/v1/audio",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioJurisdictions,
        method: &Method::GET,
        path: "/v1/audio/jurisdictions",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioConsent,
        method: &Method::POST,
        path: "/v1/audio/consent",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioPermissions,
        method: &Method::GET,
        path: "/v1/audio/permissions",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioRequestPermission,
        method: &Method::POST,
        path: "/v1/audio/permissions/request",
        scope: Some(Scope::Admin),
        timeout: AUDIO_PERMISSION_TIMEOUT,
        audit: Some("audio.permission_request"),
    },
    RouteSpec {
        id: RouteId::AudioInstallModels,
        method: &Method::POST,
        path: "/v1/audio/models/install",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("audio.models_install"),
    },
    RouteSpec {
        id: RouteId::AudioEnable,
        method: &Method::POST,
        path: "/v1/audio/enable",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioDisable,
        method: &Method::POST,
        path: "/v1/audio/disable",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioMode,
        method: &Method::POST,
        path: "/v1/audio/mode",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioJurisdiction,
        method: &Method::POST,
        path: "/v1/audio/jurisdiction",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioMeetingNotice,
        method: &Method::POST,
        path: "/v1/audio/meeting-notice",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioMute,
        method: &Method::POST,
        path: "/v1/audio/mute",
        scope: Some(Scope::Control),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioPreview,
        method: &Method::POST,
        path: "/v1/audio/preview",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioConsents,
        method: &Method::GET,
        path: "/v1/audio/consents",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::MeetingDecision,
        method: &Method::POST,
        path: "/v1/meetings/current/decision",
        scope: Some(Scope::Control),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Meetings,
        method: &Method::GET,
        path: "/v1/meetings",
        scope: Some(Scope::ReadAudio),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Meeting,
        method: &Method::GET,
        path: "/v1/meetings/{id}",
        scope: Some(Scope::ReadAudio),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::TranscriptSearch,
        method: &Method::GET,
        path: "/v1/transcripts/search",
        scope: Some(Scope::ReadAudio),
        timeout: SEARCH_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::AudioStream,
        method: &Method::GET,
        path: "/v1/audio/chunks/{id}/stream",
        scope: Some(Scope::ReadAudio),
        timeout: AUDIO_STREAM_TIMEOUT,
        audit: Some("audio.stream"),
    },
    RouteSpec {
        id: RouteId::ForgetMeeting,
        method: &Method::POST,
        path: "/v1/meetings/{id}/forget",
        scope: Some(Scope::Control),
        timeout: REQUEST_TIMEOUT,
        audit: Some("meetings.forget"),
    },
    RouteSpec {
        id: RouteId::StartMeeting,
        method: &Method::POST,
        path: "/v1/meetings/start",
        scope: Some(Scope::Control),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::StopMeeting,
        method: &Method::POST,
        path: "/v1/meetings/stop",
        scope: Some(Scope::Control),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::RenameSpeaker,
        method: &Method::PATCH,
        path: "/v1/speakers/{id}",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("speakers.rename"),
    },
    RouteSpec {
        id: RouteId::MergeSpeakers,
        method: &Method::POST,
        path: "/v1/speakers/merge",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("speakers.merge"),
    },
    RouteSpec {
        id: RouteId::DeleteSpeaker,
        method: &Method::DELETE,
        path: "/v1/speakers/{id}",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("speakers.delete"),
    },
    RouteSpec {
        id: RouteId::ListSpeakers,
        method: &Method::GET,
        path: "/v1/speakers",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    // Chat (Prompt 21). Retrieval also needs `read` (screen) or
    // `read_audio` (transcripts); the ask handler audits each question.
    RouteSpec {
        id: RouteId::CreateChatSession,
        method: &Method::POST,
        path: "/v1/chat/sessions",
        scope: Some(Scope::Chat),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::ListChatSessions,
        method: &Method::GET,
        path: "/v1/chat/sessions",
        scope: Some(Scope::Chat),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::DeleteChatHistory,
        method: &Method::DELETE,
        path: "/v1/chat/sessions",
        scope: Some(Scope::Chat),
        timeout: REQUEST_TIMEOUT,
        audit: Some("chat.delete_all"),
    },
    RouteSpec {
        id: RouteId::ChatSession,
        method: &Method::GET,
        path: "/v1/chat/sessions/{id}",
        scope: Some(Scope::Chat),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::DeleteChatSession,
        method: &Method::DELETE,
        path: "/v1/chat/sessions/{id}",
        scope: Some(Scope::Chat),
        timeout: REQUEST_TIMEOUT,
        audit: Some("chat.delete"),
    },
    // The deadline covers the checks before the stream starts; the answer
    // itself is bounded by the engine (60 s).
    RouteSpec {
        id: RouteId::AskChat,
        method: &Method::POST,
        path: "/v1/chat/sessions/{id}/messages",
        scope: Some(Scope::Chat),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::Models,
        method: &Method::GET,
        path: "/v1/models",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::VerifyModels,
        method: &Method::POST,
        path: "/v1/models/verify",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("models.verify"),
    },
    RouteSpec {
        id: RouteId::InstallModel,
        method: &Method::POST,
        path: "/v1/models/{id}/install",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("models.install"),
    },
    RouteSpec {
        id: RouteId::DeleteModel,
        method: &Method::DELETE,
        path: "/v1/models/{id}",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("models.remove"),
    },
    RouteSpec {
        id: RouteId::LlmModels,
        method: &Method::GET,
        path: "/v1/llm/models",
        scope: Some(Scope::Read),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::SelectLlmModel,
        method: &Method::PUT,
        path: "/v1/llm/model",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("llm.model"),
    },
    RouteSpec {
        id: RouteId::UpdateManifest,
        method: &Method::POST,
        path: "/v1/update/manifest",
        scope: Some(Scope::Admin),
        timeout: UPDATE_MANIFEST_TIMEOUT,
        audit: Some("update.check"),
    },
    RouteSpec {
        id: RouteId::UpdatePackage,
        method: &Method::POST,
        path: "/v1/update/package",
        scope: Some(Scope::Admin),
        timeout: UPDATE_PACKAGE_TIMEOUT,
        audit: Some("update.download"),
    },
    RouteSpec {
        id: RouteId::EgressStatus,
        method: &Method::GET,
        path: "/v1/egress/status",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::EgressOffline,
        method: &Method::POST,
        path: "/v1/egress/offline",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("egress.offline"),
    },
    RouteSpec {
        id: RouteId::EgressPanicStop,
        method: &Method::POST,
        path: "/v1/egress/panic-stop",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("egress.panic_stop"),
    },
    RouteSpec {
        id: RouteId::EgressLedger,
        method: &Method::GET,
        path: "/v1/egress/ledger",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::ListPreviews,
        method: &Method::GET,
        path: "/v1/previews",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::GetPreview,
        method: &Method::GET,
        path: "/v1/previews/{id}",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::TrimPreview,
        method: &Method::POST,
        path: "/v1/previews/{id}/trim",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::ApprovePreview,
        method: &Method::POST,
        path: "/v1/previews/{id}/approve",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("preview.approve"),
    },
    RouteSpec {
        id: RouteId::CancelPreview,
        method: &Method::POST,
        path: "/v1/previews/{id}/cancel",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("preview.cancel"),
    },
    RouteSpec {
        id: RouteId::ListGrants,
        method: &Method::GET,
        path: "/v1/cloud/grants",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::CreateGrant,
        method: &Method::POST,
        path: "/v1/cloud/grants",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("grant.create"),
    },
    RouteSpec {
        id: RouteId::RevokeGrant,
        method: &Method::DELETE,
        path: "/v1/cloud/grants/{id}",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("grant.revoke"),
    },
    RouteSpec {
        id: RouteId::CloudBudget,
        method: &Method::GET,
        path: "/v1/cloud/budget",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    // Cloud chat providers (P2-13). The key and model-list calls reach the
    // provider through the egress broker.
    RouteSpec {
        id: RouteId::ListCloudProviders,
        method: &Method::GET,
        path: "/v1/cloud/providers",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::CreateCloudProvider,
        method: &Method::POST,
        path: "/v1/cloud/providers",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("cloud.provider_create"),
    },
    RouteSpec {
        id: RouteId::DeleteCloudProvider,
        method: &Method::DELETE,
        path: "/v1/cloud/providers/{id}",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("cloud.provider_delete"),
    },
    RouteSpec {
        id: RouteId::SetCloudProviderKey,
        method: &Method::PUT,
        path: "/v1/cloud/providers/{id}/key",
        scope: Some(Scope::Admin),
        timeout: CLOUD_CHECK_TIMEOUT,
        audit: Some("cloud.provider_key"),
    },
    RouteSpec {
        id: RouteId::CloudProviderModels,
        method: &Method::GET,
        path: "/v1/cloud/providers/{id}/models",
        scope: Some(Scope::Admin),
        timeout: CLOUD_CHECK_TIMEOUT,
        audit: None,
    },
    RouteSpec {
        id: RouteId::SetCloudProviderModel,
        method: &Method::PUT,
        path: "/v1/cloud/providers/{id}/model",
        scope: Some(Scope::Admin),
        timeout: CLOUD_CHECK_TIMEOUT,
        audit: Some("cloud.provider_model"),
    },
    RouteSpec {
        id: RouteId::MeetingCloudStt,
        method: &Method::POST,
        path: "/v1/meetings/current/cloud-stt",
        scope: Some(Scope::Admin),
        timeout: REQUEST_TIMEOUT,
        audit: Some("meeting.cloud_stt"),
    },
];

impl RouteSpec {
    /// Scopes listed in `x-aftersight-scope`. An array, because search and chat
    /// answers depend on more than the scope the middleware requires.
    ///
    /// Search stays callable with `read`. `read_audio` is listed because naming
    /// `sources=audio` changes the answer only for a token that holds it. A
    /// token without it still gets the screen search (ADR 0026).
    #[must_use]
    pub fn required_scopes(&self) -> Vec<&'static str> {
        match self.id {
            RouteId::Ping => vec!["none"],
            RouteId::Search => vec!["read", "read_audio"],
            RouteId::AskChat => vec!["chat", "read", "read_audio"],
            RouteId::McpTranscripts | RouteId::McpMeetings | RouteId::McpMeetingTranscript => {
                vec!["read_audio"]
            }
            _ => vec![self.scope.map_or("none", Scope::as_str)],
        }
    }
}

/// The route Axum matched, if it is one of [`ROUTES`].
#[must_use]
pub fn find_route(method: &Method, path: &str) -> Option<&'static RouteSpec> {
    ROUTES.iter().find(|spec| spec.method == method && spec.path == path)
}

#[cfg(test)]
mod tests {
    use super::{find_route, ROUTES};
    use crate::scope::Scope;
    use http::Method;

    #[test]
    fn ping_is_the_only_unauthenticated_route() {
        let public: Vec<_> = ROUTES.iter().filter(|spec| spec.scope.is_none()).collect();
        assert_eq!(public.len(), 1);
        assert_eq!(public[0].path, "/v1/ping");
        assert!(ROUTES.iter().any(|spec| spec.audit == Some("frames.image")));
        assert!(ROUTES.iter().any(|spec| spec.scope == Some(Scope::Control)));
        assert_eq!(
            find_route(&Method::POST, "/v1/capture/pause").map(|spec| spec.audit),
            Some(Some("capture.pause"))
        );
    }
}
