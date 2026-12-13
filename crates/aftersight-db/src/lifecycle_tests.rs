//! Retention, forget, and the media cleanup hook.

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::{AppId, Clock, FrameId, Metrics, SegmentId, TestClock};
use aftersight_crypto::{
    decrypt_stream, derive_key, encrypt_to_file, unwrap_segment_key, KeyClass, MasterKey,
    MediaKeyId, WrappedSegmentKey,
};

use crate::lifecycle::{hour_end, hour_start, SEGMENT_MS};
use crate::media::MediaCleanup;
use crate::rows::{FrameWrite, TextSource};
use crate::{
    CaptureDb, DbError, DirectoryMediaCleanup, NopMediaCleanup, SearchQuery, WriteError,
    WriterSecrets,
};

fn open(dir: &std::path::Path, master: &MasterKey, cleanup: Arc<dyn MediaCleanup>) -> CaptureDb {
    open_clock(dir, master, cleanup, &TestClock::new(1))
}

fn open_clock(
    dir: &Path,
    master: &MasterKey,
    cleanup: Arc<dyn MediaCleanup>,
    clock: &dyn Clock,
) -> CaptureDb {
    let secrets = WriterSecrets {
        media_root: derive_key(master, KeyClass::MediaRoot, b"").expect("phase 0 key class"),
        audio_root: derive_key(master, KeyClass::AudioRoot, b"").expect("phase 1 key class"),
        audit_key: derive_key(master, KeyClass::Audit, b"").expect("phase 0 key class"),
    };
    CaptureDb::open(
        dir,
        &derive_key(master, KeyClass::Db, b"").expect("phase 0 key class"),
        secrets,
        cleanup,
        "0.1.0-test",
        clock,
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open")
}

async fn reopen(
    dir: &std::path::Path,
    master: &MasterKey,
    cleanup: Arc<dyn MediaCleanup>,
) -> CaptureDb {
    for _ in 0..50 {
        match CaptureDb::open(
            dir,
            &derive_key(master, KeyClass::Db, b"").expect("phase 0 key class"),
            WriterSecrets {
                media_root: derive_key(master, KeyClass::MediaRoot, b"")
                    .expect("phase 0 key class"),
                audio_root: derive_key(master, KeyClass::AudioRoot, b"")
                    .expect("phase 0 key class"),
                audit_key: derive_key(master, KeyClass::Audit, b"").expect("phase 0 key class"),
            },
            cleanup.clone(),
            "0.1.0-test",
            &TestClock::new(1),
            Arc::new(Metrics::new()),
            1,
        ) {
            Ok(db) => return db,
            Err(DbError::AlreadyRunning) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(err) => panic!("reopen {err:?}"),
        }
    }
    panic!("writer lock stayed held");
}

async fn frame(db: &CaptureDb, segment: SegmentId, ts: i64, text: &str, media: Option<&str>) {
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let queued = db
        .writer()
        .try_insert_frame(FrameWrite {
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
            text: text.to_owned(),
        })
        .expect("queue");
    queued.await.expect("reply").expect("insert");
}

async fn key_is_null(db: &CaptureDb, id: i64) -> bool {
    db.reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT wrapped_key IS NULL FROM segments WHERE id = ?1",
                rusqlite::params![id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|err| crate::error::statement_error(&err).into_db())
        })
        .await
        .expect("key")
}

async fn audit_count(db: &CaptureDb, action: &str) -> i64 {
    let action = action.to_owned();
    db.reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM audit_log WHERE action = ?1",
                rusqlite::params![action],
                |row| row.get(0),
            )
            .map_err(|err| crate::error::statement_error(&err).into_db())
        })
        .await
        .expect("audit")
}

fn file_has(path: &Path, needle: &[u8]) -> bool {
    match std::fs::read(path) {
        Ok(bytes) if needle.len() <= bytes.len() => {
            bytes.windows(needle.len()).any(|window| window == needle)
        }
        _ => false,
    }
}

fn file_len(path: &Path) -> Option<u64> {
    std::fs::symlink_metadata(path).ok().map(|meta| meta.len())
}

