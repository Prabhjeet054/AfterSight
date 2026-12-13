//! Audio segments, devices, and chunks on the writer (Prompt 08).

use std::sync::Arc;

use aftersight_core::{AudioChunkId, Metrics, SegmentId, TestClock};
use aftersight_crypto::{
    decrypt_media_stream, derive_key, encrypt_media_to_file, KeyClass, MasterKey, MediaObject,
};
use std::io::Read;

use crate::rows::{AudioChunkWrite, ChunkTranscriptWrite, TranscriptWrite};
use crate::{audio_key_id, CaptureDb, DbError, NopMediaCleanup, WriteError, WriterSecrets};

const HOUR: i64 = 3_600_000;
const T0: i64 = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;
const HASH: &str = "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn open(dir: &std::path::Path) -> CaptureDb {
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
        "0.2.0-audio-test",
        &TestClock::new(T0),
        Arc::new(Metrics::new()),
        2,
    )
    .expect("open")
}

fn chunk(id: i64, device: i64, segment: SegmentId, start: i64) -> AudioChunkWrite {
    AudioChunkWrite {
        id: AudioChunkId::from_raw(id),
        device_id: device,
        segment_id: segment,
        start_ts: start,
        end_ts: start + 5_000,
        media_path: [
            "audio/2023/11/14/",
            &segment.as_raw().to_string(),
            "/",
            &id.to_string(),
            ".asm",
        ]
        .concat(),
        vad_speech_ms: 4_200,
        meeting_id: None,
        vad_spans: vec![(0, 1_200), (1_500, 4_800)],
    }
}

async fn scalar(db: &CaptureDb, sql: &'static str) -> i64 {
    db.reader()
        .read(move |conn| conn.query_row(sql, [], |row| row.get(0)).map_err(|_| DbError::Operation))
        .await
        .unwrap()
}

#[tokio::test]
async fn audio_segments_are_hour_buckets_with_their_own_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let writer = db.writer();
    let a = writer.open_audio_segment_key(T0 + 10).await.unwrap();
    let b = writer.open_audio_segment_key(T0 + HOUR - 1).await.unwrap();
    let c = writer.open_audio_segment_key(T0 + HOUR).await.unwrap();
    assert_eq!(a.segment_id, b.segment_id, "same hour, same bucket");
    assert_ne!(a.segment_id, c.segment_id, "next hour, new bucket");
    assert_eq!(a.key_id.as_bytes(), audio_key_id(a.segment_id).as_bytes());
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM audio_segments WHERE wrapped_key IS NOT NULL").await,
        2
    );
    // Independent of screen segments: no screen segment was made, and a
    // screen key for the same hour is a different key with a different id.
    assert_eq!(scalar(&db, "SELECT count(*) FROM segments").await, 0);
    let screen = writer.open_segment_key(T0 + 10).await.unwrap();
    assert_ne!(screen.key_id.as_bytes(), a.key_id.as_bytes());

    // A file sealed with the audio key opens with the same hour's key again,
    // and not with the screen key.
    let path = dir.path().join("probe.asm");
    let object = MediaObject::AudioChunk(AudioChunkId::from_raw(7));
    encrypt_media_to_file(&a.key, &a.key_id, object, &b"OggS-not-really"[..], &path).unwrap();
    let mut out = Vec::new();
    decrypt_media_stream(&b.key, object, std::fs::File::open(&path).unwrap())
        .unwrap()
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(out, b"OggS-not-really");
    let mut wrong = Vec::new();
    let screen_open = decrypt_media_stream(
        &screen.key,
        object,
        std::fs::File::open(&path).unwrap(),
    )
    .and_then(|mut reader| {
        reader.read_to_end(&mut wrong).map_err(|_| aftersight_core::CoreError::integrity("x"))
    });
    assert!(screen_open.is_err(), "a screen key never opens audio");
}

#[tokio::test]
async fn devices_are_known_by_hash_with_a_generic_label() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let writer = db.writer();
    let first = writer.upsert_audio_device(HASH, "mic", T0).await.unwrap();
    let again = writer.upsert_audio_device(HASH, "mic", T0 + 5).await.unwrap();
    assert_eq!(first, again);
    let label: String = db
        .reader()
        .read(|conn| {
            conn.query_row("SELECT display_name FROM audio_devices", [], |row| row.get(0))
                .map_err(|_| DbError::Operation)
        })
        .await
        .unwrap();
    assert_eq!(label, "Microphone");
    for (hash, kind) in [(&HASH[..32], "mic"), (&HASH.to_uppercase()[..], "mic"), (HASH, "speaker")]
    {
        let result = writer
            .upsert_audio_device(hash, if kind == "speaker" { "speaker" } else { "mic" }, T0)
            .await;
        assert!(
            matches!(result, Err(WriteError::Db(DbError::Invalid))),
            "{hash} {kind}: {result:?}"
        );
    }
}

