//! The searcher: default modes, every way the embedder can be unavailable
//! (each a keyword page flagged `semantic_unavailable`, never an error),
//! and the reranker slot.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::Metrics;
use aftersight_db::{
    CaptureDb, DbError, Degraded, HitSource, HybridHit, HybridQuery, MatchedBy, SearchMode,
};
use aftersight_governor::{FixedInputs, Governor, GovernorConfig, GovernorSources, ThermalLevel};

use crate::index_tests::{embedder, frames, governor, indexer, open, HOUR};
use crate::{EmbedError, HybridSearcher, Reranker, SearchConfig};

const T0: i64 = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;

/// 30 frames, chunked and embedded with `model-a`.
async fn indexed(dir: &std::path::Path) -> (CaptureDb, Vec<i64>) {
    let db = open(dir);
    let ids = frames(&db, 30, T0, "old").await;
    let indexer = indexer(&db, "model-a", &governor(), 2_000_000);
    for _ in 0..1_000 {
        if !indexer.round().await.expect("round").more {
            break;
        }
    }
    let progress = db.reader().index_progress().await.expect("progress");
    assert_eq!((progress.total, progress.indexed), (30, 30));
    (db, ids)
}

async fn chunk_text(db: &CaptureDb, frame: i64) -> String {
    db.reader()
        .read(move |conn| {
            conn.query_row(
                "SELECT c.text FROM chunks c JOIN chunk_members m ON m.chunk_id = c.id
                 WHERE m.source = 'frame' AND m.source_id = ?1",
                [frame],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        })
        .await
        .expect("chunk text")
}

fn first(hits: &[HybridHit]) -> (HitSource, i64) {
    (hits[0].source, hits[0].id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hybrid_is_the_default_and_the_query_vector_finds_its_chunk() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, ids) = indexed(dir.path()).await;
    let searcher = HybridSearcher::new(
        db.reader().clone(),
        Some(embedder("model-a", &governor())),
        SearchConfig::default(),
    );
    // The test engine embeds text by hash, so a query equal to frame 5's
    // chunk text has that chunk's vector exactly.
    let text = chunk_text(&db, ids[5]).await;
    let page = searcher.search(HybridQuery::new(text.trim())).await.expect("search");
    assert_eq!((page.mode, page.degraded), (SearchMode::Hybrid, None));
    assert_eq!(first(&page.hits), (HitSource::Frame, ids[5]));
    assert!(page.hits[0].matched_by.contains(&MatchedBy::Semantic));
    assert!(page.hits[0].snippet.contains("old5x0"), "{}", page.hits[0].snippet);

    // Keyword only for one unique word.
    let keyword = HybridQuery { mode: Some(SearchMode::Keyword), ..HybridQuery::new("old7x3") };
    let page = searcher.search(keyword).await.expect("keyword");
    assert_eq!(page.hits.len(), 1);
    assert_eq!(first(&page.hits), (HitSource::Frame, ids[7]));
    assert_eq!(page.hits[0].matched_by, [MatchedBy::Keyword]);

    // Semantic search off: hybrid is no longer the default, and asking for
    // semantic gets keyword, flagged.
    searcher.set_config(SearchConfig { semantic_enabled: false, alpha: 0.5 });
    let page = searcher.search(HybridQuery::new("old7x3")).await.expect("off");
    assert_eq!((page.mode, page.degraded), (SearchMode::Keyword, None));
    let semantic = HybridQuery { mode: Some(SearchMode::Semantic), ..HybridQuery::new("old7x3") };
    let page = searcher.search(semantic).await.expect("off, semantic");
    assert_eq!(
        (page.mode, page.degraded),
        (SearchMode::Keyword, Some(Degraded::SemanticUnavailable))
    );
    assert_eq!(first(&page.hits), (HitSource::Frame, ids[7]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unavailable_embedder_gives_keyword_results_flagged_not_an_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, ids) = indexed(dir.path()).await;
    let expect_degraded = |page: &aftersight_db::HybridPage, why: &str| {
        assert_eq!(
            (page.mode, page.degraded),
            (SearchMode::Keyword, Some(Degraded::SemanticUnavailable)),
            "{why}"
        );
        assert_eq!(first(&page.hits), (HitSource::Frame, ids[9]), "{why}");
    };
    let query = || HybridQuery::new("old9x4");

    // No model installed.
    let searcher = HybridSearcher::new(db.reader().clone(), None, SearchConfig::default());
    expect_degraded(&searcher.search(query()).await.expect("no model"), "no model");

    // Installed, then removed.
    searcher.set_embedder(Some(embedder("model-a", &governor())));
    let page = searcher.search(query()).await.expect("installed");
    assert_eq!((page.mode, page.degraded), (SearchMode::Hybrid, None));
    searcher.set_embedder(None);
    expect_degraded(&searcher.search(query()).await.expect("removed"), "removed");

    // A different model from the one the vectors came from.
    searcher.set_embedder(Some(embedder("model-b", &governor())));
    expect_degraded(&searcher.search(query()).await.expect("model b"), "other model");

    // A query the scrubber check refuses is not embedded.
    let model_a = embedder("model-a", &governor());
    searcher.set_embedder(Some(Arc::clone(&model_a)));
    let secret = HybridQuery::new("old9x4 sk-ant-api03-abcdefghijklmnopqrstuvwx");
    let page = searcher.search(secret).await.expect("refused");
    assert_eq!(page.degraded, Some(Degraded::SemanticUnavailable));
    assert_eq!(model_a.stats().refused, 1);
    assert_eq!(model_a.stats().texts, 0, "nothing was embedded");

    // The governor withholds embedding permits (heat): the search waits at
    // most the embed budget, then answers by keyword.
    let inputs = Arc::new(FixedInputs::new());
    let paused = Governor::new(
        GovernorConfig::default(),
        GovernorSources::fixed(&inputs),
        Arc::new(Metrics::new()),
    );
    inputs.set_thermal(ThermalLevel::Serious);
    paused.poll_now();
    assert!(!paused.allows(aftersight_governor::WorkClass::Embed));
    searcher.set_embedder(Some(embedder("model-a", &paused)));
    let started = Instant::now();
    let page = searcher.search(query()).await.expect("paused");
    let took = started.elapsed();
    expect_degraded(&page, "governor paused");
    assert!(took < Duration::from_millis(200), "no wait for a permit that is not coming: {took:?}");
    eprintln!("governor paused: keyword answer in {:.0} ms", took.as_secs_f64() * 1e3);

    // A short deadline: the embed budget is half of it.
    let short = HybridQuery { timeout: Some(Duration::from_millis(300)), ..query() };
    let started = Instant::now();
    expect_degraded(&searcher.search(short).await.expect("short"), "short deadline");
    assert!(started.elapsed() < Duration::from_millis(300));
}

/// Reverses a page.
struct Reverse;

impl Reranker for Reverse {
    fn model_id(&self) -> &'static str {
        "reverse"
    }

    fn rerank(&self, _query: &str, hits: &mut [HybridHit]) -> Result<(), EmbedError> {
        hits.reverse();
        Ok(())
    }
}

/// Fails after scrambling.
struct Broken;

impl Reranker for Broken {
    fn model_id(&self) -> &'static str {
        "broken"
    }

    fn rerank(&self, _query: &str, hits: &mut [HybridHit]) -> Result<(), EmbedError> {
        hits.rotate_left(1);
        Err(EmbedError::Engine("broken reranker"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reranker_reorders_each_page_and_paging_follows_the_fused_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (db, _) = indexed(dir.path()).await;
    let make = |reranker: Option<Arc<dyn Reranker>>| {
        let searcher = HybridSearcher::new(
            db.reader().clone(),
            Some(embedder("model-a", &governor())),
            SearchConfig::default(),
        );
        match reranker {
            Some(reranker) => searcher.with_reranker(reranker),
            None => searcher,
        }
    };
    let pages = |searcher: HybridSearcher| async move {
        let mut out = Vec::new();
        let mut cursor = None;
        loop {
            let query = HybridQuery { limit: 7, cursor, ..HybridQuery::new("frame") };
            let page = searcher.search(query).await.expect("page");
            out.push(page.hits.iter().map(|hit| hit.id).collect::<Vec<_>>());
            cursor = page.next;
            if cursor.is_none() {
                return out;
            }
        }
    };
    let plain = pages(make(None)).await;
    let reversed = pages(make(Some(Arc::new(Reverse)))).await;
    let broken = pages(make(Some(Arc::new(Broken)))).await;
    assert_eq!(plain.iter().map(Vec::len).sum::<usize>(), 30);
    assert_eq!(plain.len(), reversed.len());
    for (plain, reversed) in plain.iter().zip(&reversed) {
        let mut expected = plain.clone();
        expected.reverse();
        assert_eq!(*reversed, expected, "each page reversed, the same hits");
    }
    assert_eq!(broken, plain, "a failing reranker leaves the fused order");
}
