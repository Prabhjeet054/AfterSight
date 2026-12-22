//! Mock implementations of every trait, for tests in this crate and in the
//! daemon. Deterministic; no device, model, or disk.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use aftersight_core::AudioChunkId;

use crate::error::AudioError;
use crate::ring::RingProducer;
use crate::traits::{AudioSource, AudioStore, AudioSystemState, Diarizer, SttEngine, Vad};
use crate::types::{
    AudioChunk16k, AudioDeviceId, AudioDeviceInfo, ChunkTranscript, DeviceKind, SttOptions,
    TranscriptSegment, Turn, VadDecision, SPEAKER_EMBEDDING_DIM,
};
use crate::wav::Wav;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Source
// ---------------------------------------------------------------------------

/// A scriptable source. Tests call [`MockAudioSource::deliver`] (or the WAV
/// and silence helpers) to play the part of the OS callback: samples go into
/// the started device's ring in callback-sized blocks.
pub struct MockAudioSource {
    devices: Mutex<Vec<AudioDeviceInfo>>,
    producers: Mutex<HashMap<AudioDeviceId, RingProducer>>,
    fail_start: AtomicBool,
    deny_start: AtomicBool,
}

impl MockAudioSource {
    /// A source listing `devices`.
    #[must_use]
    pub fn new(devices: Vec<AudioDeviceInfo>) -> Self {
        Self {
            devices: Mutex::new(devices),
            producers: Mutex::new(HashMap::new()),
            fail_start: AtomicBool::new(false),
            deny_start: AtomicBool::new(false),
        }
    }

    /// Replaces the device list (a device was plugged in or unplugged). A
    /// started device that is no longer listed keeps its producer until
    /// `stop`, like a real stream that went quiet.
    pub fn set_devices(&self, devices: Vec<AudioDeviceInfo>) {
        *lock(&self.devices) = devices;
    }

    /// A device description for tests.
    #[must_use]
    pub fn device(uid: &str, kind: DeviceKind, sample_rate: u32, channels: u16) -> AudioDeviceInfo {
        AudioDeviceInfo {
            uid_hash: AudioDeviceId::from_uid(uid),
            kind,
            name: uid.to_owned(),
            sample_rate,
            channels,
        }
    }

    /// Makes the next `start` fail.
    pub fn fail_next_start(&self) {
        self.fail_start.store(true, Ordering::SeqCst);
    }

    /// Makes the next `start` fail as an OS privacy denial would
    /// ([`AudioError::PermissionDenied`]).
    pub fn deny_next_start(&self) {
        self.deny_start.store(true, Ordering::SeqCst);
    }

    /// True while `device` is started.
    #[must_use]
    pub fn is_started(&self, device: &AudioDeviceId) -> bool {
        lock(&self.producers).contains_key(device)
    }

    /// Pushes interleaved samples into `device`'s ring, `callback_frames`
    /// frames per push (like an OS callback). Returns the pushes made, or 0
    /// when the device is not started.
    pub fn deliver(
        &self,
        device: &AudioDeviceId,
        interleaved: &[f32],
        callback_frames: usize,
    ) -> usize {
        let mut producers = lock(&self.producers);
        let Some(producer) = producers.get_mut(device) else { return 0 };
        let block = callback_frames.max(1) * usize::from(producer.channels());
        let mut pushes = 0;
        for chunk in interleaved.chunks(block) {
            producer.push(chunk);
            pushes += 1;
        }
        pushes
    }

    /// Pushes `ms` of all-zero audio (silence is still a buffer).
    pub fn deliver_silence(
        &self,
        device: &AudioDeviceId,
        ms: u64,
        callback_frames: usize,
    ) -> usize {
        let Some(info) = lock(&self.devices).iter().find(|info| &info.uid_hash == device).cloned()
        else {
            return 0;
        };
        let frames = usize::try_from(u64::from(info.sample_rate) * ms / 1_000).unwrap_or(0);
        let zeros = vec![0.0; frames * usize::from(info.channels)];
        self.deliver(device, &zeros, callback_frames)
    }

