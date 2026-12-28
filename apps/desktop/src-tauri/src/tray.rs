//! The menu-bar icon: Recording, Paused, Degraded, or Faulted, with the reason,
//! and Pause 15 min, Pause 1 h, Resume, Mute audio, Forget last 15 min, Open,
//! and Quit.
//!
//! The network line shows Offline mode and the kill switch (P2-11), and
//! "Stop all network activity" calls `POST /v1/egress/panic-stop` at once:
//! stopping is always safe, so it asks nothing. Turning Offline mode off
//! again is an admin change made in the window, not from the tray.
//!
//! Audio has its own state (Prompt 12): whenever audio can be kept the icon
//! carries a waveform badge, whatever the screen state. It cannot be hidden
//! while audio is on (`ui.show_menu_bar_indicator`, AS-CONFIG-051).
//!
//! Health is polled from the daemon every few seconds and also sent to the
//! webview as the `health` event. Forget is destructive, so the tray item opens
//! the window at a confirmation dialog instead of deleting at once.

use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{AudioStatus, Health, HealthReasonName, HealthStateName};
use serde::Serialize;
use tauri::image::Image;
use tauri::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::daemon::Daemon;

/// How often the tray asks the daemon for health.
pub const POLL: Duration = Duration::from_secs(5);
/// Event the webview listens to for health changes.
pub const HEALTH_EVENT: &str = "health";
/// Event that asks the webview to show the Forget confirmation.
pub const FORGET_EVENT: &str = "confirm-forget";
/// The tray asked to stop the meeting in progress. The window confirms it.
pub const DONT_RECORD_EVENT: &str = "confirm-dont-record";

const TRAY_ID: &str = "aftersight";

/// What the icon shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrayState {
    /// Frames are being captured.
    Recording,
    /// The user paused, or capture is off.
    Paused,
    /// Capture runs with a problem.
    Degraded,
    /// Capture stopped on an error, or the daemon is not reachable.
    Faulted,
}

/// The audio part of the icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrayAudio {
    /// Audio is off.
    Off,
    /// Audio can be kept: the waveform badge is shown.
    Live,
    /// Audio is on but muted (⌥⌘M): nothing is kept.
    Muted,
}

impl TrayAudio {
    /// From the daemon's audio state; `None` when it did not answer.
    #[must_use]
    pub fn from_status(status: Option<&AudioStatus>) -> Self {
        match status {
            Some(status) if status.recording_possible => Self::Live,
            Some(status) if status.enabled && status.muted => Self::Muted,
            // Unknown is shown as off only when the daemon is unreachable,
            // and then nothing is recording.
            _ => Self::Off,
        }
    }
}

/// Offline mode and the kill switch, as the tray shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrayNetwork {
    /// The daemon did not say.
    Unknown,
    /// Offline mode: only downloads and update checks you start leave.
    Offline,
    /// Offline mode is off.
    Online,
    /// "Stop all network activity" is set: nothing leaves.
    Stopped,
}

impl TrayNetwork {
    /// From the daemon's egress state; `None` when it did not answer.
    #[must_use]
    pub const fn from_state(state: Option<&aftersight_api::EgressState>) -> Self {
        match state {
            None => Self::Unknown,
            Some(state) if state.stopped => Self::Stopped,
            Some(state) if state.offline => Self::Offline,
            Some(_) => Self::Online,
        }
    }

    const fn line(self) -> &'static str {
        match self {
            Self::Unknown => "Network: unknown",
            Self::Offline => "Network: Offline mode",
            Self::Online => "Network: Offline mode is off",
            Self::Stopped => "Network: all activity stopped",
        }
    }
}

