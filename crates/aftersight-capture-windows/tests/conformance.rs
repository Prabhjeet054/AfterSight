//! The capture conformance suite (ADR 0041) over the Windows adapters,
//! driven by a fake OS layer, so it runs on every CI leg. The real OS layer
//! (`win`) has its own tests on the Windows leg, and the live run sheet is
//! `docs/testing/windows-capture.md`.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
use aftersight_capture_windows::adapters::{
    CaptureMode, WindowsOcr, WindowsScreen, WindowsText, WindowsTriggers,
};
use aftersight_capture_windows::model::{
    FocusedRead, Frame, GrabError, HookEvent, OcrFailure, OcrLine, OcrOs, OsDisplay, Rect,
    ScreenOs, TextOs, TriggerOs, WindowInfo,
};
use aftersight_capture_windows::uia_walk::{HitPicker, Walked};
use aftersight_config::ScrubLevel;
use aftersight_core::TestClock;

const PRIMARY: Rect = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
const RIGHT: Rect = Rect { left: 1920, top: 0, right: 3840, bottom: 1080 };

fn window(hwnd: u64, app: &str, rect: Rect) -> WindowInfo {
    WindowInfo {
        hwnd,
        pid: 100 + u32::try_from(hwnd).unwrap_or(0),
        app_id: app.to_owned(),
        rect,
        visible: true,
        ..WindowInfo::default()
    }
}

#[derive(Default)]
struct FakeScreen {
    windows: Mutex<Vec<WindowInfo>>,
    /// Windows that appear while a monitor grab runs.
    appear_during_grab: Mutex<Vec<WindowInfo>>,
    deny: AtomicBool,
    window_grabs: Mutex<Vec<u64>>,
    display_grabs: AtomicU32,
}

impl FakeScreen {
    fn with(windows: Vec<WindowInfo>) -> Self {
        Self { windows: Mutex::new(windows), ..Self::default() }
    }
}

fn frame(shown: Rect, max_edge: u32) -> Frame {
    let (width, height) =
        aftersight_capture_windows::pixels::fit(shown.width(), shown.height(), max_edge);
    Frame { width, height, rgba: vec![200; (width * height * 4) as usize], shown }
}

