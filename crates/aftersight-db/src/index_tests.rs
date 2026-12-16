//! The semantic index's storage (Prompt 16): chunks and members, vectors in
//! vec0 inside `SQLCipher`, forget and meeting-forget hooks, model change,
//! the cap, the chunker position, and reset.

use std::path::Path;
use std::sync::Arc;

use aftersight_core::{AppId, Metrics, SegmentId, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::index_sql::{self, ChunkBatch, IndexSource, NewChunk, VECTOR_DIM};
use crate::{
    CaptureDb, DbError, FrameWrite, NopMediaCleanup, TextSource, WriteError, WriterSecrets,
};

pub(crate) const HOUR: i64 = 3_600_000;
pub(crate) const T0: i64 = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;
pub(crate) const CAP: u64 = 1_000_000;

pub(crate) fn open(dir: &Path) -> CaptureDb {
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
        Arc::new(NopMediaCleanup),
        "0.2.0-index",
        &TestClock::new(T0),
        Arc::new(Metrics::new()),
        2,
    )
    .expect("open")
}

/// A unit vector with a distinctive pattern: `seed` decides its direction.
pub(crate) fn vector(seed: u32) -> Vec<f32> {
    let mut out: Vec<f32> = (0..VECTOR_DIM)
        .map(|i| {
            let x = (u32::try_from(i).expect("dim") + 1)
                .wrapping_mul(seed.wrapping_mul(2_654_435_761) | 1);
            f32::from(u16::try_from(x % 1_000).expect("small")) / 1_000.0 + 0.001
        })
        .collect();
    let norm = out.iter().map(|v| v * v).sum::<f32>().sqrt();
    for v in &mut out {
        *v /= norm;
    }
    out
}

pub(crate) fn bytes_of(vector: &[f32]) -> Vec<u8> {
    vector[..16].iter().flat_map(|v| v.to_le_bytes()).collect()
}

pub(crate) fn file_has(path: &Path, needle: &[u8]) -> bool {
    std::fs::read(path)
        .is_ok_and(|bytes| bytes.windows(needle.len()).any(|window| window == needle))
}

pub(crate) struct Seeded {
    app: AppId,
    segment: SegmentId,
}

pub(crate) async fn seed(db: &CaptureDb) -> Seeded {
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let segment = db.writer().segment_for(T0).await.expect("segment");
    Seeded { app, segment }
}

