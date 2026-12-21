//! Testing prompt 29: Phase 1 retention, forget, crash resume, cap order,
//! and insert latency while audio retention runs.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::{AudioChunkId, Clock, Metrics, SegmentId, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::index_sql::{ChunkBatch, IndexSource, NewChunk, VECTOR_DIM};
use crate::media::MediaCleanup;
use crate::rows::{
    AudioChunkWrite, ChunkSpeakerWrite, ChunkTranscriptWrite, FrameWrite, MeetingReason,
    MeetingStart, RetainPolicy, SpeakerRef, SpeakerSource, TextSource, TranscriptWrite,
    SPEAKER_EMBEDDING_DIM,
};
use crate::{
    CaptureDb, ChatCitation, ChatExchangeWrite, DbError, DirectoryMediaCleanup, NopMediaCleanup,
    SearchQuery, WriteError, WriterSecrets,
};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 86_400_000;
const HASH: &str = "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn hour_start(ts: i64) -> i64 {
    ts - ts.rem_euclid(HOUR)
}

fn open_with(
    dir: &std::path::Path,
    master: &MasterKey,
    cleanup: Arc<dyn MediaCleanup>,
    clock: &TestClock,
) -> CaptureDb {
    let key = |class| derive_key(master, class, b"").expect("key class");
    CaptureDb::open(
        dir,
        &key(KeyClass::Db),
        WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        cleanup,
        "0.2.0-testing29",
        clock,
        Arc::new(Metrics::new()),
        2,
    )
    .expect("open")
}

async fn reopen(
    dir: &std::path::Path,
    master: &MasterKey,
    cleanup: Arc<dyn MediaCleanup>,
    clock: &TestClock,
) -> CaptureDb {
    for _ in 0..50 {
        match CaptureDb::open(
            dir,
            &derive_key(master, KeyClass::Db, b"").expect("key"),
            WriterSecrets {
                media_root: derive_key(master, KeyClass::MediaRoot, b"").expect("key"),
                audio_root: derive_key(master, KeyClass::AudioRoot, b"").expect("key"),
                audit_key: derive_key(master, KeyClass::Audit, b"").expect("key"),
            },
            cleanup.clone(),
            "0.2.0-testing29",
            clock,
            Arc::new(Metrics::new()),
            1,
        ) {
            Ok(db) => return db,
            Err(DbError::AlreadyRunning) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(err) => panic!("reopen {err:?}"),
        }
    }
    panic!("the writer lock was not released");
}

async fn count(db: &CaptureDb, sql: &'static str) -> i64 {
    db.reader()
        .read(move |conn| conn.query_row(sql, [], |row| row.get(0)).map_err(|_| DbError::Operation))
        .await
        .expect("count")
}

async fn fts(db: &CaptureDb, word: &str) -> i64 {
    let word = word.to_owned();
    db.reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM transcript_fts WHERE transcript_fts MATCH ?1",
                [word],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .expect("fts")
}

fn policy(audio_days: u32, text_days: u32, cap_gb: u32, shred_text: bool) -> RetainPolicy {
    RetainPolicy {
        keep_days: 30,
        keep_audio_days: audio_days,
        keep_transcripts_days: text_days,
        max_storage_gb: cap_gb,
        remember_speakers: true,
        shred_text_over_cap: shred_text,
    }
}

fn chunk_write(
    id: i64,
    device: i64,
    segment: SegmentId,
    start: i64,
    meeting: Option<i64>,
) -> AudioChunkWrite {
    AudioChunkWrite {
        id: AudioChunkId::from_raw(id),
        device_id: device,
        segment_id: segment,
        start_ts: start,
        end_ts: start + 5_000,
        media_path: format!("audio/2023/11/14/{}/{id}.asm", segment.as_raw()),
        vad_speech_ms: 4_000,
        meeting_id: meeting,
        vad_spans: vec![(0, 4_000)],
    }
}

