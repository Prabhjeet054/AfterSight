//! The desktop daemon (macOS, Windows and Linux): every component started in
//! [`crate::startup_plan`] order, one supervisor loop over screen and audio,
//! and the shutdown in [`crate::shutdown_plan`] order (Phase 1 Prompt 23).
//!
//! What differs by OS is in `crate::os` (`os_mac.rs`, `os_win.rs`,
//! `os_linux.rs`): the trigger source and session state, the screen, text
//! and OCR sources, the permission sample, the backfill decoder, the audio
//! backend and the platform section of health.
//!
//! Screen capture is Phase 0's, unchanged. Each Phase 1 component (model
//! store, governor, audio, meeting detector, indexer, LLM) can fail without
//! stopping it: the failure is recorded, that component's health section
//! says why, and start goes on.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{
    serve, ApiConfig, ApiDeps, AudioControls, CaptureControl, PauseGate, SettingsHandle,
};
use aftersight_capture::{
    CaptureState, DbMediaSealer, DbWriterSink, FrameSink, MediaSealer, OcrEngine, Pipeline,
    PipelineConfig, ScreenSource, StopReason, SystemState, TextSource, Transition,
};
use aftersight_config::Settings;
use aftersight_core::{Clock, CoreError, LlmState, Metrics, SystemClock};
use aftersight_db::{CaptureDb, DbWriter};
use aftersight_fs::{disk_free_bytes, AppPaths};
use tokio::sync::broadcast;

use crate::audio_runtime::BrowserUrls;
use crate::boot::{clear_start_failure, open_stack, record_start_failure, OpenedDb};
use crate::chat::DaemonChat;
use crate::governor::GovernorRuntime;
use crate::indexer::{IndexerDeps, IndexerRuntime};
use crate::local_api::{ensure_cli_sessions, ensure_desktop_admin, AudioPause, UserPause};
use crate::os::{ScreenKit, Status, Triggers};
use crate::phase1::{publish_llm, verify_models, AudioHost, AudioHostParts, TickInputs};
use crate::report::{health_sender, publish_health, subscribe_health};
use crate::shutdown::{shutdown_plan, ShutdownPhase, DRAIN_LIMIT, STOP_REASON_SIGNAL};
use crate::startup::{Boot, PhaseOutcome, StartPhase};
use crate::supervisor::{Adjustments, Effect, Sample, Supervisor};

/// How often the LLM section is refreshed, in ticks: Ollama may be started
/// or stopped at any time.
const LLM_EVERY: u32 = 60;

/// A key store and the master key it opened, when the caller opened them
/// first (Linux waits for a passphrase or a locked keyring before this).
pub(crate) type OpenedKey = (Arc<dyn aftersight_platform::KeyStore>, aftersight_crypto::MasterKey);

