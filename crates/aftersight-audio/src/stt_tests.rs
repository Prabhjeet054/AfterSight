//! Speech-to-text tests: the hallucination guards, overlap dedupe, spoken
//! secrets, timeouts, the model lifecycle hooks, and engine selection. Mocks
//! and fake model files only; the real engines are covered by the ignored
//! tests in `tests/stt.rs` and by `evals/stt`.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)] // Test arithmetic on small, known values.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_config::{AudioSettings, SttEngine as SttChoice};
use aftersight_core::{HealthReason, TestClock};

use crate::mock::{EnergyVad, MockAudioSource, MockAudioStore, MockSystemState};
use crate::stt_guard::{dedupe_overlap, guard_segments, judge, GuardDrop, OverlapTail};
use crate::types::{ScrubbedSegment, TranscriptSegment};
use aftersight_core::ThermalLevel;
use aftersight_governor::{FixedInputs, Governor, GovernorConfig, GovernorSources, PowerSnapshot};

use crate::{
    select_stt, AudioChunk16k, AudioError, AudioParts, AudioPipeline, DeviceKind, EngineConfigs,
    PipelineConfig, SttEngine, SttFallback, SttOptions, VadFactory, PARAKEET_MODEL,
};

// ---- Guards ----

fn segment(start_ms: u64, end_ms: u64, text: &str) -> TranscriptSegment {
    TranscriptSegment {
        start_ms,
        end_ms,
        text: text.to_owned(),
        avg_logprob: -0.3,
        no_speech_prob: 0.1,
    }
}

#[test]
fn low_confidence_needs_both_a_high_no_speech_probability_and_a_low_logprob() {
    let speech = [(0, 5_000)];
    let mut both = segment(0, 2_000, "the numbers look fine");
    both.no_speech_prob = 0.7;
    both.avg_logprob = -1.2;
    assert_eq!(judge(&both, &speech), Some(GuardDrop::LowConfidence));
    let mut only_no_speech = both.clone();
    only_no_speech.avg_logprob = -0.5;
    assert_eq!(judge(&only_no_speech, &speech), None);
    let mut only_logprob = both.clone();
    only_logprob.no_speech_prob = 0.5;
    assert_eq!(judge(&only_logprob, &speech), None);
    // At the thresholds exactly: kept (strictly greater, strictly less).
    let mut edge = both;
    edge.no_speech_prob = 0.6;
    edge.avg_logprob = -1.0;
    assert_eq!(judge(&edge, &speech), None);
}

#[test]
fn stock_phrases_are_dropped_only_over_little_speech() {
    for text in [
        "Thank you for watching!",
        "Thanks for watching.",
        "Subtitles by the Amara.org community",
        "Please subscribe to my channel",
        "Thank you.",
        "you",
    ] {
        // 250 ms of speech inside the segment: under 300 ms.
        assert_eq!(
            judge(&segment(1_000, 3_000, text), &[(0, 1_100), (2_900, 3_050)]),
            Some(GuardDrop::StockPhrase),
            "{text}"
        );
        assert_eq!(
            judge(&segment(1_000, 3_000, text), &[]),
            Some(GuardDrop::StockPhrase),
            "{text}"
        );
        // Said for real, over speech: kept.
        assert_eq!(judge(&segment(1_000, 3_000, text), &[(900, 2_000)]), None, "{text}");
    }
    // Ordinary words with little VAD speech are not judged by this rule.
    assert_eq!(judge(&segment(0, 1_000, "the deploy is done"), &[]), None);
    assert_eq!(judge(&segment(0, 1_000, "thank you for the update"), &[]), None);
}

#[test]
fn annotations_and_music_symbols_are_not_speech() {
    for text in ["[BLANK_AUDIO]", "(upbeat music)", "*sighs*", "♪ ♪", "...", "  "] {
        assert_eq!(
            judge(&segment(0, 1_000, text), &[(0, 1_000)]),
            Some(GuardDrop::NonSpeech),
            "{text:?}"
        );
    }
    assert_eq!(judge(&segment(0, 1_000, "[laughs] that works"), &[(0, 1_000)]), None);
    let (kept, counts) = guard_segments(
        vec![
            segment(0, 900, "[BLANK_AUDIO]"),
            segment(900, 2_000, "ship it"),
            segment(2_000, 3_000, "Thanks for watching!"),
        ],
        &[(800, 2_100)],
    );
    assert_eq!(kept.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(), ["ship it"]);
    assert_eq!((counts.non_speech, counts.stock_phrase, counts.low_confidence), (1, 1, 0));
}

// ---- Overlap dedupe ----

fn scrubbed(start_ts: i64, end_ts: i64, text: &str) -> ScrubbedSegment {
    ScrubbedSegment {
        start_ts,
        end_ts,
        text: text.to_owned(),
        redaction_count: 0,
        avg_logprob: -0.2,
        no_speech_prob: 0.0,
        speaker: None,
        speaker_confidence: None,
        kind: DeviceKind::Mic,
        is_self: true,
    }
}

