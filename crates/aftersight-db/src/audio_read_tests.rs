//! Testing prompt 13, the storage half: 50 meetings and 5,000 transcript
//! segments; the listings, detail, search, speaker filter, and pagination
//! agree with brute-force SQL; hostile queries are refused or literal; a
//! forgotten meeting leaves no searchable or raw bytes.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use aftersight_core::{AudioChunkId, MeetingId, Metrics, SpeakerId, TestClock, TranscriptId};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::rows::{
    AudioChunkWrite, ChunkSpeakerWrite, ChunkTranscriptWrite, SpeakerRef, SpeakerSource,
    TranscriptWrite,
};
use crate::{
    CaptureDb, DbError, MeetingCursor, MeetingReason, MeetingStart, NopMediaCleanup,
    TranscriptCursor, TranscriptQuery, TurnCursor, WriterSecrets,
};

const HOUR: i64 = 3_600_000;
const T0: i64 = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;
const MEETINGS: i64 = 50;
const CHUNKS_PER_MEETING: i64 = 2;
const SEGMENTS_PER_CHUNK: i64 = 50;
const HASH: &str = "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
const CANARY: &str = "zq7meetingcanaryk3m9";

fn open(dir: &Path) -> CaptureDb {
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
        "0.2.0-audio-read",
        &TestClock::new(T0),
        Arc::new(Metrics::new()),
        2,
    )
    .expect("open")
}

fn meeting_start(index: i64) -> i64 {
    T0 + index * 30 * 60_000
}

/// Text of segment `i` of chunk `c` in meeting `m`. Every segment says
/// `common`; `m{m}` and `w{i % 7}` select subsets; `s{m}x{c}x{i}` is unique.
fn text(m: i64, c: i64, i: i64) -> String {
    let mut out = ["common m", &m.to_string(), " w", &(i % 7).to_string(), " s"].concat();
    out.push_str(&[m.to_string(), c.to_string(), i.to_string()].join("x"));
    if (m, c, i) == (3, 1, 7) {
        out.push(' ');
        out.push_str(CANARY);
    }
    out
}

/// Seeds the meetings; returns their ids in order.
async fn seed(db: &CaptureDb) -> Vec<MeetingId> {
    let writer = db.writer();
    let device = writer.upsert_audio_device(HASH, "mic", T0).await.expect("device");
    let mut ids = Vec::new();
    for m in 0..MEETINGS {
        let start = meeting_start(m);
        let meeting = writer
            .start_meeting(MeetingStart {
                app_bundle_id: Some("us.zoom.xos".to_owned()),
                title: Some(["Standup ", &m.to_string()].concat()),
                started_at: start,
                reason: MeetingReason::App,
                consent_ack_id: None,
            })
            .await
            .expect("meeting");
        for c in 0..CHUNKS_PER_MEETING {
            let chunk_start = start + c * 10_000;
            let segment =
                writer.open_audio_segment_key(chunk_start).await.expect("hour").segment_id;
            let id = m * CHUNKS_PER_MEETING + c + 1;
            let chunk = writer
                .try_insert_audio_chunk(AudioChunkWrite {
                    id: AudioChunkId::from_raw(id),
                    device_id: device,
                    segment_id: segment,
                    start_ts: chunk_start,
                    end_ts: chunk_start + 9_000,
                    media_path: ["audio/x/", &id.to_string(), ".asm"].concat(),
                    vad_speech_ms: 8_000,
                    meeting_id: Some(meeting.as_raw()),
                    vad_spans: Vec::new(),
                })
                .expect("queue")
                .await
                .expect("reply")
                .expect("chunk");
            let speakers = (1..=2)
                .map(|ordinal| ChunkSpeakerWrite {
                    speaker: SpeakerRef::Scoped { scope: 1_000 + m, ordinal },
                    meeting: Some(meeting),
                    source: SpeakerSource::Mic,
                    is_self: false,
                    remembered: false,
                    embedding: None,
                })
                .collect();
            let segments = (0..SEGMENTS_PER_CHUNK)
                .map(|i| TranscriptWrite {
                    start_ts: chunk_start + i * 150,
                    end_ts: chunk_start + i * 150 + 140,
                    text: text(m, c, i),
                    avg_logprob: None,
                    redaction_count: 0,
                    speaker: Some(usize::try_from(i % 2).expect("index")),
                    speaker_confidence: Some(1.0),
                })
                .collect();
            writer
                .insert_transcript(ChunkTranscriptWrite {
                    chunk,
                    engine: "whisper",
                    model_id: "whisper-small".into(),
                    segments,
                    speakers,
                })
                .await
                .expect("transcript");
        }
        writer.end_meeting(meeting, start + 20 * 60_000).await.expect("end");
        ids.push(meeting);
    }
    ids
}

