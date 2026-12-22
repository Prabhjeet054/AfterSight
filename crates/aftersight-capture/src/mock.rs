//! Scriptable backends. Delays are synchronous so a stage deadline can cut them off.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_core::Stream;

use aftersight_config::ScrubLevel;
use aftersight_core::{CoreError, FrameId};

use crate::error::CaptureError;
use crate::model::{AxSnapshot, Image, Monitor, TextBlock, Trigger};
use crate::pool::RgbaBuffer;
use crate::region::{LocatedText, NodeFrame, ScreenRect};
use crate::sink::{FrameSink, PersistFrame, SinkError};
use crate::source::{
    MediaSealer, OcrEngine, OcrLevel, ScreenSource, SealedMedia, SystemState, TextSource,
    TriggerSource,
};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A screen backend that fills the pooled buffer with one byte.
pub struct MockScreen {
    monitors: Mutex<Vec<Monitor>>,
    fill: AtomicU8,
    calls: AtomicU64,
    delay: Mutex<Duration>,
    protected: AtomicBool,
    excluded_visible: AtomicBool,
    refuse_in_grab: AtomicBool,
    shown: Mutex<Option<ScreenRect>>,
}

impl MockScreen {
    /// One monitor, `width` by `height`, filled with `fill`.
    #[must_use]
    pub fn new(id: i64, width: u32, height: u32, fill: u8) -> Self {
        Self {
            monitors: Mutex::new(vec![Monitor { id, name: String::new(), width, height }]),
            fill: AtomicU8::new(fill),
            calls: AtomicU64::new(0),
            delay: Mutex::new(Duration::ZERO),
            protected: AtomicBool::new(false),
            excluded_visible: AtomicBool::new(false),
            refuse_in_grab: AtomicBool::new(false),
            shown: Mutex::new(None),
        }
    }

    /// The screen area, in global points, each grab reports it shows.
    pub fn set_shown(&self, shown: Option<ScreenRect>) {
        *lock(&self.shown) = shown;
    }

    /// The next gate treats this screen as protected content.
    pub fn set_protected(&self, protected: bool) {
        self.protected.store(protected, Ordering::Relaxed);
    }

    /// The next gate sees an excluded app's window on the monitor.
    pub fn set_excluded_visible(&self, visible: bool) {
        self.excluded_visible.store(visible, Ordering::Relaxed);
    }

    /// The gate check passes but the grab itself finds an excluded window
    /// (one that appeared after the gate) and refuses.
    pub fn set_refuse_in_grab(&self, refuse: bool) {
        self.refuse_in_grab.store(refuse, Ordering::Relaxed);
    }

    /// Changes the fill byte so the next hash can move.
    pub fn set_fill(&self, fill: u8) {
        self.fill.store(fill, Ordering::Relaxed);
    }

    /// How long [`capture`](ScreenSource::capture) sleeps before writing.
    pub fn set_delay(&self, delay: Duration) {
        *lock(&self.delay) = delay;
    }

    /// How many times capture was entered.
    #[must_use]
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }
}

impl ScreenSource for MockScreen {
    fn list_monitors(&self) -> Result<Vec<Monitor>, CoreError> {
        Ok(lock(&self.monitors).clone())
    }

    fn capture(
        &self,
        monitor_id: i64,
        deadline: Instant,
        dest: &mut RgbaBuffer,
    ) -> Result<(), CoreError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let delay = *lock(&self.delay);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        if Instant::now() >= deadline {
            return Err(CaptureError::deadline_error());
        }
        if self.refuse_in_grab.load(Ordering::Relaxed) {
            return Err(CaptureError::excluded_visible_error());
        }
        let monitors = lock(&self.monitors);
        let monitor = monitors.iter().find(|monitor| monitor.id == monitor_id);
        let Some(monitor) = monitor else {
            return Err(CaptureError::backend_error());
        };
        dest.prepare(monitor.width, monitor.height);
        dest.bytes_mut().fill(self.fill.load(Ordering::Relaxed));
        dest.set_shown(*lock(&self.shown));
        Ok(())
    }

    fn protected_content(&self, _monitor_id: i64) -> bool {
        self.protected.load(Ordering::Relaxed)
    }

    fn excluded_visible(&self, _monitor_id: i64) -> bool {
        self.excluded_visible.load(Ordering::Relaxed)
    }
}

/// A text backend with one replaceable snapshot.
pub struct MockText {
    frames: Mutex<Vec<NodeFrame>>,
    snapshot: Mutex<AxSnapshot>,
    calls: AtomicU64,
    delay: Mutex<Duration>,
}

