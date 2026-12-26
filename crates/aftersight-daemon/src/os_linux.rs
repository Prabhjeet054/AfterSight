//! The Linux half of the desktop boot ([`crate::desktop`]): the
//! xdg-desktop-portal `ScreenCast` + `PipeWire` backend on Wayland, X11
//! (`XComposite` + `XShm`) on X11, AT-SPI2 text, Tesseract OCR, and AT-SPI /
//! X11 / compositor triggers from `aftersight-capture-linux` (ADR 0045);
//! lock and user switching from logind, sleep from logind and `UPower`
//! (`aftersight-platform`). Same items as `os_mac.rs` and `os_win.rs`.
//!
//! The portal session, the AT-SPI hub and the compositor's window list
//! are process-wide: the screen pipeline and the onboarding test capture
//! share one portal session (one dialog), and the portal starts only when
//! capture is on or the user asks for the screen grant.
//!
//! Linux audio is not built yet: the audio backend reports no permission
//! and no devices, so audio stays off with a reason and screen capture is
//! unaffected.

use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use aftersight_api::{PermissionGrants, PermissionKind};
use aftersight_capture::engine::screen::{AllowedMonitors, ScreenOptions};
use aftersight_capture::{OcrEngine, ScreenSource, SystemState, TextSource, Trigger};
use aftersight_capture_linux::adapters::{
    CaptureMode, LinuxOcr, LinuxScreen, LinuxText, LinuxTriggers, WaylandRules,
};
use aftersight_capture_linux::backend::{select, Choice, NoBackend, SessionEnv};
use aftersight_capture_linux::model::{
    AppsOs, Backend, Frame, GrabError, OcrFailure, OcrLine, OcrOs, OsDisplay, OsEvent, ScreenOs,
    TokenStore, TriggerOs, WindowInfo,
};
use aftersight_capture_linux::sys::atspi::{AtspiHub, AtspiReader};
use aftersight_capture_linux::sys::idle::WaylandIdle;
use aftersight_capture_linux::sys::portal::PortalScreen;
use aftersight_capture_linux::sys::tesseract::TesseractOcr;
use aftersight_capture_linux::sys::toplevel::Toplevels;
use aftersight_capture_linux::sys::x11::{X11Events, X11Screen};
use aftersight_capture_linux::sys::{WaylandApps, WaylandEvents};
use aftersight_config::{LinuxCaptureBackend, LinuxCaptureMode, Monitors, Settings};
use aftersight_core::{CoreError, PlatformHealth, PlatformNotice};
use aftersight_models::{ModelId, ModelKind, ModelStore, VerifiedModelPath};
use aftersight_platform::{PowerEvent, SessionState};
use futures_core::Stream;
use secrecy::{ExposeSecret, SecretString};

use crate::audio_runtime::{AudioEngines, BrowserUrls};
use crate::audio_supervisor::StartBlock;
use crate::phase1::BootDevices;

/// The desktop app's ids (binary name, package binary, app id). Its windows
/// are never captured.
pub(crate) const OWN_APP_IDS: &[&str] = &["aftersight-desktop", "aftersight", "com.aftersight.app"];

/// The `secrets.db` name of the portal restore token. Never in settings.
const RESTORE_TOKEN_SECRET: &str = "portal.screencast.restore_token";

/// The OCR model: Tesseract `tessdata_fast` English (model kind `ocr`).
const OCR_MODEL_ID: &str = "tesseract-eng";

/// How often a missing OCR model is looked for again (installed later from
/// the app).
const OCR_RETRY: Duration = Duration::from_secs(60);