/// Tray status, also the payload of the `health` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrayStatus {
    /// Icon state.
    pub state: TrayState,
    /// One line for the menu and tooltip.
    pub reason: String,
    /// True while a user pause is in effect.
    pub paused: bool,
    /// When the pause ends, Unix milliseconds, if it has an end.
    pub paused_until: Option<i64>,
    /// Audio state: the badge is shown while it is `Live`.
    pub audio: TrayAudio,
    /// The meeting in progress, when audio reports one.
    pub meeting: Option<i64>,
    /// Offline mode and the kill switch.
    pub network: TrayNetwork,
}

impl TrayStatus {
    /// The status when the daemon does not answer.
    #[must_use]
    pub fn unreachable() -> Self {
        Self {
            state: TrayState::Faulted,
            reason: "The Aftersight daemon is not running".to_owned(),
            paused: false,
            paused_until: None,
            audio: TrayAudio::Off,
            meeting: None,
            network: TrayNetwork::Unknown,
        }
    }

    /// The status for a health answer.
    #[must_use]
    pub fn from_health(health: &Health) -> Self {
        let paused = health.pause.paused;
        let paused_until = health.pause.until;
        let reason = health.reasons.first().map(|reason| reason_text(*reason));
        let (state, reason) = match health.state {
            HealthStateName::Faulted => {
                (TrayState::Faulted, reason.unwrap_or("Capture stopped on an error"))
            }
            _ if paused => (TrayState::Paused, "Paused by you"),
            HealthStateName::Degraded => {
                (TrayState::Degraded, reason.unwrap_or("Capture is running with a problem"))
            }
            HealthStateName::Running => (TrayState::Recording, "Recording"),
            HealthStateName::Starting => (TrayState::Recording, "Starting"),
            HealthStateName::Paused => {
                (TrayState::Paused, reason.unwrap_or("Paused: screen locked or asleep"))
            }
            HealthStateName::Stopped => (TrayState::Paused, reason.unwrap_or("Capture is off")),
        };
        Self {
            state,
            reason: reason.to_owned(),
            paused,
            paused_until,
            audio: TrayAudio::Off,
            meeting: None,
            network: TrayNetwork::Unknown,
        }
    }

    /// Adds the audio state.
    #[must_use]
    pub const fn with_audio(mut self, audio: TrayAudio) -> Self {
        self.audio = audio;
        self
    }

    /// Adds Offline mode and the kill switch.
    #[must_use]
    pub const fn with_network(mut self, network: TrayNetwork) -> Self {
        self.network = network;
        self
    }

    /// Adds the meeting in progress.
    #[must_use]
    pub const fn with_meeting(mut self, meeting: Option<i64>) -> Self {
        self.meeting = meeting;
        self
    }

    fn audio_line(&self) -> Option<&'static str> {
        match self.audio {
            TrayAudio::Off => None,
            TrayAudio::Live => Some("Audio: recording"),
            TrayAudio::Muted => Some("Audio: muted"),
        }
    }

    fn title(&self) -> &'static str {
        match self.state {
            TrayState::Recording => "Recording",
            TrayState::Paused => "Paused",
            TrayState::Degraded => "Degraded",
            TrayState::Faulted => "Faulted",
        }
    }
}

/// A sentence for each health reason. Never includes captured content.
#[must_use]
pub const fn reason_text(reason: HealthReasonName) -> &'static str {
    match reason {
        HealthReasonName::Stalled => "No frames recently",
        HealthReasonName::DiskLow => "Disk space is low",
        HealthReasonName::DiskFull => "The disk is full",
        HealthReasonName::DbFault => "The database reported an error",
        HealthReasonName::CrashLoop => "The daemon restarted too often",
        #[cfg(not(windows))]
        HealthReasonName::PermissionRevoked => "Screen Recording permission was removed",
        #[cfg(windows)]
        HealthReasonName::PermissionRevoked => "Screen capture is turned off in Settings",
        #[cfg(not(windows))]
        HealthReasonName::NoAx => "Accessibility is off; using text recognition",
        #[cfg(windows)]
        HealthReasonName::NoAx => "UI Automation is unavailable; using text recognition",
        HealthReasonName::CaptureWedge => "Screen capture stopped responding",
        HealthReasonName::NoOcrLanguage => "No text recognition language is installed",
        HealthReasonName::KeyUnavailable => "The encryption key is not available",
        HealthReasonName::SttFallback => "Parakeet is unavailable; transcribing with Whisper",
    }
}

