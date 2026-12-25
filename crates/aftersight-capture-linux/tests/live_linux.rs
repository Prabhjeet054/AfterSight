//! Live capture tests on a real Linux desktop session
//! (`docs/testing/linux-capture.md`, items 1 to 8).
//!
//! Every test is `#[ignore]`: CI runners have no desktop session. Run them
//! inside the graphical session (GNOME or KDE on Wayland: the portal
//! backend; an X server: the X11 backend), one at a time:
//!
//! ```text
//! cargo test -p aftersight-capture-linux --features capture --test live_linux -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! Needs `python3` with GTK 4 bindings (`python3-gobject`, `gtk4`) for the
//! fixture window (`tests/fixtures/live_fixture.py`), the Tesseract English
//! data (`AFTERSIGHT_TESSDATA`, default: the distribution's
//! `eng.traineddata`), `gnome-text-editor` for item 3 and `pw-cli` for
//! item 8. `AFTERSIGHT_LIVE_BACKEND=portal|x11` overrides the backend the
//! session implies.
//!
//! Some steps need a person (or the run sheet's helper) to act: approve or
//! cancel the screen-sharing dialog, switch windows. The test prints an
//! `ACTION:` line and waits. Each test prints a `RESULT` line for the
//! results table.

#![cfg(target_os = "linux")]
#![allow(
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
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use aftersight_capture::engine::screen::ScreenOptions;
use aftersight_capture::{
    conformance, DbMediaSealer, DbWriterSink, DegradeReason, FaultReason, FrameSink, OcrEngine,
    PersistFrame, Pipeline, PipelineConfig, PipelineEvent, PipelineParts, ScreenSource, SinkError,
    SkipReason, SystemState, TextSource, Trigger, TriggerKind,
};
use aftersight_capture_linux::adapters::{
    CaptureMode, LinuxOcr, LinuxScreen, LinuxText, LinuxTriggers, WaylandRules,
};
use aftersight_capture_linux::backend::{select, Choice, SessionEnv};
use aftersight_capture_linux::jpeg::decode_jpeg;
use aftersight_capture_linux::model::{AppsOs, Backend, OcrOs, OsEvent, ScreenOs, TokenStore};
use aftersight_capture_linux::sys::{
    atspi, idle, portal, tesseract, toplevel, x11, WaylandApps, WaylandEvents,
};
use aftersight_config::ScrubLevel;
use aftersight_core::{Clock, FrameId, Metrics, SystemClock};
use aftersight_crypto::{decrypt_stream, derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets};

/// A fake Stripe key, split so no scanner flags this file.
const KEY: &str = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");
/// The exclusion colour (item 3): magenta, rare on a desktop.
const MAGENTA: (u8, u8, u8) = (0xD2, 0x1F, 0xC8);
/// `gnome-text-editor`'s identities: the AT-SPI name, the app id.
const EDITOR_IDS: [&str; 2] = ["gnome-text-editor", "org.gnome.TextEditor"];

// ---------------------------------------------------------------------------
// The session: backend, accessibility hub, app view, portal
// ---------------------------------------------------------------------------

fn backend() -> Backend {
    match std::env::var("AFTERSIGHT_LIVE_BACKEND").as_deref() {
        Ok("x11") => Backend::X11,
        Ok("portal") => Backend::Portal,
        _ => select(Choice::Auto, SessionEnv::from_process().kind())
            .unwrap_or_else(|why| panic!("no graphical session: {why:?}")),
    }
}

/// A test-only token store in a plain file (the daemon keeps the token in
/// aftersight-secrets).
struct FileTokens(PathBuf);

impl TokenStore for FileTokens {
    fn load(&self) -> Option<String> {
        std::fs::read_to_string(&self.0).ok().filter(|token| !token.is_empty())
    }
    fn save(&self, token: Option<&str>) {
        let _ = std::fs::write(&self.0, token.unwrap_or(""));
    }
}

/// The token file shared by the tests, so the dialog shows once per run.
fn token_path() -> PathBuf {
    std::env::var_os("AFTERSIGHT_LIVE_TOKEN").map_or_else(
        || {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
            Path::new(&runtime).join("aftersight-live-token")
        },
        PathBuf::from,
    )
}