/// Brute force: (id, `start_ts`, meeting, text, speaker) for every transcript.
async fn all_rows(db: &CaptureDb) -> Vec<(i64, i64, i64, String, i64)> {
    db.reader()
        .read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT t.id, t.start_ts, c.meeting_id, t.text, d.speaker_id
                     FROM transcripts t JOIN audio_chunks c ON c.id = t.chunk_id
                     JOIN diarization_turns d ON d.transcript_id = t.id",
                )
                .map_err(|_| DbError::Operation)?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
                })
                .map_err(|_| DbError::Operation)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
        })
        .await
        .expect("rows")
}

/// Every page of `query`, `limit` at a time; checks there is no duplicate.
async fn every_page(db: &CaptureDb, mut query: TranscriptQuery) -> Vec<(i64, f64)> {
    let mut out = Vec::new();
    loop {
        let page = db
            .reader()
            .transcripts(TranscriptQuery { cursor: query.cursor, ..query.clone_shape() })
            .await
            .expect("page");
        assert!(i64::try_from(page.hits.len()).unwrap() <= query.limit);
        out.extend(page.hits.iter().map(|hit| (hit.id.as_raw(), hit.rank)));
        match page.next {
            Some(next) => query.cursor = Some(next),
            None => break,
        }
    }
    let unique: BTreeSet<i64> = out.iter().map(|(id, _)| *id).collect();
    assert_eq!(unique.len(), out.len(), "a hit appeared on two pages");
    out
}

impl TranscriptQuery {
    fn clone_shape(&self) -> Self {
        Self {
            q: self.q.clone(),
            from: self.from,
            to: self.to,
            speaker: self.speaker,
            limit: self.limit,
            cursor: None,
            timeout: self.timeout,
        }
    }
}