impl ScreenOs for FakeScreen {
    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str> {
        Ok(vec![
            OsDisplay { id: 1, name: "display-1".into(), rect: PRIMARY, primary: true },
            OsDisplay { id: 2, name: "display-2".into(), rect: RIGHT, primary: false },
        ])
    }
    fn foreground(&self) -> Option<WindowInfo> {
        self.windows.lock().unwrap().first().cloned()
    }
    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str> {
        Ok(self.windows.lock().unwrap().clone())
    }
    fn grab_window(&self, hwnd: u64, max_edge: u32) -> Result<Frame, GrabError> {
        if self.deny.load(Ordering::Relaxed) {
            return Err(GrabError::AccessDenied);
        }
        self.window_grabs.lock().unwrap().push(hwnd);
        let rect = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.hwnd == hwnd)
            .map(|w| w.rect)
            .ok_or(GrabError::Gone)?;
        Ok(frame(rect, max_edge))
    }
    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError> {
        if self.deny.load(Ordering::Relaxed) {
            return Err(GrabError::AccessDenied);
        }
        self.display_grabs.fetch_add(1, Ordering::Relaxed);
        let appeared: Vec<WindowInfo> = self.appear_during_grab.lock().unwrap().drain(..).collect();
        self.windows.lock().unwrap().extend(appeared);
        Ok(frame(if display_id == 1 { PRIMARY } else { RIGHT }, max_edge))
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

#[test]
fn both_modes_meet_the_screen_contract() {
    for mode in [CaptureMode::Window, CaptureMode::Monitor] {
        let os = Arc::new(FakeScreen::with(vec![window(
            1,
            "notepad.exe",
            Rect { left: 100, top: 100, right: 900, bottom: 700 },
        )]));
        screen_source(&WindowsScreen::new(os, mode, options(&[])));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_privacy_gate_holds_in_both_modes() {
    for mode in [CaptureMode::Window, CaptureMode::Monitor] {
        let os = Arc::new(FakeScreen::with(vec![window(1, "notepad.exe", PRIMARY)]));
        privacy_gate(Arc::new(WindowsScreen::new(os, mode, options(&[])))).await;
    }
}

#[test]
fn window_mode_grabs_only_the_foreground_window_and_never_an_excluded_one() {
    let os = Arc::new(FakeScreen::with(vec![
        window(1, "notepad.exe", Rect { left: 100, top: 100, right: 900, bottom: 700 }),
        window(2, "1password.exe", Rect { left: 200, top: 200, right: 600, bottom: 600 }),
    ]));
    let screen =
        WindowsScreen::new(Arc::clone(&os), CaptureMode::Window, options(&["1password.exe"]));
    // An excluded window behind the foreground one does not matter: only
    // the foreground window's own pixels are captured.
    assert!(!screen.excluded_visible(1));
    let buffer = capture(&screen, 1).expect("foreground window");
    assert_eq!((buffer.width(), buffer.height()), (640, 480));
    assert_eq!(*os.window_grabs.lock().unwrap(), vec![1]);

    // The excluded app comes to the front: no capture item is created.
    os.windows.lock().unwrap().swap(0, 1);
    let error = capture(&screen, 1).err().expect("excluded foreground");
    assert!(CaptureError::is_excluded_visible(&error));
    assert_eq!(os.window_grabs.lock().unwrap().len(), 1, "no grab was attempted");
    // The foreground window is not on the other monitor.
    os.windows.lock().unwrap().swap(0, 1);
    assert!(capture(&screen, 2).is_err());
}

#[test]
fn monitor_mode_refuses_any_monitor_with_an_excluded_window_before_and_after_the_grab() {
    let os = Arc::new(FakeScreen::with(vec![
        window(1, "notepad.exe", PRIMARY),
        // Behind the notepad window, straddling into the right monitor.
        window(2, "KeePassXC.exe", Rect { left: 1800, top: 0, right: 2100, bottom: 400 }),
    ]));
    let screen =
        WindowsScreen::new(Arc::clone(&os), CaptureMode::Monitor, options(&["keepassxc.exe"]));
    assert!(screen.excluded_visible(1) && screen.excluded_visible(2));
    assert!(CaptureError::is_excluded_visible(&capture(&screen, 1).err().expect("refused")));
    assert_eq!(os.display_grabs.load(Ordering::Relaxed), 0, "never captured then masked");

    // Cloaked (another virtual desktop): not drawn, so not refused.
    os.windows.lock().unwrap()[1].cloaked = true;
    assert!(!screen.excluded_visible(1));
    capture(&screen, 1).expect("cloaked window does not block");

    // Appears during the grab: the frame is dropped.
    os.appear_during_grab.lock().unwrap().push(window(
        3,
        "keepassxc.exe",
        Rect { left: 10, top: 10, right: 300, bottom: 300 },
    ));
    assert!(CaptureError::is_excluded_visible(&capture(&screen, 1).err().expect("dropped")));
}

#[test]
fn access_denied_fails_closed_and_reports_a_permission_fault() {
    let os = Arc::new(FakeScreen::with(vec![window(1, "notepad.exe", PRIMARY)]));
    let screen = WindowsScreen::new(Arc::clone(&os), CaptureMode::Window, options(&[]));
    os.deny.store(true, Ordering::Relaxed);
    assert!(capture(&screen, 1).is_err());
    assert_eq!(screen.fault_reason(), Some(FaultReason::PermissionRevoked));
    os.deny.store(false, Ordering::Relaxed);
    capture(&screen, 1).expect("allowed again");
    assert_eq!(screen.fault_reason(), None);
}

/// A text reader over fixed reads.
struct FakeText {
    read: FocusedRead,
    delay: Duration,
}

impl TextOs for FakeText {
    fn read(
        &mut self,
        expired: &dyn Fn() -> bool,
        hits: Option<HitPicker<'_>>,
    ) -> Result<Option<FocusedRead>, &'static str> {
        std::thread::sleep(self.delay);
        if expired() {
            return Err("deadline");
        }
        let mut read = self.read.clone();
        if let Some(hits) = hits {
            read.walked.frames = hits(&read.walked.text_nodes)
                .into_iter()
                .map(|node| (node, Rect { left: 5, top: 5, right: 50, bottom: 20 }))
                .collect();
        }
        Ok(Some(read))
    }
}

fn read(walked: Walked) -> FocusedRead {
    FocusedRead {
        app_id: "msedge.exe".into(),
        app_name: "msedge".into(),
        title: "Inbox - Microsoft Edge".into(),
        walked,
    }
}

#[test]
fn uia_text_meets_the_contract_and_never_returns_a_password() {
    let plain = read(Walked {
        text_nodes: vec!["Hello".into(), "card 4111 1111 1111 1111".into()],
        url: Some("https://example.org".into()),
        ..Walked::default()
    });
    let text = WindowsText::start(move || Ok(FakeText { read: plain, delay: Duration::ZERO }));
    text_source(&text);
    let snapshot = text.focused_text(Instant::now() + Duration::from_secs(1)).expect("read");
    assert_eq!(snapshot.bundle_id, "msedge.exe");
    assert_eq!(snapshot.url.as_deref(), Some("https://example.org"));
    let located = text
        .located_text(Instant::now() + Duration::from_secs(1), ScrubLevel::Standard)
        .expect("located");
    assert!(located.frames.iter().all(|frame| frame.node < located.snapshot.text_nodes.len()));

    let secure = read(Walked { secure_focused: true, ..Walked::default() });
    let text = WindowsText::start(move || Ok(FakeText { read: secure, delay: Duration::ZERO }));
    text_source_secure_field(&text, "hunter2-canary");
    assert_eq!(text.degrade_reason(), None);
}

#[test]
fn a_hung_uia_provider_costs_one_deadline_and_a_missing_one_degrades() {
    let slow = read(Walked::default());
    let text =
        WindowsText::start(move || Ok(FakeText { read: slow, delay: Duration::from_millis(400) }));
    let started = Instant::now();
    assert!(text.focused_text(Instant::now() + Duration::from_millis(100)).is_err());
    assert!(started.elapsed() < Duration::from_millis(350));

    let broken = WindowsText::start(|| Err::<FakeText, _>("no UI Automation"));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(broken.degrade_reason(), Some(DegradeReason::NoAx));
    assert!(broken.focused_text(Instant::now() + Duration::from_millis(200)).is_err());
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
fn windows_ocr_meets_the_contract_scales_big_frames_and_reports_a_missing_language() {
    let os = Arc::new(FakeOcr { no_language: AtomicBool::new(false), seen: Mutex::new(None) });
    let ocr = WindowsOcr::new(Arc::clone(&os), Some(1_000));
    ocr_engine(&ocr);
    let rgba = vec![255_u8; 4000 * 100 * 4];
    let blocks = ocr
        .recognize(
            Image { rgba: &rgba, width: 4000, height: 100 },
            OcrLevel::Fast,
            Instant::now() + Duration::from_secs(2),
        )
        .expect("ocr");
    assert_eq!(*os.seen.lock().unwrap(), Some((1000, 25)), "scaled under the OS limit");
    assert!((blocks[0].width - 0.5).abs() < 1e-6, "boxes stay normalized");

    os.no_language.store(true, Ordering::Relaxed);
    assert!(ocr
        .recognize(
            Image { rgba: &rgba[..64 * 64 * 4], width: 64, height: 64 },
            OcrLevel::Accurate,
            Instant::now() + Duration::from_secs(2)
        )
        .is_err());
    assert_eq!(ocr.degrade_reason(), Some(DegradeReason::NoOcrLanguage));
    os.no_language.store(false, Ordering::Relaxed);
    ocr.recognize(
        Image { rgba: &rgba[..64 * 64 * 4], width: 64, height: 64 },
        OcrLevel::Fast,
        Instant::now() + Duration::from_secs(2),
    )
    .expect("language installed");
    assert_eq!(ocr.degrade_reason(), None);
}

/// Hook events from a script, and a settable input age.
struct FakeHooks {
    events: Mutex<std::collections::VecDeque<HookEvent>>,
    input_age: Arc<std::sync::atomic::AtomicI64>,
}

impl TriggerOs for FakeHooks {
    fn next_hook(&self, timeout: Duration) -> Option<HookEvent> {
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

fn drain(source: &Arc<WindowsTriggers>, wait: Duration) -> Vec<TriggerKind> {
    use futures_core::Stream;
    let mut stream = std::pin::pin!(source.trigger_stream());
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let until = Instant::now() + wait;
    let mut kinds = Vec::new();
    while Instant::now() < until {
        match stream.as_mut().poll_next(&mut context) {
            std::task::Poll::Ready(Some(trigger)) => kinds.push(trigger.kind),
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    kinds
}

#[test]
fn hooks_become_debounced_triggers_and_idle_follows_input_age() {
    let clock = Arc::new(TestClock::new(1_000_000));
    let input_age = Arc::new(std::sync::atomic::AtomicI64::new(1_000));
    let events = [
        HookEvent::Foreground { pid: 7 },
        HookEvent::ForegroundTitle,
        HookEvent::ForegroundTitle,
        HookEvent::Restored,
        HookEvent::Foreground { pid: 7 },
        HookEvent::Foreground { pid: 8 },
    ];
    let hooks = FakeHooks {
        events: Mutex::new(events.into_iter().collect()),
        input_age: Arc::clone(&input_age),
    };
    let source =
        Arc::new(WindowsTriggers::start_with(hooks, Duration::from_secs(30), clock.clone()));
    trigger_source(source.as_ref());
    let first = drain(&source, Duration::from_millis(150));
    assert_eq!(
        first,
        vec![TriggerKind::AppSwitch, TriggerKind::AppSwitch],
        "same-process events debounce"
    );
    clock.advance(600);
    assert_eq!(
        drain(&source, Duration::from_millis(150)),
        vec![TriggerKind::WindowFocus],
        "one focus trigger after 500 ms"
    );
    clock.advance(31_000);
    assert_eq!(drain(&source, Duration::from_millis(150)), vec![TriggerKind::Idle]);
    // Away (no input for a minute): no idle capture.
    input_age.store(120_000, Ordering::Relaxed);
    clock.advance(31_000);
    assert!(drain(&source, Duration::from_millis(150)).is_empty());
    // Idle captures turned off: none either.
    input_age.store(0, Ordering::Relaxed);
    source.set_idle_captures(false);
    clock.advance(31_000);
    assert!(drain(&source, Duration::from_millis(150)).is_empty());
}
