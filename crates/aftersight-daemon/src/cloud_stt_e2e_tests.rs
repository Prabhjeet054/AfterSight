//! TP2-14: cloud speech to text over a scripted meeting, end to end.
//!
//! One timeline, 80 s of scripted speech (4 s of speech, 1 s of silence,
//! repeated) in `always` mode, so audio is kept before, during and after
//! the meeting:
//!
//! | Time | What happens |
//! |---|---|
//! | 0 to 20 s | no meeting |
//! | 20 s | the meeting starts (all-party jurisdiction: the banner asks) |
//! | 25 s | the banner's cloud switch is tried before "Recording OK" |
//! | 30 s | "Recording OK"; the switch is turned on (when the case opts in) |
//! | 60 s | the meeting ends |
//! | 60 to 80 s | no meeting |
//!
//! Everything is real except the microphone, the local speech-to-text
//! engine and the provider:
//! - the meeting controller and the audio gate;
//! - the energy VAD, the chunker and the pipeline;
//! - the encrypted store over `SQLCipher`, with sealed media;
//! - the daemon's switch (`DaemonMeetingCloudStt`) and router
//!   (`CloudSttRoutes`);
//! - the secret store and the egress broker, with the database ledger.
//!
//! The provider is a local HTTPS host speaking Deepgram's wire format. The
//! local engine is canned. The STT step runs after every persist, as the
//! worker would, so "after the opt-in" and "after the end" are exact. A
//! watcher on the data directory and on a private `TMPDIR` sees every file
//! written.
//!
//! The real call is `tests/live_cloud_stt.rs` (`#[ignore]`).

#![allow(clippy::too_many_lines)] // Scenario tests: one timeline, then its checks.
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)] // Small, known values.
#![allow(clippy::case_sensitive_file_extension_comparisons)] // Only lowercase `.asm` is allowed.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use aftersight_api::{
    CurrentMeeting, MeetingCloudStt, MeetingCloudSttControl as _, MeetingCloudSttError,
    SettingsHandle,
};
use aftersight_audio::cloud::{CloudSttRouter, CloudTranscriber};
use aftersight_audio::mock::{CannedStt, EnergyVad, MockAudioSource, MockSystemState};
use aftersight_audio::{
    AudioChunk16k, AudioError, AudioGate, AudioParts, AudioPipeline, AudioStore, ChunkTranscript,
    DbAudioStore, DeviceKind, GatePolicy, MeetingApps, MeetingCapture, MeetingConfig,
    MeetingController, MeetingTimings, PipelineConfig, SttOptions, TranscriptSegment, VadFactory,
};
use aftersight_config::{AudioMode, CloudSttProvider, MeetingNotice, Settings};
use aftersight_core::{AudioChunkId, Clock as _, MeetingId, Metrics, SystemClock, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    CaptureDb, CloudProviderWrite, DbError, EgressLedgerRow, NopMediaCleanup, WriterSecrets,
};
use aftersight_egress::{CloudKind, EgressBroker, EgressConfig, Url};
use aftersight_models_testkit::{Route, StreamRoute, TestHost};
use notify::event::{CreateKind, EventKind};
use notify::{RecursiveMode, Watcher as _};
use secrecy::SecretString;

use crate::cloud_stt::{CloudSttRoutes, DaemonMeetingCloudStt, MeetingCloudSttDeps};
use crate::egress::{DbAudit, DbLedger};

const BASE: &str = "https://api.provider.test/v1";
const LISTEN: &str = "/v1/listen?model=nova-3&language=multi&punctuate=true&smart_format=true\
                      &utterances=true&mip_opt_out=true";
const OTHER: &str = "/v1/audio/transcriptions";
/// Not shaped like any provider's real keys.
const KEY: &str = "mock-key-7c2f91d04be35a68";
const START_TS: i64 = 1_797_000_000_000;
const RATE: usize = 16_000;
/// `SPEECH_PAD_MS` in the outbound builder.
const PAD_MS: u32 = 200;
const CARD: &str = "4111 1111 1111 1111";
/// One distinct local transcript per chunk.
const LOCAL_TEXTS: [&str; 24] = [
    "alpha one",
    "bravo two",
    "charlie three",
    "delta four",
    "echo five",
    "foxtrot six",
    "golf seven",
    "hotel eight",
    "india nine",
    "juliet ten",
    "kilo eleven",
    "lima twelve",
    "mike thirteen",
    "november fourteen",
    "oscar fifteen",
    "papa sixteen",
    "quebec seventeen",
    "romeo eighteen",
    "sierra nineteen",
    "tango twenty",
    "uniform twentyone",
    "victor twentytwo",
    "whiskey twentythree",
    "xray twentyfour",
];

// ------------------------------------------------------------- watcher --

