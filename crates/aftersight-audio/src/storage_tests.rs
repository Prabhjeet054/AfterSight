//! Testing Prompt 08: storage end to end, with a filesystem watcher on the
//! data directory, the gate against the real store, failure injection, the
//! orphan sweep, and size.
//!
//! The tests that need the Silero model and the `evals/vad` fixtures are
//! ignored by default. Run them with
//! `python3 -I evals/vad/fetch_model.py && python3 -I evals/vad/fixtures.py`, then
//! `cargo test -p aftersight-audio --lib storage_tests -- --include-ignored --nocapture`.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_lossless
)] // Test arithmetic on small, known values.
#![allow(clippy::case_sensitive_file_extension_comparisons)] // Only lowercase `.asm` is allowed.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_config::AudioMode;
use aftersight_core::{AudioChunkId, Metrics, MetricsSnapshot, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, DbError, NopMediaCleanup, WriterSecrets};
use notify::event::{CreateKind, EventKind};
use notify::{RecursiveMode, Watcher};

use crate::codec::decode_ogg_opus;
use crate::mock::{CannedStt, EnergyVad, MockAudioSource, MockSystemState};
use crate::wav::Wav;
use crate::{
    AudioChunk16k, AudioDeviceId, AudioError, AudioGate, AudioParts, AudioPipeline, AudioStats,
    AudioStore, ChunkTranscript, DbAudioStore, DeviceKind, GatePolicy, PipelineConfig, VadFactory,
};

/// 2023-11-14T22:13:20Z.
pub(crate) const START_TS: i64 = 1_700_000_000_000;
pub(crate) const RATE: usize = 16_000;

// ------------------------------------------------------------- watcher --

/// Records every path the OS reports under a directory.
struct Watch {
    root: PathBuf,
    seen: Arc<Mutex<Vec<(EventKind, PathBuf)>>>,
    _watcher: notify::RecommendedWatcher,
}