    /// Pushes a WAV file's samples. The WAV's format must match the device's.
    ///
    /// # Errors
    ///
    /// [`AudioError::Format`] for a bad file or a format mismatch.
    pub fn deliver_wav(
        &self,
        device: &AudioDeviceId,
        wav_bytes: &[u8],
        callback_frames: usize,
    ) -> Result<usize, AudioError> {
        let wav = Wav::parse(wav_bytes)?;
        let info = lock(&self.devices)
            .iter()
            .find(|info| &info.uid_hash == device)
            .cloned()
            .ok_or(AudioError::Device("no such device"))?;
        if wav.sample_rate != info.sample_rate || wav.channels != info.channels {
            return Err(AudioError::Format("the WAV format does not match the device"));
        }
        Ok(self.deliver(device, &wav.samples, callback_frames))
    }
}

impl AudioSource for MockAudioSource {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        lock(&self.devices).clone()
    }

    fn start(
        &self,
        device: &AudioDeviceId,
        sink: RingProducer,
        _deadline: Instant,
    ) -> Result<(), AudioError> {
        if self.deny_start.swap(false, Ordering::SeqCst) {
            return Err(AudioError::PermissionDenied);
        }
        if self.fail_start.swap(false, Ordering::SeqCst) {
            return Err(AudioError::Device("the mock device refused to start"));
        }
        if !lock(&self.devices).iter().any(|info| &info.uid_hash == device) {
            return Err(AudioError::Device("no such device"));
        }
        lock(&self.producers).insert(*device, sink);
        Ok(())
    }

    fn stop(&self, device: &AudioDeviceId, _deadline: Instant) -> Result<(), AudioError> {
        lock(&self.producers).remove(device);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// VAD
// ---------------------------------------------------------------------------

/// Deterministic VAD: a frame is speech when its RMS is above `threshold`.
/// `hangover` extra frames stay speech after the energy drops.
#[derive(Debug, Clone)]
pub struct EnergyVad {
    /// RMS above which a frame is speech.
    pub threshold: f32,
    /// Frames that stay speech after the last loud one.
    pub hangover: u32,
    remaining: u32,
}

impl Default for EnergyVad {
    fn default() -> Self {
        Self { threshold: 0.02, hangover: 0, remaining: 0 }
    }
}

impl Vad for EnergyVad {
    fn process(&mut self, frame: &[f32]) -> VadDecision {
        #[allow(clippy::cast_precision_loss)]
        let mean = frame.iter().map(|v| v * v).sum::<f32>() / frame.len().max(1) as f32;
        if mean.sqrt() > self.threshold {
            self.remaining = self.hangover;
            VadDecision::Speech
        } else if self.remaining > 0 {
            self.remaining -= 1;
            VadDecision::Speech
        } else {
            VadDecision::Silence
        }
    }
}

// ---------------------------------------------------------------------------
// STT
// ---------------------------------------------------------------------------

/// Canned speech to text: one segment per chunk with the next text in the
/// list. Can be slowed down or held to test the queue and the backfill.
pub struct CannedStt {
    texts: Vec<String>,
    delay: Mutex<Duration>,
    held: Mutex<bool>,
    released: Condvar,
    calls: AtomicU64,
    timeouts: AtomicU64,
}

impl CannedStt {
    /// Returns `texts` in turn.
    #[must_use]
    pub fn new(texts: &[&str]) -> Self {
        Self {
            texts: texts.iter().map(|text| (*text).to_owned()).collect(),
            delay: Mutex::new(Duration::ZERO),
            held: Mutex::new(false),
            released: Condvar::new(),
            calls: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
        }
    }

    /// The next `count` calls return `Timeout` at once.
    pub fn time_out_next(&self, count: u64) {
        self.timeouts.store(count, Ordering::SeqCst);
    }

    /// Each call takes `delay`. A delay past the deadline returns `Timeout`.
    pub fn set_delay(&self, delay: Duration) {
        *lock(&self.delay) = delay;
    }

    /// Calls block until [`CannedStt::release`] (or their deadline).
    pub fn hold(&self) {
        *lock(&self.held) = true;
    }

    /// Lets held calls run.
    pub fn release(&self) {
        *lock(&self.held) = false;
        self.released.notify_all();
    }

    /// Calls so far.
    #[must_use]
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }
}

