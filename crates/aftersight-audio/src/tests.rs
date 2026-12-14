//! Pipeline tests with mocks only: a scripted 48 kHz stereo source, the
//! energy VAD, canned STT and diarization, and the in-memory store.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_lossless,
    clippy::cast_sign_loss
)] // Test arithmetic on small, known values.

use std::sync::Arc;
use std::time::Duration;

use aftersight_core::TestClock;

use crate::mock::{
    CannedDiarizer, CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState,
};
use crate::{
    AudioDeviceInfo, AudioEvent, AudioParts, AudioPipeline, AudioStore, DeviceChange, DeviceKind,
    DeviceState, PipelineConfig, VadFactory, MAX_CHUNK_MS,
};

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// 10 ms OS callbacks.
const CALLBACK_FRAMES: usize = 480;
const SECRET: &str = "AKIAIOSFODNN7EXAMPLE";
const WORDS: &str = "the quarterly numbers look fine";

/// `(speech, ms)` runs as 48 kHz stereo: speech is a 0.3 amplitude square
/// wave, silence is exact zeros.
fn script(runs: &[(bool, u64)]) -> Vec<f32> {
    let mut out = Vec::new();
    for &(speech, ms) in runs {
        let frames = RATE as u64 * ms / 1_000;
        for i in 0..frames {
            let value = if speech {
                if i % 96 < 48 {
                    0.3
                } else {
                    -0.3
                }
            } else {
                0.0
            };
            out.push(value);
            out.push(value);
        }
    }
    out
}

struct Rig {
    source: Arc<MockAudioSource>,
    stt: Arc<CannedStt>,
    diarizer: Arc<CannedDiarizer>,
    system: Arc<MockSystemState>,
    store: Arc<MockAudioStore>,
    clock: Arc<TestClock>,
    pipeline: AudioPipeline,
    device: AudioDeviceInfo,
}

const START_TS: i64 = 1_700_000_000_000;

fn rig_with(config: PipelineConfig) -> Rig {
    let device =
        MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, RATE, CHANNELS);
    let source = Arc::new(MockAudioSource::new(vec![device.clone()]));
    let stt = Arc::new(CannedStt::new(&[&format!("{WORDS} and the key is {SECRET}")]));
    let diarizer = Arc::new(CannedDiarizer::new(2));
    let system = Arc::new(MockSystemState::default());
    let store = Arc::new(MockAudioStore::default());
    let clock = Arc::new(TestClock::new(START_TS));
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source: source.clone(),
        vad,
        stt: stt.clone(),
        diarizer: Some(diarizer.clone()),
        gate: crate::AudioGate::always(system.clone()),
        store: store.clone(),
        clock: clock.clone(),
        config,
    });
    pipeline.start_device(&device).expect("start");
    Rig { source, stt, diarizer, system, store, clock, pipeline, device }
}

fn rig() -> Rig {
    rig_with(PipelineConfig::default())
}

impl Rig {
    /// Plays `audio` as 10 ms callbacks, pumping and persisting every 100 ms
    /// of audio while the clock follows.
    fn play(&self, audio: &[f32]) {
        let block = (RATE as usize / 10) * usize::from(CHANNELS);
        for piece in audio.chunks(block) {
            self.source.deliver(&self.device.uid_hash, piece, CALLBACK_FRAMES);
            self.clock.advance(100);
            self.pipeline.pump();
            self.pipeline.persist_ready();
        }
    }

    fn transcribe_all(&self) -> usize {
        let mut done = 0;
        while self.pipeline.transcribe_next() {
            done += 1;
        }
        done
    }

    /// `(start, end)` of stored chunks, in ms from the device start.
    fn spans(&self) -> Vec<(i64, i64)> {
        self.store
            .chunks()
            .iter()
            .map(|(_, chunk)| (chunk.start_ts - START_TS, chunk.end_ts() - START_TS))
            .collect()
    }

    fn counts(&self) -> (u64, u64, u64) {
        let stats = self.pipeline.stats();
        let persisted = stats.persisted.load(std::sync::atomic::Ordering::SeqCst);
        let transcribed = stats.transcribed.load(std::sync::atomic::Ordering::SeqCst);
        let waiting = self.pipeline.queued() as u64 + self.store.pending().len() as u64;
        (persisted, transcribed, waiting)
    }
}

fn near(actual: i64, expected: i64) -> bool {
    (actual - expected).abs() <= 100
}

