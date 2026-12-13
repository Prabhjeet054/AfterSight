//! Mock capture load used by the supervisor process tests.
//!
//! This module is compiled only with `test-keystore`. A release daemon that
//! enables that feature does not compile, so this path cannot ship in
//! `aftersightd`. It never reads the login keychain and never starts
//! `ScreenCaptureKit`. The master key is a mode-`0600` file in the temporary
//! data directory the test created.

use std::env;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_capture::{
    AxSnapshot, CaptureError, DbMediaSealer, DbWriterSink, FrameSink, MediaSealer, MockOcr,
    MockSystem, OcrEngine, Pipeline, PipelineConfig, PipelineParts, RgbaBuffer, ScreenSource,
    SystemState, TextSource, Trigger, TriggerKind,
};
use aftersight_config::ScrubLevel;
use aftersight_core::{Clock, CoreError, Metrics, SystemClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, DirectoryMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};
use aftersight_fs::{atomic_write, AppPaths};
use zeroize::Zeroize;

use crate::crash::note_clean_shutdown;
use crate::shutdown::{DRAIN_LIMIT, STOP_REASON_SIGNAL};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const KEY_FILE: &str = "load-master.key";

/// Pushes mock frames until SIGTERM or SIGINT, then drains, checkpoints, and
/// ends the session with `sigterm`.
///
/// # Errors
///
/// [`CoreError`] when the temporary key, the database, or a status file cannot
/// be written. Capture stays on the mocks in `paths`.
pub async fn run_load_test(paths: &AppPaths) -> Result<(), CoreError> {
    let token = load_token();
    let opened = open_capture(paths).await?;
    let _keep_open = &opened.db;
    write_text(
        &paths.runtime_dir().join("load-swept"),
        &format!("token={token} swept={}\n", opened.swept),
    )?;
    pump(&opened.pipeline, &paths.runtime_dir().join("load-status"), &token).await?;
    let checkpoint = finish(&opened.pipeline, &opened.writer, opened.session).await;
    let acked = opened.pipeline.stats().persisted;
    let mark = if checkpoint { "ok" } else { "err" };
    write_text(
        &paths.runtime_dir().join("load-report"),
        &format!("acked={acked}\ncheckpoint={mark}\n"),
    )?;
    note_clean_shutdown(paths.runtime_dir())?;
    if checkpoint {
        Ok(())
    } else {
        Err(CoreError::db("the load test could not checkpoint"))
    }
}

/// Prints one line of database facts and, when `sweep` is set, removes media
/// files that have no frame row.
///
/// # Errors
///
/// [`CoreError`] when the database cannot be opened.
pub async fn run_load_inspect(paths: &AppPaths, sweep: bool) -> Result<(), CoreError> {
    let opened = open_db(paths).await?;
    let swept = if sweep { opened.swept } else { 0 };
    let census = census(&opened.db).await?;
    let media = media_files(paths.media_dir());
    let stop = census.stop.as_deref().unwrap_or("-");
    let quick = if census.quick_ok { "ok" } else { "fail" };
    println!("frames={} stop={stop} quick={quick} swept={swept} media={media}", census.frames);
    drop(opened);
    note_clean_shutdown(paths.runtime_dir())?;
    Ok(())
}

struct Opened {
    db: CaptureDb,
    writer: aftersight_db::DbWriter,
    session: aftersight_core::SessionId,
    pipeline: Pipeline,
    swept: u64,
}

struct Database {
    db: CaptureDb,
    metrics: Arc<Metrics>,
    swept: u64,
}