fn query(q: &str, limit: i64) -> TranscriptQuery {
    TranscriptQuery { limit, ..TranscriptQuery::new(q) }
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn fifty_meetings_and_five_thousand_segments_match_brute_force() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let meetings = seed(&db).await;
    let rows = all_rows(&db).await;
    assert_eq!(
        i64::try_from(rows.len()).unwrap(),
        MEETINGS * CHUNKS_PER_MEETING * SEGMENTS_PER_CHUNK
    );

    // Search: the hit set is exactly the brute-force set, in rank order.
    for (q, want) in [
        ("m7", rows.iter().filter(|r| r.3.split(' ').any(|w| w == "m7")).count()),
        ("common", rows.len()),
        ("w3", rows.iter().filter(|r| r.3.split(' ').any(|w| w == "w3")).count()),
        ("\"common m12\"", rows.iter().filter(|r| r.3.starts_with("common m12 ")).count()),
        ("s4x1x9", 1),
        ("nothinghere", 0),
    ] {
        let hits = every_page(&db, query(q, 37)).await;
        assert_eq!(hits.len(), want, "{q}");
        assert!(hits.windows(2).all(|pair| pair[0].1 <= pair[1].1), "{q}: rank order");
    }
    let m7: BTreeSet<i64> =
        rows.iter().filter(|r| r.2 == meetings[7].as_raw()).map(|r| r.0).collect();
    let found: BTreeSet<i64> =
        every_page(&db, query("m7", 200)).await.into_iter().map(|h| h.0).collect();
    assert_eq!(found, m7);

    // Time window and speaker filter on a match.
    let (from, to) = (meeting_start(10), meeting_start(20));
    let mut windowed = query("common", 50);
    windowed.from = Some(from);
    windowed.to = Some(to);
    let speaker = SpeakerId::from(rows.iter().find(|r| r.2 == meetings[12].as_raw()).unwrap().4);
    windowed.speaker = Some(speaker);
    let want: BTreeSet<i64> = rows
        .iter()
        .filter(|r| r.1 >= from && r.1 <= to && r.4 == speaker.as_raw())
        .map(|r| r.0)
        .collect();
    let got: BTreeSet<i64> = every_page(&db, windowed).await.into_iter().map(|h| h.0).collect();
    assert_eq!(got, want);
    assert_eq!(got.len(), 50, "one speaker of one meeting in the window");

    // Timeline: newest first, exactly the brute-force order, across pages.
    let mut timeline = query("", 113);
    timeline.from = Some(meeting_start(40));
    let mut want: Vec<(i64, i64)> =
        rows.iter().filter(|r| r.1 >= meeting_start(40)).map(|r| (r.1, r.0)).collect();
    want.sort_by(|a, b| b.cmp(a));
    let got: Vec<i64> = every_page(&db, timeline).await.into_iter().map(|h| h.0).collect();
    assert_eq!(got, want.iter().map(|w| w.1).collect::<Vec<_>>());

    // Meetings: newest first, paged by 7, windowed.
    let mut listed = Vec::new();
    let mut cursor: Option<MeetingCursor> = None;
    loop {
        let page = db
            .reader()
            .meetings_page(Some(meeting_start(5)), Some(meeting_start(30)), 7, cursor)
            .await
            .expect("meetings");
        for summary in &page.meetings {
            assert_eq!(
                i64::try_from(summary.transcripts).unwrap(),
                CHUNKS_PER_MEETING * SEGMENTS_PER_CHUNK
            );
        }
        listed.extend(page.meetings.iter().map(|m| m.meeting.id));
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    // Meeting 4 ended at start(4) + 20 min, before start(5): outside.
    let want: Vec<MeetingId> = meetings[5..=30].iter().rev().copied().collect();
    assert_eq!(listed, want);

    // Detail: every turn of meeting 9, in time order, paged by 30, labelled.
    let mut turns = Vec::new();
    let mut cursor: Option<TurnCursor> = None;
    loop {
        let detail = db
            .reader()
            .meeting_detail(meetings[9], 30, cursor)
            .await
            .expect("detail")
            .expect("meeting 9");
        assert_eq!(detail.meeting.id, meetings[9]);
        assert_eq!(detail.meeting.title.as_deref(), Some("Standup 9"));
        turns.extend(detail.turns);
        match detail.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let mut want: Vec<(i64, i64)> =
        rows.iter().filter(|r| r.2 == meetings[9].as_raw()).map(|r| (r.1, r.0)).collect();
    want.sort_unstable();
    assert_eq!(
        turns.iter().map(|t| t.id.as_raw()).collect::<Vec<_>>(),
        want.iter().map(|w| w.1).collect::<Vec<_>>()
    );
    let labels: BTreeSet<String> =
        turns.iter().map(|t| t.speaker.as_ref().expect("speaker").label.clone()).collect();
    assert_eq!(labels, BTreeSet::from(["Speaker 1".to_owned(), "Speaker 2".to_owned()]));
    assert!(turns.iter().all(|t| t.text.starts_with("common m9 ")));

    // A rename shows in detail and search.
    let first = turns[0].speaker.as_ref().unwrap().id;
    db.writer().rename_speaker(first, Some("Priya".to_owned())).await.expect("rename");
    let detail = db.reader().meeting_detail(meetings[9], 1, None).await.unwrap().unwrap();
    assert_eq!(detail.turns[0].speaker.as_ref().unwrap().label, "Priya");
    let hit = db.reader().transcripts(query("s9x0x0", 5)).await.unwrap();
    assert_eq!(hit.hits[0].speaker.as_ref().unwrap().label, "Priya");
    assert_eq!(hit.hits[0].meeting, Some(meetings[9]));

    // Unknown meeting, chunk lookup.
    assert!(db
        .reader()
        .meeting_detail(MeetingId::from(999_999), 10, None)
        .await
        .unwrap()
        .is_none());
    let chunk = db.reader().audio_chunk(AudioChunkId::from_raw(3)).await.unwrap().expect("chunk 3");
    assert_eq!(
        (chunk.meeting, chunk.source, chunk.playable),
        (Some(meetings[1]), SpeakerSource::Mic, true)
    );
    assert!(db.reader().audio_chunk(AudioChunkId::from_raw(9_999)).await.unwrap().is_none());
}

#[tokio::test]
async fn bad_pages_and_hostile_queries_are_refused_or_literal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    seed_one(&db).await;
    for query in
        ["NEAR(a b)", "text:foo", "\"unterminated", "*", "a OR b", "😀", "مرحبا", "common) OR (1"]
    {
        let result = db.reader().transcripts(TranscriptQuery::new(query)).await;
        assert!(result.is_ok(), "{query} returned {result:?}");
    }
    assert!(db.reader().transcripts(TranscriptQuery::new("*")).await.unwrap().hits.is_empty());
    assert_eq!(
        db.reader().transcripts(TranscriptQuery::new("a\0b")).await.unwrap_err(),
        DbError::Invalid
    );
    assert_eq!(
        db.reader().transcripts(TranscriptQuery::new("!".repeat(10 * 1024))).await.unwrap_err(),
        DbError::Invalid
    );
    for limit in [0, -1, 201] {
        assert_eq!(
            db.reader().transcripts(query("common", limit)).await.unwrap_err(),
            DbError::Invalid
        );
        assert_eq!(
            db.reader().meetings_page(None, None, limit, None).await.unwrap_err(),
            DbError::Invalid
        );
    }
    let mut backwards = query("common", 5);
    backwards.from = Some(10);
    backwards.to = Some(5);
    assert_eq!(db.reader().transcripts(backwards).await.unwrap_err(), DbError::Invalid);
    // A cursor of the other kind.
    let mut wrong = query("common", 5);
    wrong.cursor = Some(TranscriptCursor::Time { ts: 1, id: TranscriptId::from(1) });
    assert_eq!(db.reader().transcripts(wrong).await.unwrap_err(), DbError::Invalid);
    let mut nan = query("common", 5);
    nan.cursor = Some(TranscriptCursor::Rank { rank: f64::NAN, id: TranscriptId::from(1) });
    assert_eq!(db.reader().transcripts(nan).await.unwrap_err(), DbError::Invalid);
}

async fn seed_one(db: &CaptureDb) -> MeetingId {
    let writer = db.writer();
    let device = writer.upsert_audio_device(HASH, "mic", T0).await.expect("device");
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
    let chunk = writer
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
    db.writer()
        .insert_transcript(ChunkTranscriptWrite {
            chunk,
            engine: "whisper",
            model_id: "whisper-small".into(),
            segments: vec![TranscriptWrite {
                start_ts: T0,
                end_ts: T0 + 900,
                text: ["common a b ", CANARY].concat(),
                avg_logprob: None,
                redaction_count: 0,
                speaker: None,
                speaker_confidence: None,
            }],
            speakers: Vec::new(),
        })
        .await
        .expect("transcript");
    meeting
}

fn file_has(path: &Path, needle: &[u8]) -> bool {
    std::fs::read(path)
        .is_ok_and(|bytes| bytes.windows(needle.len()).any(|window| window == needle))
}

/// Testing prompt 13, item 7: a forgotten meeting leaves no row, search hit,
/// or (after the checkpoint the forget runs) raw bytes in the files.
#[tokio::test]
async fn a_forgotten_meeting_leaves_no_rows_hits_or_raw_bytes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let meeting = seed_one(&db).await;
    assert_eq!(db.reader().transcripts(TranscriptQuery::new(CANARY)).await.unwrap().hits.len(), 1);
    let forgotten = db.writer().forget_meeting(meeting, T0 + HOUR).await.expect("forget");
    assert_eq!((forgotten.chunks, forgotten.transcripts), (1, 1));
    assert!(db.reader().transcripts(TranscriptQuery::new(CANARY)).await.unwrap().hits.is_empty());
    assert!(db.reader().meeting_detail(meeting, 10, None).await.unwrap().is_none());
    assert!(db.reader().meetings_page(None, None, 10, None).await.unwrap().meetings.is_empty());
    assert!(db.reader().audio_chunk(AudioChunkId::from_raw(1)).await.unwrap().is_none());
    let wal = dir.path().join("capture.db-wal");
    assert_eq!(std::fs::metadata(&wal).map_or(0, |m| m.len()), 0, "the forget checkpoints");
    for name in ["capture.db", "capture.db-wal"] {
        assert!(!file_has(&dir.path().join(name), CANARY.as_bytes()), "{name}");
    }
}

