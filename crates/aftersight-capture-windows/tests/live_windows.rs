//! Live capture tests on a real Windows desktop session
//! (`docs/testing/windows-capture.md`, items 1 to 8).
//!
//! Every test is `#[ignore]`: CI runners have no interactive desktop. Run
//! them as the signed-in user, not elevated, with nothing else on screen
//! moving, one at a time:
//!
//! ```text
//! cargo test -p aftersight-capture-windows --test live_windows -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! `cargo test` builds `examples/capture_fixture.rs`, the window most tests
//! drive. Each test prints a `RESULT` line with its numbers for the results
//! table. Requirements per test are in the run sheet: a 1920x1080 or larger
//! primary display, an OCR language, Edge and Chrome, a 150 % display for
//! item 6, the Graphics Tools optional feature for item 8.

#![cfg(windows)]
#![allow(
    unsafe_code,
    clippy::undocumented_unsafe_blocks,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::missing_panics_doc
)]

use std::future::Future;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use aftersight_capture::engine::screen::{AllowedMonitors, ScreenOptions};
use aftersight_capture::{
    conformance, DbMediaSealer, DbWriterSink, FrameSink, OcrEngine, PersistFrame, Pipeline,
    PipelineConfig, PipelineEvent, PipelineParts, ScreenSource, SinkError, SkipReason, SystemState,
    TextSource, Trigger, TriggerKind,
};
use aftersight_capture_windows::adapters::{
    CaptureMode, WindowsOcr, WindowsScreen, WindowsText, WindowsTriggers,
};
use aftersight_capture_windows::model::{OcrOs, ScreenOs, WindowInfo};
use aftersight_capture_windows::win::{decode_jpeg, UiaReader, WinHooks, WinOcr, WinScreen};
use aftersight_config::ScrubLevel;
use aftersight_core::{Clock, FrameId, Metrics, SystemClock};
use aftersight_crypto::{decrypt_stream, derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetGuiResources, GetProcessHandleCount, GR_GDIOBJECTS, GR_USEROBJECTS,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VK_MENU,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, SetForegroundWindow, SetWindowPos, ShowWindow, HWND_TOP, SWP_SHOWWINDOW,
    SW_RESTORE,
};

/// The fixture's image name: what an exclusion entry names.
const FIXTURE_EXE: &str = "capture_fixture.exe";
const URL: &str = "https://example.org/";

// ---------------------------------------------------------------------------
// Fixture windows
// ---------------------------------------------------------------------------

type Rect4 = (i32, i32, i32, i32);

/// One `capture_fixture` process. Killed on drop.
struct Fixture {
    child: Child,
    hwnd: u64,
    window: Rect4,
    text: Option<Rect4>,
    password: Option<Rect4>,
}

fn fixture_exe() -> PathBuf {
    if let Some(path) = std::env::var_os("AFTERSIGHT_FIXTURE_EXE") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("test exe");
    exe.ancestors()
        .map(|dir| dir.join("examples").join(FIXTURE_EXE))
        .find(|candidate| candidate.is_file())
        .expect("capture_fixture.exe not found: run through `cargo test`, which builds examples, or set AFTERSIGHT_FIXTURE_EXE")
}

fn rect(value: &str) -> Option<Rect4> {
    let parts: Vec<i32> = value.split(',').filter_map(|part| part.parse().ok()).collect();
    (parts.len() == 4).then(|| (parts[0], parts[1], parts[2], parts[3]))
}