const T: i64 = 1_700_000_000_000;

#[test]
fn words_repeated_across_a_cut_are_stored_once() {
    // Chunk 1 ends at T+30 000; chunk 2 starts 500 ms earlier.
    let tail = OverlapTail::of(
        T + 30_000,
        &[scrubbed(T + 25_000, T + 30_000, "we will ship the release on Friday")],
    );
    let next = vec![
        scrubbed(T + 29_500, T + 31_500, "on Friday, after the review."),
        scrubbed(T + 31_500, T + 33_000, "Then we tell the customer."),
    ];
    let (kept, removed) = dedupe_overlap(&tail, T + 29_500, next);
    assert_eq!(removed, 2);
    assert_eq!(kept[0].text, "after the review.");
    assert_eq!(kept[1].text, "Then we tell the customer.");
}

#[test]
fn a_repeat_is_found_past_a_word_the_cut_clipped() {
    // The cut clipped "beta" in chunk 1, heard as "base"; chunk 2 hears it whole.
    let tail = OverlapTail::of(
        T + 30_000,
        &[scrubbed(T + 26_000, T + 30_000, "then we read the feedback from the base.")],
    );
    let next = vec![scrubbed(T + 29_500, T + 33_000, "from the beta testers, then we wrote")];
    let (kept, removed) = dedupe_overlap(&tail, T + 29_500, next);
    assert_eq!(removed, 2);
    assert_eq!(kept[0].text, "beta testers, then we wrote");
    // Past a clipped word, one shared word is not enough.
    let next = vec![scrubbed(T + 29_500, T + 33_000, "the beta testers wrote back")];
    let (kept, removed) = dedupe_overlap(&tail, T + 29_500, next.clone());
    assert_eq!((kept, removed), (next, 0));
}

#[test]
fn a_segment_wholly_inside_the_overlap_that_repeats_the_tail_is_dropped() {
    let tail =
        OverlapTail::of(T + 30_000, &[scrubbed(T + 27_000, T + 30_000, "and that is the plan")]);
    let next = vec![
        scrubbed(T + 29_500, T + 30_200, "the plan."),
        scrubbed(T + 30_200, T + 32_000, "Questions?"),
    ];
    let (kept, removed) = dedupe_overlap(&tail, T + 29_500, next);
    assert_eq!(removed, 2);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].text, "Questions?");
    // A fuzzy repeat (one word differs) inside the overlap also goes.
    let next = vec![scrubbed(T + 29_500, T + 30_400, "that's the plan")];
    let (kept, _) = dedupe_overlap(&tail, T + 29_500, next);
    assert!(kept.is_empty(), "{kept:?}");
}

#[test]
fn dedupe_leaves_chunks_that_do_not_overlap_or_do_not_repeat_alone() {
    let tail =
        OverlapTail::of(T + 30_000, &[scrubbed(T + 27_000, T + 30_000, "see you on Friday")]);
    // A new chunk after a gap: nothing to dedupe even if the words repeat.
    let after_gap = vec![scrubbed(T + 32_000, T + 34_000, "on Friday then")];
    assert_eq!(dedupe_overlap(&tail, T + 32_000, after_gap.clone()), (after_gap, 0));
    // Overlapping, but different words.
    let different = vec![scrubbed(T + 29_500, T + 31_000, "Great, thanks everyone")];
    assert_eq!(dedupe_overlap(&tail, T + 29_500, different.clone()), (different, 0));
    // One shared word that is not the whole segment is not enough.
    let one = vec![scrubbed(T + 29_500, T + 31_000, "Friday works for everyone else too")];
    assert_eq!(dedupe_overlap(&tail, T + 29_500, one.clone()), (one, 0));
    // Only leading segments are looked at.
    let later = vec![
        scrubbed(T + 29_500, T + 31_000, "Okay great"),
        scrubbed(T + 31_000, T + 32_000, "see you on Friday"),
    ];
    assert_eq!(dedupe_overlap(&tail, T + 29_500, later.clone()), (later, 0));
}

#[test]
fn the_tail_never_prints_its_words() {
    let tail = OverlapTail::of(T, &[scrubbed(T - 1_000, T, "private words here")]);
    assert!(!format!("{tail:?}").contains("private"));
}

// ---- Pipeline ----

type Script =
    dyn Fn(&AudioChunk16k, u64) -> Result<Vec<TranscriptSegment>, AudioError> + Send + Sync;

/// An engine that returns scripted segments and records lifecycle calls.
struct ScriptStt {
    script: Box<Script>,
    calls: AtomicU64,
    warms: AtomicU64,
    idles: AtomicU64,
    releases: AtomicU64,
}

impl ScriptStt {
    fn new(
        script: impl Fn(&AudioChunk16k, u64) -> Result<Vec<TranscriptSegment>, AudioError>
            + Send
            + Sync
            + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            script: Box::new(script),
            calls: AtomicU64::new(0),
            warms: AtomicU64::new(0),
            idles: AtomicU64::new(0),
            releases: AtomicU64::new(0),
        })
    }
}

