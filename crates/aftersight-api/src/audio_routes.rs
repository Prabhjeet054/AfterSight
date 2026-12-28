//! Audio consent and the user-visible audio controls (Phase 1 Prompt 12,
//! ADR 0021 and ADR 0035).
//!
//! Turning audio on is one ordered flow, and the daemon enforces the order,
//! not only the app:
//!
//! 1. `POST /v1/audio/consent`: the user picked a jurisdiction from
//!    `docs/LEGAL_AUDIO.md` and pressed "I understand" on the current text.
//!    This opens a short consent window. Nothing before it can prompt.
//! 2. `POST /v1/audio/permissions/request`: the Microphone prompt, then the
//!    system-audio prompt. Refused (409) without an open window.
//! 3. `POST /v1/audio/models/install`: the VAD and the chosen speech-to-text
//!    model, verified by SHA-256 (S14). Refused without an open window.
//! 4. `POST /v1/audio/enable`: needs the microphone granted and the models
//!    installed. Writes the `audio_enable` row in `consent_acks`, then the
//!    settings.
//!
//! Every change to `audio.enabled`, the mode, the jurisdiction, the meeting
//! notice level, or consent writes a chained audit row. `always` mode needs
//! its own confirmation (`confirm_always`), checked here and again by
//! settings validation (AS-CONFIG-052).

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use aftersight_config::{
    consent_rule, jurisdiction, jurisdictions, AudioMode, ConsentRule, MeetingNoticeLevel,
    Settings, ALWAYS_MODE_NOTICE_VERSION, AUDIO_NOTICE_VERSION,
};
use aftersight_core::TokenId;
use aftersight_db::ConsentKind;
use axum::body::Body;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::error::{conflict, invalid, unavailable};
use crate::middleware::Caller;
use crate::settings_handle::SettingsStoreError;
use crate::state::AppState;
use crate::write_routes::json_required;

/// What the user can paste into the meeting chat.
pub const CONSENT_MESSAGE: &str = "I'm using a local note-taker that transcribes this call on my \
device. Let me know if you'd prefer I turn it off.";

/// How long "I understand" keeps the permission and model steps open (ms).
pub const CONSENT_WINDOW_MS: i64 = 30 * 60 * 1_000;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A permission audio needs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AudioPermissionKind {
    /// Microphone (`AVCaptureDevice`).
    Microphone,
    /// System audio recording (Core Audio process taps, macOS 14.2+).
    SystemAudio,
}

/// The microphone permission as macOS reports it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MicGrant {
    /// Granted.
    Authorized,
    /// Not asked yet.
    NotDetermined,
    /// Refused by the user.
    Denied,
    /// Blocked by a profile or parental control.
    Restricted,
}

/// System audio. macOS has no way to read this permission without
/// recording; a denial shows up later as silence (Prompt 07).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SystemAudioGrant {
    /// This Mac cannot record system audio (macOS before 14.2). The
    /// microphone still works.
    Unsupported,
    /// The prompt has not been shown by this daemon.
    NotRequested,
    /// The prompt was shown (or the decision was already stored).
    Requested,
}

/// `GET /v1/audio/permissions`. Sampled without prompting.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AudioGrants {
    /// The microphone.
    pub microphone: MicGrant,
    /// System audio.
    pub system_audio: SystemAudioGrant,
}

/// `POST /v1/audio/permissions/request`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AudioPermissionRequest {
    /// Which prompt to show.
    pub kind: AudioPermissionKind,
}

/// One jurisdiction the picker offers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct JurisdictionEntry {
    /// ISO 3166 code, such as `US-CA`.
    #[schema(max_length = 16)]
    pub code: String,
    /// Display name.
    #[schema(max_length = 64)]
    pub name: String,
    /// The rule Aftersight applies (mixed and unclear count as all-party).
    pub rule: ConsentRule,
}

/// `GET /v1/audio/jurisdictions`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct JurisdictionList {
    /// The "Turn on audio" text version `POST /v1/audio/consent` must name.
    pub notice_version: u32,
    /// The `always` confirmation version.
    pub always_mode_version: u32,
    /// The message "Copy consent message" copies.
    #[schema(max_length = 256)]
    pub consent_message: String,
    /// Every row of `docs/LEGAL_AUDIO.md`.
    pub jurisdictions: Vec<JurisdictionEntry>,
}