impl Fixture {
    fn spawn(args: &[&str]) -> Self {
        let mut child = Command::new(fixture_exe())
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .expect("start capture_fixture");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = tx.send(line);
        });
        let line = rx.recv_timeout(Duration::from_secs(15)).expect("fixture ready line");
        let field = |name: &str| {
            line.split_whitespace()
                .find_map(|part| part.strip_prefix(name))
                .unwrap_or("-")
                .to_owned()
        };
        let fixture = Self {
            hwnd: field("hwnd=").parse().expect("hwnd"),
            window: rect(&field("window=")).expect("window rect"),
            text: rect(&field("text=")),
            password: rect(&field("password=")),
            child,
        };
        std::thread::sleep(Duration::from_millis(500));
        fixture
    }

    fn front(&self) {
        bring_to_front(self.hwnd);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hwnd(value: u64) -> HWND {
    HWND(value as usize as *mut _)
}

/// Moves `window` to the foreground. An Alt press first makes this process
/// the one that received the last input, the documented condition for
/// `SetForegroundWindow` to be honoured.
fn bring_to_front(window: u64) {
    let target = hwnd(window);
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VK_MENU, dwFlags: flags, ..Default::default() },
        },
    };
    for _ in 0..5 {
        unsafe {
            let _ = ShowWindow(target, SW_RESTORE);
            let inputs = [key(Default::default()), key(KEYEVENTF_KEYUP)];
            SendInput(&inputs, size_of::<INPUT>() as i32);
            let _ = SetForegroundWindow(target);
        }
        let until = Instant::now() + Duration::from_millis(600);
        while Instant::now() < until {
            if unsafe { GetForegroundWindow() } == target {
                std::thread::sleep(Duration::from_millis(300));
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    panic!("window {window} could not be brought to the foreground");
}

fn place(window: u64, (x, y, width, height): Rect4) {
    unsafe {
        let _ = SetWindowPos(hwnd(window), Some(HWND_TOP), x, y, width, height, SWP_SHOWWINDOW);
    }
}

/// Waits for a top-level window that `pick` accepts.
fn wait_window(pick: impl Fn(&WindowInfo) -> bool, limit: Duration) -> WindowInfo {
    let os = WinScreen::new(false);
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if let Some(found) = os.windows().expect("windows").into_iter().find(|info| pick(info)) {
            return found;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("the expected window did not appear within {limit:?}");
}

fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// A value no screen holds by chance.
fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let mut value = nanos;
    let mut tail = String::new();
    while tail.len() < 24 {
        let digit = (value % 36) as u32;
        tail.push(char::from_digit(digit, 36).expect("digit"));
        value = value / 36 + 7_919 * u128::from(digit + 1);
    }
    format!("{prefix}{tail}")
}

// ---------------------------------------------------------------------------
// A pipeline over the real adapters, storing into a real database
// ---------------------------------------------------------------------------

struct Store {
    dir: tempfile::TempDir,
    media: PathBuf,
    db: CaptureDb,
}

fn open_store() -> Store {
    let dir = tempfile::tempdir().expect("temp");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media dir");
    let master = MasterKey::generate().expect("os rng");
    let db = CaptureDb::open(
        dir.path(),
        &derive_key(&master, KeyClass::Db, b"").expect("key"),
        WriterSecrets {
            media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("key"),
            audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("key"),
            audit_key: derive_key(&master, KeyClass::Audit, b"").expect("key"),
        },
        Arc::new(NopMediaCleanup),
        "0.3.0-live",
        &SystemClock,
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open the database");
    Store { dir, media, db }
}

fn config(excluded: &[&str]) -> PipelineConfig {
    PipelineConfig {
        min_interval_ms: 0,
        coalesce: Duration::from_millis(300),
        excluded_bundles: excluded.iter().map(|&id| id.to_owned()).collect(),
        excluded_title_globs: Vec::new(),
        ocr_preferred: Vec::new(),
        skip_private: true,
        pause_on_lock: true,
        enabled: true,
        scrub_level: ScrubLevel::Strict,
        jpeg_quality: 85,
        ax_deadline: Duration::from_millis(1_500),
        grab_deadline: Duration::from_secs(3),
        ocr_deadline: Duration::from_secs(5),
        scrub_deadline: Duration::from_millis(500),
        encode_deadline: Duration::from_secs(3),
        persist_deadline: Duration::from_secs(5),
    }
}

fn options(excluded: &[&str], allowed: AllowedMonitors) -> ScreenOptions {
    ScreenOptions {
        max_frame_dimension: 4_096,
        excluded_bundles: excluded.iter().map(|&id| id.to_owned()).collect(),
        allowed,
        ..ScreenOptions::default()
    }
}

/// The primary display: its id for `AllowedMonitors` and its rectangle.
fn primary() -> (i64, aftersight_capture_windows::model::Rect) {
    let display = WinScreen::new(false)
        .displays()
        .expect("displays")
        .into_iter()
        .find(|display| display.primary)
        .expect("a primary display");
    (display.id, display.rect)
}

struct Awake;

impl SystemState for Awake {
    fn is_screen_locked(&self) -> bool {
        false
    }
    fn is_paused(&self) -> bool {
        false
    }
    fn is_sleeping(&self) -> bool {
        false
    }
}

/// What one stored frame said, copied before the database sink.
#[derive(Clone, Debug)]
struct Rec {
    id: i64,
    ts: i64,
    app: String,
    text: String,
    url: Option<String>,
    redactions: i64,
    media: Option<String>,
    boxes: usize,
}

struct Recording {
    inner: DbWriterSink,
    seen: Mutex<Vec<Rec>>,
}

impl FrameSink for Recording {
    fn persist<'a>(
        &'a self,
        frame: PersistFrame,
    ) -> Pin<Box<dyn Future<Output = Result<(), SinkError>> + Send + 'a>> {
        let rec = Rec {
            id: frame.frame_id.as_raw(),
            ts: frame.ts,
            app: frame.bundle_id.clone(),
            text: frame.text.clone(),
            url: frame.url.clone(),
            redactions: frame.redaction_count,
            media: frame.media_path.clone(),
            boxes: frame.boxes.len(),
        };
        Box::pin(async move {
            self.inner.persist(frame).await?;
            self.seen.lock().unwrap_or_else(PoisonError::into_inner).push(rec);
            Ok(())
        })
    }
}

struct Outcome {
    frames: Vec<Rec>,
    skipped: Vec<SkipReason>,
}

struct Harness {
    store: Store,
    pipeline: Pipeline,
    sink: Arc<Recording>,
    events: tokio::sync::broadcast::Receiver<PipelineEvent>,
}

impl Harness {
    fn start(mode: CaptureMode, excluded: &[&str], allowed: AllowedMonitors) -> Self {
        let screen = WindowsScreen::new(WinScreen::new(false), mode, options(excluded, allowed));
        Self::with_screen(Arc::new(screen), excluded)
    }

    fn with_screen(screen: Arc<dyn ScreenSource>, excluded: &[&str]) -> Self {
        let store = open_store();
        let sink = Arc::new(Recording {
            inner: DbWriterSink::new(store.db.writer().clone()),
            seen: Mutex::new(Vec::new()),
        });
        let text: Arc<dyn TextSource> =
            Arc::new(WindowsText::start(|| UiaReader::new().map_err(|_| "UI Automation failed")));
        let ocr: Arc<dyn OcrEngine> = Arc::new(WindowsOcr::new(WinOcr, WinOcr::max_dimension()));
        let pipeline = Pipeline::start(PipelineParts {
            screen,
            text,
            ocr,
            system: Arc::new(Awake),
            sink: Arc::clone(&sink) as Arc<dyn FrameSink>,
            sealer: Arc::new(DbMediaSealer::new(store.db.writer().clone(), &store.media)),
            config: config(excluded),
            metrics: Arc::new(Metrics::new()),
        });
        let events = pipeline.subscribe();
        Self { store, pipeline, sink, events }
    }

    /// One manual trigger, then everything it caused.
    async fn capture(&mut self) -> Outcome {
        while self.events.try_recv().is_ok() {}
        self.sink.seen.lock().unwrap_or_else(PoisonError::into_inner).clear();
        self.pipeline.push(Trigger::all(TriggerKind::Manual, SystemClock.now_ms()));
        tokio::time::sleep(Duration::from_millis(400)).await;
        tokio::time::timeout(Duration::from_secs(30), self.pipeline.settled())
            .await
            .expect("the pipeline settled");
        let mut skipped = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            if let PipelineEvent::FrameSkipped { reason } = event {
                skipped.push(reason);
            }
        }
        let frames = self.sink.seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
        Outcome { frames, skipped }
    }

    /// Decrypts and decodes the stored image of `rec`.
    async fn image(&self, rec: &Rec) -> (Vec<u8>, u32, u32) {
        let relative = rec.media.as_deref().expect("the frame stored an image");
        let opened =
            self.store.db.writer().open_segment_key(rec.ts).await.expect("the segment key");
        let file = std::fs::File::open(self.store.media.join(relative)).expect("media file");
        let mut reader =
            decrypt_stream(&opened.key, FrameId::from_raw(rec.id), file).expect("decrypt");
        let mut jpeg = Vec::new();
        reader.read_to_end(&mut jpeg).expect("decrypt the image");
        decode_jpeg(&jpeg).expect("decode the image")
    }
}