/// Runs the daemon until a stop signal (SIGTERM or SIGINT; on Windows
/// Ctrl+C, console close, logoff or shutdown).
///
/// One function on purpose: the phases read top to bottom in start order.
#[allow(clippy::too_many_lines)]
pub(crate) async fn run(
    paths: &AppPaths,
    settings: &Settings,
    opened: Option<OpenedKey>,
) -> Result<(), CoreError> {
    let clock = SystemClock;
    let mut boot = Boot::new();

    // 1. Keys. An existing data directory never gets a new key (P2-04).
    let (keystore, master) = if let Some(opened) = opened {
        boot.record(StartPhase::Keys, PhaseOutcome::Started);
        opened
    } else {
        let keystore = crate::os::keystore(paths.data_dir());
        let deadline = std::time::Instant::now() + crate::boot::KEYSTORE_DEADLINE;
        match crate::boot::master_key(paths.data_dir(), &*keystore, deadline) {
            Ok(master) => {
                boot.record(StartPhase::Keys, PhaseOutcome::Started);
                (keystore, master)
            }
            Err((kind, err)) => {
                record_start_failure(paths.runtime_dir(), kind, None);
                boot.record(StartPhase::Keys, PhaseOutcome::Failed);
                return Err(err);
            }
        }
    };

    // 2. Database: opened and migrated, then the local sessions.
    let OpenedDb { db, writer, session, metrics, token_key, secrets, pseudonym_key } =
        match open_stack(paths, master, &clock).await {
            Ok(opened) => opened,
            Err(err) => {
                boot.record(StartPhase::Database, PhaseOutcome::Failed);
                return Err(err);
            }
        };
    let desktop = ensure_desktop_admin(&secrets, &writer, db.reader(), &token_key, &clock).await?;
    let sessions = ensure_cli_sessions(&secrets, &writer, db.reader(), &token_key, &clock)
        .await?
        .with_desktop(desktop);
    // The egress broker: the one way anything reaches the network (P2-11).
    let broker = crate::egress::build_broker(
        settings,
        paths.data_dir(),
        &writer,
        Arc::new(SystemClock),
        crate::egress::proxy_credentials(&secrets),
    );
    // Linux keeps `secrets.db` open for the portal's restore token; cloud
    // providers keep it for their API keys (P2-13).
    let secrets = Arc::new(secrets);
    #[cfg(not(feature = "cloud-providers"))]
    drop(pseudonym_key);
    boot.record(StartPhase::Database, PhaseOutcome::Started);
    let initial = if settings.capture.enabled {
        CaptureState::Running
    } else {
        CaptureState::Stopped(StopReason::Disabled)
    };
    let quality = u8::try_from(settings.capture.jpeg_quality).unwrap_or(70);
    publish_health(Supervisor::new(initial, quality).health(clock.now_ms()));
    let health = subscribe_health().ok_or(CoreError::api("health was not published"))?;

    // 3. Model store: the signed manifest and every installed model's hashes.
    let models = verify_models(
        paths.data_dir().to_path_buf(),
        Arc::new(SystemClock),
        crate::egress::model_transport(broker.as_ref()),
    )
    .await;
    boot.record(
        StartPhase::ModelStore,
        if models.is_some() { PhaseOutcome::Started } else { PhaseOutcome::Failed },
    );
    #[cfg(target_os = "linux")]
    crate::os::adopt(settings, Arc::clone(&secrets), models.clone());
    record_platform(settings, &writer, keystore.kind()).await;

    // 4. Governor.
    let governor = start_governor(settings, &metrics);
    boot.record(
        StartPhase::Governor,
        if governor.is_some() { PhaseOutcome::Started } else { PhaseOutcome::Failed },
    );

    // 5. Screen. The trigger source runs either way: audio reads lock and
    // pause from it.
    let gate = Arc::new(PauseGate::new());
    let (events, _hold) = broadcast::channel(64);
    let triggers = Arc::new(Triggers::start(settings));
    let system: Arc<dyn SystemState> =
        Arc::new(UserPause::new(Arc::clone(&triggers) as Arc<dyn SystemState>, Arc::clone(&gate)));
    let urls = BrowserUrls::default();
    let screen = settings.capture.enabled.then(|| {
        Screen::start(
            paths,
            settings,
            (&writer, &metrics),
            Arc::clone(&system),
            urls.clone(),
            events.clone(),
        )
    });
    boot.record(
        StartPhase::Screen,
        if screen.is_some() { PhaseOutcome::Started } else { PhaseOutcome::Skipped },
    );

    // 6. Audio, 7. the meeting detector.
    let controls = AudioControls::new(Some(Arc::new(crate::audio_consent::DaemonAudio::new(
        paths.data_dir().to_path_buf(),
        writer.clone(),
        Arc::new(SystemClock),
        broker.clone(),
    ))));
    // Cloud speech to text for opted-in meetings (P2-14): absent from a
    // local-only build.
    #[cfg(feature = "cloud-providers")]
    let cloud_stt_routes = broker
        .as_ref()
        .map(|broker| Arc::new(crate::cloud_stt::CloudSttRoutes::new(Arc::clone(broker))));
    #[cfg(feature = "cloud-providers")]
    let audio_cloud_stt = cloud_stt_routes
        .clone()
        .map(|routes| routes as Arc<dyn aftersight_audio::cloud::CloudSttRouter>);
    #[cfg(not(feature = "cloud-providers"))]
    let audio_cloud_stt = None;
    let mut audio = AudioHost::new(
        AudioHostParts {
            data_dir: paths.data_dir().to_path_buf(),
            runtime_dir: paths.runtime_dir().to_path_buf(),
            media_dir: paths.media_dir().to_path_buf(),
            writer: writer.clone(),
            reader: db.reader().clone(),
            metrics: Arc::clone(&metrics),
            governor: governor.as_ref().map(|runtime| Arc::clone(runtime.governor())),
            system: Arc::new(AudioPause(Arc::clone(&system))),
            models: models.clone(),
            controls: controls.clone(),
            urls,
            events: events.clone(),
            health: health_sender(),
            clock: Arc::new(SystemClock),
            backend: crate::os::audio_backend(),
            resumes: gate.resumes(),
            cloud_stt: audio_cloud_stt,
        },
        settings,
    );
    let (audio_outcome, meetings_outcome) = audio.start(settings).await;
    boot.record(StartPhase::Audio, audio_outcome);
    boot.record(StartPhase::MeetingDetector, meetings_outcome);

    // 8. Indexer (and the image-redaction backfill under the governor).
    let searcher = Arc::new(aftersight_embed::HybridSearcher::new(
        db.reader().clone(),
        None,
        aftersight_embed::SearchConfig::default(),
    ));
    let indexer = IndexerRuntime::start(
        settings,
        IndexerDeps {
            models: models.clone(),
            reader: db.reader().clone(),
            writer: writer.clone(),
            clock: Arc::new(SystemClock),
            governor: governor.as_ref().map(|runtime| Arc::clone(runtime.governor())),
            health: health_sender(),
            searcher: Some(Arc::clone(&searcher)),
        },
    );
    boot.record(
        StartPhase::Indexer,
        match (settings.search.semantic_enabled, governor.is_some()) {
            (false, _) => PhaseOutcome::Skipped,
            (true, true) => PhaseOutcome::Started,
            (true, false) => PhaseOutcome::Failed,
        },
    );
    let mut backfill = start_backfill(paths, settings, governor.as_ref(), &db, &writer);

    // 9. LLM. With `llm.enabled` on and a model pinned, Ollama is asked
    // (loopback only) whether it serves the pinned model; down is a reason,
    // not a failed start.
    #[cfg(feature = "cloud-providers")]
    let cloud_searcher = Arc::clone(&searcher);
    let chat = Arc::new(DaemonChat::new(
        db.reader().clone(),
        searcher,
        governor.as_ref().map(|runtime| Arc::clone(runtime.governor())),
        Arc::new(SystemClock),
    ));
    let llm = publish_llm(&chat, settings, health_sender().as_ref()).await;
    boot.record(
        StartPhase::Llm,
        match llm.state {
            LlmState::Disabled => PhaseOutcome::Skipped,
            LlmState::Unavailable => PhaseOutcome::Failed,
            LlmState::Ready | LlmState::Unconfigured => PhaseOutcome::Started,
        },
    );

    // 10. API.
    let settings_handle =
        SettingsHandle::persisted(settings.clone(), paths.config_dir().to_path_buf());
    // Grants, spend and preview events for the outbound pipeline (P2-12).
    let _cloud_tasks = broker.as_ref().map(|broker| {
        crate::cloud::attach(broker, &writer, db.reader(), settings_handle.clone(), events.clone())
    });
    let onboarding = Arc::new(crate::onboarding::DesktopOnboarding::new(
        settings_handle.clone(),
        writer.clone(),
        paths.media_dir().to_path_buf(),
        Arc::clone(&gate),
        Arc::clone(&metrics),
    ));
    let keystore_kind = keystore.kind();
    // Cloud chat providers (P2-13): absent from a local-only build.
    #[cfg(feature = "cloud-providers")]
    let cloud_providers = match broker.as_ref() {
        Some(broker) => {
            let providers = Arc::new(crate::cloud_chat::DaemonProviders::new(
                crate::cloud_chat::ProviderDeps {
                    reader: db.reader().clone(),
                    writer: writer.clone(),
                    broker: Arc::clone(broker),
                    secrets: Arc::clone(&secrets),
                    searcher: cloud_searcher,
                    clock: Arc::new(SystemClock),
                    pseudonym_key,
                    config_dir: paths.config_dir().to_path_buf(),
                },
            ));
            providers.load().await;
            Some(providers as Arc<dyn aftersight_api::CloudProviders>)
        }
        None => None,
    };
    #[cfg(not(feature = "cloud-providers"))]
    let cloud_providers: Option<Arc<dyn aftersight_api::CloudProviders>> = None;
    #[cfg(feature = "cloud-providers")]
    let meeting_cloud_stt = match (broker.as_ref(), cloud_stt_routes) {
        (Some(broker), Some(routes)) => {
            Some(Arc::new(crate::cloud_stt::DaemonMeetingCloudStt::new(
                crate::cloud_stt::MeetingCloudSttDeps {
                    reader: db.reader().clone(),
                    writer: writer.clone(),
                    broker: Arc::clone(broker),
                    secrets: Arc::clone(&secrets),
                    settings: settings_handle.clone(),
                    clock: Arc::new(SystemClock),
                    config_dir: paths.config_dir().to_path_buf(),
                    routes,
                    runtime: tokio::runtime::Handle::current(),
                },
            )) as Arc<dyn aftersight_api::MeetingCloudSttControl>)
        }
        _ => None,
    };
    #[cfg(not(feature = "cloud-providers"))]
    let meeting_cloud_stt: Option<Arc<dyn aftersight_api::MeetingCloudSttControl>> = None;
    #[cfg(not(target_os = "linux"))]
    #[cfg(not(feature = "cloud-providers"))]
    drop(secrets);
    let served = serve(
        ApiConfig::from_settings(paths.runtime_dir().to_path_buf(), &settings.api)?,
        ApiDeps {
            reader: db.reader().clone(),
            writer: writer.clone(),
            token_hmac_key: token_key,
            clock: Arc::new(SystemClock),
            health,
            control: Some(Arc::clone(&gate) as Arc<dyn CaptureControl>),
            events: events.clone(),
            settings: settings_handle.clone(),
            media_dir: paths.media_dir().to_path_buf(),
            sessions,
            onboarding: Some(onboarding as Arc<dyn aftersight_api::Onboarding>),
            audio: controls,
            eraser: Some(Arc::new(crate::erase::Eraser::new(
                paths.clone(),
                Arc::clone(&gate),
                Box::new(move || {
                    keystore.delete_master().map_err(|err| aftersight_crypto::keystore_error(&err))
                }),
            ))),
            index_wake: Some(indexer.waker()),
            chat: Some(Arc::clone(&chat) as Arc<dyn aftersight_api::ChatBackend>),
            models: models.as_ref().map(|store| {
                Arc::new(crate::model_api::StoreCatalog::new(
                    Arc::clone(store),
                    db.reader().clone(),
                    writer.clone(),
                    Arc::new(SystemClock),
                )) as Arc<dyn aftersight_api::ModelCatalog>
            }),
            llm: Some(Arc::clone(&chat) as Arc<dyn aftersight_api::LlmCatalog>),
            updates: broker.as_ref().map(|broker| {
                Arc::new(crate::egress::BrokerUpdates(Arc::clone(broker)))
                    as Arc<dyn aftersight_api::UpdateSource>
            }),
            egress: broker.as_ref().map(|broker| {
                Arc::new(crate::egress::BrokerControl(Arc::clone(broker)))
                    as Arc<dyn aftersight_api::EgressControl>
            }),
            cloud: broker.as_ref().map(|broker| {
                Arc::new(crate::cloud::BrokerCloud {
                    broker: Arc::clone(broker),
                    writer: writer.clone(),
                    reader: db.reader().clone(),
                    clock: Arc::new(SystemClock),
                }) as Arc<dyn aftersight_api::CloudApprovals>
            }),
            cloud_providers,
            meeting_cloud_stt,
            keystore: Some(keystore_kind),
        },
    )
    .await;
    let api = match served {
        Ok(api) => api,
        Err(err) => {
            record_start_failure(
                paths.runtime_dir(),
                aftersight_api::StartFailureKind::Other,
                None,
            );
            boot.record(StartPhase::Api, PhaseOutcome::Failed);
            audio.stop().await;
            return Err(err);
        }
    };
    boot.record(StartPhase::Api, PhaseOutcome::Started);
    clear_start_failure(paths.runtime_dir());

    let mut indexer = Some(indexer);
    let mut world = World {
        paths,
        writer: &writer,
        metrics: &metrics,
        triggers: &triggers,
        gate: &gate,
        settings: &settings_handle,
        indexer: indexer.as_ref(),
        chat: &chat,
    };
    let mut screen = world.supervise(screen, &mut audio, &events).await;

    // Shutdown, in `shutdown_plan` order.
    for phase in shutdown_plan() {
        match phase {
            ShutdownPhase::StopAudioSources => audio.stop_sources().await,
            ShutdownPhase::FlushChunker => audio.flush_chunker().await,
            ShutdownPhase::StopStt => audio.stop_stt().await,
            ShutdownPhase::StopTriggers => triggers.request_stop(),
            ShutdownPhase::Drain => {
                if let Some(screen) = screen.as_mut() {
                    screen.forward.abort();
                    screen.pipeline.drain(DRAIN_LIMIT).await;
                }
            }
            ShutdownPhase::FlushWriter => {
                // The background writers stop first, so the flush is the last.
                if let Some(backfill) = backfill.take() {
                    backfill.stop().await;
                }
                if let Some(indexer) = indexer.take() {
                    indexer.stop().await;
                }
                if writer.flush_and_checkpoint().await.is_err() {
                    tracing::error!("the writer could not flush");
                }
            }
            ShutdownPhase::CheckpointWal => {
                if writer.flush_and_checkpoint().await.is_err() {
                    tracing::error!("the writer could not checkpoint");
                }
            }
            ShutdownPhase::EndSession => {
                let reason = if screen.is_some() { STOP_REASON_SIGNAL } else { "disabled" };
                if writer.end_session(session, clock.now_ms(), Some(reason)).await.is_err() {
                    tracing::error!("the capture session could not be closed");
                }
            }
        }
    }
    if api.shutdown().await.is_err() {
        tracing::error!("the api server could not stop");
    }
    drop(governor);
    drop(db);
    Ok(())
}

