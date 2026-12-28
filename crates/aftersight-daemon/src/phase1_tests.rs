//! Testing P1-23: the daemon's Phase 1 wiring over mocks.
//!
//! Real parts: the encrypted database and writer, the audio pipeline and
//! store (`DbAudioStore`, ASM1 files), the audio host and supervisor, the
//! microphone supervisor, the indexer, the model store with a test-signed
//! manifest, the LLM health probe against a closed loopback port, the crash
//! log and the panic hook. Mocks: the microphone (`MockAudioSource` and a
//! platform snapshot), the VAD (energy) and speech to text (canned, held or
//! panicking), the clock, and free disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_api::AudioControls;
use aftersight_audio::mock::{CannedStt, EnergyVad, MockAudioSource, MockSystemState};
use aftersight_audio::{
    AudioChunk16k, AudioDeviceInfo, AudioError, DeviceKind, MeetingSignalSource, SttEngine,
    SttOptions, TranscriptSegment, VadFactory,
};
use aftersight_capture::CaptureState;
use aftersight_config::{AudioMode, Settings};
use aftersight_core::{
    AudioReason, AudioState, Clock, HealthReport, HealthState, IndexReason, LlmReason, LlmState,
    Metrics, TestClock,
};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, ConsentKind, NopMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};
use aftersight_governor::Governor;
use aftersight_models::{
    CancellationToken, InstallReason, Manifest, ModelId, ModelStore, NoProgress,
};
use aftersight_models_testkit::{
    sign_test_manifest, test_manifest_key, FileRoute, Route, TestHost,
};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, watch};

use crate::audio_runtime::{
    AudioEngines, AudioPlatform, BrowserUrls, MicPermission, MicPlatform, MicSnapshot, Wake,
};
use crate::audio_supervisor::{StartBlock, TRANSCRIBE_LAG_MS};
use crate::phase1::{AudioBackend, AudioHost, AudioHostParts, BootDevices, TickInputs};
use crate::shutdown::{shutdown_plan, ShutdownPhase};
use crate::supervisor::{Supervisor, DISK_FULL_BYTES, DISK_LOW_BYTES, DISK_LOW_CLEAR_BYTES};

const T0: i64 = 1_797_000_000_000;
const RATE: u32 = 16_000;
const GB: u64 = 1024 * 1024 * 1024;
const SPOKEN: &str = "the quarterly numbers are ready";

// ---------------------------------------------------------------------------
// Fakes.
// ---------------------------------------------------------------------------

struct Platform {
    snapshot: Mutex<MicSnapshot>,
}

impl MicPlatform for Platform {
    fn snapshot(&self, _: Instant) -> Option<MicSnapshot> {
        Some(self.snapshot.lock().expect("lock").clone())
    }
}

/// No meeting app runs.
struct NoSignals;

impl MeetingSignalSource for NoSignals {
    fn poll(&mut self) -> aftersight_audio::MeetingSignals {
        aftersight_audio::MeetingSignals::default()
    }
}

/// Speech to text that crashes, on the governor's STT thread.
struct PanicStt;

impl SttEngine for PanicStt {
    fn name(&self) -> &'static str {
        "panic"
    }

    fn transcribe(
        &self,
        _: &AudioChunk16k,
        _: &SttOptions,
        _: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError> {
        panic!("mock speech to text crashed");
    }
}

/// The platform side of audio over mocks.
struct MockBackend {
    authorized: bool,
    /// Why the platform cannot record (Linux without `PipeWire`).
    unavailable: Option<StartBlock>,
    /// Engines from the model store through the real loader (to see a
    /// missing model), or the mock engines.
    real_models: bool,
    stt: Arc<dyn SttEngine>,
    source: Arc<MockAudioSource>,
    devices: Vec<AudioDeviceInfo>,
    builds: AtomicU64,
}

impl AudioBackend for MockBackend {
    fn microphone_authorized(&self) -> bool {
        self.authorized
    }

    fn engines(
        &self,
        models: Option<&ModelStore>,
        settings: &Settings,
    ) -> Result<AudioEngines, StartBlock> {
        if self.real_models {
            let models = models.ok_or(StartBlock::ModelsUnavailable)?;
            return crate::audio_boot::load_engines(models, settings);
        }
        let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
        Ok(AudioEngines {
            vad,
            stt: Arc::clone(&self.stt),
            smallest_stt: None,
            diarizer: None,
            stt_fallback: false,
        })
    }

    fn unavailable(&self) -> Option<StartBlock> {
        self.unavailable
    }

    fn devices(&self, _: &Path, _: &Settings, _: BrowserUrls) -> Option<BootDevices> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        Some(BootDevices {
            platform: AudioPlatform {
                mic_source: Arc::clone(&self.source) as Arc<dyn aftersight_audio::AudioSource>,
                mic_platform: Arc::new(Platform {
                    snapshot: Mutex::new(MicSnapshot {
                        permission: MicPermission::Authorized,
                        default_input: self.devices.first().map(|info| info.uid_hash),
                        devices: self.devices.clone(),
                        default_input_running: None,
                    }),
                }),
                mic_wake: Arc::new(Wake::default()),
                system: None,
            },
            signals: Box::new(NoSignals),
        })
    }
}