pub(crate) async fn frame(db: &CaptureDb, seeded: &Seeded, ts: i64, text: &str) -> i64 {
    db.writer()
        .try_insert_frame(FrameWrite {
            id: None,
            ts,
            segment_id: seeded.segment,
            monitor_id: 1,
            app_id: seeded.app,
            window_title: Some("Plan".to_owned()),
            url: None,
            media_path: None,
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: text.to_owned(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("frame")
        .as_raw()
}

pub(crate) fn chunk(source: IndexSource, ts: i64, members: Vec<i64>) -> NewChunk {
    NewChunk { source, ts, text: format!("chunk at {ts}"), token_count: 8, members, join: None }
}

pub(crate) async fn chunk_frames(db: &CaptureDb, frames: &[(i64, i64)]) -> Vec<i64> {
    let batch = ChunkBatch {
        chunks: frames.iter().map(|(id, ts)| chunk(IndexSource::Frame, *ts, vec![*id])).collect(),
        frames_done: frames.iter().map(|(id, _)| *id).max(),
        ..ChunkBatch::default()
    };
    let outcome = db.writer().index_chunks(batch).await.expect("chunks");
    assert_eq!(usize::try_from(outcome.stored).expect("count"), frames.len());
    let pending = db.reader().pending_chunks("model-a", 10_000).await.expect("pending");
    let mut ids: Vec<i64> = pending.iter().map(|chunk| chunk.id).collect();
    ids.sort_unstable();
    ids
}

async fn vec_rows(db: &CaptureDb, table: &'static str, chunk: i64) -> i64 {
    let sql = match table {
        "chunk_vec" => "SELECT count(*) FROM chunk_vec WHERE chunk_id = ?1",
        "chunk_vec_next" => "SELECT count(*) FROM chunk_vec_next WHERE chunk_id = ?1",
        other => panic!("no table {other}"),
    };
    db.reader()
        .read(move |conn| {
            conn.query_row(sql, [chunk], |row| row.get(0)).map_err(|_| DbError::Operation)
        })
        .await
        .expect("count")
}

#[tokio::test]
async fn chunks_get_vectors_recent_first_and_the_nearest_is_found() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let mut frames = Vec::new();
    for i in 0..10 {
        frames.push((
            frame(&db, &seeded, T0 + i * 1_000, &["text ", &i.to_string()].concat()).await,
            T0 + i * 1_000,
        ));
    }
    let unchunked = db.reader().index_progress().await.expect("progress");
    assert_eq!(unchunked.oldest_waiting_ts, Some(T0), "frames not chunked yet wait too");
    chunk_frames(&db, &frames).await;
    let chunked = db.reader().index_progress().await.expect("progress");
    assert_eq!(chunked.oldest_waiting_ts, Some(T0), "the oldest chunk without a vector");
    let pending = db.reader().pending_chunks("model-a", 3).await.expect("pending");
    let ts: Vec<i64> = pending.iter().map(|chunk| chunk.ts).collect();
    assert_eq!(ts, vec![T0 + 9_000, T0 + 8_000, T0 + 7_000], "recent first");

    let all = db.reader().pending_chunks("model-a", 100).await.expect("pending");
    let vectors: Vec<(i64, Vec<f32>)> =
        all.iter().map(|chunk| (chunk.id, vector(u32::try_from(chunk.id).expect("id")))).collect();
    let stored = db.writer().index_vectors("model-a", vectors, T0, CAP).await.expect("store");
    assert_eq!(stored.stored, 10);
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!((progress.total, progress.indexed, progress.pending), (10, 10, 0));
    assert_eq!(progress.model_id.as_deref(), Some("model-a"));
    assert_eq!(progress.sources_waiting, 0);
    assert_eq!(progress.oldest_waiting_ts, None, "nothing waits");

    let target = all[4].id;
    let hits = db
        .reader()
        .nearest_chunks("model-a", vector(u32::try_from(target).expect("id")), 3)
        .await
        .expect("knn");
    assert_eq!(hits[0].chunk_id, target);
    assert!(hits[0].distance < 1e-6);
    assert_eq!(hits[0].source, IndexSource::Frame);
    assert_eq!(
        db.reader().nearest_chunks("other-model", vector(1), 3).await.expect("knn").len(),
        0
    );
    // Wrong dimension or a non-finite value is refused before the writer.
    let bad = db.writer().index_vectors("model-a", vec![(1, vec![0.0; 3])], T0, CAP).await;
    assert!(matches!(bad, Err(WriteError::Db(DbError::Invalid))));
    let mut nan = vector(1);
    nan[0] = f32::NAN;
    let bad = db.writer().index_vectors("model-a", vec![(1, nan)], T0, CAP).await;
    assert!(matches!(bad, Err(WriteError::Db(DbError::Invalid))));
}

#[tokio::test]
async fn forget_deletes_chunks_and_vectors_and_the_file_never_holds_vector_bytes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let old = frame(&db, &seeded, T0, "old").await;
    let recent = frame(&db, &seeded, T0 + 30 * 60_000, "recent").await;
    let ids = chunk_frames(&db, &[(old, T0), (recent, T0 + 30 * 60_000)]).await;
    let canary = vector(424_242);
    let vectors = vec![(ids[0], vector(7)), (ids[1], canary.clone())];
    db.writer().index_vectors("model-a", vectors, T0, CAP).await.expect("store");
    db.writer().flush_and_checkpoint().await.expect("checkpoint");
    for name in ["capture.db", "capture.db-wal"] {
        assert!(!file_has(&dir.path().join(name), &bytes_of(&canary)), "{name}: encrypted");
    }
    assert_eq!(vec_rows(&db, "chunk_vec", ids[1]).await, 1);

    // Forget the recent frame: its chunk, members, and vector go with it.
    let outcome =
        db.writer().forget_range(T0 + 20 * 60_000, T0 + HOUR, T0 + HOUR).await.expect("forget");
    assert_eq!(outcome.frames_removed, 1);
    assert_eq!(vec_rows(&db, "chunk_vec", ids[1]).await, 0);
    assert_eq!(vec_rows(&db, "chunk_vec", ids[0]).await, 1, "the other frame's vector stays");
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!((progress.total, progress.indexed), (1, 1));
    let members: i64 = db
        .reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT count(*) FROM chunk_members WHERE source_id = ?1",
                [recent],
                |r| r.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .expect("members");
    assert_eq!(members, 0);
}

/// sqlite-vec 0.1.9 zeroes a deleted vector inside its chunk blob, and
/// `secure_delete` zeroes freed pages: on an unencrypted copy of the same
/// schema, where a raw grep sees everything, a deleted vector's bytes are
/// gone after the checkpoint a forget runs.
#[test]
fn a_deleted_vector_leaves_no_bytes_in_an_unencrypted_copy() {
    use crate::migrate::{migrate, MIGRATIONS};
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("plain.db");
    let mut conn = rusqlite::Connection::open(&path).expect("open");
    crate::vec_ext::register(&conn).expect("vec0");
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA secure_delete = ON; PRAGMA foreign_keys = ON;",
    )
    .expect("pragmas");
    migrate(&mut conn, MIGRATIONS, "0.2.0", T0).expect("schema");
    conn.execute_batch(
        "INSERT INTO apps (id, bundle_id, display_name) VALUES (1, 'a', 'A');
         INSERT INTO segments (id, started_at, ended_at) VALUES (1, 0, 1);
         INSERT INTO frames (id, ts, segment_id, monitor_id, app_id, text_source, redaction_count)
             VALUES (1, 0, 1, 1, 1, 'none', 0), (2, 1, 1, 1, 1, 'none', 0);",
    )
    .expect("frames");
    let batch = ChunkBatch {
        chunks: vec![chunk(IndexSource::Frame, 0, vec![1]), chunk(IndexSource::Frame, 1, vec![2])],
        ..ChunkBatch::default()
    };
    index_sql::write_chunks(&conn, &batch).map_err(|_| ()).expect("chunks");
    let keep = vector(5);
    let canary = vector(990_001);
    index_sql::store_vectors(&conn, "m", &[(1, keep.clone()), (2, canary.clone())], 0, CAP)
        .map_err(|_| ())
        .expect("store");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").expect("checkpoint");
    assert!(file_has(&path, &bytes_of(&canary)), "visible in the plain copy before the delete");

    let tx = conn.unchecked_transaction().expect("tx");
    index_sql::drop_chunks_for(&tx, IndexSource::Frame, 2).map_err(|_| ()).expect("drop");
    tx.execute("DELETE FROM frames WHERE id = 2", []).expect("frame");
    tx.commit().expect("commit");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").expect("checkpoint");
    assert!(!file_has(&path, &bytes_of(&canary)), "the deleted vector's bytes are gone");
    assert!(!file_has(&dir.path().join("plain.db-wal"), &bytes_of(&canary)));
    assert!(file_has(&path, &bytes_of(&keep)), "the kept vector is still there");
}

