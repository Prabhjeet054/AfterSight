//! Wires the macOS capture stack and runs it under the supervisor.
//!
//! Unit tests do not call [`run`]. A crash-loop start does not call it either.

use std::path::Path;
#[cfg(any(target_os = "macos", feature = "test-keystore"))]
use std::sync::Arc;

#[cfg(target_os = "macos")]
use std::pin::Pin;
#[cfg(target_os = "macos")]
use std::time::Duration;

use aftersight_capture::{CaptureState, StopReason};
#[cfg(target_os = "macos")]
use aftersight_capture::{Pipeline, PipelineConfig, Transition};
use aftersight_config::{Env, Overrides, Settings};
#[cfg(any(target_os = "macos", feature = "test-keystore"))]
use aftersight_core::Metrics;
use aftersight_core::{Clock, CoreError, SystemClock};
use aftersight_fs::AppPaths;

use crate::crash::note_clean_shutdown;
use crate::report::publish_health;
use crate::shutdown::wait_for_stop;
use crate::supervisor::Supervisor;
#[cfg(target_os = "macos")]
use crate::supervisor::{Adjustments, Effect, Sample};

#[cfg(target_os = "macos")]
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Starts capture when settings allow it, and returns after a stop signal.
///
/// The crash marker is removed on the way out. A panic uses `process::exit` and
/// leaves the marker so the next start can count it.
///
/// # Errors
///
/// [`CoreError`] when settings, the keychain, or the database cannot be opened.
/// Capture is not started in that case.
pub async fn run(paths: &AppPaths) -> Result<(), CoreError> {
    let _clean = Clean(paths.runtime_dir());
    write_first_run_settings(paths)?;
    let settings = load_settings(paths)?;
    let quality = u8::try_from(settings.capture.jpeg_quality).unwrap_or(70);
    #[cfg(target_os = "macos")]
    {
        macos_run(paths, &settings, quality).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        if !settings.capture.enabled {
            let supervisor = Supervisor::new(CaptureState::Stopped(StopReason::Disabled), quality);
            publish_health(supervisor.health(SystemClock.now_ms()));
            return wait_for_stop().await;
        }
        Err(CoreError::config("capture runs on macOS"))
    }
}

/// On a first run (no `settings.toml`), writes the defaults with capture off.
///
/// Capture starts only after the user has seen what is captured, granted the
/// permissions, and confirmed a test capture in the app, which then turns
/// `capture.enabled` on with `confirm_weaken`. A daemon that finds a settings
/// file, including one the user wrote by hand, uses it unchanged.
fn write_first_run_settings(paths: &AppPaths) -> Result<(), CoreError> {
    let dir = paths.config_dir();
    match std::fs::symlink_metadata(dir.join(SETTINGS_FILE)) {
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(CoreError::config("settings could not be read")),
    }
    let mut settings = Settings::default();
    settings.capture.enabled = false;
    settings.save(dir).map_err(|_| {
        record_start_failure(
            paths.runtime_dir(),
            aftersight_api::StartFailureKind::Settings,
            Some("the first-run settings could not be written"),
        );
        CoreError::config("settings could not be written")
    })
}

/// Name of the settings file under the config directory.
const SETTINGS_FILE: &str = "settings.toml";

struct Clean<'a>(&'a Path);

impl Drop for Clean<'_> {
    fn drop(&mut self) {
        let _ = note_clean_shutdown(self.0);
    }
}

#[cfg(any(target_os = "macos", feature = "test-keystore"))]
pub(crate) struct OpenedDb {
    pub(crate) db: aftersight_db::CaptureDb,
    pub(crate) writer: aftersight_db::DbWriter,
    pub(crate) session: aftersight_core::SessionId,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) token_key: aftersight_crypto::DerivedKey,
    pub(crate) secrets: aftersight_secrets::SecretStore,
}

