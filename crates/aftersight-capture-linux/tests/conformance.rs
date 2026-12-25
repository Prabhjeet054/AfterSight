//! The capture conformance suite (ADR 0041) over the Linux adapters, on
//! both backends (portal and X11), driven by a fake OS layer so it runs on
//! every CI leg. The real OS layer (`sys`) has its own tests on Linux, and
//! the live run sheet is `docs/testing/linux-capture.md`.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_capture::conformance::{
    ocr_engine, privacy_gate, screen_source, text_source, text_source_secure_field, trigger_source,
};
use aftersight_capture::engine::screen::ScreenOptions;
use aftersight_capture::{
    CaptureError, DegradeReason, FaultReason, Image, OcrEngine, OcrLevel, RgbaBuffer, ScreenSource,
    TextSource, TriggerKind,
};
use aftersight_capture_linux::adapters::{
    CaptureMode, LinuxOcr, LinuxScreen, LinuxText, LinuxTriggers, WaylandRules, NO_AX,
};
use aftersight_capture_linux::atspi_walk::{HitPicker, Walked};
use aftersight_capture_linux::model::{
    AppIdentity, AppsOs, AppsView, Backend, Coverage, FocusedRead, Frame, GrabError, OcrFailure,
    OcrLine, OcrOs, OsDisplay, OsEvent, Rect, ScreenOs, TextOs, TriggerOs, WindowInfo,
};
use aftersight_config::ScrubLevel;
use aftersight_core::TestClock;

const PRIMARY: Rect = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
const RIGHT: Rect = Rect { left: 1920, top: 0, right: 3840, bottom: 1080 };

fn app(id: &str) -> AppIdentity {
    let pid = 4000 + id.bytes().map(u32::from).sum::<u32>();
    AppIdentity::new(pid, [id.to_owned()], id.to_owned())
}

fn window(id: u64, app_id: &str, rect: Rect) -> WindowInfo {
    WindowInfo { id, app: app(app_id), rect, viewable: true, ..WindowInfo::default() }
}

struct FakeScreen {
    backend: Backend,
    windows: Mutex<Vec<WindowInfo>>,
    appear_during_grab: Mutex<Vec<WindowInfo>>,
    deny: AtomicBool,
    /// The portal refused before any grab: no monitors, `denied()`.
    refused: AtomicBool,
    window_grabs: Mutex<Vec<u64>>,
    display_grabs: AtomicU32,
    /// Runs during a display grab (the app view changing mid-grab).
    during_grab: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

impl FakeScreen {
    fn new(backend: Backend, windows: Vec<WindowInfo>) -> Self {
        Self {
            backend,
            windows: Mutex::new(windows),
            appear_during_grab: Mutex::new(Vec::new()),
            deny: AtomicBool::new(false),
            refused: AtomicBool::new(false),
            window_grabs: Mutex::new(Vec::new()),
            display_grabs: AtomicU32::new(0),
            during_grab: Mutex::new(None),
        }
    }
}

fn frame(shown: Rect, max_edge: u32) -> Frame {
    let (width, height) =
        aftersight_capture_linux::pixels::fit(shown.width(), shown.height(), max_edge);
    Frame { width, height, rgba: vec![200; (width * height * 4) as usize], shown }
}

impl ScreenOs for FakeScreen {
    fn backend(&self) -> Backend {
        self.backend
    }
    fn denied(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }
    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str> {
        if self.refused.load(Ordering::Relaxed) {
            return Err("screen sharing was refused or stopped");
        }
        Ok(vec![
            OsDisplay { id: 1, name: "display-1".into(), rect: PRIMARY, primary: true },
            OsDisplay { id: 2, name: "display-2".into(), rect: RIGHT, primary: false },
        ])
    }
    fn focused(&self) -> Option<WindowInfo> {
        if self.backend == Backend::Portal {
            return None;
        }
        self.windows.lock().unwrap().first().cloned()
    }
    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str> {
        if self.backend == Backend::Portal {
            return Ok(Vec::new());
        }
        Ok(self.windows.lock().unwrap().clone())
    }
    fn grab_window(&self, id: u64, max_edge: u32) -> Result<Frame, GrabError> {
        if self.deny.load(Ordering::Relaxed) {
            return Err(GrabError::Denied);
        }
        self.window_grabs.lock().unwrap().push(id);
        let rect = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.rect)
            .ok_or(GrabError::Gone)?;
        Ok(frame(rect, max_edge))
    }
    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError> {
        if self.deny.load(Ordering::Relaxed) {
            return Err(GrabError::Denied);
        }
        self.display_grabs.fetch_add(1, Ordering::Relaxed);
        let appeared: Vec<WindowInfo> = self.appear_during_grab.lock().unwrap().drain(..).collect();
        self.windows.lock().unwrap().extend(appeared);
        if let Some(hook) = self.during_grab.lock().unwrap().as_mut() {
            hook();
        }
        Ok(frame(if display_id == 1 { PRIMARY } else { RIGHT }, max_edge))
    }
}

