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
    if !settings.capture.enabled {
        let supervisor = Supervisor::new(CaptureState::Stopped(StopReason::Disabled), quality);
        publish_health(supervisor.health(SystemClock.now_ms()));
        return wait_for_stop().await;
    }
    #[cfg(target_os = "macos")]
    {
        capture(paths, &settings, quality).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = quality;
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
async fn open_database(
    paths: &AppPaths,
    clock: &SystemClock,
) -> Result<
    (aftersight_db::CaptureDb, aftersight_db::DbWriter, aftersight_core::SessionId, Arc<Metrics>),
    CoreError,
> {
    use aftersight_crypto::{derive_key, KeyClass, KeyStore, MacKeychainStore};
    use aftersight_db::{CaptureDb, DirectoryMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};

    let master = MacKeychainStore::new().load_or_create_master()?;
    let db_key = derive_key(&master, KeyClass::Db, b"");
    let secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b""),
        audit_key: derive_key(&master, KeyClass::Audit, b""),
    };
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
    Ok((db, writer, session, metrics))
}

#[cfg(target_os = "macos")]
async fn capture(paths: &AppPaths, settings: &Settings, quality: u8) -> Result<(), CoreError> {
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
    let (db, writer, session, metrics) = open_database(paths, &clock).await?;
    let _keep_open = db;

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
    let system: Arc<dyn SystemState> = Arc::clone(&source) as Arc<dyn SystemState>;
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

    shut_down(&pipeline, &source, &writer, session, clock.now_ms()).await;
    Ok(())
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
