//! Authenticated local API: Unix socket, optional loopback TCP, routes, and `OpenAPI`.
//!
//! # Purpose
//!
//! Serve search and control to the CLI, the MCP server, and the desktop app. Every
//! request presents a scoped bearer token except `GET /v1/ping`. Captured content
//! is returned as data.
//!
//! # Invariants
//!
//! - The default listener is a Unix domain socket at `runtime_dir/aftersight.sock`
//!   (`api.sock` on Linux),
//!   created mode `0600` under a mode `0700` directory. The peer uid must match
//!   this process.
//! - Optional TCP binds to `127.0.0.1` only. A `Host` other than `127.0.0.1:<port>`
//!   or `localhost:<port>` is rejected. There is no bind setting for `0.0.0.0` or `::`.
//! - Tokens are stored as HMAC-SHA256. The comparison is constant-time. Scopes are
//!   declared in one route table.
//! - Control, admin, and frame-image requests append an HMAC-chained audit row.
//! - Error JSON is `{code, message}` with a fixed message.
//!
//! # Must never
//!
//! - Accept an unauthenticated data request, or bind an address that is not local.
//! - Log tokens, window titles, URLs, or captured text.
//! - Send permissive CORS headers, or put a path, SQL, or captured text in an error.
//! - Return captured content without labeling it as untrusted data.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

mod audio_routes;
mod chat_routes;
mod client;
mod client_calls;
mod cloud_provider_routes;
mod cloud_routes;
mod control;
mod data;
mod egress_routes;
mod error;
mod events;
mod handlers;
mod http_util;
mod listen;
mod mcp_routes;
mod mcp_wire;
mod meeting_cloud_routes;
mod meeting_routes;
mod middleware;
mod model_routes;
mod onboarding;
mod openapi;
mod ops_routes;
mod read_routes;
mod route;
mod scope;
mod session;
mod settings_handle;
mod start_failure;
mod state;
mod token;
mod unlock;
mod update_routes;
mod wire;
mod write_routes;