/// Writes `<runtime>/start-failure.json` for `aftersight doctor`. Best effort.
pub(crate) fn record_start_failure(
    runtime_dir: &Path,
    kind: aftersight_api::StartFailureKind,
    detail: Option<&str>,
) {
    let record = aftersight_api::StartFailure::new(kind, SystemClock.now_ms(), detail);
    if let Ok(bytes) = serde_json::to_vec(&record) {
        let path = runtime_dir.join(aftersight_api::START_FAILURE_FILE);
        if aftersight_fs::atomic_write(&path, &bytes).is_err() {
            tracing::error!("the start failure could not be recorded");
        }
    }
}

/// Removes the record once the API serves.
#[cfg(any(target_os = "macos", feature = "test-keystore"))]
pub(crate) fn clear_start_failure(runtime_dir: &Path) {
    let path = runtime_dir.join(aftersight_api::START_FAILURE_FILE);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Settings from the config directory. A failure is recorded with the loader's message.
pub(crate) fn load_settings(paths: &AppPaths) -> Result<Settings, CoreError> {
    Settings::load(paths.config_dir(), &Env::from_process(), &Overrides::default()).map_err(|err| {
        record_start_failure(
            paths.runtime_dir(),
            aftersight_api::StartFailureKind::Settings,
            Some(&err.to_string()),
        );
        CoreError::config("settings could not be loaded")
    })
}

/// Opens the capture database, then `secrets.db`, with keys derived from `master`.
///
/// A failure is recorded with its kind. When the capture database refuses the
/// key, `secrets.db` is probed (never created) to tell a replaced keychain item
/// from a database encrypted with another key or damaged. Nothing is deleted.
#[cfg(any(target_os = "macos", feature = "test-keystore"))]
pub(crate) async fn open_stack(
    paths: &AppPaths,
    master: aftersight_crypto::MasterKey,
    clock: &SystemClock,
) -> Result<OpenedDb, CoreError> {
    use aftersight_api::StartFailureKind;
    use aftersight_crypto::{derive_key, KeyClass};
    use aftersight_db::{
        CaptureDb, DbError, DirectoryMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT,
    };
    use aftersight_secrets::{SecretStore, SECRETS_FILE_NAME};

    let runtime = paths.runtime_dir();
    let secrets_path = paths.data_dir().join(SECRETS_FILE_NAME);
    let db_key = derive_key(&master, KeyClass::Db, b"")?;
    let token_key = derive_key(&master, KeyClass::TokenHmac, b"")?;
    let writer_secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b"")?,
        audio_root: derive_key(&master, KeyClass::AudioRoot, b"")?,
        audit_key: derive_key(&master, KeyClass::Audit, b"")?,
    };
    let metrics = Arc::new(Metrics::new());
    let opened = CaptureDb::open(
        paths.data_dir(),
        &db_key,
        writer_secrets,
        Arc::new(DirectoryMediaCleanup::new(paths.media_dir())),
        APP_VERSION,
        clock,
        Arc::clone(&metrics),
        DEFAULT_READER_COUNT,
    );
    let db = match opened {
        Ok(db) => db,
        Err(DbError::WrongKeyOrCorrupt) => {
            let secrets_open = secrets_path.is_file()
                && SecretStore::open(&secrets_path, &master, Arc::new(SystemClock)).is_ok();
            let kind = if secrets_path.is_file() && !secrets_open {
                StartFailureKind::KeyMismatch
            } else {
                StartFailureKind::DatabaseKey
            };
            record_start_failure(runtime, kind, None);
            return Err(CoreError::db("the capture database could not be opened"));
        }
        Err(_) => {
            record_start_failure(runtime, StartFailureKind::Database, None);
            return Err(CoreError::db("the capture database could not be opened"));
        }
    };
    let secrets =
        SecretStore::open(&secrets_path, &master, Arc::new(SystemClock)).inspect_err(|_| {
            record_start_failure(runtime, StartFailureKind::Secrets, None);
        })?;
    drop(master);
    if db.reconcile_media(paths.media_dir()).await.is_err() {
        tracing::error!("media orphan sweep failed");
    }
    let writer = db.writer().clone();
    let session = writer.start_session(clock.now_ms()).await.map_err(|_| {
        record_start_failure(runtime, StartFailureKind::Database, None);
        CoreError::db("the capture session could not start")
    })?;
    Ok(OpenedDb { db, writer, session, metrics, token_key, secrets })
}

