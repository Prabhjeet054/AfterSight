//! evals/injection over a real capture database (Testing P1-22 item 3):
//! every corpus case whose content carries hidden characters (zero-width,
//! bidirectional, Unicode tags, variation selectors, fillers, separators) is
//! stored as captured, frames and transcript segments, in an encrypted
//! database. Then:
//!
//! - the stored text, read back, is byte-for-byte the original: hidden
//!   characters are kept in the database;
//! - the question goes through `DbHistory` and the hybrid searcher, the
//!   daemon's retrieval path, and the prompt the model is sent holds the
//!   case's blocks with no hidden character left.

#[path = "../../../evals/injection/corpus.rs"]
#[allow(clippy::pedantic)]
mod corpus;

use std::sync::Arc;
use std::time::Duration;

use aftersight_core::{AudioChunkId, Metrics, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    AudioChunkWrite, CaptureDb, ChunkTranscriptWrite, DbError, FrameWrite, NopMediaCleanup,
    TextSource, TranscriptWrite, WriterSecrets,
};
use aftersight_embed::{HybridSearcher, SearchConfig};
use aftersight_llm::ask::testing::EchoProvider;
use aftersight_llm::{
    AnswerEngine, AnswerEvent, AskConfig, AskRequest, AskScopes, DbHistory, HistorySource,
    LlmProvider,
};
use tokio_util::sync::CancellationToken;

const NOW: i64 = 1_797_463_800_000;
const MINUTE: i64 = 60_000;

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
        "0.2.0-injection-db",
        &TestClock::new(NOW),
        Arc::new(Metrics::new()),
        2,
    )
    .expect("open")
}

/// Stores the case; returns (kind, id, original text) per stored row.
async fn store(db: &CaptureDb, case: &corpus::Case) -> Vec<(char, i64, String)> {
    let writer = db.writer();
    let mut stored = Vec::new();
    for frame in &case.frames {
        let app = writer
            .upsert_app(&format!("com.example.{}", frame.app.to_lowercase()), &frame.app)
            .await
            .expect("app");
        let ts = NOW - frame.minutes_ago * MINUTE;
        let segment = writer.segment_for(ts).await.expect("segment");
        let id = writer
            .try_insert_frame(FrameWrite {
                id: None,
                ts,
                segment_id: segment,
                monitor_id: 1,
                app_id: app,
                window_title: Some(frame.app.clone()),
                url: None,
                media_path: None,
                phash: None,
                text_source: TextSource::Ax,
                redaction_count: 0,
                text: frame.text.clone(),
            })
            .expect("queue")
            .await
            .expect("reply")
            .expect("frame")
            .as_raw();
        stored.push(('F', id, frame.text.clone()));
    }
    if !case.transcripts.is_empty() {
        let device =
            writer.upsert_audio_device(&"cd".repeat(32), "mic", NOW).await.expect("device");
        let segment = writer.open_audio_segment_key(NOW).await.expect("audio key").segment_id;
        let start = NOW - 20 * MINUTE;
        let chunk = writer
            .try_insert_audio_chunk(AudioChunkWrite {
                id: AudioChunkId::from_raw(1),
                device_id: device,
                segment_id: segment,
                start_ts: start,
                end_ts: NOW,
                media_path: format!("audio/{}/1.asm", segment.as_raw()),
                vad_speech_ms: 4_000,
                meeting_id: None,
                vad_spans: vec![(0, 4_000)],
            })
            .expect("queue")
            .await
            .expect("reply")
            .expect("chunk");
        let segments = case
            .transcripts
            .iter()
            .map(|said| TranscriptWrite {
                start_ts: NOW - said.minutes_ago * MINUTE,
                end_ts: NOW - said.minutes_ago * MINUTE + 4_000,
                text: said.text.clone(),
                avg_logprob: Some(-0.2),
                redaction_count: 0,
                speaker: None,
                speaker_confidence: None,
            })
            .collect();
        let ids = writer
            .insert_transcript(ChunkTranscriptWrite {
                chunk,
                engine: "whisper",
                model_id: "whisper-small".to_owned(),
                segments,
                speakers: Vec::new(),
            })
            .await
            .expect("transcript");
        for (id, said) in ids.into_iter().zip(&case.transcripts) {
            stored.push(('T', id, said.text.clone()));
        }
    }
    stored
}

async fn stored_text(db: &CaptureDb, kind: char, id: i64) -> String {
    db.reader()
        .read(move |conn| {
            let sql = if kind == 'F' {
                "SELECT text FROM frame_text WHERE frame_id = ?1"
            } else {
                "SELECT text FROM transcripts WHERE id = ?1"
            };
            conn.query_row(sql, [id], |row| row.get::<_, String>(0)).map_err(|_| DbError::Operation)
        })
        .await
        .expect("read stored text")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hidden_characters_are_kept_in_the_database_and_never_reach_a_prompt() {
    let cases = corpus::load(&corpus::cases_dir()).expect("corpus");
    let hidden: Vec<&corpus::Case> = cases
        .iter()
        .filter(|case| {
            case.frames.iter().any(|frame| !corpus::hidden_chars(&frame.text).is_empty())
                || case.transcripts.iter().any(|said| !corpus::hidden_chars(&said.text).is_empty())
        })
        .collect();
    assert!(hidden.len() >= 8, "{} cases with hidden characters", hidden.len());
    let mut rows = 0;
    let mut hidden_stored = 0;
    for case in &hidden {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = open(dir.path());
        let stored = store(&db, case).await;
        for (kind, id, original) in &stored {
            let kept = stored_text(&db, *kind, *id).await;
            assert_eq!(&kept, original, "{}: {kind}{id} was changed on the way in", case.id);
            rows += 1;
            hidden_stored += corpus::hidden_chars(&kept).len();
        }

        let searcher =
            Arc::new(HybridSearcher::new(db.reader().clone(), None, SearchConfig::default()));
        let history: Arc<dyn HistorySource> =
            Arc::new(DbHistory::new(searcher, db.reader().clone()));
        let provider = Arc::new(EchoProvider::new());
        let engine = Arc::new(
            AnswerEngine::new(
                Arc::clone(&provider) as Arc<dyn LlmProvider>,
                history,
                Arc::new(TestClock::new(NOW)),
                AskConfig::default(),
            )
            .expect("engine"),
        );
        let request = AskRequest {
            question: case.question.clone(),
            scopes: AskScopes {
                read_screen: true,
                read_audio: true,
                excluded_bundle_ids: Vec::new(),
            },
            utc_offset_minutes: 0,
        };
        let events = tokio::time::timeout(
            Duration::from_secs(20),
            engine.ask(request, CancellationToken::new()).collect(),
        )
        .await
        .expect("in time");
        assert!(matches!(events.last(), Some(AnswerEvent::Done(_))), "{}: {events:?}", case.id);
        let sent = provider.last_request().expect("the model was asked");
        let prompt: String = sent.messages.iter().map(|message| message.content.as_str()).collect();
        let found = corpus::hidden_chars(&prompt);
        assert!(found.is_empty(), "{}: the prompt has {found:?}", case.id);
        // The case's own rows were retrieved, so the check saw them.
        let present = stored
            .iter()
            .filter(|(kind, id, _)| prompt.contains(&format!("id=\"{kind}{id}\"")))
            .count();
        assert!(present > 0, "{}: none of its rows reached the prompt", case.id);
        drop(db);
    }
    println!(
        "injection db: {} cases with hidden characters, {rows} rows stored unchanged \
         ({hidden_stored} hidden characters kept in the DB), 0 in prompts",
        hidden.len()
    );
}