#[tokio::test]
async fn a_forgotten_meeting_takes_its_transcript_chunks_and_vectors() {
    use crate::rows::{AudioChunkWrite, ChunkTranscriptWrite, TranscriptWrite};
    use crate::{MeetingReason, MeetingStart};
    use aftersight_core::AudioChunkId;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let writer = db.writer();
    let device = writer
        .upsert_audio_device(
            "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0",
            "mic",
            T0,
        )
        .await
        .expect("device");
    let meeting = writer
        .start_meeting(MeetingStart {
            app_bundle_id: None,
            title: None,
            started_at: T0,
            reason: MeetingReason::App,
            consent_ack_id: None,
        })
        .await
        .expect("meeting");
    let segment = writer.open_audio_segment_key(T0).await.expect("hour").segment_id;
    let audio = writer
        .try_insert_audio_chunk(AudioChunkWrite {
            id: AudioChunkId::from_raw(1),
            device_id: device,
            segment_id: segment,
            start_ts: T0,
            end_ts: T0 + 5_000,
            media_path: "audio/x/1.asm".to_owned(),
            vad_speech_ms: 4_000,
            meeting_id: Some(meeting.as_raw()),
            vad_spans: Vec::new(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("chunk");
    let segment = |start: i64, text: &str| TranscriptWrite {
        start_ts: start,
        end_ts: start + 900,
        text: text.to_owned(),
        avg_logprob: None,
        redaction_count: 0,
        speaker: None,
        speaker_confidence: None,
    };
    let ids = writer
        .insert_transcript(ChunkTranscriptWrite {
            chunk: audio,
            engine: "whisper",
            model_id: "whisper-small".into(),
            segments: vec![segment(T0, "first part"), segment(T0 + 1_000, "second part")],
            speakers: Vec::new(),
        })
        .await
        .expect("transcript");
    let transcripts = db.reader().transcripts_for_index(0, 10).await.expect("read");
    assert_eq!(transcripts.len(), 2);
    assert_eq!(transcripts[0].meeting_id, Some(meeting.as_raw()));
    let batch = ChunkBatch {
        chunks: vec![chunk(IndexSource::Transcript, T0 + 1_000, ids.clone())],
        transcripts_done: ids.iter().max().copied(),
        ..ChunkBatch::default()
    };
    writer.index_chunks(batch).await.expect("chunks");
    let pending = db.reader().pending_chunks("m", 10).await.expect("pending");
    writer.index_vectors("m", vec![(pending[0].id, vector(3))], T0, CAP).await.expect("store");
    assert_eq!(vec_rows(&db, "chunk_vec", pending[0].id).await, 1);

    writer.forget_meeting(meeting, T0 + HOUR).await.expect("forget");
    assert_eq!(vec_rows(&db, "chunk_vec", pending[0].id).await, 0);
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!(progress.total, 0);
    assert_eq!(db.reader().index_state().await.expect("state").transcripts_done, 0, "clamped");
}

#[tokio::test]
async fn a_chunk_whose_member_was_deleted_meanwhile_is_not_stored_and_merges_join() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let a = frame(&db, &seeded, T0, "same text").await;
    let b = frame(&db, &seeded, T0 + 1_000, "same text").await;
    let gone = frame(&db, &seeded, T0 + 50 * 60_000, "deleted").await;
    // The chunker read `gone`; a forget removes it before the write.
    db.writer().forget_range(T0 + 40 * 60_000, T0 + HOUR, T0 + HOUR).await.expect("forget");
    let batch = ChunkBatch {
        chunks: vec![
            chunk(IndexSource::Frame, T0, vec![a]),
            NewChunk { join: Some(a), ..chunk(IndexSource::Frame, T0 + 1_000, vec![b]) },
            chunk(IndexSource::Frame, T0 + 50 * 60_000, vec![gone]),
        ],
        frames_done: Some(gone),
        ..ChunkBatch::default()
    };
    let outcome = db.writer().index_chunks(batch).await.expect("write");
    assert_eq!((outcome.stored, outcome.merged, outcome.dropped), (1, 1, 1));
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!(progress.total, 1, "b joined a's chunk");
    // A join whose earlier frame has no chunk stores a chunk of its own.
    let c = frame(&db, &seeded, T0 + 2_000, "same text").await;
    let lone = NewChunk { join: Some(c - 100), ..chunk(IndexSource::Frame, T0 + 2_000, vec![c]) };
    let batch = ChunkBatch { chunks: vec![lone], ..ChunkBatch::default() };
    let outcome = db.writer().index_chunks(batch).await.expect("write");
    assert_eq!((outcome.stored, outcome.merged), (1, 0));
    db.writer().forget_range(T0 + 1_500, T0 + 2_500, T0 + HOUR).await.expect("forget c");
    // Forgetting the merged frame takes the shared chunk.
    db.writer().forget_range(T0 + 500, T0 + 2_000, T0 + HOUR).await.expect("forget b");
    assert_eq!(db.reader().index_progress().await.expect("progress").total, 0);
}

#[tokio::test]
async fn the_chunker_position_is_pulled_back_when_the_newest_frames_are_deleted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(frame(&db, &seeded, T0 + i * 60_000, "x").await);
    }
    chunk_frames(&db, &ids.iter().map(|id| (*id, T0)).collect::<Vec<_>>()).await;
    assert_eq!(db.reader().index_state().await.expect("state").frames_done, ids[4]);
    db.writer().forget_range(T0 + 2 * 60_000, T0 + HOUR, T0 + HOUR).await.expect("forget");
    assert_eq!(db.reader().index_state().await.expect("state").frames_done, ids[1]);
    // A new frame reuses a deleted id; the chunker still sees it.
    let new = frame(&db, &seeded, T0 + 10 * 60_000, "new").await;
    let unread = db.reader().frames_for_index(ids[1], 10).await.expect("read");
    assert_eq!(unread.iter().map(|f| f.id).collect::<Vec<_>>(), vec![new]);
}

