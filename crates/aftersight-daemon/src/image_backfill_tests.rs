//! The stored-image backfill against the Phase 0 v0.1.0 fixture: three
//! frames with ASM1 version 1 media, encrypted with a test key.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use aftersight_capture::{MockOcr, TextBlock};
use aftersight_config::ScrubLevel;
use aftersight_core::{CoreError, FrameId, Metrics, TestClock};
use aftersight_crypto::{decrypt_stream, derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets};
use aftersight_governor::Governor;

use super::{run, BackfillCounts, BackfillDeps};

const T0: i64 = 1_764_583_200_000;
const KEY: &str = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");
const WIDTH: u32 = 16;
const HEIGHT: u32 = 8;

fn fixture() -> tempfile::TempDir {
    let from =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../aftersight-db/tests/fixtures/phase0-v0.1.0");
    let dir = tempfile::tempdir().expect("tempdir");
    copy_tree(&from, dir.path());
    dir
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for entry in fs::read_dir(from).expect("read_dir") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

fn open(dir: &Path, clock: &TestClock) -> CaptureDb {
    let master = MasterKey::from_test_bytes([0x5A; 32]);
    let derive = |class| derive_key(&master, class, b"").expect("key");
    CaptureDb::open(
        dir,
        &derive(KeyClass::Db),
        WriterSecrets {
            media_root: derive(KeyClass::MediaRoot),
            audio_root: derive(KeyClass::AudioRoot),
            audit_key: derive(KeyClass::Audit),
        },
        Arc::new(NopMediaCleanup),
        "0.2.0-backfill-test",
        clock,
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open fixture")
}

/// The fixture's plaintext is `FIXTURE-IMAGE-<id>`, not a JPEG: this
/// decoder proves the file was decrypted, then hands back a plain image.
fn fixture_decode(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), CoreError> {
    if !bytes.starts_with(b"FIXTURE-IMAGE-") {
        return Err(CoreError::capture("not a fixture image"));
    }
    Ok((vec![220; usize::try_from(WIDTH * HEIGHT * 4).unwrap_or(0)], WIDTH, HEIGHT))
}

fn deps(
    db: &CaptureDb,
    dir: &Path,
    clock: &Arc<TestClock>,
    blocks: Vec<TextBlock>,
) -> BackfillDeps {
    BackfillDeps {
        reader: db.reader().clone(),
        writer: db.writer().clone(),
        media_dir: dir.join("media"),
        clock: Arc::clone(clock) as Arc<dyn aftersight_core::Clock>,
        governor: Governor::standalone(),
        ocr: Arc::new(MockOcr::new(blocks, Duration::ZERO)),
        decode: fixture_decode,
    }
}

async fn media_paths(db: &CaptureDb) -> Vec<(i64, Option<String>, i64, i64)> {
    db.reader()
        .read(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, media_path, image_redaction, ts FROM frames ORDER BY id")
                .map_err(|_| aftersight_db::DbError::Operation)?;
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
                .map_err(|_| aftersight_db::DbError::Operation)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|_| aftersight_db::DbError::Operation)
        })
        .await
        .expect("frames")
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(files(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

fn key_block() -> TextBlock {
    TextBlock { text: format!("stripe {KEY}"), x: 0.25, y: 0.25, width: 0.5, height: 0.25 }
}

#[tokio::test]
async fn phase_0_images_are_painted_replaced_marked_and_audited_once() {
    let dir = fixture();
    let clock = Arc::new(TestClock::new(T0 + 10_000_000));
    let db = open(dir.path(), &clock);
    assert_eq!(db.reader().image_backlog_count().await.expect("count"), 3);
    let deps = deps(&db, dir.path(), &clock, vec![key_block()]);
    let stop = AtomicBool::new(false);

    let counts = run(&deps, ScrubLevel::Standard, 80, &stop).await;
    assert_eq!(counts, BackfillCounts { replaced: 3, ..BackfillCounts::default() });
    assert_eq!(db.reader().image_backlog_count().await.expect("count"), 0);
    for (id, media, marked, ts) in media_paths(&db).await {
        assert_eq!(marked, 1, "frame {id} is marked");
        let relative = media.expect("the painted image is kept");
        let opened = db.writer().open_segment_key(ts).await.expect("key");
        let file = fs::File::open(dir.path().join("media").join(&relative)).expect("file");
        let mut plain = Vec::new();
        decrypt_stream(&opened.key, FrameId::from_raw(id), file)
            .expect("decrypts with the same key and frame id")
            .read_to_end(&mut plain)
            .expect("read");
        assert!(plain.starts_with(&[0xFF, 0xD8]), "frame {id} is now the painted JPEG");
        let boxes = db.reader().frame_boxes(FrameId::from_raw(id)).await.expect("boxes");
        assert_eq!(boxes.len(), 1);
        assert!(boxes[0].redacted);
        assert!(!boxes[0].text.contains(KEY), "a stored box holds the key");
    }
    let audit = db.reader().audit_log().await.expect("audit");
    let actions: Vec<&str> = audit.iter().map(|row| row.action.as_str()).collect();
    assert!(actions.contains(&"image_redaction_backfill.start"));
    let end = audit.iter().find(|row| row.action == "image_redaction_backfill.end").expect("end");
    assert_eq!(end.target.as_deref(), Some("replaced=3 kept=0 dropped=0 failed=0"));
    assert!(db.writer().verify_audit_chain().await.expect("chain").is_none());

    // Resumable and idempotent: nothing is left, so a second run does nothing.
    let again = run(&deps, ScrubLevel::Standard, 80, &stop).await;
    assert_eq!(again, BackfillCounts::default());
    let audits = db.reader().audit_log().await.expect("audit").len();
    assert_eq!(audits, audit.len(), "an empty backlog writes no audit row");
}

#[tokio::test]
async fn a_hit_without_a_box_deletes_the_image_and_a_stop_resumes_later() {
    let dir = fixture();
    let clock = Arc::new(TestClock::new(T0 + 10_000_000));
    let db = open(dir.path(), &clock);
    let before = files(&dir.path().join("media")).len();
    assert_eq!(before, 3);

    // Stopped before the first frame: nothing changes and the backlog stays.
    let stopped = AtomicBool::new(true);
    let deps = deps(&db, dir.path(), &clock, vec![TextBlock::new(KEY)]);
    assert_eq!(run(&deps, ScrubLevel::Standard, 80, &stopped).await, BackfillCounts::default());
    assert_eq!(db.reader().image_backlog_count().await.expect("count"), 3);

    let counts = run(&deps, ScrubLevel::Standard, 80, &AtomicBool::new(false)).await;
    assert_eq!(counts, BackfillCounts { dropped: 3, ..BackfillCounts::default() });
    assert!(files(&dir.path().join("media")).is_empty(), "every unplaceable image is deleted");
    for (id, media, marked, _) in media_paths(&db).await {
        assert!(media.is_none(), "frame {id} keeps no image");
        assert_eq!(marked, 1);
    }
}

#[tokio::test]
async fn a_clean_image_is_kept_unchanged_unless_its_row_had_a_redaction() {
    let dir = fixture();
    let clock = Arc::new(TestClock::new(T0 + 10_000_000));
    let db = open(dir.path(), &clock);
    let media = dir.path().join("media");
    let originals: Vec<Vec<u8>> =
        files(&media).iter().map(|path| fs::read(path).expect("read")).collect();
    let clean =
        TextBlock { text: "fixture notes".to_owned(), x: 0.0, y: 0.0, width: 0.5, height: 0.2 };
    let deps = deps(&db, dir.path(), &clock, vec![clean]);
    let counts = run(&deps, ScrubLevel::Standard, 80, &AtomicBool::new(false)).await;
    // Frame 2's text had one redaction that OCR cannot place: dropped.
    assert_eq!(counts, BackfillCounts { kept: 2, dropped: 1, ..BackfillCounts::default() });
    let rows = media_paths(&db).await;
    assert!(rows.iter().find(|row| row.0 == 2).is_some_and(|row| row.1.is_none()));
    let kept: Vec<Vec<u8>> =
        files(&media).iter().map(|path| fs::read(path).expect("read")).collect();
    assert_eq!(kept.len(), 2);
    assert!(kept.iter().all(|bytes| originals.contains(bytes)), "kept files are untouched");
}

// ---- Testing 18, item 6: 1,000 Phase 0 images, interrupted and resumed ----

/// Real JPEGs: wide enough that the painted box interior survives encoding.
const JPEG_W: u32 = 64;
const JPEG_H: u32 = 32;
/// The OCR block that holds the key: x 16..48, y 8..16 in pixels.
const KEY_BOX: (f32, f32, f32, f32) = (0.25, 0.25, 0.5, 0.25);

/// Counts recognitions; at `stop_at` it sets `stop`, at `abort_at` it wakes
/// the test, which aborts the run's task.
struct CountingOcr {
    blocks: Vec<TextBlock>,
    calls: std::sync::atomic::AtomicU64,
    stop_at: u64,
    stop: Arc<AtomicBool>,
    abort_at: u64,
    abort: Arc<tokio::sync::Notify>,
}

impl aftersight_capture::OcrEngine for CountingOcr {
    fn recognize(
        &self,
        image: aftersight_capture::Image<'_>,
        _level: aftersight_capture::OcrLevel,
        _deadline: std::time::Instant,
    ) -> Result<Vec<TextBlock>, CoreError> {
        assert_eq!((image.width, image.height), (JPEG_W, JPEG_H), "OCR sees the decrypted JPEG");
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if call == self.stop_at {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if call == self.abort_at {
            self.abort.notify_one();
        }
        Ok(self.blocks.clone())
    }
}

fn plain_jpeg(seed: u32) -> Vec<u8> {
    let mut buffer = aftersight_capture::RgbaBuffer::new();
    buffer.prepare(JPEG_W, JPEG_H);
    for (index, pixel) in buffer.bytes_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let step = u32::try_from(index).expect("small image") + seed;
        let shade = u8::try_from(step % 64).unwrap_or(0) + 180;
        *pixel = [shade, shade, 255, 255];
    }
    let mut jpeg = Vec::new();
    aftersight_capture::encode_jpeg_into(&buffer, 85, &mut jpeg).expect("encode");
    jpeg
}

fn sized_key_block() -> TextBlock {
    let (x, y, width, height) = KEY_BOX;
    TextBlock { text: format!("stripe {KEY}"), x, y, width, height }
}

/// Inserts `count` frames the way Phase 0 stored them: a sealed JPEG, one
/// redaction in the text, and `image_redaction = 0`.
async fn phase0_frames(db: &CaptureDb, dir: &Path, count: usize) -> Vec<i64> {
    use aftersight_capture::MediaSealer;
    let media = dir.join("media");
    let sealer = aftersight_capture::DbMediaSealer::new(db.writer().clone(), &media);
    let app = db.writer().upsert_app("com.example.term", "Term").await.expect("app");
    let mut ids = Vec::with_capacity(count);
    let mut pending = Vec::new();
    for index in 0..count {
        let ts = T0 + i64::try_from(index).expect("small") * 2_000;
        let id = aftersight_capture::next_frame_id(ts);
        let jpeg = plain_jpeg(u32::try_from(index).expect("small"));
        let media_file = sealer.seal(&jpeg, ts, id).await.expect("seal");
        let segment = db.writer().open_segment_key(ts).await.expect("segment").segment_id;
        let frame = aftersight_db::FrameWrite {
            id: Some(id),
            ts,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: None,
            url: None,
            media_path: Some(media_file.path),
            phash: None,
            text_source: aftersight_db::TextSource::Ocr,
            redaction_count: 1,
            text: "stripe [REDACTED:STRIPEKEY]".to_owned(),
        };
        // Queued in groups so the writer commits them in batches.
        pending.push(db.writer().try_insert_frame(frame).expect("queue"));
        if pending.len() == 64 || index + 1 == count {
            for queued in pending.drain(..) {
                ids.push(queued.await.expect("reply").expect("insert").as_raw());
            }
        }
    }
    // New frames are written as region-redacted; these play Phase 0 rows.
    let conn = raw(dir);
    conn.execute("UPDATE frames SET image_redaction = 0", []).expect("phase 0 rows");
    ids
}

fn raw(dir: &Path) -> rusqlite::Connection {
    let master = MasterKey::from_test_bytes([0x5A; 32]);
    let key = derive_key(&master, KeyClass::Db, b"").expect("key");
    let conn = rusqlite::Connection::open(dir.join("capture.db")).expect("open");
    let pragma = key.with_key(|bytes| {
        let hex = bytes.iter().fold(String::new(), |mut hex, byte| {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        zeroize::Zeroizing::new(format!("PRAGMA key = \"x'{hex}'\"; PRAGMA busy_timeout = 5000;"))
    });
    conn.execute_batch(&pragma).expect("key");
    conn
}

fn real_deps(
    db: &CaptureDb,
    dir: &Path,
    clock: &Arc<TestClock>,
    ocr: Arc<CountingOcr>,
) -> BackfillDeps {
    BackfillDeps {
        reader: db.reader().clone(),
        writer: db.writer().clone(),
        media_dir: dir.join("media"),
        clock: Arc::clone(clock) as Arc<dyn aftersight_core::Clock>,
        governor: Governor::standalone(),
        ocr,
        decode: aftersight_capture_macos::decode_jpeg,
    }
}

/// Decrypts and decodes the frame's stored image and checks the key's box:
/// every pixel inside it (2 px in from the painted edge, for JPEG ringing)
/// is the fill.
async fn assert_painted(db: &CaptureDb, dir: &Path, id: i64, ts: i64, relative: &str) {
    let opened = db.writer().open_segment_key(ts).await.expect("key");
    let file = fs::File::open(dir.join("media").join(relative)).expect("file");
    let mut jpeg = Vec::new();
    decrypt_stream(&opened.key, FrameId::from_raw(id), file)
        .expect("decrypts with the frame id")
        .read_to_end(&mut jpeg)
        .expect("read");
    let (rgba, width, height) = aftersight_capture_macos::decode_jpeg(&jpeg).expect("a JPEG");
    assert_eq!((width, height), (JPEG_W, JPEG_H));
    // Box 16..48 x 8..16 padded by 4: 12..52 x 4..20. Inner check: 14..50 x 6..18.
    for y in 6..18_u32 {
        for x in 14..50_u32 {
            let at = usize::try_from((y * width + x) * 4).expect("index");
            let pixel = &rgba[at..at + 3];
            assert!(pixel.iter().all(|&channel| channel <= 24), "frame {id} ({x},{y}) {pixel:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thousand_phase_0_images_survive_a_stop_and_a_kill_with_none_lost() {
    const TOTAL: usize = 1_000;
    let dir = tempfile::tempdir().expect("tempdir");
    let clock = Arc::new(TestClock::new(T0 + 100_000_000));
    let db = open(dir.path(), &clock);
    let ids = phase0_frames(&db, dir.path(), TOTAL).await;
    assert_eq!(db.reader().image_backlog_count().await.expect("count"), 1_000);
    assert_eq!(files(&dir.path().join("media")).len(), TOTAL);

    let stop = Arc::new(AtomicBool::new(false));
    let abort = Arc::new(tokio::sync::Notify::new());
    let ocr = Arc::new(CountingOcr {
        blocks: vec![sized_key_block()],
        calls: std::sync::atomic::AtomicU64::new(0),
        stop_at: 500,
        stop: Arc::clone(&stop),
        abort_at: 750,
        abort: Arc::clone(&abort),
    });
    let deps = Arc::new(real_deps(&db, dir.path(), &clock, Arc::clone(&ocr)));

    // Run 1: a clean stop halfway.
    let first = run(&deps, ScrubLevel::Standard, 80, &stop).await;
    assert_eq!(first, BackfillCounts { replaced: 500, ..BackfillCounts::default() });
    assert_eq!(db.reader().image_backlog_count().await.expect("count"), 500);

    // Run 2: killed mid-frame (the task is aborted at an await point).
    let running = Arc::clone(&deps);
    let task = tokio::spawn(async move {
        run(&running, ScrubLevel::Standard, 80, &AtomicBool::new(false)).await
    });
    abort.notified().await;
    task.abort();
    assert!(task.await.is_err_and(|err| err.is_cancelled()), "the run was killed");
    // Let a file write already handed to the blocking pool land.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let left = db.reader().image_backlog_count().await.expect("count");
    // Run 2 got through fewer than 250 frames: the one in flight at the kill
    // did not finish.
    assert!(left > 250 && left < 500, "the kill left part of the backlog: {left}");
    let staged: i64 = raw(dir.path())
        .query_row("SELECT count(*) FROM frames WHERE image_redaction = 2", [], |row| row.get(0))
        .expect("staged");

    // Run 3: resumes and finishes.
    let third = run(&deps, ScrubLevel::Standard, 80, &AtomicBool::new(false)).await;
    assert_eq!(third.dropped + third.failed + third.kept, 0, "{third:?}");
    assert_eq!(u64::try_from(left).expect("left"), third.replaced, "{third:?}");
    assert_eq!(db.reader().image_backlog_count().await.expect("count"), 0);

    // No image lost: every row keeps its file, painted and decryptable.
    assert_eq!(files(&dir.path().join("media")).len(), TOTAL, "no file deleted or orphaned");
    let rows = media_paths(&db).await;
    assert_eq!(rows.len(), TOTAL);
    for (id, media, marked, ts) in &rows {
        assert!(ids.contains(id));
        assert_eq!(*marked, 1, "frame {id} is marked done");
        let relative = media.as_deref().expect("no image lost");
        assert_painted(&db, dir.path(), *id, *ts, relative).await;
        let boxes = db.reader().frame_boxes(FrameId::from_raw(*id)).await.expect("boxes");
        assert_eq!(boxes.len(), 1);
        assert!(boxes[0].redacted && !boxes[0].text.contains(KEY));
    }

    // Audit: three starts, two ends (the killed run wrote none), chain intact.
    let audit = db.reader().audit_log().await.expect("audit");
    let starts = audit.iter().filter(|row| row.action == "image_redaction_backfill.start").count();
    let ends: Vec<_> =
        audit.iter().filter(|row| row.action == "image_redaction_backfill.end").collect();
    assert_eq!(starts, 3);
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0].result, "stopped");
    assert_eq!(ends[0].target.as_deref(), Some("replaced=500 kept=0 dropped=0 failed=0"));
    assert_eq!(ends[1].result, "ok");
    let summary = format!("replaced={} kept=0 dropped=0 failed=0", third.replaced);
    assert_eq!(ends[1].target.as_deref(), Some(summary.as_str()));
    assert!(audit.iter().all(|row| !row.target.as_deref().unwrap_or("").contains(KEY)));
    assert!(db.writer().verify_audit_chain().await.expect("chain").is_none());
    eprintln!(
        "1,000 images: run 1 replaced 500 (stopped), run 2 killed with {left} left \
         ({staged} staged), run 3 replaced {}; 0 dropped, 0 lost",
        third.replaced
    );
}

/// The crash window inside one frame: boxes staged, then killed before or
/// after the file was replaced. Either way the resume paints and keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frame_staged_before_a_kill_is_repainted_not_dropped() {
    for file_replaced in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(TestClock::new(T0 + 100_000_000));
        let db = open(dir.path(), &clock);
        let ids = phase0_frames(&db, dir.path(), 1).await;
        let id = FrameId::from_raw(ids[0]);
        let (x, y, w, h) = KEY_BOX;
        let staged = aftersight_db::OcrBoxWrite {
            x,
            y,
            w,
            h,
            text: "stripe [REDACTED:STRIPEKEY]".to_owned(),
            redacted: true,
        };
        db.writer().stage_image_redaction(id, vec![staged]).await.expect("stage");
        let (_, media, marked, ts) = media_paths(&db).await.remove(0);
        assert_eq!(marked, 2);
        let relative = media.expect("media");
        if file_replaced {
            let opened = db.writer().open_segment_key(ts).await.expect("key");
            let region = aftersight_capture::NormalizedBox { x, y, width: w, height: h };
            let (rgba, width, height) =
                aftersight_capture_macos::decode_jpeg(&plain_jpeg(0)).expect("decode");
            let painted =
                aftersight_capture::repaint_stored_image(&rgba, width, height, &[region], 80)
                    .expect("paint");
            let path = dir.path().join("media").join(&relative);
            aftersight_crypto::encrypt_to_file(
                &opened.key,
                &opened.key_id,
                id,
                &painted[..],
                &path,
            )
            .expect("write");
        }
        // OCR of a painted image finds nothing: had the resume used OCR, the
        // stored redaction count would have dropped the image.
        let ocr = Arc::new(CountingOcr {
            blocks: Vec::new(),
            calls: std::sync::atomic::AtomicU64::new(0),
            stop_at: 0,
            stop: Arc::new(AtomicBool::new(false)),
            abort_at: 0,
            abort: Arc::new(tokio::sync::Notify::new()),
        });
        let deps = real_deps(&db, dir.path(), &clock, Arc::clone(&ocr));
        let counts = run(&deps, ScrubLevel::Standard, 80, &AtomicBool::new(false)).await;
        assert_eq!(counts, BackfillCounts { replaced: 1, ..BackfillCounts::default() });
        assert_eq!(ocr.calls.load(std::sync::atomic::Ordering::SeqCst), 0, "no OCR on resume");
        let (_, media, marked, _) = media_paths(&db).await.remove(0);
        assert_eq!(marked, 1);
        assert_eq!(media.as_deref(), Some(relative.as_str()), "kept ({file_replaced})");
        assert_painted(&db, dir.path(), id.as_raw(), ts, &relative).await;
    }
}