/// The settings document `GET /v1/settings` returns, and the shortcut rule the
/// daemon applies, for clients of this API.
pub use aftersight_config::{
    valid_jurisdiction, valid_shortcut, AudioDevices, AudioMode, MeetingNoticeLevel, ScrubLevel,
    Settings, DEFAULT_EXCLUDED_BUNDLE_IDS, DEFAULT_MCP_EXCLUDED_BUNDLE_IDS,
    DEFAULT_MUTE_AUDIO_SHORTCUT, DEFAULT_PAUSE_SHORTCUT,
};
/// NFKC plus hidden-character stripping, the same pass the chat engine uses
/// before it wraps captured text.
pub use aftersight_llm::ask::normalize as normalize_captured;
pub use aftersight_platform::{
    secure_perms, ExposeSecret, PermError, PermReport, SecretString, SecurePerms,
};
pub use audio_routes::{
    recording_possible, AudioConsentRequest, AudioConsentWindow, AudioControls, AudioGrants,
    AudioModeRequest, AudioPermissionKind, AudioPermissionRequest, AudioPlatform, AudioPreviewBody,
    AudioRuntime, AudioStatus, ConsentAckBody, ConsentAckList, CurrentMeeting, JurisdictionEntry,
    JurisdictionList, JurisdictionRequest, MeetingDecision, MeetingDecisionRequest,
    MeetingDecisionResult, MeetingNoticeRequest, MicGrant, ModelsState, MuteRequest, MuteState,
    SystemAudioGrant, CONSENT_MESSAGE, CONSENT_WINDOW_MS, MAX_MUTE_MINUTES,
};
pub use chat_routes::{
    ChatAnsweredBy, ChatAskRequest, ChatBackend, ChatCitationRef, ChatDoneEvent, ChatErrorEvent,
    ChatHistoryDeleted, ChatMessage, ChatSessionCreate, ChatSessionCreated, ChatSessionDeleted,
    ChatSessionDetail, ChatSessionList, ChatSessionSummary, ChatStreamEvent, ChatTokenEvent,
    CHAT_AUDIT_ACTION, CHAT_BODY_LIMIT, CHAT_QUESTIONS_PER_MINUTE,
};
pub use client::{
    create_token_local, default_socket_path, ClientError, FrameMeta, LocalClient, SearchHit,
    SearchQuery, TokenSummary, CLIENT_TIMEOUT, MAX_RESPONSE_BYTES,
};
pub use client_calls::AskEvent;
pub use cloud_provider_routes::{
    provider_message as cloud_error_message, CloudKeySet, CloudKeyStored, CloudModelList,
    CloudModelSet, CloudProviderCreate, CloudProviderDeleted, CloudProviderError,
    CloudProviderKindInfo, CloudProviderList, CloudProviderView, CloudProviders,
};
pub use cloud_routes::{
    CloudApprovalError, CloudApprovals, CloudBudget, GrantCreateRequest, GrantList, GrantRevoked,
    GrantView, PreviewApproveRequest, PreviewDecided, PreviewItemView, PreviewList,
    PreviewTrimRequest, PreviewView, MAX_GRANT_MS, MAX_REMOVED_ITEMS,
};
pub use control::{CaptureControl, PauseGate, PauseStatus, MAX_PAUSE_MINUTES};
pub use data::{
    measure as measure_storage, DataEraser, DeleteAllRequest, DeletedAll, EraseError, Storage,
    DELETE_ALL_PHRASE,
};
pub use egress_routes::{
    EgressControl, EgressControlError, EgressLedgerEntry, EgressLedgerList, EgressOfflineRequest,
    EgressState,
};
pub use error::{ErrorBody, ErrorCode, ErrorHint};
pub use events::LiveEvent;
pub use listen::{current_uid, serve, ApiConfig, RunningApi, SOCKET_NAME};
pub use mcp_routes::audit_action as mcp_audit_action;
pub use mcp_wire::{
    McpActivity, McpActivityRequest, McpAppActivity, McpAppEntry, McpApps, McpAppsRequest,
    McpFrameText, McpFrameTextRequest, McpHit, McpMeeting, McpMeetingTranscript,
    McpMeetingTranscriptRequest, McpMeetings, McpMeetingsRequest, McpSearchRequest,
    McpSearchResult, McpTitle, McpTranscriptHit, McpTranscriptSearch, McpTranscriptSearchRequest,
    McpTurn, McpWindow, MCP_DEFAULT_LIMIT, MCP_DEFAULT_TRANSCRIPT_CHARS, MCP_DEFAULT_WINDOW_MS,
    MCP_MAX_APP, MCP_MAX_APPS, MCP_MAX_LIMIT, MCP_MAX_MINUTES, MCP_MAX_QUERY, MCP_MAX_SPEAKER,
    MCP_MAX_TEXT_BYTES, MCP_MAX_TITLES, MCP_MAX_TRANSCRIPT_CHARS, MCP_MAX_WINDOW_MS,
};
pub use meeting_cloud_routes::{
    cloud_consent_message, cloud_stt_warning, CloudSttProviderInfo, MeetingCloudStt,
    MeetingCloudSttControl, MeetingCloudSttError, MeetingCloudSttRequest,
};
pub use meeting_routes::{
    ForgetMeetingRequest, Meeting, MeetingDetailBody, MeetingList, MeetingOverride, SpeakerCard,
    SpeakerDeleted, SpeakerList, SpeakerMerge, SpeakerRef, SpeakerRename, SpeakerRenamed,
    SpeakersMerged, TranscriptHitBody, TranscriptSearchPage, Turn, MAX_SPEAKER_LABEL,
};
pub use middleware::{require_loopback, Caller, Transport};
pub use model_routes::{
    CatalogError, CatalogFuture, InstallTick, LlmCard, LlmCatalog, LlmChoice, LlmModel,
    LlmModelList, ModelCard, ModelCatalog, ModelErrorCode, ModelInstallEvent, ModelList,
    ModelRemoved, ModelVerifyReport, VerifiedModel,
};
pub use onboarding::{
    Onboarding, PermissionGrants, PermissionKind, PermissionRequest, TestCapture,
    TestCaptureOutcome, TestCaptureReason,
};
pub use openapi::{
    document as openapi_document, document_bytes as openapi_document_bytes, operation_pointer,
};
pub use route::{
    RouteId, RouteSpec, AUDIO_PERMISSION_TIMEOUT, BODY_LIMIT, CONCURRENCY_LIMIT,
    HEADER_READ_TIMEOUT, RATE_BURST, RATE_PER_SECOND, REQUEST_TIMEOUT, ROUTES, SEARCH_TIMEOUT,
    TEST_CAPTURE_TIMEOUT,
};
pub use scope::{Grant, Scope, ALL_SCOPES, GRANT_MAX_CHARS};
pub use session::{session_secret_name, session_token_name, SessionBearers, CLI_SESSION_SCOPES};
pub use settings_handle::{SettingsHandle, SettingsStoreError};
pub use start_failure::{
    read_start_failure, StartFailure, StartFailureKind, MAX_START_DETAIL, START_FAILURE_FILE,
};
pub use state::{ApiDeps, AppState};
pub use token::{issue_token, mac_matches, parse_token, token_hmac, IssuedToken};
pub use unlock::{
    passphrase_is_set, read_passphrase, send_passphrase, unlock_socket_beside, write_reply,
    UnlockError, UnlockReply, MAX_PASSPHRASE_BYTES, UNLOCK_SOCKET_NAME, UNLOCK_TIMEOUT,
    WRONG_DELAY,
};
pub use update_routes::{
    UpdateFetchError, UpdateManifest, UpdatePackageRequest, UpdateSource,
    MAX_UPDATE_MANIFEST_BYTES, UPDATE_MANIFEST_URL,
};
pub use wire::{
    AppCount, AppList, AudioPatch, CapturePatch, CheckStatus, CreateTokenRequest, CreatedToken,
    DoctorCheck, DoctorCheckId, DoctorReport, ExportRequest, ExportStarted, ForgetLast,
    ForgetRange, ForgetRequest, Forgotten, Frame, FrameBoxes, FrameResponse, GovernorReasonName,
    Health, HealthAudio, HealthAudioDevice, HealthGovernor, HealthIndex, HealthLlm, HealthMetrics,
    HealthPermissions, HealthPipeline, HealthPlatform, HealthReasonName, HealthStateName, McpPatch,
    PauseRequest, PauseState, Ping, PipelineDrops, PipelineSkips, PowerName, PrivacyPatch,
    Reindexed, ResumeRequest, RetentionPatch, Revoked, SearchPage, SearchPatch, SessionClient,
    SessionRequest, SessionToken, SettingsPatch, SttModeName, SttModelName, TextBox, ThermalName,
    TokenList, UiPatch, Untrusted, MAX_APP, MAX_CURSOR, MAX_FORGET_MINUTES, MAX_LIMIT, MAX_QUERY,
    MAX_TOKEN_NAME,
};