#[tokio::test]
async fn a_model_change_builds_beside_the_old_vectors_and_swaps_at_the_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let mut frames = Vec::new();
    for i in 0..4 {
        frames.push((frame(&db, &seeded, T0 + i, "t").await, T0 + i));
    }
    let ids = chunk_frames(&db, &frames).await;
    let a = |id: i64| (id, vector(u32::try_from(id).expect("id")));
    let b = |id: i64| (id, vector(u32::try_from(id).expect("id") + 1_000));
    db.writer()
        .index_vectors("model-a", ids.iter().map(|id| a(*id)).collect(), T0, CAP)
        .await
        .expect("a");

    // Half of B written: search still answers from A; B cannot activate.
    db.writer()
        .index_vectors("model-b", ids[..2].iter().map(|id| b(*id)).collect(), T0, CAP)
        .await
        .expect("b");
    let state = db.reader().index_state().await.expect("state");
    assert_eq!(
        (state.model_id.as_deref(), state.next_model_id.as_deref()),
        (Some("model-a"), Some("model-b"))
    );
    let hit = db.reader().nearest_chunks("model-a", a(ids[3]).1, 1).await.expect("knn");
    assert_eq!(hit[0].chunk_id, ids[3]);
    assert_eq!(db.reader().nearest_chunks("model-b", b(ids[0]).1, 1).await.expect("knn").len(), 0);
    assert_eq!(db.reader().pending_chunks("model-b", 10).await.expect("p").len(), 2);
    let early = db.writer().index_activate("model-b").await;
    assert!(matches!(early, Err(WriteError::Db(DbError::Constraint))));

    db.writer()
        .index_vectors("model-b", ids[2..].iter().map(|id| b(*id)).collect(), T0, CAP)
        .await
        .expect("b");
    let removed = db.writer().index_activate("model-b").await.expect("activate");
    assert_eq!(removed, 4);
    let hit = db.reader().nearest_chunks("model-b", b(ids[1]).1, 1).await.expect("knn");
    assert_eq!(hit[0].chunk_id, ids[1]);
    assert_eq!(db.reader().nearest_chunks("model-a", a(ids[1]).1, 1).await.expect("knn").len(), 0);
    for id in &ids {
        assert_eq!(vec_rows(&db, "chunk_vec", *id).await, 1);
        assert_eq!(vec_rows(&db, "chunk_vec_next", *id).await, 0);
    }
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!(
        (progress.indexed, progress.next_indexed, progress.model_id.as_deref()),
        (4, 0, Some("model-b"))
    );
}

