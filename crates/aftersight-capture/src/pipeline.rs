//! Stage tasks. Trigger intake never waits on OCR, disk, or the database.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_core::{FrameId, Metrics};
use aftersight_db::OcrBoxWrite;
use aftersight_scrub::{
    scrub, scrub_title_at, scrub_url, Label, NormalizedBox, RegionRedactor, Scrubbed,
};
use tokio::sync::{broadcast, watch};

use crate::diff::{hamming, hash_into, mean_abs_diff, same_picture, GRAY_LEN};
use crate::encode::{encode_jpeg_into, JpegPool};
use crate::error::CaptureError;
use crate::event::{
    DropReason, FaultReason, PipelineEvent, PipelineStats, SkipReason, StageId, Stats,
};
use crate::gate::{metadata_skip, system_skip, SystemFlags};
use crate::model::{hash_text, AxSnapshot, PipelineConfig, Trigger, TriggerKind};
use crate::ocr_pool::OcrPool;
use crate::pool::{BufferPool, PooledBuffer};
use crate::queue::{Push, StageQueue};
use crate::region::{join_with_ranges, place_block, place_rect, plan, NodeFrame, Placement, Unit};
use crate::seal::next_frame_id;
use crate::sink::{FrameSink, PersistFrame, SinkError, TextOrigin};
use crate::source::{
    MediaSealer, OcrEngine, OcrLevel, ScreenSource, SystemState, TextSource, TriggerSource,
};
use crate::state::{CaptureState, Transition};

const TRIGGER_BOUND: usize = 64;
const STAGE_BOUND: usize = 4;

struct Shared {
    triggers: StageQueue<Trigger>,
    gates: StageQueue<Burst>,
    grabs: StageQueue<GrabJob>,
    diffs: StageQueue<DiffJob>,
    texts: StageQueue<TextJob>,
    scrubs: StageQueue<ScrubJob>,
    encodes: StageQueue<EncodeJob>,
    persists: StageQueue<PersistJob>,
    config: PipelineConfig,
    screen: Arc<dyn ScreenSource>,
    text: Arc<dyn TextSource>,
    system: Arc<dyn SystemState>,
    ocr: OcrPool,
    sink: Arc<dyn FrameSink>,
    sealer: Arc<dyn MediaSealer>,
    pool: Arc<BufferPool>,
    events: broadcast::Sender<PipelineEvent>,
    stats: Arc<Stats>,
    state: watch::Sender<CaptureState>,
    disk_blocked: AtomicBool,
    jpeg_quality: AtomicU8,
    metrics: Arc<Metrics>,
    last_capture: Mutex<HashMap<i64, i64>>,
    digest: Mutex<HashMap<i64, Digest>>,
    jpeg: JpegPool,
}

struct Digest {
    pixels: u64,
    text: u64,
    gray: [u8; GRAY_LEN],
    mean_abs_diff: u32,
}

struct GrabJob {
    /// When the trigger was accepted, for the capture latency metric.
    accepted: Instant,
    ts: i64,
    monitor_id: i64,
    snapshot: AxSnapshot,
    frames: Vec<NodeFrame>,
    accurate: bool,
}

struct DiffJob {
    /// When the trigger was accepted, for the capture latency metric.
    accepted: Instant,
    ts: i64,
    monitor_id: i64,
    snapshot: AxSnapshot,
    frames: Vec<NodeFrame>,
    buffer: PooledBuffer,
    accurate: bool,
}

struct TextJob {
    /// When the trigger was accepted, for the capture latency metric.
    accepted: Instant,
    ts: i64,
    monitor_id: i64,
    snapshot: AxSnapshot,
    frames: Vec<NodeFrame>,
    buffer: Option<PooledBuffer>,
    hash: u64,
    pixels_changed: bool,
    accurate: bool,
    gray: [u8; GRAY_LEN],
    mean_abs_diff: u32,
}

struct ScrubJob {
    /// When the trigger was accepted, for the capture latency metric.
    accepted: Instant,
    ts: i64,
    monitor_id: i64,
    bundle_id: String,
    app_name: String,
    window_title: Option<String>,
    url: Option<String>,
    text: String,
    /// Where each part of `text` sits on the image.
    units: Vec<Unit>,
    origin: TextOrigin,
    /// Absent when the picture could not be read. The text is still stored,
    /// and the image is not.
    buffer: Option<PooledBuffer>,
    hash: u64,
    text_hash: u64,
    gray: [u8; GRAY_LEN],
    mean_abs_diff: u32,
    /// The picture shows a private key or a seed phrase that the front
    /// window's text did not contain. The image is not stored.
    withhold_image: bool,
}

