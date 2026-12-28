//! Every command the webview may call. Each one is listed in the app manifest
//! (`build.rs`) and granted in `capabilities/main.json`; nothing else is.
//!
//! Inputs are checked in [`crate::validate`] before the daemon is called.
//! Outputs are the API's response types or the small DTOs here; none carries a
//! token.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{
    AppList, CapturePatch, DeletedAll, ForgetLast, ForgetRange, ForgetRequest, Forgotten,
    FrameBoxes, FrameResponse, Health, McpPatch, PauseState, PermissionGrants, PermissionKind,
    PrivacyPatch, RetentionPatch, Revoked, ScrubLevel, SearchPage, SearchQuery, SettingsPatch,
    Storage, TestCapture, TokenList, UiPatch, DEFAULT_EXCLUDED_BUNDLE_IDS,
    DEFAULT_MCP_EXCLUDED_BUNDLE_IDS,
};
use aftersight_api::{
    AskEvent, ChatDoneEvent, ChatHistoryDeleted, ChatSessionDeleted, ChatSessionDetail,
    ChatSessionList, HealthIndex, LlmChoice, LlmModelList, ModelList, Reindexed, SearchPatch,
};
use aftersight_api::{
    AudioConsentRequest, AudioConsentWindow, AudioGrants, AudioMode, AudioModeRequest, AudioPatch,
    AudioPermissionKind, AudioPreviewBody, AudioStatus, ConsentAckList, JurisdictionList,
    JurisdictionRequest, Meeting, MeetingCloudStt, MeetingCloudSttRequest, MeetingDecision,
    MeetingDecisionResult, MeetingNoticeLevel,
    MeetingNoticeRequest, MuteState, SpeakerCard, SpeakerRenamed, SpeakersMerged,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Runtime, State};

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
    /// Days audio files are kept.
    pub keep_audio_days: u32,
    /// Days screen history is kept. Audio cannot be kept longer.
    pub keep_days: u32,
    /// Record what the Mac plays.
    pub system_audio: bool,
    /// Keep voiceprints across meetings.
    pub remember_speakers: bool,
    /// The biometric notice version the user has acknowledged. 0 is none.
    pub biometric_notice_version: u32,
    /// `default` or `selected` (specific devices, hashes not shown).
    pub devices: String,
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
            client
                .forget(&ForgetRequest::Last(ForgetLast { last_minutes, delete_cited_chats: None }))
                .await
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
        keep_audio_days: settings.audio.keep_audio_days,
        keep_days: settings.retention.keep_days,
        system_audio: settings.audio.system_audio,
        remember_speakers: settings.audio.remember_speakers,
        biometric_notice_version: settings.consent.biometric_notice_version,
        devices: match settings.audio.devices {
            aftersight_api::AudioDevices::Default => "default".to_owned(),
            aftersight_api::AudioDevices::List(_) => "selected".to_owned(),
        },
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
                audio: Some(AudioPatch {
                    excluded_bundle_ids_audio: Some(ids.clone()),
                    ..AudioPatch::default()
                }),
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

/// The meeting banner's "Transcribe this meeting in the cloud" switch
/// (P2-14). `meeting` is the meeting the banner shows; the daemon refuses
/// another. Turning it on needs `warning_acknowledged` the first time for
/// each provider.
#[tauri::command]
pub async fn meeting_cloud_stt(
    daemon: Shared<'_>,
    meeting: i64,
    enabled: bool,
    warning_acknowledged: bool,
) -> Result<MeetingCloudStt, CommandError> {
    let request = MeetingCloudSttRequest { meeting, enabled, warning_acknowledged };
    daemon.call(|client| async move { client.meeting_cloud_stt(request).await }).await
}

/// How many pages of 200 a desktop command will follow.
const MEETING_PAGES: u32 = 20;

/// Meetings in a window of at most a year. Captured titles are untrusted.
#[derive(Debug, Serialize)]
pub struct MeetingPage {
    /// Always true: titles are captured text.
    pub untrusted: bool,
    /// Newest first, as the daemon returns them.
    pub meetings: Vec<Meeting>,
}