/// Every path the OS reports under a directory.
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
                    let mut seen = sink.lock().unwrap_or_else(PoisonError::into_inner);
                    seen.extend(event.paths.into_iter().map(|path| (event.kind, path)));
                }
            })
            .expect("watcher");
        watcher.watch(&root, RecursiveMode::Recursive).expect("watch");
        // FSEvents starts delivering a moment after the stream is created.
        std::thread::sleep(Duration::from_millis(300));
        Self { root, seen, _watcher: watcher }
    }

    /// Files (not folders) reported under `under`.
    fn files_under(&self, under: &Path) -> Vec<PathBuf> {
        let under = under.canonicalize().expect("canonical");
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<PathBuf> = seen
            .iter()
            .filter(|(kind, path)| {
                path != &self.root
                    && path.starts_with(&under)
                    && path != &under
                    && !matches!(kind, EventKind::Create(CreateKind::Folder))
                    && !path.is_dir()
            })
            .map(|(_, path)| path.clone())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Waits until a file named `name` has been reported.
    fn wait_for(&self, name: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            if seen.iter().any(|(_, path)| path.file_name().is_some_and(|n| n == name)) {
                return true;
            }
            drop(seen);
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A sealed media file, its atomic-write temporary, or the database.
fn sealed_or_database(path: &Path) -> bool {
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let database =
        ["capture.db", "capture.db-wal", "capture.db-shm", "capture.db-journal", "writer.lock"];
    let secrets = ["secrets.db", "secrets.db-wal", "secrets.db-shm", "secrets.db-journal"];
    name.ends_with(".asm")
        || name.contains(".asm.tmp.")
        || database.contains(&name.as_str())
        || secrets.contains(&name.as_str())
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

// ----------------------------------------------------------- the rig --

/// Forwards to the real store and keeps each chunk it accepted: the VAD's
/// output, in order.
struct Recorder {
    inner: Arc<DbAudioStore>,
    kept: Mutex<Vec<(AudioChunkId, AudioChunk16k)>>,
}

impl AudioStore for Recorder {
    fn persist(&self, chunk: &AudioChunk16k) -> Result<AudioChunkId, AudioError> {
        let id = self.inner.persist(chunk)?;
        self.kept.lock().unwrap_or_else(PoisonError::into_inner).push((id, chunk.clone()));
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

/// One chunk handed to a cloud client.
#[derive(Clone, Debug)]
struct Sent {
    chunk: AudioChunkId,
    meeting: Option<MeetingId>,
}

/// The daemon's router, watched: records every chunk it hands to a client.
struct Spy {
    inner: Arc<CloudSttRoutes>,
    sent: Arc<Mutex<Vec<Sent>>>,
}

impl CloudSttRouter for Spy {
    fn for_chunk(&self, meeting: MeetingId, start_ts: i64) -> Option<Arc<dyn CloudTranscriber>> {
        let client = self.inner.for_chunk(meeting, start_ts)?;
        Some(Arc::new(SpyClient { inner: client, sent: Arc::clone(&self.sent) }))
    }
}

struct SpyClient {
    inner: Arc<dyn CloudTranscriber>,
    sent: Arc<Mutex<Vec<Sent>>>,
}

impl CloudTranscriber for SpyClient {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn model_id(&self) -> String {
        self.inner.model_id()
    }
    fn transcribe(
        &self,
        id: AudioChunkId,
        chunk: &AudioChunk16k,
        options: &SttOptions,
        deadline: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Sent { chunk: id, meeting: chunk.meeting });
        self.inner.transcribe(id, chunk, options, deadline)
    }
}

struct NoCapture;

impl MeetingCapture for NoCapture {
    fn start(&self, _app: Option<&str>) {}
    fn stop(&self) {}
}

/// How the provider answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    /// 200 with an utterance that holds a card number.
    SaysCardNumber,
    /// 503 to every request.
    Down,
}

#[derive(Clone, Copy)]
struct Case {
    /// Turn the switch on after "Recording OK".
    opt_in: bool,
    provider: Provider,
    /// Transcription stalls until the opt-in (a slow machine): the
    /// meeting's earlier chunks are still waiting when the switch goes on.
    backlog: bool,
}

const fn case(opt_in: bool, provider: Provider) -> Case {
    Case { opt_in, provider, backlog: false }
}

/// What the timeline left behind.
struct Run {
    db: CaptureDb,
    runtime: tokio::runtime::Runtime,
    host: TestHost,
    meeting: MeetingId,
    deepgram_id: i64,
    /// The VAD's output: every chunk the store accepted, in order.
    chunks: Vec<(AudioChunkId, AudioChunk16k)>,
    /// How many chunks had been stored when the switch was turned on, and
    /// when the meeting ended.
    at_opt_in: usize,
    /// The pipeline's clock when the switch was turned on.
    opted_at: i64,
    at_end: usize,
    /// Requests the provider had seen when the meeting ended (after its
    /// last chunk was transcribed).
    seen_at_end: usize,
    sent: Vec<Sent>,
    /// The banner before "Recording OK": its view and the switch's answer.
    before_ok: (MeetingCloudStt, Result<MeetingCloudStt, MeetingCloudSttError>),
    /// The banner once the switch is on.
    after_ok: Option<MeetingCloudStt>,
    pipeline: AudioPipeline,
    watch: Watch,
    data: PathBuf,
    tmp: PathBuf,
    /// Puts `TMPDIR` back when the run is dropped; dropped before `_dir`.
    _tmpdir: TmpDirGuard,
    _dir: tempfile::TempDir,
}

/// `TMPDIR` as the process started, read before any run changed it.
static ORIGINAL_TMPDIR: std::sync::OnceLock<(Option<std::ffi::OsString>, PathBuf)> =
    std::sync::OnceLock::new();
/// One redirected run at a time in a process (plain `cargo test` shares one).
static TMPDIR_LOCK: Mutex<()> = Mutex::new(());

fn original_tmpdir() -> &'static (Option<std::ffi::OsString>, PathBuf) {
    ORIGINAL_TMPDIR.get_or_init(|| (std::env::var_os("TMPDIR"), std::env::temp_dir()))
}

/// Points `TMPDIR` at a watched directory for one run, and restores it on
/// drop. Safe in edition 2021. Under nextest each test has its own process;
/// under `cargo test` the lock keeps redirected runs apart, and a test in
/// another thread that makes a temporary file meanwhile fails the run
/// (a false alarm, never a miss): use `--test-threads=1` there.
struct TmpDirGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl TmpDirGuard {
    fn redirect(to: &Path) -> Self {
        let lock = TMPDIR_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = original_tmpdir();
        std::env::set_var("TMPDIR", to);
        Self { _lock: lock }
    }
}

impl Drop for TmpDirGuard {
    fn drop(&mut self) {
        match &original_tmpdir().0 {
            Some(value) => std::env::set_var("TMPDIR", value),
            None => std::env::remove_var("TMPDIR"),
        }
    }
}

fn open_db(runtime: &tokio::runtime::Runtime, data: &Path, master: &MasterKey) -> CaptureDb {
    let key = |class| derive_key(master, class, b"").expect("key class");
    runtime.block_on(async {
        CaptureDb::open(
            data,
            &key(KeyClass::Db),
            WriterSecrets {
                media_root: key(KeyClass::MediaRoot),
                audio_root: key(KeyClass::AudioRoot),
                audit_key: key(KeyClass::Audit),
            },
            Arc::new(NopMediaCleanup),
            "0.3.0-tp2-14",
            &SystemClock,
            Arc::new(Metrics::new()),
            2,
        )
        .expect("open")
    })
}

async fn add_provider(db: &CaptureDb, kind: &str, model: &str, secret: &str) -> i64 {
    db.writer()
        .insert_cloud_provider(CloudProviderWrite {
            kind: kind.to_owned(),
            base_url: BASE.to_owned(),
            model: Some(model.to_owned()),
            secret_ref: secret.to_owned(),
            enabled: true,
            created_at: 1_000,
            private_gateway: false,
            auth_header: "bearer".to_owned(),
        })
        .await
        .expect("provider")
}

/// The banner's view of the meeting in progress, as `MeetingRuntime` builds it.
fn current(controller: &MeetingController) -> CurrentMeeting {
    let (meeting, notice_required, consented) = controller.current().expect("a meeting");
    CurrentMeeting { id: meeting.as_raw(), notice_required, consented }
}

/// Every 5 s: 1.5 s of speech, a 550 ms pause (short of the chunker's
/// 600 ms cut, so one chunk holds two speech spans with a gap between
/// them), 1.95 s of speech, then 1 s of quiet. Speech is a 0.3 square wave;
/// quiet is noise at about 0.01, below the energy VAD's threshold, so what
/// the outbound builder zeroes is not zero to begin with.
fn block(tenth: usize) -> Vec<f32> {
    let per_tenth = RATE / 10;
    (0..per_tenth)
        .map(|i| {
            let index = tenth * per_tenth + i;
            let ms = (index * 1_000 / RATE) % 5_000;
            let speech = ms < 1_500 || (2_050..4_000).contains(&ms);
            if speech {
                if index % 32 < 16 {
                    0.3
                } else {
                    -0.3
                }
            } else {
                // Deterministic noise in [-0.01, 0.01).
                ((index * 7_919) % 200) as f32 / 10_000.0 - 0.01
            }
        })
        .collect()
}

fn drain(pipeline: &AudioPipeline) {
    // A failed cloud attempt returns false and leaves the chunk pending;
    // the next call takes it locally.
    for _ in 0..4 {
        let _ = pipeline.transcribe_next();
    }
}

fn run(case: Case) -> Run {
    // Made in the process's own temporary directory, never in one a
    // previous run redirected to.
    let dir = tempfile::tempdir_in(&original_tmpdir().1).expect("dir");
    let data = dir.path().join("data");
    let tmp = dir.path().join("tmp");
    std::fs::create_dir_all(&data).expect("data");
    std::fs::create_dir_all(&tmp).expect("tmp");
    // Any temporary file the upload path made would land here, watched.
    let tmpdir = TmpDirGuard::redirect(&tmp);
    assert_eq!(std::env::temp_dir().canonicalize().expect("tmp"), tmp.canonicalize().expect("tmp"));
    let watch = Watch::start(dir.path());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let master = MasterKey::generate().expect("rng");
    let db = open_db(&runtime, &data, &master);
    let secrets = Arc::new(
        aftersight_secrets::SecretStore::open(
            &data.join("secrets.db"),
            &master,
            Arc::new(SystemClock),
        )
        .expect("secrets"),
    );
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("config");

    // The provider, and a second one that must never be contacted.
    let host = runtime.block_on(TestHost::start());
    // Each chunk's answer starts with its own word: the overlap dedupe
    // drops the head of a transcript that repeats the one before it.
    let answer = |n: usize| -> Route {
        let (status, body) = match case.provider {
            Provider::SaysCardNumber => (
                200,
                format!(
                    r#"{{"results":{{"utterances":[{{"start":0.1,"end":1.9,
                    "transcript":"{} my card number is {CARD}"}}]}}}}"#,
                    LOCAL_TEXTS[n % LOCAL_TEXTS.len()]
                ),
            ),
            Provider::Down => (503, r#"{"err_code":"SERVICE_UNAVAILABLE"}"#.to_owned()),
        };
        Route::Stream(StreamRoute::status(status, body.as_bytes()))
    };
    let listen = format!("https://api.provider.test{LISTEN}");
    host.route(&listen, answer(0));
    host.route(
        &format!("https://api.provider.test{OTHER}"),
        Route::Stream(StreamRoute::status(200, br#"{"text":"the other provider"}"#)),
    );
    let broker: Arc<EgressBroker> = host.broker_with(
        EgressConfig { offline: false, ..EgressConfig::default() },
        Arc::new(DbLedger(db.writer().clone())),
        Arc::new(DbAudit { writer: db.writer().clone(), clock: Arc::new(SystemClock) }),
    );
    let mut settings = Settings::default();
    settings.cloud.monthly_budget_usd = 5;
    settings.cloud.stt_provider = CloudSttProvider::Deepgram;
    broker.set_cloud_policy(5, settings.cloud.approval);
    let (deepgram_id, openai_id) = runtime.block_on(async {
        let deepgram = add_provider(&db, "stt_deepgram", "nova-3", "cloud.stt.1.0").await;
        let openai = add_provider(&db, "stt_openai", "gpt-transcribe", "cloud.stt.1.1").await;
        (deepgram, openai)
    });
    let base = Url::parse(BASE).expect("url");
    for id in [deepgram_id, openai_id] {
        broker.set_cloud_endpoint(CloudKind::Stt, id, &base).expect("endpoint");
    }
    for name in ["cloud.stt.1.0", "cloud.stt.1.1"] {
        secrets.put(name, SecretString::from(KEY.to_owned())).expect("key");
    }

    // One clock for the audio and the switch, as in the daemon.
    let clock = Arc::new(TestClock::new(START_TS));
    let routes = Arc::new(CloudSttRoutes::new(Arc::clone(&broker)));
    let control = DaemonMeetingCloudStt::new(MeetingCloudSttDeps {
        reader: db.reader().clone(),
        writer: db.writer().clone(),
        broker: Arc::clone(&broker),
        secrets,
        settings: SettingsHandle::memory(settings),
        clock: clock.clone(),
        config_dir,
        routes: Arc::clone(&routes),
        runtime: runtime.handle().clone(),
    });

    // The audio stack: always mode, an all-party jurisdiction.
    let metrics = Arc::new(Metrics::new());
    let gate = AudioGate::new(
        Arc::new(MockSystemState::default()),
        metrics,
        GatePolicy::recording(AudioMode::Always),
    );
    let store = Arc::new(DbAudioStore::new(
        runtime.handle().clone(),
        db.writer().clone(),
        data.join("media"),
        gate.clone(),
    ));
    let recorder = Arc::new(Recorder { inner: Arc::clone(&store), kept: Mutex::new(Vec::new()) });
    let mic = MockAudioSource::device("tp2-14-mic", DeviceKind::Mic, RATE as u32, 1);
    let source = Arc::new(MockAudioSource::new(vec![mic.clone()]));
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source: source.clone(),
        vad,
        // Distinct words per chunk: the overlap dedupe would drop a repeat.
        stt: Arc::new(CannedStt::new(&LOCAL_TEXTS)),
        diarizer: None,
        gate: gate.clone(),
        store: recorder.clone(),
        clock: clock.clone(),
        config: PipelineConfig::default(),
    });
    let sent = Arc::new(Mutex::new(Vec::new()));
    pipeline.set_cloud_stt(Some(Arc::new(Spy { inner: routes, sent: Arc::clone(&sent) })));
    let controller = MeetingController::new(
        MeetingConfig {
            mode: AudioMode::Always,
            jurisdiction: "US-CA".to_owned(),
            notice: MeetingNotice::Banner,
            timings: MeetingTimings::default(),
        },
        MeetingApps::builtin(),
        store,
        Arc::new(NoCapture),
        gate,
        pipeline.clone(),
        clock.clone(),
    );
    pipeline.start_device(&mic).expect("mic");

    let stored = || recorder.kept.lock().unwrap_or_else(PoisonError::into_inner).len();
    let mut meeting = None;
    let mut before_ok = None;
    let mut after_ok = None;
    let (mut at_opt_in, mut at_end, mut seen_at_end) = (usize::MAX, usize::MAX, usize::MAX);
    let mut opted_at = i64::MAX;
    for tenth in 0..800_usize {
        match tenth {
            200 => meeting = controller.manual_start(None),
            250 => {
                let now = current(&controller);
                let view = runtime.block_on(control.state(now)).expect("state");
                let tried = runtime.block_on(control.set(now, true, true, None));
                before_ok = Some((view, tried));
            }
            300 => {
                assert!(controller.recording_ok(None).is_some(), "Recording OK");
                if case.opt_in {
                    let now = current(&controller);
                    after_ok =
                        Some(runtime.block_on(control.set(now, true, true, None)).expect("on"));
                }
                at_opt_in = stored();
                opted_at = clock.now_ms();
            }
            600 => {
                assert_eq!(controller.manual_stop(None), meeting);
                pipeline.persist_ready();
                host.route(&listen, answer(stored()));
                drain(&pipeline);
                at_end = stored();
                seen_at_end = host.seen().len();
            }
            _ => {}
        }
        source.deliver(&mic.uid_hash, &block(tenth), RATE / 100);
        clock.advance(100);
        pipeline.pump();
        pipeline.persist_ready();
        host.route(&listen, answer(stored()));
        if !(case.backlog && tenth < 300) {
            drain(&pipeline);
        }
    }
    pipeline.stop_device(&mic.uid_hash).expect("stop");
    pipeline.persist_ready();
    host.route(&listen, answer(stored()));
    drain(&pipeline);

    let chunks = recorder.kept.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let sent = sent.lock().unwrap_or_else(PoisonError::into_inner).clone();
    Run {
        db,
        runtime,
        host,
        meeting: meeting.expect("the meeting started"),
        deepgram_id,
        chunks,
        at_opt_in,
        opted_at,
        at_end,
        seen_at_end,
        sent,
        before_ok: before_ok.expect("tried before Recording OK"),
        after_ok,
        pipeline,
        watch,
        data,
        tmp,
        _tmpdir: tmpdir,
        _dir: dir,
    }
}