async fn say(db: &CaptureDb, id: i64, start: i64, text: &str) -> i64 {
    let device = db.writer().upsert_audio_device(HASH, "mic", start).await.expect("device");
    let segment = db.writer().open_audio_segment_key(start).await.expect("hour").segment_id;
    let queued = db
        .writer()
        .try_insert_audio_chunk(chunk_write(id, device, segment, start, None))
        .expect("queue");
    queued.await.expect("reply").expect("chunk");
    let ids = db
        .writer()
        .insert_transcript(ChunkTranscriptWrite {
            chunk: AudioChunkId::from_raw(id),
            engine: "whisper",
            model_id: "whisper-small".to_owned(),
            segments: vec![TranscriptWrite {
                start_ts: start,
                end_ts: start + 4_000,
                text: text.to_owned(),
                avg_logprob: None,
                redaction_count: 0,
                speaker: None,
                speaker_confidence: None,
            }],
            speakers: vec![],
        })
        .await
        .expect("transcript");
    ids[0]
}

fn vector(seed: u32) -> Vec<f32> {
    let mut out = vec![0.0; VECTOR_DIM];
    let index = usize::try_from(seed).expect("seed") % VECTOR_DIM;
    out[index] = 1.0;
    out
}

async fn embed(db: &CaptureDb, transcript: i64, ts: i64, seed: u32) {
    let outcome = db
        .writer()
        .index_chunks(ChunkBatch {
            chunks: vec![NewChunk {
                source: IndexSource::Transcript,
                ts,
                text: ["embedded ", &transcript.to_string()].concat(),
                token_count: 4,
                members: vec![transcript],
                join: None,
            }],
            frames_done: None,
            transcripts_done: Some(transcript),
        })
        .await
        .expect("chunk");
    assert_eq!(outcome.stored, 1);
    let chunk_id: i64 = db
        .reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT chunk_id FROM chunk_members WHERE source = 'transcript' AND source_id = ?1",
                [transcript],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .expect("chunk id");
    db.writer()
        .index_vectors("model-a", vec![(chunk_id, vector(seed))], ts, 10_000)
        .await
        .expect("vector");
}

struct StayFull;

impl MediaCleanup for StayFull {
    fn remove(&self, _relative: &str) -> bool {
        true
    }

    fn stored_bytes(&self) -> u64 {
        5_000_000_000
    }
}

fn file_has(path: &std::path::Path, needle: &[u8]) -> bool {
    std::fs::read(path).is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
}

fn tree_has(dir: &std::path::Path, needle: &[u8]) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if tree_has(&path, needle) {
                return true;
            }
        } else if file_has(&path, needle) {
            return true;
        }
    }
    false
}