#[tokio::test]
async fn audio_chunks_are_batched_and_reopen_for_playback() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let writer = db.writer();
    let device = writer.upsert_audio_device(HASH, "system", T0).await.unwrap();
    let opened = writer.open_audio_segment_key(T0).await.unwrap();
    let pending: Vec<_> = (1..=100)
        .map(|n| {
            writer
                .try_insert_audio_chunk(chunk(n, device, opened.segment_id, T0 + n * 6_000))
                .unwrap()
        })
        .collect();
    for (n, reply) in (1..=100).zip(pending) {
        assert_eq!(reply.await.unwrap().unwrap(), AudioChunkId::from_raw(n));
    }
    assert_eq!(scalar(&db, "SELECT count(*) FROM audio_chunks WHERE codec = 'opus'").await, 100);

    let back = writer.open_audio_chunk(AudioChunkId::from_raw(42)).await.unwrap();
    assert_eq!(back.media_path, format!("audio/2023/11/14/{}/42.asm", opened.segment_id.as_raw()));
    assert_eq!(back.key.segment_id, opened.segment_id);
    assert_eq!((back.start_ts, back.end_ts), (T0 + 252_000, T0 + 257_000));
    let unknown = writer.open_audio_chunk(AudioChunkId::from_raw(4_242)).await;
    assert!(matches!(unknown, Err(WriteError::Db(DbError::Invalid))), "{unknown:?}");
}

#[tokio::test]
async fn bad_audio_rows_are_refused_before_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let writer = db.writer();
    let segment = writer.open_audio_segment_key(T0).await.unwrap().segment_id;
    let mut outside = chunk(1, 1, segment, T0);
    outside.media_path = "2023/11/14/1/1.asm".to_owned();
    let mut plaintext = chunk(2, 1, segment, T0);
    plaintext.media_path = "audio/2023/11/14/1/2.ogg".to_owned();
    let mut backwards = chunk(3, 1, segment, T0);
    backwards.end_ts = T0 - 1;
    for bad in [outside, plaintext, backwards] {
        assert!(matches!(
            writer.try_insert_audio_chunk(bad),
            Err(WriteError::Db(DbError::Invalid))
        ));
    }
    // An unknown device is a constraint failure on the row, not a fault.
    let orphan = writer.try_insert_audio_chunk(chunk(4, 999, segment, T0)).unwrap().await.unwrap();
    assert!(orphan.is_err());
    assert!(writer.faults().borrow().is_none());
}

#[tokio::test]
async fn the_orphan_sweep_keeps_stored_audio_and_removes_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let media = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let writer = db.writer();
    let device = writer.upsert_audio_device(HASH, "mic", T0).await.unwrap();
    let segment = writer.open_audio_segment_key(T0).await.unwrap().segment_id;
    let kept = chunk(1, device, segment, T0);
    writer.try_insert_audio_chunk(kept.clone()).unwrap().await.unwrap().unwrap();
    let orphan = format!("audio/2023/11/14/{}/2.asm", segment.as_raw());
    for relative in [&kept.media_path, &orphan] {
        let path = media.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"sealed").unwrap();
    }
    assert_eq!(db.reconcile_media(media.path()).await.unwrap(), 1);
    assert!(media.path().join(&kept.media_path).exists());
    assert!(!media.path().join(&orphan).exists());
}

fn segment(start: i64, text: &str) -> TranscriptWrite {
    TranscriptWrite {
        start_ts: start,
        end_ts: start + 900,
        text: text.to_owned(),
        avg_logprob: Some(-0.3),
        redaction_count: 0,
    }
}

async fn stored_chunk(db: &CaptureDb, id: i64) -> AudioChunkId {
    let writer = db.writer();
    let device = writer.upsert_audio_device(HASH, "mic", T0).await.unwrap();
    let segment = writer.open_audio_segment_key(T0).await.unwrap().segment_id;
    writer
        .try_insert_audio_chunk(chunk(id, device, segment, T0 + id * 6_000))
        .unwrap()
        .await
        .unwrap()
        .unwrap()
}