/// A new `platform_info` row was recorded at this start.
static NEW_BACKEND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Publishes the platform section of health as the OS reports it now.
fn publish_platform(settings: &Settings) {
    let mut platform = crate::os::platform_health(settings);
    platform.new_backend = NEW_BACKEND.load(std::sync::atomic::Ordering::Acquire);
    if let Some(sender) = health_sender() {
        sender.send_modify(|report| report.platform = Some(platform));
    }
}

/// Records a `platform_info` row when the OS, its version, the capture
/// backend or the key store changed since the last one, then publishes the
/// platform section of health. A failed write is logged; start goes on.
async fn record_platform(
    settings: &Settings,
    writer: &DbWriter,
    keystore: aftersight_platform::KeyStoreKind,
) {
    use aftersight_platform::KeyStoreKind;
    let platform = crate::os::platform_health(settings);
    // Test key stores are not recorded (the table names the real ones).
    let real = matches!(
        keystore,
        KeyStoreKind::Keychain
            | KeyStoreKind::Tpm
            | KeyStoreKind::Dpapi
            | KeyStoreKind::SecretService
            | KeyStoreKind::Passphrase
    );
    if let (Some(backend), true) = (platform.capture_backend, real) {
        let row = aftersight_db::PlatformInfoRow {
            os: platform.os.to_owned(),
            os_version: crate::os::os_version(),
            capture_backend: backend.to_owned(),
            keystore_kind: keystore.as_str().to_owned(),
            recorded_at: SystemClock.now_ms(),
        };
        if let Ok(inserted) = writer.record_platform_info(row).await {
            NEW_BACKEND.store(inserted, std::sync::atomic::Ordering::Release);
        } else {
            tracing::warn!("the platform could not be recorded");
        }
    }
    publish_platform(settings);
}

