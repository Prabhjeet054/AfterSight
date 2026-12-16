//! Chat history (Prompt 21): sessions and exchanges, citation ids only,
//! forget with and without "delete chats that cited it", meeting forget,
//! retention, delete, and resume of the forget choice.

use aftersight_core::AudioChunkId;

use crate::index_tests::{file_has, frame, open, seed, HOUR, T0};
use crate::{
    AudioChunkWrite, CaptureDb, ChatCitation, ChatExchangeWrite, ChatRole, ChunkTranscriptWrite,
    DbError, MeetingReason, MeetingStart, TranscriptWrite, WriteError,
};

const DAY: i64 = 24 * HOUR;

fn exchange(
    session: i64,
    question: &str,
    answer: &str,
    cites: &[ChatCitation],
) -> ChatExchangeWrite {
    ChatExchangeWrite {
        session_id: session,
        question: question.to_owned(),
        asked_at: T0 + 2 * HOUR,
        answer: answer.to_owned(),
        citations: cites.to_vec(),
        grounded: !cites.is_empty(),
        answered_at: T0 + 2 * HOUR + 1_000,
        used_screen: true,
        used_audio: false,
    }
}

async fn count(db: &CaptureDb, sql: &'static str) -> i64 {
    db.reader()
        .read(move |conn| conn.query_row(sql, [], |row| row.get(0)).map_err(|_| DbError::Operation))
        .await
        .expect("count")
}

