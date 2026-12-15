//! Testing 17: hybrid search end to end, through `HybridSearcher` over a
//! real `SQLCipher` database.
//!
//! Items 3, 6 and 7 use the test engine. Items 2 and 4 use the real
//! `multilingual-e5-small` and are ignored by default:
//!
//! ```sh
//! python3 -I evals/embed/fetch_models.py
//! cargo test --profile eval -p aftersight-embed --lib testing17 -- --ignored --nocapture --test-threads 1
//! ```
//!
//! Item 1 is the retrieval eval (`examples/retrieval_eval.rs`); item 5 is
//! `aftersight-db`'s `testing17`.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aftersight_core::{AudioChunkId, SpeakerId};
use aftersight_db::{
    AudioChunkWrite, CaptureDb, ChunkSpeakerWrite, ChunkTranscriptWrite, DbError, Degraded,
    FrameWrite, HitSource, HybridPage, HybridQuery, MeetingReason, MeetingStart, SearchMode,
    SearchSources, SpeakerRef, SpeakerSource, TextSource, TranscriptWrite,
};
use aftersight_governor::Governor;

use crate::index_tests::{embedder, governor, open, HOUR};
use crate::real_tests::verified_stt;
use crate::{
    DbVectorStore, EmbedConfig, GovernedEmbedder, HybridSearcher, Indexer, IndexerConfig,
    OnnxConfig, SearchConfig,
};

const T0: i64 = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;
const DEVICE: &str = "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
const MODES: [SearchMode; 3] = [SearchMode::Keyword, SearchMode::Semantic, SearchMode::Hybrid];
const MODEL: &str = "multilingual-e5-small";

/// Frames `(ts, bundle, app, title, text)`, queued together; ids in order.
async fn frames(db: &CaptureDb, rows: &[(i64, &str, &str, &str, String)]) -> Vec<i64> {
    let mut pending = Vec::new();
    for (ts, bundle, app, title, text) in rows {
        let app = db.writer().upsert_app(bundle, app).await.expect("app");
        let segment = db.writer().segment_for(*ts).await.expect("segment");
        let write = FrameWrite {
            id: None,
            ts: *ts,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: Some((*title).to_owned()),
            url: None,
            media_path: None,
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: text.clone(),
        };
        pending.push(db.writer().try_insert_frame(write).expect("queue"));
    }
    let mut ids = Vec::new();
    for reply in pending {
        ids.push(reply.await.expect("reply").expect("frame").as_raw());
    }
    ids
}