impl Watch {
    fn start(dir: &Path) -> Self {
        let root = dir.canonicalize().expect("canonical");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if let Ok(event) = event {
                    let mut seen = sink.lock().expect("lock");
                    for path in event.paths {
                        seen.push((event.kind, path));
                    }
                }
            })
            .expect("watcher");
        watcher.watch(&root, RecursiveMode::Recursive).expect("watch");
        // FSEvents starts delivering a moment after the stream is created.
        std::thread::sleep(Duration::from_millis(300));
        Self { root, seen, _watcher: watcher }
    }

    fn names(&self) -> Vec<String> {
        let seen = self.seen.lock().expect("lock");
        seen.iter()
            .filter_map(|(_, path)| {
                path.file_name().map(|name| name.to_string_lossy().into_owned())
            })
            .collect()
    }

    /// Waits until every name in `names` has been reported (proof that the
    /// watcher saw this directory's files at all).
    fn wait_for(&self, names: &[String], timeout: Duration) -> Vec<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let seen = self.names();
            let missing: Vec<String> =
                names.iter().filter(|name| !seen.contains(name)).cloned().collect();
            if missing.is_empty() || Instant::now() > deadline {
                return missing;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Every reported file whose name is not a sealed `.asm` file, its
    /// atomic-write temporary, or the `SQLCipher` database.
    fn violations(&self) -> Vec<String> {
        let seen = self.seen.lock().expect("lock");
        let mut out: Vec<String> = seen
            .iter()
            .filter(|(kind, path)| {
                path != &self.root
                    && !matches!(kind, EventKind::Create(CreateKind::Folder))
                    && !path.is_dir()
            })
            .filter_map(|(_, path)| {
                path.file_name().map(|name| name.to_string_lossy().into_owned())
            })
            .filter(|name| !allowed(name))
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

fn allowed(name: &str) -> bool {
    // The SQLCipher database, and the writer's flock file (always empty;
    // checked in `assert_only_sealed_files`).
    let database =
        ["capture.db", "capture.db-wal", "capture.db-shm", "capture.db-journal", "writer.lock"];
    // Only `.asm` media; the atomic writer's temporary is `<name>.asm.tmp.<random>`
    // and holds ciphertext from its first byte.
    name.ends_with(".asm") || name.contains(".asm.tmp.") || database.contains(&name)
}

#[test]
fn the_watcher_catches_a_plaintext_file_that_lives_for_a_moment() {
    let dir = tempfile::tempdir().expect("temp");
    // The directory has to exist before the watch. On Linux a file created
    // in a new subdirectory can be gone before inotify is attached to it.
    let nested = dir.path().join("media/audio/2023");
    std::fs::create_dir_all(&nested).expect("dirs");
    let watch = Watch::start(dir.path());
    for name in ["leak.ogg", "leak.wav", "leak.opus", "fine.asm"] {
        let path = nested.join(name);
        std::fs::write(&path, b"OggS").expect("write");
        std::fs::remove_file(&path).expect("remove");
    }
    let missing = watch.wait_for(&["leak.ogg".into(), "fine.asm".into()], Duration::from_secs(10));
    assert_eq!(missing, Vec::<String>::new(), "the watcher saw the files");
    assert_eq!(watch.violations(), ["leak.ogg", "leak.opus", "leak.wav"]);
}

// ----------------------------------------------------------- the rig --

/// Shared with `stt_real_tests`.
pub(crate) struct Env {
    pub(crate) runtime: tokio::runtime::Runtime,
    pub(crate) db: CaptureDb,
    pub(crate) data: PathBuf,
    pub(crate) media: PathBuf,
    pub(crate) gate: AudioGate,
    system: Arc<MockSystemState>,
    pub(crate) metrics: Arc<Metrics>,
    watch: Watch,
    _dir: tempfile::TempDir,
}

impl Env {
    /// A data directory, watched from before the database exists.
    pub(crate) fn new(policy: GatePolicy) -> Self {
        let dir = tempfile::tempdir().expect("temp");
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).expect("data");
        let watch = Watch::start(&data);
        let media = data.join("media");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let master = MasterKey::generate().expect("rng");
        let key = |class| derive_key(&master, class, b"").expect("key");
        let db = runtime.block_on(async {
            CaptureDb::open(
                &data,
                &key(KeyClass::Db),
                WriterSecrets {
                    media_root: key(KeyClass::MediaRoot),
                    audio_root: key(KeyClass::AudioRoot),
                    audit_key: key(KeyClass::Audit),
                },
                Arc::new(NopMediaCleanup),
                "0.2.0-audio-test",
                &TestClock::new(START_TS),
                Arc::new(Metrics::new()),
                2,
            )
            .expect("db")
        });
        let system = Arc::new(MockSystemState::default());
        let metrics = Arc::new(Metrics::new());
        let gate = AudioGate::new(system.clone(), metrics.clone(), policy);
        Self { runtime, db, data, media, gate, system, metrics, watch, _dir: dir }
    }

    pub(crate) fn store(&self) -> DbAudioStore {
        DbAudioStore::new(
            self.runtime.handle().clone(),
            self.db.writer().clone(),
            &self.media,
            self.gate.clone(),
        )
    }

    fn rows(&self) -> i64 {
        self.runtime
            .block_on(self.db.reader().read(|conn| {
                conn.query_row("SELECT count(*) FROM audio_chunks", [], |row| row.get(0))
                    .map_err(|_| DbError::Operation)
            }))
            .expect("count")
    }

    /// Checks the watcher saw every final media file, then that nothing it
    /// saw was anything but a sealed file or the database.
    fn assert_only_sealed_files(&self) {
        let media: Vec<String> = files(&self.media)
            .iter()
            .map(|path| path.file_name().expect("name").to_string_lossy().into_owned())
            .collect();
        let mut expected = media.clone();
        expected.push("capture.db".into());
        let missing = self.watch.wait_for(&expected, Duration::from_secs(10));
        assert_eq!(missing, Vec::<String>::new(), "the watcher must have seen every file");
        assert_eq!(
            self.watch.violations(),
            Vec::<String>::new(),
            "only sealed .asm files and the database"
        );
        let lock = self.data.join("writer.lock");
        assert_eq!(
            std::fs::metadata(&lock).map_or(0, |meta| meta.len()),
            0,
            "writer.lock holds nothing"
        );
        for path in files(&self.data) {
            let bytes = std::fs::read(&path).expect("read");
            assert!(
                !bytes.windows(4).any(|window| window == b"OggS"),
                "{} holds Ogg magic",
                path.display()
            );
        }
    }
}

fn files(under: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk(under, &mut out);
    out.sort();
    out
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// Forwards to a store and keeps each chunk it accepted.
struct Recorder {
    inner: DbAudioStore,
    kept: Mutex<Vec<(AudioChunkId, AudioChunk16k)>>,
}

impl AudioStore for Recorder {
    fn persist(&self, chunk: &AudioChunk16k) -> Result<AudioChunkId, AudioError> {
        let id = self.inner.persist(chunk)?;
        self.kept.lock().expect("lock").push((id, chunk.clone()));
        Ok(id)
    }
    fn mark_transcribe_pending(&self, chunk: AudioChunkId) -> Result<(), AudioError> {
        self.inner.mark_transcribe_pending(chunk)
    }
    fn next_pending(&self) -> Result<Option<AudioChunkId>, AudioError> {
        self.inner.next_pending()
    }
    fn load(&self, chunk: AudioChunkId) -> Result<AudioChunk16k, AudioError> {
        self.inner.load(chunk)
    }
    fn store_transcript(&self, transcript: &ChunkTranscript) -> Result<(), AudioError> {
        self.inner.store_transcript(transcript)
    }
}

/// Plays 16 kHz mono through a pipeline on `store`, 100 ms per step, then
/// stops the device so the last chunk is cut.
fn play(env: &Env, vad: VadFactory, store: Arc<dyn AudioStore>, audio: &[f32]) -> AudioPipeline {
    play_with(env, vad, Arc::new(CannedStt::new(&["unused"])), store, audio)
}

/// [`play`] with a chosen speech-to-text engine. Shared with `stt_real_tests`.
pub(crate) fn play_with(
    env: &Env,
    vad: VadFactory,
    stt: Arc<dyn crate::SttEngine>,
    store: Arc<dyn AudioStore>,
    audio: &[f32],
) -> AudioPipeline {
    play_parts(env, vad, stt, None, PipelineConfig::default(), store, audio)
}

/// [`play_with`] with a diarizer and settings.
pub(crate) fn play_parts(
    env: &Env,
    vad: VadFactory,
    stt: Arc<dyn crate::SttEngine>,
    diarizer: Option<Arc<dyn crate::Diarizer>>,
    config: PipelineConfig,
    store: Arc<dyn AudioStore>,
    audio: &[f32],
) -> AudioPipeline {
    let device = MockAudioSource::device("fixture-mic", DeviceKind::Mic, RATE as u32, 1);
    let source = Arc::new(MockAudioSource::new(vec![device.clone()]));
    let clock = Arc::new(TestClock::new(START_TS));
    let pipeline = AudioPipeline::new(AudioParts {
        source: source.clone(),
        vad,
        stt,
        diarizer,
        gate: env.gate.clone(),
        store,
        clock: clock.clone(),
        config,
    });
    pipeline.start_device(&device).expect("start");
    for block in audio.chunks(RATE / 10) {
        source.deliver(&device.uid_hash, block, RATE / 100);
        clock.advance(100);
        pipeline.pump();
        pipeline.persist_ready();
    }
    pipeline.stop_device(&device.uid_hash).expect("stop");
    pipeline.persist_ready();
    pipeline
}

fn count(counter: &std::sync::atomic::AtomicU64) -> u64 {
    counter.load(std::sync::atomic::Ordering::SeqCst)
}

// ------------------------------------------------------------ fixtures --

fn evals() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/vad")
}

pub(crate) fn fixture(name: &str) -> Vec<f32> {
    let path = evals().join(".cache/fixtures").join(format!("{name}.wav"));
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|_| panic!("{}: run python3 -I evals/vad/fixtures.py", path.display()));
    let wav = Wav::parse(&bytes).expect("wav");
    assert_eq!((wav.sample_rate, wav.channels), (16_000, 1));
    wav.samples
}

