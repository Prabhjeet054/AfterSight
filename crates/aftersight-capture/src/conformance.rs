//! The capture conformance suite (ADR 0041), behind the `conformance` feature.
//!
//! Every [`ScreenSource`], [`TextSource`], [`OcrEngine`] and [`TriggerSource`]
//! must pass these checks: the mocks in `tests/conformance.rs`, each OS
//! backend in its own crate's tests (with a dev-dependency on this crate's
//! `conformance` feature). Each check panics with the rule it broke.
//!
//! - Deadlines are respected: a call returns by its deadline plus [`GRACE`],
//!   and a call whose deadline has passed fails fast.
//! - Pooled buffers are returned: a capture fills the buffer it is handed
//!   (no new allocation once it has grown) and the buffer goes back to the
//!   pool on success and on failure.
//! - An excluded app is never captured, a password field is never read, and a
//!   locked session yields zero frames: [`privacy_gate`] runs the pipeline
//!   over the source under test and counts every grab.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_config::ScrubLevel;
use aftersight_core::{CoreError, Metrics};

use crate::mock::{MockOcr, MockSealer, MockSink, MockSystem, MockText};
use crate::model::{AxSnapshot, Image, Monitor, PipelineConfig, Trigger, TriggerKind};
use crate::pipeline::{Pipeline, PipelineParts};
use crate::pool::{BufferPool, RgbaBuffer};
use crate::source::{OcrEngine, OcrLevel, ScreenSource, SystemState, TextSource, TriggerSource};

/// How far past its deadline a call may return.
pub const GRACE: Duration = Duration::from_millis(500);

/// Runs `call` and checks it returned by `deadline + GRACE`.
fn timed<T>(what: &str, deadline: Instant, call: impl FnOnce() -> T) -> T {
    let out = call();
    let late = Instant::now().saturating_duration_since(deadline);
    assert!(late <= GRACE, "{what} returned {late:?} after its deadline");
    out
}

/// The [`ScreenSource`] contract. `screen` must list at least one monitor
/// and be able to capture it now.
///
/// # Panics
///
/// On the first rule the source breaks.
pub fn screen_source(screen: &dyn ScreenSource) {
    let monitors = screen.list_monitors().expect("list_monitors");
    let monitor: &Monitor = monitors.first().expect("at least one monitor");

    // Pooled buffers: filled in place, returned on success and failure.
    let pool = BufferPool::new(2);
    let mut first = pool.checkout();
    let deadline = Instant::now() + Duration::from_secs(3);
    timed("capture", deadline, || screen.capture(monitor.id, deadline, first.get_mut()))
        .expect("capture");
    assert!(!first.get().bytes().is_empty(), "the capture filled the buffer");
    let address = first.get().bytes().as_ptr();
    let deadline = Instant::now() + Duration::from_secs(3);
    screen.capture(monitor.id, deadline, first.get_mut()).expect("second capture");
    assert_eq!(first.get().bytes().as_ptr(), address, "a same-size capture reallocated");
    drop(first);
    assert_eq!(pool.available(), 2, "the buffer went back to the pool");

    // Deadlines: a passed deadline fails fast and still returns the buffer.
    let mut late = pool.checkout();
    let passed = Instant::now();
    let result = timed("capture past its deadline", passed, || {
        screen.capture(monitor.id, passed, late.get_mut())
    });
    assert!(result.is_err(), "a capture past its deadline succeeded");
    drop(late);
    assert_eq!(pool.available(), 2, "a failed capture kept its buffer");

    // An unknown monitor is an error, not a frame of another monitor.
    let mut stray = RgbaBuffer::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    assert!(screen.capture(i64::MIN, deadline, &mut stray).is_err(), "unknown monitor captured");
}