#[cfg(target_os = "macos")]
async fn open_database(paths: &AppPaths, clock: &SystemClock) -> Result<OpenedDb, CoreError> {
    use aftersight_crypto::{KeyStore, MacKeychainStore};

    let master = MacKeychainStore::new().load_or_create_master().inspect_err(|_| {
        record_start_failure(paths.runtime_dir(), aftersight_api::StartFailureKind::Keychain, None);
    })?;
    open_stack(paths, master, clock).await
}

#[cfg(target_os = "macos")]
/// The governor, then the semantic indexer under it, and the chat backend that shares the indexer's embedder. The governor comes up
/// before the screen (and before audio). Its only failure is a thread that
/// cannot start; screen capture is not affected, and without a governor the
/// indexer does not run.
fn start_ml(
    paths: &AppPaths,
    settings: &Settings,
    metrics: &Arc<Metrics>,
    db: &aftersight_db::CaptureDb,
    writer: &aftersight_db::DbWriter,
) -> (
    Option<crate::governor::GovernorRuntime>,
    crate::indexer::IndexerRuntime,
    Arc<crate::chat::DaemonChat>,
) {
    // Chat's search: keyword at first, hybrid once the indexer loads the
    // embedding model.
    let searcher = Arc::new(aftersight_embed::HybridSearcher::new(
        db.reader().clone(),
        None,
        aftersight_embed::SearchConfig::default(),
    ));
    let governor = crate::governor::GovernorRuntime::start(
        &settings.governor,
        crate::governor::platform_sources(),
        Arc::clone(metrics),
    );
    let governor = if let Ok(mut runtime) = governor {
        if let Some(sender) = crate::report::health_sender() {
            runtime.forward_to(sender);
        }
        Some(runtime)
    } else {
        tracing::error!("the governor could not start");
        None
    };
    let indexer = crate::indexer::IndexerRuntime::start(
        settings,
        crate::indexer::IndexerDeps {
            data_dir: paths.data_dir().to_path_buf(),
            reader: db.reader().clone(),
            writer: writer.clone(),
            clock: Arc::new(SystemClock),
            governor: governor.as_ref().map(|runtime| Arc::clone(runtime.governor())),
            health: crate::report::health_sender(),
            searcher: Some(Arc::clone(&searcher)),
        },
    );
    let chat = Arc::new(crate::chat::DaemonChat::new(
        db.reader().clone(),
        searcher,
        governor.as_ref().map(|runtime| Arc::clone(runtime.governor())),
        Arc::new(SystemClock),
    ));
    (governor, indexer, chat)
}

#[cfg(target_os = "macos")]
/// The opt-in stored-image redaction backfill (ADR 0028), when it is on and
/// the governor runs.
fn start_backfill(
    paths: &AppPaths,
    settings: &Settings,
    governor: Option<&crate::governor::GovernorRuntime>,
    db: &aftersight_db::CaptureDb,
    writer: &aftersight_db::DbWriter,
) -> Option<crate::image_backfill::BackfillRuntime> {
    crate::image_backfill::BackfillRuntime::start(
        settings,
        governor.map(|runtime| crate::image_backfill::BackfillDeps {
            reader: db.reader().clone(),
            writer: writer.clone(),
            media_dir: paths.media_dir().to_path_buf(),
            clock: Arc::new(SystemClock),
            governor: Arc::clone(runtime.governor()),
            ocr: Arc::new(aftersight_capture_macos::MacOcrEngine::new()),
            decode: aftersight_capture_macos::decode_jpeg,
        }),
    )
}