fn percentile(samples: &[Duration], numerator: usize) -> Duration {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let len = sorted.len();
    let rank = len.saturating_mul(numerator).saturating_add(99) / 100;
    sorted[rank.saturating_sub(1).min(len.saturating_sub(1))]
}

struct CountingCleanup {
    root: DirectoryMediaCleanup,
    bytes: AtomicU64,
}

impl MediaCleanup for CountingCleanup {
    fn remove(&self, relative: &str) -> bool {
        let removed = self.root.remove(relative);
        if removed {
            self.bytes.store(0, Ordering::SeqCst);
        }
        removed
    }

    fn stored_bytes(&self) -> u64 {
        self.bytes.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn an_hour_owns_one_wrapped_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let master = MasterKey::generate().expect("os rng");
    let db = open(dir.path(), &master, Arc::new(NopMediaCleanup));
    let ts = 1_700_000_000_000;
    let first = db.writer().segment_for(ts).await.expect("hour");
    let same = db.writer().segment_for(ts + 1_000).await.expect("same hour");
    let next = db.writer().segment_for(ts + SEGMENT_MS).await.expect("next hour");
    assert_eq!(first, same);
    assert_ne!(first, next);
    assert_eq!(hour_start(ts) + SEGMENT_MS - 1, hour_end(ts));

    let id = first.as_raw();
    let bytes = db
        .reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT wrapped_key FROM segments WHERE id = ?1",
                rusqlite::params![id],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(|err| crate::error::statement_error(&err).into_db())
        })
        .await
        .expect("blob");
    let wrapped = WrappedSegmentKey::from_bytes(&bytes).expect("blob");
    let media = derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class");
    unwrap_segment_key(&media, first, &wrapped).expect("unwrap");
}

#[tokio::test]
async fn retention_shreds_old_segments_and_keeps_the_open_hour() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media");
    std::fs::write(media.join("old.bin"), b"ciphertext").expect("file");
    let master = MasterKey::generate().expect("os rng");
    let db = open(dir.path(), &master, Arc::new(DirectoryMediaCleanup::new(&media)));
    let now = 1_700_000_000_000;
    let old_ts = now - 40 * 86_400_000;
    let old = db.writer().segment_for(old_ts).await.expect("old");
    let live = db.writer().segment_for(now).await.expect("live");
    frame(&db, old, old_ts, "ancient secret", Some("old.bin")).await;
    frame(&db, live, now, "still here", None).await;

    let report = db.writer().retain(now, 30, 20).await.expect("retain");
    assert!(report.segments_shredded >= 1);
    assert!(report.frames_removed >= 1);
    assert!(key_is_null(&db, old.as_raw()).await);
    assert!(!key_is_null(&db, live.as_raw()).await);
    assert!(!media.join("old.bin").exists());
    let hits = db.reader().search(SearchQuery::new("ancient")).await.expect("search");
    assert!(hits.hits.is_empty());
    let kept = db.reader().search(SearchQuery::new("still")).await.expect("kept");
    assert_eq!(kept.hits.len(), 1);
    assert!(audit_count(&db, "segment.shred").await >= 1);
}

#[tokio::test]
async fn storage_cap_shreds_the_oldest_segment_until_under_ninety_percent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media");
    std::fs::write(media.join("bulk.bin"), vec![7_u8; 64]).expect("file");
    let cleanup = Arc::new(CountingCleanup {
        root: DirectoryMediaCleanup::new(&media),
        bytes: AtomicU64::new(2_000_000_000),
    });
    let master = MasterKey::generate().expect("os rng");
    let db = open(dir.path(), &master, cleanup.clone());
    let now = 1_700_000_123_000;
    let old_ts = hour_start(now) - 2 * SEGMENT_MS;
    let old = db.writer().segment_for(old_ts).await.expect("old");
    let live = db.writer().segment_for(now).await.expect("live");
    frame(&db, old, old_ts, "bulk frame", Some("bulk.bin")).await;
    frame(&db, live, now, "live frame", None).await;

    db.writer().retain(now, 30, 1).await.expect("cap");
    assert!(key_is_null(&db, old.as_raw()).await);
    assert!(!key_is_null(&db, live.as_raw()).await);
    assert_eq!(cleanup.stored_bytes(), 0);
    assert!(!media.join("bulk.bin").exists());
    let hits = db.reader().search(SearchQuery::new("live")).await.expect("live");
    assert_eq!(hits.hits.len(), 1);
}