pub(crate) fn silero() -> (crate::SileroModel, tempfile::TempDir) {
    let model =
        crate::verified_vad::cached_model().expect("run python3 -I evals/vad/fetch_model.py");
    // Installed outside the watched data directory.
    let dir = tempfile::tempdir().expect("temp");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
    let verified = runtime
        .block_on(crate::verified_vad::install(dir.path(), std::fs::read(model).expect("model")));
    (crate::SileroModel::load(&verified, crate::VadConfig::default()).expect("silero"), dir)
}

fn snr(reference: &[f32], decoded: &[f32]) -> (f64, f64) {
    let signal: f64 = reference.iter().map(|v| f64::from(*v).powi(2)).sum();
    let noise: f64 = reference.iter().zip(decoded).map(|(a, b)| f64::from(a - b).powi(2)).sum();
    (signal, noise)
}

fn db(signal: f64, noise: f64) -> f64 {
    10.0 * (signal / noise.max(1e-12)).log10()
}

// ------------------------------------------- items 2 and 3: ten minutes --

#[test]
#[ignore = "needs evals/vad: fetch_model.py and fixtures.py"]
fn ten_minutes_of_fixture_speech_leave_only_sealed_opus_that_decodes_cleanly() {
    let mut audio = Vec::with_capacity(600 * RATE);
    let parts = [fixture("speech_clean"), fixture("speech_noise"), fixture("speech_music")];
    while audio.len() < 600 * RATE {
        for part in &parts {
            audio.extend_from_slice(part);
        }
    }
    audio.truncate(600 * RATE);

    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    let (model, _model_dir) = silero();
    let recorder = Arc::new(Recorder { inner: env.store(), kept: Mutex::new(Vec::new()) });
    let started = Instant::now();
    let pipeline = play(&env, model.factory(), recorder.clone(), &audio);
    let elapsed = started.elapsed();
    let kept = recorder.kept.lock().expect("lock").clone();
    let stats: &AudioStats = pipeline.stats();

    // Item 2: only sealed files, and one per stored chunk.
    let media = files(&env.media);
    let speech_ms: u64 = kept.iter().map(|(_, chunk)| chunk.duration_ms()).sum();
    println!(
        "10 min of fixture speech: {} chunks, {:.1} s of chunk audio, {} files, {} bytes, ran in {:.1} s, VAD failures {}",
        kept.len(),
        speech_ms as f64 / 1_000.0,
        media.len(),
        media.iter().map(|path| std::fs::metadata(path).expect("meta").len()).sum::<u64>(),
        elapsed.as_secs_f64(),
        model.failures()
    );
    assert!(kept.len() >= 20, "{} chunks", kept.len());
    assert_eq!((count(&stats.persisted), count(&stats.persist_failed)), (kept.len() as u64, 0));
    assert_eq!(count(&stats.dropped_backpressure), 0);
    assert_eq!(media.len(), kept.len());
    assert_eq!(env.rows(), kept.len() as i64);
    assert!(media.iter().all(|path| path.extension().is_some_and(|ext| ext == "asm")));
    assert!(speech_ms > 300_000, "most of the 10 minutes is speech: {speech_ms} ms kept");
    env.assert_only_sealed_files();

    // Item 3: each chunk decrypts to valid Ogg/Opus that matches the fixture.
    let store = env.store();
    let cycle = parts[0].len();
    assert!(parts.iter().all(|part| part.len() == cycle));
    // Per source: (signal energy, error energy, worst chunk dB, chunks).
    let mut by_source = [(0.0, 0.0, f64::MAX, 0_u32); 3];
    // Negative control: the same chunk against the fixture 10 ms later.
    let mut best_misaligned = f64::MIN;
    for (id, chunk) in &kept {
        let mut ogg = Vec::new();
        store.decrypt_audio_stream(*id).expect("stream").read_to_end(&mut ogg).expect("read");
        assert!(ogg.starts_with(b"OggS") && ogg.windows(8).any(|window| window == b"OpusHead"));
        let decoded = decode_ogg_opus(&ogg).expect("valid Ogg/Opus");
        assert_eq!(decoded.len(), chunk.samples.len());
        let offset = usize::try_from(chunk.start_ts - START_TS).expect("offset") * 16;
        let reference = &audio[offset..offset + decoded.len()];
        assert_eq!(&chunk.samples[..], reference, "the chunk is the fixture at its timestamp");
        let (s, n) = snr(reference, &decoded);
        if offset + 160 + decoded.len() <= audio.len() {
            let (ms, mn) = snr(&audio[offset + 160..offset + 160 + decoded.len()], &decoded);
            best_misaligned = best_misaligned.max(db(ms, mn));
        }
        let source = &mut by_source[(offset / cycle) % parts.len()];
        *source = (source.0 + s, source.1 + n, source.2.min(db(s, n)), source.3 + 1);
    }
    for (name, (s, n, worst, chunks)) in
        ["speech_clean", "speech_noise", "speech_music"].iter().zip(by_source)
    {
        println!("decoded vs fixture, {name}: {chunks} chunks, SNR {:.1} dB overall, worst chunk {worst:.1} dB", db(s, n));
        // Far above what a wrong decode scores (the control below).
        assert!(worst > 6.0, "{name}: worst chunk {worst:.1} dB");
    }
    println!("negative control, decoded vs fixture 10 ms off: best {best_misaligned:.1} dB");
    assert!(best_misaligned < 3.0, "a misaligned comparison must score low: {best_misaligned:.1}");
    let (s, n, _, _) = by_source[0];
    assert!(db(s, n) > 20.0, "clean speech decodes above 20 dB SNR: {:.1}", db(s, n));
    for path in &media {
        let sealed = std::fs::read(path).expect("read");
        assert!(sealed.starts_with(b"ASM1") && !sealed.windows(4).any(|window| window == b"OggS"));
    }
    assert_eq!(env.metrics.snapshot(), MetricsSnapshot::default(), "the open gate dropped nothing");
}

