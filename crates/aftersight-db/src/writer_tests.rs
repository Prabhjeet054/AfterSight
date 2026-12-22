#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::{AppId, FrameId, Metrics, SegmentId, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use rusqlite::params;

use crate::error::statement_error;
use crate::rows::{AuditWrite, FrameWrite, TextSource};
use crate::writer::TestControls;
use crate::{
    CaptureDb, DbError, FaultKind, NopMediaCleanup, WriteError, WriterSecrets,
    DEFAULT_READER_COUNT, WRITE_CHANNEL_CAPACITY,
};

const APP_VERSION: &str = "0.1.0-test";

struct Keys {
    master: MasterKey,
}

impl Keys {
    fn generate() -> Self {
        Self { master: MasterKey::generate().expect("os rng") }
    }

    fn db_key(&self) -> aftersight_crypto::DerivedKey {
        derive_key(&self.master, KeyClass::Db, b"").expect("phase 0 key class")
    }

    fn secrets(&self) -> WriterSecrets {
        WriterSecrets {
            media_root: derive_key(&self.master, KeyClass::MediaRoot, b"")
                .expect("phase 0 key class"),
            audio_root: derive_key(&self.master, KeyClass::AudioRoot, b"")
                .expect("phase 0 key class"),
            audit_key: derive_key(&self.master, KeyClass::Audit, b"").expect("phase 0 key class"),
        }
    }
}

fn open_db(dir: &std::path::Path, readers: usize) -> (CaptureDb, Arc<Metrics>, Keys) {
    let keys = Keys::generate();
    let metrics = Arc::new(Metrics::new());
    let db = CaptureDb::open(
        dir,
        &keys.db_key(),
        keys.secrets(),
        Arc::new(NopMediaCleanup),
        APP_VERSION,
        &TestClock::new(1_700_000_000_000),
        Arc::clone(&metrics),
        readers,
    )
    .expect("open");
    (db, metrics, keys)
}

fn frame(app: AppId, segment: SegmentId, ts: i64, media: Option<&str>) -> FrameWrite {
    FrameWrite {
        id: None,
        ts,
        segment_id: segment,
        monitor_id: 1,
        app_id: app,
        window_title: Some("notes".to_owned()),
        url: None,
        media_path: media.map(str::to_owned),
        phash: None,
        text_source: TextSource::Ax,
        redaction_count: 0,
        text: "hello from the frame".to_owned(),
    }
}

async fn seed(db: &CaptureDb) -> (AppId, SegmentId) {
    let writer = db.writer();
    let app = writer.upsert_app("com.example.notes", "Notes").await.expect("app");
    let segment =
        writer.insert_segment(1_700_000_000_000, None, Some("seg")).await.expect("segment");
    (app, segment)
}

#[tokio::test]
async fn batched_inserts_persist_and_a_constraint_does_not_drop_the_rest() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, _metrics, _keys) = open_db(dir.path(), DEFAULT_READER_COUNT);
    let (app, segment) = seed(&db).await;
    let writer = db.writer().clone();
    let mut joins = Vec::new();
    for producer in 0..8 {
        let writer = writer.clone();
        joins.push(tokio::spawn(async move {
            let mut out = Vec::new();
            for step in 0..16 {
                let ts = producer * 16 + step;
                let rx = writer.try_insert_frame(frame(app, segment, ts, None)).expect("queue");
                let id = rx.await.expect("reply").expect("insert");
                out.push((ts, id));
            }
            out
        }));
    }
    let mut rows = Vec::new();
    for join in joins {
        rows.extend(join.await.expect("join"));
    }
    rows.sort_by_key(|(ts, _)| *ts);
    assert_eq!(rows.len(), 128);
    let mut ids = std::collections::HashSet::new();
    for (index, (ts, id)) in rows.iter().enumerate() {
        assert_eq!(*ts, i64::try_from(index).expect("index"));
        assert!(ids.insert(id.as_raw()));
    }

    let mut gate = db.writer().test_controls();
    tokio::time::timeout(Duration::from_secs(2), gate.pause()).await.expect("pause");
    let good = db.writer().try_insert_frame(frame(app, segment, 10_000, None)).expect("good");
    let bad = db
        .writer()
        .try_insert_frame(frame(app, SegmentId::from_raw(999_999), 10_001, None))
        .expect("bad queued");
    gate.resume();
    assert!(good.await.expect("reply").is_ok());
    assert_eq!(bad.await.expect("reply"), Err(DbError::Constraint));

    let stored = db
        .reader()
        .read(move |conn| {
            conn.query_row("SELECT COUNT(*) FROM frames", [], |row| row.get::<_, i64>(0))
                .map_err(|err| statement_error(&err).into_db())
        })
        .await
        .expect("count");
    assert_eq!(stored, 129);
}