#[tokio::test]
async fn forget_last_and_a_covered_hour_shreds_its_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let master = MasterKey::generate().expect("os rng");
    let db = open(dir.path(), &master, Arc::new(NopMediaCleanup));
    let now = hour_start(1_700_000_000_000) + 30 * 60_000;
    let recent = db.writer().segment_for(now - 10 * 60_000).await.expect("recent");
    let older = db.writer().segment_for(now - 2 * 3_600_000).await.expect("older");
    frame(&db, recent, now - 10 * 60_000, "last ten", Some("recent.bin")).await;
    frame(&db, older, now - 2 * 3_600_000, "two hours", None).await;

    let forgotten = db.writer().forget_last(15, now).await.expect("forget last");
    assert_eq!(forgotten.frames_removed, 1);
    assert_eq!(forgotten.media_paths(), &["recent.bin".to_owned()]);
    assert!(!key_is_null(&db, recent.as_raw()).await, "partial hour keeps its key");
    let hits = db.reader().search(SearchQuery::new("ten")).await.expect("search");
    assert!(hits.hits.is_empty());
    let kept = db.reader().search(SearchQuery::new("hours")).await.expect("older");
    assert_eq!(kept.hits.len(), 1);

    let hour = hour_start(now - 2 * 3_600_000);
    db.writer().forget_range(hour, hour_end(hour), now).await.expect("whole hour");
    assert!(key_is_null(&db, older.as_raw()).await);
    assert!(audit_count(&db, "forget").await >= 2);
}