async fn open_db(paths: &AppPaths) -> Result<Database, CoreError> {
    let clock = SystemClock;
    let master = master_key(&paths.data_dir().join(KEY_FILE))?;
    let db_key = derive_key(&master, KeyClass::Db, b"")?;
    let secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b"")?,
        audio_root: derive_key(&master, KeyClass::AudioRoot, b"")?,
        audit_key: derive_key(&master, KeyClass::Audit, b"")?,
    };
    drop(master);
    let metrics = Arc::new(Metrics::new());
    let db = CaptureDb::open(
        paths.data_dir(),
        &db_key,
        secrets,
        Arc::new(DirectoryMediaCleanup::new(paths.media_dir())),
        APP_VERSION,
        &clock,
        Arc::clone(&metrics),
        DEFAULT_READER_COUNT,
    )
    .map_err(|_| CoreError::db("the capture database could not be opened"))?;
    let swept = db
        .reconcile_media(paths.media_dir())
        .await
        .map_err(|_| CoreError::db("the media sweep failed"))?;
    Ok(Database { db, metrics, swept })
}

async fn open_capture(paths: &AppPaths) -> Result<Opened, CoreError> {
    let clock = SystemClock;
    let database = open_db(paths).await?;
    let writer = database.db.writer().clone();
    let session = writer
        .start_session(clock.now_ms())
        .await
        .map_err(|_| CoreError::db("the capture session could not start"))?;
    let pipeline = Pipeline::start(parts(paths, writer.clone(), Arc::clone(&database.metrics)));
    Ok(Opened { db: database.db, writer, session, pipeline, swept: database.swept })
}

fn parts(
    paths: &AppPaths,
    writer: aftersight_db::DbWriter,
    metrics: Arc<Metrics>,
) -> PipelineParts {
    let screen: Arc<dyn ScreenSource> = Arc::new(CountingScreen::default());
    let text: Arc<dyn TextSource> = Arc::new(CountingText::default());
    let ocr: Arc<dyn OcrEngine> = Arc::new(MockOcr::new(Vec::new(), Duration::ZERO));
    let system: Arc<dyn SystemState> = Arc::new(MockSystem::new());
    let sink: Arc<dyn FrameSink> = Arc::new(DbWriterSink::new(writer.clone()));
    let sealer: Arc<dyn MediaSealer> = Arc::new(DbMediaSealer::new(writer, paths.media_dir()));
    PipelineParts { screen, text, ocr, system, sink, sealer, config: load_config(), metrics }
}

fn load_config() -> PipelineConfig {
    PipelineConfig {
        min_interval_ms: 0,
        coalesce: Duration::from_millis(1),
        excluded_bundles: Vec::new(),
        excluded_title_globs: Vec::new(),
        ocr_preferred: Vec::new(),
        skip_private: true,
        pause_on_lock: true,
        enabled: true,
        scrub_level: ScrubLevel::Strict,
        jpeg_quality: 40,
        ax_deadline: Duration::from_millis(300),
        grab_deadline: Duration::from_secs(2),
        ocr_deadline: Duration::from_secs(3),
        scrub_deadline: Duration::from_millis(100),
        encode_deadline: Duration::from_secs(1),
        persist_deadline: Duration::from_secs(5),
    }
}

async fn pump(pipeline: &Pipeline, status: &Path, token: &str) -> Result<(), CoreError> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| CoreError::io("the stop signal could not be installed"))?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|_| CoreError::io("the stop signal could not be installed"))?;
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ts = 1_700_000_000_000_i64;
    let mut published = u64::MAX;
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            _ = tick.tick() => {
                pipeline.push(Trigger::all(TriggerKind::Manual, ts));
                ts = ts.saturating_add(1_000);
                let persisted = pipeline.stats().persisted;
                if persisted != published {
                    published = persisted;
                    write_text(status, &format!("token={token} persisted={persisted}\n"))?;
                }
            }
        }
    }
    Ok(())
}

async fn finish(
    pipeline: &Pipeline,
    writer: &aftersight_db::DbWriter,
    session: aftersight_core::SessionId,
) -> bool {
    pipeline.drain(DRAIN_LIMIT).await;
    let first = writer.flush_and_checkpoint().await.is_ok();
    let second = writer.flush_and_checkpoint().await.is_ok();
    let ended =
        writer.end_session(session, SystemClock.now_ms(), Some(STOP_REASON_SIGNAL)).await.is_ok();
    first && second && ended
}