/// Testing prompt 13, item 4: tokens stored by a Phase 0 database keep
/// exactly their scope through the Phase 1 migrations. (What a stored scope
/// permits is `aftersight_api::Grant`, tested there.)
#[test]
fn phase_0_tokens_keep_their_scope_through_the_phase_1_migrations() {
    use crate::migrate::{migrate, MIGRATIONS};

    let mut conn = rusqlite::Connection::open_in_memory().expect("memory");
    crate::vec_ext::register(&conn).expect("vec0");
    // 0001-0003 are the Phase 0 schema.
    migrate(&mut conn, &MIGRATIONS[..3], "0.1.0", T0).expect("phase 0");
    let phase0 =
        [("desktop", "admin"), ("cli-session-read", "read"), ("mcp", "read"), ("ops", "control")];
    for (name, scope) in phase0 {
        conn.execute(
            "INSERT INTO api_tokens (name, scope, hmac_hash, created_at) VALUES (?1, ?2, x'00', ?3)",
            rusqlite::params![name, scope, T0],
        )
        .expect("token");
    }
    migrate(&mut conn, MIGRATIONS, "0.2.0", T0 + 1).expect("phase 1");
    assert!(MIGRATIONS.len() > 3, "Phase 1 migrations ran");
    let mut statement =
        conn.prepare("SELECT name, scope FROM api_tokens ORDER BY id").expect("prepare");
    let after: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    let before: Vec<(String, String)> =
        phase0.iter().map(|(name, scope)| ((*name).to_owned(), (*scope).to_owned())).collect();
    assert_eq!(after, before);
}

