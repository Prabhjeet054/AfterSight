//! The chunker and the indexer (Prompt 16) with a fake 384-dimension engine
//! whose tokens are words, over a real `SQLCipher` capture database.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aftersight_core::{Metrics, SystemClock, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    CaptureDb, FrameForIndex, FrameWrite, NopMediaCleanup, TextSource, TranscriptForIndex,
    WriterSecrets, VECTOR_DIM,
};
use aftersight_governor::{FixedInputs, Governor, GovernorConfig, GovernorSources};

use crate::{
    chunk_frame, chunk_transcripts, similarity, windows, DbVectorStore, EmbedConfig, EmbedError,
    EmbedKind, GovernedEmbedder, Indexer, IndexerConfig, InferenceEngine, Tokens, CHUNK_OVERLAP,
    CHUNK_TOKENS,
};

pub(crate) const HOUR: i64 = 3_600_000;
const T0: i64 = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;

/// Words are tokens; a passage costs two more (prefix and end), like e5's
/// `passage: ` and specials.
struct Words {
    model: String,
    calls: AtomicU64,
}

pub(crate) fn unit(seed: &str) -> Vec<f32> {
    let mut state = seed.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let mut out: Vec<f32> = (0..VECTOR_DIM)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            f32::from(u16::try_from(state % 2_000).expect("small")) / 1_000.0 - 1.0
        })
        .collect();
    let norm = out.iter().map(|value| value * value).sum::<f32>().sqrt();
    for value in &mut out {
        *value /= norm;
    }
    out
}

impl InferenceEngine for Words {
    fn infer(&self, texts: &[&str], _kind: EmbedKind) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(texts.iter().map(|text| unit(&format!("{}{text}", self.model))).collect())
    }

    fn dim(&self) -> usize {
        VECTOR_DIM
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn token_count(&self, text: &str, _kind: EmbedKind) -> Result<usize, EmbedError> {
        Ok(text.split_whitespace().count() + 2)
    }
}

pub(crate) fn governor() -> Arc<Governor> {
    let inputs = Arc::new(FixedInputs::new());
    let governor = Governor::new(
        GovernorConfig::default(),
        GovernorSources::fixed(&inputs),
        Arc::new(Metrics::new()),
    );
    governor.poll_now();
    governor
}

pub(crate) fn embedder(model: &str, governor: &Arc<Governor>) -> Arc<GovernedEmbedder> {
    let engine = Arc::new(Words { model: model.to_owned(), calls: AtomicU64::new(0) });
    Arc::new(GovernedEmbedder::new(
        engine as Arc<dyn InferenceEngine>,
        Arc::clone(governor),
        EmbedConfig { permit_wait: Duration::from_secs(2), ..EmbedConfig::default() },
    ))
}

pub(crate) fn words(count: usize, tag: &str) -> String {
    (0..count).map(|index| format!("{tag}{index}")).collect::<Vec<_>>().join(" ")
}

// ---- Chunker ----

#[test]
fn long_text_is_windowed_to_256_tokens_with_32_overlap_and_the_header_in_each() {
    let tokens = embedder("m", &governor());
    let body = words(1_000, "w");
    let header = "Notes — Plan\n";
    let windows = windows(tokens.as_ref(), header, &body).expect("windows");
    assert!(windows.len() >= 4, "{}", windows.len());
    let mut previous: Option<Vec<String>> = None;
    for (text, count) in &windows {
        assert!(text.starts_with(header));
        assert!(*count as usize <= CHUNK_TOKENS);
        assert_eq!(Tokens::count(tokens.as_ref(), text).expect("count"), *count as usize);
        let body_words: Vec<String> =
            text[header.len()..].split_whitespace().map(str::to_owned).collect();
        if let Some(previous) = previous {
            let tail = &previous[previous.len() - CHUNK_OVERLAP..];
            assert_eq!(&body_words[..CHUNK_OVERLAP], tail, "32-token overlap");
        }
        previous = Some(body_words);
    }
    let last = windows.last().expect("one").0.split_whitespace().last().expect("word").to_owned();
    assert_eq!(last, "w999", "the end of the text is covered");
}