/// A meeting from `start`: turns `(speaker, offset s, text)`. Returns the
/// transcript ids in turn order.
async fn meeting(
    db: &CaptureDb,
    index: i64,
    start: i64,
    app: &str,
    turns: &[(&str, i64, &str)],
) -> Vec<i64> {
    let writer = db.writer();
    let mut names: Vec<&str> = Vec::new();
    for (name, _, _) in turns {
        if !names.contains(name) {
            names.push(name);
        }
    }
    let device = writer.upsert_audio_device(DEVICE, "mic", start).await.expect("device");
    let meeting = writer
        .start_meeting(MeetingStart {
            app_bundle_id: Some(app.to_owned()),
            title: Some("Meeting".to_owned()),
            started_at: start,
            reason: MeetingReason::App,
            consent_ack_id: None,
        })
        .await
        .expect("meeting");
    let end = start + turns.iter().map(|turn| turn.1).max().unwrap_or(0) * 1_000 + 20_000;
    let hour = writer.open_audio_segment_key(start).await.expect("hour").segment_id;
    let chunk = writer
        .try_insert_audio_chunk(AudioChunkWrite {
            id: AudioChunkId::from_raw(index + 1),
            device_id: device,
            segment_id: hour,
            start_ts: start,
            end_ts: end,
            media_path: ["audio/t17/", &index.to_string(), ".asm"].concat(),
            vad_speech_ms: 10_000,
            meeting_id: Some(meeting.as_raw()),
            vad_spans: Vec::new(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("chunk");
    let speakers = (1..=names.len())
        .map(|ordinal| ChunkSpeakerWrite {
            speaker: SpeakerRef::Scoped {
                scope: 20_000 + index,
                ordinal: u32::try_from(ordinal).expect("ordinal"),
            },
            meeting: Some(meeting),
            source: SpeakerSource::Mic,
            is_self: false,
            remembered: false,
            embedding: None,
        })
        .collect();
    let segments = turns
        .iter()
        .map(|(name, offset, text)| TranscriptWrite {
            start_ts: start + offset * 1_000,
            end_ts: start + offset * 1_000 + 8_000,
            text: (*text).to_owned(),
            avg_logprob: None,
            redaction_count: 0,
            speaker: names.iter().position(|n| n == name),
            speaker_confidence: Some(1.0),
        })
        .collect();
    let ids = writer
        .insert_transcript(ChunkTranscriptWrite {
            chunk,
            engine: "whisper",
            model_id: "whisper-small".into(),
            segments,
            speakers,
        })
        .await
        .expect("transcript");
    writer.end_meeting(meeting, end).await.expect("end");
    ids
}

fn indexer_with(db: &CaptureDb, embedder: Arc<GovernedEmbedder>) -> Indexer {
    let store = DbVectorStore::new(
        db.reader().clone(),
        db.writer().clone(),
        Arc::new(aftersight_core::SystemClock),
        2_000_000,
    );
    Indexer::new(
        store,
        embedder,
        IndexerConfig {
            chunk_budget: Duration::from_secs(60),
            embed_budget: Duration::from_secs(60),
            idle: Duration::from_millis(10),
            ..IndexerConfig::default()
        },
    )
}

async fn index_all(db: &CaptureDb, embedder: Arc<GovernedEmbedder>) {
    let indexer = indexer_with(db, embedder);
    for _ in 0..10_000 {
        if !indexer.round().await.expect("round").more {
            break;
        }
    }
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!(progress.indexed, progress.total, "every chunk embedded");
}

fn keys(page: &HybridPage) -> Vec<(HitSource, i64)> {
    page.hits.iter().map(|hit| (hit.source, hit.id)).collect()
}

fn in_mode(q: &str, mode: SearchMode) -> HybridQuery {
    HybridQuery { mode: Some(mode), sources: SearchSources::ALL, limit: 20, ..HybridQuery::new(q) }
}

/// The evals/retrieval corpus: labelled screen documents and meeting turns,
/// without the template filler. Returns (doc id → (source, id)).
async fn corpus(db: &CaptureDb) -> Vec<(String, HitSource, i64)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/retrieval/corpus.json");
    let corpus: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).expect("corpus")).expect("json");
    let text =
        |value: &serde_json::Value, key: &str| value[key].as_str().expect("field").to_owned();
    let at = |day: i64, time: &str| {
        let (h, m) = time.split_once(':').expect("time");
        T0 + day * 24 * HOUR
            + h.parse::<i64>().expect("h") * HOUR
            + m.parse::<i64>().expect("m") * 60_000
    };
    let mut out = Vec::new();
    let screen = corpus["screen"].as_array().expect("screen");
    let mut rows = Vec::new();
    for doc in screen {
        rows.push((
            at(doc["day"].as_i64().expect("day"), &text(doc, "time")),
            text(doc, "bundle"),
            text(doc, "app"),
            text(doc, "title"),
            text(doc, "text"),
        ));
    }
    let borrowed: Vec<(i64, &str, &str, &str, String)> = rows
        .iter()
        .map(|(ts, bundle, app, title, body)| {
            (*ts, bundle.as_str(), app.as_str(), title.as_str(), body.clone())
        })
        .collect();
    let ids = frames(db, &borrowed).await;
    for (doc, id) in screen.iter().zip(ids) {
        out.push((text(doc, "id"), HitSource::Frame, id));
    }
    for (index, m) in corpus["meetings"].as_array().expect("meetings").iter().enumerate() {
        let turns_json: Vec<&serde_json::Value> = corpus["audio"]
            .as_array()
            .expect("audio")
            .iter()
            .filter(|turn| turn["meeting"] == m["id"])
            .collect();
        let owned: Vec<(String, i64, String)> = turns_json
            .iter()
            .map(|turn| {
                (
                    text(turn, "speaker"),
                    turn["offset"].as_i64().expect("offset"),
                    text(turn, "text"),
                )
            })
            .collect();
        let mut turns: Vec<(&str, i64, &str)> =
            vec![(owned[0].0.as_str(), 2, "can everyone hear me okay")];
        turns.extend(owned.iter().map(|(s, o, t)| (s.as_str(), *o, t.as_str())));
        let start = at(m["day"].as_i64().expect("day"), &text(m, "time"));
        let ids =
            meeting(db, i64::try_from(index).expect("index"), start, &text(m, "app"), &turns).await;
        for (turn, id) in turns_json.iter().zip(ids.iter().skip(1)) {
            out.push((text(turn, "id"), HitSource::Transcript, *id));
        }
    }
    out
}