fn start_governor(settings: &Settings, metrics: &Arc<Metrics>) -> Option<GovernorRuntime> {
    let Ok(mut runtime) = GovernorRuntime::start(
        &settings.governor,
        crate::governor::platform_sources(),
        Arc::clone(metrics),
    ) else {
        tracing::error!("the governor could not start");
        return None;
    };
    if let Some(sender) = health_sender() {
        runtime.forward_to(sender);
    }
    Some(runtime)
}

/// The opt-in stored-image redaction backfill (ADR 0028), when it is on and
/// the governor runs.
fn start_backfill(
    paths: &AppPaths,
    settings: &Settings,
    governor: Option<&GovernorRuntime>,
    db: &CaptureDb,
    writer: &DbWriter,
) -> Option<crate::image_backfill::BackfillRuntime> {
    crate::image_backfill::BackfillRuntime::start(
        settings,
        governor.map(|runtime| crate::image_backfill::BackfillDeps {
            reader: db.reader().clone(),
            writer: writer.clone(),
            media_dir: paths.media_dir().to_path_buf(),
            clock: Arc::new(SystemClock),
            governor: Arc::clone(runtime.governor()),
            ocr: crate::os::backfill_ocr(),
            decode: crate::os::decode_jpeg,
        }),
    )
}