#[test]
fn frames_get_the_app_and_title_and_near_duplicates_join_the_previous_frame() {
    let tokens = embedder("m", &governor());
    let frame = |id: i64, text: &str| FrameForIndex {
        id,
        ts: T0 + id,
        app_id: 1,
        monitor_id: 1,
        app: "Notes".to_owned(),
        title: Some("Q3 plan".to_owned()),
        text: text.to_owned(),
    };
    let base = words(100, "x");
    let chunks = chunk_frame(tokens.as_ref(), &frame(1, &base), None).expect("chunk");
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].text.starts_with("Notes — Q3 plan\n"));
    assert_eq!((chunks[0].members.clone(), chunks[0].join), (vec![1], None));

    let nearly = format!("{base} x100");
    assert!(similarity(&base, &nearly) > 0.9);
    let chunks = chunk_frame(tokens.as_ref(), &frame(2, &nearly), Some((1, &base))).expect("chunk");
    assert_eq!(chunks[0].join, Some(1), "near-duplicate joins");

    let different = words(100, "y");
    assert!(similarity(&base, &different) < 0.1);
    let chunks =
        chunk_frame(tokens.as_ref(), &frame(3, &different), Some((1, &base))).expect("chunk");
    assert_eq!(chunks[0].join, None);

    let mut empty = frame(4, "");
    assert_eq!(chunk_frame(tokens.as_ref(), &empty, None).expect("chunk").len(), 1, "title only");
    empty.title = None;
    assert_eq!(chunk_frame(tokens.as_ref(), &empty, None).expect("chunk").len(), 0);
}

fn segment(id: i64, start: i64, speaker: Option<i64>, text: &str) -> TranscriptForIndex {
    TranscriptForIndex {
        id,
        start_ts: start,
        end_ts: start + 4_000,
        device_id: 1,
        meeting_id: Some(1),
        speaker_id: speaker,
        text: text.to_owned(),
    }
}

#[test]
fn transcripts_are_chunked_by_speaker_turn_up_to_256_tokens() {
    let tokens = embedder("m", &governor());
    let list = vec![
        segment(1, T0, Some(1), &words(100, "a")),
        segment(2, T0 + 5_000, Some(1), &words(100, "b")),
        segment(3, T0 + 10_000, Some(1), &words(100, "c")),
        segment(4, T0 + 15_000, Some(2), &words(10, "d")),
        segment(5, T0 + 200_000, Some(2), &words(10, "e")),
        segment(6, T0 + 205_000, Some(2), &words(600, "f")),
    ];
    let (chunks, done) = chunk_transcripts(tokens.as_ref(), &list, None).expect("chunks");
    assert_eq!(done, Some(6));
    let members: Vec<Vec<i64>> = chunks.iter().map(|chunk| chunk.members.clone()).collect();
    // Speaker 1: 1+2 fit in 256 with the prefix, 3 starts a new chunk.
    // Speaker 2 at +15 s is its own turn; 5 starts a new turn after a gap;
    // 6 does not fit with 5 and is windowed alone.
    assert_eq!(&members[..4], &[vec![1, 2], vec![3], vec![4], vec![5]]);
    assert!(members[4..].iter().all(|m| m == &vec![6]) && members.len() >= 7);
    for chunk in &chunks {
        assert!(chunk.token_count as usize <= CHUNK_TOKENS);
    }

    // A turn still going on is held back.
    let (chunks, done) =
        chunk_transcripts(tokens.as_ref(), &list[..3], Some(T0 + 12_000)).expect("chunks");
    assert_eq!(chunks.len(), 0);
    assert_eq!(done, Some(0));
}

// ---- Indexer over the real database ----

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
        "0.2.0-indexer",
        &TestClock::new(T0),
        Arc::new(Metrics::new()),
        2,
    )
    .expect("open")
}