/// Menu item ids.
mod item {
    pub const STATUS: &str = "status";
    pub const PAUSE_15: &str = "pause-15";
    pub const PAUSE_60: &str = "pause-60";
    pub const RESUME: &str = "resume";
    pub const MUTE: &str = "mute-audio";
    pub const DONT_RECORD: &str = "dont-record";
    pub const FORGET_15: &str = "forget-15";
    pub const STOP_NETWORK: &str = "stop-network";
    pub const OPEN: &str = "open";
    pub const QUIT: &str = "quit";
}

/// Handles to the parts of the tray that change.
pub struct Tray<R: Runtime> {
    icon: TrayIcon<R>,
    status: MenuItem<R>,
    resume: MenuItem<R>,
    audio: MenuItem<R>,
    mute: MenuItem<R>,
    dont_record: MenuItem<R>,
    network: MenuItem<R>,
    stop_network: MenuItem<R>,
    last: std::sync::Mutex<Option<TrayStatus>>,
}

/// Builds the tray and starts polling.
///
/// # Errors
///
/// When the menu or icon cannot be created.
pub fn install<R: Runtime>(app: &AppHandle<R>, daemon: Arc<Daemon>) -> tauri::Result<()> {
    let status = MenuItem::with_id(app, item::STATUS, "Starting…", false, None::<&str>)?;
    let resume = MenuItem::with_id(app, item::RESUME, "Resume", false, None::<&str>)?;
    let audio = MenuItem::with_id(app, "audio-status", "Audio: off", false, None::<&str>)?;
    let mute = MenuItem::with_id(app, item::MUTE, "Mute audio 15 min", false, Some("Alt+Super+M"))?;
    let dont_record = MenuItem::with_id(
        app,
        item::DONT_RECORD,
        "Don't record this meeting",
        false,
        None::<&str>,
    )?;
    let network =
        MenuItem::with_id(app, "network-status", "Network: unknown", false, None::<&str>)?;
    let stop_network = MenuItem::with_id(
        app,
        item::STOP_NETWORK,
        "Stop all network activity",
        true,
        None::<&str>,
    )?;
    let menu = Menu::with_items(
        app,
        &[
            &status,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, item::PAUSE_15, "Pause 15 min", true, None::<&str>)?,
            &MenuItem::with_id(app, item::PAUSE_60, "Pause 1 h", true, None::<&str>)?,
            &resume,
            &PredefinedMenuItem::separator(app)?,
            &audio,
            &mute,
            &dont_record,
            &PredefinedMenuItem::separator(app)?,
            &network,
            &stop_network,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, item::FORGET_15, "Forget last 15 min…", true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, item::OPEN, "Open Aftersight", true, None::<&str>)?,
            &MenuItem::with_id(app, item::QUIT, "Quit (recording continues)", true, None::<&str>)?,
        ],
    )?;
    let icon = TrayIconBuilder::with_id(TRAY_ID)
        .icon_templated(icon_for(TrayState::Paused, false)?)
        .tooltip("Aftersight")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(on_menu)
        .build(app)?;
    app.manage(Tray {
        icon,
        status,
        resume,
        audio,
        mute,
        dont_record,
        network,
        stop_network,
        last: std::sync::Mutex::new(None),
    });
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            refresh(&handle, &daemon).await;
            tokio::time::sleep(POLL).await;
        }
    });
    Ok(())
}