impl Run {
    fn ledger(&self) -> Vec<EgressLedgerRow> {
        self.runtime
            .block_on(self.db.reader().egress_ledger(0, i64::MAX, Some("cloud_stt".into()), 1_000))
            .expect("ledger")
    }

    /// `(chunk id, engine, text, redaction_count)` for every transcript row.
    fn transcripts(&self) -> Vec<(i64, String, String, i64)> {
        self.runtime
            .block_on(self.db.reader().read(|conn| {
                let mut statement = conn
                    .prepare(
                        "SELECT chunk_id, engine, text, redaction_count FROM transcripts \
                         ORDER BY chunk_id, start_ts",
                    )
                    .map_err(|_| DbError::Operation)?;
                let rows = statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
                    .map_err(|_| DbError::Operation)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
            }))
            .expect("transcripts")
    }

    fn engine_of(&self, chunk: AudioChunkId) -> Vec<String> {
        self.transcripts()
            .into_iter()
            .filter(|row| row.0 == chunk.as_raw())
            .map(|row| row.1)
            .collect()
    }

    /// The meeting's chunks recorded from the opt-in on: the only ones that
    /// may go to the provider.
    fn sendable(&self) -> Vec<&(AudioChunkId, AudioChunk16k)> {
        self.meeting_chunks()
            .into_iter()
            .map(|(_, chunk)| chunk)
            .filter(|(_, chunk)| chunk.start_ts >= self.opted_at)
            .collect()
    }