#[tokio::test]
async fn full_queue_returns_backpressure_without_blocking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, metrics, _keys) = open_db(dir.path(), 1);
    let (app, segment) = seed(&db).await;
    let mut gate = db.writer().test_controls();
    tokio::time::timeout(Duration::from_secs(2), gate.pause()).await.expect("pause");
    for index in 0..WRITE_CHANNEL_CAPACITY {
        let ts = i64::try_from(index).expect("index");
        db.writer().try_insert_frame(frame(app, segment, ts, None)).expect("queued");
    }
    let started = Instant::now();
    let err = db.writer().try_insert_frame(frame(app, segment, 50_000, None)).expect_err("full");
    let elapsed = started.elapsed();
    println!("backpressure try_send {elapsed:?}");
    assert!(elapsed < Duration::from_millis(1));
    assert_eq!(err, WriteError::Backpressure);
    assert_eq!(metrics.snapshot().frames_dropped_backpressure, 1);
    gate.resume();
}

#[tokio::test]
async fn injected_io_fault_rejects_later_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, metrics, _keys) = open_db(dir.path(), 1);
    let controls: TestControls = db.writer().test_controls();
    controls.inject(FaultKind::Io);
    let err = db.writer().upsert_app("com.example.fault", "Fault").await.expect_err("fault");
    assert_eq!(err, WriteError::Db(DbError::Faulted));
    assert_eq!(*db.writer().faults().borrow(), Some(FaultKind::Io));
    let again = db.writer().upsert_app("com.example.later", "Later").await.expect_err("later");
    assert_eq!(again, WriteError::Db(DbError::Faulted));
    assert_eq!(metrics.snapshot().db_write_errors, 1);
    let queued =
        db.writer().try_insert_frame(frame(AppId::from_raw(1), SegmentId::from_raw(1), 1, None));
    assert_eq!(queued.err(), Some(WriteError::Db(DbError::Faulted)));
    assert_eq!(metrics.snapshot().frames_dropped_backpressure, 0);
}

#[tokio::test]
async fn a_second_writer_in_this_process_is_already_running() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, metrics, keys) = open_db(dir.path(), 1);
    #[cfg(unix)]
    {
        let lock = std::fs::metadata(dir.path().join("writer.lock")).expect("lock");
        assert_eq!(lock.permissions().mode() & 0o777, 0o600);
    }
    let err = CaptureDb::open(
        dir.path(),
        &keys.db_key(),
        keys.secrets(),
        Arc::new(NopMediaCleanup),
        APP_VERSION,
        &TestClock::new(1),
        Arc::clone(&metrics),
        1,
    )
    .expect_err("second");
    assert_eq!(err, DbError::AlreadyRunning);
    let other = tempfile::tempdir().expect("other");
    let _second = CaptureDb::open(
        other.path(),
        &keys.db_key(),
        keys.secrets(),
        Arc::new(NopMediaCleanup),
        APP_VERSION,
        &TestClock::new(1),
        metrics,
        1,
    )
    .expect("other dir");
    drop(db);
}