// ---------------------------------------------------------------------------
// The test daemon.
// ---------------------------------------------------------------------------

/// What one test daemon run shares across "restarts": the directories, the
/// master key and the clock.
struct Machine {
    _dir: tempfile::TempDir,
    root: PathBuf,
    /// The crash log and markers: `root/runtime`, or one shared by runs.
    runtime_dir: PathBuf,
    master: MasterKey,
    clock: Arc<TestClock>,
}

impl Machine {
    fn new() -> Self {
        Self::with_clock(T0)
    }

    fn with_clock(now_ms: i64) -> Self {
        let dir = tempfile::tempdir().expect("temp");
        let root = dir.path().to_path_buf();
        for sub in ["data", "runtime", "media"] {
            fs::create_dir_all(root.join(sub)).expect("dir");
        }
        Self {
            _dir: dir,
            runtime_dir: root.join("runtime"),
            root,
            master: MasterKey::generate().expect("rng"),
            clock: Arc::new(TestClock::new(now_ms)),
        }
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    fn runtime(&self) -> PathBuf {
        self.runtime_dir.clone()
    }

    fn media(&self) -> PathBuf {
        self.root.join("media")
    }

    fn open_db(&self) -> CaptureDb {
        // A restart can overlap the previous writer task leaving the lock.
        let started = Instant::now();
        loop {
            match self.open_db_once() {
                Ok(db) => return db,
                Err(aftersight_db::DbError::AlreadyRunning)
                    if started.elapsed() < Duration::from_secs(5) =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("db: {err}"),
            }
        }
    }

    fn open_db_once(&self) -> Result<CaptureDb, aftersight_db::DbError> {
        let key = |class| derive_key(&self.master, class, b"").expect("key");
        CaptureDb::open(
            &self.data(),
            &key(KeyClass::Db),
            WriterSecrets {
                media_root: key(KeyClass::MediaRoot),
                audio_root: key(KeyClass::AudioRoot),
                audit_key: key(KeyClass::Audit),
            },
            Arc::new(NopMediaCleanup),
            "0.1.0-test",
            self.clock.as_ref(),
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
    }
}

/// One daemon process: the database, the health report (with the screen
/// supervisor's section on top, as `boot_mac` publishes it), and the audio
/// host over a mock backend.
struct Daemon {
    db: CaptureDb,
    clock: Arc<TestClock>,
    health: watch::Sender<HealthReport>,
    source: Arc<MockAudioSource>,
    device: AudioDeviceInfo,
    backend: Arc<MockBackend>,
    host: AudioHost,
    settings: Settings,
    resumes: u64,
    indexer_paused: Arc<Mutex<Vec<bool>>>,
}

struct Options {
    settings: Settings,
    authorized: bool,
    unavailable: Option<StartBlock>,
    real_models: bool,
    models: Option<Arc<ModelStore>>,
    stt: Arc<dyn SttEngine>,
    consent: bool,
}

fn audio_on(mode: AudioMode) -> Settings {
    let mut settings = Settings::default();
    settings.audio.enabled = true;
    settings.audio.mode = mode;
    settings
}

impl Options {
    fn always(stt: Arc<dyn SttEngine>) -> Self {
        Self {
            settings: audio_on(AudioMode::Always),
            authorized: true,
            unavailable: None,
            real_models: false,
            models: None,
            stt,
            consent: true,
        }
    }
}

impl Daemon {
    async fn start(machine: &Machine, options: Options) -> Self {
        let db = machine.open_db();
        if options.consent {
            db.writer()
                .record_consent_ack(
                    ConsentKind::AudioEnable,
                    &options.settings.consent.jurisdiction,
                    aftersight_config::AUDIO_NOTICE_VERSION,
                    machine.clock.now_ms(),
                )
                .await
                .expect("consent");
        }
        let screen = Supervisor::new(CaptureState::Running, 70).health(machine.clock.now_ms());
        let (health, _) = watch::channel(screen);
        let device = MockAudioSource::device("built-in-mic", DeviceKind::Mic, RATE, 1);
        let source = Arc::new(MockAudioSource::new(vec![device.clone()]));
        let backend = Arc::new(MockBackend {
            authorized: options.authorized,
            unavailable: options.unavailable,
            real_models: options.real_models,
            stt: options.stt,
            source: Arc::clone(&source),
            devices: vec![device.clone()],
            builds: AtomicU64::new(0),
        });
        let (events, _) = broadcast::channel(64);
        let mut host = AudioHost::new(
            AudioHostParts {
                data_dir: machine.data(),
                runtime_dir: machine.runtime(),
                media_dir: machine.media(),
                writer: db.writer().clone(),
                reader: db.reader().clone(),
                metrics: Arc::new(Metrics::new()),
                governor: Some(Governor::standalone()),
                system: Arc::new(MockSystemState::default()),
                models: options.models,
                controls: AudioControls::new(None),
                urls: BrowserUrls::default(),
                events,
                health: Some(health.clone()),
                clock: Arc::clone(&machine.clock) as Arc<dyn Clock>,
                backend: Arc::clone(&backend) as Arc<dyn AudioBackend>,
                resumes: 0,
                cloud_stt: None,
            },
            &options.settings,
        );
        let _ = host.start(&options.settings).await;
        Self {
            db,
            clock: Arc::clone(&machine.clock),
            health,
            source,
            device,
            backend,
            host,
            settings: options.settings,
            resumes: 0,
            indexer_paused: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn mic(&self) -> aftersight_audio::AudioDeviceId {
        self.device.uid_hash
    }

    fn report(&self) -> HealthReport {
        self.health.borrow().clone()
    }

    fn audio(&self) -> (AudioState, Vec<AudioReason>) {
        let report = self.report();
        let audio = report.audio.expect("the audio section is published");
        (audio.state, audio.reasons)
    }

    /// One supervisor tick at the current test time.
    async fn tick(&mut self, disk: Option<u64>) {
        let log = Arc::clone(&self.indexer_paused);
        let pause = move |paused: bool| log.lock().expect("lock").push(paused);
        self.host
            .tick(
                &self.settings,
                TickInputs {
                    now_ms: self.clock.now_ms(),
                    paused: false,
                    disk_free_bytes: disk,
                    resumes: self.resumes,
                },
                &pause,
            )
            .await;
        self.host.settle().await;
    }

    /// Advances the clock a second and ticks, as the daemon loop does.
    async fn second(&mut self, disk: Option<u64>) {
        self.clock.advance(1_000);
        self.tick(disk).await;
    }

    async fn wait_until(&self, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn started_at(&self) -> Option<i64> {
        self.host.stack()?.devices().into_iter().find_map(|device| device.started_at)
    }

    /// `ms` of speech then 1 s of silence: one chunk is cut.
    fn speak(&self, ms: u32) {
        self.source.deliver(&self.mic(), &speech(ms), 160);
        self.source.deliver_silence(&self.mic(), 1_000, 160);
    }

    async fn transcripts(&self) -> Vec<String> {
        self.db
            .reader()
            .transcripts_for_index(0, 100)
            .await
            .expect("transcripts")
            .into_iter()
            .map(|row| row.text)
            .collect()
    }

    /// A little silence at the current time, read before the next tick, so
    /// a test that moves the clock sees no stall.
    async fn feed(&self) {
        let now = self.clock.now_ms();
        self.source.deliver_silence(&self.mic(), 100, 160);
        self.wait_until("the buffer to be read", |d| {
            d.host.stack().is_some_and(|stack| {
                stack
                    .devices()
                    .iter()
                    .any(|device| device.last_buffer_at.is_some_and(|at| at >= now))
            })
        })
        .await;
    }

    async fn backlog(&self) -> u64 {
        self.db.reader().transcribe_backlog().await.expect("backlog").chunks
    }
}

/// A square wave the energy VAD calls speech.
fn speech(ms: u32) -> Vec<f32> {
    let frames = usize::try_from(RATE / 1_000 * ms).expect("frames");
    (0..frames).map(|i| if (i / 16) % 2 == 0 { 0.3 } else { -0.3 }).collect()
}

fn assert_screen_running(report: &HealthReport) {
    assert_eq!(report.state, HealthState::Running, "screen capture is unaffected");
    assert!(
        report.reasons.is_empty(),
        "no screen reason from a Phase 1 failure: {:?}",
        report.reasons
    );
}

// ---------------------------------------------------------------------------
// Models: a test-signed manifest with the embedding model, installed and
// then damaged. No audio model is in it.
// ---------------------------------------------------------------------------

const E5_COMMIT: &str = "614241f622f53c4eeff9890bdc4f31cfecc418b3";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
        out
    })
}

/// Installs the embedding model from a local HTTPS host, then flips one
/// byte of its weights on disk.
async fn store_with_a_corrupt_embed_model(machine: &Machine) -> Arc<ModelStore> {
    let url = |name: &str| {
        format!(
            "https://huggingface.co/intfloat/multilingual-e5-small/resolve/{E5_COMMIT}/onnx/{name}"
        )
    };
    let mut weights = vec![0x08, 0x07, 0x12, 0x07];
    weights.extend((0..50_000_usize).map(|i| u8::try_from((i * 31 + 3) % 251).unwrap_or(0)));
    let tokenizer = b"{\"model\": {\"type\": \"Unigram\"}}".to_vec();
    let json = serde_json::to_vec(&serde_json::json!({
        "schema": 1,
        "models": [{
            "id": aftersight_embed::default_model_id(),
            "kind": "text_embed",
            "version": E5_COMMIT,
            "url": url("model.onnx"),
            "sha256": hex(&Sha256::digest(&weights)),
            "size_bytes": weights.len(),
            "licence": "MIT",
            "min_ram_mb": 64,
            "notes": "test model",
            "files": [{
                "name": "tokenizer.json",
                "url": url("tokenizer.json"),
                "sha256": hex(&Sha256::digest(&tokenizer)),
                "size_bytes": tokenizer.len()
            }]
        }]
    }))
    .expect("json");
    let manifest = Manifest::verify(&json, &sign_test_manifest(&json), &test_manifest_key())
        .expect("manifest");
    let host = TestHost::start().await;
    host.route(&url("model.onnx"), Route::File(FileRoute::new(weights)));
    host.route(&url("tokenizer.json"), Route::File(FileRoute::new(tokenizer)));
    let store = ModelStore::with_transport(
        &machine.data(),
        manifest,
        Arc::clone(&machine.clock) as Arc<dyn Clock>,
        host.transport(),
    )
    .expect("store")
    .with_disk_probe(Arc::new(|_: &Path| Ok(u64::MAX)));
    let id = ModelId::parse(aftersight_embed::default_model_id()).expect("id");
    let installed = store
        .download(&id, InstallReason::UserAction, &NoProgress, &CancellationToken::new())
        .await
        .expect("install");
    let weights_path = installed.path.primary().to_path_buf();
    let mut bytes = fs::read(&weights_path).expect("read");
    bytes[100] ^= 1;
    let mut permissions = fs::metadata(&weights_path).expect("meta").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o644);
    fs::set_permissions(&weights_path, permissions).expect("chmod");
    fs::write(&weights_path, bytes).expect("corrupt");
    // Start verifies every installed model once and logs the damage.
    crate::phase1::verify_installed(Arc::new(store)).await
}

/// A loopback port nothing listens on.
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr").port()
}

