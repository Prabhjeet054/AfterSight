//! The per-device pipeline:
//!
//! ```text
//! OS callback -> Ring -> Resampler (16 kHz mono) -> VAD -> Chunker
//!     -> bounded channel -> persist (AudioStore: encode + encrypt + DbWriter)
//!     -> bounded STT queue -> STT -> Diarize -> Scrub -> AudioStore
//! ```
//!
//! Three stages, each a plain method so tests can drive them step by step,
//! or threads via [`AudioPipeline::spawn_workers`]:
//! - capture ([`AudioPipeline::pump`]): drains every ring, resamples, runs
//!   the VAD and chunker, and hands chunks over without ever blocking;
//! - persist ([`AudioPipeline::persist_ready`]): stores chunks and queues
//!   them for STT, evicting the oldest to `transcribe_pending` when full;
//! - STT ([`AudioPipeline::transcribe_next`]): transcribes the queue, or the
//!   backfill of pending chunks when the queue is empty. Engine output goes
//!   through the hallucination guards, then the spoken-secret scrubber, then
//!   the overlap dedupe, and only then to the store. STT runs on the
//!   governor's STT pool (one thread, utility `QoS`), one chunk at a time
//!   under an STT permit, with a deadline of 4x the chunk length; a timeout
//!   is counted and the chunk is left `transcribe_pending` for the backfill.
//!   Diarization runs on the governor's diarization pool under its own
//!   permit, after the STT permit is given back.
//!
//! The governor ([`aftersight_governor::Governor`]) decides what may run: a
//! live chunk it holds back (low battery outside a meeting, capture latency)
//! is marked `transcribe_pending`, never dropped; the backfill runs only
//! when backfill is allowed; under thermal pressure the smallest installed
//! model transcribes, when one was given.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aftersight_core::{AudioChunkId, Clock, MeetingId, SttModelChoice};
use aftersight_governor::{Cost, Governor, JobHandle, MlPool, Permit, WorkClass};
use aftersight_scrub::ScrubLevel;
use tokio::sync::broadcast;

use crate::chunker::{Chunker, SpeechChunk};
use crate::cloud::{CloudSttRouter, CloudTranscriber};
use crate::error::AudioError;
use crate::event::{AudioEvent, DeviceChange};
use crate::gate::AudioGate;
use crate::health::{DeviceHealth, DeviceState, HealthTracker, Transition};
use crate::resample::Resampler16k;
use crate::ring::{ring_for, RingConsumer};
use crate::speakers::{Assignment, SpeakerTracker, TrackerConfig};
use crate::stt_guard::{dedupe_overlap, guard_segments, OverlapTail};
use crate::stt_queue::{SttQueue, DEFAULT_STT_QUEUE};
use crate::traits::{AudioSource, AudioStore, Diarizer, SttEngine, Vad};
use crate::types::{
    AudioChunk16k, AudioDeviceId, AudioDeviceInfo, ChunkTranscript, DeviceKind, ScrubbedSegment,
    SttOptions, Turn, SAMPLES_PER_MS, SAMPLE_RATE,
};

/// Makes a fresh VAD for each device (VADs are stateful).
pub type VadFactory = Arc<dyn Fn() -> Box<dyn Vad> + Send + Sync>;

/// Pipeline settings.
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// STT queue capacity, in chunks.
    pub stt_queue: usize,
    /// Chunks waiting between capture and persist. When full, a new chunk is
    /// dropped and counted rather than stalling capture.
    pub chunk_channel: usize,
    /// Transcription settings.
    pub stt_options: SttOptions,
    /// Scrub level for transcripts.
    pub scrub_level: ScrubLevel,
    /// How often the capture thread drains the rings.
    pub poll: Duration,
    /// Deadline for a device start or stop.
    pub device_timeout: Duration,
    /// STT deadline as a multiple of the chunk length (ADR 0022: 4).
    pub stt_deadline_factor: u32,
    /// Wait after a failed backfill before trying again.
    pub backfill_retry: Duration,
    /// Diarization deadline, after STT, as a multiple of the chunk length.
    pub diarize_deadline_factor: u32,
    /// Cross-chunk speaker matching.
    pub speakers: TrackerConfig,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            stt_queue: DEFAULT_STT_QUEUE,
            chunk_channel: 16,
            stt_options: SttOptions::default(),
            scrub_level: ScrubLevel::Strict,
            poll: Duration::from_millis(20),
            device_timeout: Duration::from_secs(2),
            stt_deadline_factor: 4,
            backfill_retry: Duration::from_secs(5),
            diarize_deadline_factor: 2,
            speakers: TrackerConfig::default(),
        }
    }
}

/// What the pipeline is built from.
pub struct AudioParts {
    /// The platform source.
    pub source: Arc<dyn AudioSource>,
    /// One VAD per device.
    pub vad: VadFactory,
    /// Speech to text.
    pub stt: Arc<dyn SttEngine>,
    /// Diarization, when enabled.
    pub diarizer: Option<Arc<dyn Diarizer>>,
    /// Decides whether audio may be kept (pause, lock, consent, mode,
    /// meeting, mute, exclusion) and counts every drop.
    pub gate: AudioGate,
    /// Chunk and transcript storage.
    pub store: Arc<dyn AudioStore>,
    /// Wall clock for timestamps and health.
    pub clock: Arc<dyn Clock>,
    /// Settings.
    pub config: PipelineConfig,
}