impl MockText {
    /// Starts from `snapshot`.
    #[must_use]
    pub fn new(snapshot: AxSnapshot) -> Self {
        Self {
            frames: Mutex::new(Vec::new()),
            snapshot: Mutex::new(snapshot),
            calls: AtomicU64::new(0),
            delay: Mutex::new(Duration::ZERO),
        }
    }

    /// Replaces the snapshot returned by the next call.
    /// Element frames returned with every snapshot that has a hit.
    pub fn set_frames(&self, frames: Vec<NodeFrame>) {
        *lock(&self.frames) = frames;
    }

    pub fn set_snapshot(&self, snapshot: AxSnapshot) {
        *lock(&self.snapshot) = snapshot;
    }

    /// How long the next call sleeps.
    pub fn set_delay(&self, delay: Duration) {
        *lock(&self.delay) = delay;
    }

    /// How many times the tree was read.
    #[must_use]
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }
}

impl TextSource for MockText {
    fn focused_text(&self, deadline: Instant) -> Result<AxSnapshot, CoreError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let delay = *lock(&self.delay);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        if Instant::now() >= deadline {
            return Err(CaptureError::deadline_error());
        }
        let snapshot = lock(&self.snapshot);
        Ok(AxSnapshot {
            bundle_id: snapshot.bundle_id.clone(),
            app_name: snapshot.app_name.clone(),
            window_title: snapshot.window_title.clone(),
            url: snapshot.url.clone(),
            text_nodes: snapshot.text_nodes.clone(),
            contains_secure_field: snapshot.contains_secure_field,
            is_private_window: snapshot.is_private_window,
            truncated: snapshot.truncated,
        })
    }

    fn located_text(&self, deadline: Instant, level: ScrubLevel) -> Result<LocatedText, CoreError> {
        let snapshot = self.focused_text(deadline)?;
        let hits = crate::region::hit_nodes(&snapshot.text_nodes, level);
        let frames = lock(&self.frames)
            .iter()
            .filter(|frame| hits.contains(&frame.node))
            .take(crate::region::MAX_LOCATED_NODES)
            .copied()
            .collect();
        Ok(LocatedText { snapshot, frames })
    }
}

/// An OCR backend with a fixed delay and a fixed result.
pub struct MockOcr {
    blocks: Mutex<Vec<TextBlock>>,
    delay: Mutex<Duration>,
    calls: AtomicU64,
    block: std::sync::atomic::AtomicBool,
    parked: Mutex<Option<std::thread::Thread>>,
    level: Mutex<Option<OcrLevel>>,
}

impl MockOcr {
    /// Returns `blocks` after `delay`.
    #[must_use]
    pub fn new(blocks: Vec<TextBlock>, delay: Duration) -> Self {
        Self {
            blocks: Mutex::new(blocks),
            delay: Mutex::new(delay),
            calls: AtomicU64::new(0),
            block: std::sync::atomic::AtomicBool::new(false),
            parked: Mutex::new(None),
            level: Mutex::new(None),
        }
    }

    /// Changes the sleep. The stage deadline still applies.
    pub fn set_delay(&self, delay: Duration) {
        *lock(&self.delay) = delay;
    }

    /// How many times recognition started.
    #[must_use]
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }

    /// The level of the latest recognition.
    #[must_use]
    pub fn level(&self) -> Option<OcrLevel> {
        *lock(&self.level)
    }

    /// The next recognition parks the worker until [`release`](Self::release).
    ///
    /// `unpark` before `park` is remembered, so releasing early does not stick
    /// the worker.
    pub fn block(&self) {
        self.block.store(true, Ordering::Relaxed);
    }

    /// Lets a parked recognition continue.
    pub fn release(&self) {
        self.block.store(false, Ordering::Relaxed);
        if let Some(thread) = lock(&self.parked).take() {
            thread.unpark();
        }
    }
}

impl OcrEngine for MockOcr {
    fn recognize(
        &self,
        _image: Image<'_>,
        level: OcrLevel,
        deadline: Instant,
    ) -> Result<Vec<TextBlock>, CoreError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        *lock(&self.level) = Some(level);
        if self.block.load(Ordering::Relaxed) {
            *lock(&self.parked) = Some(std::thread::current());
            std::thread::park();
        }
        let delay = *lock(&self.delay);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        if Instant::now() >= deadline {
            return Err(CaptureError::deadline_error());
        }
        let blocks = lock(&self.blocks);
        Ok(blocks.clone())
    }
}

/// Lock, pause, and sleep flags.
#[derive(Debug, Default)]
pub struct MockSystem {
    locked: std::sync::atomic::AtomicBool,
    paused: std::sync::atomic::AtomicBool,
    sleeping: std::sync::atomic::AtomicBool,
}