/// One transcript turn, with the audio chunk it was said in when one remains.
#[derive(Debug, Serialize)]
pub struct MeetingTurn {
    /// Transcript segment id.
    pub id: i64,
    /// Unix milliseconds.
    pub start_ts: i64,
    /// Unix milliseconds.
    pub end_ts: i64,
    /// Scrubbed text.
    pub text: String,
    /// Speaker id, when diarization knows.
    pub speaker_id: Option<i64>,
    /// Display name. `Speaker` when none was stored.
    pub speaker_label: String,
    /// Audio chunk id, when the audio is still kept.
    pub chunk: Option<i64>,
}

/// A meeting, its turns, and the speakers who appear in them.
#[derive(Debug, Serialize)]
pub struct MeetingView {
    /// Always true.
    pub untrusted: bool,
    /// The meeting.
    pub meeting: Meeting,
    /// Oldest first.
    pub turns: Vec<MeetingTurn>,
    /// Speakers named by the turns.
    pub speakers: Vec<SpeakerCard>,
}

/// Audio settings the screen can change without the consent routes.
#[derive(Debug, Deserialize)]
pub struct AudioSettingsUpdate {
    /// Days to keep audio files.
    pub keep_audio_days: Option<u32>,
    /// Record what the Mac plays.
    pub system_audio: Option<bool>,
    /// Keep voiceprints across meetings.
    pub remember_speakers: Option<bool>,
    /// The user read the biometric notice.
    #[serde(default)]
    pub acknowledge_biometric: bool,
    /// `"default"` selects the system input.
    pub devices: Option<String>,
    /// The user confirmed a change that keeps more audio.
    #[serde(default)]
    pub confirm_weaken: bool,
}

/// Meetings whose start falls in `[from, to]`, at most a year.
#[tauri::command]
pub async fn list_meetings(
    daemon: Shared<'_>,
    from: i64,
    to: i64,
) -> Result<MeetingPage, CommandError> {
    let span =
        to.checked_sub(from).ok_or_else(|| CommandError::invalid("the time range is invalid"))?;
    if from < 0 || span > 366 * 86_400_000 {
        return Err(CommandError::invalid("the meeting list covers at most a year"));
    }
    let mut meetings = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MEETING_PAGES {
        let page_cursor = cursor.clone();
        let page =
            daemon
                .call(move |client| {
                    let page_cursor = page_cursor.clone();
                    async move {
                        client.meetings(Some(from), Some(to), 200, page_cursor.as_deref()).await
                    }
                })
                .await?;
        let done = page.next.is_none();
        meetings.extend(page.meetings);
        cursor = page.next;
        if done {
            break;
        }
    }
    Ok(MeetingPage { untrusted: true, meetings })
}

/// One meeting: every turn, the chunk each turn plays, and its speakers.
#[tauri::command]
pub async fn get_meeting(daemon: Shared<'_>, id: i64) -> Result<MeetingView, CommandError> {
    let id = validate::frame_id(id)?;
    let mut turns_raw = Vec::new();
    let mut meeting = None;
    let mut cursor: Option<String> = None;
    for _ in 0..MEETING_PAGES {
        let page_cursor = cursor.clone();
        let page = daemon
            .call(move |client| {
                let page_cursor = page_cursor.clone();
                async move { client.meeting(id, 200, page_cursor.as_deref()).await }
            })
            .await?;
        meeting = Some(page.meeting);
        let done = page.next.is_none();
        turns_raw.extend(page.turns);
        cursor = page.next;
        if done {
            break;
        }
    }
    let meeting = meeting.ok_or_else(|| CommandError::invalid("the meeting was not found"))?;
    let started = meeting.started_at;
    let end = meeting.ended_at.unwrap_or(started);
    let mut chunks = HashMap::new();
    cursor = None;
    for _ in 0..MEETING_PAGES {
        let page_cursor = cursor.clone();
        let page = daemon
            .call(move |client| {
                let page_cursor = page_cursor.clone();
                async move {
                    client
                        .transcripts(
                            "",
                            Some(started),
                            Some(end),
                            None,
                            200,
                            page_cursor.as_deref(),
                        )
                        .await
                }
            })
            .await?;
        let done = page.next.is_none();
        for hit in page.hits {
            if hit.meeting == Some(id) {
                chunks.insert(hit.id, hit.chunk);
            }
        }
        cursor = page.next;
        if done {
            break;
        }
    }
    let turns = turns_raw
        .into_iter()
        .map(|turn| MeetingTurn {
            id: turn.id,
            start_ts: turn.start_ts,
            end_ts: turn.end_ts,
            speaker_id: turn.speaker.as_ref().map(|speaker| speaker.id),
            speaker_label: turn
                .speaker
                .map_or_else(|| "Speaker".to_owned(), |speaker| speaker.label),
            chunk: chunks.get(&turn.id).copied().flatten(),
            text: turn.text,
        })
        .collect::<Vec<_>>();
    let cards = daemon.call(|client| async move { client.speakers().await }).await?;
    let speakers = cards
        .speakers
        .into_iter()
        .filter(|card| turns.iter().any(|turn| turn.speaker_id == Some(card.id)))
        .collect();
    Ok(MeetingView { untrusted: true, meeting, turns, speakers })
}