/// The [`TextSource`] deadline contract.
///
/// # Panics
///
/// On the first rule the source breaks.
pub fn text_source(text: &dyn TextSource) {
    let deadline = Instant::now() + Duration::from_secs(1);
    let _ = timed("focused_text", deadline, || text.focused_text(deadline));
    let passed = Instant::now();
    let result = timed("focused_text past its deadline", passed, || text.focused_text(passed));
    assert!(result.is_err(), "a text read past its deadline succeeded");
    let deadline = Instant::now() + Duration::from_secs(1);
    let _ = timed("located_text", deadline, || text.located_text(deadline, ScrubLevel::Strict));
}

/// A password field is never read. The caller has focused a secure field
/// whose value is `secret`.
///
/// # Panics
///
/// When the secret or the field shows up in what the source returns.
pub fn text_source_secure_field(text: &dyn TextSource, secret: &str) {
    let deadline = Instant::now() + Duration::from_secs(1);
    let snapshot = text.focused_text(deadline).expect("focused_text");
    assert!(snapshot.contains_secure_field, "a focused password field was not flagged");
    assert!(
        !snapshot.text_nodes.iter().any(|node| node.contains(secret)),
        "a password field's value was read"
    );
    let deadline = Instant::now() + Duration::from_secs(1);
    let located = text.located_text(deadline, ScrubLevel::Strict).expect("located_text");
    assert!(!located.snapshot.text_nodes.iter().any(|node| node.contains(secret)));
}

/// The [`OcrEngine`] deadline contract, on a blank image.
///
/// # Panics
///
/// On the first rule the engine breaks.
pub fn ocr_engine(ocr: &dyn OcrEngine) {
    let rgba = vec![255_u8; 64 * 64 * 4];
    let image = || Image { rgba: &rgba, width: 64, height: 64 };
    let deadline = Instant::now() + Duration::from_secs(3);
    timed("recognize", deadline, || ocr.recognize(image(), OcrLevel::Fast, deadline))
        .expect("recognize a blank image");
    let passed = Instant::now();
    let result = timed("recognize past its deadline", passed, || {
        ocr.recognize(image(), OcrLevel::Accurate, passed)
    });
    assert!(result.is_err(), "OCR past its deadline succeeded");
}

/// The [`TriggerSource`] contract: polling the stream never blocks.
///
/// # Panics
///
/// When a poll takes longer than [`GRACE`].
pub fn trigger_source(source: &impl TriggerSource) {
    use futures_core::Stream;
    let mut stream = std::pin::pin!(source.triggers());
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    for _ in 0..3 {
        let started = Instant::now();
        let _ = stream.as_mut().poll_next(&mut context);
        assert!(started.elapsed() <= GRACE, "a trigger poll blocked");
    }
}

/// A [`ScreenSource`] that counts its captures.
pub struct Counted {
    inner: Arc<dyn ScreenSource>,
    captures: AtomicU64,
}

impl Counted {
    /// Wraps `inner`.
    #[must_use]
    pub fn new(inner: Arc<dyn ScreenSource>) -> Self {
        Self { inner, captures: AtomicU64::new(0) }
    }

    /// Captures so far.
    #[must_use]
    pub fn captures(&self) -> u64 {
        self.captures.load(Ordering::SeqCst)
    }
}

impl ScreenSource for Counted {
    fn list_monitors(&self) -> Result<Vec<Monitor>, CoreError> {
        self.inner.list_monitors()
    }

    fn capture(
        &self,
        monitor_id: i64,
        deadline: Instant,
        dest: &mut RgbaBuffer,
    ) -> Result<(), CoreError> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        self.inner.capture(monitor_id, deadline, dest)
    }

    fn protected_content(&self, monitor_id: i64) -> bool {
        self.inner.protected_content(monitor_id)
    }

    fn excluded_visible(&self, monitor_id: i64) -> bool {
        self.inner.excluded_visible(monitor_id)
    }
}

const EXCLUDED: &str = "com.example.Excluded";