/// `POST /v1/audio/consent`: "I understand".
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AudioConsentRequest {
    /// A code from `GET /v1/audio/jurisdictions`.
    #[schema(max_length = 16)]
    pub jurisdiction: String,
    /// The mode to turn on.
    pub mode: AudioMode,
    /// Must be true: the user pressed "I understand".
    pub understood: bool,
    /// The text version the user read; must be the current one.
    pub text_version: u32,
    /// Required for `always`: the user confirmed that it can record
    /// conversations they are not part of.
    #[serde(default)]
    pub confirm_always: bool,
}

/// An open consent window.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AudioConsentWindow {
    /// The jurisdiction picked.
    #[schema(max_length = 16)]
    pub jurisdiction: String,
    /// Its rule.
    pub rule: ConsentRule,
    /// The mode to turn on.
    pub mode: AudioMode,
    /// When the window closes, Unix milliseconds.
    pub expires_at: i64,
}

/// Where the audio models are.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelsState {
    /// Not installed (or not checked yet).
    #[default]
    Missing,
    /// Downloading and verifying.
    Installing,
    /// The VAD and the speech-to-text model are installed and verified.
    Ready,
    /// The last install failed; nothing unverified was kept.
    Failed,
}

/// The meeting in progress, as the consent banner needs it. No title.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentMeeting {
    /// Meeting id.
    pub id: i64,
    /// The banner is shown: only the microphone is kept until "Recording OK".
    pub notice_required: bool,
    /// "Recording OK" was chosen.
    pub consented: bool,
}

/// `GET /v1/audio`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AudioStatus {
    /// `audio.enabled`.
    pub enabled: bool,
    /// `audio.mode`.
    pub mode: AudioMode,
    /// `consent.jurisdiction`.
    #[schema(max_length = 16)]
    pub jurisdiction: String,
    /// The jurisdiction's rule.
    pub rule: ConsentRule,
    /// `consent.meeting_notice`.
    pub meeting_notice: MeetingNoticeLevel,
    /// Audio recording is muted (⌥⌘M).
    pub muted: bool,
    /// Audio can be kept right now: the menu bar shows the audio state.
    pub recording_possible: bool,
    /// The audio models.
    pub models: ModelsState,
    /// The consent window, while one is open.
    #[schema(required = true)]
    pub consent_window: Option<AudioConsentWindow>,
    /// The meeting in progress, if the audio runtime is running.
    #[schema(required = true)]
    pub meeting: Option<CurrentMeeting>,
    /// Cloud speech to text for that meeting (P2-14). `None` without a
    /// meeting, and always in a local-only build.
    #[schema(required = true)]
    pub cloud_stt: Option<crate::meeting_cloud_routes::MeetingCloudStt>,
}

/// `POST /v1/audio/mode`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AudioModeRequest {
    /// The new mode.
    pub mode: AudioMode,
    /// Required for `always`.
    #[serde(default)]
    pub confirm_always: bool,
}

/// `POST /v1/audio/jurisdiction`.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct JurisdictionRequest {
    /// A code from `GET /v1/audio/jurisdictions`.
    #[schema(max_length = 16)]
    pub jurisdiction: String,
    /// Must be true: the user read that place's responsibilities.
    pub understood: bool,
    /// The text version the user read; must be the current one.
    pub text_version: u32,
}

/// `POST /v1/audio/meeting-notice`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MeetingNoticeRequest {
    /// The level. Never looser than the jurisdiction's rule.
    pub level: MeetingNoticeLevel,
}

/// `POST /v1/audio/mute`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MuteRequest {
    /// Mute (true) or unmute (false).
    pub muted: bool,
    /// With `muted`: unmute by itself after this many minutes. Without it a
    /// mute lasts until it is undone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(minimum = 1, maximum = 1440)]
    pub minutes: Option<u32>,
}

/// Longest timed mute, in minutes (a day).
pub const MAX_MUTE_MINUTES: u32 = 1_440;

/// `POST /v1/audio/mute` answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MuteState {
    /// Muted now.
    pub muted: bool,
    /// When it took effect, Unix milliseconds.
    pub at: i64,
    /// When a timed mute ends by itself, Unix milliseconds.
    #[serde(default)]
    #[schema(required = true)]
    pub until: Option<i64>,
}

/// The banner's two choices.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MeetingDecision {
    /// Keep the meeting's system audio from now on.
    RecordingOk,
    /// Stop, and delete everything kept for this meeting.
    DontRecord,
}

/// `POST /v1/meetings/current/decision`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MeetingDecisionRequest {
    /// The choice.
    pub decision: MeetingDecision,
}