/// The screen pipeline and what a restart needs.
struct Screen {
    pipeline: Arc<Pipeline>,
    forward: tokio::task::JoinHandle<()>,
    parts: ScreenParts,
    supervisor: Supervisor,
}

#[derive(Clone)]
struct ScreenParts {
    kit: Arc<ScreenKit>,
    screen: Arc<dyn ScreenSource>,
    text: Arc<dyn TextSource>,
    ocr: Arc<dyn OcrEngine>,
    system: Arc<dyn SystemState>,
    sink: Arc<dyn FrameSink>,
    sealer: Arc<dyn MediaSealer>,
    config: PipelineConfig,
    metrics: Arc<Metrics>,
}

impl ScreenParts {
    fn pipeline(&self) -> Pipeline {
        Pipeline::start(aftersight_capture::PipelineParts {
            screen: Arc::clone(&self.screen),
            text: Arc::clone(&self.text),
            ocr: Arc::clone(&self.ocr),
            system: Arc::clone(&self.system),
            sink: Arc::clone(&self.sink),
            sealer: Arc::clone(&self.sealer),
            config: self.config.clone(),
            metrics: Arc::clone(&self.metrics),
        })
    }
}

impl Screen {
    /// Starts the Phase 0 screen pipeline, unchanged.
    fn start(
        paths: &AppPaths,
        settings: &Settings,
        (writer, metrics): (&DbWriter, &Arc<Metrics>),
        system: Arc<dyn SystemState>,
        urls: BrowserUrls,
        events: broadcast::Sender<aftersight_api::LiveEvent>,
    ) -> Self {
        let mut config = PipelineConfig::from_settings(settings);
        #[cfg(target_os = "linux")]
        {
            config.ax_deadline = config.ax_deadline.max(crate::os::AX_DEADLINE);
        }
        // The app shows captured history; capturing it would copy history into itself.
        config.excluded_bundles.extend(crate::os::own_app_ids());
        let kit = Arc::new(ScreenKit::new(settings));
        let parts = ScreenParts {
            screen: Arc::clone(&kit.screen),
            text: Arc::clone(&kit.text),
            ocr: Arc::clone(&kit.ocr),
            kit,
            system,
            sink: Arc::new(crate::audio_runtime::UrlNotingSink::new(
                Arc::new(DbWriterSink::new(writer.clone())),
                urls,
            )),
            sealer: Arc::new(DbMediaSealer::new(writer.clone(), paths.media_dir())),
            config,
            metrics: Arc::clone(metrics),
        };
        let pipeline = Arc::new(parts.pipeline());
        let forward = forward_events(pipeline.subscribe(), events);
        let quality = u8::try_from(settings.capture.jpeg_quality).unwrap_or(70);
        Self {
            pipeline,
            forward,
            parts,
            supervisor: Supervisor::new(CaptureState::Running, quality),
        }
    }
}

