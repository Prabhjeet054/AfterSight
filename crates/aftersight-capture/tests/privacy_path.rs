//! Privacy path with a real database, ASM1 files, and JPEG parsers.
//!
//! Decrypting a screenshot and running OCR on it is out of scope. A Stripe key
//! that was visible on screen can still sit in the encrypted JPEG; Phase 0
//! records `redaction_count` and leaves those pixels in place.

use std::fs;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aftersight_capture::{
    AxSnapshot, DbMediaSealer, DbWriterSink, FrameSink, MockOcr, MockScreen, MockSystem, MockText,
    NodeFrame, PersistFrame, Pipeline, PipelineConfig, PipelineParts, ScreenRect, SinkError,
    Trigger, TriggerKind,
};
use aftersight_config::ScrubLevel;
use aftersight_core::{AppId, FrameId, Metrics, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    CaptureDb as Db, DbError, DbWriter, FrameWrite, NopMediaCleanup, TextSource, WriteError,
    WriterSecrets,
};
const TS: i64 = 1_700_000_000_000;

struct Store {
    dir: tempfile::TempDir,
    media: PathBuf,
    db: Db,
}

fn open_store() -> Store {
    let dir = tempfile::tempdir().expect("temp");
    let media = dir.path().join("media");
    fs::create_dir(&media).expect("media dir");
    let master = MasterKey::generate().expect("os rng");
    let db = Db::open(
        dir.path(),
        &derive_key(&master, KeyClass::Db, b"").expect("phase 0 key class"),
        WriterSecrets {
            media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class"),
            audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("phase 1 key class"),
            audit_key: derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class"),
        },
        Arc::new(NopMediaCleanup),
        "0.1.0-test",
        &TestClock::new(TS),
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open");
    Store { dir, media, db }
}

fn config() -> PipelineConfig {
    PipelineConfig {
        min_interval_ms: 0,
        coalesce: Duration::from_millis(300),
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
        encode_deadline: Duration::from_secs(2),
        persist_deadline: Duration::from_secs(5),
    }
}

fn shot(text: &str) -> AxSnapshot {
    AxSnapshot {
        bundle_id: "com.example.Notes".to_owned(),
        app_name: "Notes".to_owned(),
        window_title: None,
        url: None,
        text_nodes: vec![text.to_owned()],
        contains_secure_field: false,
        is_private_window: false,
        truncated: false,
    }
}

fn stripe_key() -> String {
    format!("{}_{}_{}", "sk", "live", "canarykey1")
}

fn fake_pem() -> String {
    let begin = format!("-----{} {}-----", "BEGIN", "PRIVATE KEY");
    let end = format!("-----{} {}-----", "END", "PRIVATE KEY");
    format!("{begin}\nMIIB\n{end}")
}

fn asm_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "asm") {
                found.push(path);
            }
        }
    }
    found
}

fn files_containing(root: &Path, needle: &str) -> Vec<PathBuf> {
    let bytes = needle.as_bytes();
    let mut found = Vec::new();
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
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let Ok(data) = fs::read(&path) else {
                continue;
            };
            if data.windows(bytes.len()).any(|window| window == bytes) {
                found.push(path);
            }
        }
    }
    found
}

async fn stored_rows(db: &Db) -> Vec<(i64, Option<String>, String)> {
    db.reader()
        .read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT frames.id, frames.media_path, frame_text.text
                     FROM frames
                     JOIN frame_text ON frame_text.frame_id = frames.id",
                )
                .map_err(|_| DbError::Operation)?;
            let mut rows = stmt.query([]).map_err(|_| DbError::Operation)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(|_| DbError::Operation)? {
                let id: i64 = row.get(0).map_err(|_| DbError::Operation)?;
                let media: Option<String> = row.get(1).map_err(|_| DbError::Operation)?;
                let text: String = row.get(2).map_err(|_| DbError::Operation)?;
                out.push((id, media, text));
            }
            Ok(out)
        })
        .await
        .expect("rows")
}

async fn settle(pipeline: &Pipeline) {
    tokio::time::sleep(Duration::from_millis(500)).await;
    pipeline.settled().await;
}

fn run_text(store: &Store, text: &str, sink: Arc<dyn FrameSink>) -> Pipeline {
    let sealer = Arc::new(DbMediaSealer::new(store.db.writer().clone(), &store.media));
    // The display is 8 × 8 pt at the origin; the text element covers its top half.
    let screen = MockScreen::new(1, 8, 8, 20);
    screen.set_shown(Some(ScreenRect { x: 0.0, y: 0.0, width: 8.0, height: 8.0 }));
    let source = MockText::new(shot(text));
    source.set_frames(vec![NodeFrame {
        node: 0,
        rect: ScreenRect { x: 0.0, y: 0.0, width: 8.0, height: 4.0 },
    }]);
    Pipeline::start(PipelineParts {
        screen: Arc::new(screen) as Arc<dyn aftersight_capture::ScreenSource>,
        text: Arc::new(source) as Arc<dyn aftersight_capture::TextSource>,
        ocr: Arc::new(MockOcr::new(vec![], Duration::ZERO))
            as Arc<dyn aftersight_capture::OcrEngine>,
        system: Arc::new(MockSystem::new()) as Arc<dyn aftersight_capture::SystemState>,
        sink,
        sealer,
        config: config(),
        metrics: Arc::new(Metrics::new()),
    })
}

struct RejectInsert {
    writer: DbWriter,
}