fn plain_has(dir: &Path, needle: &str) -> (bool, bool) {
    (
        file_has(&dir.join("plain.db"), needle.as_bytes()),
        file_has(&dir.join("plain.db-wal"), needle.as_bytes()),
    )
}

/// Testing prompt 13, item 7, with teeth: `capture.db` is encrypted, so a
/// raw grep of it passes whatever is left inside. This runs the production
/// forget, index purge, and checkpoint on an unencrypted database with the
/// same schema and pragmas, where a raw grep does see what is left.
#[test]
fn forget_leaves_no_canary_bytes_in_an_unencrypted_copy_of_the_schema() {
    use crate::lifecycle::checkpoint;
    use crate::meeting_sql::{forget_meeting, purge_transcript_index};
    use crate::migrate::{migrate, MIGRATIONS};

    let dir = tempfile::tempdir().expect("tempdir");
    let mut conn = rusqlite::Connection::open(dir.path().join("plain.db")).expect("open");
    crate::vec_ext::register(&conn).expect("vec0");
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA secure_delete = ON; PRAGMA foreign_keys = ON;",
    )
    .expect("pragmas");
    migrate(&mut conn, MIGRATIONS, "0.2.0", T0).expect("schema");
    conn.execute_batch(&[
        "INSERT INTO audio_devices (id, kind, uid_hash, display_name, last_seen) VALUES (1, 'mic', '",
        HASH,
        "', 'Mic', 0);
         INSERT INTO audio_segments (id, started_at) VALUES (1, 0), (2, 0);
         INSERT INTO meetings (id, started_at, detection_reason) VALUES (1, 0, 'app'), (2, 0, 'app');
         INSERT INTO audio_chunks (id, device_id, segment_id, start_ts, end_ts, media_path, codec, vad_speech_ms, meeting_id)
           VALUES (1, 1, 1, 0, 9, 'audio/1.asm', 'opus', 9, 1), (2, 1, 2, 0, 9, 'audio/2.asm', 'opus', 9, 2);",
    ]
    .concat())
    .expect("seed");
    // One transaction per segment, so the index has many segments, as it
    // does after weeks of transcription.
    for i in 0..300_i64 {
        // Three early rows: they sit in old, merged index segments.
        let (chunk, text) = if i < 3 {
            (1, ["said ", CANARY, " in the forgotten meeting ", &i.to_string()].concat())
        } else {
            (2, ["keeper words ", &i.to_string()].concat())
        };
        conn.execute(
            "INSERT INTO transcripts (id, chunk_id, start_ts, end_ts, text, engine, model_id, redaction_count)
             VALUES (?1, ?2, ?3, ?3, ?4, 'whisper', 'whisper-small', 0)",
            rusqlite::params![i + 1, chunk, i, text],
        )
        .expect("transcript");
        conn.execute(
            "INSERT INTO transcript_fts (rowid, text) VALUES (?1, ?2)",
            rusqlite::params![i + 1, text],
        )
        .expect("fts");
    }
    checkpoint(&conn).expect("checkpoint");
    assert_eq!(plain_has(dir.path(), CANARY), (true, false), "the canary is stored first");
    let in_index = |conn: &rusqlite::Connection| -> i64 {
        conn.query_row(
            "SELECT count(*) FROM transcript_fts_data WHERE instr(block, ?1) > 0",
            [CANARY.as_bytes()],
            |row| row.get(0),
        )
        .expect("index blocks")
    };
    assert_eq!(in_index(&conn), 1, "the index holds the canary");

    let forgotten = forget_meeting(&conn, MeetingId::from(1), T0).expect("forget");
    assert_eq!((forgotten.chunks, forgotten.transcripts), (1, 3));
    checkpoint(&conn).expect("checkpoint");
    // An FTS5 delete is only a tombstone: the old segment keeps the word.
    // This is what the purge is for, and shows the grep can see it.
    assert!(in_index(&conn) > 0, "a delete alone dropped the index entry");
    assert_eq!(plain_has(dir.path(), CANARY), (true, false));
    purge_transcript_index(&conn).expect("purge");
    checkpoint(&conn).expect("checkpoint");
    assert_eq!(in_index(&conn), 0);
    assert_eq!(plain_has(dir.path(), CANARY), (false, false), "canary bytes remain");
    let kept: i64 = conn
        .query_row(
            "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'keeper'",
            [],
            |row| row.get(0),
        )
        .expect("search");
    assert_eq!(kept, 297, "the other meeting is still searchable");
    let gone: i64 = conn
        .query_row(
            "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH ?1",
            [CANARY],
            |row| row.get(0),
        )
        .expect("search");
    assert_eq!(gone, 0);
}