struct EncodeJob {
    /// When the trigger was accepted, for the capture latency metric.
    accepted: Instant,
    frame_id: FrameId,
    keep_image: bool,
    ts: i64,
    monitor_id: i64,
    bundle_id: String,
    app_name: String,
    window_title: Option<String>,
    url: Option<String>,
    text: String,
    origin: TextOrigin,
    redaction_count: i64,
    /// Boxes to paint over before encoding.
    regions: Vec<NormalizedBox>,
    /// A hit had no usable box: the image is not stored.
    unmapped: bool,
    /// Rows for `ocr_boxes`.
    boxes: Vec<OcrBoxWrite>,
    buffer: Option<PooledBuffer>,
    hash: u64,
    text_hash: u64,
    gray: [u8; GRAY_LEN],
    mean_abs_diff: u32,
}

struct PersistJob {
    accepted: Instant,
    frame: PersistFrame,
    monitor_id: i64,
    hash: u64,
    text_hash: u64,
    gray: [u8; GRAY_LEN],
    mean_abs_diff: u32,
}

enum Pick {
    All,
    Ids(Vec<i64>),
}

struct Burst {
    /// When the trigger was accepted, for the capture latency metric.
    accepted: Instant,
    ts: i64,
    pick: Pick,
    count: u64,
    accurate: bool,
}

/// Running stages and the handle used to push triggers.
pub struct Pipeline {
    shared: Arc<Shared>,
}

impl Pipeline {
    /// Spawns the stage tasks on the current runtime.
    ///
    /// `push` does not wait for a stage. Call this from a Tokio runtime.
    #[must_use]
    pub fn start(parts: PipelineParts) -> Self {
        let (events, _) = broadcast::channel(256);
        let (state, _) = watch::channel(CaptureState::Running);
        let jpeg_quality = parts.config.jpeg_quality;
        let shared = Arc::new(Shared {
            triggers: StageQueue::new(TRIGGER_BOUND),
            gates: StageQueue::new(STAGE_BOUND),
            grabs: StageQueue::new(STAGE_BOUND),
            diffs: StageQueue::new(STAGE_BOUND),
            texts: StageQueue::new(STAGE_BOUND),
            scrubs: StageQueue::new(STAGE_BOUND),
            encodes: StageQueue::new(STAGE_BOUND),
            persists: StageQueue::new(STAGE_BOUND),
            config: parts.config,
            screen: parts.screen,
            text: parts.text,
            system: parts.system,
            ocr: OcrPool::start(&parts.ocr),
            sink: parts.sink,
            sealer: parts.sealer,
            pool: BufferPool::new(8),
            events,
            stats: Arc::new(Stats::new()),
            state,
            disk_blocked: AtomicBool::new(false),
            jpeg_quality: AtomicU8::new(jpeg_quality),
            metrics: parts.metrics,
            last_capture: Mutex::new(HashMap::new()),
            digest: Mutex::new(HashMap::new()),
            jpeg: JpegPool::new(),
        });
        spawn(&shared);
        Self { shared }
    }

    /// Enqueues a trigger. This does not wait for capture, OCR, or the database.
    ///
    /// A full trigger queue drops the oldest trigger and counts it.
    pub fn push(&self, trigger: Trigger) {
        self.shared.stats.push_trigger();
        if !matches!(self.shared.triggers.push(trigger), Push::Queued) {
            self.shared.drop_frame(DropReason::ChannelFull, None);
        }
    }

    /// A copy of the counters.
    #[must_use]
    pub fn stats(&self) -> PipelineStats {
        self.shared.stats.snapshot()
    }

    /// Mean absolute difference stored with the last persisted frame of `monitor_id`.
    ///
    /// `None` until that monitor has a stored frame. The first stored frame records 0.
    #[must_use]
    pub fn last_mean_abs_diff(&self, monitor_id: i64) -> Option<u32> {
        lock_guard(&self.shared.digest).get(&monitor_id).map(|digest| digest.mean_abs_diff)
    }