/// What the supervisor loop reads and drives.
struct World<'a> {
    paths: &'a AppPaths,
    writer: &'a DbWriter,
    metrics: &'a Arc<Metrics>,
    triggers: &'a Arc<Triggers>,
    gate: &'a Arc<PauseGate>,
    settings: &'a SettingsHandle,
    indexer: Option<&'a IndexerRuntime>,
    chat: &'a Arc<DaemonChat>,
}

impl World<'_> {
    /// One loop for screen and audio, once a second, until a stop signal.
    /// Returns the screen pipeline for the shutdown.
    async fn supervise(
        &mut self,
        mut screen: Option<Screen>,
        audio: &mut AudioHost,
        events: &broadcast::Sender<aftersight_api::LiveEvent>,
    ) -> Option<Screen> {
        let clock = SystemClock;
        let mut triggers = self.triggers.stream();
        let Ok(mut stop) = crate::shutdown::StopSignals::install() else {
            tracing::error!("the stop signal could not be installed");
            return screen;
        };
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut tick: u32 = 0;
        let mut llm: Option<tokio::task::JoinHandle<()>> = None;
        let mut retention: Option<tokio::task::JoinHandle<()>> = None;
        loop {
            tokio::select! {
                () = stop.recv() => break,
                _ = interval.tick() => {
                    tick = tick.wrapping_add(1);
                    let now = clock.now_ms();
                    let disk = disk_free_bytes(self.paths.data_dir()).ok();
                    if let Some(screen) = screen.as_mut() {
                        self.poll_screen(screen, now, disk, events);
                    }
                    let settings = self.settings.get();
                    let paused = self.triggers.is_screen_locked()
                        || self.gate.status(now).paused
                        || self.triggers.is_paused();
                    let indexer = self.indexer;
                    let pause_indexer = move |paused: bool| {
                        if let Some(indexer) = indexer {
                            indexer.set_paused(paused);
                        }
                    };
                    audio
                        .tick(
                            &settings,
                            TickInputs {
                                now_ms: now,
                                paused,
                                disk_free_bytes: disk,
                                resumes: self.gate.resumes(),
                            },
                            &pause_indexer,
                        )
                        .await;
                    if tick.is_multiple_of(LLM_EVERY) {
                        // Notices can change (the portal's answer).
                        publish_platform(&settings);
                    }
                    let idle = llm.as_ref().is_none_or(tokio::task::JoinHandle::is_finished);
                    if tick.is_multiple_of(LLM_EVERY) && idle {
                        let chat = Arc::clone(self.chat);
                        let for_llm = settings.clone();
                        llm = Some(tokio::spawn(async move {
                            let _ = publish_llm(&chat, &for_llm, health_sender().as_ref()).await;
                        }));
                    }
                    // Retention yields between batches on the writer queue, so
                    // this await is a spawned task and capture inserts are not
                    // held behind a whole pass.
                    let retain_idle =
                        retention.as_ref().is_none_or(tokio::task::JoinHandle::is_finished);
                    if tick.is_multiple_of(LLM_EVERY) && retain_idle {
                        let writer = self.writer.clone();
                        let policy = aftersight_db::RetainPolicy {
                            keep_days: settings.retention.keep_days,
                            keep_audio_days: settings.audio.keep_audio_days,
                            keep_transcripts_days: settings
                                .audio
                                .effective_keep_transcripts_days(settings.retention.keep_days),
                            max_storage_gb: settings.retention.max_storage_gb,
                            remember_speakers: settings.audio.remember_speakers,
                            shred_text_over_cap: settings.retention.shred_text_over_cap,
                        };
                        retention = Some(tokio::spawn(async move {
                            let _ = writer.retain_with(now, policy).await;
                        }));
                    }
                }
                next = next_trigger(triggers.as_mut()) => {
                    match next {
                        Some(trigger) => {
                            if let Some(screen) = screen.as_ref() {
                                screen.pipeline.push(trigger);
                            }
                        }
                        None => break,
                    }
                }
            }
        }
        screen
    }

    /// The Phase 0 screen poll, unchanged: progress, disk, database,
    /// permissions; a stall restarts the pipeline with backoff.
    fn poll_screen(
        &self,
        screen: &mut Screen,
        now: i64,
        disk: Option<u64>,
        events: &broadcast::Sender<aftersight_api::LiveEvent>,
    ) {
        let Status { screen_recording, accessibility, ocr_language } = screen.parts.kit.status();
        let effects = screen.supervisor.poll(&Sample {
            now_ms: now,
            stats: screen.pipeline.stats(),
            disk_free_bytes: disk,
            db_fault: self.writer.faults().borrow().is_some(),
            screen_recording,
            accessibility,
            ocr_language,
            metrics: self.metrics.snapshot(),
        });
        if apply(&screen.pipeline, self.triggers, &effects) {
            screen.forward.abort();
            screen.pipeline = Arc::new(screen.parts.pipeline());
            screen.forward = forward_events(screen.pipeline.subscribe(), events.clone());
            reapply(&screen.pipeline, self.triggers, screen.supervisor.adjustments());
        }
        publish_health(screen.supervisor.health(now));
    }
}