/// Counters. Every dropped or deferred piece of audio lands in one of them.
#[derive(Debug, Default)]
pub struct AudioStats {
    /// Chunks the store accepted.
    pub persisted: AtomicU64,
    /// Chunks the store refused.
    pub persist_failed: AtomicU64,
    /// Chunks whose transcript was stored.
    pub transcribed: AtomicU64,
    /// Of those, chunks transcribed by the backfill.
    pub backfilled: AtomicU64,
    /// Chunks marked `transcribe_pending` (queue full or STT timed out).
    pub marked_pending: AtomicU64,
    /// STT or transcript-store failures (the chunk stays pending).
    pub stt_failed: AtomicU64,
    /// Of those, transcriptions that ran past their deadline (4x the chunk).
    pub stt_timeouts: AtomicU64,
    /// Segments dropped: high no-speech probability and low log-probability.
    pub dropped_low_confidence: AtomicU64,
    /// Segments dropped: a known silence hallucination over little speech.
    pub dropped_stock_phrase: AtomicU64,
    /// Segments dropped: annotations such as `[BLANK_AUDIO]`, not words.
    pub dropped_non_speech: AtomicU64,
    /// Words removed as repeats of the previous chunk's overlap.
    pub deduped_words: AtomicU64,
    /// Diarizer failures (the transcript is stored without speakers).
    pub diarize_failed: AtomicU64,
    /// Of those, diarizations that ran past their deadline (2x the chunk).
    pub diarize_timeouts: AtomicU64,
    /// Voiceprint deletions that failed (retried at the next start).
    pub speaker_cleanup_failed: AtomicU64,
    /// Chunks dropped because persist was behind and its channel was full.
    pub dropped_backpressure: AtomicU64,
    /// Native samples discarded because the gate was closed.
    pub dropped_gated_samples: AtomicU64,
    /// Finished chunks dropped because the gate closed before they were
    /// written.
    pub dropped_gated_chunks: AtomicU64,
    /// Speech under 1 s cut off by a gap or a stop.
    pub dropped_short: AtomicU64,
    /// Live chunks the governor held back (left `transcribe_pending`).
    pub governor_deferred: AtomicU64,
    /// Chunks transcribed with the smallest installed model (thermal).
    pub smallest_model: AtomicU64,
    /// Chunks of an opted-in meeting transcribed in the cloud (P2-14).
    pub cloud_transcribed: AtomicU64,
    /// Cloud transcriptions that failed; each chunk went back to the local
    /// engine through the backfill.
    pub cloud_failed: AtomicU64,
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct DeviceCapture {
    info: AudioDeviceInfo,
    consumer: RingConsumer,
    raw: Vec<f32>,
    mono: Vec<f32>,
    resampler: Resampler16k,
    vad: Box<dyn Vad>,
    chunker: Chunker,
    out: Vec<SpeechChunk>,
    tracker: HealthTracker,
    base_ts: i64,
    overruns_reported: u64,
    short_reported: u64,
}

struct Inner {
    parts: AudioParts,
    devices: Mutex<HashMap<AudioDeviceId, DeviceCapture>>,
    health: Mutex<HashMap<AudioDeviceId, DeviceHealth>>,
    chunk_tx: SyncSender<AudioChunk16k>,
    chunk_rx: Mutex<Receiver<AudioChunk16k>>,
    queue: SttQueue,
    events: broadcast::Sender<AudioEvent>,
    stats: AudioStats,
    stopping: AtomicBool,
    /// The end of each device's last stored transcript, for overlap dedupe.
    tails: Mutex<HashMap<AudioDeviceId, OverlapTail>>,
    /// The meeting in progress, stamped on each new chunk.
    meeting: Mutex<Option<MeetingId>>,
    /// Speakers across chunks.
    tracker: SpeakerTracker,
    /// Owns the ML pools and decides what may run.
    governor: Arc<Governor>,
    /// The smallest installed model, for thermal pressure.
    smallest_stt: Option<Arc<dyn SttEngine>>,
    /// The smallest model has been used since the preferred one last ran.
    smallest_in_use: AtomicBool,
    /// Cloud speech-to-text for opted-in meetings (P2-14); `None` (the
    /// default, and always in the local-only build) keeps every chunk local.
    cloud: RwLock<Option<Arc<dyn CloudSttRouter>>>,
    /// Chunks a cloud attempt failed for: the local engine takes them, and
    /// no cloud provider sees them again.
    cloud_failed: Mutex<HashSet<AudioChunkId>>,
}

/// One speech-to-text attempt and the engine that made it.
struct SttRun {
    result: Result<Vec<crate::types::TranscriptSegment>, AudioError>,
    /// A cloud client ran it (P2-14).
    cloud: bool,
    engine_name: &'static str,
    model_id: String,
}

/// The audio pipeline for every started device.
#[derive(Clone)]
pub struct AudioPipeline {
    inner: Arc<Inner>,
}

/// Running workers: capture and persist threads, and the STT loop on the
/// governor's STT pool. Dropping it stops and joins them.
pub struct Workers {
    inner: Arc<Inner>,
    threads: Vec<JoinHandle<()>>,
    jobs: Vec<JobHandle>,
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        self.inner.queue.wake();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        for job in self.jobs.drain(..) {
            job.join();
        }
    }
}