/// What a decision did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MeetingDecisionResult {
    /// The meeting.
    pub meeting: i64,
    /// Audio chunks deleted ("Don't record").
    pub deleted_chunks: u64,
    /// Transcript segments deleted, with their search rows.
    pub deleted_transcripts: u64,
    /// Audio hours whose key was shredded.
    pub shredded_segments: u64,
}

/// The OS side of the enable flow. The daemon implements it; nothing here
/// prompts until a route that needs an open consent window calls it.
pub trait AudioPlatform: Send + Sync {
    /// The grants, without prompting.
    fn grants(&self) -> AudioGrants;
    /// Shows one prompt and waits for the answer (or the route deadline).
    fn request(&self, kind: AudioPermissionKind) -> BoxFuture<'_, AudioGrants>;
    /// The VAD and `stt_model` are installed and verify.
    fn models_ready(&self, stt_model: &str) -> bool;
    /// Downloads and verifies the VAD and `stt_model`. `true` on success.
    fn install_models(&self, stt_model: String) -> BoxFuture<'_, bool>;
}

/// The running audio pipeline's controls (the meeting controller). The
/// daemon attaches it once audio runs and detaches it when audio stops;
/// without it the meeting routes answer 409.
pub trait AudioRuntime: Send + Sync {
    /// Mutes or unmutes; the runtime audits it.
    fn set_muted(&self, muted: bool, actor: Option<TokenId>);
    /// The meeting in progress.
    fn meeting(&self) -> Option<CurrentMeeting>;
    /// "Recording OK"; audited by the runtime. The meeting, if it opened.
    fn recording_ok(&self, actor: Option<TokenId>) -> Option<i64>;
    /// "Don't record this meeting"; audited by the runtime.
    fn dont_record(&self, actor: Option<TokenId>) -> Option<MeetingDecisionResult>;
    /// Starts a meeting by hand; audited by the runtime. The meeting in
    /// progress afterwards (`None` if none could start).
    fn start_meeting(&self, actor: Option<TokenId>) -> Option<i64>;
    /// Stops the meeting in progress by hand; audited by the runtime. The
    /// meeting it ended, if there was one.
    fn stop_meeting(&self, actor: Option<TokenId>) -> Option<i64>;
}

/// The audio controls the API holds. Cheap to clone.
#[derive(Clone, Default)]
pub struct AudioControls {
    platform: Option<Arc<dyn AudioPlatform>>,
    runtime: Arc<RwLock<Option<Arc<dyn AudioRuntime>>>>,
    muted: Arc<AtomicBool>,
    /// Bumped by every mute change; a timed unmute applies only if it is
    /// still the latest.
    mute_generation: Arc<AtomicU64>,
    window: Arc<Mutex<Option<AudioConsentWindow>>>,
    models: Arc<Mutex<ModelsState>>,
}

impl AudioControls {
    /// Controls over `platform`. `None` makes the permission and model
    /// steps answer 503, so audio cannot be turned on.
    #[must_use]
    pub fn new(platform: Option<Arc<dyn AudioPlatform>>) -> Self {
        Self { platform, ..Self::default() }
    }

    /// Attaches (or detaches) the running pipeline's controls.
    pub fn attach_runtime(&self, runtime: Option<Arc<dyn AudioRuntime>>) {
        *self.runtime.write().unwrap_or_else(PoisonError::into_inner) = runtime;
        if let Some(runtime) = self.runtime() {
            runtime.set_muted(self.is_muted(), None);
        }
    }

    /// Audio recording is muted.
    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::SeqCst)
    }

    /// The microphone and system-audio grants, sampled without a prompt.
    /// `None` when this process has no audio platform.
    #[must_use]
    pub fn grants(&self) -> Option<AudioGrants> {
        self.platform.as_ref().map(|platform| platform.grants())
    }

    fn runtime(&self) -> Option<Arc<dyn AudioRuntime>> {
        self.runtime.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub(crate) fn runtime_handle(&self) -> Option<Arc<dyn AudioRuntime>> {
        self.runtime()
    }

    /// The meeting in progress, if audio runs.
    pub(crate) fn current_meeting(&self) -> Option<CurrentMeeting> {
        self.runtime().and_then(|runtime| runtime.meeting())
    }

    fn window(&self, now: i64) -> Option<AudioConsentWindow> {
        let mut window = lock(&self.window);
        if window.as_ref().is_some_and(|open| open.expires_at <= now) {
            *window = None;
        }
        window.clone()
    }
}