/// Deletes one meeting after the user confirms. In-progress meetings stay.
#[tauri::command]
pub async fn forget_meeting(
    daemon: Shared<'_>,
    id: i64,
    confirm: bool,
) -> Result<MeetingDecisionResult, CommandError> {
    let id = validate::frame_id(id)?;
    if !confirm {
        return Err(CommandError::invalid("Confirm before forgetting a meeting."));
    }
    daemon.call(move |client| async move { client.forget_meeting(id).await }).await
}

/// Renames a speaker. The label is 1 to 64 characters, with no controls.
#[tauri::command]
pub async fn rename_speaker(
    daemon: Shared<'_>,
    id: i64,
    label: String,
) -> Result<SpeakerRenamed, CommandError> {
    let id = validate::frame_id(id)?;
    let label = speaker_label(&label)?;
    daemon
        .call(move |client| {
            let label = label.clone();
            async move { client.rename_speaker(id, Some(label.as_str())).await }
        })
        .await
}

/// Merges two speakers. `merge` is deleted and its turns use `keep`.
#[tauri::command]
pub async fn merge_speakers(
    daemon: Shared<'_>,
    keep: i64,
    merge: i64,
) -> Result<SpeakersMerged, CommandError> {
    let keep = validate::frame_id(keep)?;
    let merge = validate::frame_id(merge)?;
    if keep == merge {
        return Err(CommandError::invalid("Pick two different speakers."));
    }
    daemon.call(move |client| async move { client.merge_speakers(keep, merge).await }).await
}

/// The scrubbed 10-second check shown before audio is turned on.
#[tauri::command]
pub async fn audio_preview(daemon: Shared<'_>) -> Result<AudioPreviewBody, CommandError> {
    daemon.call(|client| async move { client.audio_preview().await }).await
}

/// Consent acknowledgements: kind, jurisdiction, version, and date.
#[tauri::command]
pub async fn list_consent_acks(daemon: Shared<'_>) -> Result<ConsentAckList, CommandError> {
    daemon.call(|client| async move { client.audio_consents().await }).await
}

/// Saves audio retention, system audio, devices, and speaker memory.
#[tauri::command]
pub async fn update_audio_settings(
    daemon: Shared<'_>,
    update: AudioSettingsUpdate,
) -> Result<DesktopSettings, CommandError> {
    if let Some(days) = update.keep_audio_days {
        if !(1..=365).contains(&days) {
            return Err(CommandError::invalid("Audio is kept from 1 to 365 days."));
        }
    }
    if update.devices.as_ref().is_some_and(|devices| devices != "default") {
        return Err(CommandError::invalid(
            "Only the system default microphone can be chosen here.",
        ));
    }
    if update.remember_speakers == Some(true) && !update.acknowledge_biometric {
        return Err(CommandError::invalid(
            "Read the biometric notice before remembering speakers.",
        ));
    }
    let confirm_weaken = update.confirm_weaken;
    let keep_audio_days = update.keep_audio_days;
    let system_audio = update.system_audio;
    let remember_speakers = update.remember_speakers;
    let acknowledge = update.acknowledge_biometric;
    let devices = update.devices;
    daemon
        .call(move |client| {
            let patch = SettingsPatch {
                confirm_weaken,
                audio: Some(AudioPatch {
                    keep_audio_days,
                    system_audio,
                    remember_speakers,
                    acknowledge_biometric: acknowledge.then_some(true),
                    devices: devices.clone(),
                    ..AudioPatch::default()
                }),
                ..SettingsPatch::default()
            };
            async move { client.update_settings(&patch).await }
        })
        .await?;
    get_settings(daemon).await
}