/// Asks the daemon for health now and updates the tray and the webview.
pub async fn refresh<R: Runtime>(app: &AppHandle<R>, daemon: &Daemon) {
    let status = match daemon.call(|client| async move { client.health().await }).await {
        Ok(health) => {
            let audio = daemon.call(|client| async move { client.audio_status().await }).await.ok();
            let meeting =
                audio.as_ref().and_then(|status| status.meeting.as_ref().map(|meeting| meeting.id));
            let egress =
                daemon.call(|client| async move { client.egress_status().await }).await.ok();
            TrayStatus::from_health(&health)
                .with_audio(TrayAudio::from_status(audio.as_ref()))
                .with_meeting(meeting)
                .with_network(TrayNetwork::from_state(egress.as_ref()))
        }
        Err(_) => TrayStatus::unreachable(),
    };
    show(app, status);
}

fn show<R: Runtime>(app: &AppHandle<R>, status: TrayStatus) {
    let Some(tray) = app.try_state::<Tray<R>>() else { return };
    {
        let mut last = tray.last.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.as_ref() == Some(&status) {
            return;
        }
        *last = Some(status.clone());
    }
    let line = format!("{}: {}", status.title(), status.reason);
    let _ = tray.status.set_text(&line);
    let _ = tray.resume.set_enabled(status.paused);
    let _ = tray.audio.set_text(status.audio_line().unwrap_or("Audio: off"));
    let _ = tray.mute.set_enabled(status.audio != TrayAudio::Off);
    let _ = tray.mute.set_text(if status.audio == TrayAudio::Muted {
        "Unmute audio"
    } else {
        "Mute audio 15 min"
    });
    let _ = tray.dont_record.set_enabled(status.meeting.is_some());
    let _ = tray.network.set_text(status.network.line());
    // Always clickable unless already stopped: an unknown state may still
    // have requests in flight.
    let _ = tray.stop_network.set_enabled(status.network != TrayNetwork::Stopped);
    let network = status.network.line();
    let tooltip = match status.audio_line() {
        Some(audio) => format!("Aftersight. {line}. {audio}. {network}"),
        None => format!("Aftersight. {line}. {network}"),
    };
    let _ = tray.icon.set_tooltip(Some(tooltip));
    if let Ok(icon) = icon_for(status.state, status.audio == TrayAudio::Live) {
        let _ = tray.icon.set_icon_templated(Some(icon));
    }
    let _ = app.emit(HEALTH_EVENT, &status);
}

fn icon_for(state: TrayState, audio: bool) -> tauri::Result<Image<'static>> {
    Image::from_bytes(icon_bytes(state, audio))
}

/// The icon file: the screen state, with the waveform badge while audio
/// can be kept (`scripts/make_tray_audio_icons.py` draws the badge).
const fn icon_bytes(state: TrayState, audio: bool) -> &'static [u8] {
    match (state, audio) {
        (TrayState::Recording, false) => include_bytes!("../icons/tray-recording.png"),
        (TrayState::Paused, false) => include_bytes!("../icons/tray-paused.png"),
        (TrayState::Degraded, false) => include_bytes!("../icons/tray-degraded.png"),
        (TrayState::Faulted, false) => include_bytes!("../icons/tray-faulted.png"),
        (TrayState::Recording, true) => include_bytes!("../icons/tray-recording-audio.png"),
        (TrayState::Paused, true) => include_bytes!("../icons/tray-paused-audio.png"),
        (TrayState::Degraded, true) => include_bytes!("../icons/tray-degraded-audio.png"),
        (TrayState::Faulted, true) => include_bytes!("../icons/tray-faulted-audio.png"),
    }
}