#[tokio::test]
async fn readers_reject_updates_and_a_dropped_query_returns_the_connection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, _metrics, _keys) = open_db(dir.path(), 1);
    let err = db
        .reader()
        .read(|conn| {
            conn.execute("UPDATE apps SET display_name = ?1", params!["nope"])
                .map(|_| ())
                .map_err(|err| statement_error(&err).into_db())
        })
        .await
        .expect_err("update");
    assert_eq!(err, DbError::ReadOnly);

    let reader = db.reader().clone();
    {
        let slow = reader.read(|conn| {
            conn.query_row(
                "WITH RECURSIVE c(x) AS (
                    SELECT 1
                    UNION ALL
                    SELECT x + 1 FROM c WHERE x < 100000000
                 )
                 SELECT max(x) FROM c",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|_| ())
            .map_err(|err| statement_error(&err).into_db())
        });
        tokio::pin!(slow);
        let _ = tokio::time::timeout(Duration::from_millis(100), &mut slow).await;
    }

    let started = Instant::now();
    let value = tokio::time::timeout(
        Duration::from_millis(200),
        db.reader().read(|conn| {
            conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .map_err(|err| statement_error(&err).into_db())
        }),
    )
    .await
    .expect("connection returned")
    .expect("select");
    assert_eq!(value, 1);
    let elapsed = started.elapsed();
    println!("reader connection reused in {elapsed:?}");
    assert!(elapsed < Duration::from_millis(200));
}

#[tokio::test]
async fn ten_thousand_frames_from_eight_producers() {
    const TOTAL: i64 = 10_000;
    const PRODUCERS: i64 = 8;
    const EACH: i64 = TOTAL / PRODUCERS;
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, _metrics, _keys) = open_db(dir.path(), DEFAULT_READER_COUNT);
    let (app, segment) = seed(&db).await;
    let started = Instant::now();
    let mut joins = Vec::new();
    for producer in 0..PRODUCERS {
        let writer = db.writer().clone();
        joins.push(tokio::spawn(async move {
            let mut pending = Vec::new();
            let mut done = Vec::new();
            for step in 0..EACH {
                let ts = producer * EACH + step;
                loop {
                    match writer.try_insert_frame(frame(app, segment, ts, None)) {
                        Ok(rx) => {
                            pending.push((ts, rx));
                            break;
                        }
                        Err(WriteError::Backpressure) => {
                            if let Some((queued_ts, rx)) = pending.pop() {
                                let id = rx.await.expect("reply").expect("insert");
                                done.push((queued_ts, id));
                            } else {
                                tokio::task::yield_now().await;
                            }
                        }
                        Err(err) => panic!("enqueue {err:?}"),
                    }
                }
            }
            for (queued_ts, rx) in pending {
                let id = rx.await.expect("reply").expect("insert");
                done.push((queued_ts, id));
            }
            done
        }));
    }
    let mut rows = Vec::with_capacity(10_000);
    for join in joins {
        rows.extend(join.await.expect("join"));
    }
    let elapsed = started.elapsed();
    let rate = 10_000.0 / elapsed.as_secs_f64();
    println!("10000 InsertFrame in {elapsed:?} ({rate:.0} frames/s)");
    rows.sort_by_key(|(ts, _)| *ts);
    assert_eq!(rows.len(), 10_000);
    let mut ids = std::collections::HashSet::new();
    for (index, (ts, id)) in rows.iter().enumerate() {
        assert_eq!(*ts, i64::try_from(index).expect("index"));
        assert!(ids.insert(id.as_raw()), "duplicate id");
    }
    let stored = db
        .reader()
        .read(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, ts FROM frames ORDER BY ts ASC, id ASC")
                .map_err(|err| statement_error(&err).into_db())?;
            let mapped = stmt
                .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
                .map_err(|err| statement_error(&err).into_db())?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err).into_db())
        })
        .await
        .expect("read back");
    assert_eq!(stored.len(), 10_000);
    for (index, (_id, ts)) in stored.iter().enumerate() {
        assert_eq!(*ts, i64::try_from(index).expect("index"));
    }
}