// ---------------------------------------------------------- item 4: gate --

/// 0.3 square wave for speech, zeros for silence, at 16 kHz.
pub(crate) fn script(runs: &[(bool, u64)]) -> Vec<f32> {
    let mut out = Vec::new();
    for &(speech, ms) in runs {
        for i in 0..RATE as u64 * ms / 1_000 {
            out.push(if !speech {
                0.0
            } else if i % 32 < 16 {
                0.3
            } else {
                -0.3
            });
        }
    }
    out
}

fn gated(policy: GatePolicy, close: impl Fn(&MockSystemState)) -> (Env, u64, u64, MetricsSnapshot) {
    let env = Env::new(policy);
    close(&env.system);
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let speech = script(&[
        (true, 3_000),
        (false, 1_000),
        (true, 3_000),
        (false, 1_000),
        (true, 3_000),
        (false, 1_000),
    ]);
    let pipeline = play(&env, vad, Arc::new(env.store()), &speech);
    let persisted = count(&pipeline.stats().persisted);
    let gated = count(&pipeline.stats().dropped_gated_samples);
    let snapshot = env.metrics.snapshot();
    (env, persisted, gated, snapshot)
}

#[test]
fn the_same_speech_is_stored_when_the_gate_is_open() {
    let (env, persisted, gated, snapshot) = gated(GatePolicy::recording(AudioMode::Always), |_| {});
    assert_eq!((persisted, gated), (3, 0));
    assert_eq!(env.rows(), 3);
    assert_eq!(files(&env.media).len(), 3);
    assert_eq!(snapshot, MetricsSnapshot::default());
    env.assert_only_sealed_files();
}

