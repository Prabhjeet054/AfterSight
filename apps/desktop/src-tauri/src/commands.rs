//! Every command the webview may call. Each one is listed in the app manifest
//! (`build.rs`) and granted in `capabilities/main.json`; nothing else is.
//!
//! Inputs are checked in [`crate::validate`] before the daemon is called.
//! Outputs are the API's response types or the small DTOs here; none carries a
//! token.

use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{
    AppList, CapturePatch, DeletedAll, ForgetLast, ForgetRange, ForgetRequest, Forgotten,
    FrameBoxes, FrameResponse, Health, McpPatch, PauseState, PermissionGrants, PermissionKind, PrivacyPatch,
    RetentionPatch, Revoked, ScrubLevel, SearchPage, SearchQuery, SettingsPatch, Storage,
    TestCapture, TokenList, UiPatch, DEFAULT_EXCLUDED_BUNDLE_IDS, DEFAULT_MCP_EXCLUDED_BUNDLE_IDS,
};
use aftersight_api::{
    AudioConsentRequest, AudioConsentWindow, AudioGrants, AudioMode, AudioModeRequest, AudioPatch,
    AudioPermissionKind, AudioStatus, JurisdictionList, JurisdictionRequest, MeetingDecision,
    MeetingDecisionResult, MeetingNoticeLevel, MeetingNoticeRequest, MuteState,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Runtime, State};

use crate::daemon::Daemon;
use crate::error::CommandError;
use crate::links::Link;
use crate::service::{self, ServiceStatus};
use crate::tray::TrayStatus;
use crate::validate::{self, SearchRequest};

/// How long the window stays hidden before a test capture, so the app the
/// user was using is frontmost when the frame is taken.
const HIDE_BEFORE_TEST: Duration = Duration::from_millis(900);
/// How long to wait for the daemon to come back after a restart.
const RESTART_WAIT: Duration = Duration::from_secs(10);

type Shared<'a> = State<'a, Arc<Daemon>>;

/// The settings the app edits.
#[derive(Debug, Serialize)]
pub struct DesktopSettings {
    /// Continuous capture is on.
    pub capture_enabled: bool,
    /// Apps that are never captured.
    pub excluded_bundle_ids: Vec<String>,
    /// The shipped exclusion list, for "restore defaults".
    pub default_excluded_bundle_ids: Vec<String>,
    /// Pause shortcut, canonical, or empty for none.
    pub pause_shortcut: String,
    /// Audio mute shortcut, canonical, or empty for none.
    pub mute_audio_shortcut: String,
    /// Apps whose sound is never recorded from system audio.
    pub excluded_bundle_ids_audio: Vec<String>,
}

/// The background service and whether the daemon answers.
#[derive(Debug, Serialize)]
pub struct DaemonStatus {
    /// `SMAppService` status of the `LaunchAgent`.
    pub service: ServiceStatus,
    /// The daemon answered a ping.
    pub reachable: bool,
}

/// Tray state and reason now.
#[tauri::command]
pub async fn get_status(daemon: Shared<'_>) -> Result<TrayStatus, CommandError> {
    Ok(match daemon.call(|client| async move { client.health().await }).await {
        Ok(health) => TrayStatus::from_health(&health),
        Err(_) => TrayStatus::unreachable(),
    })
}

/// Full-text search.
#[tauri::command]
pub async fn search(
    daemon: Shared<'_>,
    request: SearchRequest,
) -> Result<SearchPage, CommandError> {
    let query = validate::search(request)?;
    daemon
        .call(|client| {
            let query = query.clone();
            async move { client.search(&query).await }
        })
        .await
}

/// Frames in time order.
#[tauri::command]
pub async fn timeline(
    daemon: Shared<'_>,
    request: SearchRequest,
) -> Result<SearchPage, CommandError> {
    let query = validate::search(request)?;
    daemon
        .call(|client| {
            let query = query.clone();
            async move { client.timeline(&query).await }
        })
        .await
}

/// One frame's metadata and scrubbed text. The image is fetched separately
/// through `aftersight-frame://localhost/<id>`.
#[tauri::command]
pub async fn get_frame(daemon: Shared<'_>, id: i64) -> Result<FrameResponse, CommandError> {
    let id = validate::frame_id(id)?;
    daemon.call(|client| async move { client.frame(id).await }).await
}

