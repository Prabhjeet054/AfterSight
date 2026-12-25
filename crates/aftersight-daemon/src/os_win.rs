//! The Windows half of the desktop boot ([`crate::desktop`]):
//! Windows.Graphics.Capture, UI Automation, Windows.Media.Ocr and `WinEvent`
//! hooks from `aftersight-capture-windows`; lock, Remote Desktop and fast
//! user switching from `aftersight-platform`'s `WTS` session source; sleep
//! from its power source; WIC JPEG decoding. Same items as `os_mac.rs`.
//!
//! Windows audio is not built yet (`aftersight-audio-windows` is the P2-01
//! scaffold): the audio backend here reports no permission and no devices,
//! so audio stays off with a reason and screen capture is unaffected.

use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use aftersight_api::{PermissionGrants, PermissionKind};
use aftersight_capture::engine::screen::{AllowedMonitors, ScreenOptions};
use aftersight_capture::{OcrEngine, ScreenSource, SystemState, TextSource, Trigger};
use aftersight_capture_windows::adapters::{
    CaptureMode, WindowsOcr, WindowsScreen, WindowsText, WindowsTriggers,
};
use aftersight_capture_windows::model::{HookEvent, TriggerOs};
use aftersight_capture_windows::win::{
    capture_access, ensure_per_monitor_v2, open_settings, request_borderless, AccessState,
    UiaReader, WinHooks, WinOcr, WinScreen, PROGRAMMATIC_SETTINGS_URI,
};
use aftersight_config::{Monitors, Settings, WindowsCaptureMode};
use aftersight_core::CoreError;
use aftersight_models::ModelStore;
use aftersight_platform::{PowerEvent, SessionState};
use futures_core::Stream;

use crate::audio_runtime::{AudioEngines, BrowserUrls};
use crate::audio_supervisor::StartBlock;
use crate::phase1::BootDevices;

/// Executable names of the desktop app (the Cargo binary and the installed
/// product name). Its windows are never captured; they also set
/// `WDA_EXCLUDEFROMCAPTURE`.
pub(crate) const OWN_APP_IDS: &[&str] = &["aftersight-desktop.exe", "aftersight.exe"];

/// How often a latched capture denial is retried with one grab.
const DENIAL_RETRY: Duration = Duration::from_secs(60);
/// How often the capture privacy setting is read (a blocking WinRT call,
/// so on its own thread).
const ACCESS_POLL: Duration = Duration::from_secs(10);

/// The TPM-or-DPAPI wrapped key file for this data directory (ADR 0042).
pub(crate) fn keystore(data_dir: &Path) -> Arc<dyn aftersight_platform::KeyStore> {
    aftersight_platform::keystore(data_dir)
}

/// Hook-driven triggers plus the session and sleep state.
pub(crate) struct Triggers {
    inner: Arc<WindowsTriggers>,
    session: Arc<dyn SessionState>,
    pause_on_remote: bool,
    sleeping: Arc<AtomicBool>,
    power: Option<tokio::task::JoinHandle<()>>,
}

impl Triggers {
    /// Must run inside the Tokio runtime: sleep and wake arrive on a task.
    pub(crate) fn start(settings: &Settings) -> Self {
        let interval = Duration::from_secs(u64::from(settings.capture.idle_capture_interval_secs));
        let inner = Arc::new(match WinHooks::start() {
            Ok(hooks) => WindowsTriggers::start(hooks, interval),
            Err(why) => {
                // Idle captures still run; app switches are seen late.
                tracing::error!("the WinEvent hooks could not start: {why}");
                WindowsTriggers::start(NoHooks, interval)
            }
        });
        let sleeping = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&sleeping);
        let mut events = aftersight_platform::power_source().events();
        let power = tokio::spawn(async move {
            while let Some(event) =
                std::future::poll_fn(|context| events.as_mut().poll_next(context)).await
            {
                flag.store(event == PowerEvent::Suspending, Ordering::Release);
            }
        });
        Self {
            inner,
            session: aftersight_platform::session_state(),
            pause_on_remote: settings.platform.windows.pause_on_remote_session,
            sleeping,
            power: Some(power),
        }
    }

    pub(crate) fn set_idle_captures(&self, enabled: bool) {
        self.inner.set_idle_captures(enabled);
    }

    pub(crate) fn request_stop(&self) {
        self.inner.request_stop();
    }

    pub(crate) fn stream(&self) -> Pin<Box<dyn Stream<Item = Trigger> + Send>> {
        Box::pin(WindowsTriggers::trigger_stream(&self.inner))
    }
}

impl Drop for Triggers {
    fn drop(&mut self) {
        if let Some(power) = self.power.take() {
            power.abort();
        }
    }
}

impl SystemState for Triggers {
    /// Locked, or another user has the console (never ours to see).
    fn is_screen_locked(&self) -> bool {
        self.session.is_locked() || self.session.is_fast_user_switched_away()
    }