/// A speaker name the user typed: 1 to 64 characters, no control characters.
fn speaker_label(label: &str) -> Result<String, CommandError> {
    let label = label.trim();
    let length = label.chars().count();
    if !(1..=64).contains(&length) {
        return Err(CommandError::invalid("Use 1 to 64 characters."));
    }
    if label.chars().any(char::is_control) {
        return Err(CommandError::invalid("The name cannot contain control characters."));
    }
    Ok(label.to_owned())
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
            client
                .forget(&ForgetRequest::Range(ForgetRange { from, to, delete_cited_chats: None }))
                .await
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
        shred_text_over_cap: None,
    };
    let mcp = McpPatch {
        excluded_bundle_ids: mcp_excluded_bundle_ids.map(validate::excluded_apps).transpose()?,
        share_speaker_names: None,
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
    remove_models: bool,
) -> Result<DeletedAll, CommandError> {
    validate::delete_phrase(&confirm)?;
    let done = daemon
        .call(|client| {
            let confirm = confirm.clone();
            async move { client.delete_all_data_with(&confirm, remove_models).await }
        })
        .await?;
    // The secrets store went with everything else; the next call asks the
    // restarted daemon for a new bearer.
    daemon.forget_bearer().await;
    crate::tray::refresh(&app, &daemon).await;
    Ok(done)
}

/// What an export wrote. Vectors and speaker embeddings are never included.
#[derive(Debug, Serialize)]
pub struct ExportResult {
    /// Audit row that recorded the export.
    pub audit_id: i64,
    /// Scrubbed transcript files.
    pub transcripts: u64,
    /// Decrypted Ogg/Opus files. Zero unless `include_audio` was set.
    pub audio: u64,
    /// Frame JSON files.
    pub frames: u64,
}

/// Writes a decrypted export. The directory must not already exist.
///
/// Transcripts are scrubbed plain text and JSON. Audio is optional and is
/// warned about by the caller. Embeddings are not requested and not written.
#[tauri::command]
pub async fn export_history(
    daemon: Shared<'_>,
    from: i64,
    to: i64,
    out: String,
    include_audio: bool,
) -> Result<ExportResult, CommandError> {
    if from > to {
        return Err(CommandError::invalid("from is after to"));
    }
    let out = std::path::PathBuf::from(&out);
    if !out.is_absolute()
        || out.components().any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(CommandError::invalid("the export directory must be an absolute path"));
    }
    std::fs::create_dir(&out)
        .map_err(|_| CommandError::invalid("the export directory could not be created"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| CommandError::invalid("the export directory mode could not be set"))?;
    }
    daemon
        .call(|client| {
            let out = out.clone();
            async move { write_export(&client, from, to, &out, include_audio).await }
        })
        .await
}