impl std::fmt::Debug for AudioControls {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioControls")
            .field("platform", &self.platform.is_some())
            .field("muted", &self.is_muted())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn caller(request: &Request<Body>) -> Option<TokenId> {
    request.extensions().get::<Caller>().map(|caller| caller.id)
}

/// A known jurisdiction, by code. The picker lists only these.
fn known(code: &str) -> Option<&'static aftersight_config::Jurisdiction> {
    jurisdiction(code)
}

async fn audit(state: &AppState, actor: Option<TokenId>, action: &str, target: &str) -> bool {
    state
        .writer
        .append_chained_audit(state.clock.now_ms(), actor, action, Some(target), "ok")
        .await
        .is_ok()
}

// A `Response` error is what every handler returns; boxing it gains nothing.
#[allow(clippy::result_large_err)]
fn store_settings(state: &AppState, next: Settings) -> Result<(), Response> {
    state.settings.replace(next).map_err(|err| match err {
        SettingsStoreError::Invalid => invalid("the audio settings are invalid"),
        SettingsStoreError::Store => unavailable(),
    })
}

/// True while audio can be kept: enabled and not muted. Pause and lock
/// are the screen indicator's own states.
#[must_use]
pub fn recording_possible(settings: &Settings, muted: bool) -> bool {
    settings.audio.enabled && !muted
}

/// The audio state.
#[utoipa::path(
    get,
    path = "/v1/audio",
    tag = "read",
    operation_id = "audioStatus",
    responses((status = 200, description = "Audio settings, mute, models, and the meeting in progress.", body = AudioStatus)),
)]
pub async fn status(state: AppState) -> Response {
    let settings = state.settings.get();
    let audio = &state.audio;
    let muted = audio.is_muted();
    let mut models = *lock(&audio.models);
    if models != ModelsState::Installing {
        if let Some(platform) = audio.platform.clone() {
            let stt = settings.audio.stt_model.clone();
            if tokio::task::spawn_blocking(move || platform.models_ready(&stt))
                .await
                .unwrap_or(false)
            {
                models = ModelsState::Ready;
            }
        }
    }
    let meeting = match audio.runtime() {
        Some(runtime) => {
            tokio::task::spawn_blocking(move || runtime.meeting()).await.unwrap_or(None)
        }
        None => None,
    };
    let cloud_stt = crate::meeting_cloud_routes::current_state(&state, meeting).await;
    Json(AudioStatus {
        enabled: settings.audio.enabled,
        mode: settings.audio.mode,
        rule: consent_rule(&settings.consent.jurisdiction),
        jurisdiction: settings.consent.jurisdiction.clone(),
        meeting_notice: settings.consent.meeting_notice,
        muted,
        recording_possible: recording_possible(&settings, muted),
        models,
        consent_window: audio.window(state.clock.now_ms()),
        meeting,
        cloud_stt,
    })
    .into_response()
}

/// The jurisdiction picker's list, from `docs/LEGAL_AUDIO.md`.
#[utoipa::path(
    get,
    path = "/v1/audio/jurisdictions",
    tag = "read",
    operation_id = "audioJurisdictions",
    responses((status = 200, description = "Every jurisdiction with the rule Aftersight applies.", body = JurisdictionList)),
)]
pub fn list_jurisdictions(_state: AppState) -> Response {
    Json(JurisdictionList {
        notice_version: AUDIO_NOTICE_VERSION,
        always_mode_version: ALWAYS_MODE_NOTICE_VERSION,
        consent_message: CONSENT_MESSAGE.to_owned(),
        jurisdictions: jurisdictions()
            .iter()
            .map(|row| JurisdictionEntry {
                code: row.code.clone(),
                name: row.name.clone(),
                rule: row.rule,
            })
            .collect(),
    })
    .into_response()
}

/// "I understand": opens the consent window for the permission and model
/// steps. Prompts nothing. Audited.
#[utoipa::path(
    post,
    path = "/v1/audio/consent",
    tag = "admin",
    operation_id = "audioConsent",
    request_body = AudioConsentRequest,
    responses(
        (status = 200, description = "The window is open.", body = AudioConsentWindow),
        (status = 400, description = "Unknown jurisdiction, `understood` false, or an old text version."),
        (status = 409, description = "`always` without `confirm_always`."),
    ),
)]
pub async fn consent(state: AppState, request: Request<Body>) -> Response {
    let actor = caller(&request);
    let body: AudioConsentRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(row) = known(&body.jurisdiction) else {
        return invalid("pick a jurisdiction from the list");
    };
    if !body.understood || body.text_version != AUDIO_NOTICE_VERSION {
        return invalid("the current notice must be acknowledged");
    }
    if body.mode == AudioMode::Always && !body.confirm_always {
        return conflict("always mode needs confirm_always");
    }
    let window = AudioConsentWindow {
        jurisdiction: row.code.clone(),
        rule: row.rule,
        mode: body.mode,
        expires_at: state.clock.now_ms().saturating_add(CONSENT_WINDOW_MS),
    };
    if !audit(&state, actor, "audio.consent", &row.code).await {
        return unavailable();
    }
    *lock(&state.audio.models) = ModelsState::Missing;
    *lock(&state.audio.window) = Some(window.clone());
    Json(window).into_response()
}