    /// Subscribes to pipeline events. Slow subscribers lag instead of stalling capture.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<PipelineEvent> {
        self.shared.events.subscribe()
    }

    /// Puts a model install progress event on the bus.
    ///
    /// The only event a caller outside the pipeline may publish. It carries a
    /// model id and byte counts, never content.
    pub fn publish_model(&self, event: aftersight_core::ModelEvent) {
        let _ = self.shared.events.send(PipelineEvent::Model { event });
    }

    /// Waits until every accepted trigger has an outcome.
    pub async fn settled(&self) {
        loop {
            if self.idle() {
                return;
            }
            let notified = self.shared.stats.progress().notified();
            tokio::pin!(notified);
            if self.idle() {
                return;
            }
            notified.await;
        }
    }

    /// Sets the disk-pressure flag read by the gate.
    pub fn set_disk_blocked(&self, blocked: bool) {
        self.shared.disk_blocked.store(blocked, Ordering::Relaxed);
    }

    /// JPEG quality the encoder will use for the next frame, from 30 through 95.
    #[must_use]
    pub fn jpeg_quality(&self) -> u8 {
        self.shared.jpeg_quality.load(Ordering::Relaxed)
    }

    /// Lowers or restores JPEG quality without restarting the pipeline.
    ///
    /// Values outside 30..=95 are clamped. The capture hot path reads this
    /// atomically and does not take a lock.
    pub fn set_jpeg_quality(&self, quality: u8) {
        self.shared.jpeg_quality.store(quality.clamp(30, 95), Ordering::Relaxed);
    }

    /// Stops new triggers and waits until queued work finishes, or until `limit`.
    ///
    /// Later stage queues stay open so a frame already inside the pipeline can
    /// still be persisted. `limit` is the supervisor's shutdown budget.
    pub async fn drain(&self, limit: Duration) {
        self.shared.triggers.close();
        let _ = tokio::time::timeout(limit, self.settled()).await;
    }

    /// Menu-bar state. Recording means this pipeline can still persist a frame.
    #[must_use]
    pub fn menu_indicator(&self) -> crate::MenuIndicator {
        self.shared.state.borrow().menu_indicator()
    }

    /// Applies a state transition.
    ///
    /// # Errors
    ///
    /// [`CaptureError::InvalidTransition`] when the current state refuses it.
    /// `Faulted` refuses [`Transition::Start`]. `Faulted(PermissionRevoked)`
    /// also refuses [`Transition::Resume`]; that resume goes through
    /// [`crate::CaptureState::resume_with_screen`].
    pub fn apply(&self, transition: Transition) -> Result<CaptureState, CaptureError> {
        let next = self.shared.state.borrow().apply(transition)?;
        let _ = self.shared.state.send_replace(next);
        Ok(next)
    }

    pub(crate) fn idle(&self) -> bool {
        let stats = self.shared.stats.snapshot();
        stats.balanced() && self.shared.stats.in_flight() == 0 && self.shared.triggers.is_empty()
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.shared.triggers.close();
        self.shared.gates.close();
        self.shared.grabs.close();
        self.shared.diffs.close();
        self.shared.texts.close();
        self.shared.scrubs.close();
        self.shared.encodes.close();
        self.shared.persists.close();
    }
}

/// The backends and settings [`Pipeline::start`] takes.
pub struct PipelineParts {
    /// Screen backend.
    pub screen: Arc<dyn ScreenSource>,
    /// Accessibility backend.
    pub text: Arc<dyn TextSource>,
    /// OCR backend. Calls run on the two-thread pool.
    pub ocr: Arc<dyn OcrEngine>,
    /// Lock, pause, and sleep.
    pub system: Arc<dyn SystemState>,
    /// Database writer, or a test double.
    pub sink: Arc<dyn FrameSink>,
    /// Encrypts JPEG bytes.
    pub sealer: Arc<dyn MediaSealer>,
    /// Deadlines and privacy rules.
    pub config: PipelineConfig,
    /// Process counters.
    pub metrics: Arc<Metrics>,
}

/// Forwards `source` into [`Pipeline::push`] until the stream ends.
pub async fn drive_triggers(pipeline: &Pipeline, source: impl TriggerSource) {
    let mut stream = std::pin::pin!(source.triggers());
    loop {
        let next = std::future::poll_fn(|cx| {
            use futures_core::Stream;
            stream.as_mut().poll_next(cx)
        })
        .await;
        match next {
            Some(trigger) => pipeline.push(trigger),
            None => break,
        }
    }
}

fn spawn(shared: &Arc<Shared>) {
    let stages: [fn(Arc<Shared>); 8] = [
        |shared| {
            tokio::spawn(async move { coalesce(shared).await });
        },
        |shared| {
            tokio::spawn(async move { gate(shared).await });
        },
        |shared| {
            tokio::spawn(async move { grab(shared).await });
        },
        |shared| {
            tokio::spawn(async move { diff(shared).await });
        },
        |shared| {
            tokio::spawn(async move { text_stage(shared).await });
        },
        |shared| {
            tokio::spawn(async move { scrub_stage(shared).await });
        },
        |shared| {
            tokio::spawn(async move { encode_stage(shared).await });
        },
        |shared| {
            tokio::spawn(async move { persist_stage(shared).await });
        },
    ];
    for stage in stages {
        stage(Arc::clone(shared));
    }
}

async fn coalesce(shared: Arc<Shared>) {
    while let Some(first) = shared.triggers.pop().await {
        let mut burst = Burst::from_trigger(first);
        let window = tokio::time::sleep(shared.config.coalesce);
        tokio::pin!(window);
        loop {
            tokio::select! {
                biased;
                next = shared.triggers.pop() => {
                    match next {
                        Some(trigger) => burst.merge(trigger),
                        None => break,
                    }
                }
                () = &mut window => break,
            }
        }
        shared.stats.coalesced(burst.count.saturating_sub(1));
        shared.enqueue(&shared.gates, burst);
    }
}