    /// Also a Remote Desktop session, unless
    /// `platform.windows.pause_on_remote_session` is off.
    fn is_paused(&self) -> bool {
        self.is_screen_locked()
            || self.is_sleeping()
            || (self.pause_on_remote && self.session.is_remote_session())
    }

    fn is_sleeping(&self) -> bool {
        self.sleeping.load(Ordering::Acquire)
    }
}

/// No hook events; the user counts as active, so idle captures keep the
/// timeline from going blank.
struct NoHooks;

impl TriggerOs for NoHooks {
    fn next_hook(&self, timeout: Duration) -> Option<HookEvent> {
        std::thread::sleep(timeout);
        None
    }

    fn input_age_ms(&self) -> i64 {
        0
    }
}

/// What the supervisor samples each second. Never prompts.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Status {
    pub(crate) screen_recording: bool,
    pub(crate) accessibility: bool,
    pub(crate) ocr_language: bool,
}

/// `AccessState` in an atomic: 0 allowed or unknown, 1 denied, 2 unsupported.
struct AccessWatch {
    state: Arc<AtomicU8>,
    stop: Arc<AtomicBool>,
}

impl AccessWatch {
    fn start() -> Self {
        let state = Arc::new(AtomicU8::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, stopping) = (Arc::clone(&state), Arc::clone(&stop));
        let spawned =
            std::thread::Builder::new().name("aftersight-access".to_owned()).spawn(move || {
                while !stopping.load(Ordering::Acquire) {
                    let code = match capture_access().programmatic {
                        AccessState::Denied => 1,
                        AccessState::Unsupported => 2,
                        AccessState::Allowed | AccessState::Unknown => 0,
                    };
                    shared.store(code, Ordering::Release);
                    let until = Instant::now() + ACCESS_POLL;
                    while Instant::now() < until && !stopping.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            });
        if spawned.is_err() {
            tracing::warn!("the capture access poller could not start");
        }
        Self { state, stop }
    }

    fn refused(&self) -> bool {
        self.state.load(Ordering::Acquire) != 0
    }
}

impl Drop for AccessWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Screen, text and OCR sources for one pipeline.
pub(crate) struct ScreenKit {
    pub(crate) screen: Arc<dyn ScreenSource>,
    pub(crate) text: Arc<dyn TextSource>,
    pub(crate) ocr: Arc<dyn OcrEngine>,
    win_screen: Arc<WindowsScreen<WinScreen>>,
    win_text: Arc<WindowsText>,
    win_ocr: Arc<WindowsOcr<WinOcr>>,
    access: AccessWatch,
    last_retry: Mutex<Instant>,
}

impl ScreenKit {
    pub(crate) fn new(settings: &Settings) -> Self {
        // Physical pixels everywhere, before any window or monitor rect is read.
        let _ = ensure_per_monitor_v2();
        let allowed = match &settings.capture.monitors {
            Monitors::All => AllowedMonitors::All,
            Monitors::List(ids) => AllowedMonitors::List(ids.clone()),
        };
        let mode = match settings.platform.windows.capture_mode {
            WindowsCaptureMode::Window => CaptureMode::Window,
            WindowsCaptureMode::Monitor => CaptureMode::Monitor,
        };
        // The border is drawn unless Windows grants borderless capture.
        let win_screen = Arc::new(WindowsScreen::new(
            WinScreen::new(request_borderless()),
            mode,
            ScreenOptions {
                max_frame_dimension: settings.capture.max_frame_dimension,
                excluded_bundles: settings.privacy.excluded_bundle_ids.clone(),
                own_bundles: own_app_ids(),
                allowed,
                ..ScreenOptions::default()
            },
        ));
        let win_text =
            Arc::new(WindowsText::start(|| UiaReader::new().map_err(|_| "UI Automation failed")));
        let win_ocr = Arc::new(WindowsOcr::new(WinOcr, WinOcr::max_dimension()));
        Self {
            screen: Arc::clone(&win_screen) as Arc<dyn ScreenSource>,
            text: Arc::clone(&win_text) as Arc<dyn TextSource>,
            ocr: Arc::clone(&win_ocr) as Arc<dyn OcrEngine>,
            win_screen,
            win_text,
            win_ocr,
            access: AccessWatch::start(),
            last_retry: Mutex::new(Instant::now()),
        }
    }