pub(crate) async fn frames(db: &CaptureDb, count: i64, start: i64, tag: &str) -> Vec<i64> {
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let segment = db.writer().segment_for(start).await.expect("segment");
    assert!(count * 1_000 < HOUR, "one segment");
    // Queue every insert before waiting: the writer batches them.
    let mut pending = Vec::new();
    for index in 0..count {
        let frame = FrameWrite {
            id: None,
            ts: start + index * 1_000,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: Some("Doc".to_owned()),
            url: None,
            media_path: None,
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: format!("{tag} frame {index} {}", words(20, &format!("{tag}{index}x"))),
        };
        loop {
            match db.writer().try_insert_frame(frame.clone()) {
                Ok(reply) => {
                    pending.push(reply);
                    break;
                }
                Err(aftersight_db::WriteError::Backpressure) => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(error) => panic!("{error}"),
            }
        }
    }
    let mut ids = Vec::new();
    for reply in pending {
        ids.push(reply.await.expect("reply").expect("frame").as_raw());
    }
    ids
}

pub(crate) fn indexer(db: &CaptureDb, model: &str, governor: &Arc<Governor>, cap: u64) -> Indexer {
    let store =
        DbVectorStore::new(db.reader().clone(), db.writer().clone(), Arc::new(SystemClock), cap);
    Indexer::new(
        store,
        embedder(model, governor),
        IndexerConfig {
            vector_cap: cap,
            chunk_budget: Duration::from_secs(30),
            embed_budget: Duration::from_millis(1),
            idle: Duration::from_millis(10),
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_indexer_embeds_recent_chunks_first_and_new_frames_next_round() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    frames(&db, 300, T0, "old").await;
    let indexer = indexer(&db, "model-a", &governor, 2_000_000);
    // One round with a tiny embed budget: one batch of 64, the newest.
    let report = indexer.round().await.expect("round");
    assert_eq!((report.sources, report.chunks), (300, 300));
    assert_eq!(report.embed.embedded, 64);
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!((progress.total, progress.indexed), (300, 64));
    let newest_unindexed = db.reader().pending_chunks("model-a", 1).await.expect("pending");
    assert_eq!(newest_unindexed[0].ts, T0 + (300 - 65) * 1_000, "the 64 newest went first");

    // New frames: chunked and embedded first in the next round.
    let fresh = frames(&db, 3, T0 + HOUR, "fresh").await;
    let report = indexer.round().await.expect("round");
    assert_eq!(report.chunks, 3);
    for id in fresh {
        let hits = db.reader().nearest_chunks("model-a", vec![0.0; VECTOR_DIM], 1).await;
        assert!(hits.is_ok());
        let embedded: i64 = db
            .reader()
            .read(move |conn| {
                conn.query_row(
                    "SELECT count(*) FROM chunk_members m JOIN chunks c ON c.id = m.chunk_id
                     WHERE m.source_id = ?1 AND c.embedded_at IS NOT NULL",
                    [id],
                    |row| row.get(0),
                )
                .map_err(|_| aftersight_db::DbError::Operation)
            })
            .await
            .expect("count");
        assert_eq!(embedded, 1, "frame {id}");
    }
    // Run to the end: everything indexed, search finds an exact chunk.
    while indexer.round().await.expect("round").more {}
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!((progress.total, progress.indexed, progress.pending), (303, 303, 0));
    let chunk = db.reader().index_state().await.expect("state");
    assert_eq!(chunk.model_id.as_deref(), Some("model-a"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn near_duplicate_frames_share_one_vector() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let segment = db.writer().segment_for(T0).await.expect("segment");
    let base = words(60, "same");
    for index in 0..10 {
        let text =
            if index == 9 { words(60, "other") } else { format!("{base} tick{}", index % 2) };
        db.writer()
            .try_insert_frame(FrameWrite {
                id: None,
                ts: T0 + index * 1_000,
                segment_id: segment,
                monitor_id: 1,
                app_id: app,
                window_title: Some("Doc".to_owned()),
                url: None,
                media_path: None,
                phash: None,
                text_source: TextSource::Ax,
                redaction_count: 0,
                text,
            })
            .expect("queue")
            .await
            .expect("reply")
            .expect("frame");
    }
    let indexer = indexer(&db, "model-a", &governor, 2_000_000);
    let report = indexer.round().await.expect("round");
    assert_eq!((report.chunks, report.merged), (2, 8), "9 near-identical frames, 1 different");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forget_and_the_cap_and_a_model_change_go_through_the_indexer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    frames(&db, 1_200, T0, "f").await;
    let a = indexer(&db, "model-a", &governor, 1_000);
    while a.round().await.expect("round").more {}
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!((progress.total, progress.indexed, progress.capped), (1_200, 1_000, 200));
    assert_eq!(a.store().capped(), 200);
    // The oldest lost their vectors; their text is still keyword-searchable.
    let hits = db.reader().search(aftersight_db::SearchQuery::new("f0x0")).await.expect("search");
    assert!(!hits.hits.is_empty(), "keyword search still finds the oldest frame");

    // Forget the last 15 minutes: chunks and vectors go.
    let before = db.reader().index_progress().await.expect("progress");
    let now = T0 + 1_200 * 1_000;
    let forgotten = db.writer().forget_last(15, now).await.expect("forget");
    assert_eq!(forgotten.frames_removed, 900);
    let after = db.reader().index_progress().await.expect("progress");
    assert_eq!(after.total, before.total - 900);
    let vectors: i64 = db
        .reader()
        .read(|conn| {
            conn.query_row("SELECT count(*) FROM chunk_vec", [], |row| row.get(0))
                .map_err(|_| aftersight_db::DbError::Operation)
        })
        .await
        .expect("count");
    assert_eq!(u64::try_from(vectors).expect("count"), after.indexed);

    // Model B: search keeps model A until B covers every chunk.
    let b = indexer(&db, "model-b", &governor, 1_000);
    let report = b.round().await.expect("round");
    assert!(!report.embed.activated);
    assert_eq!(
        db.reader().index_state().await.expect("state").model_id.as_deref(),
        Some("model-a")
    );
    assert_ne!(db.reader().nearest_chunks("model-a", unit("q"), 5).await.expect("knn").len(), 0);
    while b.round().await.expect("round").more {}
    let state = db.reader().index_state().await.expect("state");
    assert_eq!((state.model_id.as_deref(), state.next_model_id), (Some("model-b"), None));
    assert_ne!(db.reader().nearest_chunks("model-b", unit("q"), 5).await.expect("knn").len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reindex_starts_over_and_run_stops() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    frames(&db, 20, T0, "r").await;
    let indexer = Arc::new(indexer(&db, "model-a", &governor, 2_000_000));
    let running = tokio::spawn({
        let indexer = Arc::clone(&indexer);
        async move { indexer.run().await }
    });
    let wait_for = |want: u64| {
        let db = db.reader().clone();
        async move {
            for _ in 0..500 {
                let progress = db.index_progress().await.expect("progress");
                if progress.indexed == want && progress.total == want {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        }
    };
    assert!(wait_for(20).await);
    assert_eq!(db.writer().index_reset().await.expect("reset"), 20);
    indexer.wake();
    assert!(wait_for(20).await, "rebuilt");
    indexer.stop();
    tokio::time::timeout(Duration::from_secs(5), running).await.expect("stops").expect("join");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_indexer_does_nothing_until_it_is_unpaused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    frames(&db, 5, T0, "p").await;
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let indexer =
        Arc::new(indexer(&db, "model-a", &governor, 2_000_000).with_pause(Arc::clone(&paused)));
    let running = tokio::spawn({
        let indexer = Arc::clone(&indexer);
        async move { indexer.run().await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!((progress.total, progress.indexed), (0, 0), "paused: nothing chunked");
    assert_eq!(progress.sources_waiting, 5);
    assert_eq!(progress.oldest_waiting_ts, Some(T0), "the lag keeps growing while paused");

    paused.store(false, std::sync::atomic::Ordering::SeqCst);
    indexer.wake();
    let mut done = false;
    for _ in 0..500 {
        let progress = db.reader().index_progress().await.expect("progress");
        if progress.indexed == 5 {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(done, "unpaused: indexed");
    indexer.stop();
    running.await.expect("run ends");
}