// Unix only: it changes mode bits under an open writer. Windows file
// attributes do not apply to handles already open.
#[cfg(unix)]
#[tokio::test]
async fn read_only_files_do_not_fault_an_open_writer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, _metrics, _keys) = open_db(dir.path(), 1);
    let _ = seed(&db).await;
    let db_path = dir.path().join("capture.db");
    for path in [
        db_path.clone(),
        crate::open::sibling(&db_path, "-wal"),
        crate::open::sibling(&db_path, "-shm"),
    ] {
        if path.exists() {
            let mut permissions = std::fs::metadata(&path).expect("meta").permissions();
            permissions.set_mode(0o444);
            std::fs::set_permissions(&path, permissions).expect("chmod");
        }
    }
    let result = db.writer().upsert_app("com.example.afterchmod", "After").await;
    for path in [
        db_path.clone(),
        crate::open::sibling(&db_path, "-wal"),
        crate::open::sibling(&db_path, "-shm"),
    ] {
        if path.exists() {
            let mut permissions = std::fs::metadata(&path).expect("meta").permissions();
            permissions.set_mode(0o600);
            std::fs::set_permissions(&path, permissions).expect("restore");
        }
    }
    assert!(result.is_ok(), "{result:?}");
    assert!(db.writer().faults().borrow().is_none());
}

#[tokio::test]
async fn forget_and_shred_remove_rows_and_return_media_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, _metrics, _keys) = open_db(dir.path(), 1);
    let (app, segment) = seed(&db).await;
    let kept = dir.path().join("kept.bin");
    std::fs::write(&kept, b"ciphertext").expect("media");
    let first = db
        .writer()
        .try_insert_frame(frame(app, segment, 10, Some(kept.to_str().expect("utf8"))))
        .expect("queue");
    let first_id: FrameId = first.await.expect("reply").expect("insert");
    let other = db.writer().insert_segment(20, None, None).await.expect("segment");
    let second =
        db.writer().try_insert_frame(frame(app, other, 30, Some("other.bin"))).expect("queue");
    let _second_id = second.await.expect("reply").expect("insert");

    let forgotten = db.writer().forget_range(10, 10, 40).await.expect("forget");
    assert_eq!(forgotten.frames_removed, 1);
    assert_eq!(forgotten.media_paths(), &[kept.to_str().expect("utf8").to_owned()]);
    assert!(kept.exists());
    let gone = db
        .reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM frames WHERE id = ?1",
                params![first_id.as_raw()],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| statement_error(&err).into_db())
        })
        .await
        .expect("count");
    assert_eq!(gone, 0);

    let shredded = db.writer().shred_segment(other, 50).await.expect("shred");
    assert_eq!(shredded.frames_removed, 1);
    assert_eq!(shredded.media_paths(), &["other.bin".to_owned()]);

    let token = db.writer().create_token("cli", "read", &[9u8; 32], 60).await.expect("token");
    db.writer().touch_token(token, 70).await.expect("touch");
    db.writer().revoke_token(token, 80).await.expect("revoke");
    db.writer().revoke_token(token, 90).await.expect("second revoke");
    let err = db.writer().touch_token(token, 100).await.expect_err("revoked");
    assert_eq!(err, WriteError::Db(DbError::Constraint));

    let audit = db
        .writer()
        .insert_audit(AuditWrite {
            ts: 110,
            actor_token_id: Some(token),
            action: "forget".to_owned(),
            target: None,
            result: "ok".to_owned(),
            prev_hmac: None,
            hmac: vec![3u8; 32],
        })
        .await
        .expect("audit");
    assert!(audit > 0);
    let session = db.writer().start_session(120).await.expect("session");
    db.writer().end_session(session, 130, Some("stopped")).await.expect("end");
    let rendered = format!("{shredded:?}");
    assert!(!rendered.contains("other.bin"));
}

#[tokio::test]
async fn flush_commits_the_open_batch_and_checkpoints_the_wal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, _metrics, _keys) = open_db(dir.path(), DEFAULT_READER_COUNT);
    let (app, segment) = seed(&db).await;
    let writer = db.writer().clone();
    let pending = writer.try_insert_frame(frame(app, segment, 42, None)).expect("queue");
    writer.flush_and_checkpoint().await.expect("checkpoint");
    let id = pending.await.expect("reply").expect("insert");
    assert!(id.as_raw() > 0);
    let session = writer.start_session(43).await.expect("session");
    writer.flush_and_checkpoint().await.expect("second checkpoint");
    writer.end_session(session, 44, Some("sigterm")).await.expect("end");
    assert!(dir.path().join("capture.db").is_file());
}