fn real_embedder(model: &aftersight_models::VerifiedModelPath) -> Arc<GovernedEmbedder> {
    Arc::new(
        GovernedEmbedder::onnx(
            model,
            OnnxConfig::default(),
            EmbedConfig::default(),
            Governor::standalone(),
        )
        .expect("load"),
    )
}

// ---- Item 2 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs evals/embed models"]
async fn item2_a_paraphrase_finds_the_transcript_in_semantic_and_hybrid() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let docs = corpus(&db).await;
    let model = verified_stt::open_or_install(&verified_stt::store_dir(), MODEL).await;
    let embedder = real_embedder(&model);
    index_all(&db, Arc::clone(&embedder)).await;
    let (_, source, id) =
        docs.iter().find(|(doc, _, _)| doc == "a-bill-1").cloned().expect("a-bill-1");
    assert_eq!(source, HitSource::Transcript);
    let said: String = db
        .reader()
        .read(move |conn| {
            conn.query_row("SELECT text FROM transcripts WHERE id = ?1", [id], |row| row.get(0))
                .map_err(|_| DbError::Operation)
        })
        .await
        .expect("text");
    assert!(said.starts_with("We'll ship the invoice fix on Friday"), "{said}");
    let searcher =
        HybridSearcher::new(db.reader().clone(), Some(embedder), SearchConfig::default());
    eprintln!("item2: {} documents; query \"when is the billing bug release\"", docs.len());
    for mode in MODES {
        let page = searcher
            .search(in_mode("when is the billing bug release", mode))
            .await
            .expect("search");
        assert_eq!((page.mode, page.degraded), (mode, None));
        let rank = page.hits.iter().position(|hit| (hit.source, hit.id) == (source, id));
        eprintln!(
            "item2: {}: transcript at rank {}",
            mode.as_str(),
            rank.map_or("-".to_owned(), |r| (r + 1).to_string())
        );
        if mode != SearchMode::Keyword {
            let rank = rank.expect("found by meaning");
            assert!(rank < 10, "{} rank {}", mode.as_str(), rank + 1);
            let hit = &page.hits[rank];
            assert!(hit.snippet.contains("invoice fix"), "{}", hit.snippet);
            assert!(hit.speaker.is_some(), "an audio hit carries its speaker");
        }
    }
}