struct Census {
    frames: i64,
    stop: Option<String>,
    quick_ok: bool,
}

async fn census(db: &CaptureDb) -> Result<Census, CoreError> {
    db.reader()
        .read(|conn| {
            let frames: i64 = conn
                .query_row("SELECT COUNT(*) FROM frames", [], |row| row.get(0))
                .map_err(|_| aftersight_db::DbError::Operation)?;
            let stop = conn
                .query_row(
                    "SELECT stop_reason FROM capture_sessions ORDER BY id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|_| aftersight_db::DbError::Operation)?;
            let quick: String = conn
                .query_row("PRAGMA quick_check", [], |row| row.get(0))
                .unwrap_or_else(|_| "fail".to_owned());
            Ok(Census { frames, stop, quick_ok: quick == "ok" })
        })
        .await
        .map_err(|_| CoreError::db("the load test could not read the database"))
}

fn media_files(root: &Path) -> u64 {
    let mut count = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                count = count.saturating_add(1);
            }
        }
    }
    count
}

pub(crate) fn master_key(path: &Path) -> Result<MasterKey, CoreError> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(CoreError::config("the load test key is a symlink"));
        }
        return read_master(path);
    }
    let key = MasterKey::generate()?;
    let mut bytes = [0_u8; 32];
    key.with_key(|raw| bytes.copy_from_slice(raw));
    let wrote = atomic_write(path, &bytes);
    bytes.zeroize();
    wrote?;
    Ok(key)
}

fn read_master(path: &Path) -> Result<MasterKey, CoreError> {
    let mut bytes = fs::read(path).map_err(|err| CoreError::from_io(&err))?;
    if bytes.len() != 32 {
        bytes.zeroize();
        return Err(CoreError::config("the load test key has the wrong length"));
    }
    let mut arr = [0_u8; 32];
    arr.copy_from_slice(&bytes);
    bytes.zeroize();
    let key = MasterKey::from_test_bytes(arr);
    arr.zeroize();
    Ok(key)
}

fn load_token() -> String {
    env::var("AFTERSIGHT_LOAD_TOKEN").unwrap_or_else(|_| "load".to_owned())
}

fn write_text(path: &Path, text: &str) -> Result<(), CoreError> {
    atomic_write(path, text.as_bytes())
}

#[derive(Default)]
struct CountingScreen {
    seq: AtomicU64,
}

impl ScreenSource for CountingScreen {
    fn list_monitors(&self) -> Result<Vec<aftersight_capture::Monitor>, CoreError> {
        Ok(vec![aftersight_capture::Monitor { id: 1, name: String::new(), width: 16, height: 16 }])
    }

    fn capture(
        &self,
        _monitor_id: i64,
        deadline: Instant,
        dest: &mut RgbaBuffer,
    ) -> Result<(), CoreError> {
        if Instant::now() >= deadline {
            return Err(CaptureError::deadline_error());
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        dest.prepare(16, 16);
        let bytes = dest.bytes_mut();
        bytes.fill(1);
        let stamp = seq.to_le_bytes();
        let n = stamp.len().min(bytes.len());
        bytes[..n].copy_from_slice(&stamp[..n]);
        Ok(())
    }
}

#[derive(Default)]
struct CountingText {
    seq: AtomicU64,
}

impl TextSource for CountingText {
    fn focused_text(&self, deadline: Instant) -> Result<AxSnapshot, CoreError> {
        if Instant::now() >= deadline {
            return Err(CaptureError::deadline_error());
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        Ok(AxSnapshot {
            bundle_id: "com.aftersight.loadtest".to_owned(),
            app_name: "Load".to_owned(),
            window_title: Some("load".to_owned()),
            url: None,
            text_nodes: vec![format!("n{seq}")],
            contains_secure_field: false,
            is_private_window: false,
            truncated: false,
        })
    }
}