/// Where text sits on one frame's stored image (ADR 0028), for the frame
/// viewer's debug overlay. Development builds only: a release build refuses.
#[tauri::command]
pub async fn get_frame_boxes(daemon: Shared<'_>, id: i64) -> Result<FrameBoxes, CommandError> {
    if !cfg!(debug_assertions) {
        return Err(CommandError::invalid("the box overlay is only in development builds"));
    }
    let id = validate::frame_id(id)?;
    daemon.call(|client| async move { client.frame_boxes(id).await }).await
}

/// Apps seen in the history, for the exclusion picker and the search filter.
#[tauri::command]
pub async fn list_apps(daemon: Shared<'_>) -> Result<AppList, CommandError> {
    daemon.call(|client| async move { client.apps().await }).await
}

/// Pauses for `minutes`, or until resumed when `None`.
#[tauri::command]
pub async fn pause<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
    minutes: Option<u32>,
) -> Result<PauseState, CommandError> {
    let minutes = minutes.map(validate::pause_minutes).transpose()?;
    let state = daemon.call(|client| async move { client.pause(minutes).await }).await?;
    crate::tray::refresh(&app, &daemon).await;
    Ok(state)
}

/// Ends a pause.
#[tauri::command]
pub async fn resume<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
) -> Result<PauseState, CommandError> {
    let state = daemon.call(|client| async move { client.resume().await }).await?;
    crate::tray::refresh(&app, &daemon).await;
    Ok(state)
}

/// Deletes the last `minutes` of history. The UI asks first.
#[tauri::command]
pub async fn forget_last(daemon: Shared<'_>, minutes: u32) -> Result<Forgotten, CommandError> {
    let last_minutes = validate::forget_minutes(minutes)?;
    daemon
        .call(|client| async move {
            client.forget(&ForgetRequest::Last(ForgetLast { last_minutes })).await
        })
        .await
}

/// The settings the app shows.
#[tauri::command]
pub async fn get_settings(daemon: Shared<'_>) -> Result<DesktopSettings, CommandError> {
    let settings = daemon.call(|client| async move { client.settings().await }).await?;
    Ok(DesktopSettings {
        capture_enabled: settings.capture.enabled,
        excluded_bundle_ids: settings.privacy.excluded_bundle_ids,
        default_excluded_bundle_ids: DEFAULT_EXCLUDED_BUNDLE_IDS
            .iter()
            .map(|id| (*id).to_owned())
            .collect(),
        pause_shortcut: settings.ui.pause_shortcut,
        mute_audio_shortcut: settings.ui.mute_audio_shortcut,
        excluded_bundle_ids_audio: settings.audio.excluded_bundle_ids_audio,
    })
}

/// Replaces the exclusion list. Removing an app weakens privacy, so the daemon
/// answers `needs_confirmation` unless the user confirmed in the UI.
#[tauri::command]
pub async fn set_excluded_apps(
    daemon: Shared<'_>,
    bundle_ids: Vec<String>,
    confirm_weaken: bool,
) -> Result<DesktopSettings, CommandError> {
    let ids = validate::excluded_apps(bundle_ids)?;
    daemon
        .call(|client| {
            let patch = SettingsPatch {
                confirm_weaken,
                privacy: Some(PrivacyPatch {
                    excluded_bundle_ids: Some(ids.clone()),
                    ..PrivacyPatch::default()
                }),
                ..SettingsPatch::default()
            };
            async move { client.update_settings(&patch).await }
        })
        .await?;
    get_settings(daemon).await
}

/// Saves the pause shortcut in the daemon and registers it here.
#[tauri::command]
pub async fn set_pause_shortcut<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
    shortcut: String,
) -> Result<DesktopSettings, CommandError> {
    let shortcut = validate::shortcut(shortcut)?;
    if !shortcut.is_empty() {
        crate::shortcut::parse(&shortcut)?;
    }
    daemon
        .call(|client| {
            let patch = SettingsPatch {
                ui: Some(UiPatch { pause_shortcut: Some(shortcut.clone()), ..UiPatch::default() }),
                ..SettingsPatch::default()
            };
            async move { client.update_settings(&patch).await }
        })
        .await?;
    let settings = get_settings(daemon).await?;
    crate::shortcut::apply(&app, &shortcut, &settings.mute_audio_shortcut)?;
    Ok(settings)
}