async fn gate(shared: Arc<Shared>) {
    while let Some(burst) = shared.gates.pop().await {
        let state = *shared.state.borrow();
        if let Some(reason) = system_skip(
            state,
            &shared.config,
            SystemFlags {
                locked: shared.system.is_screen_locked(),
                paused: shared.system.is_paused(),
                sleeping: shared.system.is_sleeping(),
                disk_blocked: shared.disk_blocked.load(Ordering::Relaxed),
            },
        ) {
            shared.skip(reason);
            continue;
        }
        let Ok(monitors) = shared.screen.list_monitors() else {
            shared.drop_frame(DropReason::Rejected, None);
            continue;
        };
        let ids = burst.pick.resolve(&monitors);
        if ids.is_empty() {
            shared.skip(SkipReason::Disabled);
            continue;
        }
        let deadline = Instant::now() + shared.config.ax_deadline;
        let text = Arc::clone(&shared.text);
        let level = shared.config.scrub_level;
        let read = tokio::task::spawn_blocking(move || text.located_text(deadline, level));
        let located = match wait_deadline(deadline, read).await {
            Wait::Ready(Ok(Ok(located))) => located,
            Wait::Ready(Ok(Err(_)) | Err(())) => {
                shared.drop_frame(DropReason::Rejected, Some(StageId::Gate));
                continue;
            }
            Wait::Missed => {
                shared.drop_frame(DropReason::StageTimeout, Some(StageId::Gate));
                continue;
            }
        };
        let snapshot = located.snapshot;
        let frames = located.frames;
        if let Some(reason) = metadata_skip(&shared.config, &snapshot) {
            shared.skip(reason);
            continue;
        }
        let extra = u64::try_from(ids.len().saturating_sub(1)).unwrap_or(0);
        shared.stats.fanout(extra);
        for id in ids {
            if shared.screen.excluded_visible(id) {
                shared.skip(SkipReason::ExcludedVisible);
                continue;
            }
            if shared.screen.protected_content(id) {
                shared.skip(SkipReason::Protected);
                continue;
            }
            if shared.rate_limited(id, burst.ts) {
                shared.skip(SkipReason::RateLimited);
                continue;
            }
            shared.enqueue(
                &shared.grabs,
                GrabJob {
                    accepted: burst.accepted,
                    ts: burst.ts,
                    monitor_id: id,
                    snapshot: snapshot.clone(),
                    frames: frames.clone(),
                    accurate: burst.accurate,
                },
            );
        }
    }
}

async fn grab(shared: Arc<Shared>) {
    while let Some(job) = shared.grabs.pop().await {
        let deadline = Instant::now() + shared.config.grab_deadline;
        let screen = Arc::clone(&shared.screen);
        let monitor_id = job.monitor_id;
        let buffer = shared.pool.checkout();
        let read = tokio::task::spawn_blocking(move || {
            let mut buffer = buffer;
            let result = screen.capture(monitor_id, deadline, buffer.get_mut());
            (buffer, result)
        });
        match wait_deadline(deadline, read).await {
            Wait::Ready(Ok((buffer, Ok(())))) => {
                shared.mark_captured(job.monitor_id, job.ts);
                shared.enqueue(
                    &shared.diffs,
                    DiffJob {
                        accepted: job.accepted,
                        ts: job.ts,
                        monitor_id: job.monitor_id,
                        snapshot: job.snapshot,
                        frames: job.frames,
                        buffer,
                        accurate: job.accurate,
                    },
                );
            }
            Wait::Ready(Ok((_, Err(err)))) if CaptureError::is_excluded_visible(&err) => {
                shared.skip(SkipReason::ExcludedVisible);
            }
            Wait::Ready(Ok((_, Err(_)))) => {
                shared.drop_frame(DropReason::Rejected, Some(StageId::Grab));
            }
            Wait::Ready(Err(())) | Wait::Missed => {
                shared.drop_frame(DropReason::StageTimeout, Some(StageId::Grab));
            }
        }
    }
}

async fn diff(shared: Arc<Shared>) {
    while let Some(job) = shared.diffs.pop().await {
        let mut gray = [0_u8; GRAY_LEN];
        let Some(hash) = hash_into(
            job.buffer.get().bytes(),
            job.buffer.get().width(),
            job.buffer.get().height(),
            &mut gray,
        ) else {
            shared.drop_frame(DropReason::Rejected, Some(StageId::Diff));
            continue;
        };
        let (pixels_changed, mean_abs_diff) = {
            let prior = lock_guard(&shared.digest);
            match prior.get(&job.monitor_id) {
                None => (true, 0),
                Some(prior) => {
                    let distance = hamming(prior.pixels, hash);
                    (!same_picture(distance), mean_abs_diff(&prior.gray, &gray))
                }
            }
        };
        shared.enqueue(
            &shared.texts,
            TextJob {
                accepted: job.accepted,
                ts: job.ts,
                monitor_id: job.monitor_id,
                snapshot: job.snapshot,
                frames: job.frames,
                buffer: Some(job.buffer),
                hash,
                pixels_changed,
                accurate: job.accurate,
                gray,
                mean_abs_diff,
            },
        );
    }
}