impl SttEngine for ScriptStt {
    fn transcribe(
        &self,
        chunk: &AudioChunk16k,
        _: &SttOptions,
        _: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        (self.script)(chunk, call)
    }
    fn warm(&self) -> Result<(), AudioError> {
        self.warms.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn idle(&self, _: Instant) {
        self.idles.fetch_add(1, Ordering::SeqCst);
    }
    fn release(&self) {
        self.releases.fetch_add(1, Ordering::SeqCst);
    }
    fn name(&self) -> &'static str {
        "whisper"
    }
    fn model_id(&self) -> String {
        "whisper-small".to_owned()
    }
}

const RATE: u32 = 48_000;

/// `(speech, ms)` runs as 48 kHz stereo square wave or silence.
fn script(runs: &[(bool, u64)]) -> Vec<f32> {
    let mut out = Vec::new();
    for &(speech, ms) in runs {
        for index in 0..u64::from(RATE) * ms / 1_000 {
            let value = if speech {
                if index % 96 < 48 {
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
    store: Arc<MockAudioStore>,
    clock: Arc<TestClock>,
    pipeline: AudioPipeline,
    device: crate::AudioDeviceInfo,
}

fn make_rig(stt: Arc<dyn SttEngine>, config: PipelineConfig) -> Rig {
    make_governed_rig(stt, config, Governor::standalone(), None, None)
}

fn make_governed_rig(
    stt: Arc<dyn SttEngine>,
    config: PipelineConfig,
    governor: Arc<Governor>,
    smallest: Option<Arc<dyn SttEngine>>,
    diarizer: Option<Arc<dyn crate::Diarizer>>,
) -> Rig {
    let device = MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, RATE, 2);
    let source = Arc::new(MockAudioSource::new(vec![device.clone()]));
    let store = Arc::new(MockAudioStore::default());
    let clock = Arc::new(TestClock::new(T));
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let parts = AudioParts {
        source: source.clone(),
        vad,
        stt,
        diarizer,
        gate: crate::AudioGate::always(Arc::new(MockSystemState::default())),
        store: store.clone(),
        clock: clock.clone(),
        config,
    };
    let pipeline = AudioPipeline::governed(parts, governor, smallest);
    pipeline.start_device(&device).expect("start");
    Rig { source, store, clock, pipeline, device }
}

impl Rig {
    fn play(&self, audio: &[f32]) {
        for piece in audio.chunks((RATE as usize / 10) * 2) {
            self.source.deliver(&self.device.uid_hash, piece, 480);
            self.clock.advance(100);
            self.pipeline.pump();
            self.pipeline.persist_ready();
        }
        self.pipeline.stop_device(&self.device.uid_hash).expect("stop");
        self.pipeline.persist_ready();
    }

    fn transcribe_all(&self) -> usize {
        let mut done = 0;
        while self.pipeline.transcribe_next() {
            done += 1;
        }
        done
    }

    fn stored_texts(&self) -> Vec<String> {
        self.store
            .transcripts()
            .iter()
            .flat_map(|t| t.segments.iter().map(|s| s.text.clone()).collect::<Vec<_>>())
            .collect()
    }

    fn stat(&self, pick: impl Fn(&crate::AudioStats) -> &AtomicU64) -> u64 {
        pick(self.pipeline.stats()).load(Ordering::SeqCst)
    }
}

#[test]
fn silence_hallucinations_never_reach_the_store() {
    // The engine "hears" stock phrases over the silence around a short utterance.
    let stt = ScriptStt::new(|chunk, _| {
        let end = chunk.duration_ms();
        Ok(vec![
            segment(0, 400, "Thank you for watching."),
            segment(500, end.saturating_sub(600).max(600), "the build is green"),
            segment(end.saturating_sub(450), end, "Subtitles by the Amara.org community"),
            segment(end.saturating_sub(450), end, "[BLANK_AUDIO]"),
        ])
    });
    let rig = make_rig(stt, PipelineConfig::default());
    rig.play(&script(&[(false, 2_000), (true, 2_000), (false, 3_000)]));
    assert_eq!(rig.transcribe_all(), 1);
    assert_eq!(rig.stored_texts(), ["the build is green"]);
    assert_eq!(rig.stat(|s| &s.dropped_stock_phrase), 2);
    assert_eq!(rig.stat(|s| &s.dropped_non_speech), 1);
}

#[test]
fn a_sentence_across_the_30_second_cut_is_stored_once() {
    // 40 s of speech: two chunks sharing 500 ms. Each transcript says the
    // words in the overlap ("over the line").
    let stt = ScriptStt::new(|chunk, call| {
        let end = chunk.duration_ms();
        Ok(match call {
            0 => vec![
                segment(0, end - 4_000, "first part of the talk"),
                segment(end - 4_000, end, "and we pushed it over the line"),
            ],
            _ => vec![segment(0, 900, "over the line, finally."), segment(900, end, "Next topic.")],
        })
    });
    let rig = make_rig(stt, PipelineConfig::default());
    rig.play(&script(&[(false, 1_000), (true, 40_000), (false, 3_000)]));
    assert_eq!(rig.store.chunks().len(), 2);
    assert_eq!(rig.transcribe_all(), 2);
    let all = rig.stored_texts().join(" ");
    assert_eq!(all.matches("over the line").count(), 1, "{all}");
    assert!(all.contains("finally."), "{all}");
    assert_eq!(rig.stat(|s| &s.deduped_words), 3);
}

#[test]
fn spoken_secrets_are_scrubbed_before_the_store_sees_them() {
    let stt = ScriptStt::new(|chunk, _| {
        Ok(vec![
            segment(0, 1_500, "my card number is four one one one, one one one one, one one one one, one one one one"),
            segment(1_500, chunk.duration_ms(), "the verification code is 4 8 2 9 1 3"),
        ])
    });
    let rig = make_rig(stt, PipelineConfig::default());
    rig.play(&script(&[(false, 1_000), (true, 3_000), (false, 2_000)]));
    assert_eq!(rig.transcribe_all(), 1);
    let transcript = &rig.store.transcripts()[0];
    assert_eq!(transcript.segments[0].text, "my card number is [REDACTED:CREDITCARD]");
    assert_eq!(transcript.segments[1].text, "the verification code is [REDACTED:OTPCODE]");
    assert_eq!(transcript.segments.iter().map(|s| s.redaction_count).sum::<usize>(), 2);
    let stored = format!("{:?}", rig.store.transcripts()) + &rig.stored_texts().join(" ");
    for digits in ["4111", "482913", "four one one one", "4 8 2 9"] {
        assert!(!stored.contains(digits), "{digits}");
    }
    assert_eq!((transcript.engine, transcript.model_id.as_str()), ("whisper", "whisper-small"));
}

#[test]
fn a_timeout_is_counted_and_the_chunk_waits_for_the_backfill() {
    let stt = ScriptStt::new(|chunk, call| {
        if call == 0 {
            Err(AudioError::Timeout)
        } else {
            Ok(vec![segment(0, chunk.duration_ms(), "late but here")])
        }
    });
    let rig = make_rig(stt.clone(), PipelineConfig::default());
    rig.play(&script(&[(false, 1_000), (true, 2_000), (false, 2_000)]));
    assert!(!rig.pipeline.transcribe_next());
    assert_eq!(rig.stat(|s| &s.stt_timeouts), 1);
    assert_eq!(rig.stat(|s| &s.stt_failed), 1);
    assert_eq!(rig.store.pending().len(), 1, "left transcribe_pending");
    // The backfill picks it up.
    assert!(rig.pipeline.transcribe_next());
    assert_eq!(rig.stat(|s| &s.backfilled), 1);
    assert_eq!(rig.store.pending(), Vec::new());
    // An engine error is a failure, not a timeout.
    let failing = ScriptStt::new(|_, _| Err(AudioError::Engine("boom")));
    let second = make_rig(failing, PipelineConfig::default());
    second.play(&script(&[(false, 1_000), (true, 2_000), (false, 2_000)]));
    assert!(!second.pipeline.transcribe_next());
    assert_eq!((second.stat(|s| &s.stt_failed), second.stat(|s| &s.stt_timeouts)), (1, 0));
}

/// An engine that checks the deadline it is given.
struct DeadlineCheck(Arc<Mutex<Vec<(u64, Duration)>>>);

impl SttEngine for DeadlineCheck {
    fn transcribe(
        &self,
        chunk: &AudioChunk16k,
        _: &SttOptions,
        deadline: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError> {
        let left = deadline.saturating_duration_since(Instant::now());
        self.0.lock().expect("lock").push((chunk.duration_ms(), left));
        Ok(Vec::new())
    }
}

#[test]
fn the_deadline_is_four_times_the_chunk_length() {
    let budgets = Arc::new(Mutex::new(Vec::new()));
    let rig = make_rig(Arc::new(DeadlineCheck(Arc::clone(&budgets))), PipelineConfig::default());
    rig.play(&script(&[(false, 1_000), (true, 2_000), (false, 2_000)]));
    assert_eq!(rig.transcribe_all(), 1);
    let budgets = budgets.lock().expect("lock");
    let (duration_ms, left) = budgets[0];
    let four = Duration::from_millis(duration_ms * 4);
    assert!(
        left <= four && left + Duration::from_millis(250) >= four,
        "{left:?} for a {duration_ms} ms chunk"
    );
}

#[test]
fn the_governor_stt_pool_warms_the_model_unloads_it_when_idle_and_releases_it_at_stop() {
    let threads = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&threads);
    let stt = ScriptStt::new(move |chunk, _| {
        let name = std::thread::current().name().unwrap_or("").to_owned();
        seen.lock().expect("lock").push(name);
        Ok(vec![segment(0, chunk.duration_ms(), "hello there")])
    });
    let config = PipelineConfig { poll: Duration::from_millis(5), ..PipelineConfig::default() };
    let rig = make_rig(stt.clone(), config);
    let workers = rig.pipeline.spawn_workers().expect("workers");
    for piece in
        script(&[(false, 500), (true, 2_000), (false, 2_000)]).chunks((RATE as usize / 10) * 2)
    {
        rig.source.deliver(&rig.device.uid_hash, piece, 480);
        std::thread::sleep(Duration::from_millis(2));
    }
    let started = Instant::now();
    while rig.store.transcripts().is_empty() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(rig.store.transcripts().len(), 1);
    // Idle workers offer the engine its idle check.
    let started = Instant::now();
    while stt.idles.load(Ordering::SeqCst) == 0 && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(stt.idles.load(Ordering::SeqCst) > 0);
    assert_eq!(stt.warms.load(Ordering::SeqCst), 1, "the pool's one thread warms the model");
    assert_eq!(stt.releases.load(Ordering::SeqCst), 0);
    assert_eq!(*threads.lock().expect("lock"), ["aftersight-ml-stt"]);
    drop(workers);
    assert_eq!(stt.releases.load(Ordering::SeqCst), 1, "stopping releases the model");
}

// ---- Governor ----

/// The smallest installed model, as the governor's thermal fallback.
struct SmallStt {
    calls: AtomicU64,
    releases: AtomicU64,
}

impl SttEngine for SmallStt {
    fn transcribe(
        &self,
        chunk: &AudioChunk16k,
        _: &SttOptions,
        _: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![segment(0, chunk.duration_ms(), "small model words")])
    }
    fn release(&self) {
        self.releases.fetch_add(1, Ordering::SeqCst);
    }
    fn model_id(&self) -> String {
        "whisper-base.en".to_owned()
    }
}

/// Records the thread each diarization runs on.
struct ThreadDiarizer {
    inner: crate::mock::CannedDiarizer,
    threads: Mutex<Vec<String>>,
}

impl crate::Diarizer for ThreadDiarizer {
    fn diarize(
        &self,
        chunk: &AudioChunk16k,
        deadline: Instant,
    ) -> Result<Vec<crate::Turn>, AudioError> {
        let name = std::thread::current().name().unwrap_or("").to_owned();
        self.threads.lock().expect("lock").push(name);
        self.inner.diarize(chunk, deadline)
    }
}

fn governor_on(inputs: &Arc<FixedInputs>) -> Arc<Governor> {
    let governor = Governor::new(
        GovernorConfig::default(),
        GovernorSources::fixed(inputs),
        Arc::new(aftersight_core::Metrics::new()),
    );
    governor.poll_now();
    governor
}

fn speech() -> Vec<f32> {
    script(&[(false, 500), (true, 2_000), (false, 2_000)])
}

fn hello() -> Arc<ScriptStt> {
    ScriptStt::new(|chunk, _| Ok(vec![segment(0, chunk.duration_ms(), "hello there")]))
}

#[test]
fn on_low_battery_live_chunks_wait_as_pending_outside_meetings_and_backfill_on_power() {
    let inputs = Arc::new(FixedInputs::new());
    inputs.set_power(PowerSnapshot::battery(10));
    let governor = governor_on(&inputs);
    let stt = hello();
    let rig = make_governed_rig(
        stt.clone(),
        PipelineConfig::default(),
        Arc::clone(&governor),
        None,
        None,
    );

    rig.play(&speech());
    assert!(!rig.pipeline.transcribe_next(), "held back, not transcribed");
    assert_eq!(stt.calls.load(Ordering::SeqCst), 0);
    assert_eq!(rig.store.pending().len(), 1, "the chunk waits as transcribe_pending");
    assert_eq!(rig.stat(|s| &s.governor_deferred), 1);
    assert!(!rig.pipeline.transcribe_next(), "no backfill on a low battery");

    // In a meeting, STT continues.
    rig.pipeline.set_meeting(Some(aftersight_core::MeetingId::from_raw(1)));
    rig.pipeline.start_device(&rig.device).expect("restart");
    rig.play(&speech());
    assert!(rig.pipeline.transcribe_next());
    assert_eq!(rig.store.transcripts().len(), 1);
    assert_eq!(rig.store.pending().len(), 1, "the backfill still waits");

    // On mains power the backfill runs.
    inputs.set_power(PowerSnapshot::ac());
    governor.poll_now();
    assert!(rig.pipeline.transcribe_next());
    assert_eq!(rig.store.transcripts().len(), 2);
    assert_eq!(rig.store.pending().len(), 0);
}

#[test]
fn thermal_pressure_transcribes_with_the_smallest_model_and_unloads_it_after() {
    let inputs = Arc::new(FixedInputs::new());
    inputs.set_thermal(ThermalLevel::Serious);
    let governor = governor_on(&inputs);
    let small = Arc::new(SmallStt { calls: AtomicU64::new(0), releases: AtomicU64::new(0) });
    let stt = hello();
    let rig = make_governed_rig(
        stt.clone(),
        PipelineConfig::default(),
        Arc::clone(&governor),
        Some(small.clone()),
        None,
    );
    rig.play(&speech());
    assert!(rig.pipeline.transcribe_next(), "STT itself continues while hot");
    assert_eq!(small.calls.load(Ordering::SeqCst), 1);
    assert_eq!(stt.calls.load(Ordering::SeqCst), 0);
    assert_eq!(rig.store.transcripts()[0].model_id, "whisper-base.en");
    assert_eq!(rig.stat(|s| &s.smallest_model), 1);

    // Cool for a minute: the preferred model is back and the small one is
    // unloaded.
    inputs.set_thermal(ThermalLevel::Nominal);
    let start = Instant::now();
    governor.poll_at(start, true);
    governor.poll_at(start + Duration::from_secs(61), true);
    rig.pipeline.start_device(&rig.device).expect("restart");
    rig.play(&speech());
    assert!(rig.pipeline.transcribe_next());
    assert_eq!(stt.calls.load(Ordering::SeqCst), 1);
    assert_eq!(rig.store.transcripts()[1].model_id, "whisper-small");
    assert_eq!(small.releases.load(Ordering::SeqCst), 1);
}

#[test]
fn diarization_runs_on_the_governor_diarize_pool() {
    let governor = governor_on(&Arc::new(FixedInputs::new()));
    let diarizer = Arc::new(ThreadDiarizer {
        inner: crate::mock::CannedDiarizer::new(2),
        threads: Mutex::new(Vec::new()),
    });
    let rig = make_governed_rig(
        hello(),
        PipelineConfig::default(),
        governor,
        None,
        Some(diarizer.clone()),
    );
    rig.play(&speech());
    assert!(rig.pipeline.transcribe_next());
    assert_eq!(*diarizer.threads.lock().expect("lock"), ["aftersight-ml-diarize"]);
    assert_eq!(rig.store.transcripts()[0].speakers.len(), 2);
}

#[test]
fn engine_threads_are_capped_at_max_ml_cores() {
    let mut configs = EngineConfigs::default();
    configs.whisper.threads = 8;
    configs.parakeet.threads = 8;
    let capped = configs.capped(2);
    assert_eq!((capped.whisper.threads, capped.parakeet.threads), (2, 2));
    let mut one = EngineConfigs::default();
    one.whisper.threads = 1;
    assert_eq!(one.capped(4).whisper.threads, 1);
}

// ---- Engine selection ----

mod selection {
    use std::path::Path;

    use aftersight_models::{
        CancellationToken, InstallReason, Manifest, ModelId, ModelStore, NoProgress,
    };
    use aftersight_models_testkit::{
        sign_test_manifest, test_manifest_key, FileRoute, Route, TestHost,
    };
    use sha2::{Digest, Sha256};

    use super::*;

    fn file(name: &str, bytes: &[u8]) -> (String, String, Vec<u8>) {
        (
            name.to_owned(),
            format!("https://huggingface.co/aftersight-test/stt/resolve/0/{name}"),
            bytes.to_vec(),
        )
    }

    fn entry(id: &str, files: &[(String, String, Vec<u8>)], licence: &str) -> serde_json::Value {
        let digest = |bytes: &[u8]| hex(&Sha256::digest(bytes));
        let (_, url, bytes) = &files[0];
        let extra: Vec<_> = files[1..]
            .iter()
            .map(|(name, url, bytes)| serde_json::json!({ "name": name, "url": url, "sha256": digest(bytes), "size_bytes": bytes.len() }))
            .collect();
        let mut value = serde_json::json!({
            "id": id, "kind": "stt", "version": "1", "url": url, "sha256": digest(bytes),
            "size_bytes": bytes.len(), "licence": licence, "min_ram_mb": 100, "notes": "test model",
        });
        if !extra.is_empty() {
            value["files"] = serde_json::Value::Array(extra);
        }
        value
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().fold(String::new(), |mut out, byte| {
            use std::fmt::Write;
            let _ = write!(out, "{byte:02x}");
            out
        })
    }

    struct Models {
        store: ModelStore,
        _host: TestHost,
        _runtime: tokio::runtime::Runtime,
    }

    fn whisper_files() -> Vec<(String, String, Vec<u8>)> {
        let mut ggml = b"lmgg".to_vec();
        ggml.extend_from_slice(&[0; 60]);
        vec![file("ggml-small.bin", &ggml)]
    }

    fn parakeet_files() -> Vec<(String, String, Vec<u8>)> {
        let onnx = [
            0x08, 0x07, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ];
        vec![
            file("encoder.int8.onnx", &onnx),
            file("decoder.int8.onnx", &onnx),
            file("joiner.int8.onnx", &onnx),
            file("tokens.txt", b"<unk> 0\n<blk> 1\n"),
        ]
    }

    /// A store whose manifest lists whisper-small and Parakeet, with the
    /// models in `install` installed.
    fn models(dir: &Path, install: &[&str]) -> Models {
        let whisper = whisper_files();
        let parakeet = parakeet_files();
        let json = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "models": [entry("whisper-small", &whisper, "MIT"), entry(PARAKEET_MODEL, &parakeet, "CC-BY-4.0")],
        }))
        .expect("json");
        let manifest = Manifest::verify(&json, &sign_test_manifest(&json), &test_manifest_key())
            .expect("manifest");
        let runtime =
            tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        let host = runtime.block_on(TestHost::start());
        for (_, url, bytes) in whisper.iter().chain(&parakeet) {
            host.route(url, Route::File(FileRoute::new(bytes.clone())));
        }
        let store = ModelStore::with_transport(
            dir,
            manifest,
            Arc::new(TestClock::new(T)),
            host.transport(),
        )
        .expect("store")
        .with_disk_probe(Arc::new(|_: &Path| Ok(u64::MAX)));
        for id in install {
            let id = ModelId::parse(id).expect("id");
            runtime
                .block_on(store.download(
                    &id,
                    InstallReason::UserAction,
                    &NoProgress,
                    &CancellationToken::new(),
                ))
                .expect("install");
        }
        Models { store, _host: host, _runtime: runtime }
    }

    fn select(
        models: &Models,
        settings: &AudioSettings,
    ) -> Result<crate::SttSelection, AudioError> {
        let open = |id: &str| {
            let id = ModelId::parse(id).ok_or(aftersight_models::ModelError::NotInManifest)?;
            models.store.open(&id)
        };
        select_stt(settings, &open, &EngineConfigs::default())
    }

    fn parakeet_settings() -> AudioSettings {
        AudioSettings { stt_engine: SttChoice::Parakeet, ..AudioSettings::default() }
    }

    #[test]
    fn whisper_small_is_the_default_engine() {
        let dir = tempfile::tempdir().expect("dir");
        let models = models(dir.path(), &["whisper-small"]);
        let chosen = select(&models, &AudioSettings::default()).expect("engine");
        assert_eq!(
            (chosen.engine.name(), chosen.engine.model_id().as_str()),
            ("whisper", "whisper-small")
        );
        assert_eq!(chosen.fallback, None);
        assert_eq!(chosen.health_reasons(), Vec::new());
    }

    #[test]
    fn parakeet_runs_when_chosen_and_installed() {
        let dir = tempfile::tempdir().expect("dir");
        let models = models(dir.path(), &["whisper-small", PARAKEET_MODEL]);
        let chosen = select(&models, &parakeet_settings()).expect("engine");
        assert_eq!(
            (chosen.engine.name(), chosen.engine.model_id().as_str()),
            ("parakeet", PARAKEET_MODEL)
        );
        assert_eq!(chosen.fallback, None);
    }

    #[test]
    fn a_missing_parakeet_model_falls_back_to_whisper_with_a_reason() {
        let dir = tempfile::tempdir().expect("dir");
        let models = models(dir.path(), &["whisper-small"]);
        let chosen = select(&models, &parakeet_settings()).expect("engine");
        assert_eq!(chosen.engine.name(), "whisper");
        assert_eq!(chosen.fallback, Some(SttFallback::ParakeetNotInstalled));
        assert_eq!(chosen.health_reasons(), [HealthReason::SttFallback]);
        assert_eq!(SttFallback::ParakeetNotInstalled.as_str(), "parakeet_not_installed");
    }

    #[test]
    fn a_tampered_parakeet_model_falls_back_to_whisper_with_a_reason() {
        let dir = tempfile::tempdir().expect("dir");
        let models = models(dir.path(), &["whisper-small", PARAKEET_MODEL]);
        let tokens = models.store.open(&ModelId::parse(PARAKEET_MODEL).expect("id")).expect("open");
        let path = tokens.file("tokens.txt").expect("tokens").to_path_buf();
        let mut permissions = std::fs::metadata(&path).expect("meta").permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        // Test: tamper with a read-only model file.
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).expect("chmod");
        std::fs::write(&path, b"<unk> 0\n<blk> 2\n").expect("tamper");
        let chosen = select(&models, &parakeet_settings()).expect("engine");
        assert_eq!(chosen.engine.name(), "whisper");
        assert_eq!(chosen.fallback, Some(SttFallback::ParakeetUnusable));
    }

    #[test]
    fn without_a_whisper_model_there_is_no_engine_and_no_other_fallback() {
        let dir = tempfile::tempdir().expect("dir");
        let empty = models(dir.path(), &[]);
        assert!(matches!(select(&empty, &AudioSettings::default()), Err(AudioError::Engine(_))));
        assert!(matches!(select(&empty, &parakeet_settings()), Err(AudioError::Engine(_))));
        // A non-Whisper stt_model with the Whisper engine uses the default Whisper model.
        let other = tempfile::tempdir().expect("dir");
        let installed = models(other.path(), &["whisper-small"]);
        let odd = AudioSettings {
            stt_model: "multilingual-e5-small".to_owned(),
            ..AudioSettings::default()
        };
        assert_eq!(select(&installed, &odd).expect("engine").engine.model_id(), "whisper-small");
    }
}