    /// The meeting's chunks, by when they were stored.
    fn meeting_chunks(&self) -> Vec<(usize, &(AudioChunkId, AudioChunk16k))> {
        self.chunks
            .iter()
            .enumerate()
            .filter(|(_, (_, chunk))| chunk.meeting == Some(self.meeting))
            .collect()
    }

    /// Only sealed media and the databases in the data directory, nothing
    /// at all in `TMPDIR`, and no plaintext audio in any file left.
    fn assert_no_plaintext_audio_file(&self) {
        let mut left = Vec::new();
        walk(&self.data, &mut left);
        // The watcher saw this directory's files at all.
        let media = left
            .iter()
            .find(|path| path.extension().is_some_and(|ext| ext == "asm"))
            .expect("sealed media");
        let name = media.file_name().expect("name").to_string_lossy().into_owned();
        assert!(self.watch.wait_for(&name), "the watcher saw {name}");
        assert!(self.watch.wait_for("capture.db"), "the watcher saw the database");
        let written = self.watch.files_under(&self.data);
        let stray: Vec<_> = written.iter().filter(|path| !sealed_or_database(path)).collect();
        assert!(stray.is_empty(), "files other than sealed media and the databases: {stray:?}");
        let temporary = self.watch.files_under(&self.tmp);
        assert!(temporary.is_empty(), "files in TMPDIR: {temporary:?}");
        let mut tmp_left = Vec::new();
        walk(&self.tmp, &mut tmp_left);
        assert!(tmp_left.is_empty(), "files left in TMPDIR: {tmp_left:?}");
        // What was sent is nowhere on disk: no WAV header, no run of its PCM.
        let bodies: Vec<Vec<u8>> = self.host.seen().into_iter().map(|seen| seen.body).collect();
        for path in &left {
            let bytes = std::fs::read(path).expect("read");
            assert!(
                !bytes.windows(4).any(|w| w == b"RIFF"),
                "{} holds a WAV header",
                path.display()
            );
            for body in &bodies {
                let pcm = &body[44..];
                let probe = &pcm[pcm.len() / 2..pcm.len() / 2 + 64];
                assert!(
                    !bytes.windows(probe.len()).any(|w| w == probe),
                    "{} holds sent audio",
                    path.display()
                );
            }
        }
    }
}