fn on_menu<R: Runtime>(app: &AppHandle<R>, event: MenuEvent) {
    let daemon = Arc::clone(app.state::<Arc<Daemon>>().inner());
    let handle = app.clone();
    match event.id().as_ref() {
        item::PAUSE_15 => pause(handle, daemon, Some(15)),
        item::PAUSE_60 => pause(handle, daemon, Some(60)),
        item::RESUME => {
            tauri::async_runtime::spawn(async move {
                let _ = daemon.call(|client| async move { client.resume().await }).await;
                refresh(&handle, &daemon).await;
            });
        }
        item::MUTE => {
            tauri::async_runtime::spawn(async move {
                let muted = daemon
                    .call(|client| async move { client.audio_status().await })
                    .await
                    .is_ok_and(|status| status.muted);
                if muted {
                    let _ =
                        daemon.call(|client| async move { client.audio_mute(false).await }).await;
                } else {
                    let _ = daemon
                        .call(|client| async move { client.audio_mute_for(true, Some(15)).await })
                        .await;
                }
                refresh(&handle, &daemon).await;
            });
        }
        item::DONT_RECORD => {
            crate::window::show_main(app);
            let _ = app.emit(DONT_RECORD_EVENT, ());
        }
        item::STOP_NETWORK => {
            tauri::async_runtime::spawn(async move {
                let _ = daemon.call(|client| async move { client.egress_panic_stop().await }).await;
                refresh(&handle, &daemon).await;
            });
        }
        item::FORGET_15 => {
            crate::window::show_main(app);
            let _ = app.emit(FORGET_EVENT, 15_u32);
        }
        item::OPEN => crate::window::show_main(app),
        item::QUIT => app.exit(0),
        _ => {}
    }
}

/// Pauses for `minutes` (or until resumed) and refreshes the tray.
pub fn pause<R: Runtime>(app: AppHandle<R>, daemon: Arc<Daemon>, minutes: Option<u32>) {
    tauri::async_runtime::spawn(async move {
        let _ = daemon.call(|client| async move { client.pause(minutes).await }).await;
        refresh(&app, &daemon).await;
    });
}

#[cfg(test)]
mod tests {
    use aftersight_api::{Health, HealthReasonName};
    use serde_json::json;

    use super::{TrayAudio, TrayState, TrayStatus};

    fn health(state: &str, reasons: &[&str], paused: bool) -> Health {
        serde_json::from_value(json!({
            "state": state, "reasons": reasons, "last_frame_persisted_at": null,
            "last_trigger_at": null, "disk_free_bytes": null, "db_ok": true,
            "permissions": { "screen_recording": true, "accessibility": true },
            "recovery": null, "healthy": true,
            "pause": { "paused": paused, "until": if paused { json!(1) } else { json!(null) } },
            "metrics": { "frames_captured": 0, "frames_skipped_same": 0,
                "frames_dropped_backpressure": 0, "ocr_runs": 0, "scrub_hits": 0,
                "db_write_errors": 0, "gate_skips": vec![0; 16] },
            "pipeline": { "triggers": 0, "coalesced_away": 0, "fanout": 0, "persisted": 0,
                "skipped": { "unchanged": 0, "paused": 0, "locked": 0, "sleeping": 0, "excluded": 0, "private_window": 0, "secure_field": 0, "rate_limited": 0, "disk": 0, "faulted": 0, "disabled": 0, "secret": 0, "protected": 0, "excluded_visible": 0 },
                "dropped": { "stage_timeout": 0, "backpressure": 0, "channel_full": 0, "fault": 0, "rejected": 0 },
                "unresolved": 0, "restarts": 0 }
        }))
        .expect("health")
    }

    #[test]
    fn each_health_maps_to_one_of_four_states_with_a_reason() {
        let running = TrayStatus::from_health(&health("running", &[], false));
        assert_eq!((running.state, running.reason.as_str()), (TrayState::Recording, "Recording"));
        let paused = TrayStatus::from_health(&health("running", &[], true));
        assert_eq!(paused.state, TrayState::Paused);
        assert_eq!(paused.paused_until, Some(1));
        let degraded = TrayStatus::from_health(&health("degraded", &["disk_low"], false));
        assert_eq!(
            (degraded.state, degraded.reason.as_str()),
            (TrayState::Degraded, "Disk space is low")
        );
        let faulted = TrayStatus::from_health(&health("faulted", &["permission_revoked"], true));
        assert_eq!(faulted.state, TrayState::Faulted, "a fault outranks a pause");
        let off = TrayStatus::from_health(&health("stopped", &[], false));
        assert_eq!((off.state, off.reason.as_str()), (TrayState::Paused, "Capture is off"));
        assert_eq!(TrayStatus::unreachable().state, TrayState::Faulted);
    }