/// A gate case: name, policy, how the system closes it, and its counter.
type Case = (&'static str, GatePolicy, fn(&MockSystemState), fn(&MetricsSnapshot) -> u64);

#[test]
fn paused_locked_and_no_meeting_each_store_nothing_and_count_their_reason() {
    let always = GatePolicy::recording(AudioMode::Always);
    let cases: [Case; 3] = [
        ("paused", always, |system| system.set_paused(true), |s| s.audio_dropped_paused),
        ("locked", always, |system| system.set_locked(true), |s| s.audio_dropped_locked),
        (
            "meetings_only, no meeting",
            GatePolicy::recording(AudioMode::MeetingsOnly),
            |_| {},
            |s| s.audio_dropped_no_meeting,
        ),
    ];
    for (name, policy, close, reason) in cases {
        let (env, persisted, gated, snapshot) = gated(policy, close);
        let dropped = reason(&snapshot);
        println!(
            "{name}: persisted {persisted}, rows {}, files {}, counter {dropped} ms",
            env.rows(),
            files(&env.media).len()
        );
        assert_eq!(persisted, 0, "{name}");
        assert_eq!(env.rows(), 0, "{name}");
        assert_eq!(files(&env.media).len(), 0, "{name}");
        assert!(gated > 0, "{name}");
        assert!((11_900..=12_000).contains(&dropped), "{name}: all 12 s counted, got {dropped}");
        let total = snapshot.audio_dropped_no_consent
            + snapshot.audio_dropped_paused
            + snapshot.audio_dropped_locked
            + snapshot.audio_dropped_muted
            + snapshot.audio_dropped_excluded
            + snapshot.audio_dropped_no_meeting
            + snapshot.audio_dropped_mic_only;
        assert_eq!(total, dropped, "{name}: only its own counter moved");
        env.assert_only_sealed_files();
    }
}

// ------------------------------------------- item 5: failure injection --

fn short_chunk(seconds: f32) -> AudioChunk16k {
    let samples: Vec<f32> =
        (0..(seconds * RATE as f32) as usize).map(|i| 0.2 * (i as f32 * 0.07).sin()).collect();
    AudioChunk16k {
        device: AudioDeviceId::from_uid("fixture-mic"),
        kind: DeviceKind::Mic,
        start_ts: START_TS,
        samples: samples.into(),
        speech_ms: (seconds * 1_000.0) as u64,
        speech_spans: vec![(0, (seconds * 1_000.0) as u32)].into(),
        meeting: None,
    }
}

#[test]
fn a_db_insert_failing_after_the_media_write_removes_the_file() {
    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    let store = env.store();
    let chunk = short_chunk(2.0);
    // Point the device at a row that does not exist: the file is written,
    // then the insert fails its foreign-key constraint.
    store.pin_device_row(chunk.device, 999_999);
    let result = store.persist(&chunk);
    assert!(matches!(result, Err(AudioError::Store(_))), "{result:?}");
    let written: Vec<String> =
        env.watch.names().into_iter().filter(|name| name.ends_with(".asm")).collect();
    let missing = env.watch.wait_for(&[format!("{}.asm", START_TS << 10)], Duration::from_secs(10));
    assert_eq!(
        missing,
        Vec::<String>::new(),
        "the encrypted file was written first: saw {written:?}"
    );
    assert_eq!(files(&env.media), Vec::<PathBuf>::new(), "and removed after the failed insert");
    assert_eq!(env.rows(), 0);
    env.assert_only_sealed_files();
}

#[test]
fn the_orphan_sweep_removes_planted_audio_and_keeps_stored_chunks() {
    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    let store = env.store();
    let id = store.persist(&short_chunk(2.0)).expect("persist");
    let kept = files(&env.media);
    assert_eq!(kept.len(), 1);
    let segment_dir = kept[0].parent().expect("segment dir").to_path_buf();
    let planted = [
        segment_dir.join("4242.asm"),
        env.media.join("audio/2023/11/13/1/1.asm"),
        env.media.join("audio/2026/12/13/77/9.asm"),
    ];
    for path in &planted {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, b"ASM1 orphan").expect("plant");
    }
    let removed = env.runtime.block_on(env.db.reconcile_media(&env.media)).expect("sweep");
    println!("orphan sweep: removed {removed} of {} planted, kept {}", planted.len(), kept.len());
    assert_eq!(removed, planted.len() as u64);
    assert!(planted.iter().all(|path| !path.exists()));
    assert_eq!(files(&env.media), kept);
    assert!(store.load(id).is_ok());
}