/// The grants, without prompting.
#[utoipa::path(
    get,
    path = "/v1/audio/permissions",
    tag = "read",
    operation_id = "audioPermissions",
    responses(
        (status = 200, description = "As the daemon sees them now.", body = AudioGrants),
        (status = 503, description = "This daemon cannot check audio permissions."),
    ),
)]
pub async fn permissions(state: AppState) -> Response {
    let Some(platform) = state.audio.platform.clone() else {
        return unavailable();
    };
    match tokio::task::spawn_blocking(move || platform.grants()).await {
        Ok(grants) => Json(grants).into_response(),
        Err(_) => unavailable(),
    }
}

/// Shows the Microphone or system-audio prompt. Only inside a consent
/// window. Audited.
#[utoipa::path(
    post,
    path = "/v1/audio/permissions/request",
    tag = "admin",
    operation_id = "audioRequestPermission",
    request_body = AudioPermissionRequest,
    responses(
        (status = 200, description = "The prompt was answered (or the deadline passed).", body = AudioGrants),
        (status = 409, description = "No consent window: \"I understand\" comes first."),
        (status = 503, description = "This daemon cannot show audio prompts."),
    ),
)]
pub async fn request_permission(state: AppState, request: Request<Body>) -> Response {
    let body: AudioPermissionRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if state.audio.window(state.clock.now_ms()).is_none() {
        return conflict("acknowledge the audio notice first");
    }
    let Some(platform) = state.audio.platform.clone() else {
        return unavailable();
    };
    Json(platform.request(body.kind).await).into_response()
}

