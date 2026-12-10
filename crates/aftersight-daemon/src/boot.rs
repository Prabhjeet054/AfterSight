//! Wires the macOS capture stack and runs it under the supervisor.
//!
//! Unit tests do not call [`run`]. A crash-loop start does not call it either.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "macos")]
use std::pin::Pin;

use aftersight_capture::{CaptureState, Pipeline, PipelineConfig, StopReason, Transition};
use aftersight_config::{Env, Overrides, Settings};
use aftersight_core::{Clock, CoreError, Metrics, SystemClock};
use aftersight_fs::AppPaths;

use crate::crash::note_clean_shutdown;
use crate::report::publish_health;
use crate::shutdown::wait_for_stop;
use crate::supervisor::{Adjustments, Effect, Sample, Supervisor};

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
    let settings = Settings::load(paths.config_dir(), &Env::from_process(), &Overrides::default())
        .map_err(|_| CoreError::config("settings could not be loaded"))?;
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

struct Clean<'a>(&'a Path);

impl Drop for Clean<'_> {
    fn drop(&mut self) {
        let _ = note_clean_shutdown(self.0);
    }
}

#[cfg(target_os = "macos")]
struct OpenedDb {
    db: aftersight_db::CaptureDb,
    writer: aftersight_db::DbWriter,
    session: aftersight_core::SessionId,
    metrics: Arc<Metrics>,
    token_key: aftersight_crypto::DerivedKey,
    secrets: aftersight_secrets::SecretStore,
}

#[cfg(target_os = "macos")]
async fn open_database(paths: &AppPaths, clock: &SystemClock) -> Result<OpenedDb, CoreError> {
    use aftersight_crypto::{derive_key, KeyClass, KeyStore, MacKeychainStore};
    use aftersight_db::{CaptureDb, DirectoryMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};
    use aftersight_secrets::{SecretStore, SECRETS_FILE_NAME};

    let master = MacKeychainStore::new().load_or_create_master()?;
    let db_key = derive_key(&master, KeyClass::Db, b"");
    let token_key = derive_key(&master, KeyClass::TokenHmac, b"");
    let secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b""),
        audit_key: derive_key(&master, KeyClass::Audit, b""),
    };
    let secret_store = SecretStore::open(
        &paths.data_dir().join(SECRETS_FILE_NAME),
        &master,
        Arc::new(SystemClock),
    )?;
    drop(master);
    let metrics = Arc::new(Metrics::new());
    let db = CaptureDb::open(
        paths.data_dir(),
        &db_key,
        secrets,
        Arc::new(DirectoryMediaCleanup::new(paths.media_dir())),
        APP_VERSION,
        clock,
        Arc::clone(&metrics),
        DEFAULT_READER_COUNT,
    )
    .map_err(|_| CoreError::db("the capture database could not be opened"))?;
    if db.reconcile_media(paths.media_dir()).await.is_err() {
        tracing::error!("media orphan sweep failed");
    }
    let writer = db.writer().clone();
    let session = writer
        .start_session(clock.now_ms())
        .await
        .map_err(|_| CoreError::db("the capture session could not start"))?;
    Ok(OpenedDb { db, writer, session, metrics, token_key, secrets: secret_store })
}

#[cfg(target_os = "macos")]
async fn macos_run(paths: &AppPaths, settings: &Settings, quality: u8) -> Result<(), CoreError> {
    use std::sync::Arc;

    use aftersight_api::{serve, ApiConfig, ApiDeps, PauseGate, SettingsHandle};
    use aftersight_capture::CaptureState;
    use tokio::sync::broadcast;

    use crate::local_api::ensure_desktop_admin;
    use crate::report::subscribe_health;

    let clock = SystemClock;
    let OpenedDb { db, writer, session, metrics, token_key, secrets } =
        open_database(paths, &clock).await?;
    ensure_desktop_admin(&secrets, &writer, db.reader(), &token_key, &clock).await?;
    drop(secrets);
    let state = if settings.capture.enabled {
        CaptureState::Running
    } else {
        CaptureState::Stopped(StopReason::Disabled)
    };
    let supervisor = Supervisor::new(state, quality);
    publish_health(supervisor.health(clock.now_ms()));
    let health = subscribe_health().ok_or(CoreError::api("health was not published"))?;
    let gate = Arc::new(PauseGate::new());
    let (events, _hold) = broadcast::channel(64);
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
            settings: SettingsHandle::persisted(settings.clone(), paths.config_dir().to_path_buf()),
            media_dir: paths.media_dir().to_path_buf(),
        },
    )
    .await?;
    if !settings.capture.enabled {
        let _ = wait_for_stop().await;
        api.shutdown().await?;
        let _ = writer.end_session(session, clock.now_ms(), Some("disabled")).await;
        return Ok(());
    }
    let result = capture(paths, settings, quality, &writer, session, &metrics, gate, events).await;
    if api.shutdown().await.is_err() {
        tracing::error!("the api server could not stop");
    }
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
    let config = PipelineConfig::from_settings(settings);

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