#[cfg(target_os = "macos")]
async fn macos_run(paths: &AppPaths, settings: &Settings, quality: u8) -> Result<(), CoreError> {
    use std::sync::Arc;

    use aftersight_api::{serve, ApiConfig, ApiDeps, PauseGate, SettingsHandle};
    use aftersight_capture::CaptureState;
    use tokio::sync::broadcast;

    use crate::local_api::{ensure_cli_sessions, ensure_desktop_admin};
    use crate::report::subscribe_health;

    let clock = SystemClock;
    let OpenedDb { db, writer, session, metrics, token_key, secrets } =
        open_database(paths, &clock).await?;
    let desktop = ensure_desktop_admin(&secrets, &writer, db.reader(), &token_key, &clock).await?;
    let sessions = ensure_cli_sessions(&secrets, &writer, db.reader(), &token_key, &clock)
        .await?
        .with_desktop(desktop);
    drop(secrets);
    let state = if settings.capture.enabled {
        CaptureState::Running
    } else {
        CaptureState::Stopped(StopReason::Disabled)
    };
    let supervisor = Supervisor::new(state, quality);
    publish_health(supervisor.health(clock.now_ms()));
    let health = subscribe_health().ok_or(CoreError::api("health was not published"))?;
    let (governor, indexer, chat) = start_ml(paths, settings, &metrics, &db, &writer);
    let backfill = start_backfill(paths, settings, governor.as_ref(), &db, &writer);
    let gate = Arc::new(PauseGate::new());
    let (events, _hold) = broadcast::channel(64);
    let settings_handle =
        SettingsHandle::persisted(settings.clone(), paths.config_dir().to_path_buf());
    let onboarding = Arc::new(crate::onboarding::MacOnboarding::new(
        settings_handle.clone(),
        writer.clone(),
        paths.media_dir().to_path_buf(),
        Arc::clone(&gate),
        Arc::clone(&metrics),
    ));
    let api = serve(
        ApiConfig::from_settings(paths.runtime_dir().to_path_buf(), &settings.api)?,
        ApiDeps {
            reader: db.reader().clone(),
            writer: writer.clone(),
            token_hmac_key: token_key,
            clock: Arc::new(SystemClock),
            health,
            control: Some(Arc::clone(&gate) as Arc<dyn aftersight_api::CaptureControl>),
            events: events.clone(),
            settings: settings_handle,
            media_dir: paths.media_dir().to_path_buf(),
            sessions,
            onboarding: Some(onboarding as Arc<dyn aftersight_api::Onboarding>),
            audio: aftersight_api::AudioControls::new(Some(Arc::new(
                crate::audio_consent::DaemonAudio::new(
                    paths.data_dir().to_path_buf(),
                    writer.clone(),
                    Arc::new(SystemClock),
                ),
            ))),
            eraser: Some(Arc::new(crate::erase::Eraser::new(
                paths.clone(),
                Arc::clone(&gate),
                Box::new(|| {
                    use aftersight_crypto::{KeyStore, MacKeychainStore};
                    MacKeychainStore::new().destroy_master()
                }),
            ))),
            index_wake: Some(indexer.waker()),
            chat: Some(chat as Arc<dyn aftersight_api::ChatBackend>),
        },
    )
    .await
    .inspect_err(|_| {
        record_start_failure(paths.runtime_dir(), aftersight_api::StartFailureKind::Other, None);
    })?;
    clear_start_failure(paths.runtime_dir());
    if !settings.capture.enabled {
        let _ = wait_for_stop().await;
        api.shutdown().await?;
        if let Some(backfill) = backfill {
            backfill.stop().await;
        }
        indexer.stop().await;
        let _ = writer.end_session(session, clock.now_ms(), Some("disabled")).await;
        return Ok(());
    }
    let result = capture(paths, settings, quality, &writer, session, &metrics, gate, events).await;
    if api.shutdown().await.is_err() {
        tracing::error!("the api server could not stop");
    }
    if let Some(backfill) = backfill {
        backfill.stop().await;
    }
    indexer.stop().await;
    drop(governor);
    drop(db);
    result
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn capture(
    paths: &AppPaths,
    settings: &Settings,
    quality: u8,
    writer: &aftersight_db::DbWriter,
    session: aftersight_core::SessionId,
    metrics: &Arc<Metrics>,
    gate: Arc<aftersight_api::PauseGate>,
    events: tokio::sync::broadcast::Sender<aftersight_api::LiveEvent>,
) -> Result<(), CoreError> {
    use std::pin::pin;

    use aftersight_capture::{
        DbMediaSealer, DbWriterSink, FrameSink, MediaSealer, OcrEngine, ScreenSource, SystemState,
        TextSource,
    };
    use aftersight_capture_macos::{
        accessibility_trusted, preflight_screen_recording, AllowedMonitors, MacOcrEngine,
        MacScreenSource, MacTextSource, MacTriggerSource, ScreenOptions,
    };
    use aftersight_config::Monitors;
    use aftersight_fs::disk_free_bytes;

    let clock = SystemClock;
    let writer = writer.clone();
    let metrics = Arc::clone(metrics);

    let allowed = match &settings.capture.monitors {
        Monitors::All => AllowedMonitors::All,
        Monitors::List(ids) => AllowedMonitors::List(ids.clone()),
    };
    let screen: Arc<dyn ScreenSource> = Arc::new(MacScreenSource::new(ScreenOptions {
        max_frame_dimension: settings.capture.max_frame_dimension,
        excluded_bundles: settings.privacy.excluded_bundle_ids.clone(),
        own_bundles: vec![crate::onboarding::APP_BUNDLE_ID.to_owned()],
        allowed,
        ..ScreenOptions::default()
    }));
    let text: Arc<dyn TextSource> = Arc::new(MacTextSource::start());
    let ocr: Arc<dyn OcrEngine> = Arc::new(MacOcrEngine::new());
    let source = Arc::new(MacTriggerSource::start(Duration::from_secs(u64::from(
        settings.capture.idle_capture_interval_secs,
    ))));
    let system: Arc<dyn SystemState> = Arc::new(crate::local_api::UserPause::new(
        Arc::clone(&source) as Arc<dyn SystemState>,
        Arc::clone(&gate),
    ));
    let sink: Arc<dyn FrameSink> = Arc::new(DbWriterSink::new(writer.clone()));
    let sealer: Arc<dyn MediaSealer> =
        Arc::new(DbMediaSealer::new(writer.clone(), paths.media_dir()));
    let mut config = PipelineConfig::from_settings(settings);
    // The app shows captured history; capturing it would copy history into itself.
    config.excluded_bundles.push(crate::onboarding::APP_BUNDLE_ID.to_owned());

    let mut pipeline = Arc::new(Pipeline::start(parts(
        Arc::clone(&screen),
        Arc::clone(&text),
        Arc::clone(&ocr),
        Arc::clone(&system),
        Arc::clone(&sink),
        Arc::clone(&sealer),
        config.clone(),
        Arc::clone(&metrics),
    )));
    let mut forward = forward_events(pipeline.subscribe(), events.clone());
    let mut supervisor = Supervisor::new(CaptureState::Running, quality);
    publish_health(supervisor.health(clock.now_ms()));

    let mut triggers = pin!(MacTriggerSource::trigger_stream(&source));
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| CoreError::io("the stop signal could not be installed"))?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|_| CoreError::io("the stop signal could not be installed"))?;
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            _ = interval.tick() => {
                let now = clock.now_ms();
                let db_fault = writer.faults().borrow().is_some();
                let effects = supervisor.poll(&Sample {
                    now_ms: now,
                    stats: pipeline.stats(),
                    disk_free_bytes: disk_free_bytes(paths.data_dir()).ok(),
                    db_fault,
                    screen_recording: preflight_screen_recording(),
                    accessibility: accessibility_trusted(),
                    metrics: metrics.snapshot(),
                });
                if apply(&pipeline, &source, &effects) {
                    forward.abort();
                    pipeline = Arc::new(Pipeline::start(parts(
                        Arc::clone(&screen),
                        Arc::clone(&text),
                        Arc::clone(&ocr),
                        Arc::clone(&system),
                        Arc::clone(&sink),
                        Arc::clone(&sealer),
                        config.clone(),
                        Arc::clone(&metrics),
                    )));
                    forward = forward_events(pipeline.subscribe(), events.clone());
                    reapply(&pipeline, &source, supervisor.adjustments());
                }
                publish_health(supervisor.health(now));
            }
            next = next_trigger(triggers.as_mut()) => {
                match next {
                    Some(trigger) => pipeline.push(trigger),
                    None => break,
                }
            }
        }
    }

    forward.abort();
    shut_down(&pipeline, &source, &writer, session, clock.now_ms()).await;
    Ok(())
}