fn snapshot(bundle: &str, secure: bool) -> AxSnapshot {
    AxSnapshot {
        bundle_id: bundle.to_owned(),
        app_name: "App".to_owned(),
        window_title: Some("Window".to_owned()),
        url: None,
        text_nodes: if secure { Vec::new() } else { vec!["visible text".to_owned()] },
        contains_secure_field: secure,
        is_private_window: false,
        truncated: false,
    }
}

fn config() -> PipelineConfig {
    PipelineConfig {
        min_interval_ms: 0,
        coalesce: Duration::from_millis(50),
        excluded_bundles: vec![EXCLUDED.to_owned()],
        excluded_title_globs: Vec::new(),
        ocr_preferred: Vec::new(),
        skip_private: true,
        pause_on_lock: true,
        enabled: true,
        scrub_level: ScrubLevel::Strict,
        jpeg_quality: 40,
        ax_deadline: Duration::from_millis(300),
        grab_deadline: Duration::from_secs(2),
        ocr_deadline: Duration::from_secs(3),
        scrub_deadline: Duration::from_millis(100),
        encode_deadline: Duration::from_secs(2),
        persist_deadline: Duration::from_secs(5),
    }
}

/// What one scenario saw.
struct Outcome {
    captures: u64,
    frames: usize,
    ocr_calls: u64,
}

async fn scenario(screen: &Arc<dyn ScreenSource>, front: AxSnapshot, locked: bool) -> Outcome {
    let counted = Arc::new(Counted::new(Arc::clone(screen)));
    let sink = Arc::new(MockSink::new());
    let ocr = Arc::new(MockOcr::new(Vec::new(), Duration::ZERO));
    let system = Arc::new(MockSystem::new());
    system.set_locked(locked);
    let pipeline = Pipeline::start(PipelineParts {
        screen: Arc::clone(&counted) as Arc<dyn ScreenSource>,
        text: Arc::new(MockText::new(front)) as Arc<dyn TextSource>,
        ocr: Arc::clone(&ocr) as Arc<dyn OcrEngine>,
        system: system as Arc<dyn SystemState>,
        sink: Arc::clone(&sink) as Arc<dyn crate::FrameSink>,
        sealer: Arc::new(MockSealer::new()),
        config: config(),
        metrics: Arc::new(Metrics::new()),
    });
    for (offset, kind) in [TriggerKind::WindowFocus, TriggerKind::Idle, TriggerKind::AppSwitch]
        .into_iter()
        .enumerate()
    {
        pipeline.push(Trigger::all(kind, 1_700_000_000_000 + i64::try_from(offset).unwrap_or(0)));
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    pipeline.settled().await;
    let outcome =
        Outcome { captures: counted.captures(), frames: sink.accepted(), ocr_calls: ocr.calls() };
    drop(pipeline);
    outcome
}

/// The privacy gate over the screen source under test: an excluded app is
/// never captured, a focused password field is never captured or read by
/// OCR, and a locked session yields zero frames. A control run proves the
/// harness captures at all.
///
/// # Panics
///
/// On the first rule broken.
pub async fn privacy_gate(screen: Arc<dyn ScreenSource>) {
    let allowed = scenario(&screen, snapshot("com.example.Allowed", false), false).await;
    assert!(allowed.captures > 0 && allowed.frames > 0, "the control run captured nothing");

    let excluded = scenario(&screen, snapshot(EXCLUDED, false), false).await;
    assert_eq!(excluded.captures, 0, "an excluded app was captured");
    assert_eq!(excluded.frames, 0, "an excluded app produced a frame");

    let secure = scenario(&screen, snapshot("com.example.Allowed", true), false).await;
    assert_eq!(secure.captures, 0, "a focused password field was captured");
    assert_eq!(secure.ocr_calls, 0, "a focused password field reached OCR");
    assert_eq!(secure.frames, 0, "a focused password field produced a frame");

    let locked = scenario(&screen, snapshot("com.example.Allowed", false), true).await;
    assert_eq!(locked.captures, 0, "a locked session was captured");
    assert_eq!(locked.frames, 0, "a locked session produced a frame");
}