#[test]
fn scripted_speech_becomes_chunks_at_the_expected_times() {
    let rig = rig();
    rig.play(&script(&[
        (false, 3_000),
        (true, 4_000),
        (false, 2_000),
        (true, 40_000),
        (false, 3_000),
        (false, 20_000),
    ]));
    let spans = rig.spans();
    assert_eq!(spans.len(), 3, "{spans:?}");
    // 500 ms before the onset, 500 ms after the end.
    assert!(near(spans[0].0, 2_500) && near(spans[0].1, 7_500), "{spans:?}");
    // 40 s of speech: cut at 30 s, the next chunk overlaps by 500 ms.
    assert!(near(spans[1].0, 8_500), "{spans:?}");
    for &(start, end) in &spans {
        assert!(end - start <= MAX_CHUNK_MS as i64, "{spans:?}");
        assert!(end - start >= 1_000, "{spans:?}");
    }
    assert_eq!(spans[2].0, spans[1].1 - 500, "{spans:?}");
    assert!(near(spans[2].1, 49_500), "{spans:?}");
    // The 23 s of trailing silence made nothing.
    assert!(spans[2].1 < 50_000);
}

#[test]
fn transcripts_are_scrubbed_and_assigned_speakers() {
    let rig = rig();
    rig.play(&script(&[(false, 1_000), (true, 3_000), (false, 2_000)]));
    assert_eq!(rig.transcribe_all(), 1);
    let transcripts = rig.store.transcripts();
    assert_eq!(transcripts.len(), 1);
    let segment = &transcripts[0].segments[0];
    assert!(segment.text.starts_with(WORDS), "{segment:?}");
    assert!(!segment.text.contains(SECRET));
    assert!(segment.text.contains("[REDACTED:"));
    assert_eq!(segment.redaction_count, 1);
    assert_eq!(segment.speaker, Some(0));
    assert_eq!(transcripts[0].speakers.len(), 2);
    // Two voices at the mic: the device prior does not guess which is the user.
    assert!(transcripts[0].speakers.iter().all(|speaker| !speaker.is_self));
    assert!(!segment.is_self);
    let printed = format!("{transcripts:?}");
    assert!(!printed.contains("embedding"), "{printed}");
    // Segment times are wall-clock, inside the chunk.
    let (_, chunk) = &rig.store.chunks()[0];
    assert_eq!(segment.start_ts, chunk.start_ts);
    assert_eq!(segment.end_ts, chunk.end_ts());
}

#[test]
fn events_never_carry_transcript_text() {
    let rig = rig();
    let mut events = rig.pipeline.subscribe();
    let mut runs = Vec::new();
    for _ in 0..20 {
        runs.push((true, 1_500));
        runs.push((false, 1_000));
    }
    rig.play(&script(&runs));
    rig.transcribe_all();
    let mut seen = 0;
    while let Ok(event) = events.try_recv() {
        seen += 1;
        let printed = format!("{event:?}");
        for word in ["quarterly", "numbers", SECRET, "REDACTED"] {
            assert!(!printed.contains(word), "{printed}");
        }
    }
    // 20 persisted + 20 transcribed, at least.
    assert!(seen >= 40, "{seen}");
}

#[test]
fn a_full_stt_queue_defers_the_oldest_and_the_backfill_catches_up() {
    let rig = rig_with(PipelineConfig { stt_queue: 4, ..PipelineConfig::default() });
    let mut runs = Vec::new();
    for _ in 0..10 {
        runs.push((true, 2_000));
        runs.push((false, 1_000));
    }
    // STT is stuck: nothing is transcribed while all ten chunks arrive.
    rig.play(&script(&runs));
    let (persisted, transcribed, waiting) = rig.counts();
    assert_eq!((persisted, transcribed), (10, 0));
    assert_eq!(rig.pipeline.queued(), 4);
    assert_eq!(rig.store.pending().len(), 6, "the six oldest are transcribe_pending");
    assert_eq!(persisted, transcribed + waiting);

    // STT catches up: the queue first, then the backfill, oldest first.
    let mut backfill_order = Vec::new();
    let mut events = rig.pipeline.subscribe();
    while rig.pipeline.transcribe_next() {
        let (persisted, transcribed, waiting) = rig.counts();
        assert_eq!(persisted, transcribed + waiting, "persisted == transcribed + pending");
        if let Ok(AudioEvent::ChunkTranscribed { chunk, backfill: true, .. }) = events.try_recv() {
            backfill_order.push(chunk);
        }
    }
    assert_eq!(rig.counts(), (10, 10, 0));
    assert_eq!(rig.store.transcripts().len(), 10);
    let mut sorted = backfill_order.clone();
    sorted.sort();
    assert_eq!(backfill_order.len(), 6);
    assert_eq!(backfill_order, sorted, "the backfill takes the oldest first");
}