#[tokio::test]
async fn a_stopped_shred_resumes_after_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media");
    std::fs::write(media.join("keep.bin"), b"still-on-disk").expect("file");
    let master = MasterKey::generate().expect("os rng");
    let cleanup = Arc::new(DirectoryMediaCleanup::new(&media));
    let db = open(dir.path(), &master, cleanup.clone());
    let now = 1_700_000_000_000;
    let old_ts = now - 40 * 86_400_000;
    let old = db.writer().segment_for(old_ts).await.expect("old");
    frame(&db, old, old_ts, "resume me", Some("keep.bin")).await;
    db.writer().test_controls().stop_after_key_shred();
    let err = db.writer().retain(now, 30, 20).await.expect_err("stopped");
    assert_eq!(err, WriteError::Db(DbError::Interrupted));
    assert!(key_is_null(&db, old.as_raw()).await);
    assert!(media.join("keep.bin").exists());
    let hits = db.reader().search(SearchQuery::new("resume")).await.expect("still indexed");
    assert_eq!(hits.hits.len(), 1);
    drop(db);

    let db = reopen(dir.path(), &master, cleanup).await;
    for _ in 0..50 {
        let hits = db.reader().search(SearchQuery::new("resume")).await.expect("poll");
        if hits.hits.is_empty() && !media.join("keep.bin").exists() {
            assert!(audit_count(&db, "segment.shred").await >= 1);
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("restart did not finish the shred");
}

const DAY_MS: i64 = 86_400_000;

#[tokio::test]
async fn forty_days_of_frames_drop_after_thirty() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media");
    let master = MasterKey::generate().expect("os rng");
    let start = hour_start(1_700_000_000_000);
    let clock = TestClock::new(start);
    let db = open_clock(dir.path(), &master, Arc::new(DirectoryMediaCleanup::new(&media)), &clock);

    for day in 0..40 {
        let ts = clock.now_ms();
        let segment = db.writer().segment_for(ts).await.expect("segment");
        let mut text = String::from("d");
        text.push_str(&day.to_string());
        text.push_str("token");
        let mut name = String::from("d");
        name.push_str(&day.to_string());
        name.push_str(".bin");
        std::fs::write(media.join(&name), text.as_bytes()).expect("media");
        frame(&db, segment, ts, &text, Some(&name)).await;
        clock.advance(DAY_MS);
    }
    let now = clock.now_ms();
    assert_eq!(now, start + 40 * DAY_MS);

    let report = db.writer().retain(now, 30, 20).await.expect("retain");
    let cutoff = now - 30 * DAY_MS;
    let (old_frames, old_keys, kept_frames, kept_without_key, shreds) = db
        .reader()
        .read(move |conn| {
            let old_frames: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM frames
                     WHERE segment_id IN (SELECT id FROM segments WHERE started_at < ?1)",
                    rusqlite::params![cutoff],
                    |row| row.get(0),
                )
                .map_err(|err| crate::error::statement_error(&err).into_db())?;
            let old_keys: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM segments WHERE started_at < ?1 AND wrapped_key IS NOT NULL",
                    rusqlite::params![cutoff],
                    |row| row.get(0),
                )
                .map_err(|err| crate::error::statement_error(&err).into_db())?;
            let kept_frames: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM frames
                     WHERE segment_id IN (SELECT id FROM segments WHERE started_at >= ?1)",
                    rusqlite::params![cutoff],
                    |row| row.get(0),
                )
                .map_err(|err| crate::error::statement_error(&err).into_db())?;
            let kept_without_key: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM segments
                     WHERE started_at >= ?1 AND wrapped_key IS NULL",
                    rusqlite::params![cutoff],
                    |row| row.get(0),
                )
                .map_err(|err| crate::error::statement_error(&err).into_db())?;
            let shreds: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM audit_log WHERE action = 'segment.shred' AND result = 'ok' AND length(hmac) = 32",
                    [],
                    |row| row.get(0),
                )
                .map_err(|err| crate::error::statement_error(&err).into_db())?;
            Ok((old_frames, old_keys, kept_frames, kept_without_key, shreds))
        })
        .await
        .expect("counts");

    assert_eq!(old_frames, 0);
    assert_eq!(old_keys, 0);
    assert_eq!(kept_frames, 30);
    assert_eq!(kept_without_key, 0);
    assert_eq!(report.segments_shredded, 10);
    assert_eq!(shreds, 10);
    for day in 0..10 {
        let mut text = String::from("d");
        text.push_str(&day.to_string());
        text.push_str("token");
        let hits = db.reader().search(SearchQuery::new(&text)).await.expect("old search");
        assert!(hits.hits.is_empty(), "day {day}");
        let mut name = String::from("d");
        name.push_str(&day.to_string());
        name.push_str(".bin");
        assert!(!media.join(name).exists());
    }
    let kept = db.reader().search(SearchQuery::new("d10token")).await.expect("kept");
    assert_eq!(kept.hits.len(), 1);
    assert!(media.join("d10.bin").exists());
    assert!(media.join("d39.bin").exists());
}