// ---------------------------------------------------------- item 6: size --

fn continuous_speech() -> Vec<f32> {
    let labels: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evals().join("labels.json")).expect("labels"))
            .expect("json");
    let mut speech = Vec::new();
    for name in ["speech_clean", "speech_noise", "speech_music"] {
        let samples = fixture(name);
        for run in labels["fixtures"][name]["speech"].as_array().expect("runs") {
            let (start, end) =
                (run[0].as_u64().expect("start") as usize, run[1].as_u64().expect("end") as usize);
            speech.extend_from_slice(&samples[start * 480..(end * 480).min(samples.len())]);
        }
    }
    speech
}

#[test]
#[ignore = "needs evals/vad: fixtures.py"]
fn an_hour_of_continuous_speech_is_under_12_mb_on_disk() {
    let speech = continuous_speech();
    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    let store = env.store();
    // 30 s chunks with the chunker's 500 ms overlap, as continuous speech is cut.
    let (chunk, hop) = (30 * RATE, 29 * RATE + RATE / 2);
    let mut start = 0;
    let mut chunks = 0;
    while start < 3_600 * RATE {
        let samples: Vec<f32> = (start..start + chunk).map(|i| speech[i % speech.len()]).collect();
        store
            .persist(&AudioChunk16k {
                device: AudioDeviceId::from_uid("fixture-mic"),
                kind: DeviceKind::Mic,
                start_ts: START_TS + (start / 16) as i64,
                samples: samples.into(),
                speech_ms: 30_000,
                speech_spans: vec![(0, 30_000)].into(),
                meeting: None,
            })
            .expect("persist");
        chunks += 1;
        start += hop;
    }
    let sealed = files(&env.media);
    let bytes: u64 = sealed.iter().map(|path| std::fs::metadata(path).expect("meta").len()).sum();
    let allocated: u64 = sealed
        .iter()
        .map(|path| aftersight_fs::allocated_bytes(&std::fs::metadata(path).expect("meta")))
        .sum();
    let database: u64 = files(&env.data)
        .iter()
        .filter(|path| !path.starts_with(&env.media))
        .map(|path| std::fs::metadata(path).expect("meta").len())
        .sum();
    println!(
        "1 h of continuous speech ({:.0} s of distinct fixture speech, looped): {chunks} chunks, {bytes} bytes ({:.2} MB), {allocated} bytes allocated, {:.1} kbit/s; database files {database} bytes",
        speech.len() as f64 / RATE as f64,
        bytes as f64 / 1e6,
        bytes as f64 * 8.0 / 3_600.0 / 1_000.0
    );
    assert_eq!(sealed.len(), chunks);
    assert!(bytes < 12_000_000, "{bytes} bytes");
    assert!(allocated < 12_000_000, "{allocated} bytes allocated");
    env.assert_only_sealed_files();
}