async fn text_stage(shared: Arc<Shared>) {
    while let Some(job) = shared.texts.pop().await {
        let text_hash = hash_text(&job.snapshot.text_nodes);
        if !job.pixels_changed && text_matches(&shared, job.monitor_id, text_hash) {
            shared.metrics.record_frame_skipped_same();
            shared.skip(SkipReason::Unchanged);
            continue;
        }
        let preferred = shared.config.ocr_preferred.iter().any(|id| id == &job.snapshot.bundle_id);
        if !preferred && !job.snapshot.text_is_empty() {
            let (text, units) = ax_units(&job);
            // Accessibility text is the front window only. The screenshot can
            // still show a private key in a window behind it, so the picture
            // is read before the image may be stored. A failed read keeps the
            // text and drops the image.
            let Some(picture) = job.buffer else {
                shared.drop_frame(DropReason::Rejected, Some(StageId::Grab));
                continue;
            };
            let (buffer, withhold_image) = match read_picture(&shared, picture, job.accurate).await
            {
                Some((buffer, blocks)) => {
                    let nodes: Vec<String> = blocks.into_iter().map(|block| block.text).collect();
                    let (seen, _) = join_with_ranges(&nodes);
                    // Vision can break the PEM dashes, so the scrubber misses
                    // the block while the key body is still readable.
                    let withhold = leaks_in_image(&scrub(&seen, shared.config.scrub_level))
                        || seen.to_ascii_uppercase().contains("PRIVATE KEY");
                    (Some(buffer), withhold)
                }
                None => (None, true),
            };
            forward_text(
                &shared,
                TextJob { buffer, ..job },
                text_hash,
                TextOrigin::Ax,
                text,
                units,
                withhold_image,
            );
            continue;
        }
        let Some(picture) = job.buffer else {
            shared.drop_frame(DropReason::Rejected, Some(StageId::Ocr));
            continue;
        };
        let Some((buffer, blocks)) = recognize(&shared, picture, job.accurate).await else {
            continue;
        };
        let placements: Vec<Placement> = blocks.iter().map(place_block).collect();
        let nodes: Vec<String> = blocks.into_iter().map(|block| block.text).collect();
        let (text, ranges) = join_with_ranges(&nodes);
        let units = ranges
            .into_iter()
            .zip(placements)
            .map(|(range, placement)| Unit { range, placement })
            .collect();
        forward_text(
            &shared,
            TextJob {
                accepted: job.accepted,
                ts: job.ts,
                monitor_id: job.monitor_id,
                snapshot: job.snapshot,
                frames: job.frames,
                buffer: Some(buffer),
                hash: job.hash,
                pixels_changed: job.pixels_changed,
                accurate: job.accurate,
                gray: job.gray,
                mean_abs_diff: job.mean_abs_diff,
            },
            text_hash,
            TextOrigin::Ocr,
            text,
            units,
            false,
        );
    }
}

/// Runs OCR and returns the picture plus its blocks. `None` means the pool
/// was full, the deadline passed, or recognition failed. The frame is not
/// dropped here: the caller decides whether the text can still be stored.
async fn read_picture(
    shared: &Shared,
    buffer: PooledBuffer,
    accurate: bool,
) -> Option<(PooledBuffer, Vec<crate::model::TextBlock>)> {
    shared.metrics.record_ocr_run();
    let level = if accurate { OcrLevel::Accurate } else { OcrLevel::Fast };
    let deadline = Instant::now() + shared.config.ocr_deadline;
    let rx = shared.ocr.try_submit(buffer, level, deadline).ok()?;
    let done = tokio::time::timeout(shared.config.ocr_deadline, rx).await.ok()?.ok()?;
    let blocks = done.blocks.ok()?;
    Some((done.buffer, blocks))
}

/// OCR for a frame whose text comes from the picture. A miss drops the frame.
async fn recognize(
    shared: &Shared,
    buffer: PooledBuffer,
    accurate: bool,
) -> Option<(PooledBuffer, Vec<crate::model::TextBlock>)> {
    if let Some(done) = read_picture(shared, buffer, accurate).await {
        return Some(done);
    }
    shared.drop_frame(DropReason::StageTimeout, Some(StageId::Ocr));
    None
}

fn text_matches(shared: &Shared, monitor_id: i64, text_hash: u64) -> bool {
    lock_guard(&shared.digest).get(&monitor_id).is_some_and(|prior| prior.text == text_hash)
}