#[tokio::test]
async fn key_deletion_makes_media_undecryptable_until_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media_dir = dir.path().join("media");
    std::fs::create_dir(&media_dir).expect("media");
    let master = MasterKey::generate().expect("os rng");
    let media_root = derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class");
    let cleanup = Arc::new(DirectoryMediaCleanup::new(&media_dir));
    let db = open(dir.path(), &master, cleanup.clone());
    let now = 1_700_000_000_000;
    let old_ts = now - 40 * DAY_MS;
    let old = db.writer().segment_for(old_ts).await.expect("old");
    let live = db.writer().segment_for(now).await.expect("live");
    let frame_id = insert_id(&db, old, old_ts, "sealedframe", Some("sealed.bin")).await;
    let path = media_dir.join("sealed.bin");
    let plain = b"media-plain-9c2e-unrecoverable";
    {
        let bytes = wrapped_bytes(&db, old.as_raw()).await.expect("wrapped");
        let wrapped = WrappedSegmentKey::from_bytes(&bytes).expect("blob");
        let key = unwrap_segment_key(&media_root, old, &wrapped).expect("unwrap");
        encrypt_to_file(&key, &MediaKeyId::new([9; 16]), frame_id, &plain[..], &path)
            .expect("seal");
        let file = std::fs::File::open(&path).expect("open media");
        let mut reader = decrypt_stream(&key, frame_id, file).expect("header");
        let mut got = Vec::new();
        reader.read_to_end(&mut got).expect("decrypt before shred");
        assert_eq!(got, plain);
    }

    db.writer().test_controls().stop_after_key_shred();
    let err = db.writer().retain(now, 30, 20).await.expect_err("stopped");
    assert_eq!(err, WriteError::Db(DbError::Interrupted));
    assert!(path.exists(), "file remains after the key is deleted");
    assert!(wrapped_bytes(&db, old.as_raw()).await.is_none());
    let stored = std::fs::read(&path).expect("ciphertext");
    assert!(!stored.windows(plain.len()).any(|window| window == plain));

    let live_bytes = wrapped_bytes(&db, live.as_raw()).await.expect("live key");
    let live_key = unwrap_segment_key(
        &media_root,
        live,
        &WrappedSegmentKey::from_bytes(&live_bytes).expect("live blob"),
    )
    .expect("live unwrap");
    let file = std::fs::File::open(&path).expect("still there");
    let mut reader = decrypt_stream(&live_key, frame_id, file).expect("header parses");
    let mut got = Vec::new();
    assert!(reader.read_to_end(&mut got).is_err(), "the deleted key cannot be recovered");
    let hits = db.reader().search(SearchQuery::new("sealedframe")).await.expect("indexed");
    assert_eq!(hits.hits.len(), 1);
    drop(db);

    let db = reopen(dir.path(), &master, cleanup).await;
    for _ in 0..50 {
        let hits = db.reader().search(SearchQuery::new("sealedframe")).await.expect("poll");
        if hits.hits.is_empty() && !path.exists() {
            assert!(audit_count(&db, "segment.shred").await >= 1);
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("restart did not finish media cleanup");
}

#[tokio::test]
async fn forget_last_fifteen_clears_search_timeline_media_and_raw_bytes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media");
    let master = MasterKey::generate().expect("os rng");
    let db = open(dir.path(), &master, Arc::new(DirectoryMediaCleanup::new(&media)));
    let now = hour_start(1_700_000_000_000) + 30 * 60_000;
    let recent = db.writer().segment_for(now).await.expect("hour");
    let older = db.writer().segment_for(now - 2 * 3_600_000).await.expect("older");
    let canary = "zq7canaryforgetk3m9";
    std::fs::write(media.join("canary.bin"), b"ciphertext").expect("file");
    frame(&db, recent, now - 5 * 60_000, canary, Some("canary.bin")).await;
    frame(&db, recent, now - 10 * 60_000, "recentother", None).await;
    frame(&db, recent, now - 20 * 60_000, "keeperoutside", None).await;
    frame(&db, older, now - 2 * 3_600_000, "olderhour", None).await;

    let db_path = dir.path().join("capture.db");
    let wal_path = dir.path().join("capture.db-wal");
    let needle = canary.as_bytes();
    let before_db = file_has(&db_path, needle);
    let before_wal = file_has(&wal_path, needle);
    let before_wal_len = file_len(&wal_path);

    db.writer().forget_last(15, now).await.expect("forget");
    let checkpoint_db = file_has(&db_path, needle);
    let checkpoint_wal = file_has(&wal_path, needle);
    let checkpoint_wal_len = file_len(&wal_path);

    let forgotten = db.reader().search(SearchQuery::new(canary)).await.expect("canary");
    assert!(forgotten.hits.is_empty());
    let other = db.reader().search(SearchQuery::new("recentother")).await.expect("other");
    assert!(other.hits.is_empty());
    let mut window = SearchQuery::new("");
    window.from = Some(now - 15 * 60_000);
    window.to = Some(now);
    let timeline = db.reader().search(window).await.expect("timeline");
    assert!(timeline.hits.is_empty());
    let mut kept_window = SearchQuery::new("");
    kept_window.from = Some(now - 20 * 60_000);
    kept_window.to = Some(now - 16 * 60_000);
    let kept = db.reader().search(kept_window).await.expect("kept timeline");
    assert_eq!(kept.hits.len(), 1);
    let older_hits = db.reader().search(SearchQuery::new("olderhour")).await.expect("older");
    assert_eq!(older_hits.hits.len(), 1);
    assert!(!media.join("canary.bin").exists());
    assert!(audit_count(&db, "forget").await >= 1);

    let after_db = file_has(&db_path, needle);
    let after_wal = file_has(&wal_path, needle);
    eprintln!(
        "canary before_db={before_db} before_wal={before_wal} before_wal_len={before_wal_len:?} checkpoint_db={checkpoint_db} checkpoint_wal={checkpoint_wal} checkpoint_wal_len={checkpoint_wal_len:?} after_db={after_db} after_wal={after_wal} wal_len={:?}",
        file_len(&wal_path)
    );
    assert!(!checkpoint_db, "canary remains in the database file after checkpoint");
    assert!(!checkpoint_wal, "canary remains in the wal file after checkpoint");
    assert!(!after_db, "canary remains in the database file");
    assert!(!after_wal, "canary remains in the wal file");
}