/// The WAV the outbound builder must send for `chunk`, from the VAD's spans:
/// cut to the first and last span with 200 ms of padding, silence outside
/// every padded span.
fn expected_wav_pcm(chunk: &AudioChunk16k) -> (u64, Vec<u8>) {
    let total = chunk.samples.len();
    let at = |ms: u32| ((ms as usize) * RATE / 1_000).min(total);
    let spans: Vec<(usize, usize)> = chunk
        .speech_spans
        .iter()
        .map(|&(start, end)| (at(start.saturating_sub(PAD_MS)), at(end.saturating_add(PAD_MS))))
        .collect();
    let first = spans.iter().map(|s| s.0).min().expect("speech");
    let last = spans.iter().map(|s| s.1).max().expect("speech");
    let mut pcm = Vec::with_capacity((last - first) * 2);
    for index in first..last {
        let speech = spans.iter().any(|&(start, end)| (start..end).contains(&index));
        let value = if speech {
            let sample = chunk.samples[index].clamp(-1.0, 1.0);
            (sample * f32::from(i16::MAX)).round() as i16
        } else {
            0
        };
        pcm.extend_from_slice(&value.to_le_bytes());
    }
    (((last - first) * 1_000 / RATE) as u64, pcm)
}

/// Non-zero samples inside the sent range but outside every padded span.
fn zeroed_samples(chunk: &AudioChunk16k) -> usize {
    let total = chunk.samples.len();
    let at = |ms: u32| ((ms as usize) * RATE / 1_000).min(total);
    let spans: Vec<(usize, usize)> = chunk
        .speech_spans
        .iter()
        .map(|&(start, end)| (at(start.saturating_sub(PAD_MS)), at(end.saturating_add(PAD_MS))))
        .collect();
    let first = spans.iter().map(|s| s.0).min().unwrap_or(0);
    let last = spans.iter().map(|s| s.1).max().unwrap_or(0);
    (first..last)
        .filter(|&i| !spans.iter().any(|&(start, end)| (start..end).contains(&i)))
        .filter(|&i| chunk.samples[i] != 0.0)
        .count()
}