impl MockSystem {
    /// Nothing is locked, paused, or sleeping.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the lock flag.
    pub fn set_locked(&self, locked: bool) {
        self.locked.store(locked, Ordering::Relaxed);
    }

    /// Sets the pause flag.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Sets the sleep flag.
    pub fn set_sleeping(&self, sleeping: bool) {
        self.sleeping.store(sleeping, Ordering::Relaxed);
    }
}

impl SystemState for MockSystem {
    fn is_screen_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }

    fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    fn is_sleeping(&self) -> bool {
        self.sleeping.load(Ordering::Relaxed)
    }
}

/// A finite trigger script.
pub struct MockTriggers {
    items: Mutex<VecDeque<Trigger>>,
}

impl MockTriggers {
    /// Triggers returned, in order, by [`triggers`](TriggerSource::triggers).
    #[must_use]
    pub fn new(items: Vec<Trigger>) -> Self {
        Self { items: Mutex::new(items.into()) }
    }
}

impl TriggerSource for MockTriggers {
    fn triggers(&self) -> impl Stream<Item = Trigger> + Send {
        ScriptStream { items: lock(&self.items).drain(..).collect() }
    }
}

struct ScriptStream {
    items: VecDeque<Trigger>,
}

impl Stream for ScriptStream {
    type Item = Trigger;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Trigger>> {
        Poll::Ready(self.get_mut().items.pop_front())
    }
}

/// A writer that can refuse a prefix of frames and then accept the rest.
pub struct MockSink {
    refuse: AtomicU64,
    accepted: Mutex<Vec<PersistFrame>>,
}

impl MockSink {
    /// Accepts every frame.
    #[must_use]
    pub fn new() -> Self {
        Self { refuse: AtomicU64::new(0), accepted: Mutex::new(Vec::new()) }
    }

    /// The next `count` frames return [`SinkError::Backpressure`].
    pub fn refuse_next(&self, count: u64) {
        self.refuse.store(count, Ordering::Relaxed);
    }

    /// Frames that were accepted.
    #[must_use]
    pub fn accepted(&self) -> usize {
        lock(&self.accepted).len()
    }

    /// Where each accepted frame's text came from, in persist order.
    #[must_use]
    pub fn origins(&self) -> Vec<crate::sink::TextOrigin> {
        lock(&self.accepted).iter().map(|frame| frame.origin).collect()
    }

    /// Accepted frames, in persist order.
    #[must_use]
    pub fn frames(&self) -> Vec<PersistFrame> {
        lock(&self.accepted).clone()
    }
}

impl Default for MockSink {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameSink for MockSink {
    fn persist<'a>(
        &'a self,
        frame: PersistFrame,
    ) -> Pin<Box<dyn Future<Output = Result<(), SinkError>> + Send + 'a>> {
        let result = if self.refuse.load(Ordering::Relaxed) > 0 {
            self.refuse.fetch_sub(1, Ordering::Relaxed);
            Err(SinkError::Backpressure)
        } else {
            lock(&self.accepted).push(frame);
            Ok(())
        };
        Box::pin(async move { result })
    }
}

/// Remembers that a seal was requested. It does not write plaintext to disk.
pub struct MockSealer {
    frames: AtomicU64,
    discarded: Mutex<Vec<String>>,
    last: Mutex<Option<Vec<u8>>>,
}

impl MockSealer {
    /// An empty sealer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            frames: AtomicU64::new(0),
            discarded: Mutex::new(Vec::new()),
            last: Mutex::new(None),
        }
    }

    /// The JPEG bytes of the last seal request, kept in memory only.
    #[must_use]
    pub fn last_jpeg(&self) -> Option<Vec<u8>> {
        lock(&self.last).clone()
    }

    /// How many images were sealed.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    /// Relative paths [`MediaSealer::discard`] was asked to delete.
    #[must_use]
    pub fn discarded(&self) -> Vec<String> {
        lock(&self.discarded).clone()
    }
}

impl Default for MockSealer {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaSealer for MockSealer {
    fn seal<'a>(
        &'a self,
        jpeg: &'a [u8],
        ts: i64,
        frame_id: FrameId,
    ) -> Pin<Box<dyn Future<Output = Result<SealedMedia, CoreError>> + Send + 'a>> {
        self.frames.fetch_add(1, Ordering::Relaxed);
        *lock(&self.last) = Some(jpeg.to_vec());
        let mut path = String::from("mem/");
        path.push_str(&frame_id.as_raw().to_string());
        path.push('-');
        path.push_str(&ts.to_string());
        Box::pin(async move { Ok(SealedMedia { path, frame_id }) })
    }

    fn discard(&self, relative: &str) {
        lock(&self.discarded).push(relative.to_owned());
    }
}