/// The process-wide Linux capture state.
struct Shared {
    backend: Result<Backend, NoBackend>,
    portal: OnceLock<Arc<PortalScreen>>,
    x11: Mutex<Option<Arc<X11Screen>>>,
    hub: Arc<AtspiHub>,
    /// AT-SPI events, until the Wayland trigger source takes them.
    hub_events: Mutex<Option<Receiver<OsEvent>>>,
    /// Wayland only: the compositor's list merged with AT-SPI and `/proc`.
    apps: Option<Arc<WaylandApps>>,
    /// Set by the daemon once `secrets.db` is open.
    secrets: OnceLock<Arc<aftersight_secrets::SecretStore>>,
    /// Set by the daemon once the model store is verified.
    models: OnceLock<Arc<ModelStore>>,
    ocr: Arc<ModelOcr>,
    /// The portal returned no restore token on its last start.
    no_token: Arc<AtomicBool>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

/// The backend for the settings first read; later changes take effect at
/// the next start, as for the other platform settings.
fn shared(settings: &Settings) -> &'static Shared {
    SHARED.get_or_init(|| {
        let choice = match settings.platform.linux.capture_backend {
            LinuxCaptureBackend::Auto => Choice::Auto,
            LinuxCaptureBackend::Portal => Choice::Portal,
            LinuxCaptureBackend::X11 => Choice::X11,
        };
        let backend = select(choice, SessionEnv::from_process().kind());
        match backend {
            Ok(backend) => tracing::info!(backend = backend.as_str(), "capture backend"),
            Err(why) => tracing::error!("{}", why.message()),
        }
        let (hub, events) = AtspiHub::start();
        let wayland =
            backend == Ok(Backend::Portal) && SessionEnv::from_process().wayland_display.is_some();
        let apps = wayland.then(|| {
            let toplevels = Toplevels::start(hub.sender());
            Arc::new(WaylandApps::new(Arc::clone(&hub), toplevels))
        });
        Shared {
            backend,
            portal: OnceLock::new(),
            x11: Mutex::new(None),
            hub,
            // X11 has its own events; the hub's would only pile up.
            hub_events: Mutex::new(wayland.then_some(events)),
            apps,
            secrets: OnceLock::new(),
            models: OnceLock::new(),
            ocr: Arc::new(ModelOcr::default()),
            no_token: Arc::new(AtomicBool::new(false)),
        }
    })
}

/// The shared state, when the daemon has set it up.
fn existing() -> Option<&'static Shared> {
    SHARED.get()
}

impl Shared {
    /// The portal, started on first use (the dialog shows now unless a
    /// restore token is accepted).
    fn portal(&self) -> Arc<PortalScreen> {
        Arc::clone(self.portal.get_or_init(|| {
            PortalScreen::start(Arc::new(SecretTokens {
                secrets: self.secrets.get().cloned(),
                no_token: Arc::clone(&self.no_token),
            }))
        }))
    }

    /// The X11 connection, made again after a failure.
    fn x11(&self) -> Result<Arc<X11Screen>, &'static str> {
        let mut slot = self.x11.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(screen) = slot.as_ref() {
            return Ok(Arc::clone(screen));
        }
        let screen = Arc::new(X11Screen::connect().map_err(|err| err.0)?);
        // The focused window names the app when accessibility cannot.
        self.hub
            .set_focus_hint(aftersight_capture_linux::sys::x11::focus_hint(Arc::clone(&screen)));
        *slot = Some(Arc::clone(&screen));
        Ok(screen)
    }

    fn notices(&self) -> Vec<PlatformNotice> {
        let mut notices = Vec::new();
        match self.backend {
            Err(NoBackend::NoSession) => notices.push(PlatformNotice::NoGraphicalSession),
            Err(NoBackend::X11OnWayland) => notices.push(PlatformNotice::X11OnWayland),
            Ok(Backend::X11) => notices.push(PlatformNotice::X11NoIsolation),
            Ok(Backend::Portal) => {
                if self.apps.as_ref().is_none_or(|apps| apps.protocol().is_none()) {
                    notices.push(PlatformNotice::WaylandLimitedVisibility);
                }
                if self.no_token.load(Ordering::Acquire) {
                    notices.push(PlatformNotice::PortalAsksEachStart);
                }
            }
        }
        notices
    }
}

/// Hands the open `secrets.db` (for the portal restore token) and the
/// verified model store (for the OCR model) to the capture layer.
pub(crate) fn adopt(
    settings: &Settings,
    secrets: Arc<aftersight_secrets::SecretStore>,
    models: Option<Arc<ModelStore>>,
) {
    let shared = shared(settings);
    let _ = shared.secrets.set(secrets);
    if let Some(models) = models {
        let _ = shared.models.set(models);
    }
}

/// The restore token in `secrets.db`. Tokens are single-use: each start
/// replaces it.
struct SecretTokens {
    secrets: Option<Arc<aftersight_secrets::SecretStore>>,
    no_token: Arc<AtomicBool>,
}