/// Waits for the portal's handshake; prints the action while the dialog
/// is open. Returns how long it took.
fn wait_portal(screen: &portal::PortalScreen, action: &str, limit: Duration) -> Duration {
    let started = Instant::now();
    let mut told = false;
    while screen.waiting() && started.elapsed() < limit {
        if !told && started.elapsed() > Duration::from_secs(2) {
            println!("ACTION: {action}");
            told = true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    started.elapsed()
}

/// One portal session for every test of this process (item 2 makes its own).
fn shared_portal() -> Arc<portal::PortalScreen> {
    static PORTAL: OnceLock<Arc<portal::PortalScreen>> = OnceLock::new();
    Arc::clone(PORTAL.get_or_init(|| {
        let screen = portal::PortalScreen::start(Arc::new(FileTokens(token_path())));
        wait_portal(&screen, "approve the screen-sharing dialog", Duration::from_secs(300));
        assert!(!screen.denied(), "screen sharing was refused");
        assert!(screen.failure().is_none(), "portal: {:?}", screen.failure());
        screen
    }))
}

struct Session {
    backend: Backend,
    hub: Arc<atspi::AtspiHub>,
    events: Mutex<Option<Receiver<OsEvent>>>,
    apps: Option<Arc<WaylandApps>>,
    x11: Option<Arc<x11::X11Screen>>,
}

impl Session {
    fn start() -> Self {
        let backend = backend();
        let (hub, events) = atspi::AtspiHub::start();
        let apps = (backend == Backend::Portal).then(|| {
            let toplevels = toplevel::Toplevels::start(hub.sender());
            Arc::new(WaylandApps::new(Arc::clone(&hub), toplevels))
        });
        let x11 = (backend == Backend::X11).then(|| {
            let screen =
                Arc::new(x11::X11Screen::connect().unwrap_or_else(|why| panic!("X11: {}", why.0)));
            // As the daemon does: the focused window names the app.
            hub.set_focus_hint(x11::focus_hint(Arc::clone(&screen)));
            screen
        });
        // The hub scans the bus once; give it a moment.
        std::thread::sleep(Duration::from_secs(2));
        Self { backend, hub, events: Mutex::new(Some(events)), apps, x11 }
    }

    fn screen(&self, excluded: &[&str], mode: CaptureMode) -> Arc<dyn ScreenSource> {
        let options = ScreenOptions {
            max_frame_dimension: 4_096,
            excluded_bundles: excluded.iter().map(|&id| id.to_owned()).collect(),
            ..ScreenOptions::default()
        };
        let rules = WaylandRules { skip_while_excluded_visible: true };
        match self.backend {
            Backend::Portal => Arc::new(LinuxScreen::new(
                shared_portal(),
                self.apps.clone().map(|apps| apps as Arc<dyn AppsOs>),
                mode,
                rules,
                options,
            )),
            Backend::X11 => Arc::new(LinuxScreen::new(
                x11::X11Screen::connect().expect("X11"),
                None,
                mode,
                rules,
                options,
            )),
        }
    }

    fn text(&self) -> Arc<LinuxText> {
        let hub = Arc::clone(&self.hub);
        let x11 = self.backend == Backend::X11;
        Arc::new(LinuxText::start(move || atspi::AtspiReader::new(hub, x11)))
    }

    fn triggers(&self) -> Arc<LinuxTriggers> {
        let idle_interval = Duration::from_secs(600);
        match self.backend {
            Backend::Portal => {
                let events = self.events.lock().unwrap().take().expect("one trigger source");
                Arc::new(LinuxTriggers::start(
                    WaylandEvents::new(events, idle::WaylandIdle::start()),
                    idle_interval,
                ))
            }
            Backend::X11 => Arc::new(LinuxTriggers::start(
                x11::X11Events::start().expect("X11 events"),
                idle_interval,
            )),
        }
    }

    /// The ids of the focused app, as the capture code sees it.
    fn focused(&self) -> Vec<String> {
        match (&self.apps, &self.x11) {
            (Some(apps), _) => apps.view().focused.map(|app| app.ids).unwrap_or_default(),
            (None, Some(x11)) => x11.focused().map(|window| window.app.ids).unwrap_or_default(),
            (None, None) => Vec::new(),
        }
    }

    /// Waits until one of `ids` has focus, telling the person if it takes long.
    fn wait_focus(&self, ids: &[&str], what: &str) {
        let started = Instant::now();
        let mut told = false;
        loop {
            let focused = self.focused();
            // Identities are compared without case, as the exclusion rule does.
            if focused.iter().any(|id| ids.iter().any(|want| want.eq_ignore_ascii_case(id))) {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "{what} never got focus (focused: {focused:?})"
            );
            if !told && started.elapsed() > Duration::from_secs(5) {
                println!("ACTION: focus {what} (focused now: {focused:?})");
                told = true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn tessdata() -> PathBuf {
    if let Some(path) = std::env::var_os("AFTERSIGHT_TESSDATA") {
        return PathBuf::from(path);
    }
    [
        "/usr/share/tesseract/tessdata/eng.traineddata",
        "/usr/share/tesseract-ocr/5/tessdata/eng.traineddata",
        "/usr/share/tessdata/eng.traineddata",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|path| path.exists())
    .expect("eng.traineddata: install the Tesseract English data or set AFTERSIGHT_TESSDATA")
}

fn tesseract() -> Arc<tesseract::TesseractOcr> {
    static OCR: OnceLock<Arc<tesseract::TesseractOcr>> = OnceLock::new();
    Arc::clone(OCR.get_or_init(|| {
        Arc::new(tesseract::TesseractOcr::load(&tessdata()).expect("load eng.traineddata"))
    }))
}

// ---------------------------------------------------------------------------
// Fixture windows
// ---------------------------------------------------------------------------

/// One fixture or app process. Killed on drop.
struct Fixture {
    child: Child,
}

impl Fixture {
    /// `live_fixture.py` with `args`; returns once its window is mapped.
    fn spawn(args: &[&str]) -> Self {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/live_fixture.py");
        let mut child = Command::new("python3")
            .arg(script)
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .expect("python3");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("READY") {
                    let _ = tx.send(());
                }
            }
        });
        rx.recv_timeout(Duration::from_secs(30)).expect("the fixture window mapped");
        // Let the compositor settle focus and the bus announce the window.
        std::thread::sleep(Duration::from_millis(1_500));
        Self { child }
    }

    /// `gnome-text-editor` in its own instance, painted `MAGENTA` through a
    /// private GTK style sheet.
    fn magenta_editor(config: &Path) -> Self {
        let css = config.join("gtk-4.0");
        std::fs::create_dir_all(&css).expect("css dir");
        let hex = format!("#{:02x}{:02x}{:02x}", MAGENTA.0, MAGENTA.1, MAGENTA.2);
        std::fs::write(
            css.join("gtk.css"),
            format!(
                "window, textview, textview > text, .view, scrolledwindow, headerbar, \
                 .titlebar, statusbar, .toolbar-view, toolbarview {{ background: {hex}; \
                 background-image: none; background-color: {hex}; }}\n"
            ),
        )
        .expect("css");
        let child = Command::new("gnome-text-editor")
            .arg("--standalone")
            .env("XDG_CONFIG_HOME", config)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("gnome-text-editor");
        std::thread::sleep(Duration::from_secs(4));
        Self { child }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        std::thread::sleep(Duration::from_millis(800));
    }
}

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
        // The daemon's Linux budget (os_linux::AX_DEADLINE).
        ax_deadline: Duration::from_millis(800),
        grab_deadline: Duration::from_secs(3),
        ocr_deadline: Duration::from_secs(8),
        scrub_deadline: Duration::from_millis(500),
        encode_deadline: Duration::from_secs(3),
        persist_deadline: Duration::from_secs(5),
    }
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
    redactions: i64,
    media: Option<String>,
    /// Redacted boxes `(x, y, w, h)` as stored.
    redacted: Vec<(f32, f32, f32, f32)>,
}

struct Recording {
    inner: DbWriterSink,
    seen: Mutex<Vec<Rec>>,
    all: Mutex<Vec<Rec>>,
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
            redactions: frame.redaction_count,
            media: frame.media_path.clone(),
            redacted: frame
                .boxes
                .iter()
                .filter(|b| b.redacted)
                .map(|b| (b.x, b.y, b.w, b.h))
                .collect(),
        };
        Box::pin(async move {
            self.inner.persist(frame).await?;
            self.seen.lock().unwrap_or_else(PoisonError::into_inner).push(rec.clone());
            self.all.lock().unwrap_or_else(PoisonError::into_inner).push(rec);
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
    text: Arc<LinuxText>,
}

impl Harness {
    fn start(session: &Session, excluded: &[&str], mode: CaptureMode) -> Self {
        Self::with_screen(session, session.screen(excluded, mode), excluded)
    }

    fn with_screen(session: &Session, screen: Arc<dyn ScreenSource>, excluded: &[&str]) -> Self {
        let store = open_store();
        let sink = Arc::new(Recording {
            inner: DbWriterSink::new(store.db.writer().clone()),
            seen: Mutex::new(Vec::new()),
            all: Mutex::new(Vec::new()),
        });
        let text = session.text();
        let ocr: Arc<dyn OcrEngine> = Arc::new(LinuxOcr::new(tesseract(), None));
        let pipeline = Pipeline::start(PipelineParts {
            screen,
            text: Arc::clone(&text) as Arc<dyn TextSource>,
            ocr,
            system: Arc::new(Awake),
            sink: Arc::clone(&sink) as Arc<dyn FrameSink>,
            sealer: Arc::new(DbMediaSealer::new(store.db.writer().clone(), &store.media)),
            config: config(excluded),
            metrics: Arc::new(Metrics::new()),
        });
        let events = pipeline.subscribe();
        Self { store, pipeline, sink, events, text }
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

    /// `count` captures, a little apart (the phash would skip a repeat).
    async fn captures(&mut self, count: usize) -> Outcome {
        let mut all = Outcome { frames: Vec::new(), skipped: Vec::new() };
        for _ in 0..count {
            let mut one = self.capture().await;
            all.frames.append(&mut one.frames);
            all.skipped.append(&mut one.skipped);
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        all
    }

    fn stored(&self) -> Vec<Rec> {
        self.sink.all.lock().unwrap_or_else(PoisonError::into_inner).clone()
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

/// Pixels within `tolerance` of `rgb`.
fn count_color(rgba: &[u8], rgb: (u8, u8, u8), tolerance: u8) -> usize {
    let near = |a: u8, b: u8| a.abs_diff(b) <= tolerance;
    rgba.as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| near(pixel[0], rgb.0) && near(pixel[1], rgb.1) && near(pixel[2], rgb.2))
        .count()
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

/// Open file descriptors of this process that point into `/dev/input`.
fn input_fds() -> Vec<PathBuf> {
    std::fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter(|target| target.starts_with("/dev/input") || target.starts_with("/dev/uinput"))
        .collect()
}

/// `VmRSS` of this process, in KiB.
fn rss_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("status");
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kib| kib.parse().ok())
        .expect("VmRSS")
}

fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").map(Iterator::count).unwrap_or(0)
}

/// PipeWire nodes, by `pw-cli ls Node`.
fn pipewire_nodes() -> Option<usize> {
    let out = Command::new("pw-cli").args(["ls", "Node"]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.lines().filter(|line| line.contains("PipeWire:Interface:Node")).count())
}

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

fn modes(backend: Backend) -> Vec<CaptureMode> {
    match backend {
        Backend::Portal => vec![CaptureMode::Monitor],
        Backend::X11 => vec![CaptureMode::Window, CaptureMode::Monitor],
    }
}

// ---------------------------------------------------------------------------
// 1. Conformance on the real OS
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Linux desktop session"]
async fn t1_capture_conformance_suite() {
    let _ = log_file();
    let started = Instant::now();
    let session = Session::start();
    let canary = unique("hunter2-canary-");
    let fixture = Fixture::spawn(&[
        "--app-id",
        "com.aftersight.Conformance",
        "--title",
        "Aftersight conformance",
        "--password",
        &canary,
    ]);
    session.wait_focus(&["com.aftersight.Conformance"], "the conformance fixture");
    for mode in modes(session.backend) {
        let screen = session.screen(&[], mode);
        tokio::task::block_in_place(|| conformance::screen_source(screen.as_ref()));
    }
    let text = session.text();
    tokio::task::block_in_place(|| {
        conformance::text_source(text.as_ref());
        conformance::text_source_secure_field(text.as_ref(), &canary);
        conformance::ocr_engine(&LinuxOcr::new(tesseract(), None));
    });
    let triggers = session.triggers();
    conformance::trigger_source(triggers.as_ref());
    for mode in modes(session.backend) {
        conformance::privacy_gate(session.screen(&[], mode)).await;
    }
    drop(fixture);
    println!(
        "RESULT t1 conformance ({:?}): pass in {:.1} s",
        session.backend,
        started.elapsed().as_secs_f64()
    );
}

// ---------------------------------------------------------------------------
// 2. The portal dialog, the restore token, revocation
// ---------------------------------------------------------------------------

/// The portal's stored restore data for screen casts, by the permission
/// store's own D-Bus API (what `flatpak permission-reset` changes).
fn reset_screencast_permissions() -> usize {
    let call = |method: &str, args: &[&str]| {
        Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.impl.portal.PermissionStore",
                "--object-path",
                "/org/freedesktop/impl/portal/PermissionStore",
                "--method",
                &format!("org.freedesktop.impl.portal.PermissionStore.{method}"),
            ])
            .args(args)
            .output()
            .expect("gdbus")
    };
    let listed = call("List", &["screencast"]);
    let text = String::from_utf8_lossy(&listed.stdout).to_string();
    let ids: Vec<String> = text
        .split('\'')
        .enumerate()
        .filter(|(index, _)| index % 2 == 1)
        .map(|(_, id)| id.to_owned())
        .collect();
    for id in &ids {
        let out = call("Delete", &["screencast", id]);
        assert!(out.status.success(), "delete {id}: {}", String::from_utf8_lossy(&out.stderr));
    }
    ids.len()
}

#[test]
#[ignore = "needs a Wayland desktop session and a person at the dialog"]
fn t2_portal_dialog_token_and_revocation() {
    // Each phase is its own process, as a daemon restart is: the portal's
    // D-Bus connection belongs to the process (ashpd keeps one per
    // process), so a restart inside one process is not a restart.
    assert_eq!(backend(), Backend::Portal, "item 2 is the portal's");
    let dir = tempfile::tempdir().expect("temp");
    let token = dir.path().join("token");
    for phase in ["first", "restore", "revoke"] {
        let status = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--ignored", "--exact", "t2_phase", "--nocapture", "--test-threads=1"])
            .env("AFTERSIGHT_LIVE_T2_PHASE", phase)
            .env("AFTERSIGHT_LIVE_TOKEN", &token)
            .status()
            .expect("run the phase");
        assert!(status.success(), "phase {phase} failed");
    }
    println!("RESULT t2 portal: all three phases passed (see the PHASE lines)");
}

/// One phase of item 2; does nothing unless item 2 runs it.
#[test]
#[ignore = "run by t2_portal_dialog_token_and_revocation"]
fn t2_phase() {
    let Ok(phase) = std::env::var("AFTERSIGHT_LIVE_T2_PHASE") else { return };
    let _ = log_file();
    let path = token_path();
    let tokens = || Arc::new(FileTokens(path.clone())) as Arc<dyn TokenStore>;
    match phase.as_str() {
        // First run: no token, so the dialog shows and waits for the person.
        "first" => {
            let _ = std::fs::remove_file(&path);
            let screen = portal::PortalScreen::start(tokens());
            let took =
                wait_portal(&screen, "approve the dialog (first run)", Duration::from_secs(300));
            assert!(took > Duration::from_secs(2), "no dialog on the first run ({took:?})");
            assert!(!screen.denied() && screen.failure().is_none(), "first run refused");
            assert!(!screen.displays().expect("shared monitors").is_empty());
            let token = std::fs::read_to_string(&path).expect("a token was stored");
            assert!(!token.is_empty());
            println!(
                "PHASE first: dialog shown, approved after {:.1} s, token stored",
                took.as_secs_f64()
            );
        }
        // Restart: the token restores without a dialog.
        "restore" => {
            let before = std::fs::read_to_string(&path).expect("token from the first run");
            let screen = portal::PortalScreen::start(tokens());
            let took = wait_portal(
                &screen,
                "NOTHING (a dialog here is a failure)",
                Duration::from_secs(20),
            );
            assert!(!screen.waiting(), "the restart waited for a dialog");
            assert!(took < Duration::from_secs(5), "the restart took {took:?}");
            assert!(!screen.denied() && screen.failure().is_none());
            assert!(!screen.displays().expect("shared monitors").is_empty());
            let after = std::fs::read_to_string(&path).expect("token");
            // The portal may hand back the same token for a persistent grant
            // (KDE does) or a new one (the spec's single-use wording); the
            // store keeps whatever it returned, and it must restore.
            assert!(!after.is_empty(), "the token was dropped");
            let rotated = before != after;
            println!(
                "PHASE restore: no dialog, sharing again in {} ms, token {}",
                took.as_millis(),
                if rotated { "rotated" } else { "returned unchanged" }
            );
        }
        // Revoke: the permission store forgets every screen-cast grant. The
        // stored token no longer restores, the dialog shows again, and a
        // refusal there faults the screen source.
        "revoke" => {
            let removed = reset_screencast_permissions();
            let screen = portal::PortalScreen::start(tokens());
            let shown = wait_portal(
                &screen,
                "CANCEL the dialog (after revocation)",
                Duration::from_secs(300),
            );
            assert!(shown > Duration::from_secs(2), "the revoked token still restored silently");
            assert!(screen.denied(), "the dialog was not cancelled");
            let source = LinuxScreen::new(
                Arc::clone(&screen),
                None,
                CaptureMode::Monitor,
                WaylandRules::default(),
                ScreenOptions::default(),
            );
            assert!(source.list_monitors().is_err(), "a refused session listed monitors");
            let mut buffer = aftersight_capture::RgbaBuffer::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            assert!(source.capture(0, deadline, &mut buffer).is_err());
            assert_eq!(source.fault_reason(), Some(FaultReason::PermissionRevoked));
            println!(
                "PHASE revoke: {removed} stored grants removed; dialog shown again; cancelled -> {:?}",
                source.fault_reason()
            );
        }
        other => panic!("unknown phase {other}"),
    }
}

// ---------------------------------------------------------------------------
// 3. Exclusion: focused, visible behind, never in a stored image
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Linux desktop session with gnome-text-editor"]
async fn t3_excluded_app_never_stored() {
    let _ = log_file();
    let session = Session::start();
    let config_dir = tempfile::tempdir().expect("temp");
    let mode = CaptureMode::Monitor;

    // Control: not excluded, the magenta editor is in the stored image, so
    // the colour check can see it.
    let editor = Fixture::magenta_editor(config_dir.path());
    session.wait_focus(&EDITOR_IDS, "Text Editor");
    let mut control = Harness::start(&session, &[], mode);
    let shown = control.captures(2).await;
    let rec = shown.frames.first().expect("the control run stored a frame");
    let (rgba, _, _) = control.image(rec).await;
    let control_pixels = count_color(&rgba, MAGENTA, 12);
    assert!(control_pixels > 5_000, "the magenta editor is not visible ({control_pixels} px)");
    drop(control);

    // Excluded and focused: zero frames, in every capture mode.
    let mut focused_skips = 0;
    let mut excluded_runs = Vec::new();
    for mode in modes(session.backend) {
        let mut harness = Harness::start(&session, &EDITOR_IDS, mode);
        let focused = harness.captures(3).await;
        assert!(focused.frames.is_empty(), "{mode:?}: an excluded, focused app was stored");
        focused_skips += focused.skipped.len();
        excluded_runs.push(harness);
    }

    // Excluded, running and visible behind another window.
    let front = Fixture::spawn(&[
        "--app-id",
        "com.aftersight.Front",
        "--title",
        "Aftersight front window",
        "--size",
        "420x260",
        "--text",
        "In front of the excluded editor",
    ]);
    session.wait_focus(&["com.aftersight.Front"], "the small front window");
    let mut visible_skips = Vec::new();
    let mut visible_frames = 0;
    for (harness, mode) in excluded_runs.iter_mut().zip(modes(session.backend)) {
        let behind = harness.captures(3).await;
        visible_frames += behind.frames.len();
        visible_skips.extend(behind.skipped.iter().copied());
        match (session.backend, mode) {
            // A monitor stream cannot leave the editor out: skipped.
            (Backend::Portal, _) | (Backend::X11, CaptureMode::Monitor) => {
                assert!(behind.frames.is_empty(), "{mode:?}: stored with the editor visible");
                assert!(
                    behind.skipped.contains(&SkipReason::ExcludedVisible),
                    "{mode:?}: skips were {:?}",
                    behind.skipped
                );
            }
            // X11 window mode grabs only the front window by id.
            (Backend::X11, CaptureMode::Window) => {
                assert!(!behind.frames.is_empty(), "window mode stored nothing");
            }
        }
    }

    // Editor closed: capture resumes.
    drop(editor);
    session.wait_focus(&["com.aftersight.Front"], "the small front window");
    let mut resumed = 0;
    for harness in &mut excluded_runs {
        resumed += harness.captures(2).await.frames.len();
    }
    assert!(resumed > 0, "capture did not resume after the editor closed");
    drop(front);

    // No stored image of any excluded run holds the colour.
    let mut checked = 0;
    for harness in &excluded_runs {
        for rec in harness.stored() {
            let (rgba, _, _) = harness.image(&rec).await;
            let pixels = count_color(&rgba, MAGENTA, 12);
            assert_eq!(pixels, 0, "frame {} holds {pixels} magenta pixels", rec.id);
            checked += 1;
        }
    }
    assert!(checked > 0, "no image was checked");
    println!(
        "RESULT t3 exclusion ({:?}): control {control_pixels} px; focused -> 0 frames \
         ({focused_skips} skips); visible behind -> {visible_frames} frames, skips {:?}; \
         resumed {resumed}; {checked} stored images, 0 magenta pixels",
        session.backend, visible_skips
    );
}

// ---------------------------------------------------------------------------
// 4. Password canary: never in the database, its WAL, media or logs
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Linux desktop session"]
async fn t4_password_canary_never_stored() {
    let log = log_file();
    let session = Session::start();
    let canary = unique("hunter2-canary-");
    let mut harness = Harness::start(&session, &[], CaptureMode::Monitor);

    // Focused password field: skipped, never read.
    let login = Fixture::spawn(&[
        "--app-id",
        "com.aftersight.Login",
        "--title",
        "Aftersight login fixture",
        "--password",
        &canary,
    ]);
    session.wait_focus(&["com.aftersight.Login"], "the login fixture");
    let focused = harness.captures(3).await;
    assert!(focused.frames.is_empty(), "a focused password field was stored");
    assert!(focused.skipped.contains(&SkipReason::SecureField), "skips were {:?}", focused.skipped);

    // The same window behind another one: frames are stored, the field is
    // still never read.
    let other = Fixture::spawn(&[
        "--app-id",
        "com.aftersight.Notes",
        "--title",
        "Aftersight notes fixture",
        "--size",
        "420x260",
        "--text",
        "Ordinary notes over the login window",
    ]);
    session.wait_focus(&["com.aftersight.Notes"], "the notes fixture");
    let behind = harness.captures(3).await;
    assert!(!behind.frames.is_empty(), "nothing stored with the login window behind");
    drop(other);
    drop(login);
    tokio::time::timeout(Duration::from_secs(30), harness.pipeline.settled())
        .await
        .expect("settled");

    let mut files = files_under(harness.store.dir.path());
    files.push(log.to_path_buf());
    let names: Vec<String> = files
        .iter()
        .filter_map(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()))
        .collect();
    assert!(names.iter().any(|name| name.ends_with("-wal")), "no WAL file: {names:?}");
    let leaked = files_containing(&files, &canary);
    assert!(leaked.is_empty(), "the canary is in {leaked:?}");
    for rec in harness.stored() {
        assert!(!rec.text.contains(&canary));
    }
    println!(
        "RESULT t4 password ({:?}): focused -> skipped {:?}; behind -> {} frames; \
         canary in 0 of {} files (database, WAL, media, trace log)",
        session.backend,
        focused.skipped,
        behind.frames.len(),
        files.len()
    );
}