async fn state(db: &CaptureDb, id: AudioChunkId) -> String {
    let raw = id.as_raw();
    db.reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT transcribe_state FROM audio_chunks WHERE id = ?1",
                [raw],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_transcript_is_stored_with_its_search_rows_in_one_step() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let id = stored_chunk(&db, 1).await;
    assert_eq!(state(&db, id).await, "queued", "a new chunk is on its way to the STT queue");
    let transcript = ChunkTranscriptWrite {
        chunk: id,
        engine: "whisper",
        model_id: "whisper-small".to_owned(),
        segments: vec![
            segment(T0 + 6_000, "the quarterly numbers look fine"),
            segment(T0 + 7_000, "ship it on friday"),
        ],
    };
    let ids = db.writer().insert_transcript(transcript.clone()).await.unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(state(&db, id).await, "done");
    let hits: i64 = db
        .reader()
        .read(|conn| {
            conn.query_row(
                "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'quarterly OR friday'",
                [],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .unwrap();
    assert_eq!(hits, 2, "both segments are searchable as soon as they are stored");
    let again = db.writer().insert_transcript(transcript).await;
    assert!(
        matches!(again, Err(WriteError::Db(DbError::Invalid))),
        "never stored twice: {again:?}"
    );
    assert_eq!(scalar(&db, "SELECT count(*) FROM transcripts").await, 2);
    assert_eq!(scalar(&db, "SELECT count(*) FROM transcripts WHERE engine = 'whisper' AND model_id = 'whisper-small'").await, 2);
}

#[tokio::test]
async fn a_failed_transcript_write_leaves_no_rows_and_the_chunk_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let id = stored_chunk(&db, 1).await;
    // An unknown chunk: refused before anything is written.
    let unknown = ChunkTranscriptWrite {
        chunk: AudioChunkId::from_raw(999),
        engine: "whisper",
        model_id: "whisper-small".into(),
        segments: vec![segment(T0, "x")],
    };
    assert!(db.writer().insert_transcript(unknown).await.is_err());
    for bad in [
        ChunkTranscriptWrite { chunk: id, engine: "cloud", model_id: "m".into(), segments: vec![] },
        ChunkTranscriptWrite {
            chunk: id,
            engine: "whisper",
            model_id: String::new(),
            segments: vec![],
        },
        ChunkTranscriptWrite {
            chunk: id,
            engine: "whisper",
            model_id: "m".into(),
            segments: vec![segment(T0, "")],
        },
    ] {
        assert!(matches!(
            db.writer().insert_transcript(bad).await,
            Err(WriteError::Db(DbError::Invalid))
        ));
    }
    assert_eq!(scalar(&db, "SELECT count(*) FROM transcripts").await, 0);
    assert_eq!(scalar(&db, "SELECT count(*) FROM transcript_fts").await, 0);
    assert_eq!(state(&db, id).await, "queued");
    // No words is still a transcript: the chunk is done, with no rows.
    let empty = ChunkTranscriptWrite {
        chunk: id,
        engine: "parakeet",
        model_id: "parakeet-tdt-0.6b-v3".into(),
        segments: vec![],
    };
    assert_eq!(db.writer().insert_transcript(empty).await.unwrap(), Vec::<i64>::new());
    assert_eq!(state(&db, id).await, "done");
}

#[tokio::test]
async fn pending_chunks_are_claimed_oldest_first_and_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let writer = db.writer();
    let (a, b, c) =
        (stored_chunk(&db, 1).await, stored_chunk(&db, 2).await, stored_chunk(&db, 3).await);
    assert_eq!(
        writer.claim_pending_audio().await.unwrap(),
        None,
        "queued chunks are not the backfill's"
    );
    writer.mark_audio_pending(c).await.unwrap();
    writer.mark_audio_pending(a).await.unwrap();
    assert_eq!(writer.claim_pending_audio().await.unwrap(), Some(a), "oldest first");
    assert_eq!(state(&db, a).await, "queued", "claimed, so a second worker cannot take it");
    assert_eq!(writer.claim_pending_audio().await.unwrap(), Some(c));
    assert_eq!(writer.claim_pending_audio().await.unwrap(), None);
    // A restart loses the in-memory queue: every queued chunk becomes pending.
    assert_eq!(writer.requeue_audio().await.unwrap(), 3);
    assert_eq!(
        (state(&db, a).await, state(&db, b).await),
        ("pending".to_owned(), "pending".to_owned())
    );
    // A done chunk is never reopened.
    let done = ChunkTranscriptWrite {
        chunk: b,
        engine: "whisper",
        model_id: "whisper-small".into(),
        segments: vec![],
    };
    writer.insert_transcript(done).await.unwrap();
    assert!(writer.mark_audio_pending(b).await.is_err());
    assert_eq!(state(&db, b).await, "done");
}

#[tokio::test]
async fn vad_spans_round_trip_and_bad_spans_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let id = stored_chunk(&db, 1).await;
    let opened = db.writer().open_audio_chunk(id).await.unwrap();
    assert_eq!(opened.vad_spans, vec![(0, 1_200), (1_500, 4_800)]);
    let writer = db.writer();
    let segment = writer.open_audio_segment_key(T0).await.unwrap().segment_id;
    let mut backwards = chunk(9, 1, segment, T0);
    backwards.vad_spans = vec![(500, 100)];
    assert!(matches!(
        writer.try_insert_audio_chunk(backwards),
        Err(WriteError::Db(DbError::Invalid))
    ));
}