/// Saves the audio mute shortcut in the daemon and registers it here.
#[tauri::command]
pub async fn set_mute_shortcut<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
    shortcut: String,
) -> Result<DesktopSettings, CommandError> {
    let shortcut = validate::shortcut(shortcut)?;
    if !shortcut.is_empty() {
        crate::shortcut::parse(&shortcut)?;
    }
    daemon
        .call(|client| {
            let patch = SettingsPatch {
                ui: Some(UiPatch {
                    mute_audio_shortcut: Some(shortcut.clone()),
                    ..UiPatch::default()
                }),
                ..SettingsPatch::default()
            };
            async move { client.update_settings(&patch).await }
        })
        .await?;
    let settings = get_settings(daemon).await?;
    crate::shortcut::apply(&app, &settings.pause_shortcut, &shortcut)?;
    Ok(settings)
}

/// Replaces the per-app audio exclusions. Removing one weakens privacy.
#[tauri::command]
pub async fn set_audio_exclusions(
    daemon: Shared<'_>,
    bundle_ids: Vec<String>,
    confirm_weaken: bool,
) -> Result<DesktopSettings, CommandError> {
    let ids = validate::excluded_apps(bundle_ids)?;
    daemon
        .call(|client| {
            let patch = SettingsPatch {
                confirm_weaken,
                audio: Some(AudioPatch { excluded_bundle_ids_audio: Some(ids.clone()) }),
                ..SettingsPatch::default()
            };
            async move { client.update_settings(&patch).await }
        })
        .await?;
    get_settings(daemon).await
}

/// Audio settings, mute, models, and the meeting in progress.
#[tauri::command]
pub async fn audio_status(daemon: Shared<'_>) -> Result<AudioStatus, CommandError> {
    daemon.call(|client| async move { client.audio_status().await }).await
}

/// The jurisdiction picker's list and the consent message.
#[tauri::command]
pub async fn audio_jurisdictions(daemon: Shared<'_>) -> Result<JurisdictionList, CommandError> {
    daemon.call(|client| async move { client.audio_jurisdictions().await }).await
}

/// "I understand". The daemon refuses every prompt and download before it.
#[tauri::command]
pub async fn audio_consent(
    daemon: Shared<'_>,
    jurisdiction: String,
    mode: AudioMode,
    understood: bool,
    text_version: u32,
    confirm_always: bool,
) -> Result<AudioConsentWindow, CommandError> {
    let jurisdiction = validate::jurisdiction(jurisdiction)?;
    let request =
        AudioConsentRequest { jurisdiction, mode, understood, text_version, confirm_always };
    daemon
        .call(|client| {
            let request = request.clone();
            async move { client.audio_consent(&request).await }
        })
        .await
}

/// The audio grants, without prompting.
#[tauri::command]
pub async fn audio_permissions(daemon: Shared<'_>) -> Result<AudioGrants, CommandError> {
    daemon.call(|client| async move { client.audio_permissions().await }).await
}

/// Shows the Microphone or system-audio prompt, from the daemon.
#[tauri::command]
pub async fn audio_request_permission(
    daemon: Shared<'_>,
    kind: AudioPermissionKind,
) -> Result<AudioGrants, CommandError> {
    daemon.call(|client| async move { client.audio_request_permission(kind).await }).await
}

/// Starts installing the VAD and the speech-to-text model.
#[tauri::command]
pub async fn audio_install_models(daemon: Shared<'_>) -> Result<AudioStatus, CommandError> {
    daemon.call(|client| async move { client.audio_install_models().await }).await
}

/// Turns audio on (the last step of the flow).
#[tauri::command]
pub async fn audio_enable(daemon: Shared<'_>) -> Result<AudioStatus, CommandError> {
    daemon.call(|client| async move { client.audio_enable().await }).await
}

/// Turns audio off.
#[tauri::command]
pub async fn audio_disable(daemon: Shared<'_>) -> Result<AudioStatus, CommandError> {
    daemon.call(|client| async move { client.audio_disable().await }).await
}