impl SttEngine for CannedStt {
    fn transcribe(
        &self,
        chunk: &AudioChunk16k,
        _options: &SttOptions,
        deadline: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if self
            .timeouts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
            .is_ok()
        {
            return Err(AudioError::Timeout);
        }
        {
            let mut held = lock(&self.held);
            while *held {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(AudioError::Timeout);
                }
                held = self
                    .released
                    .wait_timeout(held, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
        // Sliced so `set_delay(Duration::ZERO)` ends a call that is already
        // waiting. The planned wait still cannot run past `deadline`.
        let planned = *lock(&self.delay);
        let left = deadline.saturating_duration_since(Instant::now());
        let timed_out = planned > left;
        let limit = Instant::now() + if timed_out { left } else { planned };
        while Instant::now() < limit {
            if lock(&self.delay).is_zero() {
                break;
            }
            let slice =
                limit.saturating_duration_since(Instant::now()).min(Duration::from_millis(50));
            if slice.is_zero() {
                break;
            }
            std::thread::sleep(slice);
        }
        if timed_out && !lock(&self.delay).is_zero() {
            return Err(AudioError::Timeout);
        }
        let text = if self.texts.is_empty() {
            String::new()
        } else {
            self.texts[usize::try_from(call).unwrap_or(0) % self.texts.len()].clone()
        };
        Ok(vec![TranscriptSegment {
            start_ms: 0,
            end_ms: chunk.duration_ms(),
            text,
            avg_logprob: -0.2,
            no_speech_prob: 0.01,
        }])
    }

    fn model_id(&self) -> String {
        "canned-stt".to_owned()
    }
}

// ---------------------------------------------------------------------------
// Diarizer
// ---------------------------------------------------------------------------

/// Canned diarizer: splits each chunk in `speakers` equal turns, speaker 0,
/// 1, ... Speaker `n`'s embedding is the unit vector along axis `n`.
pub struct CannedDiarizer {
    speakers: u32,
    fail: AtomicBool,
    delay: Mutex<Duration>,
}

impl CannedDiarizer {
    /// `speakers` turns per chunk (at least 1).
    #[must_use]
    pub fn new(speakers: u32) -> Self {
        Self {
            speakers: speakers.max(1),
            fail: AtomicBool::new(false),
            delay: Mutex::new(Duration::ZERO),
        }
    }

    /// Each call takes `delay`. One that would end past its deadline gives up
    /// at once with a timeout, as a real engine checking its deadline would.
    pub fn set_delay(&self, delay: Duration) {
        *self.delay.lock().unwrap_or_else(PoisonError::into_inner) = delay;
    }

    /// Makes every call fail (the transcript is then stored without speakers).
    pub fn set_failing(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
    }
}

impl Diarizer for CannedDiarizer {
    fn diarize(&self, chunk: &AudioChunk16k, deadline: Instant) -> Result<Vec<Turn>, AudioError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(AudioError::Engine("the mock diarizer failed"));
        }
        let delay = *self.delay.lock().unwrap_or_else(PoisonError::into_inner);
        if Instant::now() + delay >= deadline {
            return Err(AudioError::Timeout);
        }
        std::thread::sleep(delay);
        let length = chunk.duration_ms();
        let step = length / u64::from(self.speakers);
        Ok((0..self.speakers)
            .map(|speaker| {
                let start = step * u64::from(speaker);
                let end = if speaker + 1 == self.speakers { length } else { start + step };
                let mut embedding = Box::new([0.0; SPEAKER_EMBEDDING_DIM]);
                embedding[speaker as usize % SPEAKER_EMBEDDING_DIM] = 1.0;
                Turn { start_ms: start, end_ms: end, local_speaker: speaker, embedding }
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// System state
// ---------------------------------------------------------------------------

/// Settable system state. Everything starts false.
#[derive(Default)]
pub struct MockSystemState {
    paused: AtomicBool,
    locked: AtomicBool,
    mic_in_use: AtomicBool,
}

impl MockSystemState {
    /// Sets paused.
    pub fn set_paused(&self, value: bool) {
        self.paused.store(value, Ordering::SeqCst);
    }

    /// Sets screen locked.
    pub fn set_locked(&self, value: bool) {
        self.locked.store(value, Ordering::SeqCst);
    }

    /// Sets "another app uses the mic".
    pub fn set_mic_in_use(&self, value: bool) {
        self.mic_in_use.store(value, Ordering::SeqCst);
    }
}

impl AudioSystemState for MockSystemState {
    fn mic_in_use_by_others(&self) -> bool {
        self.mic_in_use.load(Ordering::SeqCst)
    }

    fn is_screen_locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StoreState {
    next_id: i64,
    chunks: BTreeMap<AudioChunkId, AudioChunk16k>,
    pending: BTreeSet<AudioChunkId>,
    transcripts: BTreeMap<AudioChunkId, ChunkTranscript>,
}

/// In-memory store. Keeps chunks so the backfill can load them.
#[derive(Default)]
pub struct MockAudioStore {
    state: Mutex<StoreState>,
    fail_persist: AtomicBool,
}

impl MockAudioStore {
    /// Makes `persist` fail until cleared.
    pub fn set_failing(&self, fail: bool) {
        self.fail_persist.store(fail, Ordering::SeqCst);
    }

    /// Stored chunks, by id.
    #[must_use]
    pub fn chunks(&self) -> Vec<(AudioChunkId, AudioChunk16k)> {
        lock(&self.state).chunks.iter().map(|(id, chunk)| (*id, chunk.clone())).collect()
    }

    /// Chunks marked `transcribe_pending`.
    #[must_use]
    pub fn pending(&self) -> Vec<AudioChunkId> {
        lock(&self.state).pending.iter().copied().collect()
    }

    /// Stored transcripts, by chunk id.
    #[must_use]
    pub fn transcripts(&self) -> Vec<ChunkTranscript> {
        lock(&self.state).transcripts.values().cloned().collect()
    }
}

impl AudioStore for MockAudioStore {
    fn persist(&self, chunk: &AudioChunk16k) -> Result<AudioChunkId, AudioError> {
        if self.fail_persist.load(Ordering::SeqCst) {
            return Err(AudioError::Store("the mock store refused the chunk"));
        }
        let mut state = lock(&self.state);
        state.next_id += 1;
        let id = AudioChunkId::from_raw(state.next_id);
        state.chunks.insert(id, chunk.clone());
        Ok(id)
    }

    fn mark_transcribe_pending(&self, chunk: AudioChunkId) -> Result<(), AudioError> {
        let mut state = lock(&self.state);
        if !state.chunks.contains_key(&chunk) {
            return Err(AudioError::Store("no such chunk"));
        }
        state.pending.insert(chunk);
        Ok(())
    }

    fn next_pending(&self) -> Result<Option<AudioChunkId>, AudioError> {
        Ok(lock(&self.state).pending.first().copied())
    }

    fn load(&self, chunk: AudioChunkId) -> Result<AudioChunk16k, AudioError> {
        lock(&self.state).chunks.get(&chunk).cloned().ok_or(AudioError::Store("no such chunk"))
    }

    fn store_transcript(&self, transcript: &ChunkTranscript) -> Result<(), AudioError> {
        let mut state = lock(&self.state);
        state.pending.remove(&transcript.chunk);
        state.transcripts.insert(transcript.chunk, transcript.clone());
        Ok(())
    }
}