// ---- Item 3 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item3_a_read_only_caller_never_gets_a_transcript() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let screen: Vec<(i64, &str, &str, &str, String)> = (0..12)
        .map(|i| {
            (
                T0 + i * 1_000,
                "com.example.notes",
                "Notes",
                "Plan",
                ["quarterly plan item ", &i.to_string()].concat(),
            )
        })
        .collect();
    frames(&db, &screen).await;
    let turns: Vec<(&str, i64, &str)> = vec![
        ("Ana", 5, "the quarterly numbers are in"),
        ("Ben", 20, "quarterly targets moved again"),
        ("Ana", 60, "quarterly review on Thursday"),
    ];
    meeting(&db, 0, T0 + 60_000, "us.zoom.xos", &turns).await;
    index_all(&db, embedder("model-a", &governor())).await;
    let speaker: i64 = db
        .reader()
        .read(|conn| {
            conn.query_row("SELECT id FROM speakers ORDER BY id LIMIT 1", [], |row| row.get(0))
                .map_err(|_| DbError::Operation)
        })
        .await
        .expect("speaker");
    let searcher = HybridSearcher::new(
        db.reader().clone(),
        Some(embedder("model-a", &governor())),
        SearchConfig::default(),
    );
    let asked =
        [SearchSources::SCREEN, SearchSources::ALL, SearchSources { screen: false, audio: true }];
    let mut checked = 0;
    for mode in MODES {
        for sources in asked {
            for speaker in [None, Some(SpeakerId::from_raw(speaker))] {
                for q in ["quarterly", "quarterly numbers", "targets"] {
                    let request = HybridQuery { sources, speaker, ..in_mode(q, mode) };
                    let page = searcher.search(request.for_caller(false)).await.expect("search");
                    assert!(
                        page.hits.iter().all(|hit| hit.source == HitSource::Frame),
                        "{} {sources:?} speaker {speaker:?} {q}",
                        mode.as_str()
                    );
                    assert!(page
                        .hits
                        .iter()
                        .all(|hit| hit.speaker.is_none() && hit.meeting.is_none()));
                    checked += 1;
                }
            }
        }
        // The same request with `read_audio` does return transcripts.
        let page =
            searcher.search(in_mode("quarterly", mode).for_caller(true)).await.expect("search");
        assert!(
            page.hits.iter().any(|hit| hit.source == HitSource::Transcript),
            "{}",
            mode.as_str()
        );
    }
    eprintln!("item3: {checked} read-only searches, no transcript; read_audio control finds them");
}

// ---- Item 4 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs evals/embed models"]
async fn item4_uninstalling_the_model_gives_flagged_keyword_results() {
    let store = tempfile::tempdir().expect("store");
    let model = verified_stt::open_or_install(store.path(), MODEL).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    corpus(&db).await;
    let embedder = real_embedder(&model);
    index_all(&db, Arc::clone(&embedder)).await;
    let searcher =
        HybridSearcher::new(db.reader().clone(), Some(embedder), SearchConfig::default());
    let q = "invoice rounding";
    let before =
        searcher.search(HybridQuery { limit: 20, ..HybridQuery::new(q) }).await.expect("installed");
    assert_eq!((before.mode, before.degraded), (SearchMode::Hybrid, None));

    verified_stt::remove_installed(store.path(), MODEL);
    assert!(verified_stt::open_installed(store.path(), MODEL).is_none(), "uninstalled");
    for mode in [None, Some(SearchMode::Hybrid), Some(SearchMode::Semantic)] {
        let page = searcher
            .search(HybridQuery { mode, limit: 20, ..HybridQuery::new(q) })
            .await
            .expect("no error after uninstall");
        assert_eq!(
            (page.mode, page.degraded),
            (SearchMode::Keyword, Some(Degraded::SemanticUnavailable))
        );
        let keyword = searcher
            .search(HybridQuery {
                mode: Some(SearchMode::Keyword),
                limit: 20,
                ..HybridQuery::new(q)
            })
            .await
            .expect("keyword");
        assert!(!page.hits.is_empty());
        assert_eq!(keys(&page), keys(&keyword), "the keyword answer");
    }
    eprintln!(
        "item4: before uninstall hybrid ({} hits); after, keyword with degraded = semantic_unavailable ({} hits), no error",
        before.hits.len(),
        searcher.search(HybridQuery::new(q)).await.expect("after").hits.len()
    );
}