fn forward_events(
    mut incoming: broadcast::Receiver<aftersight_capture::PipelineEvent>,
    outgoing: broadcast::Sender<aftersight_api::LiveEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match incoming.recv().await {
                Ok(event) => {
                    let _ = outgoing.send(crate::local_api::live_event(event));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

fn apply(pipeline: &Pipeline, source: &Triggers, effects: &[Effect]) -> bool {
    let mut restart = false;
    for effect in effects {
        match effect {
            Effect::Degrade(reason) => {
                let _ = pipeline.apply(Transition::Degrade(*reason));
            }
            Effect::Fault(reason) => {
                let _ = pipeline.apply(Transition::Fault(*reason));
            }
            Effect::Resume => {
                let _ = pipeline.apply(Transition::Resume);
            }
            Effect::RestartPipeline => restart = true,
            Effect::SetJpegQuality(quality) => pipeline.set_jpeg_quality(*quality),
            Effect::SetIdleCaptures(enabled) => source.set_idle_captures(*enabled),
            Effect::SetDiskBlocked(blocked) => pipeline.set_disk_blocked(*blocked),
            Effect::NotifyUser(message) => tracing::error!("{message}"),
        }
    }
    restart
}

fn reapply(pipeline: &Pipeline, source: &Triggers, adjustments: Adjustments) {
    pipeline.set_jpeg_quality(adjustments.jpeg_quality);
    source.set_idle_captures(adjustments.idle_captures);
    pipeline.set_disk_blocked(adjustments.disk_blocked);
    match adjustments.state {
        CaptureState::Degraded(reason) => {
            let _ = pipeline.apply(Transition::Degrade(reason));
        }
        CaptureState::Faulted(reason) => {
            let _ = pipeline.apply(Transition::Fault(reason));
        }
        CaptureState::Paused => {
            let _ = pipeline.apply(Transition::Pause);
        }
        CaptureState::Stopped(reason) => {
            let _ = pipeline.apply(Transition::Stop(reason));
        }
        CaptureState::Running | CaptureState::Starting => {}
    }
}

async fn next_trigger<S>(mut stream: Pin<&mut S>) -> Option<aftersight_capture::Trigger>
where
    S: futures_core::Stream<Item = aftersight_capture::Trigger> + ?Sized,
{
    std::future::poll_fn(|context| stream.as_mut().poll_next(context)).await
}