#[test]
fn an_stt_timeout_leaves_the_chunk_pending_for_the_backfill() {
    let rig = rig();
    rig.play(&script(&[(true, 2_000), (false, 1_000), (true, 2_000), (false, 1_000)]));
    rig.stt.time_out_next(1);
    assert!(!rig.pipeline.transcribe_next(), "the first chunk timed out");
    assert_eq!(rig.store.pending().len(), 1);
    assert_eq!(rig.counts(), (2, 0, 2));
    assert_eq!(rig.transcribe_all(), 2);
    assert_eq!(rig.counts(), (2, 2, 0));
}

#[test]
fn silence_is_healthy_and_no_buffers_for_ten_seconds_is_a_stall() {
    let rig = rig();
    let id = rig.device.uid_hash;
    let mut events = rig.pipeline.subscribe();
    // Two minutes of all-zero buffers.
    rig.play(&script(&[(false, 120_000)]));
    let health = rig.pipeline.health(&id).unwrap();
    assert_eq!(health.state, DeviceState::Healthy);
    assert_eq!(health.last_buffer_at, Some(START_TS + 120_000));
    assert!(rig.store.chunks().is_empty(), "silence is not stored");

    // Then nothing at all.
    for _ in 0..99 {
        rig.clock.advance(100);
        rig.pipeline.pump();
    }
    assert_eq!(
        rig.pipeline.health(&id).unwrap().state,
        DeviceState::Healthy,
        "9.9 s is not a stall"
    );
    rig.clock.advance(100);
    rig.pipeline.pump();
    assert_eq!(rig.pipeline.health(&id).unwrap().state, DeviceState::Stalled);
    let stalls: Vec<AudioEvent> = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|event| matches!(event, AudioEvent::DeviceStalled { .. }))
        .collect();
    assert_eq!(stalls, [AudioEvent::DeviceStalled { device: id }]);

    // Buffers return.
    rig.play(&script(&[(false, 100)]));
    assert_eq!(rig.pipeline.health(&id).unwrap().state, DeviceState::Healthy);
    assert!(std::iter::from_fn(|| events.try_recv().ok())
        .any(|event| event
            == AudioEvent::DeviceChanged { device: id, change: DeviceChange::Recovered }));
}

#[test]
fn an_overrun_is_counted_reported_and_never_blocks_the_source() {
    let rig = rig();
    let id = rig.device.uid_hash;
    let mut events = rig.pipeline.subscribe();
    // 12 s delivered while the pipeline is not draining: the ring holds 10 s.
    let pushes = rig.source.deliver(&id, &script(&[(true, 12_000)]), CALLBACK_FRAMES);
    assert_eq!(pushes, 1_200, "every callback returned");
    rig.pipeline.pump();
    let lost = 2 * u64::from(RATE) * u64::from(CHANNELS);
    assert_eq!(rig.pipeline.health(&id).unwrap().overruns, lost);
    assert!(std::iter::from_fn(|| events.try_recv().ok())
        .any(|event| event == AudioEvent::Overrun { device: id, samples: lost }));
}

#[test]
fn audio_heard_while_paused_or_locked_is_never_stored() {
    let rig = rig();
    rig.system.set_paused(true);
    rig.play(&script(&[(true, 5_000), (false, 1_000)]));
    rig.system.set_paused(false);
    rig.system.set_locked(true);
    rig.play(&script(&[(true, 5_000), (false, 1_000)]));
    assert_eq!(rig.store.chunks().len(), 0);
    assert!(
        rig.pipeline.stats().dropped_gated_samples.load(std::sync::atomic::Ordering::SeqCst) > 0
    );

    rig.system.set_locked(false);
    rig.play(&script(&[(true, 2_000), (false, 1_000)]));
    let spans = rig.spans();
    assert_eq!(spans.len(), 1);
    // Times stay true across the discarded stretch, and the chunk has no
    // pre-roll: the half second before the onset was heard while locked.
    assert!(near(spans[0].0, 12_000), "{spans:?}");
    assert!(near(spans[0].1, 14_500), "{spans:?}");
}