// ---- Item 6 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item6_hostile_input_in_every_mode() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let screen: Vec<(i64, &str, &str, &str, String)> = (0..8)
        .map(|i| {
            (
                T0 + i * 1_000,
                "com.example.notes",
                "Notes",
                "Plan",
                ["alpha beta foo near text ", &i.to_string()].concat(),
            )
        })
        .collect();
    frames(&db, &screen).await;
    let engine = embedder("model-a", &governor());
    index_all(&db, Arc::clone(&engine)).await;
    let searcher = HybridSearcher::new(
        db.reader().clone(),
        Some(Arc::clone(&engine)),
        SearchConfig::default(),
    );
    // The Phase 0 list: answered as literal text.
    let literal = [
        "NEAR(a b)",
        "text:foo",
        "\"unterminated",
        "*",
        "a OR b",
        "alpha AND NOT beta",
        "hello 😀",
        "مرحبا بالعالم",
        "foo) OR (bar",
        "x'); DROP TABLE frames; --",
        "foo -- comment",
        "/* c */ alpha",
        "\u{202e}gnp.exe",
        "%_%",
        "",
        "   ",
    ];
    let fifty_kb = "invoice ".repeat(50 * 1024 / 8);
    let words_50kb: String = (0..10_000).map(|i| ["w", &i.to_string(), " "].concat()).collect();
    // Refused: the handler answers 400.
    let refused = ["a\0b".to_owned(), "x".repeat(600), fifty_kb, words_50kb, "t ".repeat(40)];
    for mode in MODES {
        for q in literal {
            let page = searcher.search(in_mode(q, mode)).await;
            assert!(page.is_ok(), "{} {q:?}: {page:?}", mode.as_str());
        }
        for q in &refused {
            let before = engine.stats().texts;
            let result = searcher.search(in_mode(q, mode)).await;
            assert!(matches!(result, Err(DbError::Invalid)), "{} {} bytes", mode.as_str(), q.len());
            assert_eq!(engine.stats().texts, before, "a refused query is not embedded");
        }
    }
    // Still answering normally afterwards.
    let page = searcher.search(in_mode("alpha", SearchMode::Hybrid)).await.expect("after");
    assert_eq!(page.hits.len(), 8);
    eprintln!(
        "item6: {} literal and {} refused inputs in 3 modes; no error but Invalid, nothing refused was embedded",
        literal.len(),
        refused.len()
    );
}

// ---- Item 7 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item7_ten_hybrid_pages_have_no_duplicates_or_gaps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let screen: Vec<(i64, &str, &str, &str, String)> = (0..90)
        .map(|i| {
            let extra = if i % 3 == 0 { " budget" } else { "" };
            (
                T0 + i * 1_000,
                "com.example.notes",
                "Notes",
                "Plan",
                ["budget review row ", &i.to_string(), extra].concat(),
            )
        })
        .collect();
    frames(&db, &screen).await;
    let turns: Vec<(&str, i64, &str)> = (0..12)
        .map(|i| {
            (if i % 2 == 0 { "Ana" } else { "Ben" }, 10 + i * 40, "the budget review is next week")
        })
        .collect();
    meeting(&db, 0, T0 + 200_000, "us.zoom.xos", &turns).await;
    let engine = embedder("model-a", &governor());
    index_all(&db, Arc::clone(&engine)).await;
    let searcher = HybridSearcher::new(db.reader().clone(), Some(engine), SearchConfig::default());
    let base = HybridQuery {
        mode: Some(SearchMode::Hybrid),
        sources: SearchSources::ALL,
        limit: 7,
        ..HybridQuery::new("budget review")
    };
    // Every list is complete at this size, so one 70-hit page is the same order.
    let whole = searcher.search(HybridQuery { limit: 70, ..base.clone() }).await.expect("whole");
    assert_eq!(whole.hits.len(), 70);
    let mut seen = Vec::new();
    let mut cursor = None;
    for page_number in 0..10 {
        let page = searcher.search(HybridQuery { cursor, ..base.clone() }).await.expect("page");
        assert_eq!(page.hits.len(), 7, "page {page_number}");
        seen.extend(keys(&page));
        cursor = page.next;
        assert!(cursor.is_some(), "page {page_number} has a next");
        if page_number == 4 {
            // New matching rows mid-way do not shift later pages.
            frames(
                &db,
                &[(
                    T0 + 500_000,
                    "com.example.notes",
                    "Notes",
                    "Plan",
                    "budget review budget review new".to_owned(),
                )],
            )
            .await;
        }
    }
    let unique: HashSet<_> = seen.iter().collect();
    assert_eq!(unique.len(), seen.len(), "no duplicates");
    assert_eq!(seen, keys(&whole), "no gaps: the pages are the single page in order");
    assert!(seen.iter().any(|(source, _)| *source == HitSource::Transcript));
    assert!(seen.iter().any(|(source, _)| *source == HitSource::Frame));
    eprintln!(
        "item7: 10 pages of 7 = the 70-hit page, no duplicate, no gap, a row inserted mid-way"
    );
}
