//! Phase 1 retention, forget, and the storage-cap order.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use aftersight_core::{AudioChunkId, Metrics, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::media::MediaCleanup;
use crate::rows::{
    AudioChunkWrite, ChunkTranscriptWrite, MeetingReason, MeetingStart, RetainPolicy,
    TranscriptWrite,
};
use crate::{CaptureDb, NopMediaCleanup, WriterSecrets};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 86_400_000;
const NOW: i64 = 1_700_000_000_000;
const HASH: &str = "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn open(dir: &std::path::Path, cleanup: Arc<dyn MediaCleanup>) -> CaptureDb {
    let master = MasterKey::generate().expect("os rng");
    let key = |class| derive_key(&master, class, b"").expect("key class");
    CaptureDb::open(
        dir,
        &key(KeyClass::Db),
        WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        cleanup,
        "0.2.0-lifecycle",
        &TestClock::new(NOW),
        Arc::new(Metrics::new()),
        2,
    )
    .expect("open")
}

async fn scalar(db: &CaptureDb, sql: &str) -> i64 {
    let sql = sql.to_owned();
    db.reader()
        .read(move |conn| {
            conn.query_row(&sql, [], |row| row.get(0)).map_err(|_| crate::DbError::Operation)
        })
        .await
        .expect("scalar")
}

fn policy(audio_days: u32, text_days: u32, shred_text: bool) -> RetainPolicy {
    RetainPolicy {
        keep_days: 30,
        keep_audio_days: audio_days,
        keep_transcripts_days: text_days,
        max_storage_gb: 20,
        remember_speakers: true,
        shred_text_over_cap: shred_text,
    }
}

async fn speak(db: &CaptureDb, id: i64, start: i64, text: &str) {
    let device = db.writer().upsert_audio_device(HASH, "mic", start).await.expect("device");
    let segment = db.writer().open_audio_segment_key(start).await.expect("hour").segment_id;
    let queued = db
        .writer()
        .try_insert_audio_chunk(AudioChunkWrite {
            id: AudioChunkId::from_raw(id),
            device_id: device,
            segment_id: segment,
            start_ts: start,
            end_ts: start + 5_000,
            media_path: format!("audio/2023/11/14/{}/{id}.asm", segment.as_raw()),
            vad_speech_ms: 4_000,
            meeting_id: None,
            vad_spans: vec![(0, 4_000)],
        })
        .expect("queue");
    queued.await.expect("reply").expect("chunk");
    db.writer()
        .insert_transcript(ChunkTranscriptWrite {
            chunk: AudioChunkId::from_raw(id),
            engine: "whisper",
            model_id: "whisper-small".to_owned(),
            segments: vec![TranscriptWrite {
                start_ts: start,
                end_ts: start + 5_000,
                text: text.to_owned(),
                avg_logprob: None,
                redaction_count: 0,
                speaker: None,
                speaker_confidence: None,
            }],
            speakers: Vec::new(),
        })
        .await
        .expect("transcript");
}

#[tokio::test]
async fn audio_expires_before_its_transcript() {
    let dir = tempfile::tempdir().expect("temp");
    let db = open(dir.path(), Arc::new(NopMediaCleanup));
    speak(&db, 1, NOW - 10 * DAY, "spoken canary ten").await;
    speak(&db, 2, NOW - 40 * DAY, "spoken canary forty").await;

    let young = db.writer().retain_with(NOW, policy(7, 30, false)).await.expect("retain");
    assert!(young.audio_segments_shredded >= 1);
    assert_eq!(scalar(&db, "SELECT count(*) FROM audio_chunks").await, 0);
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM audio_segments WHERE wrapped_key IS NOT NULL").await,
        0
    );
    assert_eq!(scalar(&db, "SELECT count(*) FROM transcripts").await, 1, "ten-day text stays");
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'ten'").await,
        1
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'forty'").await,
        0
    );
    let _ = young.transcripts_removed;
}