/// Accessibility text and its units. An entry with a hit is placed through
/// its element frame and the image's screen area; any other entry is left
/// unplaced, which only matters if it holds a hit.
fn ax_units(job: &TextJob) -> (String, Vec<Unit>) {
    let (text, ranges) = join_with_ranges(&job.snapshot.text_nodes);
    let shown = job.buffer.as_ref().map(|buffer| buffer.get().shown());
    let units = ranges
        .into_iter()
        .enumerate()
        .map(|(index, range)| {
            let placement = match (shown, job.frames.iter().find(|frame| frame.node == index)) {
                (Some(shown), Some(frame)) => place_rect(frame.rect, shown),
                _ => Placement::Missing,
            };
            Unit { range, placement }
        })
        .collect();
    (text, units)
}

fn forward_text(
    shared: &Shared,
    job: TextJob,
    text_hash: u64,
    origin: TextOrigin,
    text: String,
    units: Vec<Unit>,
    withhold_image: bool,
) {
    shared.enqueue(
        &shared.scrubs,
        ScrubJob {
            accepted: job.accepted,
            ts: job.ts,
            monitor_id: job.monitor_id,
            bundle_id: job.snapshot.bundle_id,
            app_name: job.snapshot.app_name,
            window_title: job.snapshot.window_title,
            url: job.snapshot.url,
            text,
            units,
            origin,
            buffer: job.buffer,
            hash: job.hash,
            text_hash,
            gray: job.gray,
            mean_abs_diff: job.mean_abs_diff,
            withhold_image,
        },
    );
}

async fn scrub_stage(shared: Arc<Shared>) {
    // The patterns compile on first use. Do it before the first job, outside
    // its deadline, and off the runtime threads.
    let _ = tokio::task::spawn_blocking(aftersight_scrub::warm_up).await;
    while let Some(job) = shared.scrubs.pop().await {
        let deadline = Instant::now() + shared.config.scrub_deadline;
        if Instant::now() >= deadline {
            shared.drop_frame(DropReason::StageTimeout, Some(StageId::Scrub));
            continue;
        }
        let level = shared.config.scrub_level;
        let scrubbed = scrub(&job.text, level);
        let title_scrub = job.window_title.as_deref().map(|title| scrub(title, level));
        let url_scrub = job.url.as_deref().map(|url| scrub(url, level));
        if Instant::now() >= deadline {
            shared.drop_frame(DropReason::StageTimeout, Some(StageId::Scrub));
            continue;
        }
        let withhold = job.withhold_image
            || leaks_in_image(&scrubbed)
            || title_scrub.as_ref().is_some_and(leaks_in_image)
            || url_scrub.as_ref().is_some_and(leaks_in_image);
        if scrubbed.redaction_count() > 0
            || title_scrub.as_ref().is_some_and(|title| title.redaction_count() > 0)
            || url_scrub.as_ref().is_some_and(|url| url.redaction_count() > 0)
        {
            shared.metrics.record_scrub_hit();
        }
        if withhold {
            shared.metrics.record_gate_skip(SkipReason::Secret as u8);
        }
        let extra = title_scrub.as_ref().map_or(0, Scrubbed::redaction_count)
            + url_scrub.as_ref().map_or(0, Scrubbed::redaction_count);
        let mut redaction = plan(&job.text, &job.units, &scrubbed, job.origin == TextOrigin::Ocr);
        // A hit in the title or URL has no box on the image: the title bar
        // and address bar may show it. Store the frame as text only.
        if extra > 0 {
            redaction.unmapped = true;
            redaction.regions.clear();
        }
        let window_title = title_scrub.as_ref().map(|title| scrub_title_at(&title.text, level));
        let url = job.url.as_deref().map(|raw| scrub(&scrub_url(raw), level).text);
        let redaction_count =
            i64::try_from(scrubbed.redaction_count().saturating_add(extra)).unwrap_or(i64::MAX);
        shared.enqueue(
            &shared.encodes,
            EncodeJob {
                accepted: job.accepted,
                frame_id: next_frame_id(job.ts),
                keep_image: !withhold,
                ts: job.ts,
                monitor_id: job.monitor_id,
                bundle_id: job.bundle_id,
                app_name: job.app_name,
                window_title,
                url,
                text: scrubbed.text,
                origin: job.origin,
                redaction_count,
                regions: redaction.regions,
                unmapped: redaction.unmapped,
                boxes: redaction.boxes,
                buffer: job.buffer,
                hash: job.hash,
                text_hash: job.text_hash,
                gray: job.gray,
                mean_abs_diff: job.mean_abs_diff,
            },
        );
    }
}