#[tokio::test]
async fn forty_days_drops_audio_at_seven_and_text_at_thirty() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media");
    let master = MasterKey::generate().expect("os rng");
    let start = hour_start(1_700_000_000_000);
    let clock = TestClock::new(start);
    let db = open_with(dir.path(), &master, Arc::new(DirectoryMediaCleanup::new(&media)), &clock);

    let mut files = Vec::new();
    for day in 0..40_i64 {
        let ts = clock.now_ms();
        let id = day + 1;
        let word = if day < 10 { "oldphrase" } else { "keptphrase" };
        let transcript = say(&db, id, ts, &format!("{word} day{day}")).await;
        embed(&db, transcript, ts, u32::try_from(id).expect("id")).await;
        let segment = db.writer().open_audio_segment_key(ts).await.expect("hour").segment_id;
        let path = media.join(format!("audio/2023/11/14/{}/{id}.asm", segment.as_raw()));
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(&path, format!("file-{day}")).expect("media");
        files.push(path);
        clock.advance(DAY);
    }
    let now = clock.now_ms();
    assert_eq!(now, start + 40 * DAY);

    db.writer().retain_with(now, policy(7, 30, 20, false)).await.expect("retain");

    assert_eq!(count(&db, "SELECT COUNT(*) FROM audio_chunks").await, 7);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM transcripts").await, 30);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM chunk_vec").await, 30);
    assert_eq!(fts(&db, "oldphrase").await, 0, "text older than 30 days stays searchable");
    assert_eq!(fts(&db, "keptphrase").await, 30);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM audio_segments WHERE started_at < \
             (SELECT MAX(started_at) FROM audio_segments) - 6 * 86400000 AND wrapped_key IS NOT NULL",
        )
        .await,
        0,
        "audio older than 7 days still has a wrapped key"
    );
    for (day, path) in files.iter().enumerate() {
        if day < 33 {
            assert!(!path.exists(), "day {day} audio file remains");
        } else {
            assert!(path.exists(), "day {day} audio file was removed early");
        }
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn forget_last_fifteen_during_a_meeting_clears_audio_text_vectors_and_canaries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media");
    let master = MasterKey::generate().expect("os rng");
    let now = hour_start(1_700_000_000_000) + 30 * 60_000;
    let clock = TestClock::new(now);
    let db = open_with(dir.path(), &master, Arc::new(DirectoryMediaCleanup::new(&media)), &clock);
    let spoken = b"zqspoken7k3m";
    let screen = b"zqscreen4n8p";
    let meeting = db
        .writer()
        .start_meeting(MeetingStart {
            app_bundle_id: None,
            title: None,
            started_at: now - 21 * 60_000,
            reason: MeetingReason::App,
            consent_ack_id: None,
        })
        .await
        .expect("meeting");
    let device = db.writer().upsert_audio_device(HASH, "mic", now).await.expect("device");
    let audio =
        db.writer().open_audio_segment_key(now - 5 * 60_000).await.expect("audio").segment_id;
    let chunk_id = 42_i64;
    let audio_rel = format!("audio/2023/11/14/{}/{chunk_id}.asm", audio.as_raw());
    let audio_path = media.join(&audio_rel);
    std::fs::create_dir_all(audio_path.parent().expect("parent")).expect("dirs");
    std::fs::write(&audio_path, spoken).expect("spoken file");
    let queued = db
        .writer()
        .try_insert_audio_chunk(AudioChunkWrite {
            media_path: audio_rel,
            ..chunk_write(chunk_id, device, audio, now - 5 * 60_000, Some(meeting.as_raw()))
        })
        .expect("queue");
    queued.await.expect("reply").expect("chunk");
    let transcript = db
        .writer()
        .insert_transcript(ChunkTranscriptWrite {
            chunk: AudioChunkId::from_raw(chunk_id),
            engine: "whisper",
            model_id: "whisper-small".to_owned(),
            segments: vec![TranscriptWrite {
                start_ts: now - 5 * 60_000,
                end_ts: now - 5 * 60_000 + 4_000,
                text: "zqspoken7k3m in the meeting".to_owned(),
                avg_logprob: None,
                redaction_count: 0,
                speaker: Some(0),
                speaker_confidence: Some(0.9),
            }],
            speakers: vec![ChunkSpeakerWrite {
                speaker: SpeakerRef::Scoped { scope: 0x29, ordinal: 1 },
                meeting: Some(meeting),
                source: SpeakerSource::Mic,
                is_self: false,
                remembered: false,
                embedding: Some(vec![0.2; SPEAKER_EMBEDDING_DIM]),
            }],
        })
        .await
        .expect("transcript")[0];
    embed(&db, transcript, now - 5 * 60_000, 7).await;

    let screen_seg = db.writer().segment_for(now - 5 * 60_000).await.expect("screen");
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    std::fs::write(media.join("screen.bin"), screen).expect("screen file");
    let frame = db
        .writer()
        .try_insert_frame(FrameWrite {
            id: None,
            ts: now - 5 * 60_000,
            segment_id: screen_seg,
            monitor_id: 1,
            app_id: app,
            window_title: None,
            url: None,
            media_path: Some("screen.bin".to_owned()),
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: "zqscreen4n8p on screen".to_owned(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("frame");
    let _ = frame;
    let session = db.writer().create_chat_session(now, "m").await.expect("chat");
    db.writer()
        .append_chat_exchange(ChatExchangeWrite {
            session_id: session,
            question: "what was said".to_owned(),
            asked_at: now,
            answer: "zqchatcite2 [T1]".to_owned(),
            citations: vec![ChatCitation::Transcript(transcript)],
            grounded: true,
            answered_at: now + 1,
            used_screen: false,
            used_audio: true,
        })
        .await
        .expect("cite");

    db.writer().forget_last(15, now).await.expect("forget");

    assert_eq!(count(&db, "SELECT COUNT(*) FROM audio_chunks").await, 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM transcripts").await, 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM diarization_turns").await, 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM chunk_vec").await, 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM chat_messages").await, 0);
    assert_eq!(fts(&db, "zqspoken7k3m").await, 0);
    let ended: i64 = db
        .reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT ended_at FROM meetings WHERE id = ?1",
                [meeting.as_raw()],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .expect("meeting end");
    assert!(ended < now - 15 * 60_000, "the meeting was not trimmed to the window");
    assert!(!audio_path.exists());
    assert!(!media.join("screen.bin").exists());
    for needle in [spoken.as_slice(), screen, b"zqchatcite2".as_slice()] {
        assert!(!file_has(&dir.path().join("capture.db"), needle), "canary in the database");
        assert!(!file_has(&dir.path().join("capture.db-wal"), needle), "canary in the wal");
        assert!(!tree_has(&media, needle), "canary in media");
    }
}

#[tokio::test]
async fn a_crash_between_forget_steps_finishes_on_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let media = dir.path().join("media");
    std::fs::create_dir(&media).expect("media");
    let master = MasterKey::generate().expect("os rng");
    let hour = hour_start(1_700_000_000_000);
    let clock = TestClock::new(hour + 60_000);
    let cleanup = Arc::new(DirectoryMediaCleanup::new(&media));
    let db = open_with(dir.path(), &master, cleanup.clone(), &clock);
    std::fs::write(media.join("hour.bin"), b"hour-bytes").expect("file");
    let segment = db.writer().segment_for(hour + 1_000).await.expect("screen");
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    db.writer()
        .try_insert_frame(FrameWrite {
            id: None,
            ts: hour + 1_000,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: None,
            url: None,
            media_path: Some("hour.bin".to_owned()),
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: "forgetme".to_owned(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("frame");
    say(&db, 7, hour + 2_000, "audiogone").await;
    db.writer().test_controls().stop_after_key_shred();
    let err = db
        .writer()
        .forget_range(hour, hour + HOUR - 1, hour + 60_000)
        .await
        .expect_err("injected stop");
    assert_eq!(err, WriteError::Db(DbError::Interrupted));
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM forget_requests WHERE completed_at IS NULL").await,
        1
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM audio_segments WHERE wrapped_key IS NOT NULL").await,
        1,
        "the stop landed before the audio key was cleared"
    );
    assert!(media.join("hour.bin").exists());
    assert_eq!(fts(&db, "audiogone").await, 1);
    let still = db.reader().search(SearchQuery::new("forgetme")).await.expect("search");
    assert_eq!(still.hits.len(), 1);
    drop(db);

    let db = reopen(dir.path(), &master, cleanup, &clock).await;
    for _ in 0..50 {
        let screen = db.reader().search(SearchQuery::new("forgetme")).await.expect("search");
        if fts(&db, "audiogone").await == 0
            && screen.hits.is_empty()
            && !media.join("hour.bin").exists()
            && count(&db, "SELECT COUNT(*) FROM audio_chunks").await == 0
            && count(&db, "SELECT COUNT(*) FROM forget_requests WHERE completed_at IS NULL").await
                == 0
        {
            assert_eq!(
                count(&db, "SELECT COUNT(*) FROM audio_segments WHERE wrapped_key IS NOT NULL")
                    .await,
                0
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the interrupted forget did not finish");
}

#[tokio::test]
async fn over_cap_shreds_audio_then_screen_then_vectors_then_text() {
    async fn run(shred_text: bool) -> [u8; 4] {
        let dir = tempfile::tempdir().expect("tempdir");
        let master = MasterKey::generate().expect("os rng");
        let now = hour_start(1_700_000_000_000) + 30 * 60_000;
        let clock = TestClock::new(now);
        let db = open_with(dir.path(), &master, Arc::new(StayFull), &clock);
        let old = now - HOUR;
        let transcript = say(&db, 1, old, "cap text stays until the last step").await;
        embed(&db, transcript, old, 3).await;
        let segment = db.writer().segment_for(old).await.expect("screen");
        let _live = db.writer().segment_for(now).await.expect("live");
        let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
        db.writer()
            .try_insert_frame(FrameWrite {
                id: None,
                ts: old,
                segment_id: segment,
                monitor_id: 1,
                app_id: app,
                window_title: None,
                url: None,
                media_path: Some("old.bin".to_owned()),
                phash: None,
                text_source: TextSource::Ax,
                redaction_count: 0,
                text: "screen text".to_owned(),
            })
            .expect("queue")
            .await
            .expect("reply")
            .expect("frame");
        let report =
            db.writer().retain_with(now, policy(30, 30, 1, shred_text)).await.expect("cap");
        let transcripts = count(&db, "SELECT COUNT(*) FROM transcripts").await;
        if shred_text {
            assert_eq!(transcripts, 0, "text was still over the cap and was not shredded");
        } else {
            assert_eq!(transcripts, 1, "text was shredded while the flag was off");
            assert_eq!(count(&db, "SELECT COUNT(*) FROM chunk_vec").await, 0);
        }
        report.cap_order
    }

    assert_eq!(run(false).await, [1, 2, 3, 0]);
    assert_eq!(run(true).await, [1, 2, 3, 4]);
}

#[tokio::test]
async fn insert_p99_during_a_hundred_thousand_audio_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let master = MasterKey::generate().expect("os rng");
    let now = hour_start(1_700_000_000_000) + 30 * 60_000;
    let clock = TestClock::new(now);
    let db = open_with(dir.path(), &master, Arc::new(NopMediaCleanup), &clock);
    let old = hour_start(now - 40 * DAY);
    let device = db.writer().upsert_audio_device(HASH, "mic", old).await.expect("device");
    let old_seg = db.writer().open_audio_segment_key(old).await.expect("old").segment_id;
    let live_audio = db.writer().open_audio_segment_key(now).await.expect("live audio").segment_id;
    let live_screen = db.writer().segment_for(now).await.expect("live screen");
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let mut pending = Vec::new();
    for id in 1..=100_000_i64 {
        let queued = db
            .writer()
            .try_insert_audio_chunk(chunk_write(id, device, old_seg, old, None))
            .expect("queue");
        pending.push(queued);
        if pending.len() == 64 {
            for queued in pending.drain(..) {
                queued.await.expect("reply").expect("seed");
            }
        }
    }
    for queued in pending.drain(..) {
        queued.await.expect("reply").expect("seed");
    }

    let writer = db.writer().clone();
    let retain =
        tokio::spawn(async move { writer.retain_with(now, policy(7, 30, 20, false)).await });
    let mut frames = Vec::new();
    let mut chunks = Vec::new();
    let mut next_id = 200_000_i64;
    while !retain.is_finished() {
        let started = Instant::now();
        let queued = db
            .writer()
            .try_insert_frame(FrameWrite {
                id: None,
                ts: now,
                segment_id: live_screen,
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
            .expect("queue frame");
        queued.await.expect("reply").expect("frame");
        frames.push(started.elapsed());

        next_id += 1;
        let started = Instant::now();
        let queued = db
            .writer()
            .try_insert_audio_chunk(chunk_write(next_id, device, live_audio, now, None))
            .expect("queue audio");
        queued.await.expect("reply").expect("audio");
        chunks.push(started.elapsed());
        tokio::task::yield_now().await;
    }
    let report = retain.await.expect("join").expect("retain");
    assert!(report.audio_segments_shredded >= 1);
    let old_left: i64 = db
        .reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM audio_chunks WHERE segment_id = ?1",
                [old_seg.as_raw()],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .expect("old chunks");
    assert_eq!(old_left, 0, "the 100k audio rows were not removed");
    assert!(frames.len() >= 64 && chunks.len() >= 64, "retention finished before a live batch");
    let frame_p99 = percentile(&frames, 99);
    let audio_p99 = percentile(&chunks, 99);
    eprintln!(
        "audio-retention frames n={} p99_ms={:.3} audio n={} p99_ms={:.3}",
        frames.len(),
        frame_p99.as_secs_f64() * 1_000.0,
        chunks.len(),
        audio_p99.as_secs_f64() * 1_000.0
    );
    assert!(frame_p99 < Duration::from_millis(50), "InsertFrame p99 {frame_p99:?}");
    assert!(audio_p99 < Duration::from_millis(50), "InsertAudioChunk p99 {audio_p99:?}");
}

fn percentile(samples: &[Duration], pct: u8) -> Duration {
    let mut ordered = samples.to_vec();
    ordered.sort();
    let index = (ordered.len() - 1) * usize::from(pct) / 100;
    ordered[index]
}