impl AudioPipeline {
    /// A pipeline with no device started and no thread running, under a
    /// governor of its own that never sheds work.
    #[must_use]
    pub fn new(parts: AudioParts) -> Self {
        Self::governed(parts, Governor::standalone(), None)
    }

    /// A pipeline under the daemon's `governor`. `smallest_stt` is the
    /// smallest installed model ([`crate::select_smallest_stt`]), used while
    /// the governor reports thermal pressure; `None` keeps the main engine.
    #[must_use]
    pub fn governed(
        parts: AudioParts,
        governor: Arc<Governor>,
        smallest_stt: Option<Arc<dyn SttEngine>>,
    ) -> Self {
        let (chunk_tx, chunk_rx) = sync_channel(parts.config.chunk_channel.max(1));
        let queue = SttQueue::new(parts.config.stt_queue);
        let (events, _) = broadcast::channel(1_024);
        let tracker = SpeakerTracker::new(parts.config.speakers.clone());
        Self {
            inner: Arc::new(Inner {
                parts,
                devices: Mutex::new(HashMap::new()),
                health: Mutex::new(HashMap::new()),
                chunk_tx,
                chunk_rx: Mutex::new(chunk_rx),
                queue,
                events,
                stats: AudioStats::default(),
                stopping: AtomicBool::new(false),
                tails: Mutex::new(HashMap::new()),
                meeting: Mutex::new(None),
                tracker,
                governor,
                smallest_stt,
                smallest_in_use: AtomicBool::new(false),
                cloud: RwLock::new(None),
                cloud_failed: Mutex::new(HashSet::new()),
            }),
        }
    }

    /// Sets the meeting in progress (`None` when none). New chunks carry it,
    /// and speakers are clustered per meeting. A meeting's speaker scope ends
    /// once its chunks are transcribed; with `audio.remember_speakers` off its
    /// voiceprints are then deleted.
    pub fn set_meeting(&self, meeting: Option<MeetingId>) {
        *lock(&self.inner.meeting) = meeting;
        self.inner.governor.set_meeting_active(meeting.is_some());
    }

    /// Sets (or, with `None`, removes) the cloud speech-to-text router
    /// (P2-14). Only chunks of a meeting it names a client for go to the
    /// cloud; everything else stays local.
    pub fn set_cloud_stt(&self, router: Option<Arc<dyn CloudSttRouter>>) {
        *self.inner.cloud.write().unwrap_or_else(PoisonError::into_inner) = router;
    }

    /// The cloud client for this chunk: only for a chunk of an opted-in
    /// meeting, recorded after the opt-in, that no cloud attempt has failed
    /// for.
    fn cloud_for(
        &self,
        id: AudioChunkId,
        chunk: &AudioChunk16k,
    ) -> Option<Arc<dyn CloudTranscriber>> {
        let meeting = chunk.meeting?;
        if lock(&self.inner.cloud_failed).contains(&id) {
            return None;
        }
        let router = self.inner.cloud.read().unwrap_or_else(PoisonError::into_inner).clone()?;
        router.for_chunk(meeting, chunk.start_ts)
    }

