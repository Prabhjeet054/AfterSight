//! evals/retrieval: nDCG@10 and Recall@20 of keyword, semantic and hybrid
//! search over a synthetic 30-day history, with the real
//! `multilingual-e5-small`.
//!
//! ```sh
//! python3 -I evals/embed/fetch_models.py
//! cargo run --profile eval -p aftersight-embed --example retrieval_eval
//! ```
//!
//! It builds a fresh `SQLCipher` capture database in a temporary directory:
//! the hand-written documents of `evals/retrieval/corpus.json` (screen text
//! and meeting turns) inside deterministic filler (about 100 frames a day
//! and a few small-talk meetings), runs the real indexer to the end, then
//! asks each query of `queries.json` in each mode through `HybridSearcher`.
//! Results go to stdout and `evals/retrieval/.cache/results.json`.

#![allow(clippy::cast_precision_loss, clippy::too_many_lines, clippy::cast_possible_truncation)]

#[path = "../../aftersight-audio/examples/support/verified_stt.rs"]
#[allow(clippy::pedantic)]
mod verified_stt;

#[path = "support/corpus.rs"]
mod corpus;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::SystemClock;
use aftersight_db::{HybridQuery, SearchMode, SearchSources};
use aftersight_embed::{
    DbVectorStore, EmbedConfig, GovernedEmbedder, HybridSearcher, Indexer, IndexerConfig,
    OnnxConfig, SearchConfig,
};
use aftersight_governor::Governor;
use corpus::{load, open, repo, text};
use serde_json::json;

const MODEL: &str = "multilingual-e5-small";
/// (label, mode, alpha). The last row is a lexical baseline stronger than
/// Phase 0's all-terms keyword search: the hybrid keyword lists alone
/// (all-terms, then any-term BM25), no vectors.
const RUNS: [(&str, SearchMode, f64); 4] = [
    ("keyword", SearchMode::Keyword, 0.5),
    ("semantic", SearchMode::Semantic, 0.5),
    ("hybrid", SearchMode::Hybrid, 0.5),
    ("bm25 any-term (hybrid, alpha 0)", SearchMode::Hybrid, 0.0),
];

fn ndcg(ranked: &[Option<&str>], relevant: &HashMap<String, u32>, k: usize) -> f64 {
    let gain = |grade: u32| f64::from((1_u32 << grade) - 1);
    let dcg: f64 = ranked
        .iter()
        .take(k)
        .enumerate()
        .map(|(i, doc)| {
            doc.and_then(|doc| relevant.get(doc))
                .map_or(0.0, |grade| gain(*grade) / ((i + 2) as f64).log2())
        })
        .sum();
    let mut ideal: Vec<u32> = relevant.values().copied().collect();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    let idcg: f64 = ideal
        .iter()
        .take(k)
        .enumerate()
        .map(|(i, grade)| gain(*grade) / ((i + 2) as f64).log2())
        .sum();
    if idcg == 0.0 {
        0.0
    } else {
        dcg / idcg
    }
}

fn recall(ranked: &[Option<&str>], relevant: &HashMap<String, u32>, k: usize) -> f64 {
    let found = ranked.iter().take(k).flatten().filter(|doc| relevant.contains_key(**doc)).count();
    found as f64 / relevant.len() as f64
}