#[tokio::test]
async fn interrupted_forget_resumes_on_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media");
    std::fs::write(media.join("hour.bin"), b"hour-bytes").expect("file");
    let master = MasterKey::generate().expect("os rng");
    let cleanup = Arc::new(DirectoryMediaCleanup::new(&media));
    let db = open(dir.path(), &master, cleanup.clone());
    let hour = hour_start(1_700_000_000_000);
    let segment = db.writer().segment_for(hour + 1_000).await.expect("hour");
    frame(&db, segment, hour + 1_000, "forgetme", Some("hour.bin")).await;
    db.writer().test_controls().stop_after_key_shred();
    let err =
        db.writer().forget_range(hour, hour_end(hour), hour + 60_000).await.expect_err("crash");
    assert_eq!(err, WriteError::Db(DbError::Interrupted));
    assert_eq!(incomplete_forgets(&db).await, 1);
    assert!(key_is_null(&db, segment.as_raw()).await);
    assert!(media.join("hour.bin").exists());
    let hits = db.reader().search(SearchQuery::new("forgetme")).await.expect("still there");
    assert_eq!(hits.hits.len(), 1);
    drop(db);

    let db = reopen(dir.path(), &master, cleanup).await;
    for _ in 0..50 {
        let hits = db.reader().search(SearchQuery::new("forgetme")).await.expect("poll");
        if hits.hits.is_empty()
            && !media.join("hour.bin").exists()
            && incomplete_forgets(&db).await == 0
        {
            assert!(audit_count(&db, "forget").await >= 1);
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("interrupted forget did not finish");
}

#[tokio::test]
async fn insert_p99_during_a_hundred_thousand_row_retention() {
    let dir = tempfile::tempdir().expect("tempdir");
    let master = MasterKey::generate().expect("os rng");
    let db = open(dir.path(), &master, Arc::new(NopMediaCleanup));
    let now = hour_start(1_700_000_000_000) + 30 * 60_000;
    let old_ts = hour_start(now - 40 * DAY_MS);
    let old = db.writer().segment_for(old_ts).await.expect("old");
    let live = db.writer().segment_for(now).await.expect("live");
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    seed_frames(&db, app, old, old_ts, 100_000).await;

    let writer = db.writer().clone();
    let retain = tokio::spawn(async move { writer.retain(now, 30, 20).await });
    let mut samples = Vec::new();
    let mut seq = 0_i64;
    while !retain.is_finished() {
        let started = Instant::now();
        let queued = db
            .writer()
            .try_insert_frame(FrameWrite {
                id: None,
                ts: now,
                segment_id: live,
                monitor_id: 1,
                app_id: app,
                window_title: None,
                url: None,
                media_path: None,
                phash: None,
                text_source: TextSource::Ax,
                redaction_count: 0,
                text: "live".to_owned(),
            })
            .expect("queue");
        queued.await.expect("reply").expect("insert");
        samples.push(started.elapsed());
        seq += 1;
        tokio::task::yield_now().await;
    }
    let report = retain.await.expect("join").expect("retain");
    assert_eq!(report.frames_removed, 100_000);
    assert!(samples.len() >= 64, "retention finished before a live batch was measured");
    // The mechanism behind the budget, independent of disk speed: the writer
    // services a waiting insert between delete transactions, so one insert
    // completes per batch. If retention ran batches back to back while an
    // insert waited, there would be far fewer samples than batches.
    let batches =
        100_000_usize.div_ceil(usize::try_from(crate::write_sql::DELETE_BATCH).expect("batch"));
    assert!(
        samples.len() * 10 >= batches * 9,
        "{} live inserts completed during {batches} delete batches; inserts waited behind several batches",
        samples.len()
    );
    let p99 = percentile(&samples, 99);
    let p50 = percentile(&samples, 50);
    let max = samples.iter().copied().max().unwrap_or_default();
    eprintln!(
        "retention-insert n={} p50_ms={:.3} p99_ms={:.3} max_ms={:.3} over5ms={}",
        samples.len(),
        p50.as_secs_f64() * 1_000.0,
        p99.as_secs_f64() * 1_000.0,
        max.as_secs_f64() * 1_000.0,
        samples.iter().filter(|sample| **sample >= Duration::from_millis(5)).count()
    );
    // A coarse guard that holds on a loaded CI runner or a debug build: no
    // insert waits for the whole retention job. The first sample may wait out
    // the 250 ms idle batch timer before retention becomes the writer's work.
    assert!(p99 < Duration::from_millis(250), "p99 {p99:?} with {seq} live frames");
    assert!(max < Duration::from_secs(2), "max {max:?}: an insert waited for the retention job");
    // The documented budget (docs/PERF_BUDGET.md) is wall-clock fsync time, so
    // it is only meaningful on a quiet machine in a release build:
    // `just perf-budget`.
    if std::env::var_os("AFTERSIGHT_PERF_BUDGET").is_some() {
        assert!(p99 < Duration::from_millis(50), "budget: p99 {p99:?} with {seq} live frames");
    }
    assert!(audit_count(&db, "segment.shred").await >= 1);
}

async fn insert_id(
    db: &CaptureDb,
    segment: SegmentId,
    ts: i64,
    text: &str,
    media: Option<&str>,
) -> FrameId {
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    db.writer()
        .try_insert_frame(FrameWrite {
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
            text: text.to_owned(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("insert")
}

async fn wrapped_bytes(db: &CaptureDb, id: i64) -> Option<Vec<u8>> {
    db.reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT wrapped_key FROM segments WHERE id = ?1",
                rusqlite::params![id],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .map_err(|err| crate::error::statement_error(&err).into_db())
        })
        .await
        .expect("wrapped")
}

async fn incomplete_forgets(db: &CaptureDb) -> i64 {
    db.reader()
        .read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM forget_requests WHERE completed_at IS NULL",
                [],
                |row| row.get(0),
            )
            .map_err(|err| crate::error::statement_error(&err).into_db())
        })
        .await
        .expect("forget requests")
}

async fn seed_frames(db: &CaptureDb, app: AppId, segment: SegmentId, ts0: i64, count: i64) {
    let mut pending = Vec::with_capacity(64);
    for i in 0..count {
        let queued = db
            .writer()
            .try_insert_frame(FrameWrite {
                id: None,
                ts: ts0 + i,
                segment_id: segment,
                monitor_id: 1,
                app_id: app,
                window_title: None,
                url: None,
                media_path: None,
                phash: None,
                text_source: TextSource::Ax,
                redaction_count: 0,
                text: "bulk".to_owned(),
            })
            .expect("queue");
        pending.push(queued);
        if pending.len() == 64 {
            drain(&mut pending).await;
        }
    }
    drain(&mut pending).await;
}

async fn drain(pending: &mut Vec<tokio::sync::oneshot::Receiver<Result<FrameId, DbError>>>) {
    for queued in pending.drain(..) {
        queued.await.expect("reply").expect("seed");
    }
}