impl FrameSink for RejectInsert {
    fn persist<'a>(
        &'a self,
        frame: PersistFrame,
    ) -> Pin<Box<dyn Future<Output = Result<(), SinkError>> + Send + 'a>> {
        Box::pin(async move {
            let segment = self.writer.segment_for(frame.ts).await.map_err(|_| SinkError::Fault)?;
            let rx = self
                .writer
                .try_insert_frame(FrameWrite {
                    id: Some(frame.frame_id),
                    ts: frame.ts,
                    segment_id: segment,
                    monitor_id: frame.monitor_id,
                    app_id: AppId::from_raw(9_999_999),
                    window_title: frame.window_title,
                    url: frame.url,
                    media_path: frame.media_path,
                    phash: Some(frame.phash),
                    text_source: aftersight_capture::stored_text_source(frame.origin),
                    redaction_count: frame.redaction_count,
                    text: frame.text,
                })
                .map_err(map_write)?;
            match rx.await {
                Ok(Err(_)) => Err(SinkError::Rejected),
                Ok(Ok(_)) => Err(SinkError::Fault),
                Err(_) => Err(SinkError::Fault),
            }
        })
    }
}

fn map_write(error: WriteError) -> SinkError {
    match error {
        WriteError::Backpressure | WriteError::Timeout => SinkError::Backpressure,
        WriteError::Closed | WriteError::Db(DbError::Faulted) => SinkError::Fault,
        WriteError::Db(_) => SinkError::Rejected,
    }
}

#[tokio::test]
async fn a_private_key_row_has_no_media_file() {
    let store = open_store();
    let sink = Arc::new(DbWriterSink::new(store.db.writer().clone()));
    let pipeline = run_text(&store, &fake_pem(), sink);
    pipeline.push(Trigger::all(TriggerKind::WindowFocus, TS));
    settle(&pipeline).await;
    drop(pipeline);
    let rows = stored_rows(&store.db).await;
    assert_eq!(rows.len(), 1);
    let (id, media, text) = &rows[0];
    assert!(media.is_none(), "{media:?}");
    assert!(text.contains("[REDACTED:PRIVATEKEY]"));
    assert!(!text.contains("PRIVATE KEY"));
    let id_name = id.to_string();
    let named = asm_files(&store.media)
        .into_iter()
        .filter(|path| path.to_string_lossy().contains(&id_name))
        .count();
    assert_eq!(named, 0);
    assert!(asm_files(&store.media).is_empty());
}

#[tokio::test]
async fn a_stripe_key_is_absent_from_the_database_wal_and_media() {
    let key = stripe_key();
    let store = open_store();
    let sink = Arc::new(DbWriterSink::new(store.db.writer().clone()));
    let pipeline = run_text(&store, &key, sink);
    pipeline.push(Trigger::all(TriggerKind::WindowFocus, TS));
    settle(&pipeline).await;
    drop(pipeline);
    let rows = stored_rows(&store.db).await;
    assert_eq!(rows.len(), 1);
    let (id, media, text) = &rows[0];
    assert!(text.contains("[REDACTED:STRIPEKEY]"), "{text}");
    assert!(!text.contains(&key));
    let relative = media.as_deref().expect("the painted image is kept");
    let boxes = store.db.reader().frame_boxes(FrameId::from_raw(*id)).await.expect("boxes");
    assert_eq!(boxes.len(), 1, "the painted box is stored");
    assert!(boxes[0].redacted);
    assert_eq!(boxes[0].text, "[REDACTED:STRIPEKEY]");
    assert!((boxes[0].h - 0.5).abs() < 1e-6 && boxes[0].x.abs() < 1e-6);
    let file = store.media.join(relative);
    assert!(file.is_file(), "{}", file.display());
    let mode = fs::metadata(&file).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let bytes = fs::read(&file).expect("media");
    assert!(bytes.starts_with(b"ASM1"));
    assert!(!bytes.windows(key.len()).any(|window| window == key.as_bytes()));
    let db_hits = files_containing(store.dir.path(), &key);
    assert!(db_hits.is_empty(), "{db_hits:?}");
    assert!(store.dir.path().join("capture.db").is_file());
}

#[tokio::test]
async fn a_failed_insert_removes_the_media_and_startup_sweeps_orphans() {
    let store = open_store();
    let sink = Arc::new(RejectInsert { writer: store.db.writer().clone() });
    let pipeline = run_text(&store, "visible notes", sink);
    pipeline.push(Trigger::all(TriggerKind::WindowFocus, TS));
    settle(&pipeline).await;
    drop(pipeline);
    assert!(asm_files(&store.media).is_empty(), "media left after a failed insert");
    assert!(stored_rows(&store.db).await.is_empty());

    let kept = "planted/kept.asm";
    fs::create_dir_all(store.media.join("planted")).expect("plant");
    fs::write(store.media.join(kept), b"kept").expect("kept");
    fs::write(store.media.join("planted/orphan-a.asm"), b"a").expect("a");
    fs::write(store.media.join("planted/orphan-b.asm"), b"b").expect("b");
    let app = store.db.writer().upsert_app("com.example.Notes", "Notes").await.expect("app");
    let segment = store.db.writer().segment_for(TS).await.expect("segment");
    let rx = store
        .db
        .writer()
        .try_insert_frame(FrameWrite {
            id: Some(FrameId::from_raw(42)),
            ts: TS,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: None,
            url: None,
            media_path: Some(kept.to_owned()),
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: "kept row".to_owned(),
        })
        .expect("queue");
    rx.await.expect("reply").expect("insert");
    let removed = store.db.reconcile_media(&store.media).await.expect("sweep");
    assert_eq!(removed, 2);
    assert!(store.media.join(kept).is_file());
    assert!(!store.media.join("planted/orphan-a.asm").exists());
    assert!(!store.media.join("planted/orphan-b.asm").exists());
}