fn percentile(samples: &mut [Duration], p: usize) -> f64 {
    samples.sort_unstable();
    samples[(samples.len() * p / 100).min(samples.len() - 1)].as_secs_f64() * 1e3
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let queries = load("queries.json");
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let docs = corpus::build(&db).await;

    // Index with the real model.
    let model = verified_stt::open_or_install(&verified_stt::store_dir(), MODEL).await;
    let embedder = Arc::new(
        GovernedEmbedder::onnx(
            &model,
            OnnxConfig::default(),
            EmbedConfig::default(),
            Governor::standalone(),
        )
        .expect("load"),
    );
    let store = DbVectorStore::new(
        db.reader().clone(),
        db.writer().clone(),
        Arc::new(SystemClock),
        2_000_000,
    );
    let indexer = Indexer::new(
        store,
        Arc::clone(&embedder),
        IndexerConfig {
            chunk_budget: Duration::from_secs(60),
            embed_budget: Duration::from_secs(60),
            idle: Duration::from_millis(10),
            ..IndexerConfig::default()
        },
    );
    let started = Instant::now();
    loop {
        if !indexer.round().await.expect("round").more {
            break;
        }
    }
    let progress = db.reader().index_progress().await.expect("progress");
    eprintln!(
        "index: {} of {} chunks embedded ({} refused) in {:.1} s",
        progress.indexed,
        progress.total,
        progress.refused,
        started.elapsed().as_secs_f64()
    );

    // Search.
    let searcher =
        HybridSearcher::new(db.reader().clone(), Some(embedder), SearchConfig::default());
    let mut table = Vec::new();
    let mut per_query = Vec::new();
    for (label, mode, alpha) in RUNS {
        searcher.set_config(SearchConfig { semantic_enabled: true, alpha });
        let mut ndcgs = Vec::new();
        let mut recalls = Vec::new();
        let mut by_type: HashMap<String, (f64, f64, usize)> = HashMap::new();
        let mut latency = Vec::new();
        for query in queries["queries"].as_array().expect("queries") {
            let relevant: HashMap<String, u32> = query["relevant"]
                .as_object()
                .expect("relevant")
                .iter()
                .map(|(doc, grade)| (doc.clone(), grade.as_u64().expect("grade") as u32))
                .collect();
            let started = Instant::now();
            let page = searcher
                .search(HybridQuery {
                    sources: SearchSources::ALL,
                    limit: 20,
                    mode: Some(mode),
                    ..HybridQuery::new(text(query, "q"))
                })
                .await
                .expect("search");
            latency.push(started.elapsed());
            assert_eq!((page.mode, page.degraded), (mode, None), "{}", text(query, "id"));
            let ranked: Vec<Option<&str>> = page
                .hits
                .iter()
                .map(|hit| docs.get(&(hit.source, hit.id)).map(String::as_str))
                .collect();
            let (n, r) = (ndcg(&ranked, &relevant, 10), recall(&ranked, &relevant, 20));
            ndcgs.push(n);
            recalls.push(r);
            let entry = by_type.entry(text(query, "type")).or_insert((0.0, 0.0, 0));
            *entry = (entry.0 + n, entry.1 + r, entry.2 + 1);
            per_query.push(json!({
                "mode": label,
                "id": text(query, "id"),
                "ndcg10": n,
                "recall20": r,
                "top": ranked.iter().take(20).map(|doc| doc.unwrap_or("-")).collect::<Vec<_>>(),
            }));
        }
        let mean = |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64;
        let mut types: Vec<_> = by_type.into_iter().collect();
        types.sort_by(|a, b| a.0.cmp(&b.0));
        table.push(json!({
            "mode": label,
            "ndcg10": mean(&ndcgs),
            "recall20": mean(&recalls),
            "p50_ms": percentile(&mut latency, 50),
            "p95_ms": percentile(&mut latency, 95),
            "by_type": types.iter().map(|(t, (n, r, c))| json!({"type": t, "queries": c, "ndcg10": n / *c as f64, "recall20": r / *c as f64})).collect::<Vec<_>>(),
        }));
    }

    println!("\n| Mode | nDCG@10 | Recall@20 | p50 ms | p95 ms |");
    println!("| --- | --- | --- | --- | --- |");
    for row in &table {
        println!(
            "| {} | {:.3} | {:.3} | {:.1} | {:.1} |",
            row["mode"].as_str().unwrap_or(""),
            row["ndcg10"].as_f64().unwrap_or(0.0),
            row["recall20"].as_f64().unwrap_or(0.0),
            row["p50_ms"].as_f64().unwrap_or(0.0),
            row["p95_ms"].as_f64().unwrap_or(0.0)
        );
    }
    println!("\n| Mode | Type | Queries | nDCG@10 | Recall@20 |");
    println!("| --- | --- | --- | --- | --- |");
    for row in &table {
        for t in row["by_type"].as_array().into_iter().flatten() {
            println!(
                "| {} | {} | {} | {:.3} | {:.3} |",
                row["mode"].as_str().unwrap_or(""),
                t["type"].as_str().unwrap_or(""),
                t["queries"],
                t["ndcg10"].as_f64().unwrap_or(0.0),
                t["recall20"].as_f64().unwrap_or(0.0)
            );
        }
    }
    // Testing 17 item 1: hybrid nDCG@10 at least keyword + 0.10, and hybrid
    // Recall@20 at least 0.85.
    let score = |label: &str, key: &str| {
        table
            .iter()
            .find(|row| row["mode"] == label)
            .and_then(|row| row[key].as_f64())
            .unwrap_or(0.0)
    };
    let (keyword, hybrid, recall) =
        (score("keyword", "ndcg10"), score("hybrid", "ndcg10"), score("hybrid", "recall20"));
    let passed = hybrid >= keyword + 0.10 && recall >= 0.85;
    println!(
        "\nhybrid nDCG@10 {hybrid:.3} vs keyword {keyword:.3} + 0.10; hybrid Recall@20 {recall:.3} vs 0.85: {}",
        if passed { "PASS" } else { "FAIL" }
    );
    let out = repo().join("evals/retrieval/.cache");
    std::fs::create_dir_all(&out).expect("cache dir");
    let results = json!({ "model": MODEL, "summary": table, "queries": per_query });
    std::fs::write(out.join("results.json"), serde_json::to_vec_pretty(&results).expect("json"))
        .expect("write");
    eprintln!("wrote evals/retrieval/.cache/results.json");
    if !passed {
        std::process::exit(1);
    }
}
