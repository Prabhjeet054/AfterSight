//! Testing prompt 16, items 3 to 7: the indexer over a real `SQLCipher`
//! database, with a test engine (words are tokens, vectors are a hash of
//! model and text) that can be paced like the real model.
//!
//! Items 3 and 7 are slow and `#[ignore]`d; run them with
//!
//! ```sh
//! cargo test --profile eval -p aftersight-embed --lib testing16 -- --ignored --nocapture --test-threads 1
//! ```
//!
//! (`AFTERSIGHT_PERF_BUDGET=1` also enforces item 7's 50 ms, like
//! `just perf-budget`.)

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::SystemClock;
use aftersight_db::{CaptureDb, DbError, FrameWrite, SearchQuery, TextSource, VECTOR_DIM};
use aftersight_governor::Governor;

use crate::index_tests::{governor, open, unit, words, HOUR};
use crate::{
    DbVectorStore, EmbedConfig, EmbedError, EmbedKind, GovernedEmbedder, Indexer, IndexerConfig,
    InferenceEngine,
};

/// The test engine, with an optional pause per batch to stand in for the
/// real model's speed.
struct Paced {
    model: String,
    per_batch: Duration,
}

impl InferenceEngine for Paced {
    fn infer(&self, texts: &[&str], _kind: EmbedKind) -> Result<Vec<Vec<f32>>, EmbedError> {
        if !self.per_batch.is_zero() {
            std::thread::sleep(self.per_batch);
        }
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

/// About the real model's speed on this machine with `CoreML` (ADR 0036:
/// 282 to 291 passages/s): 32 passages per 110 ms.
const REAL_PACE: Duration = Duration::from_millis(110);

fn engine(model: &str, per_batch: Duration, governor: &Arc<Governor>) -> Arc<GovernedEmbedder> {
    let engine = Arc::new(Paced { model: model.to_owned(), per_batch });
    Arc::new(GovernedEmbedder::new(
        engine as Arc<dyn InferenceEngine>,
        Arc::clone(governor),
        EmbedConfig { permit_wait: Duration::from_secs(5), ..EmbedConfig::default() },
    ))
}

fn indexer(
    db: &CaptureDb,
    embedder: Arc<GovernedEmbedder>,
    cap: u64,
    config: IndexerConfig,
) -> Indexer {
    let store =
        DbVectorStore::new(db.reader().clone(), db.writer().clone(), Arc::new(SystemClock), cap);
    Indexer::new(store, embedder, IndexerConfig { vector_cap: cap, ..config })
}

fn fast() -> IndexerConfig {
    IndexerConfig {
        chunk_budget: Duration::from_secs(60),
        embed_budget: Duration::from_secs(60),
        idle: Duration::from_millis(10),
        ..IndexerConfig::default()
    }
}

/// `count` frames from `start`, `step_ms` apart, each with its own words
/// (`{tag}{i}x0` ... `{tag}{i}x19`). Returns (id, ts).
async fn seed(db: &CaptureDb, count: i64, start: i64, step_ms: i64, tag: &str) -> Vec<(i64, i64)> {
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let mut segments = HashMap::new();
    let mut pending = Vec::new();
    for index in 0..count {
        let ts = start + index * step_ms;
        let hour = ts - ts.rem_euclid(HOUR);
        let segment = if let Some(segment) = segments.get(&hour) {
            *segment
        } else {
            let segment = db.writer().segment_for(ts).await.expect("segment");
            segments.insert(hour, segment);
            segment
        };
        let frame = FrameWrite {
            id: None,
            ts,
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
                    pending.push((reply, ts));
                    break;
                }
                Err(aftersight_db::WriteError::Backpressure) => {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                Err(error) => panic!("{error}"),
            }
        }
    }
    let mut out = Vec::with_capacity(pending.len());
    for (reply, ts) in pending {
        out.push((reply.await.expect("reply").expect("frame").as_raw(), ts));
    }
    out
}

async fn scalar(db: &CaptureDb, sql: &'static str) -> i64 {
    db.reader()
        .read(move |conn| conn.query_row(sql, [], |row| row.get(0)).map_err(|_| DbError::Operation))
        .await
        .expect(sql)
}

/// (`chunk_id`, embedded) for each frame in `ids`.
async fn chunks_of(db: &CaptureDb, ids: &[i64]) -> Vec<(i64, i64, bool)> {
    let ids = ids.to_vec();
    db.reader()
        .read(move |conn| {
            let mut statement = conn
                .prepare(
                    "SELECT m.source_id, m.chunk_id, c.embedded_at IS NOT NULL
                     FROM chunk_members m JOIN chunks c ON c.id = m.chunk_id
                     WHERE m.source = 'frame' AND m.source_id = ?1",
                )
                .map_err(|_| DbError::Operation)?;
            let mut out = Vec::new();
            for id in ids {
                let rows = statement
                    .query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                    .map_err(|_| DbError::Operation)?;
                out.extend(rows);
            }
            Ok(out)
        })
        .await
        .expect("chunks")
}

/// Rows in `chunk_vec` for each chunk id, summed.
async fn vector_rows(db: &CaptureDb, chunks: &[i64]) -> i64 {
    let chunks = chunks.to_vec();
    db.reader()
        .read(move |conn| {
            let mut statement = conn
                .prepare("SELECT count(*) FROM chunk_vec WHERE chunk_id = ?1")
                .map_err(|_| DbError::Operation)?;
            let mut total = 0_i64;
            for chunk in chunks {
                total += statement
                    .query_row([chunk], |row| row.get::<_, i64>(0))
                    .map_err(|_| DbError::Operation)?;
            }
            Ok(total)
        })
        .await
        .expect("vector rows")
}

async fn run_to_end(indexer: &Indexer) {
    for _ in 0..10_000 {
        if !indexer.round().await.expect("round").more {
            return;
        }
    }
    panic!("the indexer did not finish");
}

/// Item 3: 20,000 frames, the indexer at about the real model's speed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "slow: about 90 s"]
async fn item3_twenty_thousand_frames_recent_first_and_new_frames_inside_60_s() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    let start = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;
    let seeded = Instant::now();
    let backlog = seed(&db, 20_000, start, 150, "old").await;
    eprintln!("item3: seeded 20000 frames in {:.1} s", seeded.elapsed().as_secs_f64());
    let indexer = Arc::new(indexer(
        &db,
        engine("model-a", REAL_PACE, &governor),
        2_000_000,
        IndexerConfig::default(),
    ));
    let began = Instant::now();
    let running = tokio::spawn({
        let indexer = Arc::clone(&indexer);
        async move { indexer.run().await }
    });