// ---------------------------------------------------------------------------
// 5. Accessibility off: Degraded(NoAx), OCR-only frames still stored
// ---------------------------------------------------------------------------

/// Turns the desktop's accessibility switches off; restores them on drop.
/// The bus flag is set on the session bus the test runs on (`gdbus
/// --session`), which is the X11 runner's own bus there.
struct AccessibilityOff {
    gnome: Option<String>,
    bus: Option<bool>,
}

fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// `org.a11y.Status.IsEnabled` on the session's accessibility bus.
fn bus_enabled() -> Option<bool> {
    let out = run(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.a11y.Bus",
            "--object-path",
            "/org/a11y/bus",
            "--method",
            "org.freedesktop.DBus.Properties.Get",
            "org.a11y.Status",
            "IsEnabled",
        ],
    )?;
    Some(out.contains("true"))
}

fn set_bus_enabled(on: bool) {
    let value = if on { "<true>" } else { "<false>" };
    run(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.a11y.Bus",
            "--object-path",
            "/org/a11y/bus",
            "--method",
            "org.freedesktop.DBus.Properties.Set",
            "org.a11y.Status",
            "IsEnabled",
            value,
        ],
    );
}

impl AccessibilityOff {
    fn new() -> Self {
        let gnome =
            run("gsettings", &["get", "org.gnome.desktop.interface", "toolkit-accessibility"]);
        let bus = bus_enabled();
        if gnome.is_some() {
            run(
                "gsettings",
                &["set", "org.gnome.desktop.interface", "toolkit-accessibility", "false"],
            );
        }
        set_bus_enabled(false);
        std::thread::sleep(Duration::from_secs(1));
        Self { gnome, bus }
    }
}