// ------------------------------------------------- speakers (Prompt 10) --

fn speaker_counts(env: &Env) -> (i64, i64) {
    env.runtime
        .block_on(env.db.reader().read(|conn| {
            let count = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0));
            Ok((
                count("SELECT count(*) FROM speakers").map_err(|_| DbError::Operation)?,
                count("SELECT count(*) FROM speaker_embeddings").map_err(|_| DbError::Operation)?,
            ))
        }))
        .expect("count")
}

/// One run: two chunks, two voices each, through the encrypted store.
fn speaker_session(env: &Env, remember: bool) -> AudioPipeline {
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let config = PipelineConfig {
        speakers: crate::TrackerConfig { remember, ..crate::TrackerConfig::default() },
        ..PipelineConfig::default()
    };
    let speech = script(&[(true, 3_000), (false, 1_000), (true, 3_000), (false, 1_000)]);
    let pipeline = play_parts(
        env,
        vad,
        Arc::new(CannedStt::new(&["shall we start"])),
        Some(Arc::new(crate::mock::CannedDiarizer::new(2))),
        config,
        Arc::new(env.store()),
        &speech,
    );
    let mut stored = 0;
    while pipeline.transcribe_next() {
        stored += 1;
    }
    assert_eq!(stored, 2, "{:?}", pipeline.stats());
    pipeline
}

