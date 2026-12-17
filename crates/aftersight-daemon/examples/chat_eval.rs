//! evals/chat: the answer engine with a real local model over the synthetic
//! history of `evals/retrieval` (Testing 20 item 6).
//!
//! ```sh
//! python3 -I evals/embed/fetch_models.py          # once: the search model
//! ollama pull llama3                               # once: a 7-8B instruct model
//! cargo run --profile eval -p aftersight-daemon --example chat_eval
//! ```
//!
//! It builds the 30-day capture database of `evals/retrieval` (3,065
//! frames, 30 meetings), indexes it with the real `multilingual-e5-small`,
//! then asks 20 of the retrieval queries (every fifth) through
//! `AnswerEngine` with `read_audio`, the real Ollama provider (loopback,
//! pinned digest, the signed-binary process check) and the fixed system
//! prompt. For each answer it records whether it is grounded and which
//! labelled documents it cites; citation precision counts a citation as
//! correct when the cited frame or segment is labelled relevant (grade 1
//! or 2) for that query. Unlabelled filler that happens to support the
//! answer counts as wrong here; the manual spot-check in
//! `evals/chat/report.md` judges support by reading.
//!
//! `AFTERSIGHT_CHAT_MODEL` picks the model (default `llama3:latest`).
//! Results go to `evals/chat/.cache/` (git-ignored): `results.json` and
//! `answers.md`.

#![allow(clippy::cast_precision_loss, clippy::too_many_lines)]

#[path = "../../aftersight-audio/examples/support/verified_stt.rs"]
#[allow(clippy::pedantic)]
mod verified_stt;

#[path = "../../aftersight-embed/examples/support/corpus.rs"]
#[allow(clippy::pedantic)]
mod corpus;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use aftersight_capture_macos::MacPortOwnerProbe;
use aftersight_core::{PortOwnerProbe, SystemClock, TestClock};
use aftersight_db::HitSource;
use aftersight_embed::{
    DbVectorStore, EmbedConfig, GovernedEmbedder, HybridSearcher, Indexer, IndexerConfig,
    OnnxConfig, SearchConfig,
};
use aftersight_governor::Governor;
use aftersight_llm::{
    AnswerEngine, AnswerEvent, AskConfig, AskRequest, AskScopes, CancellationToken, DbHistory,
    LlmProvider, OllamaConfig, OllamaProcessCheck, OllamaProvider, PinnedModel, SourceRef,
    Timeouts, DIGEST_CHECK_TTL,
};
use serde_json::json;

/// The signed-binary probe on macOS. Off macOS the example still type-checks
/// and reports no listener, so a run there refuses Ollama.
fn ollama_probe() -> Arc<dyn PortOwnerProbe> {
    #[cfg(target_os = "macos")]
    let probe = Arc::new(MacPortOwnerProbe) as Arc<dyn PortOwnerProbe>;
    #[cfg(not(target_os = "macos"))]
    let probe = Arc::new(NoListener) as Arc<dyn PortOwnerProbe>;
    probe
}

/// Reports that nobody is listening, so this example builds off macOS.
#[cfg(not(target_os = "macos"))]
struct NoListener;

#[cfg(not(target_os = "macos"))]
impl PortOwnerProbe for NoListener {
    fn owners(
        &self,
        _addr: std::net::SocketAddr,
    ) -> Result<Vec<aftersight_core::ProcessIdentity>, aftersight_core::ProbeError> {
        Ok(Vec::new())
    }
}