    /// Subscribes to events. Slow subscribers lag; the pipeline never waits.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<AudioEvent> {
        self.inner.events.subscribe()
    }

    /// Counters.
    #[must_use]
    pub fn stats(&self) -> &AudioStats {
        &self.inner.stats
    }

    /// The gate this pipeline asks (the system-audio supervisor closes it
    /// for an excluded app it cannot leave out).
    #[must_use]
    pub fn gate(&self) -> &AudioGate {
        &self.inner.parts.gate
    }

    /// Chunks in the STT queue now.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.inner.queue.len()
    }

    /// Health of one device.
    #[must_use]
    pub fn health(&self, device: &AudioDeviceId) -> Option<DeviceHealth> {
        lock(&self.inner.health).get(device).copied()
    }

    pub(crate) fn emit(&self, event: AudioEvent) {
        let _ = self.inner.events.send(event);
    }

    /// Starts `device`: makes its ring and hands the producer to the source.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] or [`AudioError::Timeout`] from the source,
    /// [`AudioError::Format`] for an unusable format.
    pub fn start_device(&self, device: &AudioDeviceInfo) -> Result<(), AudioError> {
        let id = device.uid_hash;
        if lock(&self.inner.devices).contains_key(&id) {
            return Ok(());
        }
        let (producer, consumer) = ring_for(device.sample_rate, device.channels);
        let capacity = consumer.capacity();
        let resampler = Resampler16k::new(device.sample_rate, device.channels, capacity)?;
        let deadline = Instant::now() + self.inner.parts.config.device_timeout;
        self.inner.parts.source.start(&id, producer, deadline)?;
        let now = self.inner.parts.clock.now_ms();
        let tracker = HealthTracker::started(now);
        lock(&self.inner.health).insert(id, tracker.health);
        lock(&self.inner.devices).insert(
            id,
            DeviceCapture {
                info: device.clone(),
                consumer,
                raw: Vec::with_capacity(capacity),
                mono: Vec::with_capacity(capacity),
                resampler,
                vad: (self.inner.parts.vad)(),
                chunker: Chunker::new(),
                out: Vec::new(),
                tracker,
                base_ts: now,
                overruns_reported: 0,
                short_reported: 0,
            },
        );
        self.emit(AudioEvent::DeviceChanged { device: id, change: DeviceChange::Started });
        Ok(())
    }

    /// Stops `device`, keeping the speech it already delivered.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] or [`AudioError::Timeout`] from the source. The
    /// device is removed from the pipeline either way.
    pub fn stop_device(&self, device: &AudioDeviceId) -> Result<(), AudioError> {
        let deadline = Instant::now() + self.inner.parts.config.device_timeout;
        let stopped = self.inner.parts.source.stop(device, deadline);
        let removed = lock(&self.inner.devices).remove(device);
        if let Some(mut capture) = removed {
            self.pump_device(&mut capture);
            capture.chunker.flush(&mut capture.out);
            self.hand_over(&mut capture);
        }
        if let Some(health) = lock(&self.inner.health).get_mut(device) {
            health.state = DeviceState::Stopped;
        }
        self.emit(AudioEvent::DeviceChanged { device: *device, change: DeviceChange::Stopped });
        stopped
    }

    /// One capture cycle for every started device. Never blocks on storage
    /// or STT.
    pub fn pump(&self) {
        let mut devices = lock(&self.inner.devices);
        for capture in devices.values_mut() {
            self.pump_device(capture);
        }
    }

    /// Ends every chunk in progress now and hands it over, stamped with the
    /// meeting in progress. A meeting that ends calls this after closing the
    /// gate and before [`Self::set_meeting`]`(None)`, so its last words are
    /// kept and nothing heard after it is.
    pub fn cut(&self) {
        let mut devices = lock(&self.inner.devices);
        for capture in devices.values_mut() {
            self.pump_device(capture);
            capture.chunker.flush(&mut capture.out);
            self.hand_over(capture);
        }
    }

    fn pump_device(&self, capture: &mut DeviceCapture) {
        let parts = &self.inner.parts;
        let stats = &self.inner.stats;
        let id = capture.info.uid_hash;
        let now = parts.clock.now_ms();
        let drained = capture.consumer.drain(&mut capture.raw);

        match capture.tracker.observe(capture.consumer.callbacks(), now) {
            Some(Transition::Stalled) => self.emit(AudioEvent::DeviceStalled { device: id }),
            Some(Transition::Recovered) => {
                self.emit(AudioEvent::DeviceChanged {
                    device: id,
                    change: DeviceChange::Recovered,
                });
            }
            None => {}
        }
        let overruns = capture.consumer.overrun_samples();
        capture.tracker.health.overruns = overruns;
        if overruns > capture.overruns_reported {
            self.emit(AudioEvent::Overrun {
                device: id,
                samples: overruns - capture.overruns_reported,
            });
            capture.overruns_reported = overruns;
        }

        let channels = u64::from(capture.info.channels.max(1));
        let to_16k = |native: u64| {
            native / channels * u64::from(SAMPLE_RATE) / u64::from(capture.info.sample_rate.max(1))
        };
        if drained.lost > 0 {
            capture.resampler.reset();
            capture.chunker.gap(to_16k(drained.lost), &mut capture.out);
        }
        let heard = to_16k(drained.samples as u64);
        if drained.samples > 0 && !parts.gate.admit(capture.info.kind, heard / SAMPLES_PER_MS) {
            // Audio heard while the gate is closed is discarded, never stored.
            stats.dropped_gated_samples.fetch_add(drained.samples as u64, Ordering::Relaxed);
            capture.resampler.reset();
            capture.chunker.gap(heard, &mut capture.out);
        } else if drained.samples > 0 {
            capture.mono.clear();
            if capture.resampler.process(&capture.raw, &mut capture.mono).is_ok() {
                capture.chunker.push(&capture.mono, capture.vad.as_mut(), &mut capture.out);
            } else {
                capture.resampler.reset();
                capture.chunker.gap(to_16k(drained.samples as u64), &mut capture.out);
            }
        }
        self.hand_over(capture);
        let health = capture.tracker.health;
        if let Some(stored) = lock(&self.inner.health).get_mut(&id) {
            stored.state = health.state;
            stored.last_buffer_at = health.last_buffer_at;
            stored.overruns = health.overruns;
        }
    }

    /// Sends finished chunks to persist without waiting.
    fn hand_over(&self, capture: &mut DeviceCapture) {
        let stats = &self.inner.stats;
        let short = capture.chunker.dropped_short();
        if short > capture.short_reported {
            stats.dropped_short.fetch_add(short - capture.short_reported, Ordering::Relaxed);
            capture.short_reported = short;
        }
        for speech in capture.out.drain(..) {
            let offset_ms = i64::try_from(speech.start_sample / SAMPLES_PER_MS).unwrap_or(i64::MAX);
            let chunk = AudioChunk16k {
                device: capture.info.uid_hash,
                kind: capture.info.kind,
                start_ts: capture.base_ts.saturating_add(offset_ms),
                speech_ms: speech.speech_samples / SAMPLES_PER_MS,
                speech_spans: speech.speech_spans.into(),
                meeting: *lock(&self.inner.meeting),
                samples: speech.samples.into(),
            };
            match self.inner.chunk_tx.try_send(chunk) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => {}
                Err(TrySendError::Full(_)) => bump(&stats.dropped_backpressure),
            }
        }
    }

    /// Stores every chunk capture has handed over. Returns how many were
    /// handed to the store (accepted or refused).
    #[allow(clippy::must_use_candidate)] // Callers often only want the side effect.
    pub fn persist_ready(&self) -> usize {
        let mut handled = 0;
        while let Some(chunk) = self.next_chunk(None) {
            self.persist(chunk);
            handled += 1;
        }
        handled
    }

    fn next_chunk(&self, wait: Option<Duration>) -> Option<AudioChunk16k> {
        let receiver = lock(&self.inner.chunk_rx);
        match wait {
            None => receiver.try_recv().ok(),
            Some(timeout) => receiver.recv_timeout(timeout).ok(),
        }
    }

    fn persist(&self, chunk: AudioChunk16k) {
        let parts = &self.inner.parts;
        let stats = &self.inner.stats;
        // A chunk cut before the gate closed is not written after it closed.
        if !parts.gate.admit_chunk(chunk.kind, chunk.meeting, chunk.duration_ms()) {
            bump(&stats.dropped_gated_chunks);
            return;
        }
        let id = match parts.store.persist(&chunk) {
            Ok(id) => id,
            Err(AudioError::Gated) => {
                bump(&stats.dropped_gated_chunks);
                return;
            }
            Err(_) => {
                bump(&stats.persist_failed);
                return;
            }
        };
        bump(&stats.persisted);
        let now = parts.clock.now_ms();
        if let Some(health) = lock(&self.inner.health).get_mut(&chunk.device) {
            health.last_chunk_persisted_at = Some(now);
        }
        self.emit(AudioEvent::ChunkPersisted {
            device: chunk.device,
            chunk: id,
            start_ts: chunk.start_ts,
            duration_ms: chunk.duration_ms(),
        });
        if let Some(evicted) = self.inner.queue.push(id, chunk) {
            self.defer(evicted);
        }
    }

    fn defer(&self, chunk: AudioChunkId) {
        if self.inner.parts.store.mark_transcribe_pending(chunk).is_ok() {
            bump(&self.inner.stats.marked_pending);
        } else {
            bump(&self.inner.stats.stt_failed);
        }
    }

    /// Transcribes the oldest queued chunk, or one `transcribe_pending` chunk
    /// when the queue is empty. Returns true when a transcript was stored.
    #[allow(clippy::must_use_candidate)] // Callers often only want the side effect.
    pub fn transcribe_next(&self) -> bool {
        self.step() == Step::Done
    }

    fn step(&self) -> Step {
        let store = &self.inner.parts.store;
        let (id, chunk, backfill, permit) = if let Some((id, chunk)) = self.inner.queue.pop() {
            let Some(permit) = self.permit(WorkClass::Stt) else {
                // Held back by the governor (or stopping): the audio is on
                // disk, so the chunk waits for the backfill.
                bump(&self.inner.stats.governor_deferred);
                self.defer(id);
                return Step::Failed;
            };
            (id, chunk, false, permit)
        } else {
            let governor = &self.inner.governor;
            if !governor.allows(WorkClass::Backfill) {
                return Step::Idle;
            }
            let Some(permit) = governor.try_acquire(WorkClass::Backfill, self.stt_cost()) else {
                return Step::Idle;
            };
            let id = match store.next_pending() {
                Ok(Some(id)) => id,
                Ok(None) => return Step::Idle,
                Err(_) => {
                    bump(&self.inner.stats.stt_failed);
                    return Step::Failed;
                }
            };
            let Ok(chunk) = store.load(id) else {
                bump(&self.inner.stats.stt_failed);
                return Step::Failed;
            };
            (id, chunk, true, permit)
        };
        if self.transcribe(id, &chunk, backfill, permit) {
            Step::Done
        } else {
            Step::Failed
        }
    }

    /// Cores an STT job takes: the engine's CPU threads.
    fn stt_cost(&self) -> Cost {
        Cost::cores(self.inner.parts.stt.cores())
    }

    /// Waits for a permit while `class` is allowed, re-checking every poll
    /// so a stop or a new governor decision is seen. `None` when the
    /// governor holds `class` back or the pipeline is stopping.
    fn permit(&self, class: WorkClass) -> Option<Permit> {
        let governor = &self.inner.governor;
        let poll = self.inner.parts.config.poll.max(Duration::from_millis(5));
        loop {
            if !governor.allows(class) || self.inner.stopping.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(permit) =
                governor.acquire_until(class, self.stt_cost(), Instant::now() + poll)
            {
                return Some(permit);
            }
        }
    }

    /// The engine to use now: the smallest installed model under thermal
    /// pressure (when there is one), else the main engine. The one not in
    /// use is unloaded when the choice changes back.
    fn engine(&self) -> &Arc<dyn SttEngine> {
        let inner = &self.inner;
        let smallest = inner.governor.decision().stt_model == SttModelChoice::Smallest;
        match (&inner.smallest_stt, smallest) {
            (Some(engine), true) => {
                inner.smallest_in_use.store(true, Ordering::Relaxed);
                bump(&inner.stats.smallest_model);
                engine
            }
            (Some(engine), false) => {
                if inner.smallest_in_use.swap(false, Ordering::Relaxed) {
                    engine.release();
                }
                &inner.parts.stt
            }
            (None, _) => &inner.parts.stt,
        }
    }

    /// Speech to text for one chunk: the cloud client for a chunk of an
    /// opted-in meeting (P2-14), else the local engine.
    fn run_stt(&self, id: AudioChunkId, chunk: &AudioChunk16k, deadline: Instant) -> SttRun {
        let options = &self.inner.parts.config.stt_options;
        if let Some(cloud) = self.cloud_for(id, chunk) {
            let result = cloud.transcribe(id, chunk, options, deadline);
            return SttRun {
                result,
                cloud: true,
                engine_name: cloud.name(),
                model_id: cloud.model_id(),
            };
        }
        let engine = Arc::clone(self.engine());
        let result = engine.transcribe(chunk, options, deadline);
        SttRun { result, cloud: false, engine_name: engine.name(), model_id: engine.model_id() }
    }

    /// A failed attempt: counted, and the chunk goes back to
    /// `transcribe_pending` (queued or claimed by the backfill, either way).
    /// After a cloud failure the local engine takes it; no cloud provider
    /// sees it again (P2-14).
    fn stt_failed(&self, id: AudioChunkId, cloud: bool, error: AudioError) {
        let stats = &self.inner.stats;
        if cloud {
            lock(&self.inner.cloud_failed).insert(id);
            bump(&stats.cloud_failed);
        }
        bump(&stats.stt_failed);
        if error == AudioError::Timeout {
            bump(&stats.stt_timeouts);
        }
        self.defer(id);
    }

    fn transcribe(
        &self,
        id: AudioChunkId,
        chunk: &AudioChunk16k,
        backfill: bool,
        permit: Permit,
    ) -> bool {
        let parts = &self.inner.parts;
        let stats = &self.inner.stats;
        let budget = Duration::from_millis(
            chunk.duration_ms().max(250) * u64::from(parts.config.stt_deadline_factor.max(1)),
        );
        let deadline = Instant::now() + budget;
        let SttRun { result, cloud, engine_name, model_id } = self.run_stt(id, chunk, deadline);
        // Diarization takes its own permit: give the cores back first.
        drop(permit);
        let segments = match result {
            Ok(segments) => segments,
            Err(error) => {
                self.stt_failed(id, cloud, error);
                return false;
            }
        };
        let (segments, dropped) = guard_segments(segments, &chunk.speech_spans);
        stats.dropped_low_confidence.fetch_add(dropped.low_confidence, Ordering::Relaxed);
        stats.dropped_stock_phrase.fetch_add(dropped.stock_phrase, Ordering::Relaxed);
        stats.dropped_non_speech.fetch_add(dropped.non_speech, Ordering::Relaxed);
        // No words, no speakers to name: diarization is skipped.
        let (turns, assignment) = self.speakers(chunk, !segments.is_empty());
        // Scrubbed before anything else sees the text: the dedupe tail and
        // the store only ever hold scrubbed text.
        let segments: Vec<ScrubbedSegment> = segments
            .into_iter()
            .filter_map(|segment| {
                let scrubbed =
                    aftersight_scrub::scrub_spoken(&segment.text, parts.config.scrub_level);
                let redaction_count = scrubbed.redaction_count();
                let text = scrubbed.text.trim().to_owned();
                let found = speaker_for(&turns, segment.start_ms, segment.end_ms);
                let speaker = found.and_then(|(local, _)| assignment.local.get(&local).copied());
                let is_self = match speaker {
                    Some(index) => assignment.speakers[index].is_self,
                    None => chunk.kind == DeviceKind::Mic,
                };
                (!text.is_empty()).then(|| ScrubbedSegment {
                    start_ts: chunk.start_ts.saturating_add(ms(segment.start_ms)),
                    end_ts: chunk.start_ts.saturating_add(ms(segment.end_ms)),
                    text,
                    redaction_count,
                    avg_logprob: segment.avg_logprob,
                    no_speech_prob: segment.no_speech_prob,
                    speaker,
                    speaker_confidence: speaker.and(found.map(|(_, share)| share)),
                    kind: chunk.kind,
                    is_self,
                })
            })
            .collect();
        let segments = {
            let tails = lock(&self.inner.tails);
            match tails.get(&chunk.device) {
                Some(tail) => {
                    let (kept, removed) = dedupe_overlap(tail, chunk.start_ts, segments);
                    stats.deduped_words.fetch_add(removed as u64, Ordering::Relaxed);
                    kept
                }
                None => segments,
            }
        };
        let count = u32::try_from(segments.len()).unwrap_or(u32::MAX);
        let transcript = ChunkTranscript {
            chunk: id,
            segments,
            speakers: assignment.speakers,
            engine: engine_name,
            model_id,
        };
        if parts.store.store_transcript(&transcript).is_err() {
            if cloud {
                // Sent once already: not sent again.
                lock(&self.inner.cloud_failed).insert(id);
            }
            bump(&stats.stt_failed);
            self.defer(id);
            return false;
        }
        if cloud {
            bump(&stats.cloud_transcribed);
        } else {
            lock(&self.inner.cloud_failed).remove(&id);
        }
        {
            let mut tails = lock(&self.inner.tails);
            let newer =
                tails.get(&chunk.device).is_none_or(|tail| tail.chunk_end_ts <= chunk.end_ts());
            if newer {
                tails.insert(chunk.device, OverlapTail::of(chunk.end_ts(), &transcript.segments));
            }
        }
        bump(&stats.transcribed);
        if backfill {
            bump(&stats.backfilled);
        }
        self.emit(AudioEvent::ChunkTranscribed {
            device: chunk.device,
            chunk: id,
            segments: count,
            backfill,
        });
        true
    }

    /// Diarizes a chunk (when it has words) and matches its speakers across
    /// chunks. Diarization has its own deadline, from when STT finished; if
    /// it fails or runs out of time the transcript is stored without speakers.
    fn speakers(&self, chunk: &AudioChunk16k, has_words: bool) -> (Vec<Turn>, Assignment) {
        let parts = &self.inner.parts;
        let stats = &self.inner.stats;
        let budget = Duration::from_millis(
            chunk.duration_ms().max(250) * u64::from(parts.config.diarize_deadline_factor.max(1)),
        );
        let turns = match parts
            .diarizer
            .as_ref()
            .filter(|_| has_words)
            .map(|diarizer| self.diarize_on_pool(diarizer, chunk, Instant::now() + budget))
        {
            Some(Ok(turns)) => turns,
            Some(Err(error)) => {
                bump(&stats.diarize_failed);
                if error == AudioError::Timeout {
                    bump(&stats.diarize_timeouts);
                }
                Vec::new()
            }
            None => Vec::new(),
        };
        let assignment =
            self.inner.tracker.assign(chunk.kind, chunk.meeting, &turns, Instant::now(), || {
                parts.store.remembered_speakers().unwrap_or_default()
            });
        (turns, assignment)
    }

    /// Diarizes on the governor's diarization pool under a diarization
    /// permit, waiting at most until `deadline`. A permit not granted in time
    /// is a timeout (the transcript is stored without speakers).
    fn diarize_on_pool(
        &self,
        diarizer: &Arc<dyn Diarizer>,
        chunk: &AudioChunk16k,
        deadline: Instant,
    ) -> Result<Vec<Turn>, AudioError> {
        let (tx, rx) = sync_channel(1);
        let governor = Arc::clone(&self.inner.governor);
        let diarizer = Arc::clone(diarizer);
        let chunk = chunk.clone();
        let job = self.inner.governor.spawn_on(MlPool::Diarize, move || {
            let result = match governor.acquire_until(WorkClass::Diarize, Cost::ONE, deadline) {
                Some(permit) => {
                    let result = diarizer.diarize(&chunk, deadline);
                    drop(permit);
                    result
                }
                None => Err(AudioError::Timeout),
            };
            let _ = tx.send(result);
        });
        if job.is_err() {
            return Err(AudioError::Stopped);
        }
        // The diarizer honours its deadline; the grace covers the hand-off.
        let wait = deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(250);
        rx.recv_timeout(wait).unwrap_or(Err(AudioError::Timeout))
    }

    /// Runs capture and persist on their own threads, and STT on the
    /// governor's STT pool, until the returned [`Workers`] is dropped.
    ///
    /// # Errors
    ///
    /// [`AudioError::Stopped`] when a thread cannot be spawned.
    pub fn spawn_workers(&self) -> Result<Workers, AudioError> {
        self.inner.stopping.store(false, Ordering::SeqCst);
        // Voiceprints a previous run did not get to delete (it stopped
        // mid-meeting, or crashed); all of them when remembering is off.
        let forget_all = !self.inner.tracker.remembers();
        if self.inner.parts.store.forget_speaker_embeddings(forget_all).is_err() {
            bump(&self.inner.stats.speaker_cleanup_failed);
        }
        let poll = self.inner.parts.config.poll;
        let retry = self.inner.parts.config.backfill_retry;
        let mut threads = Vec::new();

        let capture = self.clone();
        threads.push(spawn("aftersight-audio-capture", move || {
            while !capture.inner.stopping.load(Ordering::SeqCst) {
                capture.pump();
                std::thread::sleep(poll);
            }
        })?);
        let persist = self.clone();
        threads.push(spawn("aftersight-audio-persist", move || {
            while !persist.inner.stopping.load(Ordering::SeqCst) {
                if let Some(chunk) = persist.next_chunk(Some(poll)) {
                    persist.persist(chunk);
                }
            }
            persist.persist_ready();
        })?);
        let stt = self.clone();
        let job = self
            .inner
            .governor
            .spawn_on(MlPool::Stt, move || stt.stt_worker(poll, retry))
            .map_err(|_| AudioError::Stopped)?;
        Ok(Workers { inner: Arc::clone(&self.inner), threads, jobs: vec![job] })
    }

    /// The STT worker, on the governor's STT pool: transcribes until the
    /// pipeline stops, then unloads the models (audio is off), so they are
    /// in memory only while audio is enabled.
    fn stt_worker(&self, poll: Duration, retry: Duration) {
        let stt = self;
        // Load now, so the first chunk does not wait. A failure is retried on
        // the first chunk.
        let _ = stt.inner.parts.stt.warm();
        if let Some(diarizer) = &stt.inner.parts.diarizer {
            let _ = diarizer.warm();
        }
        {
            while !stt.inner.stopping.load(Ordering::SeqCst) {
                match stt.step() {
                    Step::Done => {}
                    // Nothing queued or pending: wait for the next chunk, and
                    // let the engine unload a model left unused too long.
                    Step::Idle => {
                        stt.idle_tick(Instant::now());
                        stt.inner.queue.wait(poll);
                    }
                    // A failure (often a timeout under load): new chunks still
                    // go first; the backfill is retried after `retry`.
                    Step::Failed => {
                        let started = Instant::now();
                        while started.elapsed() < retry
                            && stt.inner.queue.is_empty()
                            && !stt.inner.stopping.load(Ordering::SeqCst)
                        {
                            stt.inner.queue.wait(poll);
                        }
                    }
                }
            }
        }
        stt.inner.parts.stt.release();
        if let Some(engine) = &stt.inner.smallest_stt {
            engine.release();
        }
        if let Some(diarizer) = &stt.inner.parts.diarizer {
            diarizer.release();
        }
        stt.end_scopes(stt.inner.tracker.end_all());
    }

    /// Nothing to transcribe: models may unload, and since no chunk waits,
    /// every chunk of an ended meeting has been tracked, so its speaker scope
    /// ends (as does the ambient one after its idle limit).
    pub(crate) fn idle_tick(&self, now: Instant) {
        self.inner.parts.stt.idle(now);
        if let Some(engine) = &self.inner.smallest_stt {
            engine.idle(now);
        }
        if let Some(diarizer) = &self.inner.parts.diarizer {
            diarizer.idle(now);
        }
        let current = *lock(&self.inner.meeting);
        self.end_scopes(self.inner.tracker.end_stale(current, now));
    }

    /// Deletes the voiceprints of ended scopes that are not remembered. A
    /// failure is retried at the next start ([`Self::spawn_workers`]).
    fn end_scopes(&self, scopes: Vec<i64>) {
        for scope in scopes {
            if self.inner.parts.store.end_speaker_scope(scope).is_err() {
                bump(&self.inner.stats.speaker_cleanup_failed);
            }
        }
    }

    /// Devices started now.
    #[must_use]
    pub fn devices(&self) -> Vec<(AudioDeviceId, DeviceKind)> {
        lock(&self.inner.devices)
            .values()
            .map(|capture| (capture.info.uid_hash, capture.info.kind))
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Done,
    Idle,
    Failed,
}

fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>, AudioError> {
    std::thread::Builder::new().name(name.to_owned()).spawn(work).map_err(|_| AudioError::Stopped)
}

fn ms(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The local speaker whose turns overlap `start..end` the most, and the share
/// of the span they cover.
fn speaker_for(turns: &[Turn], start: u64, end: u64) -> Option<(u32, f32)> {
    let mut overlap: Vec<(u32, u64)> = Vec::new();
    for turn in turns {
        let shared = end.min(turn.end_ms).saturating_sub(start.max(turn.start_ms));
        if shared == 0 {
            continue;
        }
        match overlap.iter_mut().find(|(speaker, _)| *speaker == turn.local_speaker) {
            Some(entry) => entry.1 += shared,
            None => overlap.push((turn.local_speaker, shared)),
        }
    }
    overlap.into_iter().max_by_key(|&(speaker, shared)| (shared, std::cmp::Reverse(speaker))).map(
        |(speaker, shared)| {
            #[allow(clippy::cast_precision_loss)] // At most 30 000 ms.
            let share = shared as f32 / end.saturating_sub(start).max(1) as f32;
            (speaker, share.clamp(0.0, 1.0))
        },
    )
}