    /// Capture is refused when the privacy setting says so, or after a
    /// denied grab until the next once-a-minute retry. UI Automation needs
    /// no grant; it is missing only when it failed to start.
    pub(crate) fn status(&self) -> Status {
        let mut screen_recording = !self.access.refused();
        if screen_recording && self.win_screen.fault_reason().is_some() {
            let mut last = self.last_retry.lock().unwrap_or_else(PoisonError::into_inner);
            if last.elapsed() >= DENIAL_RETRY {
                *last = Instant::now();
                self.win_screen.clear_denial();
            } else {
                screen_recording = false;
            }
        }
        Status {
            screen_recording,
            accessibility: self.win_text.degrade_reason().is_none(),
            ocr_language: self.win_ocr.degrade_reason().is_none(),
        }
    }
}

pub(crate) fn own_app_ids() -> Vec<String> {
    OWN_APP_IDS.iter().map(|&id| id.to_owned()).collect()
}

/// Windows asks nothing for programmatic capture; the per-user privacy
/// setting decides. UI Automation needs no grant.
pub(crate) fn grants() -> PermissionGrants {
    let programmatic = capture_access().programmatic;
    PermissionGrants {
        screen_recording: !matches!(programmatic, AccessState::Denied | AccessState::Unsupported),
        accessibility: true,
    }
}

/// Screen capture: opens the privacy page when capture is turned off,
/// otherwise asks for borderless capture (Windows may show nothing).
/// Accessibility: nothing to ask.
pub(crate) fn request(kind: PermissionKind) {
    if kind != PermissionKind::ScreenRecording {
        return;
    }
    if capture_access().programmatic == AccessState::Denied {
        let _ = open_settings(PROGRAMMATIC_SETTINGS_URI);
    } else {
        let _ = request_borderless();
    }
}

/// OCR for the stored-image backfill.
pub(crate) fn backfill_ocr() -> Arc<dyn OcrEngine> {
    Arc::new(WindowsOcr::new(WinOcr, WinOcr::max_dimension()))
}

/// WIC JPEG decoding for the backfill.
pub(crate) fn decode_jpeg(jpeg: &[u8]) -> Result<(Vec<u8>, u32, u32), CoreError> {
    aftersight_capture_windows::win::decode_jpeg(jpeg).map_err(CoreError::capture)
}

/// `Windows.Graphics.Capture`, no notices.
pub(crate) fn platform_health(_settings: &Settings) -> aftersight_core::PlatformHealth {
    aftersight_core::PlatformHealth {
        os: "windows",
        capture_backend: Some("wgc"),
        notices: Vec::new(),
        new_backend: false,
    }
}

/// `platform_info.os_version`: the build number (`ntoskrnl.exe`'s version).
pub(crate) fn os_version() -> String {
    use aftersight_audio_windows::model::AudioOs;
    format!("Windows build {}", aftersight_audio_windows::win::WinAudioOs.build())
}

/// The Windows audio backend (`aftersight-audio-windows`): WASAPI
/// microphone, process loopback, audio-session meeting signals.
pub(crate) fn audio_backend() -> Arc<dyn crate::phase1::AudioBackend> {
    Arc::new(WindowsAudio)
}

/// The device-change listener of the running audio stack. Replaced when the
/// devices are rebuilt; dropping it unregisters.
static NOTIFIER: std::sync::Mutex<Option<aftersight_audio_windows::win::DeviceNotifier>> =
    std::sync::Mutex::new(None);

struct WindowsAudio;

impl crate::phase1::AudioBackend for WindowsAudio {
    fn microphone_authorized(&self) -> bool {
        crate::audio_consent::microphone_authorized()
    }

    fn engines(
        &self,
        models: Option<&ModelStore>,
        settings: &Settings,
    ) -> Result<AudioEngines, StartBlock> {
        let models = models.ok_or(StartBlock::ModelsUnavailable)?;
        crate::audio_boot::load_engines(models, settings)
    }

    fn devices(
        &self,
        data_dir: &Path,
        settings: &Settings,
        urls: BrowserUrls,
    ) -> Option<BootDevices> {
        use aftersight_audio::engine::mic::Wake;
        use aftersight_audio::engine::signals::PlatformSignals;
        use aftersight_audio_windows::win::{DeviceNotifier, WinAudioOs};
        use aftersight_audio_windows::{
            WindowsMeetingPlatform, WindowsMicrophone, WindowsSystemAudio,
        };

        let os = Arc::new(WinAudioOs);
        let mic_wake = Arc::new(Wake::default());
        let system_wake = Arc::new(Wake::default());
        let mic = WindowsMicrophone::new(Arc::clone(&os)).ok()?;
        let loopback = WindowsSystemAudio::new(Arc::clone(&os)).ok()?;
        match DeviceNotifier::register(Arc::clone(&mic_wake), Some(Arc::clone(&system_wake))) {
            Ok(notifier) => {
                *NOTIFIER.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(notifier);
            }
            // The supervisors still poll every 250 ms; device changes are
            // just noticed a little later.
            Err(_) => tracing::warn!("audio device changes are polled, not notified"),
        }
        let with_system = crate::audio_consent::system_audio_wanted(data_dir, settings);
        let apps = aftersight_audio::MeetingApps::builtin();
        let signals =
            PlatformSignals::new(WindowsMeetingPlatform::new(os, apps.clone()), apps, urls);
        let system = with_system.then(|| crate::audio_runtime::SystemAudio {
            source: Arc::new(loopback.clone()),
            platform: Arc::new(loopback),
            wake: system_wake,
        });
        Some(BootDevices {
            platform: crate::audio_runtime::AudioPlatform {
                mic_source: Arc::new(mic.clone()),
                mic_platform: Arc::new(mic),
                mic_wake,
                system,
            },
            signals: Box::new(signals),
        })
    }
}