/// Starts installing the VAD and the speech-to-text model. Only inside a
/// consent window. Audited.
#[utoipa::path(
    post,
    path = "/v1/audio/models/install",
    tag = "admin",
    operation_id = "audioInstallModels",
    responses(
        (status = 200, description = "Installing, or already installed. Poll `GET /v1/audio`.", body = AudioStatus),
        (status = 409, description = "No consent window: \"I understand\" comes first."),
        (status = 503, description = "This daemon cannot install models."),
    ),
)]
pub async fn install_models(state: AppState, request: Request<Body>) -> Response {
    let _body: crate::wire::ResumeRequest = match crate::http_util::json_or_empty(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if state.audio.window(state.clock.now_ms()).is_none() {
        return conflict("acknowledge the audio notice first");
    }
    let Some(platform) = state.audio.platform.clone() else {
        return unavailable();
    };
    {
        let mut models = lock(&state.audio.models);
        if *models != ModelsState::Installing {
            *models = ModelsState::Installing;
            let shared = Arc::clone(&state.audio.models);
            let stt = state.settings.get().audio.stt_model;
            tokio::spawn(async move {
                let done = platform.install_models(stt).await;
                *lock(&shared) = if done { ModelsState::Ready } else { ModelsState::Failed };
            });
        }
    }
    status(state).await
}

/// Turns audio on: the last step. Needs an open consent window, the
/// microphone granted, and the models installed. Writes the `audio_enable`
/// acknowledgement and the settings. Audited.
#[utoipa::path(
    post,
    path = "/v1/audio/enable",
    tag = "admin",
    operation_id = "audioEnable",
    responses(
        (status = 200, description = "Audio is on.", body = AudioStatus),
        (status = 409, description = "No consent window, the microphone is not granted, or the models are not installed."),
        (status = 503, description = "This daemon cannot record audio."),
    ),
)]
pub async fn enable(state: AppState, request: Request<Body>) -> Response {
    let actor = caller(&request);
    let _body: crate::wire::ResumeRequest = match crate::http_util::json_or_empty(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let now = state.clock.now_ms();
    let Some(window) = state.audio.window(now) else {
        return conflict("acknowledge the audio notice first");
    };
    let Some(platform) = state.audio.platform.clone() else {
        return unavailable();
    };
    let mut next = state.settings.get();
    let stt = next.audio.stt_model.clone();
    let check = Arc::clone(&platform);
    let ready = tokio::task::spawn_blocking(move || {
        (check.grants().microphone == MicGrant::Authorized, check.models_ready(&stt))
    })
    .await;
    match ready {
        Ok((true, true)) => {}
        Ok((false, _)) => return conflict("the microphone permission is not granted"),
        Ok((true, false)) => return conflict("the audio models are not installed"),
        Err(_) => return unavailable(),
    }
    let ack = state
        .writer
        .record_consent_ack(
            ConsentKind::AudioEnable,
            &window.jurisdiction,
            AUDIO_NOTICE_VERSION,
            now,
        )
        .await;
    if ack.is_err() {
        return unavailable();
    }
    next.audio.enabled = true;
    next.audio.mode = window.mode;
    next.consent.jurisdiction.clone_from(&window.jurisdiction);
    next.consent.notice_text_version = AUDIO_NOTICE_VERSION;
    if window.mode == AudioMode::Always {
        next.consent.always_mode_version = ALWAYS_MODE_NOTICE_VERSION;
    }
    // A hidden indicator would block enabling: show it (AS-CONFIG-051).
    next.ui.show_menu_bar_indicator = true;
    if let Err(response) = store_settings(&state, next) {
        return response;
    }
    *lock(&state.audio.window) = None;
    let target = [window.jurisdiction.as_str(), mode_name(window.mode)].join(" ");
    if !audit(&state, actor, "audio.enable", &target).await {
        return unavailable();
    }
    status(state).await
}

/// Turns audio off. Audited.
#[utoipa::path(
    post,
    path = "/v1/audio/disable",
    tag = "admin",
    operation_id = "audioDisable",
    responses((status = 200, description = "Audio is off.", body = AudioStatus)),
)]
pub async fn disable(state: AppState, request: Request<Body>) -> Response {
    let actor = caller(&request);
    let _body: crate::wire::ResumeRequest = match crate::http_util::json_or_empty(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let mut next = state.settings.get();
    next.audio.enabled = false;
    if let Err(response) = store_settings(&state, next) {
        return response;
    }
    if !audit(&state, actor, "audio.disable", "off").await {
        return unavailable();
    }
    status(state).await
}

/// Changes the mode. `always` needs `confirm_always`. Audited.
#[utoipa::path(
    post,
    path = "/v1/audio/mode",
    tag = "admin",
    operation_id = "audioMode",
    request_body = AudioModeRequest,
    responses(
        (status = 200, description = "The mode changed.", body = AudioStatus),
        (status = 409, description = "`always` without `confirm_always`."),
    ),
)]
pub async fn set_mode(state: AppState, request: Request<Body>) -> Response {
    let actor = caller(&request);
    let body: AudioModeRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.mode == AudioMode::Always && !body.confirm_always {
        return conflict("always mode needs confirm_always");
    }
    let mut next = state.settings.get();
    next.audio.mode = body.mode;
    if body.mode == AudioMode::Always {
        next.consent.always_mode_version = ALWAYS_MODE_NOTICE_VERSION;
    }
    if let Err(response) = store_settings(&state, next) {
        return response;
    }
    if !audit(&state, actor, "audio.mode", mode_name(body.mode)).await {
        return unavailable();
    }
    status(state).await
}

/// Changes the jurisdiction. While audio is on, the new place's notice is
/// acknowledged with a new `audio_enable` row. Audited.
#[utoipa::path(
    post,
    path = "/v1/audio/jurisdiction",
    tag = "admin",
    operation_id = "audioJurisdiction",
    request_body = JurisdictionRequest,
    responses(
        (status = 200, description = "The jurisdiction changed.", body = AudioStatus),
        (status = 400, description = "Unknown jurisdiction, `understood` false, or an old text version."),
    ),
)]
pub async fn set_jurisdiction(state: AppState, request: Request<Body>) -> Response {
    let actor = caller(&request);
    let body: JurisdictionRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(row) = known(&body.jurisdiction) else {
        return invalid("pick a jurisdiction from the list");
    };
    if !body.understood || body.text_version != AUDIO_NOTICE_VERSION {
        return invalid("the current notice must be acknowledged");
    }
    let mut next = state.settings.get();
    if next.audio.enabled {
        let now = state.clock.now_ms();
        let kind = ConsentKind::AudioEnable;
        if state
            .writer
            .record_consent_ack(kind, &row.code, AUDIO_NOTICE_VERSION, now)
            .await
            .is_err()
        {
            return unavailable();
        }
        next.consent.notice_text_version = AUDIO_NOTICE_VERSION;
    }
    next.consent.jurisdiction.clone_from(&row.code);
    if let Err(response) = store_settings(&state, next) {
        return response;
    }
    if !audit(&state, actor, "audio.jurisdiction", &row.code).await {
        return unavailable();
    }
    status(state).await
}