/// Pixels within `tolerance` of `rgb` in `rgba`.
fn count_color(rgba: &[u8], rgb: (u8, u8, u8), tolerance: u8) -> usize {
    let near = |a: u8, b: u8| a.abs_diff(b) <= tolerance;
    rgba.as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| near(pixel[0], rgb.0) && near(pixel[1], rgb.1) && near(pixel[2], rgb.2))
        .count()
}

/// Share of the pixels of `area` (image coordinates) within `tolerance` of `rgb`.
fn share_in(image: (&[u8], u32, u32), area: Rect4, rgb: (u8, u8, u8), tolerance: u8) -> f64 {
    let (rgba, width, height) = image;
    let (x0, y0) = (area.0.max(0) as u32, area.1.max(0) as u32);
    let (x1, y1) = ((area.2.max(0) as u32).min(width), (area.3.max(0) as u32).min(height));
    let (mut hits, mut total) = (0_usize, 0_usize);
    for y in y0..y1 {
        for x in x0..x1 {
            let at = ((y * width + x) * 4) as usize;
            total += 1;
            if rgba[at].abs_diff(rgb.0) <= tolerance
                && rgba[at + 1].abs_diff(rgb.1) <= tolerance
                && rgba[at + 2].abs_diff(rgb.2) <= tolerance
            {
                hits += 1;
            }
        }
    }
    if total == 0 {
        0.0
    } else {
        hits as f64 / total as f64
    }
}

/// Every file under `dir`, recursively.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

/// Files whose raw bytes hold `needle` as UTF-8 or UTF-16LE.
fn files_containing(paths: &[PathBuf], needle: &str) -> Vec<PathBuf> {
    let utf8 = needle.as_bytes().to_vec();
    let utf16: Vec<u8> = needle.encode_utf16().flat_map(u16::to_le_bytes).collect();
    paths
        .iter()
        .filter(|path| {
            let bytes = std::fs::read(path).unwrap_or_default();
            [&utf8, &utf16]
                .iter()
                .any(|needle| bytes.windows(needle.len()).any(|w| w == &needle[..]))
        })
        .cloned()
        .collect()
}

