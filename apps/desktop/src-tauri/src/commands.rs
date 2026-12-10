//! Every command the webview may call. Each one is listed in the app manifest
//! (`build.rs`) and granted in `capabilities/main.json`; nothing else is.
//!
//! Inputs are checked in [`crate::validate`] before the daemon is called.
//! Outputs are the API's response types or the small DTOs here; none carries a
//! token.

use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{
    AppList, CapturePatch, ForgetLast, ForgetRequest, Forgotten, FrameResponse, PauseState,
    PermissionGrants, PermissionKind, PrivacyPatch, SearchPage, SettingsPatch, TestCapture,
    UiPatch, DEFAULT_EXCLUDED_BUNDLE_IDS,
};
use serde::Serialize;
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
    crate::shortcut::apply(&app, &shortcut)?;
    get_settings(daemon).await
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