impl Drop for AccessibilityOff {
    fn drop(&mut self) {
        if let Some(value) = &self.gnome {
            run(
                "gsettings",
                &["set", "org.gnome.desktop.interface", "toolkit-accessibility", value],
            );
        }
        if let Some(on) = self.bus {
            set_bus_enabled(on);
            if bus_enabled() != Some(on) {
                eprintln!("warning: IsEnabled was not restored to {on}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Linux desktop session; turns accessibility off for its run"]
async fn t5_accessibility_off_ocr_only() {
    let _ = log_file();
    let off = AccessibilityOff::new();
    let session = Session::start();
    assert!(!session.hub.enabled(), "accessibility still reads as on");
    let fixture = Fixture::spawn(&[
        "--app-id",
        "com.aftersight.OcrOnly",
        "--title",
        "OCR only",
        "--undecorated",
        "--image",
        "Pelican harbour ledger 4417",
        "--image",
        "Quarterly walrus census",
    ]);
    std::thread::sleep(Duration::from_secs(2));
    let mut harness = Harness::start(&session, &[], CaptureMode::Monitor);
    let outcome = harness.captures(3).await;
    assert_eq!(harness.text.degrade_reason(), Some(DegradeReason::NoAx));
    let ocr_frame = outcome
        .frames
        .iter()
        .find(|rec| rec.text.contains("Pelican") || rec.text.contains("walrus"))
        .unwrap_or_else(|| panic!("no OCR-only frame: {:?}", outcome.frames));
    // With a compositor window list (KDE, wlroots) or X11 the app is still
    // named (by its process: the fixture runs outside a desktop app scope).
    if session.x11.is_some() || session.apps.as_ref().and_then(|apps| apps.protocol()).is_some() {
        assert_ne!(ocr_frame.app, "unknown", "the compositor's window was not used");
    }
    drop(fixture);
    drop(off);
    println!(
        "RESULT t5 accessibility off ({:?}): Degraded(NoAx); {} frames stored, OCR text in \
         frame {} (app {:?})",
        session.backend,
        outcome.frames.len(),
        ocr_frame.id,
        ocr_frame.app
    );
}

// ---------------------------------------------------------------------------
// 6. Tesseract boxes drive region redaction
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Linux desktop session"]
async fn t6_ocr_boxes_redact_a_key_in_the_stored_image() {
    let _ = log_file();
    let session = Session::start();
    let fixture = Fixture::spawn(&[
        "--app-id",
        "com.aftersight.Invoice",
        "--title",
        "Invoice",
        "--undecorated",
        "--image",
        "Invoice total 340 EUR",
        "--image",
        KEY,
    ]);
    std::thread::sleep(Duration::from_secs(2));
    let mut harness = Harness::start(&session, &[], CaptureMode::Monitor);
    let outcome = harness.captures(2).await;
    drop(fixture);
    let rec = outcome
        .frames
        .iter()
        .find(|rec| rec.text.contains("Invoice"))
        .unwrap_or_else(|| panic!("no OCR frame with the invoice line: {:?}", outcome.frames));
    assert!(!rec.text.contains(KEY), "the key is in the stored text");
    assert!(rec.redactions >= 1, "nothing was redacted: {:?}", rec.text);
    assert!(!rec.redacted.is_empty(), "no redacted box");
    let (rgba, width, height) = harness.image(rec).await;

    // Every redacted box is solid fill (black) in the stored image.
    for &(x, y, w, h) in &rec.redacted {
        let scale = |value: f32, size: u32| {
            if value <= 1.0 {
                (value * size as f32) as u32
            } else {
                value as u32
            }
        };
        let (x0, y0) = (scale(x, width), scale(y, height));
        let (x1, y1) = ((scale(x + w, width)).min(width), (scale(y + h, height)).min(height));
        let (mut dark, mut all) = (0_u64, 0_u64);
        for py in y0..y1 {
            for px in x0..x1 {
                let at = ((py * width + px) * 4) as usize;
                all += 1;
                if rgba[at] < 24 && rgba[at + 1] < 24 && rgba[at + 2] < 24 {
                    dark += 1;
                }
            }
        }
        let share = dark as f64 / all.max(1) as f64;
        assert!(share > 0.98, "box {:?} is {:.1} % fill", (x, y, w, h), share * 100.0);
    }

    // Tesseract on the stored image: no piece of the key, the clean line reads.
    let lines = tesseract().recognize(&rgba, width, height).expect("ocr");
    let text: String = lines.iter().map(|line| line.text.as_str()).collect::<Vec<_>>().join(" ");
    let squashed: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(!squashed.contains("sk_live"), "the key prefix is readable");
    for window in KEY.as_bytes().windows(8) {
        let piece = std::str::from_utf8(window).expect("ascii");
        assert!(!squashed.contains(piece), "a piece of the key is readable: {piece}");
    }
    assert!(text.contains("Invoice"), "the clean line no longer reads: {text}");
    println!(
        "RESULT t6 redaction ({:?}): {} spans redacted, {} boxes solid fill; OCR of the \
         stored image reads the invoice line and no 8-character piece of the key",
        session.backend,
        rec.redactions,
        rec.redacted.len()
    );
}

// ---------------------------------------------------------------------------
// 7. Triggers on app switches; no /dev/input
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Linux desktop session and someone switching windows"]
async fn t7_app_switches_fire_triggers() {
    use futures_core::Stream;
    let _ = log_file();
    let session = Session::start();
    let switches = env_number("AFTERSIGHT_LIVE_SWITCHES", 10) as usize;
    let a = Fixture::spawn(&[
        "--app-id",
        "com.aftersight.SwitchA",
        "--title",
        "Switch A",
        "--text",
        "A",
    ]);
    let b = Fixture::spawn(&[
        "--app-id",
        "com.aftersight.SwitchB",
        "--title",
        "Switch B",
        "--text",
        "B",
    ]);
    let triggers = session.triggers();
    let mut stream = std::pin::pin!(triggers.trigger_stream());
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    // The fixtures' own start-up activations are not switches.
    std::thread::sleep(Duration::from_millis(1_500));
    while let std::task::Poll::Ready(Some(_)) = stream.as_mut().poll_next(&mut context) {}
    println!("ACTION: switch between Switch A and Switch B {switches} times, about 3 s apart");
    let window = Duration::from_secs(env_number("AFTERSIGHT_LIVE_SWITCH_SECONDS", 75));
    let until = Instant::now() + window;
    let mut kinds = Vec::new();
    let mut input = Vec::new();
    while Instant::now() < until {
        match stream.as_mut().poll_next(&mut context) {
            std::task::Poll::Ready(Some(trigger)) => kinds.push(trigger.kind),
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
        input.extend(input_fds());
    }
    drop((a, b));
    let switch_like = kinds
        .iter()
        .filter(|kind| matches!(kind, TriggerKind::AppSwitch | TriggerKind::WindowFocus))
        .count();
    assert!(input.is_empty(), "opened {input:?}");
    assert!(
        switch_like * 10 >= switches * 8 && switch_like <= switches * 2 + 2,
        "{switch_like} switch triggers for {switches} switches: {kinds:?}"
    );
    println!(
        "RESULT t7 triggers ({:?}): {switch_like} app-switch/focus triggers for {switches} \
         switches ({} triggers in all); no /dev/input descriptor",
        session.backend,
        kinds.len()
    );
}

// ---------------------------------------------------------------------------
// 8. Soak: memory and PipeWire streams
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Linux desktop session; 30 minutes"]
async fn t8_soak() {
    let _ = log_file();
    let minutes = env_number("AFTERSIGHT_SOAK_MINUTES", 30);
    let interval = Duration::from_millis(env_number("AFTERSIGHT_SOAK_INTERVAL_MS", 1_000));
    let backend = backend();
    let nodes_before = pipewire_nodes();
    let session = Session::start();
    let clock = Fixture::spawn(&[
        "--app-id",
        "com.aftersight.Soak",
        "--title",
        "Aftersight soak",
        "--clock",
        "--text",
        "Soak run: the clock changes every frame",
    ]);
    // The portal session lives in this test so its teardown is measured.
    let portal = (backend == Backend::Portal).then(|| {
        let screen = portal::PortalScreen::start(Arc::new(FileTokens(token_path())));
        wait_portal(&screen, "approve the screen-sharing dialog", Duration::from_secs(300));
        assert!(!screen.denied() && screen.failure().is_none());
        screen
    });
    let screen: Arc<dyn ScreenSource> = match &portal {
        Some(portal) => Arc::new(LinuxScreen::new(
            Arc::clone(portal),
            session.apps.clone().map(|apps| apps as Arc<dyn AppsOs>),
            CaptureMode::Monitor,
            WaylandRules::default(),
            ScreenOptions { max_frame_dimension: 4_096, ..ScreenOptions::default() },
        )),
        None => session.screen(&[], CaptureMode::Window),
    };
    let harness = Harness::with_screen(&session, screen, &[]);
    let started = Instant::now();
    let warm = Duration::from_secs(120).min(Duration::from_secs(minutes * 60) / 4);
    let mut baseline = None;
    let mut captures = 0_u64;
    let mut peak = 0_u64;
    let mut input = Vec::new();
    while started.elapsed() < Duration::from_secs(minutes * 60) {
        harness.pipeline.push(Trigger::all(TriggerKind::Manual, SystemClock.now_ms()));
        captures += 1;
        tokio::time::sleep(interval).await;
        let rss = rss_kib();
        peak = peak.max(rss);
        if baseline.is_none() && started.elapsed() >= warm {
            baseline = Some((rss, open_fds(), pipewire_nodes()));
        }
        if captures.is_multiple_of(300) {
            println!("  {} s: rss {} KiB, fds {}", started.elapsed().as_secs(), rss, open_fds());
        }
        input.extend(input_fds());
    }
    tokio::time::timeout(Duration::from_secs(30), harness.pipeline.settled())
        .await
        .expect("settled");
    let end = (rss_kib(), open_fds(), pipewire_nodes());
    let stored = harness.stored().len();
    let (base_rss, base_fds, base_nodes) = baseline.expect("a baseline after the warm-up");
    drop(harness);
    drop(portal);
    drop(clock);
    std::thread::sleep(Duration::from_secs(3));
    let nodes_after = pipewire_nodes();
    let growth_mib = (end.0 as f64 - base_rss as f64) / 1024.0;
    assert!(input.is_empty(), "opened {input:?}");
    assert!(growth_mib < 20.0, "RSS grew {growth_mib:.1} MiB");
    assert!(end.1 <= base_fds + 8, "descriptors grew from {base_fds} to {}", end.1);
    if backend == Backend::Portal {
        assert_eq!(end.2, base_nodes, "PipeWire nodes changed during the soak");
        assert_eq!(nodes_after, nodes_before, "PipeWire nodes left behind after teardown");
    }
    println!(
        "RESULT t8 soak ({backend:?}): {minutes} min, {captures} triggers, {stored} stored; \
         RSS {base_rss} -> {} KiB ({growth_mib:+.1} MiB, peak {peak} KiB); fds {base_fds} -> {}; \
         PipeWire nodes {nodes_before:?} before, {base_nodes:?} warm, {:?} end, {nodes_after:?} after",
        end.0,
        end.1,
        end.2
    );
}