/// The whole test process logs at TRACE into one file, with no redaction
/// layer, so a value that reaches any log line is found by the grep.
fn log_file() -> &'static Path {
    static LOG: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    let (_, path) = LOG.get_or_init(|| {
        let dir = tempfile::tempdir().expect("log dir");
        let path = dir.path().join("trace.log");
        let file = std::fs::File::create(&path).expect("log file");
        let _ = tracing_subscriber::fmt()
            .with_writer(Mutex::new(file))
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .try_init();
        (dir, path)
    });
    path
}

// ---------------------------------------------------------------------------
// 1. Conformance on the real OS
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Windows 11 desktop session"]
async fn t1_capture_conformance_suite() {
    let started = Instant::now();
    let canary = unique("hunter2-canary-");
    let fixture = Fixture::spawn(&[
        "--title",
        "Aftersight conformance",
        "--text",
        "conformance",
        "--password",
        &canary,
        "--focus",
        "password",
    ]);
    fixture.front();
    for mode in [CaptureMode::Window, CaptureMode::Monitor] {
        let screen = WindowsScreen::new(WinScreen::new(false), mode, ScreenOptions::default());
        tokio::task::block_in_place(|| conformance::screen_source(&screen));
    }
    let text = WindowsText::start(|| UiaReader::new().map_err(|_| "UI Automation failed"));
    tokio::task::block_in_place(|| {
        conformance::text_source(&text);
        fixture.front();
        conformance::text_source_secure_field(&text, &canary);
        conformance::ocr_engine(&WindowsOcr::new(WinOcr, WinOcr::max_dimension()));
    });
    let triggers =
        WindowsTriggers::start(WinHooks::start().expect("WinEvent hooks"), Duration::from_secs(60));
    conformance::trigger_source(&triggers);
    let screen =
        WindowsScreen::new(WinScreen::new(false), CaptureMode::Monitor, ScreenOptions::default());
    conformance::privacy_gate(Arc::new(screen) as Arc<dyn ScreenSource>).await;
    println!("RESULT t1 conformance: pass in {:.1} s", started.elapsed().as_secs_f64());
}

// ---------------------------------------------------------------------------
// 2. Excluded apps, window mode and monitor mode
// ---------------------------------------------------------------------------

/// Win11 Notepad, opened fresh and placed at `area`. Closed on drop.
struct Notepad(WindowInfo);

impl Notepad {
    fn open(area: Rect4) -> Self {
        let before: Vec<u64> = WinScreen::new(false)
            .windows()
            .expect("windows")
            .into_iter()
            .filter(|info| info.app_id == "notepad.exe")
            .map(|info| info.hwnd)
            .collect();
        let _ = Command::new("notepad.exe").spawn().expect("start Notepad");
        let info = wait_window(
            |info| info.app_id == "notepad.exe" && info.on_screen() && !before.contains(&info.hwnd),
            Duration::from_secs(15),
        );
        place(info.hwnd, area);
        std::thread::sleep(Duration::from_millis(500));
        Self(info)
    }
}