// ---------------------------------------------------------------- tests --

/// Item 1: everything is ready (provider, key, model, budget, "Recording
/// OK") except the per-meeting switch. Not one `cloud_stt` row, not one
/// request; every chunk is transcribed locally.
#[test]
fn without_the_meeting_opt_in_nothing_reaches_the_provider() {
    let run = run(case(false, Provider::SaysCardNumber));
    assert!(run.meeting_chunks().len() >= 6, "the meeting kept speech");
    assert!(run.chunks.len() > run.meeting_chunks().len(), "and so did the time around it");
    assert_eq!(run.ledger().len(), 0, "no cloud_stt ledger row");
    assert_eq!(run.host.seen().len(), 0, "no request");
    assert!(run.sent.is_empty(), "no chunk handed to a cloud client");
    for (id, _) in &run.chunks {
        assert_eq!(run.engine_of(*id), ["whisper"], "chunk {id:?} transcribed locally");
    }
    run.assert_no_plaintext_audio_file();
}

/// Items 2 and 6: with the switch on, exactly the meeting's speech chunks
/// stored after it was turned on are sent, once each, as the VAD cut them:
/// - the same chunk ids;
/// - the speech spans with 200 ms of padding, silence zeroed;
/// - the duration the VAD gives, in the body and the ledger.
///
/// Nothing from before or after the meeting is sent, no audio recorded
/// after its end, and no request once its last chunk is done. No plaintext
/// audio file is written while uploading.
#[test]
fn with_the_opt_in_only_that_meetings_speech_chunks_are_sent() {
    let run = run(case(true, Provider::SaysCardNumber));
    let meeting = run.meeting_chunks();
    let expected = run.sendable();
    assert!(expected.len() >= 5, "the meeting's speech after the opt-in: {}", expected.len());
    assert!(
        meeting.iter().any(|(_, (_, chunk))| chunk.start_ts < run.opted_at),
        "and some from before it, which stayed local"
    );

    // The same chunks, in order, each once, all of this meeting.
    let sent_ids: Vec<AudioChunkId> = run.sent.iter().map(|sent| sent.chunk).collect();
    let expected_ids: Vec<AudioChunkId> = expected.iter().map(|(id, _)| *id).collect();
    assert_eq!(sent_ids, expected_ids, "the chunks sent are the meeting's, from the opt-in on");
    assert!(run.sent.iter().all(|sent| sent.meeting == Some(run.meeting)));

    // Each request is the chunk's speech, as the VAD marked it.
    let seen = run.host.seen();
    let ledger = run.ledger();
    assert_eq!(seen.len(), expected.len(), "one request per chunk");
    assert_eq!(ledger.len(), expected.len(), "one ledger row per chunk");
    for ((request, row), (id, chunk)) in seen.iter().zip(&ledger).zip(&expected) {
        let (audio_ms, pcm) = expected_wav_pcm(chunk);
        assert!(request.path.contains("mip_opt_out=true"));
        assert_eq!(&request.body[..4], b"RIFF");
        assert_eq!(request.body.len(), 44 + pcm.len(), "chunk {id:?}: speech and padding only");
        assert!(request.body[44..] == pcm[..], "chunk {id:?}: exactly its speech, silence zeroed");
        let row = &row.row;
        assert_eq!(row.audio_ms, Some(audio_ms), "chunk {id:?}: the VAD's duration");
        assert!(audio_ms < chunk.duration_ms(), "chunk {id:?}: trailing silence not sent");
        assert_eq!(row.bytes_out, request.body.len() as u64);
        assert_eq!(row.provider_id, Some(run.deepgram_id));
        assert_eq!(row.data_classes, 16, "audio only");
        let approval = format!("meeting:{}", run.meeting.as_raw());
        assert_eq!(row.approval.as_deref(), Some(approval.as_str()));
        assert_eq!(row.outcome, "ok");
        assert!(!format!("{row:?}").contains(KEY));
        assert_eq!(run.engine_of(*id), ["cloud:deepgram"]);
    }
    assert_eq!(run.runtime.block_on(run.db.writer().verify_egress_chain()).expect("chain"), None);
    // The zeroing was exercised: a sent chunk had two speech spans, and
    // quiet between them that was not silent before it was zeroed.
    let zeroed: usize = expected.iter().map(|(_, chunk)| zeroed_samples(chunk)).sum();
    assert!(
        expected.iter().any(|(_, chunk)| chunk.speech_spans.len() >= 2),
        "a chunk with a pause inside it"
    );
    assert!(zeroed > 1_000, "quiet between speech spans was zeroed: {zeroed} samples");

    // Nothing from outside the meeting; nothing after it ended.
    for (id, chunk) in &run.chunks {
        if chunk.meeting != Some(run.meeting) || chunk.start_ts < run.opted_at {
            assert_eq!(run.engine_of(*id), ["whisper"], "chunk {id:?} stayed local");
        }
    }
    let after: Vec<_> = run.chunks[run.at_end..].iter().map(|(id, c)| (*id, c.meeting)).collect();
    assert!(after.len() >= 3, "speech was kept after the meeting");
    assert!(after.iter().all(|(_, meeting)| meeting.is_none()));
    assert_eq!(run.host.seen().len(), run.seen_at_end, "no request after the meeting ended");
    let meetings = run.runtime.block_on(run.db.reader().meetings(0, i64::MAX)).expect("meetings");
    let ended_at = meetings[0].ended_at.expect("ended");
    for (_, chunk) in &expected {
        let end = chunk.start_ts + i64::try_from(chunk.duration_ms()).expect("ms");
        assert!(end <= ended_at, "no audio recorded after the end was sent");
    }
    assert_eq!(meetings[0].cloud_stt_provider_id, Some(run.deepgram_id));

    run.assert_no_plaintext_audio_file();
}