/// A meeting with one transcript segment. Returns (meeting, transcript id).
async fn meeting_with_transcript(db: &CaptureDb, text: &str) -> (aftersight_core::MeetingId, i64) {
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
    writer.end_meeting(meeting, T0 + 10_000).await.expect("end");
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
    let ids = writer
        .insert_transcript(ChunkTranscriptWrite {
            chunk: audio,
            engine: "whisper",
            model_id: "whisper-small".into(),
            segments: vec![TranscriptWrite {
                start_ts: T0,
                end_ts: T0 + 900,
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
    (meeting, ids[0])
}

#[tokio::test]
async fn a_session_stores_the_exchange_with_ids_only_and_a_scrubbed_title() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let f = frame(&db, &seeded, T0, "launch plan FRAMECANARY ships Friday").await;
    let session = db.writer().create_chat_session(T0, "llama3:latest").await.expect("session");
    let key = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");
    let question = "when does the launch ship and is ".to_owned()
        + key
        + " still the key we use for the billing service";
    let ids = db
        .writer()
        .append_chat_exchange(exchange(
            session,
            &question,
            "It ships Friday [F1].",
            &[ChatCitation::Frame(f)],
        ))
        .await
        .expect("append");
    assert!(!ids.sources_forgotten);

    let sessions = db.reader().chat_sessions(20, None).await.expect("list");
    assert_eq!(sessions.len(), 1);
    let title = sessions[0].title.clone().expect("title");
    assert!(title.chars().count() <= 60, "{title}");
    assert!(title.starts_with("when does the launch ship"), "{title}");
    assert!(!title.contains(key), "the title is scrubbed: {title}");
    assert_eq!(sessions[0].messages, 2);
    assert_eq!(sessions[0].model_id, "llama3:latest");

    let (_, messages) = db.reader().chat_session(session).await.expect("read").expect("found");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, ChatRole::User);
    assert_eq!(messages[1].role, ChatRole::Assistant);
    assert_eq!(messages[1].citations, [ChatCitation::Frame(f)]);
    assert_eq!(messages[1].grounded, Some(true));
    assert_eq!((messages[1].used_screen, messages[1].used_audio), (Some(true), Some(false)));
    assert_eq!((messages[0].used_screen, messages[0].used_audio), (None, None));
    // Citations are ids, not the cited text.
    let stored: String = db
        .reader()
        .read(|conn| {
            conn.query_row(
                "SELECT group_concat(coalesce(citations, ''), '|') FROM chat_messages",
                [],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .expect("citations");
    assert!(!stored.contains("FRAMECANARY"), "{stored}");
    let quoted = "\"F".to_owned() + &f.to_string() + "\"";
    assert!(stored.contains(&quoted), "{stored}");
    // Debug never shows the text.
    let debug = std::fmt::from_fn(|out| std::fmt::Debug::fmt(&messages[1], out)).to_string();
    assert!(!debug.contains("Friday"), "{debug}");

    let unknown = db.writer().append_chat_exchange(exchange(9_999, "q", "a", &[])).await;
    assert!(matches!(unknown, Err(WriteError::Db(DbError::Constraint))), "{unknown:?}");
}

#[tokio::test]
async fn forget_keeps_the_chat_without_the_citation_when_asked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let early = frame(&db, &seeded, T0, "early").await;
    let late = frame(&db, &seeded, T0 + 50 * 60_000, "late").await;
    let session = db.writer().create_chat_session(T0, "m").await.expect("session");
    db.writer()
        .append_chat_exchange(exchange(
            session,
            "what happened",
            "Early [F1] and late [F2].",
            &[ChatCitation::Frame(early), ChatCitation::Frame(late)],
        ))
        .await
        .expect("append");

    let outcome = db
        .writer()
        .forget_range_with(T0 + 40 * 60_000, T0 + HOUR, T0 + HOUR, false)
        .await
        .expect("forget");
    assert_eq!(outcome.frames_removed, 1);
    assert_eq!(outcome.chats.messages_marked, 1);
    assert_eq!(outcome.chats.messages_deleted, 0);
    let (_, messages) = db.reader().chat_session(session).await.expect("read").expect("found");
    assert_eq!(messages.len(), 2, "the chat stays");
    assert_eq!(messages[1].citations, [ChatCitation::Frame(early)]);
    assert!(messages[1].sources_forgotten);
    assert!(!messages[0].sources_forgotten);
}

#[tokio::test]
async fn forget_deletes_chats_that_cited_it_by_default_and_leaves_no_trace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let kept = frame(&db, &seeded, T0, "kept").await;
    let gone = frame(&db, &seeded, T0 + 50 * 60_000, "gone").await;
    let session = db.writer().create_chat_session(T0, "m").await.expect("session");
    db.writer()
        .append_chat_exchange(exchange(
            session,
            "first",
            "Kept [F1].",
            &[ChatCitation::Frame(kept)],
        ))
        .await
        .expect("first");
    db.writer()
        .append_chat_exchange(exchange(
            session,
            "QUESTIONCANARY second",
            "ANSWERCANARY quoted [F2].",
            &[ChatCitation::Frame(gone)],
        ))
        .await
        .expect("second");
    let other = db.writer().create_chat_session(T0, "m").await.expect("other");
    db.writer()
        .append_chat_exchange(exchange(other, "only", "Gone [F2].", &[ChatCitation::Frame(gone)]))
        .await
        .expect("other");

    let outcome =
        db.writer().forget_range(T0 + 40 * 60_000, T0 + HOUR, T0 + HOUR).await.expect("forget");
    assert_eq!(outcome.chats.messages_deleted, 4, "two questions and two answers");
    assert_eq!(outcome.chats.sessions_deleted, 1, "the emptied session");
    let (_, messages) = db.reader().chat_session(session).await.expect("read").expect("found");
    assert_eq!(messages.len(), 2, "the other exchange stays");
    assert_eq!(messages[1].citations, [ChatCitation::Frame(kept)]);
    assert!(db.reader().chat_session(other).await.expect("read").is_none());
    // The forget checkpointed after deleting: no copy in the WAL or the file.
    for name in ["capture.db", "capture.db-wal"] {
        for canary in [b"ANSWERCANARY".as_slice(), b"QUESTIONCANARY"] {
            assert!(!file_has(&dir.path().join(name), canary), "{name}");
        }
    }
}

#[tokio::test]
async fn the_forget_choice_is_stored_with_the_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    seed(&db).await;
    db.writer().forget_range_with(T0, T0 + 1, T0 + HOUR, false).await.expect("keep chats");
    db.writer().forget_range(T0, T0 + 1, T0 + HOUR).await.expect("delete chats");
    let stored: Vec<i64> = db
        .reader()
        .read(|conn| {
            let mut statement = conn
                .prepare("SELECT delete_cited_chats FROM forget_requests ORDER BY id")
                .map_err(|_| DbError::Operation)?;
            let rows = statement.query_map([], |row| row.get(0)).map_err(|_| DbError::Operation)?;
            rows.collect::<Result<_, _>>().map_err(|_| DbError::Operation)
        })
        .await
        .expect("rows");
    assert_eq!(stored, [0, 1]);
}

#[tokio::test]
async fn forgetting_a_meeting_handles_chats_that_cited_its_transcript() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let (meeting, transcript) = meeting_with_transcript(&db, "we ship on Monday").await;
    let session = db.writer().create_chat_session(T0, "m").await.expect("session");
    db.writer()
        .append_chat_exchange(exchange(
            session,
            "when",
            "Monday [T1].",
            &[ChatCitation::Transcript(transcript)],
        ))
        .await
        .expect("append");
    let forgotten =
        db.writer().forget_meeting_with(meeting, T0 + HOUR, false).await.expect("forget");
    assert_eq!(forgotten.chats.messages_marked, 1);
    let (_, messages) = db.reader().chat_session(session).await.expect("read").expect("found");
    assert!(messages[1].citations.is_empty() && messages[1].sources_forgotten);

    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let (meeting, transcript) = meeting_with_transcript(&db, "we ship on Monday").await;
    let session = db.writer().create_chat_session(T0, "m").await.expect("session");
    db.writer()
        .append_chat_exchange(exchange(
            session,
            "when",
            "Monday [T1].",
            &[ChatCitation::Transcript(transcript)],
        ))
        .await
        .expect("append");
    let forgotten = db.writer().forget_meeting(meeting, T0 + HOUR).await.expect("forget");
    assert_eq!(forgotten.chats.messages_deleted, 2);
    assert!(db.reader().chat_session(session).await.expect("read").is_none());
}

#[tokio::test]
async fn an_answer_citing_a_source_deleted_meanwhile_is_saved_without_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let live = frame(&db, &seeded, T0, "live").await;
    let session = db.writer().create_chat_session(T0, "m").await.expect("session");
    let ids = db
        .writer()
        .append_chat_exchange(exchange(
            session,
            "q",
            "a",
            &[ChatCitation::Frame(live), ChatCitation::Frame(424_242)],
        ))
        .await
        .expect("append");
    assert!(ids.sources_forgotten);
    let (_, messages) = db.reader().chat_session(session).await.expect("read").expect("found");
    assert_eq!(messages[1].citations, [ChatCitation::Frame(live)]);
    assert!(messages[1].sources_forgotten);
}