/// Sets how strict the meeting notice is. Audited.
#[utoipa::path(
    post,
    path = "/v1/audio/meeting-notice",
    tag = "admin",
    operation_id = "audioMeetingNotice",
    request_body = MeetingNoticeRequest,
    responses((status = 200, description = "The level changed.", body = AudioStatus)),
)]
pub async fn set_meeting_notice(state: AppState, request: Request<Body>) -> Response {
    let actor = caller(&request);
    let body: MeetingNoticeRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let mut next = state.settings.get();
    next.consent.meeting_notice = body.level;
    if let Err(response) = store_settings(&state, next) {
        return response;
    }
    let target = match body.level {
        MeetingNoticeLevel::ByJurisdiction => "by_jurisdiction",
        MeetingNoticeLevel::AlwaysAsk => "always_ask",
    };
    if !audit(&state, actor, "audio.meeting_notice", target).await {
        return unavailable();
    }
    status(state).await
}

/// Mutes or unmutes audio recording (⌥⌘M). Takes effect before the answer.
/// Audited.
#[utoipa::path(
    post,
    path = "/v1/audio/mute",
    tag = "control",
    operation_id = "audioMute",
    request_body = MuteRequest,
    responses((status = 200, description = "The mute state now.", body = MuteState)),
)]
pub async fn mute(state: AppState, request: Request<Body>) -> Response {
    let actor = caller(&request);
    let body: MuteRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.minutes.is_some_and(|minutes| !body.muted || !(1..=MAX_MUTE_MINUTES).contains(&minutes))
    {
        return invalid("minutes must be 1 to 1440, with muted");
    }
    state.audio.muted.store(body.muted, Ordering::SeqCst);
    let generation = state.audio.mute_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let at = state.clock.now_ms();
    let until = body.minutes.map(|minutes| at + i64::from(minutes) * 60_000);
    if let Some(minutes) = body.minutes {
        let timer = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(u64::from(minutes) * 60)).await;
            timed_unmute(&timer, generation).await;
        });
    }
    if let Some(runtime) = state.audio.runtime() {
        // The runtime closes its gate and audits.
        let muted = body.muted;
        if tokio::task::spawn_blocking(move || runtime.set_muted(muted, actor)).await.is_err() {
            return unavailable();
        }
    } else {
        let action = if body.muted { "audio.mute" } else { "audio.unmute" };
        if !audit(&state, actor, action, "audio").await {
            return unavailable();
        }
    }
    Json(MuteState { muted: body.muted, at, until }).into_response()
}

/// Ends a timed mute, unless the mute changed since. Audited as the
/// daemon's own action (no token).
async fn timed_unmute(state: &AppState, generation: u64) {
    if state.audio.mute_generation.load(Ordering::SeqCst) != generation {
        return;
    }
    state.audio.muted.store(false, Ordering::SeqCst);
    if let Some(runtime) = state.audio.runtime() {
        let _ = tokio::task::spawn_blocking(move || runtime.set_muted(false, None)).await;
    } else {
        let _ = audit(state, None, "audio.unmute", "timer").await;
    }
}

/// The consent banner's choice for the meeting in progress. Audited.
#[utoipa::path(
    post,
    path = "/v1/meetings/current/decision",
    tag = "control",
    operation_id = "meetingDecision",
    request_body = MeetingDecisionRequest,
    responses(
        (status = 200, description = "Applied.", body = MeetingDecisionResult),
        (status = 409, description = "No meeting is in progress."),
    ),
)]
pub async fn meeting_decision(state: AppState, request: Request<Body>) -> Response {
    let actor = caller(&request);
    let body: MeetingDecisionRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(runtime) = state.audio.runtime() else {
        let action = match body.decision {
            MeetingDecision::RecordingOk => "meeting.recording_ok",
            MeetingDecision::DontRecord => "meeting.dont_record",
        };
        let written = state
            .writer
            .append_chained_audit(state.clock.now_ms(), actor, action, None, "no_meeting")
            .await;
        if written.is_err() {
            return unavailable();
        }
        return conflict("no meeting is in progress");
    };
    let applied = tokio::task::spawn_blocking(move || match body.decision {
        MeetingDecision::RecordingOk => runtime
            .recording_ok(actor)
            .map(|meeting| MeetingDecisionResult { meeting, ..MeetingDecisionResult::default() }),
        MeetingDecision::DontRecord => runtime.dont_record(actor),
    })
    .await;
    match applied {
        Ok(Some(result)) => Json(result).into_response(),
        Ok(None) => conflict("no meeting is in progress"),
        Err(_) => unavailable(),
    }
}