fn llm_on(settings: &mut Settings) {
    settings.llm.enabled = true;
    settings.llm.ollama_url = format!("http://127.0.0.1:{}", closed_port());
    settings.llm.model = Some("llama3.2:3b".to_owned());
    settings.llm.model_digest = Some(format!("sha256:{}", "ab".repeat(32)));
}

// ---------------------------------------------------------------------------
// 1. Each Phase 1 component failing at start.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    NoAudioModel,
    NoMicPermission,
    NoAudioServer,
    OllamaDown,
    EmbedModelCorrupt,
}

/// Starts the Phase 1 components in `startup_plan` order (model store,
/// governor, audio, meeting detector, indexer, LLM) with `failures`, and
/// returns the health report once each component has published.
async fn boot_with(failures: &[Failure]) -> HealthReport {
    let machine = Machine::new();
    let has = |failure| failures.contains(&failure);
    let corrupt_store = store_with_a_corrupt_embed_model(&machine).await;
    let mut settings = audio_on(AudioMode::Always);
    settings.search.semantic_enabled = true;
    if has(Failure::OllamaDown) {
        llm_on(&mut settings);
    }
    let mut options = Options::always(Arc::new(CannedStt::new(&[SPOKEN])));
    options.settings = settings.clone();
    options.authorized = !has(Failure::NoMicPermission);
    options.unavailable = has(Failure::NoAudioServer).then_some(StartBlock::NoAudioServer);
    options.real_models = has(Failure::NoAudioModel);
    options.models = Some(Arc::clone(&corrupt_store));
    let mut daemon = Daemon::start(&machine, options).await;

    let embed_ok = !has(Failure::EmbedModelCorrupt);
    if embed_ok {
        // Semantic search off: the indexer has nothing to fail on.
        settings.search.semantic_enabled = false;
    }
    let indexer = crate::indexer::IndexerRuntime::start(
        &settings,
        crate::indexer::IndexerDeps {
            models: Some(corrupt_store),
            reader: daemon.db.reader().clone(),
            writer: daemon.db.writer().clone(),
            clock: Arc::clone(&machine.clock) as Arc<dyn Clock>,
            governor: Some(Governor::standalone()),
            health: Some(daemon.health.clone()),
            searcher: None,
        },
    );
    let chat = crate::chat::DaemonChat::new(
        daemon.db.reader().clone(),
        Arc::new(aftersight_embed::HybridSearcher::new(
            daemon.db.reader().clone(),
            None,
            aftersight_embed::SearchConfig::default(),
        )),
        Some(Governor::standalone()),
        Arc::clone(&machine.clock) as Arc<dyn Clock>,
    );
    let _ = crate::phase1::publish_llm(&chat, &settings, Some(&daemon.health)).await;
    if !has(Failure::NoAudioModel) && !has(Failure::NoMicPermission) && !has(Failure::NoAudioServer)
    {
        daemon.wait_until("the microphone to open", |d| d.source.is_started(&d.mic())).await;
    }
    // A few supervisor ticks, as the daemon runs them.
    for _ in 0..3 {
        daemon.second(Some(100 * GB)).await;
    }
    daemon
        .wait_until("the index section", |daemon| {
            daemon.report().index.is_some_and(|index| index.reason.is_some())
        })
        .await;
    let report = daemon.report();
    indexer.stop().await;
    daemon.host.stop().await;
    report
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_phase1_failure_at_start_degrades_only_its_component() {
    // No speech-to-text or VAD model installed.
    let report = boot_with(&[Failure::NoAudioModel]).await;
    assert_screen_running(&report);
    let audio = report.audio.as_ref().expect("audio");
    assert_eq!(
        (audio.state, audio.reasons.clone()),
        (AudioState::Degraded, vec![AudioReason::ModelsUnavailable])
    );
    assert!(!report.components_healthy());

    // Microphone permission not granted: never asked from here.
    let report = boot_with(&[Failure::NoMicPermission]).await;
    assert_screen_running(&report);
    let audio = report.audio.as_ref().expect("audio");
    assert_eq!(
        (audio.state, audio.reasons.clone()),
        (AudioState::Degraded, vec![AudioReason::NoPermission])
    );

    // No audio server (Linux with PulseAudio only): checked last, never
    // prompts, and no device is built.
    let report = boot_with(&[Failure::NoAudioServer]).await;
    assert_screen_running(&report);
    let audio = report.audio.as_ref().expect("audio");
    assert_eq!(
        (audio.state, audio.reasons.clone()),
        (AudioState::Degraded, vec![AudioReason::NoAudioServer])
    );
    assert!(!report.components_healthy());

    // Ollama down.
    let report = boot_with(&[Failure::OllamaDown]).await;
    assert_screen_running(&report);
    let llm = report.llm.as_ref().expect("llm");
    assert_eq!((llm.state, llm.reason), (LlmState::Unavailable, Some(LlmReason::ProviderDown)));
    assert_eq!(report.audio.as_ref().expect("audio").state, AudioState::Running);
    assert!(!report.components_healthy());

    // The embedding model's weights changed on disk.
    let report = boot_with(&[Failure::EmbedModelCorrupt]).await;
    assert_screen_running(&report);
    let index = report.index.as_ref().expect("index");
    assert_eq!((index.running, index.reason), (false, Some(IndexReason::ModelCorrupt)));
    assert!(!report.components_healthy());

    // All four at once: still only their own sections.
    let report = boot_with(&[
        Failure::NoAudioModel,
        Failure::NoMicPermission,
        Failure::OllamaDown,
        Failure::EmbedModelCorrupt,
    ])
    .await;
    assert_screen_running(&report);
    // Permission is checked before models: the first reason is reported.
    assert_eq!(report.audio.as_ref().expect("audio").reasons, vec![AudioReason::NoPermission]);
    assert_eq!(report.llm.as_ref().expect("llm").reason, Some(LlmReason::ProviderDown));
    assert_eq!(report.index.as_ref().expect("index").reason, Some(IndexReason::ModelCorrupt));

    // Nothing failing: every section healthy.
    let report = boot_with(&[]).await;
    assert_screen_running(&report);
    assert_eq!(report.audio.as_ref().expect("audio").state, AudioState::Running);
    assert_eq!(report.index.as_ref().expect("index").reason, Some(IndexReason::Disabled));
    assert_eq!(report.llm.as_ref().expect("llm").state, LlmState::Disabled);
    assert!(report.components_healthy());
}

// ---------------------------------------------------------------------------
// 2. A stalled device.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_microphone_degrades_within_15_s_restarts_once_and_backs_off() {
    let machine = Machine::new();
    let mut daemon =
        Daemon::start(&machine, Options::always(Arc::new(CannedStt::new(&[SPOKEN])))).await;
    daemon.wait_until("the microphone to open", |d| d.source.is_started(&d.mic())).await;
    daemon.source.deliver(&daemon.mic(), &speech(200), 160);
    daemon
        .wait_until("a buffer", |d| {
            d.host.stack().is_some_and(|stack| {
                stack.devices().iter().any(|device| device.last_buffer_at.is_some())
            })
        })
        .await;
    daemon.tick(Some(100 * GB)).await;
    assert_eq!(daemon.audio(), (AudioState::Running, Vec::new()));
    let last_buffer = daemon.clock.now_ms();
    let first_start = daemon.started_at().expect("started");

    // No buffers from now on. Tick once a second, as the daemon does.
    let mut degraded_at = None;
    let mut restarts = Vec::new();
    let mut seen_start = first_start;
    for _ in 0..200 {
        daemon.second(Some(100 * GB)).await;
        let now = daemon.clock.now_ms();
        let (state, reasons) = daemon.audio();
        if degraded_at.is_none() && state == AudioState::Degraded {
            assert_eq!(reasons, vec![AudioReason::Stalled]);
            degraded_at = Some(now);
        }
        if let Some(start) = daemon.started_at() {
            if start != seen_start {
                restarts.push(start);
                seen_start = start;
            }
        }
    }
    let degraded_after = degraded_at.expect("degraded") - last_buffer;
    assert!(degraded_after <= 15_000, "degraded {degraded_after} ms after the last buffer");
    assert!(restarts.len() >= 3, "restarts {restarts:?}");
    // The first restart comes with the stall; then 30 s, then 60 s apart.
    assert_eq!(restarts[0], degraded_at.expect("degraded"), "one restart when the stall is seen");
    assert_eq!(restarts[1] - restarts[0], 30_000, "backoff starts at 30 s");
    assert_eq!(restarts[2] - restarts[1], 60_000, "and doubles");
    let (state, reasons) = daemon.audio();
    assert_eq!((state, reasons), (AudioState::Degraded, vec![AudioReason::Stalled]));
    assert_screen_running(&daemon.report());

    // Buffers again: running, and the backoff starts over.
    daemon.source.deliver(&daemon.mic(), &speech(100), 160);
    daemon
        .wait_until("buffers after the stall", |d| {
            d.host.stack().is_some_and(|stack| {
                stack
                    .devices()
                    .iter()
                    .any(|device| device.last_buffer_at.is_some_and(|at| at > last_buffer))
            })
        })
        .await;
    daemon.tick(Some(100 * GB)).await;
    assert_eq!(daemon.audio(), (AudioState::Running, Vec::new()));
    daemon.host.stop().await;
}