impl TokenStore for SecretTokens {
    fn load(&self) -> Option<String> {
        let store = self.secrets.as_ref()?;
        let token = store.get(RESTORE_TOKEN_SECRET).ok()??;
        Some(token.expose_secret().to_owned())
    }

    fn save(&self, token: Option<&str>) {
        self.no_token.store(token.is_none(), Ordering::Release);
        let Some(store) = self.secrets.as_ref() else { return };
        let saved = match token {
            Some(token) => store.put(RESTORE_TOKEN_SECRET, SecretString::from(token.to_owned())),
            None => store.delete(RESTORE_TOKEN_SECRET),
        };
        if saved.is_err() {
            tracing::warn!("the screen sharing restore token could not be stored");
        }
    }
}

/// The master key's store (ADR 0043). Unused on Linux: [`crate::boot`]
/// opens it first, waiting for the passphrase or a locked keyring.
pub(crate) fn keystore(data_dir: &Path) -> Arc<dyn aftersight_platform::KeyStore> {
    aftersight_platform::keystore(data_dir)
}

/// The screen backend in use, for health and `platform_info`.
pub(crate) fn platform_health(settings: &Settings) -> PlatformHealth {
    let shared = shared(settings);
    PlatformHealth {
        os: "linux",
        capture_backend: shared.backend.ok().map(Backend::as_str),
        notices: shared.notices(),
        new_backend: false,
    }
}

/// `platform_info.os_version`: the distribution's pretty name and the
/// kernel release, at most 128 characters.
pub(crate) fn os_version() -> String {
    let release = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .unwrap_or_default();
    let pretty = release
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map_or("Linux", |value| value.trim_matches('"'));
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let text = format!("{pretty}; kernel {}", kernel.trim());
    text.chars().take(128).collect()
}

/// Window, focus and idle triggers plus the session and sleep state.
pub(crate) struct Triggers {
    inner: Arc<LinuxTriggers>,
    session: Arc<dyn SessionState>,
    sleeping: Arc<AtomicBool>,
    power: Option<tokio::task::JoinHandle<()>>,
}