#[test]
fn stopping_a_device_keeps_the_speech_it_already_delivered() {
    let rig = rig();
    rig.play(&script(&[(false, 1_000), (true, 3_000)]));
    assert!(rig.store.chunks().is_empty(), "the chunk is still open");
    rig.pipeline.stop_device(&rig.device.uid_hash).unwrap();
    rig.pipeline.persist_ready();
    assert_eq!(rig.store.chunks().len(), 1);
    assert!(!rig.source.is_started(&rig.device.uid_hash));
    assert_eq!(rig.pipeline.health(&rig.device.uid_hash).unwrap().state, DeviceState::Stopped);
}

#[test]
fn a_store_failure_is_counted_and_nothing_is_queued() {
    let rig = rig();
    rig.store.set_failing(true);
    rig.play(&script(&[(true, 2_000), (false, 1_000)]));
    let stats = rig.pipeline.stats();
    assert_eq!(stats.persist_failed.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(rig.pipeline.queued(), 0);
}

#[test]
fn a_diarizer_failure_still_stores_the_transcript() {
    let rig = rig();
    rig.diarizer.set_failing(true);
    rig.play(&script(&[(true, 2_000), (false, 1_000)]));
    assert_eq!(rig.transcribe_all(), 1);
    let transcript = &rig.store.transcripts()[0];
    assert_eq!(transcript.speakers.len(), 0);
    assert_eq!(transcript.segments[0].speaker, None);
    assert_eq!(transcript.segments[0].speaker_confidence, None);
    assert!(transcript.segments[0].is_self, "a mic segment defaults to the user");
}

#[test]
fn a_diarizer_timeout_still_stores_the_transcript_with_the_speaker_unknown() {
    let rig = rig();
    // Far past the 2x-chunk diarization deadline.
    rig.diarizer.set_delay(Duration::from_mins(10));
    rig.play(&script(&[(true, 2_000), (false, 1_000)]));
    assert_eq!(rig.transcribe_all(), 1);
    let transcript = &rig.store.transcripts()[0];
    assert_eq!(transcript.speakers.len(), 0);
    assert_eq!(transcript.segments[0].speaker, None);
    let stats = rig.pipeline.stats();
    assert_eq!(stats.diarize_timeouts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(stats.stt_failed.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn worker_threads_capture_persist_and_transcribe_without_help() {
    let rig =
        rig_with(PipelineConfig { poll: Duration::from_millis(5), ..PipelineConfig::default() });
    let workers = rig.pipeline.spawn_workers().unwrap();
    let audio = script(&[(false, 500), (true, 2_000), (false, 1_500)]);
    let block = (RATE as usize / 10) * usize::from(CHANNELS);
    for piece in audio.chunks(block) {
        rig.source.deliver(&rig.device.uid_hash, piece, CALLBACK_FRAMES);
        std::thread::sleep(Duration::from_millis(2));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while rig.store.transcripts().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(workers);
    assert_eq!(rig.store.transcripts().len(), 1);
    assert_eq!(rig.store.next_pending().unwrap(), None);
}

#[test]
fn the_callback_path_uses_no_lock_allocation_or_logging() {
    // Code inspection of the producer: the module imports no lock or logging
    // type, and `push` contains nothing that allocates or locks.
    let source = include_str!("ring.rs");
    let code = source.split("#[cfg(test)]").next().unwrap();
    for banned in
        ["Mutex", "RwLock", "Condvar", "parking_lot", "tracing", "log::", "println", "eprintln"]
    {
        assert!(!code.contains(banned), "ring.rs mentions {banned}");
    }
    let push = code.split("pub fn push").nth(1).unwrap().split("\n    }\n").next().unwrap();
    for banned in [
        "Vec",
        "vec!",
        "Box",
        "String",
        "format!",
        "to_vec",
        "collect",
        "clone",
        "lock(",
        "sleep",
        "Instant",
        "SystemTime",
    ] {
        assert!(!push.contains(banned), "push mentions {banned}");
    }
}

#[test]
fn device_ids_are_hashes_of_the_os_uid() {
    let id = crate::AudioDeviceId::from_uid("BuiltInMicrophoneDevice");
    assert_eq!(id.to_hex().len(), 64);
    assert_ne!(id, crate::AudioDeviceId::from_uid("BuiltInSpeakerDevice"));
    assert!(!format!("{id:?}").contains("BuiltIn"));
}
