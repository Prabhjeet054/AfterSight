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
    open_keyed(dir).0
}

/// [`open`], also returning the database key for a second connection.
fn open_keyed(dir: &std::path::Path) -> (CaptureDb, aftersight_crypto::DerivedKey) {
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
    .map(|db| (db, key(KeyClass::Db)))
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
        speaker: None,
        speaker_confidence: None,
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
        speakers: Vec::new(),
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
        speakers: Vec::new(),
    };
    assert!(db.writer().insert_transcript(unknown).await.is_err());
    for bad in [
        ChunkTranscriptWrite {
            chunk: id,
            engine: "cloud",
            model_id: "m".into(),
            segments: vec![],
            speakers: Vec::new(),
        },
        ChunkTranscriptWrite {
            chunk: id,
            engine: "whisper",
            model_id: String::new(),
            segments: vec![],
            speakers: Vec::new(),
        },
        ChunkTranscriptWrite {
            chunk: id,
            engine: "whisper",
            model_id: "m".into(),
            segments: vec![segment(T0, "")],
            speakers: Vec::new(),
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
        speakers: Vec::new(),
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
        speakers: Vec::new(),
    };
    let before = db.reader().transcribe_backlog().await.unwrap();
    assert_eq!(before.chunks, 3, "queued and pending both wait");
    writer.insert_transcript(done).await.unwrap();
    assert!(writer.mark_audio_pending(b).await.is_err());
    assert_eq!(state(&db, b).await, "done");
    let after = db.reader().transcribe_backlog().await.unwrap();
    assert_eq!(after.chunks, 2, "a done chunk is not backlog");
    assert_eq!(after.oldest_start_ts, before.oldest_start_ts, "a is still the oldest");
    assert!(after.oldest_start_ts.is_some());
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

// ------------------------------------------------------------ speakers --

mod speakers {
    use aftersight_core::{MeetingId, SpeakerId, TurnId};

    use super::*;
    use crate::rows::{ChunkSpeakerWrite, SpeakerRef, SpeakerSource, SPEAKER_EMBEDDING_DIM};

    const SCOPE: i64 = 0x5eed_0001;

    fn voice(seed: f32) -> Vec<f32> {
        (0..SPEAKER_EMBEDDING_DIM)
            .map(|index| seed + f32::from(u16::try_from(index).unwrap()) * 1e-3)
            .collect()
    }

    fn scoped(ordinal: u32, source: SpeakerSource, seed: f32) -> ChunkSpeakerWrite {
        ChunkSpeakerWrite {
            speaker: SpeakerRef::Scoped { scope: SCOPE, ordinal },
            meeting: None,
            source,
            is_self: false,
            remembered: false,
            embedding: Some(voice(seed)),
        }
    }

    fn said(start: i64, text: &str, speaker: Option<usize>) -> TranscriptWrite {
        TranscriptWrite {
            speaker,
            speaker_confidence: speaker.map(|_| 0.9),
            ..segment(start, text)
        }
    }

    async fn store(
        db: &CaptureDb,
        chunk: AudioChunkId,
        segments: Vec<TranscriptWrite>,
        speakers: Vec<ChunkSpeakerWrite>,
    ) {
        db.writer()
            .insert_transcript(ChunkTranscriptWrite {
                chunk,
                engine: "whisper",
                model_id: "whisper-small".into(),
                segments,
                speakers,
            })
            .await
            .unwrap();
    }

    /// (transcript text, speaker id) for every turn, in order.
    async fn turns(db: &CaptureDb) -> Vec<(String, Option<i64>)> {
        db.reader()
            .read(|conn| {
                let mut statement = conn
                    .prepare(
                        "SELECT t.text, d.speaker_id FROM diarization_turns d
                         JOIN transcripts t ON t.id = d.transcript_id ORDER BY d.id",
                    )
                    .map_err(|_| DbError::Operation)?;
                let rows = statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .map_err(|_| DbError::Operation)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
            })
            .await
            .unwrap()
    }

    async fn first_turn(db: &CaptureDb) -> TurnId {
        TurnId::from(scalar(db, "SELECT min(id) FROM diarization_turns").await)
    }

    #[tokio::test]
    async fn speakers_turns_and_voiceprints_are_stored_with_the_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let one = stored_chunk(&db, 1).await;
        let two = stored_chunk(&db, 2).await;
        let mut me = scoped(1, SpeakerSource::Mic, 0.1);
        me.is_self = true;
        store(
            &db,
            one,
            vec![
                said(T0 + 6_000, "shall we start", Some(0)),
                said(T0 + 7_000, "yes please", Some(1)),
                said(T0 + 8_000, "mumble", None),
            ],
            vec![me, scoped(2, SpeakerSource::Mic, 0.2)],
        )
        .await;
        // The next chunk of the same scope names the same rows, and one new one.
        store(
            &db,
            two,
            vec![said(T0 + 12_000, "agreed", Some(0)), said(T0 + 13_000, "next item", Some(1))],
            vec![scoped(2, SpeakerSource::Mic, 0.21), scoped(3, SpeakerSource::Mic, 0.3)],
        )
        .await;

        let speakers = db.reader().speakers().await.unwrap();
        assert_eq!(speakers.len(), 3, "{speakers:?}");
        let labels: Vec<String> = speakers.iter().map(crate::SpeakerRow::display_label).collect();
        assert_eq!(labels, ["You", "Speaker 2", "Speaker 3"]);
        assert_eq!(speakers.iter().map(|row| row.embeddings).collect::<Vec<_>>(), [1, 2, 1]);
        let ids: Vec<i64> = speakers.iter().map(|row| row.id.as_raw()).collect();
        assert_eq!(
            turns(&db).await,
            vec![
                ("shall we start".to_owned(), Some(ids[0])),
                ("yes please".to_owned(), Some(ids[1])),
                ("mumble".to_owned(), None),
                ("agreed".to_owned(), Some(ids[1])),
                ("next item".to_owned(), Some(ids[2])),
            ]
        );
        assert_eq!(
            scalar(&db, "SELECT count(*) FROM diarization_turns WHERE speaker_id IS NULL AND confidence IS NULL").await,
            1,
            "an unknown speaker has no confidence"
        );
    }

    #[tokio::test]
    async fn a_failed_diarization_stores_the_transcript_with_the_speaker_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let chunk = stored_chunk(&db, 1).await;
        store(&db, chunk, vec![said(T0 + 6_000, "no speakers here", None)], Vec::new()).await;
        assert_eq!(turns(&db).await, vec![("no speakers here".to_owned(), None)]);
        assert_eq!(state(&db, chunk).await, "done");
        assert_eq!(scalar(&db, "SELECT count(*) FROM speakers").await, 0);
    }

    #[tokio::test]
    async fn bad_speakers_are_refused_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let chunk = stored_chunk(&db, 1).await;
        let mut short = scoped(1, SpeakerSource::Mic, 0.1);
        short.embedding = Some(vec![0.5; 16]);
        let mut nan = scoped(1, SpeakerSource::Mic, 0.1);
        nan.embedding.as_mut().unwrap()[3] = f32::NAN;
        let zero = ChunkSpeakerWrite {
            speaker: SpeakerRef::Scoped { scope: SCOPE, ordinal: 0 },
            ..scoped(1, SpeakerSource::Mic, 0.1)
        };
        for (segments, speakers) in [
            (vec![said(T0, "x", Some(0))], vec![short]),
            (vec![said(T0, "x", Some(0))], vec![nan]),
            (vec![said(T0, "x", Some(0))], vec![zero]),
            (vec![said(T0, "x", Some(1))], vec![scoped(1, SpeakerSource::Mic, 0.1)]),
        ] {
            let write = ChunkTranscriptWrite {
                chunk,
                engine: "whisper",
                model_id: "whisper-small".into(),
                segments,
                speakers,
            };
            assert!(db.writer().insert_transcript(write).await.is_err());
        }
        for table in ["transcripts", "speakers", "speaker_embeddings", "diarization_turns"] {
            let sql: &'static str = match table {
                "transcripts" => "SELECT count(*) FROM transcripts",
                "speakers" => "SELECT count(*) FROM speakers",
                "speaker_embeddings" => "SELECT count(*) FROM speaker_embeddings",
                _ => "SELECT count(*) FROM diarization_turns",
            };
            assert_eq!(scalar(&db, sql).await, 0, "{table}");
        }
        assert_eq!(state(&db, chunk).await, "queued");
    }

    #[tokio::test]
    async fn the_end_of_a_meeting_deletes_voiceprints_that_are_not_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let chunk = stored_chunk(&db, 1).await;
        let mut kept = scoped(2, SpeakerSource::System, 0.5);
        kept.remembered = true;
        store(
            &db,
            chunk,
            vec![said(T0 + 6_000, "hello", Some(0)), said(T0 + 7_000, "hi", Some(1))],
            vec![scoped(1, SpeakerSource::System, 0.4), kept],
        )
        .await;
        assert_eq!(scalar(&db, "SELECT count(*) FROM speaker_embeddings").await, 2);
        assert_eq!(db.writer().end_speaker_scope(SCOPE).await.unwrap(), 1);
        let speakers = db.reader().speakers().await.unwrap();
        assert_eq!(
            speakers.iter().map(|row| (row.remembered, row.embeddings)).collect::<Vec<_>>(),
            [(false, 0), (true, 1)],
            "only the remembered voiceprint survives"
        );
        // Rows, labels, and turns stay; only the biometric data went.
        assert_eq!(turns(&db).await.iter().filter(|turn| turn.1.is_some()).count(), 2);

        let remembered = db.reader().remembered_speakers().await.unwrap();
        assert_eq!(remembered.len(), 1);
        assert_eq!(remembered[0].centroid, voice(0.5));
        let printed = format!("{remembered:?}");
        assert!(!printed.contains("0.5") && !printed.contains("centroid"), "{printed}");

        // Turning remember_speakers off forgets the rest.
        assert_eq!(db.writer().forget_speaker_embeddings(true).await.unwrap(), 1);
        assert_eq!(scalar(&db, "SELECT count(*) FROM speaker_embeddings").await, 0);
        assert_eq!(scalar(&db, "SELECT count(*) FROM speakers WHERE remembered = 1").await, 0);
        assert_eq!(db.reader().remembered_speakers().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn at_startup_unremembered_voiceprints_from_an_earlier_run_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let chunk = stored_chunk(&db, 1).await;
        let mut kept = scoped(2, SpeakerSource::Mic, 0.6);
        kept.remembered = true;
        store(
            &db,
            chunk,
            vec![said(T0 + 6_000, "a", Some(0)), said(T0 + 7_000, "b", Some(1))],
            vec![scoped(1, SpeakerSource::Mic, 0.7), kept],
        )
        .await;
        assert_eq!(db.writer().forget_speaker_embeddings(false).await.unwrap(), 1);
        assert_eq!(scalar(&db, "SELECT count(*) FROM speaker_embeddings").await, 1);
    }

    #[tokio::test]
    async fn a_remembered_speaker_is_named_again_and_a_deleted_one_becomes_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let one = stored_chunk(&db, 1).await;
        let two = stored_chunk(&db, 2).await;
        let three = stored_chunk(&db, 3).await;
        let mut kept = scoped(1, SpeakerSource::Mic, 0.6);
        kept.remembered = true;
        store(&db, one, vec![said(T0 + 6_000, "first meeting", Some(0))], vec![kept]).await;
        let id = db.reader().speakers().await.unwrap()[0].id;
        let existing = ChunkSpeakerWrite {
            speaker: SpeakerRef::Existing(id),
            is_self: true,
            remembered: true,
            ..scoped(9, SpeakerSource::Mic, 0.61)
        };
        store(&db, two, vec![said(T0 + 12_000, "next meeting", Some(0))], vec![existing.clone()])
            .await;
        let rows = db.reader().speakers().await.unwrap();
        assert_eq!(rows.len(), 1, "matched, not created");
        assert!(rows[0].is_self && rows[0].embeddings == 2);

        db.writer().delete_speaker(id).await.unwrap();
        // A chunk still naming the deleted speaker is stored with it unknown.
        store(&db, three, vec![said(T0 + 18_000, "after the delete", Some(0))], vec![existing])
            .await;
        assert_eq!(scalar(&db, "SELECT count(*) FROM speakers").await, 0);
        assert_eq!(scalar(&db, "SELECT count(*) FROM speaker_embeddings").await, 0);
        assert!(turns(&db).await.iter().all(|turn| turn.1.is_none()));
    }

    #[tokio::test]
    async fn merge_reassign_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let chunk = stored_chunk(&db, 1).await;
        store(
            &db,
            chunk,
            vec![
                said(T0 + 6_000, "from a", Some(0)),
                said(T0 + 7_000, "from b", Some(1)),
                said(T0 + 8_000, "from c", Some(2)),
            ],
            vec![
                scoped(1, SpeakerSource::System, 0.1),
                scoped(2, SpeakerSource::System, 0.2),
                scoped(3, SpeakerSource::System, 0.3),
            ],
        )
        .await;
        let ids: Vec<SpeakerId> =
            db.reader().speakers().await.unwrap().iter().map(|row| row.id).collect();
        let writer = db.writer();
        writer.rename_speaker(ids[1], Some("Priya".into())).await.unwrap();

        // Merge b into a: a takes b's turn, voiceprint, and (having none) name.
        writer.merge_speakers(ids[0], ids[1]).await.unwrap();
        assert!(writer.merge_speakers(ids[0], ids[0]).await.is_err(), "not into itself");
        assert!(writer.merge_speakers(ids[0], ids[1]).await.is_err(), "b is gone");
        let rows = db.reader().speakers().await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].label.as_deref(), rows[0].embeddings), (Some("Priya"), 2));
        let a = ids[0].as_raw();
        let c = ids[2].as_raw();
        assert_eq!(
            turns(&db).await.iter().map(|turn| turn.1).collect::<Vec<_>>(),
            [Some(a), Some(a), Some(c)]
        );

        // Reassign: to c, to unknown; an unknown speaker id is refused.
        let turn = first_turn(&db).await;
        writer.reassign_turn(turn, Some(ids[2])).await.unwrap();
        assert_eq!(turns(&db).await[0].1, Some(c));
        writer.reassign_turn(turn, None).await.unwrap();
        assert_eq!(turns(&db).await[0].1, None);
        assert!(writer.reassign_turn(turn, Some(ids[1])).await.is_err());
        assert!(writer.reassign_turn(TurnId::from(9_999), None).await.is_err());

        // Delete c: its voiceprints go and its turns no longer name it.
        writer.rename_speaker(ids[2], Some("Carol".into())).await.unwrap();
        writer.delete_speaker(ids[2]).await.unwrap();
        assert!(writer.delete_speaker(ids[2]).await.is_err());
        assert_eq!(
            scalar(&db, "SELECT count(*) FROM speaker_embeddings WHERE speaker_id NOT IN (SELECT id FROM speakers)").await,
            0
        );
        assert_eq!(turns(&db).await[2].1, None);
        let labels: Vec<String> = db
            .reader()
            .speakers()
            .await
            .unwrap()
            .iter()
            .map(crate::SpeakerRow::display_label)
            .collect();
        assert!(!labels.contains(&"Carol".to_owned()));
    }

    /// Testing P1-10 item 3, with real meeting rows (Prompt 11 creates them
    /// in the product; here a second keyed connection inserts two).
    #[tokio::test]
    async fn after_a_meeting_ends_it_has_no_voiceprints_and_its_labels_do_not_carry_over() {
        let dir = tempfile::tempdir().unwrap();
        let master = MasterKey::generate().expect("os rng");
        let key = |class| derive_key(&master, class, b"").expect("key class");
        let db = CaptureDb::open(
            dir.path(),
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
        .expect("open");
        {
            let conn = crate::open::connect(&dir.path().join("capture.db"), &key(KeyClass::Db))
                .expect("second connection");
            for (id, started, ended) in [(1, T0, Some(T0 + 60_000)), (2, T0 + 120_000, None)] {
                conn.execute(
                    "INSERT INTO meetings (id, started_at, ended_at, detection_reason)
                     VALUES (?1, ?2, ?3, 'test')",
                    rusqlite::params![id, started, ended],
                )
                .expect("meeting");
            }
        }
        let one = MeetingId::from(1);
        let two = MeetingId::from(2);
        let (first_scope, second_scope) = (0x0001_0001, 0x0001_0002);
        let in_meeting =
            |scope: i64, ordinal: u32, meeting: MeetingId, seed: f32| ChunkSpeakerWrite {
                speaker: SpeakerRef::Scoped { scope, ordinal },
                meeting: Some(meeting),
                ..scoped(ordinal, SpeakerSource::System, seed)
            };
        // Meeting 1: two chunks, two speakers.
        for (id, start) in [(1, T0 + 6_000), (2, T0 + 12_000)] {
            let chunk = stored_chunk(&db, id).await;
            store(
                &db,
                chunk,
                vec![
                    said(start, "first meeting a", Some(0)),
                    said(start + 1_000, "first meeting b", Some(1)),
                ],
                vec![in_meeting(first_scope, 1, one, 0.1), in_meeting(first_scope, 2, one, 0.2)],
            )
            .await;
        }
        let in_one = "SELECT count(*) FROM speaker_embeddings e JOIN speakers s
                      ON s.id = e.speaker_id WHERE s.meeting_id = 1";
        assert_eq!(scalar(&db, in_one).await, 4);
        // Meeting 1 ends (the tracker ends its scope).
        assert_eq!(db.writer().end_speaker_scope(first_scope).await.unwrap(), 4);
        assert_eq!(scalar(&db, in_one).await, 0, "meeting 1 has no voiceprints left");
        assert_eq!(scalar(&db, "SELECT count(*) FROM speaker_embeddings").await, 0);

        // Meeting 2: the same voices, a new scope: new rows, numbered from 1.
        let chunk = stored_chunk(&db, 3).await;
        store(
            &db,
            chunk,
            vec![said(T0 + 126_000, "second meeting", Some(0))],
            vec![in_meeting(second_scope, 1, two, 0.1)],
        )
        .await;
        let rows = db.reader().speakers().await.unwrap();
        let summary: Vec<(Option<i64>, String)> =
            rows.iter().map(|row| (row.meeting.map(i64::from), row.display_label())).collect();
        assert_eq!(
            summary,
            [
                (Some(1), "Speaker 1".to_owned()),
                (Some(1), "Speaker 2".to_owned()),
                (Some(2), "Speaker 1".to_owned()),
            ]
        );
        assert_ne!(rows[0].id, rows[2].id, "meeting 2's Speaker 1 is not meeting 1's");
        let turn_meetings: Vec<(String, Option<i64>)> = turns(&db).await;
        assert_eq!(turn_meetings.last().unwrap().1, Some(rows[2].id.as_raw()));
    }

    #[tokio::test]
    async fn speaker_names_are_scrubbed_before_they_are_stored() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let chunk = stored_chunk(&db, 1).await;
        store(
            &db,
            chunk,
            vec![said(T0 + 6_000, "hi", Some(0))],
            vec![scoped(1, SpeakerSource::System, 0.1)],
        )
        .await;
        let id = db.reader().speakers().await.unwrap()[0].id;
        let writer = db.writer();
        let key = concat!("sk-proj-", "FAKESECRETFAKESECRETFAKE");

        let stored = writer.rename_speaker(id, Some(format!("Bob {key}"))).await.unwrap();
        let stored = stored.expect("a name");
        assert!(!stored.contains("FAKESECRET"), "{stored}");
        assert!(stored.starts_with("Bob") && stored.contains("[REDACTED:"), "{stored}");

        // Markup is kept as plain text: the UI renders names as text, never HTML.
        let stored = writer.rename_speaker(id, Some("Bob <script>".into())).await.unwrap();
        assert_eq!(stored.as_deref(), Some("Bob <script>"));

        let long = "x".repeat(500);
        let stored = writer.rename_speaker(id, Some(long)).await.unwrap().unwrap();
        assert_eq!(stored.chars().count(), crate::SPEAKER_LABEL_MAX_CHARS);
        assert_eq!(writer.rename_speaker(id, Some("   ".into())).await.unwrap(), None);
        assert_eq!(writer.rename_speaker(id, None).await.unwrap(), None);
        assert!(writer.rename_speaker(id, Some("a\0b".into())).await.is_err());
        assert!(writer.rename_speaker(SpeakerId::from(9_999), Some("x".into())).await.is_err());

        let raw: Option<String> = db
            .reader()
            .read(|conn| {
                conn.query_row("SELECT label FROM speakers", [], |row| row.get(0))
                    .map_err(|_| DbError::Operation)
            })
            .await
            .unwrap();
        assert_eq!(raw, None);
    }
}