#[test]
fn the_smallest_model_is_looked_for_smallest_first_and_never_downloaded() {
    let asked = Mutex::new(Vec::new());
    let open = |id: &str| {
        asked.lock().expect("lock").push(id.to_owned());
        Err(aftersight_models::ModelError::NotInstalled)
    };
    let configs = EngineConfigs::default();
    assert!(
        crate::select_smallest_stt(&open, &configs, "whisper-large-v3-turbo-q5", true).is_none()
    );
    assert_eq!(
        *asked.lock().expect("lock"),
        ["whisper-base.en", "whisper-small.en", "whisper-small"],
        "smallest first, stopping at the model already running"
    );
    asked.lock().expect("lock").clear();
    // Not English: English-only models are skipped.
    assert!(crate::select_smallest_stt(&open, &configs, "none", false).is_none());
    assert_eq!(*asked.lock().expect("lock"), ["whisper-small", "whisper-large-v3-turbo-q5"]);
    asked.lock().expect("lock").clear();
    // Already the smallest: nothing to switch to.
    assert!(crate::select_smallest_stt(&open, &configs, "whisper-base.en", true).is_none());
    assert_eq!(asked.lock().expect("lock").len(), 0);
}

/// Testing prompt 14, item 2, with real models: under critical heat the
/// governor's pipeline transcribes with the smallest installed model (found
/// in the store, not downloaded), and goes back to the preferred one after
/// cooling. Run with `-- --ignored` after `python3 -I evals/stt/fetch_models.py`.
#[test]
#[ignore = "needs evals/stt models (whisper-small, whisper-base.en) and fixtures"]
fn item2_real_models_critical_heat_uses_the_smallest_installed_model_then_recovers() {
    use crate::wav::Wav;
    use crate::WhisperEngine;

    let store = crate::verified_stt::store_dir();
    let open = |id: &str| {
        crate::verified_stt::open_installed(&store, id)
            .ok_or(aftersight_models::ModelError::NotInstalled)
    };
    let configs = EngineConfigs::default().capped(2);
    let preferred: Arc<dyn SttEngine> = Arc::new(
        WhisperEngine::new(
            open("whisper-small").expect("whisper-small installed"),
            configs.whisper.clone(),
        )
        .expect("whisper-small"),
    );
    let smallest = crate::select_smallest_stt(&open, &configs, "whisper-small", true)
        .expect("a smaller installed model");
    assert_eq!(smallest.model_id(), "whisper-base.en");

    // Real speech, as the 48 kHz stereo device delivers it.
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../evals/stt/.cache/fixtures/pipeline/boundary.wav");
    let wav = Wav::parse(&std::fs::read(&path).expect("run evals/stt/fixtures.py")).expect("wav");
    let mut audio = Vec::new();
    for sample in wav.samples.iter().take(16_000 * 12) {
        for _ in 0..3 {
            audio.push(*sample);
            audio.push(*sample);
        }
    }
    audio.extend(std::iter::repeat_n(0.0, 48_000 * 2 * 2));

    let inputs = Arc::new(FixedInputs::new());
    inputs.set_thermal(ThermalLevel::Critical);
    let governor = governor_on(&inputs);
    let rig = make_governed_rig(
        preferred,
        PipelineConfig::default(),
        Arc::clone(&governor),
        Some(smallest),
        None,
    );
    rig.play(&audio);
    let hot = rig.transcribe_all();
    assert!(hot >= 1, "nothing transcribed while hot");
    let stored = rig.store.transcripts();
    assert!(
        stored.iter().all(|t| t.model_id == "whisper-base.en"),
        "hot: {:?}",
        stored.iter().map(|t| t.model_id.clone()).collect::<Vec<_>>()
    );
    let words: usize = stored.iter().map(|t| t.segments.len()).sum();
    assert!(words > 0, "the small model produced no segments");

    inputs.set_thermal(ThermalLevel::Nominal);
    let start = Instant::now();
    governor.poll_at(start, true);
    governor.poll_at(start + Duration::from_secs(61), true);
    rig.pipeline.start_device(&rig.device).expect("restart");
    rig.play(&audio);
    assert!(rig.transcribe_all() >= 1);
    let after = rig.store.transcripts();
    assert!(after[hot..].iter().all(|t| t.model_id == "whisper-small"));
    eprintln!(
        "item 2 (real): {hot} chunk(s) on whisper-base.en while critical, {} on whisper-small after cooling",
        after.len() - hot
    );
}