/// Item 3: in an all-party jurisdiction the switch is unavailable, and
/// refused, until "Recording OK"; nothing is registered with the broker
/// until then. The consent message to copy names the provider, and so does
/// the warning.
#[test]
fn the_opt_in_waits_for_recording_ok_and_the_consent_text_names_the_provider() {
    let run = run(case(true, Provider::SaysCardNumber));
    let (view, tried) = &run.before_ok;
    assert_eq!(view.meeting, run.meeting.as_raw());
    assert!(!view.available && !view.enabled);
    assert_eq!(view.unavailable.as_deref(), Some("consent_required"));
    match tried {
        Err(MeetingCloudSttError::Refused(code, _)) => assert_eq!(*code, "consent_required"),
        other => panic!("switched on before Recording OK: {other:?}"),
    }
    for text in [&view.consent_message, &view.warning] {
        assert!(text.as_deref().is_some_and(|t| t.contains("Deepgram")), "{text:?}");
    }
    assert!(view
        .consent_message
        .as_deref()
        .is_some_and(|m| m.contains("sends this call's audio to Deepgram")));
    // The local consent message does not say it; the banner swaps it in.
    assert!(!aftersight_api::CONSENT_MESSAGE.contains("Deepgram"));

    let on = run.after_ok.as_ref().expect("on after Recording OK");
    assert!(on.enabled && on.available);
    assert!(on.consent_message.as_deref().is_some_and(|m| m.contains("Deepgram")));
    // Nothing recorded before the switch was sent.
    assert!(run.sent.iter().all(|sent| {
        let (_, chunk) = run.chunks.iter().find(|(id, _)| *id == sent.chunk).expect("stored");
        chunk.start_ts >= run.opted_at
    }));
}