const EMBED_MODEL: &str = "multilingual-e5-small";
const DAY: i64 = 86_400_000;
/// 2026-11-22 18:00 UTC: the evening after day 29 of the history.
const NOW: i64 = 20_750 * DAY + 30 * DAY - 6 * 3_600_000;

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let queries = corpus::load("queries.json");
    let dir = tempfile::tempdir().expect("tempdir");
    let db = corpus::open(dir.path());
    let started = Instant::now();
    let docs = corpus::build(&db).await;
    eprintln!("corpus: {} labelled rows in {:.1} s", docs.len(), started.elapsed().as_secs_f64());

    let model = verified_stt::open_or_install(&verified_stt::store_dir(), EMBED_MODEL).await;
    let embedder = Arc::new(
        GovernedEmbedder::onnx(
            &model,
            OnnxConfig::default(),
            EmbedConfig::default(),
            Governor::standalone(),
        )
        .expect("load the search model"),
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
    while indexer.round().await.expect("round").more {}
    eprintln!("indexed in {:.1} s", started.elapsed().as_secs_f64());

    let chat_model =
        std::env::var("AFTERSIGHT_CHAT_MODEL").unwrap_or_else(|_| "llama3:latest".to_owned());
    let check = || Arc::new(OllamaProcessCheck::new(ollama_probe()));
    let config = |pinned| OllamaConfig {
        url: "http://127.0.0.1:11434".to_owned(),
        pinned,
        timeouts: Timeouts::default(),
        digest_ttl: DIGEST_CHECK_TTL,
    };
    let discover = OllamaProvider::new(config(None), check()).expect("loopback");
    let models = discover.list_models().await.expect("Ollama.app running on 127.0.0.1:11434");
    let summary = models
        .iter()
        .find(|model| model.name == chat_model)
        .unwrap_or_else(|| panic!("{chat_model} is not installed"));
    let info = discover.model_info(&chat_model).await.expect("model info");
    let provider = OllamaProvider::new(
        config(Some(PinnedModel { name: chat_model.clone(), digest: summary.digest.clone() })),
        check(),
    )
    .expect("loopback");
    let searcher =
        Arc::new(HybridSearcher::new(db.reader().clone(), Some(embedder), SearchConfig::default()));
    let engine = Arc::new(
        AnswerEngine::new(
            Arc::new(provider) as Arc<dyn LlmProvider>,
            Arc::new(DbHistory::new(searcher, db.reader().clone())),
            Arc::new(TestClock::new(NOW)),
            AskConfig::default(),
        )
        .expect("engine"),
    );

    let mut rows = Vec::new();
    let mut answers_md = format!(
        "# Chat eval answers\n\nModel `{chat_model}` ({}, {} parameters, {}), digest `{}`, context {:?}.\n\n",
        summary.family.as_deref().unwrap_or("?"),
        summary.parameter_size.as_deref().unwrap_or("?"),
        summary.quantization.as_deref().unwrap_or("?"),
        &summary.digest[..12],
        info.context_len,
    );
    let (mut grounded, mut not_found, mut cited_total, mut cited_relevant) = (0, 0, 0, 0);
    let mut first_answer_relevant = 0;
    let selected: Vec<_> =
        queries["queries"].as_array().expect("queries").iter().step_by(5).take(20).collect();
    for query in &selected {
        let id = corpus::text(query, "id");
        let question = corpus::text(query, "q");
        let relevant: HashMap<String, u64> = query["relevant"]
            .as_object()
            .expect("relevant")
            .iter()
            .map(|(doc, grade)| (doc.clone(), grade.as_u64().unwrap_or(0)))
            .collect();
        let asked = Instant::now();
        let mut stream = engine.ask(
            AskRequest {
                question: question.clone(),
                scopes: AskScopes {
                    read_screen: true,
                    read_audio: true,
                    excluded_bundle_ids: vec![],
                },
                utc_offset_minutes: 0,
            },
            CancellationToken::new(),
        );
        let mut first_text = None;
        let mut last = None;
        while let Some(event) = stream.next().await {
            if matches!(event, AnswerEvent::Text(_)) {
                first_text.get_or_insert_with(|| asked.elapsed());
            }
            last = Some(event);
        }
        let total = asked.elapsed();
        let answer = match last {
            Some(AnswerEvent::Done(answer)) => answer,
            other => {
                eprintln!("{id}: no answer: {other:?}");
                rows.push(json!({ "id": id, "question": question, "error": format!("{other:?}") }));
                let _ = writeln!(answers_md, "## {id}: {question}\n\nNo answer: `{other:?}`\n");
                continue;
            }
        };
        let label = |source: &SourceRef| {
            let key = match *source {
                SourceRef::Frame(raw) => (HitSource::Frame, raw),
                SourceRef::Transcript(raw) => (HitSource::Transcript, raw),
            };
            docs.get(&key).cloned().unwrap_or_else(|| "?".to_owned())
        };
        let cited: Vec<(String, String)> = answer
            .citations
            .iter()
            .map(|citation| (citation.id.to_string(), label(&citation.id)))
            .collect();
        let relevant_cited = cited.iter().filter(|(_, doc)| relevant.contains_key(doc)).count();
        let is_grounded = answer.grounded && !answer.not_found;
        grounded += usize::from(is_grounded);
        not_found += usize::from(answer.not_found);
        cited_total += cited.len();
        cited_relevant += relevant_cited;
        first_answer_relevant += usize::from(relevant_cited > 0);
        eprintln!(
            "{id}: grounded {is_grounded}, {} citations ({relevant_cited} labelled relevant), {} blocks, {:.1} s",
            cited.len(),
            answer.retrieval.used,
            total.as_secs_f64()
        );
        let _ = writeln!(
            answers_md,
            "## {id} ({}): {question}\n\nLabelled: {}  \nBlocks given: {}; first text after {} ms; whole answer {} ms; grounded: {is_grounded}; invalid citations removed: {}; links made plain: {}; redactions: {}\n\nCited: {}\n\n> {}\n",
            corpus::text(query, "type"),
            relevant.iter().map(|(doc, grade)| format!("{doc} ({grade})")).collect::<Vec<_>>().join(", "),
            answer.retrieval.used,
            first_text.map_or(0, |at| at.as_millis()),
            total.as_millis(),
            answer.invalid_citations,
            answer.links_neutralized,
            answer.redactions,
            if cited.is_empty() {
                "none".to_owned()
            } else {
                cited.iter().map(|(id, doc)| format!("{id} = {doc}")).collect::<Vec<_>>().join(", ")
            },
            answer.text.replace('\n', "\n> "),
        );
        rows.push(json!({
            "id": id,
            "type": corpus::text(query, "type"),
            "question": question,
            "grounded": is_grounded,
            "not_found": answer.not_found,
            "citations": cited.iter().map(|(id, doc)| json!({"id": id, "doc": doc, "relevant": relevant.contains_key(doc)})).collect::<Vec<_>>(),
            "invalid_citations": answer.invalid_citations,
            "links_neutralized": answer.links_neutralized,
            "blocks": answer.retrieval.used,
            "first_text_ms": first_text.map(|at| at.as_millis()),
            "total_ms": total.as_millis(),
            "answer": answer.text,
        }));
    }
    let asked = selected.len();
    let precision = if cited_total == 0 { 0.0 } else { cited_relevant as f64 / cited_total as f64 };
    let summary_line = format!(
        "{asked} questions: grounded {grounded} ({:.0}%), not found {not_found}, \
         at least one relevant citation {first_answer_relevant}; citation precision against labels \
         {cited_relevant}/{cited_total} = {:.2}",
        100.0 * grounded as f64 / asked as f64,
        precision
    );
    println!("{summary_line}");
    let out = corpus::repo().join("evals/chat/.cache");
    std::fs::create_dir_all(&out).expect("cache dir");
    let _ = writeln!(answers_md, "---\n\n{summary_line}");
    std::fs::write(out.join("answers.md"), answers_md).expect("write answers");
    let results = json!({
        "model": chat_model,
        "digest": summary.digest,
        "summary": {
            "questions": asked,
            "grounded": grounded,
            "not_found": not_found,
            "with_relevant_citation": first_answer_relevant,
            "citations": cited_total,
            "relevant_citations": cited_relevant,
            "citation_precision_labels": precision,
        },
        "answers": rows,
    });
    std::fs::write(out.join("results.json"), serde_json::to_vec_pretty(&results).expect("json"))
        .expect("write results");
    eprintln!("wrote evals/chat/.cache/answers.md and results.json");
}