#[cfg(target_os = "macos")]
fn forward_events(
    mut incoming: tokio::sync::broadcast::Receiver<aftersight_capture::PipelineEvent>,
    outgoing: tokio::sync::broadcast::Sender<aftersight_api::LiveEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match incoming.recv().await {
                Ok(event) => {
                    let _ = outgoing.send(crate::local_api::live_event(event));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn parts(
    screen: Arc<dyn aftersight_capture::ScreenSource>,
    text: Arc<dyn aftersight_capture::TextSource>,
    ocr: Arc<dyn aftersight_capture::OcrEngine>,
    system: Arc<dyn aftersight_capture::SystemState>,
    sink: Arc<dyn aftersight_capture::FrameSink>,
    sealer: Arc<dyn aftersight_capture::MediaSealer>,
    config: PipelineConfig,
    metrics: Arc<Metrics>,
) -> aftersight_capture::PipelineParts {
    aftersight_capture::PipelineParts { screen, text, ocr, system, sink, sealer, config, metrics }
}

#[cfg(target_os = "macos")]
fn apply(
    pipeline: &Pipeline,
    source: &aftersight_capture_macos::MacTriggerSource,
    effects: &[Effect],
) -> bool {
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

#[cfg(target_os = "macos")]
fn reapply(
    pipeline: &Pipeline,
    source: &aftersight_capture_macos::MacTriggerSource,
    adjustments: Adjustments,
) {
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

#[cfg(target_os = "macos")]
async fn next_trigger<S>(mut stream: Pin<&mut S>) -> Option<aftersight_capture::Trigger>
where
    S: futures_core::Stream<Item = aftersight_capture::Trigger> + Unpin,
{
    std::future::poll_fn(|context| stream.as_mut().poll_next(context)).await
}

#[cfg(target_os = "macos")]
async fn shut_down(
    pipeline: &Pipeline,
    source: &aftersight_capture_macos::MacTriggerSource,
    writer: &aftersight_db::DbWriter,
    session: aftersight_core::SessionId,
    now_ms: i64,
) {
    use crate::shutdown::{shutdown_plan, ShutdownPhase, DRAIN_LIMIT, STOP_REASON_SIGNAL};
    for phase in shutdown_plan() {
        match phase {
            ShutdownPhase::StopTriggers => source.request_stop(),
            ShutdownPhase::Drain => pipeline.drain(DRAIN_LIMIT).await,
            ShutdownPhase::FlushWriter | ShutdownPhase::CheckpointWal => {
                if writer.flush_and_checkpoint().await.is_err() {
                    tracing::error!("the writer could not checkpoint");
                }
            }
            ShutdownPhase::EndSession => {
                if writer.end_session(session, now_ms, Some(STOP_REASON_SIGNAL)).await.is_err() {
                    tracing::error!("the capture session could not be closed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use aftersight_config::{Env, Overrides, Settings};
    use aftersight_fs::AppPaths;

    use super::{write_first_run_settings, SETTINGS_FILE};

    #[test]
    fn a_first_run_writes_settings_with_capture_off_and_never_overwrites() {
        let temp = tempfile::tempdir().expect("temp");
        let paths = AppPaths::from_root(temp.path()).expect("paths");
        paths.prepare().expect("prepare");
        write_first_run_settings(&paths).expect("first run");
        let loaded = Settings::load(paths.config_dir(), &Env::empty(), &Overrides::default())
            .expect("valid settings");
        assert!(!loaded.capture.enabled, "capture waits for onboarding");
        let mut defaults = Settings::default();
        defaults.capture.enabled = false;
        assert_eq!(loaded, defaults, "everything else is the default");

        let file = paths.config_dir().join(SETTINGS_FILE);
        let edited = std::fs::read_to_string(&file)
            .expect("read")
            .replace("enabled = false", "enabled = true");
        std::fs::write(&file, &edited).expect("write");
        write_first_run_settings(&paths).expect("second run");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), edited, "left unchanged");
    }
}