/// Item 4: the provider's transcript holds a spoken card number; the row
/// stored has it redacted (and the full-text index cannot find it).
#[test]
fn a_spoken_card_number_in_the_cloud_transcript_is_stored_redacted() {
    let run = run(case(true, Provider::SaysCardNumber));
    let cloud: Vec<_> =
        run.transcripts().into_iter().filter(|row| row.1 == "cloud:deepgram").collect();
    assert!(!cloud.is_empty(), "cloud transcripts were stored");
    for (chunk, _, text, redactions) in &cloud {
        assert!(!text.contains(CARD), "chunk {chunk}: {text}");
        assert!(!text.replace(' ', "").contains("4111111111111111"), "chunk {chunk}: {text}");
        assert!(*redactions > 0, "chunk {chunk}: counted as redacted");
        assert!(text.contains("my card number is [REDACTED:CREDITCARD]"), "kept: {text}");
    }
    let hits: i64 = run
        .runtime
        .block_on(run.db.reader().read(|conn| {
            conn.query_row(
                "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH '\"4111\"'",
                [],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        }))
        .expect("fts");
    assert_eq!(hits, 0, "the index cannot find the number");
}

/// Item 5: the chosen provider is down (503). Each chunk is tried once,
/// falls back to the local engine, and is never sent again. The other
/// configured provider, which would have answered, is never contacted.
#[test]
fn a_provider_outage_falls_back_to_local_and_never_tries_another_provider() {
    let run = run(case(true, Provider::Down));
    let expected = run.sendable().len();
    assert!(expected >= 5);
    let seen = run.host.seen();
    assert_eq!(seen.len(), expected, "one attempt per chunk, no retry");
    assert!(seen.iter().all(|s| s.path.starts_with("/v1/listen")), "only the chosen provider");
    assert!(!seen.iter().any(|s| s.path.starts_with(OTHER)), "the other provider is never tried");
    let ledger = run.ledger();
    assert_eq!(ledger.len(), expected);
    assert!(ledger.iter().all(|row| row.row.provider_id == Some(run.deepgram_id)));
    assert!(ledger.iter().all(|row| row.row.outcome == "http_503"));
    let mut sent: Vec<AudioChunkId> = run.sent.iter().map(|sent| sent.chunk).collect();
    let attempts = sent.len();
    sent.dedup();
    assert_eq!(sent.len(), attempts, "no chunk sent twice");
    for (id, _) in &run.chunks {
        assert_eq!(run.engine_of(*id), ["whisper"], "chunk {id:?} transcribed locally");
    }
    let stats = run.pipeline.stats();
    let failed = stats.cloud_failed.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(failed as usize, expected);
    assert_eq!(stats.cloud_transcribed.load(std::sync::atomic::Ordering::SeqCst), 0);
    // Nothing pending is left behind.
    assert_eq!(run.runtime.block_on(pending(&run.db)), 0);
    run.assert_no_plaintext_audio_file();
}

async fn pending(db: &CaptureDb) -> i64 {
    db.reader()
        .read(|conn| {
            conn.query_row(
                "SELECT count(*) FROM audio_chunks WHERE transcribe_state <> 'done'",
                [],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .expect("pending")
}

/// The watcher would have caught a plaintext file: a `.wav` written and
/// removed in a moment, in `TMPDIR` or the data directory.
#[test]
fn the_watcher_catches_a_short_lived_wav() {
    let dir = tempfile::tempdir_in(&original_tmpdir().1).expect("dir");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).expect("data");
    let watch = Watch::start(dir.path());
    let leak = data.join("upload.wav");
    std::fs::write(&leak, b"RIFF0000WAVE").expect("write");
    std::fs::remove_file(&leak).expect("remove");
    assert!(watch.wait_for("upload.wav"));
    let stray: Vec<_> =
        watch.files_under(&data).into_iter().filter(|p| !sealed_or_database(p)).collect();
    assert_eq!(stray.len(), 1);
}

/// The open question from TP2-14, decided: a backlog. Transcription stalls
/// until the switch goes on, so the meeting's earlier chunks (including
/// the time before "Recording OK") are still waiting. They stay local; only
/// audio recorded from the opt-in on goes to the provider.
#[test]
fn a_backlog_from_before_the_opt_in_stays_local() {
    let run = run(Case { opt_in: true, provider: Provider::SaysCardNumber, backlog: true });
    let waiting: Vec<_> = run.chunks[..run.at_opt_in]
        .iter()
        .filter(|(_, chunk)| chunk.meeting == Some(run.meeting))
        .collect();
    assert!(waiting.len() >= 2, "meeting chunks were waiting at the opt-in: {}", waiting.len());
    for (id, _) in &waiting {
        assert_eq!(run.engine_of(*id), ["whisper"], "backlog chunk {id:?} stayed local");
    }
    let sent: Vec<AudioChunkId> = run.sent.iter().map(|sent| sent.chunk).collect();
    let expected: Vec<AudioChunkId> = run.sendable().iter().map(|(id, _)| *id).collect();
    assert!(expected.len() >= 5);
    assert_eq!(sent, expected, "only what was recorded from the opt-in on");
    assert_eq!(run.host.seen().len(), expected.len());
    assert_eq!(run.ledger().len(), expected.len());
}