    tokio::time::sleep(Duration::from_secs(15)).await;
    let fresh = seed(&db, 5, start + 2 * HOUR, 1_000, "fresh").await;
    let fresh_ids: Vec<i64> = fresh.iter().map(|(id, _)| *id).collect();
    let captured = Instant::now();
    let (waited, backlog_left) = loop {
        let chunks = chunks_of(&db, &fresh_ids).await;
        if chunks.len() == 5 && chunks.iter().all(|(_, _, embedded)| *embedded) {
            let progress = db.reader().index_progress().await.expect("progress");
            break (captured.elapsed(), progress.pending);
        }
        assert!(captured.elapsed() < Duration::from_secs(60), "new frames not embedded in 60 s");
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    eprintln!(
        "item3: 5 new frames embedded {:.1} s after capture, with {backlog_left} backlog chunks still waiting",
        waited.as_secs_f64()
    );
    assert!(waited < Duration::from_secs(60));
    assert!(backlog_left > 1_000, "the backlog was still running");

    let done = loop {
        let progress = db.reader().index_progress().await.expect("progress");
        if progress.total == 20_005 && progress.indexed == 20_005 && progress.sources_waiting == 0 {
            break began.elapsed();
        }
        assert!(began.elapsed() < Duration::from_secs(600), "{progress:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    indexer.stop();
    running.await.expect("join");
    eprintln!("item3: all 20005 chunks embedded in {:.1} s", done.as_secs_f64());

    // Recent first: in the order the backlog's vectors were written, each
    // write's chunks are all older than the previous write's.
    let order: Vec<(i64, i64, i64)> = db
        .reader()
        .read(move |conn| {
            let mut statement = conn
                .prepare(
                    "SELECT embedded_at, min(ts), max(ts) FROM chunks WHERE ts < ?1
                     GROUP BY embedded_at ORDER BY embedded_at",
                )
                .map_err(|_| DbError::Operation)?;
            let rows = statement
                .query_map([start + HOUR], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .and_then(Iterator::collect)
                .map_err(|_| DbError::Operation);
            rows
        })
        .await
        .expect("order");
    let inversions = order.windows(2).filter(|pair| pair[1].2 > pair[0].1).count();
    eprintln!(
        "item3: {} vector writes for the backlog; first covered ts {}..{}, last {}..{}; {inversions} out of order",
        order.len(),
        order[0].1 - start,
        order[0].2 - start,
        order[order.len() - 1].1 - start,
        order[order.len() - 1].2 - start,
    );
    assert_eq!(inversions, 0, "a later write had newer chunks than an earlier one");
    assert_eq!(order[0].2, backlog.last().expect("one").1, "the newest frame went first");
}

/// Item 4: `forget_last(15)` and retention take the chunks and vectors.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item4_forget_last_and_retention_remove_chunks_and_vectors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    let now = 1_700_000_000_000 - 1_700_000_000_000 % HOUR + 30 * 60_000;
    let live = seed(&db, 1_200, now - 1_200_000, 1_000, "live").await;
    let old_start = now - 40 * 24 * HOUR;
    let old = seed(&db, 500, old_start - old_start % HOUR, 1_000, "old").await;
    let indexer = indexer(&db, engine("model-a", Duration::ZERO, &governor), 2_000_000, fast());
    run_to_end(&indexer).await;
    assert_eq!(scalar(&db, "SELECT count(*) FROM chunk_vec").await, 1_700);

    let recent: Vec<i64> =
        live.iter().filter(|(_, ts)| *ts >= now - 15 * 60_000).map(|(id, _)| *id).collect();
    let kept: Vec<i64> =
        live.iter().filter(|(_, ts)| *ts < now - 15 * 60_000).map(|(id, _)| *id).collect();
    let recent_chunks: Vec<i64> = chunks_of(&db, &recent).await.iter().map(|c| c.1).collect();
    let kept_chunks: Vec<i64> = chunks_of(&db, &kept).await.iter().map(|c| c.1).collect();
    assert_eq!((recent_chunks.len(), kept_chunks.len()), (900, 300));
    assert_eq!(vector_rows(&db, &recent_chunks).await, 900);

    let forgotten = db.writer().forget_last(15, now).await.expect("forget");
    assert_eq!(forgotten.frames_removed, 900);
    assert_eq!(vector_rows(&db, &recent_chunks).await, 0, "forgotten frames' vectors");
    assert_eq!(chunks_of(&db, &recent).await.len(), 0, "forgotten frames' chunks");
    assert_eq!(vector_rows(&db, &kept_chunks).await, 300, "older frames keep theirs");
    eprintln!(
        "item4: forget_last(15): 900 frames, 900 chunks, 900 chunk_vec rows removed; 300 kept"
    );

    let old_ids: Vec<i64> = old.iter().map(|(id, _)| *id).collect();
    let old_chunks: Vec<i64> = chunks_of(&db, &old_ids).await.iter().map(|c| c.1).collect();
    assert_eq!(vector_rows(&db, &old_chunks).await, 500);
    let report = db.writer().retain(now, 30, 100).await.expect("retain");
    assert_eq!(report.frames_removed, 500);
    assert!(report.segments_shredded >= 1);
    assert_eq!(vector_rows(&db, &old_chunks).await, 0, "shredded frames' vectors");
    assert_eq!(chunks_of(&db, &old_ids).await.len(), 0, "shredded frames' chunks");
    assert_eq!(scalar(&db, "SELECT count(*) FROM chunk_vec").await, 300);
    assert_eq!(scalar(&db, "SELECT count(*) FROM chunks").await, 300);
    assert_eq!(scalar(&db, "SELECT count(*) FROM chunk_members").await, 300);
    let state = db.reader().index_state().await.expect("state");
    assert_eq!((state.vectors, state.next_vectors), (300, 0), "the kept counts match the table");
    eprintln!(
        "item4: retention: {} segment(s) shredded, 500 frames, 500 chunks, 500 chunk_vec rows removed",
        report.segments_shredded
    );
}

/// Item 5: a model change re-embeds everything while search keeps answering.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item5_a_model_change_reembeds_and_search_answers_throughout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    let start = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;
    seed(&db, 2_000, start, 1_000, "m").await;
    run_to_end(&indexer(&db, engine("model-a", Duration::ZERO, &governor), 2_000_000, fast()))
        .await;

    // Model B at a pace that leaves time to query during the change.
    let b = Arc::new(indexer(
        &db,
        engine("model-b", Duration::from_millis(15), &governor),
        2_000_000,
        IndexerConfig { idle: Duration::from_millis(10), ..IndexerConfig::default() },
    ));
    let running = tokio::spawn({
        let b = Arc::clone(&b);
        async move { b.run().await }
    });
    let (mut on_a_during, mut on_b, mut queries) = (0_u32, 0_u32, 0_u32);
    let switched = Instant::now();
    loop {
        let state = db.reader().index_state().await.expect("state");
        let model = state.model_id.clone().expect("a search model");
        let hits = db.reader().nearest_chunks(&model, unit("query"), 5).await.expect("knn");
        assert_eq!(
            hits.len(),
            5,
            "search returned nothing on {model} (next {:?})",
            state.next_model_id
        );
        queries += 1;
        match (model.as_str(), state.next_model_id.as_deref()) {
            ("model-a", Some("model-b")) => on_a_during += 1,
            ("model-b", None) => {
                on_b += 1;
                if on_b >= 3 {
                    break;
                }
            }
            ("model-a", None) => {}
            other => panic!("unexpected state {other:?}"),
        }
        assert!(switched.elapsed() < Duration::from_secs(120), "the change did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    b.stop();
    running.await.expect("join");
    eprintln!(
        "item5: {queries} searches during the change, {on_a_during} answered by model-a while model-b was built, all with 5 hits; switched in {:.1} s",
        switched.elapsed().as_secs_f64()
    );
    assert!(on_a_during >= 10, "the change was too fast to observe: {on_a_during}");
    assert_eq!(scalar(&db, "SELECT count(*) FROM chunk_vec").await, 2_000);
    assert_eq!(scalar(&db, "SELECT count(*) FROM chunk_vec_next").await, 0);
    let state = db.reader().index_state().await.expect("state");
    assert_eq!((state.vectors, state.next_vectors), (2_000, 0), "the kept counts match the tables");
    assert_eq!(scalar(&db, "SELECT count(*) FROM chunks WHERE model_id = 'model-b'").await, 2_000);
    // The vectors are model B's: a chunk's own B vector finds it first.
    let (id, text): (i64, String) = db
        .reader()
        .read(|conn| {
            conn.query_row(
                "SELECT id, text FROM chunks ORDER BY id LIMIT 1 OFFSET 700",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .expect("chunk");
    let hits = db
        .reader()
        .nearest_chunks("model-b", unit(&format!("model-b{text}")), 1)
        .await
        .expect("knn");
    assert_eq!(hits[0].chunk_id, id);
    assert!(hits[0].distance < 1e-5);
}

/// Item 6: cap 1,000; the oldest lose their vectors, keyword search still
/// finds their text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item6_the_cap_drops_the_oldest_and_keyword_search_still_finds_them() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    let start = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;
    let frames = seed(&db, 1_500, start, 1_000, "cap").await;
    let indexer = indexer(&db, engine("model-a", Duration::ZERO, &governor), 1_000, fast());
    run_to_end(&indexer).await;
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!(
        (progress.total, progress.indexed, progress.capped, progress.pending),
        (1_500, 1_000, 500, 0)
    );
    assert_eq!(scalar(&db, "SELECT count(*) FROM chunk_vec").await, 1_000);
    assert_eq!(indexer.store().capped(), 500);
    let newest_capped = scalar(&db, "SELECT max(ts) FROM chunks WHERE skip = 'capped'").await;
    let oldest_kept = scalar(&db, "SELECT min(ts) FROM chunks WHERE embedded_at IS NOT NULL").await;
    assert!(newest_capped < oldest_kept, "the dropped vectors are the oldest");
    assert_eq!(newest_capped, frames[499].1);

    // The oldest frame: no vector, still found by keyword.
    let (oldest, _) = frames[0];
    let oldest_chunk = chunks_of(&db, &[oldest]).await[0].1;
    assert_eq!(vector_rows(&db, &[oldest_chunk]).await, 0);
    let page = db.reader().search(SearchQuery::new("cap0x7")).await.expect("search");
    assert_eq!(page.hits.len(), 1);
    assert_eq!(page.hits[0].frame_id.as_raw(), oldest);
    let text = scalar_text(&db, oldest_chunk).await;
    let hits = db
        .reader()
        .nearest_chunks("model-a", unit(&format!("model-a{text}")), 10)
        .await
        .expect("knn");
    assert!(
        hits.iter().all(|hit| hit.chunk_id != oldest_chunk),
        "a capped chunk came back from vectors"
    );
    eprintln!(
        "item6: cap 1000 over 1500 chunks: 500 oldest dropped (newest dropped ts +{} s < oldest kept +{} s); keyword search still finds the oldest frame",
        (newest_capped - start) / 1_000,
        (oldest_kept - start) / 1_000
    );
}

async fn scalar_text(db: &CaptureDb, chunk: i64) -> String {
    db.reader()
        .read(move |conn| {
            conn.query_row("SELECT text FROM chunks WHERE id = ?1", [chunk], |row| row.get(0))
                .map_err(|_| DbError::Operation)
        })
        .await
        .expect("text")
}

/// Item 7: `InsertFrame` latency while 100,000 chunks are chunked and
/// embedded. The engine is not paced, so the writer gets index writes back
/// to back: the most contention capture can meet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "slow: seeds 100,000 frames"]
async fn item7_insert_frame_p99_during_a_hundred_thousand_chunk_backfill() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let governor = governor();
    let start = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;
    let seeded = Instant::now();
    seed(&db, 100_000, start, 100, "bf").await;
    eprintln!("item7: seeded 100000 frames in {:.1} s", seeded.elapsed().as_secs_f64());
    let live_ts = start + 4 * HOUR;
    let live = db.writer().segment_for(live_ts).await.expect("segment");
    let app = db.writer().upsert_app("com.example.live", "Live").await.expect("app");

    let indexer = Arc::new(indexer(
        &db,
        engine("model-a", Duration::ZERO, &governor),
        2_000_000,
        IndexerConfig { idle: Duration::from_millis(10), ..IndexerConfig::default() },
    ));
    let busy = Arc::new(AtomicBool::new(true));
    let began = Instant::now();
    let running = tokio::spawn({
        let indexer = Arc::clone(&indexer);
        async move { indexer.run().await }
    });
    let watcher = tokio::spawn({
        let reader = db.reader().clone();
        let busy = Arc::clone(&busy);
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let progress = reader.index_progress().await.expect("progress");
                if progress.sources_waiting == 0
                    && progress.pending == 0
                    && progress.total >= 100_000
                {
                    busy.store(false, Ordering::SeqCst);
                    return progress;
                }
            }
        }
    });

    let mut samples = Vec::new();
    let mut index = 0_i64;
    while busy.load(Ordering::SeqCst) {
        let started = Instant::now();
        let reply = db
            .writer()
            .try_insert_frame(FrameWrite {
                id: None,
                ts: live_ts + index,
                segment_id: live,
                monitor_id: 1,
                app_id: app,
                window_title: None,
                url: None,
                media_path: None,
                phash: None,
                text_source: TextSource::Ax,
                redaction_count: 0,
                text: "live capture".to_owned(),
            })
            .expect("queue");
        reply.await.expect("reply").expect("insert");
        samples.push(started.elapsed());
        index += 1;
        // A capture-like rate: at most one frame every 10 ms.
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let progress = watcher.await.expect("watcher");
    let backfill = began.elapsed();
    indexer.stop();
    running.await.expect("join");
    samples.sort_unstable();
    let at = |p: usize| samples[(samples.len() * p / 100).min(samples.len() - 1)];
    let (p50, p99, max) = (at(50), at(99), samples[samples.len() - 1]);
    eprintln!(
        "item7: backfill of {} chunks took {:.1} s; {} live inserts: p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms",
        progress.total,
        backfill.as_secs_f64(),
        samples.len(),
        p50.as_secs_f64() * 1e3,
        p99.as_secs_f64() * 1e3,
        max.as_secs_f64() * 1e3,
    );
    assert!(samples.len() >= 200, "too few samples: {}", samples.len());
    assert!(p99 < Duration::from_millis(250), "p99 {p99:?}");
    if std::env::var_os("AFTERSIGHT_PERF_BUDGET").is_some() {
        assert!(p99 < Duration::from_millis(50), "budget: p99 {p99:?}");
    }
}