#[tokio::test]
async fn the_cap_drops_the_oldest_vectors_and_they_are_not_embedded_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let mut frames = Vec::new();
    for i in 0..6 {
        frames.push((frame(&db, &seeded, T0 + i * 1_000, "t").await, T0 + i * 1_000));
    }
    chunk_frames(&db, &frames).await;
    let pending = db.reader().pending_chunks("m", 10).await.expect("pending");
    let vectors =
        pending.iter().map(|c| (c.id, vector(u32::try_from(c.id).expect("id")))).collect();
    let outcome = db.writer().index_vectors("m", vectors, T0, 4).await.expect("store");
    assert_eq!((outcome.stored, outcome.capped), (6, 2));
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!((progress.indexed, progress.capped, progress.pending), (4, 2, 0));
    assert_eq!(db.reader().index_state().await.expect("state").capped, 2);
    // The two oldest lost their vectors.
    let oldest: Vec<i64> = {
        let mut sorted = pending.clone();
        sorted.sort_by_key(|c| c.ts);
        sorted[..2].iter().map(|c| c.id).collect()
    };
    for id in oldest {
        assert_eq!(vec_rows(&db, "chunk_vec", id).await, 0);
    }
    assert_eq!(db.reader().pending_chunks("m", 10).await.expect("pending").len(), 0);
}

#[tokio::test]
async fn refuse_and_reset() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let f = frame(&db, &seeded, T0, "t").await;
    let ids = chunk_frames(&db, &[(f, T0)]).await;
    db.writer().index_refuse(ids[0]).await.expect("refuse");
    assert_eq!(db.reader().pending_chunks("m", 10).await.expect("pending").len(), 0);
    assert_eq!(db.reader().index_progress().await.expect("progress").refused, 1);
    assert_eq!(db.writer().index_reset().await.expect("reset"), 1);
    let state = db.reader().index_state().await.expect("state");
    assert_eq!((state.frames_done, state.model_id), (0, None));
    assert_eq!(db.reader().frames_for_index(0, 10).await.expect("read").len(), 1, "read again");
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!((progress.total, progress.sources_waiting), (0, 1));
}