#[tokio::test]
async fn forget_covers_audio_transcripts_and_trims_a_meeting() {
    let dir = tempfile::tempdir().expect("temp");
    let db = open(dir.path(), Arc::new(NopMediaCleanup));
    let start = NOW - 20 * 60_000;
    speak(&db, 7, NOW - 5 * 60_000, "forget this sentence").await;
    let meeting = db
        .writer()
        .start_meeting(MeetingStart {
            app_bundle_id: Some("com.example.meet".to_owned()),
            title: None,
            started_at: start - 60_000,
            reason: MeetingReason::App,
            consent_ack_id: None,
        })
        .await
        .expect("meeting");
    db.writer().end_meeting(meeting, NOW + 60_000).await.expect("end");

    let forgotten = db.writer().forget_last(15, NOW).await.expect("forget");
    assert!(forgotten.audio_chunks_removed >= 1);
    assert!(forgotten.transcripts_removed >= 1);
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'sentence'")
            .await,
        0
    );
    let ended: i64 = {
        let id = meeting.as_raw();
        db.reader()
            .read(move |conn| {
                conn.query_row("SELECT ended_at FROM meetings WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .map_err(|_| crate::DbError::Operation)
            })
            .await
            .expect("meeting")
    };
    assert!(ended < NOW, "the meeting was trimmed to what remains before the window");
}

struct FixedBytes(AtomicU64);

impl MediaCleanup for FixedBytes {
    fn remove(&self, _relative: &str) -> bool {
        true
    }

    fn stored_bytes(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn over_cap_shreds_audio_then_screen_media() {
    let dir = tempfile::tempdir().expect("temp");
    let db = open(dir.path(), Arc::new(FixedBytes(AtomicU64::new(5_000_000_000))));
    speak(&db, 3, NOW - HOUR, "kept as text").await;
    let screen = db.writer().segment_for(NOW - HOUR).await.expect("screen");
    let live = db.writer().segment_for(NOW).await.expect("live");
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    db.writer()
        .try_insert_frame(crate::FrameWrite {
            id: None,
            ts: NOW - HOUR,
            segment_id: screen,
            monitor_id: 1,
            app_id: app,
            window_title: None,
            url: None,
            media_path: Some("old.bin".to_owned()),
            phash: None,
            text_source: crate::TextSource::Ax,
            redaction_count: 0,
            text: "screen text stays".to_owned(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("frame");

    let report = db
        .writer()
        .retain_with(
            NOW,
            RetainPolicy {
                keep_days: 30,
                keep_audio_days: 30,
                keep_transcripts_days: 30,
                max_storage_gb: 1,
                remember_speakers: false,
                shred_text_over_cap: false,
            },
        )
        .await
        .expect("cap");
    assert_eq!(report.cap_order[0], 1, "oldest audio first");
    assert_eq!(report.cap_order[1], 2, "then oldest screen media");
    assert_eq!(report.cap_order[2], 0, "vectors were not present");
    assert_eq!(report.cap_order[3], 0, "text stays while the flag is off");
    assert_eq!(scalar(&db, "SELECT count(*) FROM transcripts").await, 1);
    assert_eq!(scalar(&db, "SELECT count(*) FROM frames").await, 1);
    let live_id = live.as_raw();
    let live_key: i64 = db
        .reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT wrapped_key IS NOT NULL FROM segments WHERE id = ?1",
                [live_id],
                |row| row.get::<_, bool>(0).map(i64::from),
            )
            .map_err(|_| crate::DbError::Operation)
        })
        .await
        .expect("live key");
    assert_eq!(live_key, 1, "the open hour keeps its key");
    let old_id = screen.as_raw();
    let old_key: i64 = db
        .reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT wrapped_key IS NULL FROM segments WHERE id = ?1",
                [old_id],
                |row| row.get::<_, bool>(0).map(i64::from),
            )
            .map_err(|_| crate::DbError::Operation)
        })
        .await
        .expect("old key");
    assert_eq!(old_key, 1, "the older hour's media key is gone");
}