async fn write_export(
    client: &aftersight_api::LocalClient,
    from: i64,
    to: i64,
    out: &std::path::Path,
    include_audio: bool,
) -> Result<ExportResult, aftersight_api::ClientError> {
    use aftersight_api::SearchQuery;
    let started = client.start_export(from, to, include_audio).await?;
    let mut result =
        ExportResult { audit_id: started.audit_id, transcripts: 0, audio: 0, frames: 0 };
    let mut cursor = None;
    loop {
        let page = client
            .timeline(&SearchQuery {
                q: String::new(),
                from: Some(from),
                to: Some(to),
                app: None,
                limit: 100,
                cursor: cursor.take(),
                mode: None,
                sources: None,
                speaker: None,
            })
            .await?;
        for hit in &page.hits {
            let frame = client.frame(hit.frame_id).await?;
            let bytes = serde_json::to_vec(&frame).map_err(|_| {
                aftersight_api::ClientError::Protocol("a frame could not be encoded")
            })?;
            write_export_file(&out.join(format!("frame-{}.json", hit.frame_id)), &bytes)?;
            result.frames += 1;
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    cursor = None;
    loop {
        let page =
            client.transcripts("", Some(from), Some(to), None, 100, cursor.as_deref()).await?;
        for hit in &page.hits {
            write_export_file(
                &out.join(format!("transcript-{}.txt", hit.id)),
                hit.snippet.as_bytes(),
            )?;
            let body = serde_json::json!({
                "untrusted": true,
                "id": hit.id,
                "start_ts": hit.start_ts,
                "end_ts": hit.end_ts,
                "text": hit.snippet,
            });
            let bytes = serde_json::to_vec(&body).map_err(|_| {
                aftersight_api::ClientError::Protocol("a transcript could not be encoded")
            })?;
            write_export_file(&out.join(format!("transcript-{}.json", hit.id)), &bytes)?;
            result.transcripts += 1;
            if include_audio {
                if let Some(chunk) = hit.chunk {
                    if let Ok(ogg) = client.audio_chunk(chunk).await {
                        write_export_file(&out.join(format!("audio-{chunk}.ogg")), &ogg)?;
                        result.audio += 1;
                    }
                }
            }
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(result)
}

fn write_export_file(
    path: &std::path::Path,
    bytes: &[u8],
) -> Result<(), aftersight_api::ClientError> {
    use std::io::Write;
    let mut file =
        std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|_| {
            aftersight_api::ClientError::Protocol("an export file could not be created")
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|_| {
            aftersight_api::ClientError::Protocol("an export file mode could not be set")
        })?;
    }
    file.write_all(bytes).map_err(|_| {
        aftersight_api::ClientError::Protocol("an export file could not be written")
    })?;
    Ok(())
}

/// Cancels the in-flight answer. One question at a time; the next question clears it.
#[derive(Debug)]
pub struct AskStop {
    /// Set by [`cancel_ask`].
    cancel: Arc<AtomicBool>,
}

impl Default for AskStop {
    fn default() -> Self {
        Self { cancel: Arc::new(AtomicBool::new(false)) }
    }
}

/// A question for the local model, on a new session when `session_id` is absent.
#[derive(Debug, Deserialize)]
pub struct AskRequest {
    /// An existing session. Absent starts one.
    pub session_id: Option<i64>,
    /// 1 to 2,000 characters.
    pub question: String,
    /// Minutes from UTC, for "yesterday". Pacific Standard Time is `-480`.
    pub utc_offset_minutes: i32,
}

/// The saved answer, plus the model that wrote it.
#[derive(Debug, Serialize)]
pub struct AskAnswer {
    /// The session the answer was saved in.
    pub session_id: i64,
    /// The model pinned when the session was created.
    pub model: String,
    /// The validated answer.
    pub done: ChatDoneEvent,
}

/// One piece of an answer, emitted on `chat-stream` before [`ask_chat`] returns.
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ChatStreamUpdate {
    /// Validated text.
    Token {
        /// The piece.
        text: String,
    },
    /// A source the answer cites.
    Citation {
        /// `F…` or `T…`.
        id: String,
        /// `frame` or `transcript`.
        kind: String,
        /// Frame or transcript id.
        source_id: i64,
        /// Unix milliseconds, when the event has one.
        ts: Option<i64>,
    },
}

/// What `GET /v1/models` and the Ollama list are not: the search index settings.
#[derive(Debug, Serialize)]
pub struct SearchSettingsView {
    /// Vectors are built and queried.
    pub semantic_enabled: bool,
    /// Embedding model id.
    pub embed_model: String,
    /// Most vectors kept.
    pub max_vectors: u64,
    /// Index progress from health. Counts only.
    pub index: Option<HealthIndex>,
}

/// A search-settings change. Raising the cap or turning meaning search on needs confirmation.
#[derive(Debug, Deserialize)]
pub struct SearchSettingsUpdate {
    /// Build and query the local vector index.
    pub semantic_enabled: bool,
    /// Embedding model id, or `"default"`.
    pub embed_model: String,
    /// Most vectors kept, from 1,000 to 50,000,000.
    pub max_vectors: u64,
    /// The user confirmed a change that keeps more derived data.
    pub confirm_weaken: bool,
}

/// The loopback and process check for Ollama, as a sentence.
#[derive(Debug, Serialize)]
pub struct LlmCheck {
    /// The daemon reached an Ollama process on a loopback address.
    pub ok: bool,
    /// What the check found.
    pub detail: String,
}

/// Sessions, newest first.
#[tauri::command]
pub async fn list_chat_sessions(daemon: Shared<'_>) -> Result<ChatSessionList, CommandError> {
    daemon.call(|client| async move { client.chat_sessions().await }).await
}

/// One session and its saved messages.
#[tauri::command]
pub async fn open_chat_session(
    daemon: Shared<'_>,
    id: i64,
) -> Result<ChatSessionDetail, CommandError> {
    if id <= 0 {
        return Err(CommandError::invalid("the session id must be positive"));
    }
    daemon.call(move |client| async move { client.chat_session(id).await }).await
}

/// Deletes one session and its messages.
#[tauri::command]
pub async fn delete_chat_session(
    daemon: Shared<'_>,
    id: i64,
) -> Result<ChatSessionDeleted, CommandError> {
    if id <= 0 {
        return Err(CommandError::invalid("the session id must be positive"));
    }
    daemon.call(move |client| async move { client.delete_chat_session(id).await }).await
}

/// Deletes every chat session.
#[tauri::command]
pub async fn delete_chat_history(daemon: Shared<'_>) -> Result<ChatHistoryDeleted, CommandError> {
    daemon.call(|client| async move { client.delete_chat_history().await }).await
}

/// Stops the answer that is streaming. Safe when nothing is streaming.
#[tauri::command]
pub fn cancel_ask(stop: State<'_, AskStop>) {
    stop.cancel.store(true, Ordering::Relaxed);
}

/// Asks the model chosen in settings. Tokens and citations are `chat-stream` events.
///
/// The returned value is the saved answer. `cancel_ask` stops the stream.
#[tauri::command]
pub async fn ask_chat<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
    stop: State<'_, AskStop>,
    request: AskRequest,
) -> Result<AskAnswer, CommandError> {
    let chars = request.question.chars().count();
    if chars == 0 || chars > 2_000 {
        return Err(CommandError::invalid("a question is 1 to 2000 characters"));
    }
    if request.question.chars().any(char::is_control) {
        return Err(CommandError::invalid("the question has control characters"));
    }
    if !(-840..=840).contains(&request.utc_offset_minutes) {
        return Err(CommandError::invalid("the time offset is out of range"));
    }
    if request.session_id.is_some_and(|id| id <= 0) {
        return Err(CommandError::invalid("the session id must be positive"));
    }
    stop.cancel.store(false, Ordering::Relaxed);
    let flag = Arc::clone(&stop.cancel);
    let question = request.question;
    let offset = request.utc_offset_minutes;
    let session = request.session_id;
    let answered = daemon
        .call(move |client| {
            let app = app.clone();
            let flag = Arc::clone(&flag);
            let question = question.clone();
            async move {
                let (id, model) = if let Some(id) = session {
                    let detail = client.chat_session(id).await?;
                    (detail.session.id, detail.session.model)
                } else {
                    let created = client.create_chat_session().await?;
                    (created.id, created.model)
                };
                let done = client
                    .ask_existing(id, &question, offset, |event| {
                        if flag.load(Ordering::Relaxed) {
                            return Err(());
                        }
                        let update = match event {
                            AskEvent::Token(text) => ChatStreamUpdate::Token { text },
                            AskEvent::Citation { id, kind, source_id, ts } => {
                                ChatStreamUpdate::Citation { id, kind, source_id, ts }
                            }
                        };
                        let _ = app.emit("chat-stream", &update);
                        if flag.load(Ordering::Relaxed) {
                            Err(())
                        } else {
                            Ok(())
                        }
                    })
                    .await?;
                Ok(AskAnswer { session_id: id, model, done })
            }
        })
        .await;
    match answered {
        Err(error) if error.message == "stopped" => {
            Err(CommandError { code: "rejected", message: "the answer was stopped".to_owned() })
        }
        other => other,
    }
}

/// The signed model manifest: size, licence, RAM, and whether a verified copy is installed.
#[tauri::command]
pub async fn list_models(daemon: Shared<'_>) -> Result<ModelList, CommandError> {
    daemon.call(|client| async move { client.models().await }).await
}

/// Installs one manifest model. Progress is a `model-install` event.
#[tauri::command]
pub async fn install_model<R: Runtime>(
    app: AppHandle<R>,
    daemon: Shared<'_>,
    id: String,
) -> Result<(), CommandError> {
    if !catalog_id_ok(&id) {
        return Err(CommandError::invalid("the model id is invalid"));
    }
    daemon
        .call(move |client| {
            let app = app.clone();
            let id = id.clone();
            async move {
                client
                    .install_model(&id, move |event| {
                        let _ = app.emit("model-install", event);
                    })
                    .await
            }
        })
        .await
}

/// Removes one installed manifest model.
#[tauri::command]
pub async fn remove_model(
    daemon: Shared<'_>,
    id: String,
) -> Result<aftersight_api::ModelRemoved, CommandError> {
    if !catalog_id_ok(&id) {
        return Err(CommandError::invalid("the model id is invalid"));
    }
    daemon
        .call(move |client| {
            let id = id.clone();
            async move { client.remove_model(&id).await }
        })
        .await
}

/// Models Ollama already has. Nothing is downloaded.
#[tauri::command]
pub async fn list_llm_models(daemon: Shared<'_>) -> Result<LlmModelList, CommandError> {
    daemon.call(|client| async move { client.llm_models().await }).await
}

/// Pins the chat model to an installed name and the digest Ollama reported.
#[tauri::command]
pub async fn select_llm_model(
    daemon: Shared<'_>,
    choice: LlmChoice,
) -> Result<LlmChoice, CommandError> {
    if !embed_model_ok(&choice.name) || !digest_ok(&choice.digest) {
        return Err(CommandError::invalid("the model name or digest is not valid"));
    }
    let name = choice.name;
    let digest = choice.digest;
    daemon
        .call(move |client| {
            let name = name.clone();
            let digest = digest.clone();
            async move { client.select_llm(&LlmChoice { name, digest }).await }
        })
        .await
}

/// Asks the daemon whether Ollama is a local process on a loopback address.
#[tauri::command]
pub async fn check_llm(daemon: Shared<'_>) -> Result<LlmCheck, CommandError> {
    match daemon.call(|client| async move { client.llm_models().await }).await {
        Ok(_) => Ok(LlmCheck {
            ok: true,
            detail: "Ollama is on this Mac and only accepts connections from this Mac.".to_owned(),
        }),
        Err(error) => Ok(LlmCheck { ok: false, detail: error.message }),
    }
}

/// Semantic search: on or off, the embed model, the vector cap, and index progress.
#[tauri::command]
pub async fn get_search_settings(daemon: Shared<'_>) -> Result<SearchSettingsView, CommandError> {
    let settings = daemon.call(|client| async move { client.settings().await }).await?;
    let health = daemon.call(|client| async move { client.health().await }).await?;
    Ok(SearchSettingsView {
        semantic_enabled: settings.search.semantic_enabled,
        embed_model: settings.search.embed_model,
        max_vectors: settings.search.max_vectors,
        index: health.index,
    })
}

/// Saves semantic search settings. A weaker change needs `confirm_weaken`.
#[tauri::command]
pub async fn update_search_settings(
    daemon: Shared<'_>,
    update: SearchSettingsUpdate,
) -> Result<SearchSettingsView, CommandError> {
    if !embed_model_ok(&update.embed_model) {
        return Err(CommandError::invalid(
            "the embed model id must be 1 to 128 letters, digits, or . _ - : /",
        ));
    }
    if !aftersight_config_range(update.max_vectors) {
        return Err(CommandError::invalid("the vector cap must be from 1000 to 50000000"));
    }
    daemon
        .call(move |client| {
            let embed_model = update.embed_model.clone();
            let semantic_enabled = update.semantic_enabled;
            let max_vectors = update.max_vectors;
            let confirm_weaken = update.confirm_weaken;
            async move {
                let patch = SettingsPatch {
                    confirm_weaken,
                    search: Some(SearchPatch {
                        semantic_enabled: Some(semantic_enabled),
                        embed_model: Some(embed_model),
                        max_vectors: Some(max_vectors),
                    }),
                    ..SettingsPatch::default()
                };
                let settings = client.update_settings(&patch).await?;
                let health = client.health().await?;
                Ok(SearchSettingsView {
                    semantic_enabled: settings.search.semantic_enabled,
                    embed_model: settings.search.embed_model,
                    max_vectors: settings.search.max_vectors,
                    index: health.index,
                })
            }
        })
        .await
}

/// Drops the semantic index so it can be built again. The user confirms first.
#[tauri::command]
pub async fn rebuild_index(daemon: Shared<'_>) -> Result<Reindexed, CommandError> {
    daemon.call(|client| async move { client.reindex().await }).await
}

fn aftersight_config_range(max_vectors: u64) -> bool {
    (1_000..=50_000_000).contains(&max_vectors)
}

fn embed_model_ok(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'/')
        })
}

fn digest_ok(digest: &str) -> bool {
    digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn catalog_id_ok(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    bytes.len() <= 64
        && !id.contains("..")
        && first.is_ascii_alphanumeric()
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
}