#[derive(Default)]
struct FakeApps {
    view: Mutex<AppsView>,
}

impl AppsOs for FakeApps {
    fn view(&self) -> AppsView {
        self.view.lock().unwrap().clone()
    }
}

fn options(excluded: &[&str]) -> ScreenOptions {
    ScreenOptions {
        max_frame_dimension: 640,
        excluded_bundles: excluded.iter().map(|id| (*id).to_owned()).collect(),
        ..ScreenOptions::default()
    }
}

fn capture(
    screen: &dyn ScreenSource,
    monitor: i64,
) -> Result<RgbaBuffer, aftersight_core::CoreError> {
    let mut buffer = RgbaBuffer::new();
    screen.capture(monitor, Instant::now() + Duration::from_secs(2), &mut buffer).map(|()| buffer)
}

fn portal(
    os: Arc<FakeScreen>,
    apps: &Arc<FakeApps>,
    rules: WaylandRules,
    excluded: &[&str],
) -> LinuxScreen<Arc<FakeScreen>> {
    LinuxScreen::new(
        os,
        Some(Arc::clone(apps) as Arc<dyn AppsOs>),
        CaptureMode::Window,
        rules,
        options(excluded),
    )
}

fn x11(os: Arc<FakeScreen>, mode: CaptureMode, excluded: &[&str]) -> LinuxScreen<Arc<FakeScreen>> {
    LinuxScreen::new(os, None, mode, WaylandRules::default(), options(excluded))
}

fn focused_view(id: &str) -> AppsView {
    AppsView {
        focused: Some(app(id)),
        visible: vec![app(id)],
        coverage: Coverage::All,
        ..AppsView::default()
    }
}