// ---------------------------------------------------------------------------
// 3. Transcription lag.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transcription_backlog_past_15_min_degrades_and_clears_when_drained() {
    let machine = Machine::new();
    let stt = Arc::new(CannedStt::new(&[SPOKEN]));
    stt.hold();
    let mut daemon =
        Daemon::start(&machine, Options::always(Arc::clone(&stt) as Arc<dyn SttEngine>)).await;
    daemon.wait_until("the microphone to open", |d| d.source.is_started(&d.mic())).await;
    daemon.speak(1_500);
    // The chunk is stored; speech to text is held, so it waits.
    let started = Instant::now();
    while daemon.backlog().await == 0 {
        assert!(started.elapsed() < Duration::from_secs(15), "no chunk stored");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    daemon.host.reread_backlog();
    daemon.feed().await;
    daemon.tick(Some(100 * GB)).await;
    assert_eq!(daemon.audio(), (AudioState::Running, Vec::new()), "a fresh backlog is fine");

    // 15 minutes and a second later: degraded, never healthy.
    daemon.clock.advance(TRANSCRIBE_LAG_MS + 1_000);
    daemon.host.reread_backlog();
    daemon.feed().await;
    daemon.tick(Some(100 * GB)).await;
    let report = daemon.report();
    let audio = report.audio.as_ref().expect("audio");
    assert!(audio.reasons.contains(&AudioReason::TranscriptionLag), "{:?}", audio.reasons);
    assert_eq!(audio.state, AudioState::Degraded);
    assert!(audio.transcribe_lag_ms.expect("lag") > TRANSCRIBE_LAG_MS);
    assert!(audio.transcribe_backlog >= 1);
    assert!(!report.components_healthy());
    assert_screen_running(&report);

    // Speech to text catches up: the reason clears.
    stt.release();
    let started = Instant::now();
    while daemon.backlog().await > 0 {
        assert!(started.elapsed() < Duration::from_secs(15), "the backlog did not drain");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(daemon.transcripts().await, vec![SPOKEN.to_owned()]);
    daemon.host.reread_backlog();
    daemon.feed().await;
    daemon.tick(Some(100 * GB)).await;
    let report = daemon.report();
    let audio = report.audio.as_ref().expect("audio");
    assert!(!audio.reasons.contains(&AudioReason::TranscriptionLag), "{:?}", audio.reasons);
    assert_eq!(audio.transcribe_backlog, 0);
    daemon.host.stop().await;
}

// ---------------------------------------------------------------------------
// 4. Disk pressure.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disk_pressure_narrows_audio_pauses_the_indexer_and_faults_at_2_gb() {
    let machine = Machine::new();
    let mut daemon =
        Daemon::start(&machine, Options::always(Arc::new(CannedStt::new(&[SPOKEN; 8])))).await;
    daemon.wait_until("the microphone to open", |d| d.source.is_started(&d.mic())).await;
    let mode = |daemon: &Daemon| daemon.report().audio.expect("audio").mode;
    let paused_log = |daemon: &Daemon| daemon.indexer_paused.lock().expect("lock").clone();

    // Plenty of disk: always mode, speech is kept.
    daemon.tick(Some(100 * GB)).await;
    assert_eq!(mode(&daemon), "always");
    daemon.speak(1_500);
    let started = Instant::now();
    while daemon.transcripts().await.is_empty() {
        assert!(started.elapsed() < Duration::from_secs(15), "speech not kept");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Below 5 GB: meetings only, indexer paused, still capturing.
    daemon.second(Some(DISK_LOW_BYTES - 1)).await;
    assert_eq!(mode(&daemon), "meetings_only");
    assert_eq!(paused_log(&daemon), vec![true]);
    let (state, reasons) = daemon.audio();
    assert_eq!((state, reasons), (AudioState::Degraded, vec![AudioReason::DiskLow]));
    assert_screen_running(&daemon.report());
    // Outside a meeting nothing is kept now.
    daemon.speak(1_500);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(daemon.transcripts().await.len(), 1, "no speech kept outside a meeting");

    // Hysteresis: back above 5 GB but under 6 GB stays low.
    daemon.second(Some(DISK_LOW_BYTES + GB / 2)).await;
    assert_eq!(mode(&daemon), "meetings_only");
    assert_eq!(paused_log(&daemon), vec![true], "no flapping");
    // 6 GB clears it.
    daemon.second(Some(DISK_LOW_CLEAR_BYTES)).await;
    assert_eq!(mode(&daemon), "always");
    assert_eq!(paused_log(&daemon), vec![true, false]);
    assert_eq!(daemon.audio().0, AudioState::Running);
    daemon.speak(1_500);
    let started = Instant::now();
    while daemon.transcripts().await.len() < 2 {
        assert!(started.elapsed() < Duration::from_secs(15), "speech not kept after recovery");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Below 2 GB: faulted, the microphone released.
    daemon.second(Some(DISK_FULL_BYTES - 1)).await;
    assert_eq!(daemon.audio(), (AudioState::Faulted, vec![AudioReason::DiskFull]));
    assert_eq!(paused_log(&daemon), vec![true, false, true]);
    daemon.wait_until("the microphone to be released", |d| !d.source.is_started(&d.mic())).await;
    // Freed again, a fault still waits for the user.
    daemon.second(Some(DISK_LOW_CLEAR_BYTES + GB)).await;
    assert_eq!(daemon.audio(), (AudioState::Faulted, vec![AudioReason::DiskFull]));
    assert!(!daemon.source.is_started(&daemon.mic()));
    // The user's resume (POST /v1/capture/resume) brings it back.
    daemon.resumes += 1;
    daemon.second(Some(DISK_LOW_CLEAR_BYTES + GB)).await;
    daemon.wait_until("the microphone to open again", |d| d.source.is_started(&d.mic())).await;
    daemon.source.deliver(&daemon.mic(), &speech(100), 160);
    daemon.clock.advance(100);
    daemon
        .wait_until("buffers after resume", |d| {
            d.host.stack().is_some_and(|stack| {
                stack.devices().iter().any(|device| device.last_buffer_at.is_some())
            })
        })
        .await;
    daemon.tick(Some(DISK_LOW_CLEAR_BYTES + GB)).await;
    assert_eq!(daemon.audio().0, AudioState::Running);
    assert_screen_running(&daemon.report());
    daemon.host.stop().await;
}

// ---------------------------------------------------------------------------
// 5. Shutdown mid-speech.
// ---------------------------------------------------------------------------

fn tmp_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            tmp_files(&path, out);
        } else if path.file_name().is_some_and(|name| name.to_string_lossy().contains(".tmp")) {
            out.push(path);
        }
    }
}