/// Voiceprints are read and written in `speaker_sql.rs` only: no other
/// source in the workspace (the API, MCP, export, CLI, daemon, app) has SQL
/// naming their table, so none can serialize or log one. Tests may.
#[test]
fn only_speaker_sql_touches_voiceprints() {
    fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = path.file_name().map(|name| name.to_string_lossy().into_owned());
            if path.is_dir() {
                if !matches!(name.as_deref(), Some("target" | "node_modules" | "tests")) {
                    sources(&path, out);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    fn names_the_table(text: &str) -> bool {
        let upper = text.to_ascii_uppercase();
        ["FROM", "INTO", "UPDATE", "JOIN", "TABLE"]
            .iter()
            .any(|verb| upper.contains(&format!("{verb} SPEAKER_EMBEDDINGS")))
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    sources(&root.join("crates"), &mut files);
    sources(&root.join("apps/desktop/src-tauri/src"), &mut files);
    assert!(files.len() > 100, "the workspace sources were found");
    let offenders: Vec<String> = files
        .iter()
        .filter(|path| {
            let name = path.file_name().map(|name| name.to_string_lossy().into_owned());
            let allowed = name.as_deref() == Some("speaker_sql.rs")
                || name.as_deref().is_some_and(|name| name.ends_with("tests.rs"));
            !allowed && std::fs::read_to_string(path).is_ok_and(|text| names_the_table(&text))
        })
        .map(|path| path.display().to_string())
        .collect();
    assert_eq!(offenders, Vec::<String>::new());
    assert!(names_the_table(
        &std::fs::read_to_string(root.join("crates/aftersight-db/src/speaker_sql.rs")).unwrap()
    ));
}

/// Meetings, consent acknowledgements, and what belongs to a meeting
/// (Prompt 11).
mod meetings {
    use aftersight_core::{AppId, MeetingId};

    use super::*;
    use crate::rows::{
        ChunkSpeakerWrite, FrameWrite, SpeakerRef, SpeakerSource, TextSource, SPEAKER_EMBEDDING_DIM,
    };
    use crate::{ConsentKind, MeetingReason, MeetingStart};

    fn start(at: i64, title: Option<&str>) -> MeetingStart {
        MeetingStart {
            app_bundle_id: Some("us.zoom.xos".to_owned()),
            title: title.map(str::to_owned),
            started_at: at,
            reason: MeetingReason::App,
            consent_ack_id: None,
        }
    }

    fn frame(app: AppId, segment: SegmentId, ts: i64) -> FrameWrite {
        FrameWrite {
            id: None,
            ts,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: None,
            url: None,
            media_path: None,
            phash: None,
            text_source: TextSource::None,
            redaction_count: 0,
            text: String::new(),
        }
    }

    #[tokio::test]
    async fn a_meeting_row_has_a_scrubbed_title_and_ends_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let writer = db.writer();
        let key = "sk-live-4f9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c";
        let title = ["Zoom Meeting with bob@example.com ", key].concat();
        let meeting = writer.start_meeting(start(T0, Some(&title))).await.unwrap();
        assert!(writer.end_meeting(meeting, T0 + 60_000).await.unwrap());
        assert!(!writer.end_meeting(meeting, T0 + 90_000).await.unwrap(), "ends once");
        let rows = db.reader().meetings(T0, T0 + HOUR).await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!((row.started_at, row.ended_at), (T0, Some(T0 + 60_000)));
        assert_eq!(row.reason, MeetingReason::App);
        let stored = row.title.as_deref().unwrap();
        assert!(stored.starts_with("Zoom Meeting with"), "{stored:?}");
        assert!(!stored.contains("bob@example.com") && !stored.contains(key), "{stored:?}");
        assert!(!format!("{row:?}").contains("Zoom"), "Debug prints no title");

        // Bad rows are refused before anything is written.
        let mut bad = start(T0, None);
        bad.app_bundle_id = Some("not a bundle; DROP TABLE".to_owned());
        assert!(writer.start_meeting(bad).await.is_err());
        let mut nul = start(T0, Some("a\0b"));
        nul.app_bundle_id = None;
        assert!(writer.start_meeting(nul).await.is_err());
        assert_eq!(scalar(&db, "SELECT count(*) FROM meetings").await, 1);
    }

    #[tokio::test]
    async fn the_meeting_notice_is_looked_up_by_kind_jurisdiction_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let writer = db.writer();
        let notice = ConsentKind::MeetingNotice;
        assert_eq!(writer.consent_ack(notice, "US-CA", 1, 0).await.unwrap(), None);
        writer.record_consent_ack(ConsentKind::AudioEnable, "US-CA", 1, T0).await.unwrap();
        writer.record_consent_ack(notice, "US-NY", 1, T0).await.unwrap();
        assert_eq!(
            writer.consent_ack(notice, "US-CA", 1, 0).await.unwrap(),
            None,
            "other kind/place"
        );
        let ack = writer.record_consent_ack(notice, "US-CA", 1, T0 + 1).await.unwrap();
        assert_eq!(writer.consent_ack(notice, "US-CA", 1, 0).await.unwrap(), Some(ack));
        assert_eq!(writer.consent_ack(notice, "US-CA", 2, 0).await.unwrap(), None, "old text");
        assert_eq!(writer.consent_ack(notice, "US-CA", 1, T0 + 2).await.unwrap(), None, "too old");
        assert!(writer.record_consent_ack(notice, "US-CA'; --", 1, T0).await.is_err());
        assert!(writer.record_consent_ack(notice, "US-CA", 0, T0).await.is_err());

        let meeting = writer.start_meeting(start(T0, None)).await.unwrap();
        writer.set_meeting_consent(meeting, ack).await.unwrap();
        let rows = db.reader().meetings(T0, T0 + 1).await.unwrap();
        assert_eq!(rows[0].consent_ack_id, Some(ack));
    }

    #[tokio::test]
    async fn chunks_link_to_their_meeting_and_frames_belong_by_time() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let writer = db.writer();
        let meeting = writer.start_meeting(start(T0 + 10_000, None)).await.unwrap();
        let device = writer.upsert_audio_device(HASH, "mic", T0).await.unwrap();
        let segment = writer.open_audio_segment_key(T0).await.unwrap().segment_id;
        for (id, at, linked) in [(1, T0, false), (2, T0 + 12_000, true), (3, T0 + 20_000, true)] {
            let mut row = chunk(id, device, segment, at);
            row.meeting_id = linked.then_some(meeting.as_raw());
            writer.try_insert_audio_chunk(row).unwrap().await.unwrap().unwrap();
        }
        let linked = "SELECT count(*) FROM audio_chunks WHERE meeting_id IS NOT NULL";
        assert_eq!(scalar(&db, linked).await, 2);

        // A crash leaves it open: the next start ends it at its last chunk.
        assert_eq!(writer.close_open_meetings().await.unwrap(), 1);
        let row = db.reader().meetings(T0, T0 + HOUR).await.unwrap().remove(0);
        assert_eq!(row.ended_at, Some(T0 + 25_000));

        // Frames inside [started_at, ended_at] belong to it; no column needed.
        let app = writer.upsert_app("us.zoom.xos", "Zoom").await.unwrap();
        let screen = writer.insert_segment(T0, None, Some("seg")).await.unwrap();
        let mut ids = Vec::new();
        for ts in [T0 + 5_000, T0 + 10_000, T0 + 18_000, T0 + 25_000, T0 + 40_000] {
            ids.push(
                writer.try_insert_frame(frame(app, screen, ts)).unwrap().await.unwrap().unwrap(),
            );
        }
        let frames = db.reader().meeting_frames(row.id, T0 + HOUR).await.unwrap();
        assert_eq!(frames, ids[1..4].to_vec());
        assert_eq!(db.reader().meeting_frames(MeetingId::from(99), T0).await.unwrap(), []);
    }

    /// Testing prompt 12, item 4.
    #[tokio::test]
    async fn dont_record_deletes_the_meetings_audio_text_and_search_rows_and_shreds_its_hour() {
        let dir = tempfile::tempdir().unwrap();
        let (db, db_key) = open_keyed(dir.path());
        let writer = db.writer();
        let meeting = writer.start_meeting(start(T0, Some("Standup"))).await.unwrap();
        let device = writer.upsert_audio_device(HASH, "mic", T0).await.unwrap();
        // Hour A holds only the meeting; hour B also holds speech after it.
        let hour_a = writer.open_audio_segment_key(T0).await.unwrap().segment_id;
        let hour_b = writer.open_audio_segment_key(T0 + HOUR).await.unwrap().segment_id;
        let rows = [
            (1, hour_a, T0, true),
            (2, hour_a, T0 + 6_000, true),
            (3, hour_b, T0 + HOUR, true),
            (4, hour_b, T0 + HOUR + 60_000, false),
        ];
        let mut ids = Vec::new();
        for (id, segment, at, linked) in rows {
            let mut row = chunk(id, device, segment, at);
            row.meeting_id = linked.then_some(meeting.as_raw());
            ids.push(writer.try_insert_audio_chunk(row).unwrap().await.unwrap().unwrap());
        }
        for (index, chunk) in ids.iter().enumerate() {
            let at = T0 + i64::try_from(index).unwrap() * 6_000;
            let text = if index < 3 { "the zebracanary budget" } else { "after the call" };
            let speaker = ChunkSpeakerWrite {
                speaker: SpeakerRef::Scoped {
                    scope: 7,
                    ordinal: u32::try_from(index + 1).unwrap(),
                },
                meeting: None,
                source: SpeakerSource::System,
                is_self: false,
                remembered: false,
                embedding: Some(vec![0.25; SPEAKER_EMBEDDING_DIM]),
            };
            writer
                .insert_transcript(ChunkTranscriptWrite {
                    chunk: *chunk,
                    engine: "whisper",
                    model_id: "whisper-small".into(),
                    segments: vec![TranscriptWrite { speaker: Some(0), ..segment(at, text) }],
                    speakers: vec![speaker],
                })
                .await
                .unwrap();
        }
        // An embedding text unit for each transcript (Prompt 16 writes these).
        let path = dir.path().join("capture.db");
        tokio::task::spawn_blocking(move || {
            let conn = crate::open::connect(&path, &db_key).expect("second connection");
            conn.execute(
                "INSERT INTO chunks (source, source_id, ts, text, token_count)
                 SELECT 'transcript', id, start_ts, text, 3 FROM transcripts",
                [],
            )
            .unwrap();
        })
        .await
        .unwrap();
        let canary = "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'zebracanary'";
        assert_eq!(scalar(&db, canary).await, 3);
        assert_eq!(scalar(&db, "SELECT count(*) FROM speaker_embeddings").await, 4);

        let forgotten = writer.forget_meeting(meeting, T0 + 2 * HOUR).await.unwrap();
        assert_eq!(
            forgotten,
            crate::MeetingForgotten {
                chunks: 3,
                transcripts: 3,
                segments_shredded: 1,
                ..Default::default()
            }
        );
        assert_eq!(scalar(&db, canary).await, 0, "no FTS row is left");
        assert_eq!(scalar(&db, "SELECT count(*) FROM audio_chunks").await, 1);
        assert_eq!(scalar(&db, "SELECT count(*) FROM transcripts").await, 1);
        assert_eq!(scalar(&db, "SELECT count(*) FROM diarization_turns").await, 1);
        assert_eq!(scalar(&db, "SELECT count(*) FROM chunks").await, 1);
        assert_eq!(scalar(&db, "SELECT count(*) FROM speaker_embeddings").await, 1);
        assert_eq!(scalar(&db, "SELECT count(*) FROM meetings").await, 0);
        assert_eq!(scalar(&db, "SELECT count(*) FROM media_deletions").await, 3);
        let shredded = "SELECT count(*) FROM audio_segments
                        WHERE shredded_at IS NOT NULL AND wrapped_key IS NULL";
        assert_eq!(scalar(&db, shredded).await, 1, "only the hour the meeting filled");
        let hits = "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'after'";
        assert_eq!(scalar(&db, hits).await, 1, "speech after the meeting is kept");
        assert!(writer.open_audio_chunk(ids[0]).await.is_err());
        assert!(writer.open_audio_chunk(ids[3]).await.is_ok());

        // A late chunk of the meeting has nothing to attach to.
        let mut late = chunk(9, device, hour_b, T0 + HOUR + 5_000);
        late.meeting_id = Some(meeting.as_raw());
        let refused = writer.try_insert_audio_chunk(late).unwrap().await.unwrap();
        assert!(refused.is_err(), "{refused:?}");
        // A new chunk in the shredded hour gets a fresh key.
        let fresh = writer.open_audio_segment_key(T0 + 30_000).await.unwrap().segment_id;
        assert_ne!(fresh, hour_a);
        assert!(writer.forget_meeting(meeting, T0).await.is_err(), "only once");
        let _ = hour_b;
    }
}