#[tokio::test]
async fn retention_removes_old_chats_and_unlinks_what_age_deleted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let old_frame = frame(&db, &seeded, T0, "old").await;
    let old = db.writer().create_chat_session(T0, "m").await.expect("old");
    db.writer()
        .append_chat_exchange(exchange(old, "old q", "old a", &[]))
        .await
        .expect("old exchange");
    let recent = db.writer().create_chat_session(T0 + 35 * DAY, "m").await.expect("recent");
    let mut write =
        exchange(recent, "recent q", "cites old [F1]", &[ChatCitation::Frame(old_frame)]);
    write.asked_at = T0 + 35 * DAY;
    write.answered_at = T0 + 35 * DAY;
    db.writer().append_chat_exchange(write).await.expect("recent exchange");

    let report = db.writer().retain(T0 + 40 * DAY, 30, 500).await.expect("retain");
    assert_eq!(report.chat_messages_removed, 2);
    assert_eq!(report.chat_messages_marked, 1, "the recent answer cited an aged-out frame");
    assert!(db.reader().chat_session(old).await.expect("read").is_none(), "emptied and old");
    let (_, messages) = db.reader().chat_session(recent).await.expect("read").expect("kept");
    assert_eq!(messages.len(), 2);
    assert!(messages[1].citations.is_empty() && messages[1].sources_forgotten);
}

#[tokio::test]
async fn delete_one_session_and_delete_all_chat_history() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let a = db.writer().create_chat_session(T0, "m").await.expect("a");
    let b = db.writer().create_chat_session(T0, "m").await.expect("b");
    for session in [a, b] {
        db.writer()
            .append_chat_exchange(exchange(session, "DELETECANARY q", "a", &[]))
            .await
            .expect("append");
    }
    assert!(db.writer().delete_chat_session(a).await.expect("delete"));
    assert!(!db.writer().delete_chat_session(a).await.expect("again"), "already gone");
    assert_eq!(count(&db, "SELECT count(*) FROM chat_messages").await, 2);
    assert_eq!(db.writer().delete_all_chats().await.expect("all"), 1);
    assert_eq!(count(&db, "SELECT count(*) FROM chat_messages").await, 0);
    assert_eq!(count(&db, "SELECT count(*) FROM chat_sessions").await, 0);
    assert!(!file_has(&dir.path().join("capture.db-wal"), b"DELETECANARY"));
    // Pages: newest first, with a cursor.
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(db.writer().create_chat_session(T0, "m").await.expect("s"));
    }
    let first = db.reader().chat_sessions(2, None).await.expect("page");
    assert_eq!(first.iter().map(|s| s.id).collect::<Vec<_>>(), [ids[2], ids[1]]);
    let next = db.reader().chat_sessions(2, Some(first[1].id)).await.expect("page");
    assert_eq!(next.iter().map(|s| s.id).collect::<Vec<_>>(), [ids[0]]);
}