impl Triggers {
    /// Must run inside the Tokio runtime: sleep and wake arrive on a task.
    pub(crate) fn start(settings: &Settings) -> Self {
        let interval = Duration::from_secs(u64::from(settings.capture.idle_capture_interval_secs));
        let shared = shared(settings);
        let inner = Arc::new(match shared.backend {
            Ok(Backend::X11) => match X11Events::start() {
                Ok(events) => LinuxTriggers::start(events, interval),
                Err(why) => {
                    tracing::error!("the X11 event listener could not start: {}", why.0);
                    LinuxTriggers::start(NoEvents, interval)
                }
            },
            Ok(Backend::Portal) => {
                let events =
                    shared.hub_events.lock().unwrap_or_else(PoisonError::into_inner).take();
                match events {
                    Some(events) => LinuxTriggers::start(
                        WaylandEvents::new(events, WaylandIdle::start()),
                        interval,
                    ),
                    None => LinuxTriggers::start(NoEvents, interval),
                }
            }
            Err(_) => LinuxTriggers::start(NoEvents, interval),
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
        Self { inner, session: aftersight_platform::session_state(), sleeping, power: Some(power) }
    }

    pub(crate) fn set_idle_captures(&self, enabled: bool) {
        self.inner.set_idle_captures(enabled);
    }

    pub(crate) fn request_stop(&self) {
        self.inner.request_stop();
    }

    pub(crate) fn stream(&self) -> Pin<Box<dyn Stream<Item = Trigger> + Send>> {
        Box::pin(LinuxTriggers::trigger_stream(&self.inner))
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
    /// Locked, or another user's session is in front (never ours to see).
    fn is_screen_locked(&self) -> bool {
        self.session.is_locked() || self.session.is_fast_user_switched_away()
    }

    fn is_paused(&self) -> bool {
        self.is_screen_locked() || self.is_sleeping()
    }

    fn is_sleeping(&self) -> bool {
        self.sleeping.load(Ordering::Acquire)
    }
}

/// No window events; the user counts as active, so idle captures keep the
/// timeline from going blank.
struct NoEvents;

impl TriggerOs for NoEvents {
    fn next_event(&self, timeout: Duration) -> Option<OsEvent> {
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

/// The backend this process captures with, or why none runs.
enum LinuxScreenOs {
    Portal(Arc<PortalScreen>),
    X11(Arc<X11Screen>),
    None(Backend, &'static str),
}

impl ScreenOs for LinuxScreenOs {
    fn backend(&self) -> Backend {
        match self {
            Self::Portal(_) => Backend::Portal,
            Self::X11(_) => Backend::X11,
            Self::None(backend, _) => *backend,
        }
    }

    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str> {
        match self {
            Self::Portal(portal) => portal.displays(),
            Self::X11(x11) => x11.displays(),
            Self::None(_, why) => Err(why),
        }
    }

    fn focused(&self) -> Option<WindowInfo> {
        match self {
            Self::Portal(portal) => portal.focused(),
            Self::X11(x11) => x11.focused(),
            Self::None(..) => None,
        }
    }

    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str> {
        match self {
            Self::Portal(portal) => portal.windows(),
            Self::X11(x11) => x11.windows(),
            Self::None(_, why) => Err(why),
        }
    }

    fn grab_window(&self, id: u64, max_edge: u32) -> Result<Frame, GrabError> {
        match self {
            Self::Portal(portal) => portal.grab_window(id, max_edge),
            Self::X11(x11) => x11.grab_window(id, max_edge),
            Self::None(_, why) => Err(GrabError::Failed(why)),
        }
    }

    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError> {
        match self {
            Self::Portal(portal) => portal.grab_display(display_id, max_edge),
            Self::X11(x11) => x11.grab_display(display_id, max_edge),
            Self::None(_, why) => Err(GrabError::Failed(why)),
        }
    }
}

/// Tesseract over the verified `tesseract-eng` model, loaded when it is
/// first needed and looked for again once a minute while missing.
#[derive(Default)]
struct ModelOcr {
    loaded: Mutex<Option<Arc<TesseractOcr>>>,
    tried: Mutex<Option<Instant>>,
}

impl ModelOcr {
    fn current(&self) -> Option<Arc<TesseractOcr>> {
        if let Some(ocr) = self.loaded.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            return Some(Arc::clone(ocr));
        }
        {
            let mut tried = self.tried.lock().unwrap_or_else(PoisonError::into_inner);
            if tried.is_some_and(|at| at.elapsed() < OCR_RETRY) {
                return None;
            }
            *tried = Some(Instant::now());
        }
        let models = existing()?.models.get()?;
        let id = ModelId::parse(OCR_MODEL_ID)?;
        // Hashes every byte on a full check: this is the OCR worker thread.
        let path = models.open(&id).ok()?;
        let ocr = Arc::new(load_tesseract(&path).ok()?);
        *self.loaded.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&ocr));
        Some(ocr)
    }
}

/// Loads Tesseract from a verified `ocr` model and nothing else.
fn load_tesseract(path: &VerifiedModelPath) -> Result<TesseractOcr, &'static str> {
    if path.kind() != ModelKind::Ocr {
        return Err("the model is not an OCR model");
    }
    TesseractOcr::load(path.primary())
}

impl OcrOs for ModelOcr {
    fn recognize(&self, rgba: &[u8], width: u32, height: u32) -> Result<Vec<OcrLine>, OcrFailure> {
        match self.current() {
            Some(ocr) => ocr.recognize(rgba, width, height),
            None => Err(OcrFailure::NoLanguage),
        }
    }
}

/// Screen, text and OCR sources for one pipeline.
pub(crate) struct ScreenKit {
    pub(crate) screen: Arc<dyn ScreenSource>,
    pub(crate) text: Arc<dyn TextSource>,
    pub(crate) ocr: Arc<dyn OcrEngine>,
    linux_screen: Arc<LinuxScreen<LinuxScreenOs>>,
    linux_text: Arc<LinuxText>,
    linux_ocr: Arc<LinuxOcr<Arc<ModelOcr>>>,
    portal: Option<Arc<PortalScreen>>,
}

impl ScreenKit {
    pub(crate) fn new(settings: &Settings) -> Self {
        let shared = shared(settings);
        let allowed = match &settings.capture.monitors {
            Monitors::All => AllowedMonitors::All,
            Monitors::List(ids) => AllowedMonitors::List(ids.clone()),
        };
        let mode = match settings.platform.linux.capture_mode {
            LinuxCaptureMode::Window => CaptureMode::Window,
            LinuxCaptureMode::Monitor => CaptureMode::Monitor,
        };
        let (os, portal) = match shared.backend {
            Ok(Backend::Portal) => {
                let portal = shared.portal();
                (LinuxScreenOs::Portal(Arc::clone(&portal)), Some(portal))
            }
            Ok(Backend::X11) => match shared.x11() {
                Ok(x11) => (LinuxScreenOs::X11(x11), None),
                Err(why) => (LinuxScreenOs::None(Backend::X11, why), None),
            },
            Err(why) => (LinuxScreenOs::None(Backend::Portal, why.message()), None),
        };
        let x11 = matches!(os, LinuxScreenOs::X11(_));
        let apps = shared.apps.as_ref().map(|apps| Arc::clone(apps) as Arc<dyn AppsOs>);
        let linux_screen = Arc::new(LinuxScreen::new(
            os,
            apps,
            mode,
            WaylandRules {
                skip_while_excluded_visible: settings.platform.linux.skip_while_excluded_visible,
            },
            ScreenOptions {
                max_frame_dimension: settings.capture.max_frame_dimension,
                excluded_bundles: settings.privacy.excluded_bundle_ids.clone(),
                own_bundles: own_app_ids(),
                allowed,
                ..ScreenOptions::default()
            },
        ));
        // Accessible extents are screen coordinates only on X11; Wayland
        // gives window-relative ones (or none).
        let hub = Arc::clone(&shared.hub);
        let linux_text = Arc::new(LinuxText::start(move || AtspiReader::new(hub, x11)));
        let linux_ocr = Arc::new(LinuxOcr::new(Arc::clone(&shared.ocr), None));
        Self {
            screen: Arc::clone(&linux_screen) as Arc<dyn ScreenSource>,
            text: Arc::clone(&linux_text) as Arc<dyn TextSource>,
            ocr: Arc::clone(&linux_ocr) as Arc<dyn OcrEngine>,
            linux_screen,
            linux_text,
            linux_ocr,
            portal,
        }
    }

    /// Screen capture is refused once the portal refused or closed the
    /// session; it comes back only after the user asked again (the grant
    /// request), and the pipeline stays faulted until an explicit resume
    /// (Phase 0). X11 needs no grant.
    pub(crate) fn status(&self) -> Status {
        let mut screen_recording = self.portal.as_ref().is_none_or(|portal| !portal.denied());
        if self.linux_screen.fault_reason().is_some() {
            let portal_back =
                self.portal.as_ref().is_some_and(|portal| !portal.denied() && !portal.waiting());
            if portal_back {
                self.linux_screen.clear_denial();
            } else {
                screen_recording = false;
            }
        }
        Status {
            screen_recording,
            accessibility: self.linux_text.degrade_reason().is_none(),
            ocr_language: self.linux_ocr.degrade_reason().is_none(),
        }
    }
}

/// The accessibility read budget on Linux. AT-SPI is one D-Bus round trip
/// per node property, so a browser window takes about 500 ms where the
/// macOS default (300 ms) assumes in-process AX calls. A read that runs out
/// still returns its truncated tree in time.
pub(crate) const AX_DEADLINE: std::time::Duration = std::time::Duration::from_millis(800);

pub(crate) fn own_app_ids() -> Vec<String> {
    OWN_APP_IDS.iter().map(|&id| id.to_owned()).collect()
}

/// Screen capture: granted on X11; on the portal, while a session runs or
/// its dialog is open (not after a refusal or revocation). Accessibility:
/// the desktop's toolkit-accessibility switch.
pub(crate) fn grants() -> PermissionGrants {
    let Some(shared) = existing() else {
        return PermissionGrants { screen_recording: false, accessibility: false };
    };
    let screen_recording = match shared.backend {
        Ok(Backend::X11) => true,
        Ok(Backend::Portal) => shared.portal.get().is_some_and(|portal| {
            !portal.denied() && !portal.waiting() && portal.failure().is_none()
        }),
        Err(_) => false,
    };
    PermissionGrants { screen_recording, accessibility: shared.hub.enabled() }
}

/// Screen capture on the portal: starts it (its dialog shows unless a
/// restore token is accepted), or asks again after a refusal. That is the
/// user's action the Phase 0 rule needs. Nothing to ask on X11.
/// Accessibility: nothing is changed for the user; the app shows the
/// `gsettings` command (`NO_AX_GUIDANCE`).
pub(crate) fn request(kind: PermissionKind) {
    if kind != PermissionKind::ScreenRecording {
        return;
    }
    let Some(shared) = existing() else { return };
    if shared.backend != Ok(Backend::Portal) {
        return;
    }
    match shared.portal.get() {
        Some(portal) => portal.request_again(),
        None => drop(shared.portal()),
    }
}

/// OCR for the stored-image backfill: the same lazily loaded model.
pub(crate) fn backfill_ocr() -> Arc<dyn OcrEngine> {
    let ocr =
        existing().map_or_else(|| Arc::new(ModelOcr::default()), |shared| Arc::clone(&shared.ocr));
    Arc::new(LinuxOcr::new(ocr, None))
}

/// JPEG decoding for the backfill (safe Rust, `zune-jpeg`).
pub(crate) fn decode_jpeg(jpeg: &[u8]) -> Result<(Vec<u8>, u32, u32), CoreError> {
    aftersight_capture_linux::jpeg::decode_jpeg(jpeg).map_err(CoreError::capture)
}

/// The Linux audio backend (`aftersight-audio-linux`): a `PipeWire` capture
/// stream for the microphone, per-app system audio from links to app
/// streams, meeting signals from the graph. Without `PipeWire` audio is
/// `no_audio_server`, with guidance; screen capture runs on.
pub(crate) fn audio_backend() -> Arc<dyn crate::phase1::AudioBackend> {
    Arc::new(LinuxAudio)
}

/// The process's one `PipeWire` client, started on first use (its thread
/// reconnects on its own, so installing `PipeWire` later is picked up).
fn pipewire() -> Option<Arc<aftersight_audio_linux::sys::PipeWireOs>> {
    static OS: std::sync::OnceLock<Option<Arc<aftersight_audio_linux::sys::PipeWireOs>>> =
        std::sync::OnceLock::new();
    OS.get_or_init(|| aftersight_audio_linux::sys::PipeWireOs::start().ok()).clone()
}

/// A `PipeWire` server answers now.
pub(crate) fn pipewire_server() -> bool {
    use aftersight_audio_linux::model::AudioOs;
    pipewire().is_some_and(|os| os.server() == aftersight_audio_linux::Server::PipeWire)
}

struct LinuxAudio;

impl crate::phase1::AudioBackend for LinuxAudio {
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
        use aftersight_audio_linux::{LinuxMeetingPlatform, LinuxMicrophone, LinuxSystemAudio};

        let os = pipewire()?;
        let mic_wake = Arc::new(Wake::default());
        let system_wake = Arc::new(Wake::default());
        let mic = LinuxMicrophone::new(Arc::clone(&os)).ok()?;
        let capture = LinuxSystemAudio::new(Arc::clone(&os)).ok()?;
        let with_system = crate::audio_consent::system_audio_wanted(data_dir, settings);
        os.set_wakes(Some(Arc::clone(&mic_wake)), with_system.then(|| Arc::clone(&system_wake)));
        let apps = aftersight_audio::MeetingApps::builtin();
        let signals = PlatformSignals::new(LinuxMeetingPlatform::new(os), apps, urls);
        let system = with_system.then(|| crate::audio_runtime::SystemAudio {
            source: Arc::new(capture.clone()),
            platform: Arc::new(capture),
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

    /// No `PipeWire`: nothing can record. The guidance (install
    /// `pipewire-pulse`, or grant a Flatpak the `PipeWire` socket) is logged
    /// once per start attempt; `aftersight doctor` shows it for the
    /// `no_audio_server` reason.
    fn unavailable(&self) -> Option<StartBlock> {
        use aftersight_audio_linux::model::AudioOs;
        let Some(os) = pipewire() else {
            return Some(StartBlock::StartFailed);
        };
        let server = os.server();
        let guidance = aftersight_audio_linux::server_guidance(server, os.sandboxed())?;
        tracing::warn!(?server, guidance, "audio is unavailable");
        Some(StartBlock::NoAudioServer)
    }
}