    fn audio(enabled: bool, muted: bool) -> aftersight_api::AudioStatus {
        serde_json::from_value(json!({
            "enabled": enabled, "mode": "meetings_only", "jurisdiction": "US-CA",
            "rule": "all_party", "meeting_notice": "by_jurisdiction", "muted": muted,
            "recording_possible": enabled && !muted, "models": "ready",
            "consent_window": null, "meeting": null
        }))
        .expect("audio status")
    }

    /// Testing prompt 12, item 5: with audio on, the tray model carries the
    /// audio state (and its badged icon), whatever the screen state.
    #[test]
    fn audio_that_can_be_kept_shows_the_badge() {
        let on = audio(true, false);
        let live = TrayAudio::from_status(Some(&on));
        assert_eq!(live, TrayAudio::Live);
        for state in ["running", "stopped", "degraded", "faulted"] {
            let status = TrayStatus::from_health(&health(state, &[], false)).with_audio(live);
            assert_eq!(status.audio, TrayAudio::Live);
            assert_eq!(status.audio_line(), Some("Audio: recording"));
            assert_ne!(
                super::icon_bytes(status.state, true),
                super::icon_bytes(status.state, false),
                "a distinct icon"
            );
        }
        let payload = serde_json::to_value(TrayStatus::unreachable().with_audio(live)).unwrap();
        assert_eq!(payload["audio"], "live");
        assert_eq!(TrayAudio::from_status(Some(&audio(true, true))), TrayAudio::Muted);
        assert_eq!(TrayAudio::from_status(Some(&audio(false, false))), TrayAudio::Off);
        assert_eq!(TrayAudio::from_status(None), TrayAudio::Off);
    }

    /// P2-11: the tray shows Offline mode and the kill switch, and the stop
    /// item stays available until the switch is set.
    #[test]
    fn the_network_line_follows_offline_mode_and_the_kill_switch() {
        use super::TrayNetwork;
        use aftersight_api::EgressState;
        let cases = [
            (None, TrayNetwork::Unknown, "Network: unknown"),
            (
                Some(EgressState { offline: true, stopped: false }),
                TrayNetwork::Offline,
                "Network: Offline mode",
            ),
            (
                Some(EgressState { offline: false, stopped: false }),
                TrayNetwork::Online,
                "Network: Offline mode is off",
            ),
            (
                Some(EgressState { offline: true, stopped: true }),
                TrayNetwork::Stopped,
                "Network: all activity stopped",
            ),
        ];
        for (state, network, line) in cases {
            assert_eq!(TrayNetwork::from_state(state.as_ref()), network);
            assert_eq!(network.line(), line);
        }
        let payload =
            serde_json::to_value(TrayStatus::unreachable().with_network(TrayNetwork::Stopped))
                .unwrap();
        assert_eq!(payload["network"], "stopped");
    }

    #[test]
    fn reason_sentences_cover_every_reason() {
        for reason in [
            HealthReasonName::Stalled,
            HealthReasonName::DiskLow,
            HealthReasonName::DiskFull,
            HealthReasonName::DbFault,
            HealthReasonName::CrashLoop,
            HealthReasonName::PermissionRevoked,
            HealthReasonName::NoAx,
            HealthReasonName::CaptureWedge,
            HealthReasonName::KeyUnavailable,
            HealthReasonName::SttFallback,
        ] {
            assert_ne!(super::reason_text(reason), "");
        }
    }
}