async fn encode_stage(shared: Arc<Shared>) {
    while let Some(mut job) = shared.encodes.pop().await {
        let deadline = Instant::now() + shared.config.encode_deadline;
        if Instant::now() >= deadline {
            shared.drop_frame(DropReason::StageTimeout, Some(StageId::Encode));
            continue;
        }
        let keep_image = job.keep_image && job.buffer.is_some() && paint_regions(&shared, &mut job);
        let media_path = if keep_image {
            match seal_jpeg(&shared, &job, deadline).await {
                Seal::Ready(path) => Some(path),
                Seal::Stop => continue,
            }
        } else {
            None
        };
        if Instant::now() >= deadline {
            if let Some(path) = &media_path {
                shared.sealer.discard(path);
            }
            shared.drop_frame(DropReason::StageTimeout, Some(StageId::Encode));
            continue;
        }
        drop(job.buffer);
        shared.enqueue(
            &shared.persists,
            PersistJob {
                accepted: job.accepted,
                frame: PersistFrame {
                    frame_id: job.frame_id,
                    ts: job.ts,
                    monitor_id: job.monitor_id,
                    bundle_id: job.bundle_id,
                    app_name: job.app_name,
                    window_title: job.window_title,
                    url: job.url,
                    text: job.text,
                    origin: job.origin,
                    redaction_count: job.redaction_count,
                    media_path,
                    phash: job.hash.to_be_bytes().to_vec(),
                    boxes: job.boxes,
                },
                monitor_id: job.monitor_id,
                hash: job.hash,
                text_hash: job.text_hash,
                gray: job.gray,
                mean_abs_diff: job.mean_abs_diff,
            },
        );
    }
}

/// Paints every region before the frame is encoded. False means the image
/// must not be stored: a hit had no box, or a box could not be painted.
fn paint_regions(shared: &Shared, job: &mut EncodeJob) -> bool {
    if job.unmapped {
        shared.metrics.record_frame_image_dropped_unmapped();
        return false;
    }
    if job.regions.is_empty() {
        return true;
    }
    let Some(buffer) = job.buffer.as_mut() else {
        return false;
    };
    let image = buffer.get_mut();
    let (width, height) = (image.width(), image.height());
    if RegionRedactor.paint(image.bytes_mut(), width, height, &job.regions).is_ok() {
        shared.metrics.record_frame_image_redacted();
        true
    } else {
        job.unmapped = true;
        shared.metrics.record_frame_image_dropped_unmapped();
        false
    }
}

enum Seal {
    Ready(String),
    Stop,
}

async fn seal_jpeg(shared: &Shared, job: &EncodeJob, deadline: Instant) -> Seal {
    let mut jpeg = shared.jpeg.checkout();
    let quality = shared.jpeg_quality.load(Ordering::Relaxed);
    let Some(buffer) = job.buffer.as_ref() else {
        shared.jpeg.checkin(jpeg);
        shared.drop_frame(DropReason::Rejected, Some(StageId::Encode));
        return Seal::Stop;
    };
    if encode_jpeg_into(buffer.get(), quality, &mut jpeg).is_err() {
        shared.jpeg.checkin(jpeg);
        shared.drop_frame(DropReason::Rejected, Some(StageId::Encode));
        return Seal::Stop;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let sealed =
        tokio::time::timeout(remaining, shared.sealer.seal(&jpeg, job.ts, job.frame_id)).await;
    shared.jpeg.checkin(jpeg);
    match sealed {
        Ok(Ok(sealed)) => Seal::Ready(sealed.path),
        Ok(Err(_)) => {
            shared.fail(FaultReason::KeyUnavailable);
            shared.drop_frame(DropReason::Fault, Some(StageId::Encode));
            Seal::Stop
        }
        Err(_elapsed) => {
            shared.drop_frame(DropReason::StageTimeout, Some(StageId::Encode));
            Seal::Stop
        }
    }
}

async fn persist_stage(shared: Arc<Shared>) {
    while let Some(job) = shared.persists.pop().await {
        let ts = job.frame.ts;
        let media_path = job.frame.media_path.clone();
        let pending = shared.sink.persist(job.frame);
        match tokio::time::timeout(shared.config.persist_deadline, pending).await {
            Ok(Ok(())) => {
                shared.remember(
                    job.monitor_id,
                    job.hash,
                    job.text_hash,
                    &job.gray,
                    job.mean_abs_diff,
                );
                shared.metrics.record_frame_captured();
                shared.metrics.record_capture_latency(duration_ms(job.accepted.elapsed()));
                shared.stats.persisted();
                let _ = shared
                    .events
                    .send(PipelineEvent::FramePersisted { monitor_id: job.monitor_id, ts });
            }
            Ok(Err(SinkError::Backpressure)) => {
                discard_media(&shared, media_path.as_deref());
                shared.drop_frame(DropReason::Backpressure, Some(StageId::Persist));
            }
            Ok(Err(SinkError::Timeout)) => {
                discard_media(&shared, media_path.as_deref());
                shared.drop_frame(DropReason::StageTimeout, Some(StageId::Persist));
            }
            Ok(Err(SinkError::Fault)) => {
                discard_media(&shared, media_path.as_deref());
                shared.metrics.record_db_write_error();
                shared.fail(FaultReason::DbFault);
                shared.drop_frame(DropReason::Fault, Some(StageId::Persist));
            }
            Ok(Err(SinkError::Rejected)) => {
                discard_media(&shared, media_path.as_deref());
                shared.drop_frame(DropReason::Rejected, Some(StageId::Persist));
            }
            Err(_elapsed) => {
                discard_media(&shared, media_path.as_deref());
                shared.drop_frame(DropReason::StageTimeout, Some(StageId::Persist));
            }
        }
    }
}

enum Wait<T> {
    Ready(T),
    Missed,
}

async fn wait_deadline<T>(
    deadline: Instant,
    work: tokio::task::JoinHandle<T>,
) -> Wait<Result<T, ()>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Wait::Missed;
    }
    match tokio::time::timeout(remaining, work).await {
        Ok(Ok(value)) => Wait::Ready(Ok(value)),
        Ok(Err(_join)) => Wait::Ready(Err(())),
        Err(_elapsed) => Wait::Missed,
    }
}