/// Changes the mode; `always` needs the user's confirmation.
#[tauri::command]
pub async fn audio_set_mode(
    daemon: Shared<'_>,
    mode: AudioMode,
    confirm_always: bool,
) -> Result<AudioStatus, CommandError> {
    let request = AudioModeRequest { mode, confirm_always };
    daemon.call(|client| async move { client.audio_mode(&request).await }).await
}

/// Changes the jurisdiction (acknowledged again while audio is on).
#[tauri::command]
pub async fn audio_set_jurisdiction(
    daemon: Shared<'_>,
    jurisdiction: String,
    understood: bool,
    text_version: u32,
) -> Result<AudioStatus, CommandError> {
    let jurisdiction = validate::jurisdiction(jurisdiction)?;
    let request = JurisdictionRequest { jurisdiction, understood, text_version };
    daemon
        .call(|client| {
            let request = request.clone();
            async move { client.audio_jurisdiction(&request).await }
        })
        .await
}

/// Sets how strict the meeting notice is.
#[tauri::command]
pub async fn audio_set_meeting_notice(
    daemon: Shared<'_>,
    level: MeetingNoticeLevel,
) -> Result<AudioStatus, CommandError> {
    let request = MeetingNoticeRequest { level };
    daemon.call(|client| async move { client.audio_meeting_notice(&request).await }).await
}

/// Mutes or unmutes audio recording.
#[tauri::command]
pub async fn audio_mute<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
    muted: bool,
) -> Result<MuteState, CommandError> {
    let state = daemon.call(|client| async move { client.audio_mute(muted).await }).await?;
    crate::tray::refresh(&app, &daemon).await;
    Ok(state)
}

/// The consent banner's choice for the meeting in progress.
#[tauri::command]
pub async fn meeting_decision(
    daemon: Shared<'_>,
    decision: MeetingDecision,
) -> Result<MeetingDecisionResult, CommandError> {
    daemon.call(|client| async move { client.meeting_decision(decision).await }).await
}

/// Live permission state from the daemon, which is the process that captures.
#[tauri::command]
pub async fn get_permissions(daemon: Shared<'_>) -> Result<PermissionGrants, CommandError> {
    daemon.call(|client| async move { client.permissions().await }).await
}

/// Shows the macOS prompt for one permission, from the daemon.
#[tauri::command]
pub async fn request_permission(
    daemon: Shared<'_>,
    kind: PermissionKind,
) -> Result<PermissionGrants, CommandError> {
    daemon.call(|client| async move { client.request_permission(kind).await }).await
}

/// Hides the window, captures one frame through the full privacy pipeline,
/// and shows the window again. The UI then shows the frame and its text.
#[tauri::command]
pub async fn run_test_capture<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
) -> Result<TestCapture, CommandError> {
    crate::window::hide_main(&app);
    tokio::time::sleep(HIDE_BEFORE_TEST).await;
    let outcome = daemon.call(|client| async move { client.test_capture().await }).await;
    crate::window::show_main(&app);
    outcome
}

/// Turns continuous capture on after onboarding, then restarts the daemon,
/// which reads `capture.enabled` at start. Turning capture on counts as a
/// weakening, and the user confirmed it by finishing onboarding.
#[tauri::command]
pub async fn enable_capture<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
) -> Result<TrayStatus, CommandError> {
    daemon
        .call(|client| async move {
            let patch = SettingsPatch {
                confirm_weaken: true,
                capture: Some(CapturePatch { enabled: Some(true), ..CapturePatch::default() }),
                ..SettingsPatch::default()
            };
            client.update_settings(&patch).await
        })
        .await?;
    tauri::async_runtime::spawn_blocking(service::restart)
        .await
        .map_err(|_| CommandError::service("the restart did not finish"))??;
    wait_for_daemon(&daemon).await;
    crate::tray::refresh(&app, &daemon).await;
    get_status(daemon).await
}

/// The `LaunchAgent`'s status and whether the daemon answers.
#[tauri::command]
pub async fn daemon_status(daemon: Shared<'_>) -> Result<DaemonStatus, CommandError> {
    let service = tauri::async_runtime::spawn_blocking(service::status)
        .await
        .map_err(|_| CommandError::service("the service status could not be read"))?;
    Ok(DaemonStatus { service, reachable: daemon.reachable().await })
}