fn wal_bytes(data: &Path) -> u64 {
    fs::read_dir(data)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with("-wal"))
        .map(|entry| entry.metadata().map_or(0, |meta| meta.len()))
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_mid_speech_keeps_the_partial_chunk_and_transcribes_it_after_restart() {
    let machine = Machine::new();
    // Speech to text is busy when the stop comes: nothing finishes.
    let stt = Arc::new(CannedStt::new(&[SPOKEN]));
    stt.hold();
    let mut daemon =
        Daemon::start(&machine, Options::always(Arc::clone(&stt) as Arc<dyn SttEngine>)).await;
    daemon.wait_until("the microphone to open", |d| d.source.is_started(&d.mic())).await;
    // Mid-sentence: 2 s of speech and no silence after it.
    daemon.source.deliver(&daemon.mic(), &speech(2_000), 160);
    daemon
        .wait_until("the speech to be read", |d| {
            d.host.stack().is_some_and(|stack| {
                stack.devices().iter().any(|device| device.last_buffer_at.is_some())
            })
        })
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(daemon.backlog().await, 0, "no chunk is cut yet");

    // SIGTERM: the audio steps of `shutdown_plan`, then the writer's.
    let writer = daemon.db.writer().clone();
    for phase in shutdown_plan() {
        match phase {
            ShutdownPhase::StopAudioSources => {
                daemon.host.stop_sources().await;
                assert!(!daemon.source.is_started(&daemon.mic()), "devices released first");
            }
            ShutdownPhase::FlushChunker => daemon.host.flush_chunker().await,
            ShutdownPhase::StopStt => {
                // Speech to text stops after its current chunk: let it go.
                stt.release();
                daemon.host.stop_stt().await;
            }
            ShutdownPhase::FlushWriter | ShutdownPhase::CheckpointWal => {
                writer.flush_and_checkpoint().await.expect("flush");
            }
            ShutdownPhase::StopTriggers | ShutdownPhase::Drain | ShutdownPhase::EndSession => {}
        }
    }
    let pending = daemon.db.reader().transcribe_backlog().await.expect("backlog");
    assert_eq!(pending.chunks, 1, "the partial chunk was stored and waits for speech to text");
    assert!(daemon.transcripts().await.is_empty(), "not transcribed before the stop");
    daemon.host.stop().await;
    drop(writer);
    drop(daemon);

    let mut leftovers = Vec::new();
    tmp_files(&machine.root, &mut leftovers);
    assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    assert_eq!(wal_bytes(&machine.data()), 0, "the WAL was checkpointed");

    // Restart: the pending chunk is transcribed (pending -> done).
    machine.clock.advance(60_000);
    let daemon =
        Daemon::start(&machine, Options::always(Arc::new(CannedStt::new(&[SPOKEN])))).await;
    let started = Instant::now();
    while daemon.backlog().await > 0 {
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the pending chunk was not transcribed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(daemon.transcripts().await, vec![SPOKEN.to_owned()]);
    let mut daemon = daemon;
    daemon.host.stop().await;
}

// ---------------------------------------------------------------------------
// 6. A crash loop inside speech to text.
// ---------------------------------------------------------------------------

const CRASH_CHILD: &str = "AFTERSIGHT_TEST_CRASH_CHILD_ROOT";
const CRASH_RUNTIME: &str = "AFTERSIGHT_TEST_CRASH_CHILD_RUNTIME";

/// One daemon process whose speech to text panics. Run by the next test in
/// a child process (the panic hook exits the process).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a child process of the crash-loop test"]
async fn crash_child() {
    let Ok(root) = std::env::var(CRASH_CHILD) else {
        return;
    };
    let root = PathBuf::from(root);
    let Ok(runtime) = std::env::var(CRASH_RUNTIME) else {
        return;
    };
    let runtime = PathBuf::from(runtime);
    crate::panic::install_panic_hook();
    let _ = crate::crash::note_start(&runtime, aftersight_core::SystemClock.now_ms());
    crate::panic::record_crash_sites_in(runtime.clone());
    let machine = Machine::at(root, runtime.clone());
    let daemon = Daemon::start(&machine, Options::always(Arc::new(PanicStt))).await;
    daemon.wait_until("the microphone to open", |d| d.source.is_started(&d.mic())).await;
    daemon.speak(1_500);
    // The hook exits the process; reaching the end is a failure.
    tokio::time::sleep(Duration::from_secs(20)).await;
    panic!("speech to text never ran");
}

impl Machine {
    /// A machine over an existing directory (the crash child). The key is
    /// new; the child's database is its own.
    fn at(root: PathBuf, runtime_dir: PathBuf) -> Self {
        for sub in ["data", "media"] {
            fs::create_dir_all(root.join(sub)).expect("dir");
        }
        Self {
            _dir: tempfile::tempdir().expect("temp"),
            root,
            runtime_dir,
            master: MasterKey::generate().expect("rng"),
            clock: Arc::new(TestClock::new(aftersight_core::SystemClock.now_ms())),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_crashes_in_speech_to_text_disable_audio_and_screen_runs() {
    let parent = tempfile::tempdir().expect("temp");
    let runtime = parent.path().join("runtime");
    let exe = std::env::current_exe().expect("test binary");
    for attempt in 0..3 {
        // Each crash is its own process, with its own data directory.
        let root = parent.path().join(format!("run-{attempt}"));
        fs::create_dir_all(&root).expect("root");
        // The runtime directory (crash log) is shared, as on a real machine.
        fs::create_dir_all(&runtime).expect("runtime");
        let output = std::process::Command::new(&exe)
            .args(["phase1_tests::crash_child", "--exact", "--ignored", "--nocapture"])
            .env(CRASH_CHILD, &root)
            .env(CRASH_RUNTIME, &runtime)
            .output()
            .expect("child");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(101), "attempt {attempt}: {stderr}");
        assert!(stderr.contains("aftersightd panicked:"), "{stderr}");
        assert!(!stderr.contains(SPOKEN), "no captured content in the crash output");
    }
    let log = fs::read_to_string(runtime.join("supervisor.crashes")).unwrap_or_default();
    let classes: Vec<&str> =
        log.lines().filter_map(|line| line.split_whitespace().nth(1)).collect();
    assert_eq!(classes, vec!["audio", "audio"], "the fourth start records the third");

    // The fourth start: the screen gate lets capture run, audio stays off.
    let now = aftersight_core::SystemClock.now_ms();
    assert_eq!(
        crate::crash::note_start(&runtime, now).expect("start"),
        crate::crash::StartGate::Run,
        "screen capture is not held by audio crashes"
    );
    let mut machine = Machine::with_clock(now);
    machine.runtime_dir = runtime.clone();
    let mut daemon =
        Daemon::start(&machine, Options::always(Arc::new(CannedStt::new(&[SPOKEN])))).await;
    assert_eq!(daemon.audio(), (AudioState::Disabled, vec![AudioReason::CrashLoopAudio]));
    assert_eq!(daemon.backend.builds.load(Ordering::SeqCst), 0, "no device was built");
    assert!(!daemon.source.is_started(&daemon.mic()));
    assert_screen_running(&daemon.report());
    // Time alone does not bring audio back.
    for _ in 0..6 {
        daemon.second(Some(100 * GB)).await;
    }
    assert_eq!(daemon.audio(), (AudioState::Disabled, vec![AudioReason::CrashLoopAudio]));
    // The user's resume does.
    daemon.resumes += 1;
    daemon.second(Some(100 * GB)).await;
    daemon.wait_until("the microphone to open", |d| d.source.is_started(&d.mic())).await;
    assert_eq!(daemon.backend.builds.load(Ordering::SeqCst), 1);
    assert_eq!(
        crate::crash::audio_start_gate(&runtime, now).expect("gate"),
        crate::crash::AudioStartGate::Run
    );
    daemon.host.stop().await;
}