impl Drop for Notepad {
    fn drop(&mut self) {
        kill_tree(self.0.pid);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Windows 11 desktop session"]
async fn t2_excluded_apps_yield_no_frame() {
    const COLOR: (u8, u8, u8) = (0x13, 0x57, 0x9B);
    let (display, _) = primary();
    let primary_only = || AllowedMonitors::List(vec![display.to_string()]);
    let fixture = Fixture::spawn(&[
        "--title",
        "Aftersight excluded",
        "--color",
        "13579B",
        "--x",
        "60",
        "--y",
        "80",
        "--w",
        "700",
        "--h",
        "500",
    ]);

    // a. Window mode, the excluded fixture focused.
    let mut harness = Harness::start(CaptureMode::Window, &[FIXTURE_EXE], primary_only());
    fixture.front();
    let window_fixture = harness.capture().await;
    assert!(
        window_fixture.frames.is_empty(),
        "an excluded window was stored: {:?}",
        window_fixture.frames
    );
    assert!(
        window_fixture
            .skipped
            .iter()
            .any(|r| matches!(r, SkipReason::Excluded | SkipReason::ExcludedVisible)),
        "no exclusion skip: {:?}",
        window_fixture.skipped
    );

    // b. Window mode, Notepad excluded by its image name.
    let notepad = Notepad::open((900, 80, 700, 500));
    let mut harness = Harness::start(CaptureMode::Window, &["notepad.exe"], primary_only());
    bring_to_front(notepad.0.hwnd);
    let window_notepad = harness.capture().await;
    assert!(
        window_notepad.frames.is_empty(),
        "excluded Notepad was stored: {:?}",
        window_notepad.frames
    );

    // c. Monitor mode, control: nothing excluded, Notepad in front, the
    //    fixture visible beside it. Its color must be in the frame.
    let mut harness = Harness::start(CaptureMode::Monitor, &[], primary_only());
    bring_to_front(notepad.0.hwnd);
    let control = harness.capture().await;
    let stored = control.frames.first().expect("the control run stored a frame");
    let (rgba, width, height) = harness.image(stored).await;
    let visible = count_color(&rgba, COLOR, 12);
    assert!(visible > 10_000, "the fixture color is not in the control frame ({visible} px)");

    // d. Monitor mode, the fixture excluded and visible, Notepad in front.
    let mut harness = Harness::start(CaptureMode::Monitor, &[FIXTURE_EXE], primary_only());
    bring_to_front(notepad.0.hwnd);
    let mut skipped_visible = 0;
    let mut stored_frames = 0;
    for _ in 0..5 {
        let outcome = harness.capture().await;
        stored_frames += outcome.frames.len();
        skipped_visible +=
            outcome.skipped.iter().filter(|r| **r == SkipReason::ExcludedVisible).count();
    }
    assert_eq!(stored_frames, 0, "a monitor frame was stored while an excluded window was visible");
    assert!(skipped_visible >= 5, "ExcludedVisible skips: {skipped_visible} of 5 triggers");
    drop(fixture);
    println!(
        "RESULT t2 exclusion: window/fixture frames={} skips={:?}; window/notepad frames={}; monitor control {}x{} fixture px={visible}; monitor excluded frames={stored_frames} ExcludedVisible={skipped_visible}/5",
        window_fixture.frames.len(),
        window_fixture.skipped,
        window_notepad.frames.len(),
        width,
        height,
    );
}

// ---------------------------------------------------------------------------
// 3. Our own windows are absent from monitor captures
// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs a Windows 11 desktop session"]
fn t3_own_windows_are_absent_from_monitor_captures() {
    const OWN: (u8, u8, u8) = (0xFF, 0x00, 0xFF);
    const CONTROL: (u8, u8, u8) = (0x00, 0xFF, 0x7F);
    let own = Fixture::spawn(&[
        "--title",
        "Aftersight own window",
        "--color",
        "FF00FF",
        "--affinity",
        "--x",
        "60",
        "--y",
        "80",
        "--w",
        "700",
        "--h",
        "500",
    ]);
    let control = Fixture::spawn(&[
        "--title",
        "Aftersight control",
        "--color",
        "00FF7F",
        "--x",
        "900",
        "--y",
        "80",
        "--w",
        "700",
        "--h",
        "500",
    ]);
    own.front();
    let (display, _) = primary();
    let os = WinScreen::new(false);
    let mut worst_own = 0;
    let mut least_control = usize::MAX;
    for _ in 0..5 {
        let frame = os.grab_display(display, 8_192).expect("monitor grab");
        worst_own = worst_own.max(count_color(&frame.rgba, OWN, 10));
        least_control = least_control.min(count_color(&frame.rgba, CONTROL, 10));
        std::thread::sleep(Duration::from_millis(300));
    }
    let area = |r: Rect4| ((r.2 - r.0) * (r.3 - r.1)) as usize;
    // The control's client area, at least half of its window, must show.
    assert!(
        least_control > area(control.window) / 2,
        "the control window is missing ({least_control} px)"
    );
    // A few stray pixels of that exact magenta may exist elsewhere; a window would be > 100k.
    assert!(worst_own < 500, "the WDA_EXCLUDEFROMCAPTURE window was captured ({worst_own} px)");
    println!(
        "RESULT t3 own windows: own px max={worst_own} (window area {}), control px min={least_control} (window area {})",
        area(own.window),
        area(control.window)
    );
}

// ---------------------------------------------------------------------------
// 4. A password field's value never reaches text, the database, the WAL or logs
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Windows 11 desktop session"]
async fn t4_password_canary_never_stored() {
    let log = log_file();
    let canary = unique("hunter2-canary-");
    let mut harness = Harness::start(CaptureMode::Window, &[], AllowedMonitors::All);

    // a. The password box focused: the frame is skipped before pixels.
    let focused = Fixture::spawn(&[
        "--title",
        "Aftersight sign-in",
        "--text",
        "user@example.org",
        "--password",
        &canary,
        "--focus",
        "password",
    ]);
    assert!(focused.password.is_some(), "the fixture made no password box");
    focused.front();
    let mut secure_skips = 0;
    let mut frames_a = 0;
    for _ in 0..3 {
        let outcome = harness.capture().await;
        frames_a += outcome.frames.len();
        secure_skips += outcome.skipped.iter().filter(|r| **r == SkipReason::SecureField).count();
    }
    drop(focused);

    // b. The user name box focused: the frame is stored, the password value is not read.
    let unfocused = Fixture::spawn(&[
        "--title",
        "Aftersight sign-in",
        "--text",
        "ordinary visible words",
        "--password",
        &canary,
        "--focus",
        "text",
    ]);
    unfocused.front();
    let outcome = harness.capture().await;
    let stored = outcome.frames.first().expect("the unfocused form stored a frame").clone();
    assert!(stored.text.contains("ordinary"), "UI Automation text missing: {:?}", stored.text);
    let ocr_text = if stored.media.is_some() {
        let (rgba, width, height) = harness.image(&stored).await;
        WinOcr
            .recognize(&rgba, width, height)
            .map(|lines| lines.into_iter().map(|l| l.text).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    drop(unfocused);

    // The WAL is kept (no checkpoint) so its bytes are searched as written.
    let paths = {
        let mut paths = files_under(harness.store.dir.path());
        paths.push(log.to_path_buf());
        paths
    };
    let hits = files_containing(&paths, &canary);
    let wal = paths.iter().any(|p| p.to_string_lossy().ends_with("-wal"));
    let log_bytes = std::fs::metadata(log).map(|m| m.len()).unwrap_or(0);
    harness.pipeline.drain(Duration::from_secs(5)).await;

    assert_eq!(frames_a, 0, "a frame was stored while the password box had focus");
    assert!(secure_skips >= 3, "SecureField skips: {secure_skips} of 3");
    assert!(!stored.text.contains(&canary), "frame_text holds the canary");
    assert!(!ocr_text.contains(&canary), "OCR of the stored image holds the canary");
    assert!(hits.is_empty(), "the canary is in: {hits:?}");
    println!(
        "RESULT t4 password: focused frames={frames_a} SecureField={secure_skips}/3; unfocused frame text {} chars, canary absent; {} files grepped (WAL present: {wal}, log {log_bytes} bytes), hits=0",
        stored.text.len(),
        paths.len()
    );
}

// ---------------------------------------------------------------------------
// 5. Private browser windows are skipped; normal ones are stored with the URL
// ---------------------------------------------------------------------------

fn browser(paths: &[&str]) -> Option<PathBuf> {
    paths.iter().find_map(|template| {
        let mut path = String::new();
        for (index, part) in template.split('%').enumerate() {
            if index % 2 == 1 {
                path.push_str(&std::env::var(part).ok()?);
            } else {
                path.push_str(part);
            }
        }
        let path = PathBuf::from(path);
        path.is_file().then_some(path)
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Windows 11 desktop session"]
async fn t5_private_browser_windows_are_skipped() {
    let browsers = [
        (
            "Edge",
            "msedge.exe",
            "--inprivate",
            browser(&[
                r"%ProgramFiles(x86)%\Microsoft\Edge\Application\msedge.exe",
                r"%ProgramFiles%\Microsoft\Edge\Application\msedge.exe",
            ]),
        ),
        (
            "Chrome",
            "chrome.exe",
            "--incognito",
            browser(&[
                r"%ProgramFiles%\Google\Chrome\Application\chrome.exe",
                r"%ProgramFiles(x86)%\Google\Chrome\Application\chrome.exe",
                r"%LOCALAPPDATA%\Google\Chrome\Application\chrome.exe",
            ]),
        ),
    ];
    let mut lines = Vec::new();
    for (name, image, flag, path) in browsers {
        let path = path.unwrap_or_else(|| panic!("{name} is not installed"));
        for private in [true, false] {
            let profile = tempfile::tempdir().expect("profile");
            let mut args = vec![
                format!("--user-data-dir={}", profile.path().display()),
                "--no-first-run".to_owned(),
                "--no-default-browser-check".to_owned(),
                "--new-window".to_owned(),
            ];
            if private {
                args.push(flag.to_owned());
            }
            args.push(URL.to_owned());
            let child = Command::new(&path).args(&args).spawn().expect("start the browser");
            let window = wait_window(
                |info| {
                    info.app_id == image
                        && info.on_screen()
                        && info.title.contains("Example Domain")
                },
                Duration::from_secs(30),
            );
            bring_to_front(window.hwnd);
            tokio::time::sleep(Duration::from_secs(2)).await;
            let mut harness = Harness::start(CaptureMode::Window, &[], AllowedMonitors::All);
            let outcome = harness.capture().await;
            kill_tree(child.id());
            kill_tree(window.pid);
            if private {
                assert!(
                    outcome.frames.is_empty(),
                    "{name} private window stored: {:?}",
                    outcome.frames
                );
                assert!(
                    outcome.skipped.contains(&SkipReason::PrivateWindow),
                    "{name} private: skips {:?}",
                    outcome.skipped
                );
                lines.push(format!("{name} private: frames=0 PrivateWindow"));
            } else {
                let frame = outcome.frames.first().unwrap_or_else(|| {
                    panic!("{name} normal window stored nothing: {:?}", outcome.skipped)
                });
                let url = frame.url.clone().unwrap_or_default();
                assert!(
                    url.starts_with("https://example.org"),
                    "{name} normal window URL: {url:?}"
                );
                lines.push(format!(
                    "{name} normal: frames={} url={url} app={}",
                    outcome.frames.len(),
                    frame.app
                ));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    println!("RESULT t5 browsers: {}", lines.join("; "));
}

// ---------------------------------------------------------------------------
// 6. Redaction boxes from UI Automation land on the right pixels at 150 %
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Windows 11 desktop session with a 150 % display"]
async fn t6_redaction_boxes_at_150_percent() {
    const BACKGROUND: (u8, u8, u8) = (0xFF, 0xD7, 0x00);
    let key = unique("sk_live_");
    let fixture = Fixture::spawn(&[
        "--title",
        "Aftersight DPI",
        "--color",
        "FFD700",
        "--text",
        &key,
        "--font",
        "40",
        "--x",
        "80",
        "--y",
        "80",
        "--w",
        "1200",
        "--h",
        "420",
    ]);
    let dpi = unsafe { GetDpiForWindow(hwnd(fixture.hwnd)) };
    assert_eq!(dpi, 144, "the fixture's display is at {dpi} DPI; set it to 150 % (144 DPI)");
    fixture.front();
    let mut harness = Harness::start(CaptureMode::Window, &[], AllowedMonitors::All);
    let outcome = harness.capture().await;
    let frame = outcome.frames.first().expect("the key window stored a frame").clone();
    assert!(frame.redactions >= 1, "the key was not scrubbed: {frame:?}");
    assert!(!frame.text.contains(&key), "frame_text holds the key");
    let (rgba, width, height) = harness.image(&frame).await;

    // Screen rectangles to image pixels: the frame is the window's extended
    // frame bounds, possibly scaled down.
    let window = fixture.window;
    let scale = f64::from(width) / f64::from(window.2 - window.0);
    let to_image = |r: Rect4, inset: i32| {
        let map = |value: i32, origin: i32| (f64::from(value - origin) * scale).round() as i32;
        (
            map(r.0, window.0) + inset,
            map(r.1, window.1) + inset,
            map(r.2, window.0) - inset,
            map(r.3, window.1) - inset,
        )
    };
    let text = fixture.text.expect("text rect");
    let inside = to_image(text, 6);
    let black = share_in((&rgba, width, height), inside, (0, 0, 0), 40);
    // The band between the title bar and the edit is plain background:
    // a box shifted by a DPI error would paint it.
    let above =
        (inside.0, inside.1 - (20.0 * scale) as i32, inside.2, inside.1 - (6.0 * scale) as i32);
    let background = share_in((&rgba, width, height), above, BACKGROUND, 40);
    let recovered = WinOcr
        .recognize(&rgba, width, height)
        .map(|lines| lines.into_iter().map(|l| l.text).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let tail = &key[key.len() - 10..];
    assert!(black > 0.95, "the key's box is {:.1} % filled", black * 100.0);
    assert!(
        background > 0.9,
        "the band above the key is {:.1} % background: the box is offset",
        background * 100.0
    );
    assert!(
        !recovered.contains(&key) && !recovered.contains(tail),
        "OCR recovered the key: {recovered:?}"
    );
    println!(
        "RESULT t6 DPI 150%: image {width}x{height} scale {scale:.3}; redactions={} boxes={}; key area filled {:.1} %; band above {:.1} % background; OCR {} chars, key absent",
        frame.redactions,
        frame.boxes,
        black * 100.0,
        background * 100.0,
        recovered.len()
    );
}

// ---------------------------------------------------------------------------
// 7. Ten app switches, about ten triggers
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Windows 11 desktop session"]
async fn t7_ten_app_switches_about_ten_triggers() {
    let a = Fixture::spawn(&[
        "--title",
        "Aftersight A",
        "--color",
        "336699",
        "--x",
        "60",
        "--y",
        "80",
        "--w",
        "700",
        "--h",
        "500",
    ]);
    let b = Fixture::spawn(&[
        "--title",
        "Aftersight B",
        "--color",
        "996633",
        "--x",
        "900",
        "--y",
        "80",
        "--w",
        "700",
        "--h",
        "500",
    ]);
    a.front();
    // Idle at its 600 s maximum: no idle trigger inside the run.
    let triggers = Arc::new(WindowsTriggers::start(
        WinHooks::start().expect("WinEvent hooks"),
        Duration::from_secs(600),
    ));
    let seen = Arc::new(Mutex::new(Vec::<(Instant, TriggerKind)>::new()));
    let collector = {
        let seen = Arc::clone(&seen);
        let mut stream = Box::pin(WindowsTriggers::trigger_stream(&triggers));
        tokio::spawn(async move {
            while let Some(trigger) = std::future::poll_fn(|context| {
                futures_core::Stream::poll_next(stream.as_mut(), context)
            })
            .await
            {
                seen.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((Instant::now(), trigger.kind));
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let start = Instant::now();
    for switch in 0..10 {
        tokio::task::block_in_place(|| if switch % 2 == 0 { b.front() } else { a.front() });
        tokio::time::sleep(Duration::from_millis(1_200)).await;
    }
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    triggers.request_stop();
    collector.abort();
    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let after: Vec<TriggerKind> =
        seen.iter().filter(|(at, _)| *at >= start).map(|(_, kind)| *kind).collect();
    let switches = after.iter().filter(|kind| **kind == TriggerKind::AppSwitch).count();
    let focus = after.iter().filter(|kind| **kind == TriggerKind::WindowFocus).count();
    let idle = after.iter().filter(|kind| **kind == TriggerKind::Idle).count();
    assert!(
        (8..=12).contains(&switches),
        "{switches} app-switch triggers for 10 switches (all: {after:?})"
    );
    assert_eq!(idle, 0, "idle triggers during the run");
    println!("RESULT t7 triggers: 10 switches -> AppSwitch={switches} WindowFocus={focus} Idle={idle} total={}", after.len());
}

// ---------------------------------------------------------------------------
// 8. Soak: 2,000 captures over 30 minutes
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Usage {
    working_set: usize,
    private: usize,
    handles: u32,
    gdi: u32,
    user: u32,
}

fn usage() -> Usage {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let mut handles = 0_u32;
    unsafe {
        let process = GetCurrentProcess();
        GetProcessMemoryInfo(
            process,
            std::ptr::from_mut(&mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
        .expect("GetProcessMemoryInfo");
        GetProcessHandleCount(process, &raw mut handles).expect("GetProcessHandleCount");
        Usage {
            working_set: counters.WorkingSetSize,
            private: counters.PrivateUsage,
            handles,
            gdi: GetGuiResources(process, GR_GDIOBJECTS),
            user: GetGuiResources(process, GR_USEROBJECTS),
        }
    }
}

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Windows 11 desktop session and the Graphics Tools optional feature; 30 minutes"]
async fn t8_soak_two_thousand_captures() {
    let target = env_number("AFTERSIGHT_SOAK_CAPTURES", 2_000);
    let interval = Duration::from_millis(env_number("AFTERSIGHT_SOAK_INTERVAL_MS", 900));
    const WARMUP: u64 = 100;
    let fixture = Fixture::spawn(&[
        "--title",
        "Aftersight soak",
        "--color",
        "4B0082",
        "--text",
        "soak text for UI Automation and OCR",
        "--w",
        "1000",
        "--h",
        "600",
    ]);
    fixture.front();
    let os = Arc::new(WinScreen::with_debug_layer(false));
    let counted = Arc::new(conformance::Counted::new(Arc::new(WindowsScreen::new(
        Arc::clone(&os),
        CaptureMode::Window,
        options(&[], AllowedMonitors::All),
    ))));
    let harness = Harness::with_screen(Arc::clone(&counted) as Arc<dyn ScreenSource>, &[]);
    let started = Instant::now();
    let run = |harness: &Harness| {
        harness.pipeline.push(Trigger::all(TriggerKind::Manual, SystemClock.now_ms()))
    };
    while counted.captures() < WARMUP {
        run(&harness);
        tokio::time::sleep(interval).await;
    }
    tokio::time::timeout(Duration::from_secs(30), harness.pipeline.settled())
        .await
        .expect("settled");
    let live_before = tokio::task::block_in_place(|| os.live_d3d_objects()).expect(
        "the D3D debug layer: install Settings > System > Optional features > Graphics Tools",
    );
    let before = usage();
    let mut peak = before.working_set;
    while counted.captures() < target {
        run(&harness);
        tokio::time::sleep(interval).await;
        peak = peak.max(usage().working_set);
        if counted.captures() % 200 == 0 {
            println!(
                "soak: {} captures, {:.0} s",
                counted.captures(),
                started.elapsed().as_secs_f64()
            );
        }
    }
    tokio::time::timeout(Duration::from_secs(30), harness.pipeline.settled())
        .await
        .expect("settled");
    let live_after = tokio::task::block_in_place(|| os.live_d3d_objects()).expect("live objects");
    let after = usage();
    harness.pipeline.drain(Duration::from_secs(5)).await;
    drop(fixture);
    let mb = |bytes: usize| bytes as f64 / 1_048_576.0;
    let growth = after.working_set.saturating_sub(before.working_set);
    println!(
        "RESULT t8 soak: {} captures in {:.1} min; working set {:.1} -> {:.1} MB (growth {:.1} MB, peak {:.1} MB); private {:.1} -> {:.1} MB; handles {} -> {}; GDI {} -> {}; USER {} -> {}; live D3D objects {} -> {}",
        counted.captures(),
        started.elapsed().as_secs_f64() / 60.0,
        mb(before.working_set),
        mb(after.working_set),
        mb(growth),
        mb(peak),
        mb(before.private),
        mb(after.private),
        before.handles,
        after.handles,
        before.gdi,
        after.gdi,
        before.user,
        after.user,
        live_before.len(),
        live_after.len(),
    );
    if live_after.len() > live_before.len() {
        for line in live_after.iter().skip(live_before.len()) {
            println!("  live: {line}");
        }
    }
    assert!(counted.captures() >= target, "only {} captures", counted.captures());
    assert!(growth < 20 * 1_048_576, "working set grew {:.1} MB", mb(growth));
    assert!(
        after.handles <= before.handles + 64,
        "handles grew {} -> {}",
        before.handles,
        after.handles
    );
    assert!(after.gdi <= before.gdi + 16, "GDI objects grew {} -> {}", before.gdi, after.gdi);
    assert!(
        live_after.len() <= live_before.len(),
        "live D3D objects grew {} -> {}",
        live_before.len(),
        live_after.len()
    );
}