impl Burst {
    fn from_trigger(trigger: Trigger) -> Self {
        let pick = match trigger.monitor_id {
            Some(id) => Pick::Ids(vec![id]),
            None => Pick::All,
        };
        Self {
            accepted: Instant::now(),
            ts: trigger.ts,
            pick,
            count: 1,
            accurate: trigger.kind == TriggerKind::Idle,
        }
    }

    fn merge(&mut self, trigger: Trigger) {
        self.count = self.count.saturating_add(1);
        if trigger.kind == TriggerKind::Idle {
            self.accurate = true;
        }
        if trigger.ts > self.ts {
            self.ts = trigger.ts;
        }
        match (&mut self.pick, trigger.monitor_id) {
            (Pick::All, _) => {}
            (_, None) => self.pick = Pick::All,
            (Pick::Ids(ids), Some(id)) => {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
}

impl Pick {
    fn resolve(&self, monitors: &[crate::model::Monitor]) -> Vec<i64> {
        match self {
            Self::All => monitors.iter().map(|monitor| monitor.id).collect(),
            Self::Ids(ids) => ids
                .iter()
                .copied()
                .filter(|id| monitors.iter().any(|monitor| monitor.id == *id))
                .collect(),
        }
    }
}

impl Shared {
    fn skip(&self, reason: SkipReason) {
        self.stats.skip(reason);
        self.metrics.record_gate_skip(reason as u8);
        let _ = self.events.send(PipelineEvent::FrameSkipped { reason });
    }

    fn drop_frame(&self, reason: DropReason, stage: Option<StageId>) {
        self.stats.drop_reason(reason);
        if matches!(reason, DropReason::Backpressure | DropReason::ChannelFull) {
            self.metrics.record_frame_dropped_backpressure();
        }
        match reason {
            DropReason::StageTimeout => {
                if let Some(stage) = stage {
                    let _ = self.events.send(PipelineEvent::StageTimeout { stage });
                }
            }
            _ => {
                let _ = self.events.send(PipelineEvent::Dropped { reason });
            }
        }
    }

    fn fail(&self, reason: FaultReason) {
        let current = *self.state.borrow();
        if let Ok(next) = current.apply(Transition::Fault(reason)) {
            let _ = self.state.send_replace(next);
        }
        let _ = self.events.send(PipelineEvent::Fault { reason });
    }

    fn rate_limited(&self, monitor_id: i64, ts: i64) -> bool {
        let min = i64::try_from(self.config.min_interval_ms).unwrap_or(i64::MAX);
        lock_guard(&self.last_capture)
            .get(&monitor_id)
            .is_some_and(|previous| ts.saturating_sub(*previous) < min)
    }

    fn mark_captured(&self, monitor_id: i64, ts: i64) {
        lock_guard(&self.last_capture).insert(monitor_id, ts);
    }

    fn remember(
        &self,
        monitor_id: i64,
        pixels: u64,
        text: u64,
        gray: &[u8; GRAY_LEN],
        mean_abs_diff: u32,
    ) {
        lock_guard(&self.digest)
            .insert(monitor_id, Digest { pixels, text, gray: *gray, mean_abs_diff });
    }

    fn enqueue<T>(&self, queue: &StageQueue<T>, item: T) {
        if !matches!(queue.push(item), Push::Queued) {
            self.drop_frame(DropReason::ChannelFull, None);
        }
    }
}

fn leaks_in_image(scrubbed: &Scrubbed) -> bool {
    scrubbed.counts.contains_key(&Label::PrivateKeyBlock)
        || scrubbed.counts.contains_key(&Label::SeedPhrase)
}

fn discard_media(shared: &Shared, path: Option<&str>) {
    if let Some(path) = path {
        shared.sealer.discard(path);
    }
}

fn lock_guard<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn duration_ms(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}