#[test]
fn without_remember_speakers_voiceprints_go_when_the_scope_ends_and_labels_do_not_carry_over() {
    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    let pipeline = speaker_session(&env, false);
    assert_eq!(speaker_counts(&env), (2, 4), "two speakers, one voiceprint per chunk each");
    // Ambient audio: its scope ends after 10 idle minutes.
    pipeline.idle_tick(std::time::Instant::now());
    assert_eq!(speaker_counts(&env).1, 4, "not idle long enough yet");
    pipeline.idle_tick(std::time::Instant::now() + Duration::from_mins(11));
    assert_eq!(speaker_counts(&env), (2, 0), "labels stay, voiceprints are gone");

    // The next scope does not reuse them: two new "Speaker 1" and "Speaker 2".
    let _next = speaker_session(&env, false);
    assert_eq!(speaker_counts(&env).0, 4);
    let rows = env.runtime.block_on(env.db.reader().speakers()).expect("speakers");
    let labels: Vec<String> = rows.iter().map(aftersight_db::SpeakerRow::display_label).collect();
    assert_eq!(labels, ["Speaker 1", "Speaker 2", "Speaker 1", "Speaker 2"]);
    assert!(rows.iter().all(|row| !row.remembered));
}

#[test]
fn with_remember_speakers_voices_are_matched_in_the_next_scope() {
    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    let pipeline = speaker_session(&env, true);
    pipeline.idle_tick(std::time::Instant::now() + Duration::from_mins(11));
    assert_eq!(speaker_counts(&env), (2, 4), "remembered voiceprints are kept");
    let _next = speaker_session(&env, true);
    assert_eq!(speaker_counts(&env), (2, 8), "the same two speakers, matched again");
}

#[test]
fn turning_remember_speakers_off_forgets_every_voiceprint_at_the_next_start() {
    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    let _first = speaker_session(&env, true);
    assert_eq!(speaker_counts(&env).1, 4);
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let off = play_parts(
        &env,
        vad,
        Arc::new(CannedStt::new(&["unused"])),
        None,
        PipelineConfig::default(),
        Arc::new(env.store()),
        &[],
    );
    drop(off.spawn_workers().expect("workers"));
    assert_eq!(speaker_counts(&env).1, 0);
}