#[test]
fn both_backends_meet_the_screen_contract() {
    let editor = || vec![window(1, "org.gnome.texteditor", Rect::at(100, 100, 800, 600))];
    let apps = Arc::new(FakeApps { view: Mutex::new(focused_view("org.gnome.texteditor")) });
    let screen = portal(
        Arc::new(FakeScreen::new(Backend::Portal, Vec::new())),
        &apps,
        WaylandRules::default(),
        &[],
    );
    assert_eq!(screen.backend(), Backend::Portal);
    screen_source(&screen);
    for mode in [CaptureMode::Window, CaptureMode::Monitor] {
        let screen = x11(Arc::new(FakeScreen::new(Backend::X11, editor())), mode, &[]);
        assert_eq!(screen.backend(), Backend::X11);
        screen_source(&screen);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_privacy_gate_holds_on_both_backends() {
    let apps = Arc::new(FakeApps { view: Mutex::new(focused_view("org.gnome.texteditor")) });
    let screen = portal(
        Arc::new(FakeScreen::new(Backend::Portal, Vec::new())),
        &apps,
        WaylandRules::default(),
        &[],
    );
    privacy_gate(Arc::new(screen)).await;
    for mode in [CaptureMode::Window, CaptureMode::Monitor] {
        let os = Arc::new(FakeScreen::new(
            Backend::X11,
            vec![window(1, "org.gnome.texteditor", PRIMARY)],
        ));
        privacy_gate(Arc::new(x11(os, mode, &[]))).await;
    }
}

#[test]
fn x11_window_mode_grabs_only_the_focused_window_and_never_an_excluded_or_private_one() {
    let os = Arc::new(FakeScreen::new(
        Backend::X11,
        vec![
            window(1, "org.gnome.texteditor", Rect::at(100, 100, 800, 600)),
            window(2, "keepassxc", Rect::at(200, 200, 400, 400)),
        ],
    ));
    let screen =
        x11(Arc::clone(&os), CaptureMode::Window, &["org.keepassxc.keepassxc", "keepassxc"]);
    assert!(!screen.excluded_visible(1), "a window behind the focused one is not in a window grab");
    let buffer = capture(&screen, 1).expect("focused window");
    assert_eq!((buffer.width(), buffer.height()), (640, 480));
    assert_eq!(*os.window_grabs.lock().unwrap(), vec![1]);

    os.windows.lock().unwrap().swap(0, 1);
    assert!(CaptureError::is_excluded_visible(
        &capture(&screen, 1).err().expect("excluded focused")
    ));
    assert_eq!(os.window_grabs.lock().unwrap().len(), 1, "no grab was attempted");

    os.windows.lock().unwrap().swap(0, 1);
    os.windows.lock().unwrap()[0].private = true;
    assert!(CaptureError::is_excluded_visible(&capture(&screen, 1).err().expect("private window")));
    os.windows.lock().unwrap()[0].private = false;
    assert!(capture(&screen, 2).is_err(), "the focused window is not on the other monitor");
}

#[test]
fn x11_monitor_mode_refuses_any_monitor_with_an_excluded_window_before_and_after_the_grab() {
    let os = Arc::new(FakeScreen::new(
        Backend::X11,
        vec![
            window(1, "org.gnome.texteditor", PRIMARY),
            window(2, "keepassxc", Rect::at(1800, 0, 300, 400)),
        ],
    ));
    let screen = x11(Arc::clone(&os), CaptureMode::Monitor, &["keepassxc"]);
    assert!(screen.excluded_visible(1) && screen.excluded_visible(2));
    assert!(CaptureError::is_excluded_visible(&capture(&screen, 1).err().expect("refused")));
    assert_eq!(os.display_grabs.load(Ordering::Relaxed), 0, "never captured then masked");

    os.windows.lock().unwrap()[1].hidden = true;
    assert!(!screen.excluded_visible(1));
    capture(&screen, 1).expect("a minimized window does not block");

    os.appear_during_grab.lock().unwrap().push(window(3, "keepassxc", Rect::at(10, 10, 290, 290)));
    assert!(CaptureError::is_excluded_visible(&capture(&screen, 1).err().expect("dropped")));
}

#[test]
fn the_portal_skips_while_an_excluded_app_is_focused_or_visible_and_falls_back_to_running() {
    let os = Arc::new(FakeScreen::new(Backend::Portal, Vec::new()));
    let apps = Arc::new(FakeApps { view: Mutex::new(focused_view("keepassxc")) });
    let screen = portal(Arc::clone(&os), &apps, WaylandRules::default(), &["keepassxc"]);
    // Focused excluded app: every monitor refused, nothing grabbed.
    assert!(screen.excluded_visible(1) && screen.excluded_visible(2));
    assert!(CaptureError::is_excluded_visible(&capture(&screen, 1).err().expect("focused")));
    assert_eq!(os.display_grabs.load(Ordering::Relaxed), 0);

    // Visible behind the focused app (AT-SPI says showing).
    *apps.view.lock().unwrap() = AppsView {
        focused: Some(app("org.gnome.texteditor")),
        visible: vec![app("org.gnome.texteditor"), app("keepassxc")],
        coverage: Coverage::All,
        ..AppsView::default()
    };
    assert!(CaptureError::is_excluded_visible(&capture(&screen, 1).err().expect("visible")));
    // With the setting off, only the focused app counts.
    let lenient = portal(
        Arc::clone(&os),
        &apps,
        WaylandRules { skip_while_excluded_visible: false },
        &["keepassxc"],
    );
    capture(&lenient, 1).expect("focus-only rule");

    // Accessibility off and no compositor info: running is enough, even
    // with the setting off.
    *apps.view.lock().unwrap() =
        AppsView { running: vec![app("keepassxc")], ..AppsView::default() };
    assert!(CaptureError::is_excluded_visible(&capture(&lenient, 1).err().expect("blind")));
    *apps.view.lock().unwrap() =
        AppsView { running: vec![app("org.gnome.texteditor")], ..AppsView::default() };
    capture(&screen, 1).expect("nothing excluded is running");

    // The excluded app takes focus during the grab: the frame is dropped.
    *apps.view.lock().unwrap() = focused_view("org.gnome.texteditor");
    let shared = Arc::clone(&apps);
    *os.during_grab.lock().unwrap() =
        Some(Box::new(move || *shared.view.lock().unwrap() = focused_view("keepassxc")));
    assert!(CaptureError::is_excluded_visible(&capture(&screen, 1).err().expect("dropped")));
}

#[test]
fn a_portal_with_no_app_view_captures_nothing_while_exclusions_exist() {
    let os = Arc::new(FakeScreen::new(Backend::Portal, Vec::new()));
    let screen = LinuxScreen::new(
        Arc::clone(&os),
        None,
        CaptureMode::Monitor,
        WaylandRules::default(),
        options(&["keepassxc"]),
    );
    assert!(CaptureError::is_excluded_visible(&capture(&screen, 1).err().expect("refused")));
    let open =
        LinuxScreen::new(os, None, CaptureMode::Monitor, WaylandRules::default(), options(&[]));
    capture(&open, 1).expect("no exclusions configured");
}

#[test]
fn a_denied_or_revoked_portal_faults_until_the_user_grants_again() {
    let os = Arc::new(FakeScreen::new(Backend::Portal, Vec::new()));
    let apps = Arc::new(FakeApps { view: Mutex::new(focused_view("org.gnome.texteditor")) });
    let screen = portal(Arc::clone(&os), &apps, WaylandRules::default(), &[]);
    capture(&screen, 1).expect("granted");
    os.deny.store(true, Ordering::Relaxed);
    assert!(capture(&screen, 1).is_err());
    assert_eq!(screen.fault_reason(), Some(FaultReason::PermissionRevoked));
    // The portal works again (a new session), but the fault holds: resume
    // needs the user, not a retry.
    os.deny.store(false, Ordering::Relaxed);
    let grabs = os.display_grabs.load(Ordering::Relaxed);
    assert!(capture(&screen, 1).is_err());
    assert_eq!(os.display_grabs.load(Ordering::Relaxed), grabs, "no grab while revoked");
    assert_eq!(screen.fault_reason(), Some(FaultReason::PermissionRevoked));
    screen.clear_denial();
    capture(&screen, 1).expect("granted again by the user");
    assert_eq!(screen.fault_reason(), None);

    // Refused before any grab (the dialog cancelled at start, or the
    // session closed between grabs): listing fails, and that alone faults.
    let os = Arc::new(FakeScreen::new(Backend::Portal, Vec::new()));
    os.refused.store(true, Ordering::Relaxed);
    let screen = portal(Arc::clone(&os), &apps, WaylandRules::default(), &[]);
    assert!(screen.list_monitors().is_err());
    assert_eq!(screen.fault_reason(), Some(FaultReason::PermissionRevoked));
    assert!(capture(&screen, 1).is_err());
    assert_eq!(os.display_grabs.load(Ordering::Relaxed), 0, "no grab while refused");
    os.refused.store(false, Ordering::Relaxed);
    assert!(capture(&screen, 1).is_err(), "held until the user acts");
    screen.clear_denial();
    capture(&screen, 1).expect("granted by the user");
}

/// A text reader over fixed reads.
struct FakeText {
    read: Result<FocusedRead, &'static str>,
    delay: Duration,
    calls: Arc<AtomicU32>,
    /// What the compositor says while accessibility is off.
    compositor: Option<FocusedRead>,
}

impl TextOs for FakeText {
    fn without_accessibility(&self) -> Option<FocusedRead> {
        self.compositor.clone()
    }

    fn read(
        &mut self,
        expired: &dyn Fn() -> bool,
        hits: Option<HitPicker<'_>>,
    ) -> Result<Option<FocusedRead>, &'static str> {
        std::thread::sleep(self.delay);
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        if expired() {
            return Err("deadline");
        }
        // The NO_AX reader recovers on its third call.
        let mut read = match &self.read {
            Err(why) if call < 2 => return Err(why),
            Err(_) => focused(Walked::default()),
            Ok(read) => read.clone(),
        };
        if let Some(hits) = hits {
            read.walked.frames = hits(&read.walked.text_nodes)
                .into_iter()
                .map(|node| (node, Rect::at(5, 5, 45, 15)))
                .collect();
        }
        Ok(Some(read))
    }
}

fn focused(walked: Walked) -> FocusedRead {
    FocusedRead {
        app: AppIdentity::new(
            1,
            ["org.mozilla.firefox".to_owned(), "firefox".to_owned()],
            "Firefox".into(),
        ),
        title: "Inbox — Mozilla Firefox".into(),
        walked,
    }
}

fn reader(read: Result<FocusedRead, &'static str>, delay: Duration) -> FakeText {
    FakeText { read, delay, calls: Arc::new(AtomicU32::new(0)), compositor: None }
}

#[test]
fn atspi_text_meets_the_contract_and_never_returns_a_password() {
    let plain = focused(Walked {
        text_nodes: vec!["Hello".into(), "card 4111 1111 1111 1111".into()],
        url: Some("https://example.org".into()),
        ..Walked::default()
    });
    let text = LinuxText::start(move || Ok(reader(Ok(plain), Duration::ZERO)));
    text_source(&text);
    let snapshot = text.focused_text(Instant::now() + Duration::from_secs(1)).expect("read");
    assert_eq!(snapshot.bundle_id, "org.mozilla.firefox", "the primary id");
    assert_eq!(snapshot.app_name, "Firefox");
    assert_eq!(snapshot.url.as_deref(), Some("https://example.org"));
    let located = text
        .located_text(Instant::now() + Duration::from_secs(1), ScrubLevel::Standard)
        .expect("located");
    assert!(located.frames.iter().all(|frame| frame.node < located.snapshot.text_nodes.len()));

    let secure = focused(Walked { secure_focused: true, ..Walked::default() });
    let text = LinuxText::start(move || Ok(reader(Ok(secure), Duration::ZERO)));
    text_source_secure_field(&text, "hunter2-canary");
    assert_eq!(text.degrade_reason(), None);
}

#[test]
fn a_hung_reader_costs_one_deadline_and_accessibility_off_degrades_until_it_is_on() {
    let slow = focused(Walked::default());
    let text = LinuxText::start(move || Ok(reader(Ok(slow), Duration::from_millis(400))));
    let started = Instant::now();
    assert!(text.focused_text(Instant::now() + Duration::from_millis(100)).is_err());
    assert!(started.elapsed() < Duration::from_millis(350));

    let broken = LinuxText::start(|| Err::<FakeText, _>("no AT-SPI bus"));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(broken.degrade_reason(), Some(DegradeReason::NoAx));
    // No AT-SPI at all: empty text, so the pipeline falls back to OCR.
    let none = broken.focused_text(Instant::now() + Duration::from_millis(200)).expect("no text");
    assert!(none.text_nodes.is_empty());
    assert_eq!((none.bundle_id.as_str(), none.app_name.as_str()), ("unknown", "Unknown app"));

    let off = LinuxText::start(|| Ok(reader(Err(NO_AX), Duration::ZERO)));
    let empty = off.focused_text(Instant::now() + Duration::from_secs(1)).expect("ocr only");
    assert!(empty.text_nodes.is_empty() && !empty.contains_secure_field);
    assert_eq!(off.degrade_reason(), Some(DegradeReason::NoAx));
    off.focused_text(Instant::now() + Duration::from_secs(1)).expect("ocr only");
    let on = off.focused_text(Instant::now() + Duration::from_secs(1)).expect("turned on");
    assert_eq!(on.bundle_id, "org.mozilla.firefox", "read through AT-SPI again");
    assert_eq!(off.degrade_reason(), None);

    // Accessibility off on a desktop with a window list (KDE, wlroots): the
    // compositor still names the app and the title; no text is read.
    let kate = FocusedRead {
        app: AppIdentity::new(7, ["org.kde.kate".to_owned()], "org.kde.kate".into()),
        title: "notes.txt — Kate".into(),
        walked: Walked::default(),
    };
    let named = LinuxText::start(move || {
        Ok(FakeText { compositor: Some(kate), ..reader(Err(NO_AX), Duration::ZERO) })
    });
    let read = named.focused_text(Instant::now() + Duration::from_secs(1)).expect("ocr only");
    assert_eq!(named.degrade_reason(), Some(DegradeReason::NoAx));
    assert_eq!(read.bundle_id, "org.kde.kate");
    assert_eq!(read.window_title.as_deref(), Some("notes.txt — Kate"));
    assert!(read.text_nodes.is_empty());
}

struct FakeOcr {
    no_language: AtomicBool,
    seen: Mutex<Option<(u32, u32)>>,
}

impl OcrOs for FakeOcr {
    fn recognize(&self, _rgba: &[u8], width: u32, height: u32) -> Result<Vec<OcrLine>, OcrFailure> {
        *self.seen.lock().unwrap() = Some((width, height));
        if self.no_language.load(Ordering::Relaxed) {
            return Err(OcrFailure::NoLanguage);
        }
        Ok(vec![OcrLine {
            text: "Hello".into(),
            words: vec![(0.0, 0.0, f32::from(u16::try_from(width / 2).unwrap_or(1)), 10.0)],
        }])
    }
}

#[test]
fn tesseract_ocr_meets_the_contract_scales_big_frames_and_reports_missing_data() {
    let os = Arc::new(FakeOcr { no_language: AtomicBool::new(false), seen: Mutex::new(None) });
    let ocr = LinuxOcr::new(Arc::clone(&os), Some(1_000));
    ocr_engine(&ocr);
    let rgba = vec![255_u8; 4000 * 100 * 4];
    let blocks = ocr
        .recognize(
            Image { rgba: &rgba, width: 4000, height: 100 },
            OcrLevel::Fast,
            Instant::now() + Duration::from_secs(2),
        )
        .expect("ocr");
    assert_eq!(*os.seen.lock().unwrap(), Some((1000, 25)), "scaled under the cap");
    assert!((blocks[0].width - 0.5).abs() < 1e-6, "boxes stay normalized");

    os.no_language.store(true, Ordering::Relaxed);
    let small = Image { rgba: &rgba[..64 * 64 * 4], width: 64, height: 64 };
    assert!(ocr
        .recognize(small, OcrLevel::Accurate, Instant::now() + Duration::from_secs(2))
        .is_err());
    assert_eq!(ocr.degrade_reason(), Some(DegradeReason::NoOcrLanguage));
    os.no_language.store(false, Ordering::Relaxed);
    ocr.recognize(
        Image { rgba: &rgba[..64 * 64 * 4], width: 64, height: 64 },
        OcrLevel::Fast,
        Instant::now() + Duration::from_secs(2),
    )
    .expect("data installed");
    assert_eq!(ocr.degrade_reason(), None);
}

/// Events from a script, and a settable idle age.
struct FakeEvents {
    events: Arc<Mutex<std::collections::VecDeque<OsEvent>>>,
    input_age: Arc<AtomicI64>,
}

impl TriggerOs for FakeEvents {
    fn next_event(&self, timeout: Duration) -> Option<OsEvent> {
        let next = self.events.lock().unwrap().pop_front();
        if next.is_none() {
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
        }
        next
    }
    fn input_age_ms(&self) -> i64 {
        self.input_age.load(Ordering::Relaxed)
    }
}

/// Collects triggers until `expected` have arrived (or 3 s passed), then for
/// a quiet period of `wait`, so a late extra trigger is still seen. Waiting
/// for the count instead of a fixed window keeps the test stable on a busy
/// machine; the worker polls every `POLL`.
fn drain_expecting(
    source: &Arc<LinuxTriggers>,
    expected: usize,
    wait: Duration,
) -> Vec<TriggerKind> {
    use futures_core::Stream;
    let mut stream = std::pin::pin!(source.trigger_stream());
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let give_up = Instant::now() + Duration::from_secs(3);
    let mut kinds = Vec::new();
    let mut quiet_until: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if quiet_until.is_some_and(|until| now >= until) || now >= give_up {
            return kinds;
        }
        if quiet_until.is_none() && kinds.len() >= expected {
            quiet_until = Some(now + wait);
        }
        match stream.as_mut().poll_next(&mut context) {
            std::task::Poll::Ready(Some(trigger)) => kinds.push(trigger.kind),
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn drain(source: &Arc<LinuxTriggers>, wait: Duration) -> Vec<TriggerKind> {
    drain_expecting(source, 0, wait)
}

#[test]
fn focus_events_become_debounced_triggers_and_idle_follows_the_idle_counter() {
    let clock = Arc::new(TestClock::new(1_000_000));
    let input_age = Arc::new(AtomicI64::new(1_000));
    // An app switch and its own events (title, focus landing, the same
    // switch from a second source): one trigger. Then another app.
    let script = [
        OsEvent::Activated { app: "1201".into() },
        OsEvent::Title,
        OsEvent::Focus,
        OsEvent::Activated { app: "1201".into() },
        OsEvent::Activated { app: "1302".into() },
    ];
    let events = Arc::new(Mutex::new(script.into_iter().collect()));
    let os = FakeEvents { events: Arc::clone(&events), input_age: Arc::clone(&input_age) };
    let source = Arc::new(LinuxTriggers::start_with(os, Duration::from_secs(30), clock.clone()));
    trigger_source(source.as_ref());
    assert_eq!(
        drain_expecting(&source, 2, Duration::from_millis(250)),
        vec![TriggerKind::AppSwitch, TriggerKind::AppSwitch]
    );
    clock.advance(600);
    assert!(drain(&source, Duration::from_millis(250)).is_empty(), "the switches' own events");
    // Later, the user's own focus and title changes: debounced into one.
    events.lock().unwrap().extend([OsEvent::Title, OsEvent::Focus, OsEvent::Title]);
    std::thread::sleep(Duration::from_millis(300));
    clock.advance(600);
    assert_eq!(
        drain_expecting(&source, 1, Duration::from_millis(250)),
        vec![TriggerKind::WindowFocus],
        "one focus trigger after 500 ms"
    );
    clock.advance(31_000);
    assert_eq!(drain_expecting(&source, 1, Duration::from_millis(250)), vec![TriggerKind::Idle]);
    input_age.store(120_000, Ordering::Relaxed);
    clock.advance(31_000);
    assert!(drain(&source, Duration::from_millis(350)).is_empty(), "away: no idle capture");
    input_age.store(0, Ordering::Relaxed);
    source.set_idle_captures(false);
    clock.advance(31_000);
    assert!(drain(&source, Duration::from_millis(350)).is_empty());
}