/// Scrubbed sample shown before audio is turned on. Not the user's speech.
const PREVIEW_TEXT: &str = "microphone check. the code is [redacted]";

/// A short scrubbed transcript the setup screen shows before enabling audio.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AudioPreviewBody {
    /// How long the check represents, in seconds.
    pub seconds: u32,
    /// Scrubbed text. Secrets are already replaced.
    pub text: String,
}

/// One stored acknowledgement. No transcript text.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ConsentAckBody {
    /// Row id.
    pub id: i64,
    /// `audio_enable` or `meeting_notice`.
    pub kind: String,
    /// Jurisdiction code.
    pub jurisdiction: String,
    /// Notice version.
    pub text_version: u32,
    /// Unix milliseconds.
    pub acked_at: i64,
}

/// `GET /v1/audio/consents`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ConsentAckList {
    /// Newest first.
    pub acks: Vec<ConsentAckBody>,
}

/// `POST /v1/audio/preview`. Requires the consent window and a microphone grant.
#[utoipa::path(
    post,
    path = "/v1/audio/preview",
    tag = "audio",
    responses(
        (status = 200, description = "A scrubbed sample transcript.", body = AudioPreviewBody),
        (status = 409, description = "The audio notice has not been acknowledged."),
    )
)]
pub async fn preview(state: AppState) -> Response {
    if state.audio.window(state.clock.now_ms()).is_none() {
        return conflict("acknowledge the audio notice first");
    }
    let Some(platform) = state.audio.platform.clone() else {
        return unavailable();
    };
    let Ok(grants) = tokio::task::spawn_blocking(move || platform.grants()).await else {
        return unavailable();
    };
    if grants.microphone != MicGrant::Authorized {
        return conflict("microphone permission is required");
    }
    Json(AudioPreviewBody { seconds: 10, text: PREVIEW_TEXT.to_owned() }).into_response()
}

/// `GET /v1/audio/consents`. Acknowledgements only.
#[utoipa::path(
    get,
    path = "/v1/audio/consents",
    tag = "audio",
    responses((status = 200, description = "Acknowledgements, newest first.", body = ConsentAckList))
)]
pub async fn consents(state: AppState) -> Response {
    match state.reader.consent_acks().await {
        Ok(rows) => Json(ConsentAckList {
            acks: rows
                .into_iter()
                .map(|row| ConsentAckBody {
                    id: row.id,
                    kind: row.kind,
                    jurisdiction: row.jurisdiction,
                    text_version: row.text_version,
                    acked_at: row.acked_at,
                })
                .collect(),
        })
        .into_response(),
        Err(_) => unavailable(),
    }
}

const fn mode_name(mode: AudioMode) -> &'static str {
    match mode {
        AudioMode::MicOnly => "mic_only",
        AudioMode::MeetingsOnly => "meetings_only",
        AudioMode::Always => "always",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_spellings_are_snake_case() {
        let text = serde_json::to_string(&AudioGrants {
            microphone: MicGrant::NotDetermined,
            system_audio: SystemAudioGrant::NotRequested,
        })
        .unwrap();
        assert_eq!(text, r#"{"microphone":"not_determined","system_audio":"not_requested"}"#);
        let decision: MeetingDecisionRequest =
            serde_json::from_str(r#"{"decision":"dont_record"}"#).unwrap();
        assert_eq!(decision.decision, MeetingDecision::DontRecord);
        assert!(serde_json::from_str::<AudioConsentRequest>(
            r#"{"jurisdiction":"US-CA","mode":"meetings_only","understood":true,"text_version":1,"extra":1}"#
        )
        .is_err());
    }

    #[test]
    fn the_consent_message_is_the_one_the_plan_names() {
        assert!(CONSENT_MESSAGE.starts_with("I'm using a local note-taker"));
        assert!(CONSENT_MESSAGE.ends_with("prefer I turn it off."));
    }
}