/// Registers the `LaunchAgent`, which starts the daemon now and at login.
#[tauri::command]
pub async fn start_daemon<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
) -> Result<DaemonStatus, CommandError> {
    tauri::async_runtime::spawn_blocking(service::start)
        .await
        .map_err(|_| CommandError::service("the service did not start"))??;
    wait_for_daemon(&daemon).await;
    crate::shortcut::load(&app, &daemon).await;
    crate::tray::refresh(&app, &daemon).await;
    daemon_status(daemon).await
}

/// Unregisters the `LaunchAgent`, which stops the daemon. Recording stops.
#[tauri::command]
pub async fn stop_daemon<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
) -> Result<DaemonStatus, CommandError> {
    tauri::async_runtime::spawn_blocking(service::stop)
        .await
        .map_err(|_| CommandError::service("the service did not stop"))??;
    crate::tray::refresh(&app, &daemon).await;
    daemon_status(daemon).await
}

/// Opens System Settings at Login Items, where the agent may need approval.
#[tauri::command]
pub fn open_login_items() {
    service::open_login_items();
}

/// Opens one of the fixed links. The webview names it; it cannot pass a URL.
#[tauri::command]
pub fn open_link(link: Link) -> Result<(), CommandError> {
    crate::links::open(link)
}

async fn wait_for_daemon(daemon: &Daemon) {
    let deadline = tokio::time::Instant::now() + RESTART_WAIT;
    // Give launchd a moment to stop the old process before pinging.
    tokio::time::sleep(Duration::from_millis(500)).await;
    while tokio::time::Instant::now() < deadline {
        if daemon.reachable().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Full health: state, reasons, permissions, pause, and metrics.
#[tauri::command]
pub async fn get_health(daemon: Shared<'_>) -> Result<Health, CommandError> {
    daemon.call(|client| async move { client.health().await }).await
}

/// Most frames one day index returns.
pub const DAY_CAP: usize = 20_000;
/// Longest window title kept in a day index row.
const DAY_TITLE: usize = 160;
/// How often a rate-limited page is retried before the index gives up.
const PAGE_RETRIES: u32 = 50;

/// One frame in a day index: enough to draw the scrubber and the filmstrip.
#[derive(Debug, Clone, Serialize)]
pub struct DayFrame {
    /// Frame id.
    pub id: i64,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// App display name.
    pub app: String,
    /// Window title, shortened.
    pub title: Option<String>,
}

/// Every frame in a window, oldest first.
#[derive(Debug, Clone, Serialize)]
pub struct DayIndex {
    /// Frames, oldest first.
    pub frames: Vec<DayFrame>,
    /// True when the window held more than [`DAY_CAP`] frames; the newest are kept.
    pub truncated: bool,
}

/// All frames between `from` and `to` (at most 26 h), paged through the
/// timeline 200 at a time. Rate-limit answers are waited out.
#[tauri::command]
pub async fn timeline_day(
    daemon: Shared<'_>,
    from: i64,
    to: i64,
) -> Result<DayIndex, CommandError> {
    let (from, to) = validate::day_window(from, to)?;
    let mut frames = Vec::new();
    let mut cursor: Option<String> = None;
    let mut retries = 0;
    let truncated = loop {
        let query = SearchQuery {
            q: String::new(),
            from: Some(from),
            to: Some(to),
            app: None,
            limit: 200,
            cursor: cursor.clone(),
            mode: None,
            sources: None,
            speaker: None,
        };
        let page = match daemon
            .call(|client| {
                let query = query.clone();
                async move { client.timeline(&query).await }
            })
            .await
        {
            Err(error) if error.code == "busy" && retries < PAGE_RETRIES => {
                retries += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            other => other?,
        };
        frames.extend(page.hits.into_iter().map(|hit| DayFrame {
            id: hit.frame_id,
            ts: hit.ts,
            app: hit.app,
            title: hit.window_title.map(|title| title.chars().take(DAY_TITLE).collect()),
        }));
        if frames.len() >= DAY_CAP {
            frames.truncate(DAY_CAP);
            break true;
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break false,
        }
    };
    frames.reverse();
    Ok(DayIndex { frames, truncated })
}

/// Deletes the frames between `from` and `to` (at most 24 h). The frame
/// viewer's "Forget this minute" passes one minute.
#[tauri::command]
pub async fn forget_range(
    daemon: Shared<'_>,
    from: i64,
    to: i64,
) -> Result<Forgotten, CommandError> {
    let (from, to) = validate::forget_range(from, to)?;
    daemon
        .call(|client| async move {
            client.forget(&ForgetRequest::Range(ForgetRange { from, to })).await
        })
        .await
}

/// Data folder usage against the cap.
#[tauri::command]
pub async fn get_storage(daemon: Shared<'_>) -> Result<Storage, CommandError> {
    daemon.call(|client| async move { client.storage().await }).await
}

/// Token names the app will not revoke: its own session and the CLI's. The
/// daemon replaces them only at its next start, so revoking one would lock
/// that client out until then.
#[must_use]
pub fn protected_token(name: &str) -> bool {
    name == "desktop" || name.starts_with("cli-session")
}

/// API tokens: name, scope, and times. Never a secret.
#[tauri::command]
pub async fn list_tokens(daemon: Shared<'_>) -> Result<TokenList, CommandError> {
    daemon.call(|client| async move { client.list_tokens().await }).await
}

/// Revokes one token. The app's and the CLI's session tokens are refused.
#[tauri::command]
pub async fn revoke_token(daemon: Shared<'_>, id: i64) -> Result<Revoked, CommandError> {
    let id = validate::token_id(id)?;
    let tokens = daemon.call(|client| async move { client.list_tokens().await }).await?;
    let Some(token) = tokens.tokens.iter().find(|token| token.id == id) else {
        return Err(CommandError { code: "not_found", message: "no such token".to_owned() });
    };
    if protected_token(&token.name) {
        return Err(CommandError::invalid(
            "this is the app's or the CLI's own session token; it cannot be revoked here",
        ));
    }
    daemon.call(|client| async move { client.revoke_token(id).await }).await
}

/// The privacy and retention settings the Privacy screen edits.
#[derive(Debug, Serialize)]
pub struct PrivacySettings {
    /// Apps never captured.
    pub excluded_bundle_ids: Vec<String>,
    /// The shipped exclusion list.
    pub default_excluded_bundle_ids: Vec<String>,
    /// Window-title globs that skip a frame.
    pub excluded_window_title_patterns: Vec<String>,
    /// `strict` or `standard`.
    pub scrub_level: ScrubLevel,
    /// Skip private browser windows.
    pub skip_private_browsing: bool,
    /// Days of history kept.
    pub keep_days: u32,
    /// Storage cap in GB.
    pub max_storage_gb: u32,
    /// Apps whose frames MCP never returns.
    pub mcp_excluded_bundle_ids: Vec<String>,
    /// The shipped MCP exclusion list.
    pub default_mcp_excluded_bundle_ids: Vec<String>,
}

/// Privacy, retention, and MCP settings.
#[tauri::command]
pub async fn get_privacy(daemon: Shared<'_>) -> Result<PrivacySettings, CommandError> {
    let settings = daemon.call(|client| async move { client.settings().await }).await?;
    Ok(PrivacySettings {
        excluded_bundle_ids: settings.privacy.excluded_bundle_ids,
        default_excluded_bundle_ids: owned(DEFAULT_EXCLUDED_BUNDLE_IDS),
        excluded_window_title_patterns: settings.privacy.excluded_window_title_patterns,
        scrub_level: settings.privacy.scrub_level,
        skip_private_browsing: settings.privacy.skip_private_browsing,
        keep_days: settings.retention.keep_days,
        max_storage_gb: settings.retention.max_storage_gb,
        mcp_excluded_bundle_ids: settings.mcp.excluded_bundle_ids,
        default_mcp_excluded_bundle_ids: owned(DEFAULT_MCP_EXCLUDED_BUNDLE_IDS),
    })
}

fn owned(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// A change to privacy, retention, or MCP settings. Absent fields stay.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivacyUpdate {
    /// Replaces the exclusion list.
    pub excluded_bundle_ids: Option<Vec<String>>,
    /// Replaces the window-title patterns.
    pub excluded_window_title_patterns: Option<Vec<String>>,
    /// `strict` or `standard`.
    pub scrub_level: Option<ScrubLevel>,
    /// Skip private browser windows.
    pub skip_private_browsing: Option<bool>,
    /// Days of history kept.
    pub keep_days: Option<u32>,
    /// Storage cap in GB.
    pub max_storage_gb: Option<u32>,
    /// Replaces the MCP exclusion list.
    pub mcp_excluded_bundle_ids: Option<Vec<String>>,
}

/// Checks an update and turns it into the daemon's patch.
///
/// # Errors
///
/// [`CommandError::invalid`] for the first value out of bounds.
pub fn privacy_patch(
    update: PrivacyUpdate,
    confirm_weaken: bool,
) -> Result<SettingsPatch, CommandError> {
    let PrivacyUpdate {
        excluded_bundle_ids,
        excluded_window_title_patterns,
        scrub_level,
        skip_private_browsing,
        keep_days,
        max_storage_gb,
        mcp_excluded_bundle_ids,
    } = update;
    let privacy = PrivacyPatch {
        excluded_bundle_ids: excluded_bundle_ids.map(validate::excluded_apps).transpose()?,
        excluded_window_title_patterns: excluded_window_title_patterns
            .map(validate::title_patterns)
            .transpose()?,
        skip_private_browsing,
        scrub_level,
        ..PrivacyPatch::default()
    };
    let retention = RetentionPatch {
        keep_days: keep_days.map(validate::keep_days).transpose()?,
        max_storage_gb: max_storage_gb.map(validate::storage_cap).transpose()?,
    };
    let mcp = McpPatch {
        excluded_bundle_ids: mcp_excluded_bundle_ids.map(validate::excluded_apps).transpose()?,
    };
    let any_privacy = privacy.excluded_bundle_ids.is_some()
        || privacy.excluded_window_title_patterns.is_some()
        || privacy.skip_private_browsing.is_some()
        || privacy.scrub_level.is_some();
    let any_retention = retention.keep_days.is_some() || retention.max_storage_gb.is_some();
    if !any_privacy && !any_retention && mcp.excluded_bundle_ids.is_none() {
        return Err(CommandError::invalid("nothing to change"));
    }
    Ok(SettingsPatch {
        confirm_weaken,
        privacy: any_privacy.then_some(privacy),
        retention: any_retention.then_some(retention),
        mcp: mcp.excluded_bundle_ids.is_some().then_some(mcp),
        ..SettingsPatch::default()
    })
}

/// Applies a privacy change. A weaker setting answers `needs_confirmation`
/// unless the user confirmed it in the UI.
#[tauri::command]
pub async fn update_privacy(
    daemon: Shared<'_>,
    update: PrivacyUpdate,
    confirm_weaken: bool,
) -> Result<PrivacySettings, CommandError> {
    let patch = Arc::new(privacy_patch(update, confirm_weaken)?);
    daemon
        .call(|client| {
            let patch = Arc::clone(&patch);
            async move { client.update_settings(&patch).await }
        })
        .await?;
    get_privacy(daemon).await
}

/// Running and installed apps for the exclusion pickers.
#[tauri::command]
pub async fn app_catalog() -> Result<Vec<crate::apps::CatalogApp>, CommandError> {
    tauri::async_runtime::spawn_blocking(crate::apps::catalog)
        .await
        .map_err(|_| CommandError::service("the app list could not be read"))
}

/// Destroys the master key and every captured byte. The UI asks twice and
/// sends the typed phrase. The daemon restarts with capture off.
#[tauri::command]
pub async fn delete_all_data<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
    confirm: String,
) -> Result<DeletedAll, CommandError> {
    validate::delete_phrase(&confirm)?;
    let done = daemon
        .call(|client| {
            let confirm = confirm.clone();
            async move { client.delete_all_data(&confirm).await }
        })
        .await?;
    // The secrets store went with everything else; the next call asks the
    // restarted daemon for a new bearer.
    daemon.forget_bearer().await;
    crate::tray::refresh(&app, &daemon).await;
    Ok(done)
}
