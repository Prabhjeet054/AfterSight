//! Unit tests with a fake engine: the scrubber check, permits and yielding,
//! batching, pooling, truncation helpers, and the model-change re-embed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_core::Metrics;
use aftersight_governor::{
    Cost, FixedInputs, Governor, GovernorConfig, GovernorSources, PowerSnapshot, WorkClass,
};

use crate::onnx::pool;
use crate::{
    check_scrubbed, cosine, embed_query, reembed, ChunkText, EmbedConfig, EmbedError, EmbedKind,
    Embedder, GovernedEmbedder, InferenceEngine, Pooling, VectorStore,
};

const PEM: &str = "notes\n-----BEGIN OPENSSH PRIVATE KEY-----\n\
    b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
    QyNTUxOQAAACDcFakeFakeFakeFakeFakeFakeFakeFakeFakeFakeFakeFakeAAAA\n\
    -----END OPENSSH PRIVATE KEY-----\nmore notes";
const SEED: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon \
    abandon abandon about";

type Hook = Box<dyn Fn(u64) + Send>;

/// A fake engine: a vector from the text's bytes, and a check that the
/// call holds the only ML core.
struct Fake {
    model: String,
    governor: Mutex<Option<Arc<Governor>>>,
    calls: AtomicU64,
    unheld: AtomicU64,
    on_call: Mutex<Option<Hook>>,
}

impl Fake {
    fn new(model: &str) -> Arc<Self> {
        Arc::new(Self {
            model: model.to_owned(),
            governor: Mutex::new(None),
            calls: AtomicU64::new(0),
            unheld: AtomicU64::new(0),
            on_call: Mutex::new(None),
        })
    }
}

fn fake_vector(text: &str, kind: EmbedKind) -> Vec<f32> {
    let mut out = [0.0_f32; 8];
    for (index, byte) in text.bytes().enumerate() {
        out[index % 8] += f32::from(byte);
    }
    out[0] += if kind == EmbedKind::Query { 1.0 } else { 0.0 };
    let norm = out.iter().map(|value| value * value).sum::<f32>().sqrt().max(1.0);
    out.iter().map(|value| value / norm).collect()
}

impl InferenceEngine for Fake {
    fn infer(&self, texts: &[&str], kind: EmbedKind) -> Result<Vec<Vec<f32>>, EmbedError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(governor) = self.governor.lock().expect("lock").as_ref() {
            // With one ML core, a held permit leaves none for anyone else.
            if governor.try_acquire(WorkClass::Embed, Cost::ONE).is_some() {
                self.unheld.fetch_add(1, Ordering::SeqCst);
            }
        }
        if let Some(hook) = self.on_call.lock().expect("lock").as_ref() {
            hook(call);
        }
        Ok(texts.iter().map(|text| fake_vector(text, kind)).collect())
    }

    fn dim(&self) -> usize {
        8
    }

    fn model_id(&self) -> &str {
        &self.model
    }
}

struct Rig {
    inputs: Arc<FixedInputs>,
    governor: Arc<Governor>,
}

fn rig(cores: u32) -> Rig {
    let inputs = Arc::new(FixedInputs::new());
    let config = GovernorConfig { max_ml_cores: cores, ..GovernorConfig::default() };
    let governor = Governor::new(config, GovernorSources::fixed(&inputs), Arc::new(Metrics::new()));
    governor.poll_now();
    Rig { inputs, governor }
}

fn governed(rig: &Rig, fake: &Arc<Fake>, wait: Duration) -> Arc<GovernedEmbedder> {
    *fake.governor.lock().expect("lock") = Some(Arc::clone(&rig.governor));
    Arc::new(GovernedEmbedder::new(
        Arc::clone(fake) as Arc<dyn InferenceEngine>,
        Arc::clone(&rig.governor),
        EmbedConfig { permit_wait: wait, ..EmbedConfig::default() },
    ))
}

fn texts(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("passage number {index} about the quarterly plan")).collect()
}

fn refs(texts: &[String]) -> Vec<&str> {
    texts.iter().map(String::as_str).collect()
}

// ---- Defense in depth: the scrubber check ----

#[test]
fn unredacted_high_severity_secrets_are_refused_and_the_error_has_no_text() {
    let cases: [(&str, &str); 6] = [
        (PEM, "PRIVATEKEY"),
        (SEED, "SEEDPHRASE"),
        ("deploy with sk-ant-api03-abcdefghijklmnopqrstuvwx today", "ANTHROPICKEY"),
        ("key AKIAIOSFODNN7EXAMPLE in the config", "AWSKEY"),
        ("token ghp_abcdefghijklmnopqrstuvwxyz0123456789 in ci", "GITHUBTOKEN"),
        ("api_key = s3cr3tvalue123", "APIKEY"),
    ];
    for (text, label) in cases {
        let error = check_scrubbed(&["harmless", text]).expect_err(label);
        assert_eq!(error, EmbedError::Unscrubbed { index: 1, label });
        let shown = error.to_string();
        assert!(
            !shown.contains("abandon") && !shown.contains("BEGIN") && !shown.contains("s3cr3t")
        );
    }
}

#[test]
fn text_the_scrubber_already_redacted_passes() {
    for text in [PEM, SEED, "api_key = s3cr3tvalue123", "sk-ant-api03-abcdefghijklmnopqrstuvwx"] {
        let scrubbed = aftersight_scrub::scrub(text, aftersight_scrub::ScrubLevel::Standard).text;
        assert!(scrubbed.contains("[REDACTED:"), "the scrubber redacts it");
        check_scrubbed(&[&scrubbed]).expect("scrubbed text is accepted");
    }
    check_scrubbed(&["how do I reset my password", "", "BEGIN the meeting"]).expect("plain text");
}

#[test]
fn the_embedder_refuses_before_any_inference() {
    let rig = rig(2);
    let fake = Fake::new("fake");
    let embedder = governed(&rig, &fake, Duration::from_secs(1));
    let error = embedder.embed(&["fine", PEM], EmbedKind::Passage).expect_err("refused");
    assert!(matches!(error, EmbedError::Unscrubbed { index: 1, .. }));
    let error = embedder
        .embed_some(&[SEED], EmbedKind::Passage, Instant::now() + Duration::from_secs(1))
        .expect_err("refused");
    assert!(matches!(error, EmbedError::Unscrubbed { index: 0, .. }));
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0, "nothing ran");
    assert_eq!(embedder.stats().refused, 2);
}

// ---- Permits, batching, yielding ----

#[test]
fn every_batch_runs_under_an_embed_permit_in_batches_of_32() {
    let rig = rig(1);
    let fake = Fake::new("fake");
    let embedder = governed(&rig, &fake, Duration::from_secs(1));
    let input = texts(100);
    let vectors = embedder.embed(&refs(&input), EmbedKind::Passage).expect("embed");
    assert_eq!(vectors.len(), 100);
    assert_eq!(fake.calls.load(Ordering::SeqCst), 4, "32 + 32 + 32 + 4");
    assert_eq!(fake.unheld.load(Ordering::SeqCst), 0, "the core was held during every batch");
    assert_eq!(vectors[57], fake_vector(&input[57], EmbedKind::Passage), "order kept");
    assert!(rig.governor.try_acquire(WorkClass::Embed, Cost::ONE).is_some(), "released after");
    let stats = embedder.stats();
    assert_eq!((stats.batches, stats.texts, stats.yields), (4, 100, 0));
}

#[test]
fn a_revoked_permit_stops_at_the_next_batch_boundary() {
    let rig = rig(1);
    let fake = Fake::new("fake");
    let embedder = governed(&rig, &fake, Duration::from_millis(200));
    // The battery falls while the second batch runs.
    let (inputs, governor) = (Arc::clone(&rig.inputs), Arc::clone(&rig.governor));
    *fake.on_call.lock().expect("lock") = Some(Box::new(move |call| {
        if call == 2 {
            inputs.set_power(PowerSnapshot::battery(20));
            governor.poll_now();
        }
    }));
    let input = texts(100);
    let done = embedder
        .embed_some(&refs(&input), EmbedKind::Passage, Instant::now() + Duration::from_secs(1))
        .expect("embed_some");
    assert_eq!(done.len(), 64, "the batch in progress finished, no more");
    assert_eq!(embedder.stats().yields, 1);
    // Still on battery: no permit, so nothing more and `embed` gives up.
    let more = embedder
        .embed_some(&refs(&input[64..]), EmbedKind::Passage, Instant::now())
        .expect("embed_some");
    assert_eq!(more.len(), 0);
    let error = embedder.embed(&["one more"], EmbedKind::Query).expect_err("busy");
    assert_eq!(error, EmbedError::Busy);
    assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn embed_yields_to_waiting_stt_and_then_finishes() {
    let rig = rig(1);
    let fake = Fake::new("fake");
    let embedder = governed(&rig, &fake, Duration::from_secs(5));
    let governor = Arc::clone(&rig.governor);
    let stt_ran = Arc::new(AtomicBool::new(false));
    let stt_flag = Arc::clone(&stt_ran);
    let started = Arc::new(AtomicBool::new(false));
    let started_flag = Arc::clone(&started);
    *fake.on_call.lock().expect("lock") = Some(Box::new(move |call| {
        if call == 1 {
            // STT asks for the only core while the first batch runs.
            let (governor, stt_flag, started_flag) =
                (Arc::clone(&governor), Arc::clone(&stt_flag), Arc::clone(&started_flag));
            std::thread::spawn(move || {
                started_flag.store(true, Ordering::SeqCst);
                let permit = governor
                    .acquire_until(
                        WorkClass::Stt,
                        Cost::ONE,
                        Instant::now() + Duration::from_secs(5),
                    )
                    .expect("stt permit");
                stt_flag.store(true, Ordering::SeqCst);
                drop(permit);
            });
            while !started.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }));
    let input = texts(70);
    let vectors = embedder.embed(&refs(&input), EmbedKind::Passage).expect("embed");
    assert_eq!(vectors.len(), 70);
    assert!(stt_ran.load(Ordering::SeqCst), "STT got the core between batches");
    assert!(embedder.stats().yields >= 1);
}

#[test]
fn batch_size_is_clamped() {
    let rig = rig(2);
    let fake = Fake::new("fake");
    let embedder = GovernedEmbedder::new(
        fake as Arc<dyn InferenceEngine>,
        Arc::clone(&rig.governor),
        EmbedConfig { batch_size: 0, ..EmbedConfig::default() },
    );
    assert_eq!(embedder.config().batch_size, 1);
    assert_eq!(embed_query(&embedder, "q").expect("query").len(), 8);
}

// ---- Pooling ----

#[test]
fn mean_pooling_uses_the_mask_and_normalizes() {
    // Two tokens used, one padded.
    let tokens = [1.0, 0.0, 3.0, 0.0, 100.0, 100.0];
    let vector = pool(&tokens, &[1, 1, 0], 2, Pooling::Mean, true);
    assert_eq!(vector, vec![1.0, 0.0]);
    let raw = pool(&tokens, &[1, 1, 0], 2, Pooling::Mean, false);
    assert_eq!(raw, vec![2.0, 0.0]);
    let cls = pool(&tokens, &[1, 1, 0], 2, Pooling::Cls, false);
    assert_eq!(cls, vec![1.0, 0.0]);
    assert!((cosine(&[3.0, 4.0], &[3.0, 4.0]) - 1.0).abs() < 1e-6);
    assert!(cosine(&[1.0], &[1.0, 2.0]).abs() < f32::EPSILON);
}

#[test]
fn precut_ends_on_a_char_boundary() {
    let text = "é".repeat(10);
    let cut = super::onnx::precut_for_tests(&text, 3);
    assert_eq!(cut, "ééé");
    assert_eq!(super::onnx::precut_for_tests("ab", 3), "ab");
}

// ---- Model change ----

#[derive(Default)]
struct MemoryStore {
    chunks: Vec<ChunkText>,
    ts: BTreeMap<i64, i64>,
    state: Mutex<MemoryState>,
}

#[derive(Default)]
struct MemoryState {
    search: Option<String>,
    vectors: BTreeMap<(String, i64), Vec<f32>>,
    refused: BTreeSet<(String, i64)>,
    stores: u64,
    /// After each store: (old vectors still present, search model).
    during: Vec<(usize, Option<String>)>,
}

impl MemoryStore {
    fn with(count: i64) -> Self {
        let chunks: Vec<ChunkText> = (0..count)
            .map(|id| ChunkText { id, text: format!("chunk {id} text about planning") })
            .collect();
        let ts = (0..count).map(|id| (id, 1_000 + id)).collect();
        Self { chunks, ts, state: Mutex::default() }
    }

    fn count(&self, model: &str) -> usize {
        self.state.lock().expect("lock").vectors.keys().filter(|(m, _)| m == model).count()
    }
}

// The trait's futures are async; this store happens not to wait.
#[allow(clippy::unused_async_trait_impl)]
impl VectorStore for MemoryStore {
    async fn search_model(&self) -> Result<Option<String>, EmbedError> {
        Ok(self.state.lock().expect("lock").search.clone())
    }

    async fn missing(&self, model: &str, limit: usize) -> Result<Vec<ChunkText>, EmbedError> {
        let state = self.state.lock().expect("lock");
        let mut out: Vec<ChunkText> = self
            .chunks
            .iter()
            .filter(|chunk| {
                let key = (model.to_owned(), chunk.id);
                !state.vectors.contains_key(&key) && !state.refused.contains(&key)
            })
            .cloned()
            .collect();
        out.sort_by_key(|chunk| std::cmp::Reverse(self.ts[&chunk.id]));
        out.truncate(limit);
        Ok(out)
    }

    async fn store(&self, model: &str, vectors: Vec<(i64, Vec<f32>)>) -> Result<(), EmbedError> {
        let mut state = self.state.lock().expect("lock");
        for (id, vector) in vectors {
            state.vectors.insert((model.to_owned(), id), vector);
        }
        state.stores += 1;
        let old = state.vectors.keys().filter(|(m, _)| m != model).count();
        let search = state.search.clone();
        state.during.push((old, search));
        Ok(())
    }

    async fn refuse(&self, model: &str, chunk: i64) -> Result<(), EmbedError> {
        self.state.lock().expect("lock").refused.insert((model.to_owned(), chunk));
        Ok(())
    }

    async fn activate(&self, model: &str) -> Result<u64, EmbedError> {
        let mut state = self.state.lock().expect("lock");
        let before = state.vectors.len();
        state.vectors.retain(|(m, _), _| m == model);
        state.search = Some(model.to_owned());
        Ok((before - state.vectors.len()) as u64)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_change_reembeds_everything_and_deletes_old_vectors_only_at_the_end() {
    let rig = rig(2);
    let store = MemoryStore::with(200);
    let stop = AtomicBool::new(false);

    // The index on model A.
    let old = governed(&rig, &Fake::new("model-a"), Duration::from_secs(1));
    let report = reembed(&store, &old, &stop).await.expect("first index");
    assert_eq!((report.embedded, report.removed, report.activated), (200, 0, true));
    assert_eq!(store.count("model-a"), 200);
    assert_eq!(store.search_model().await.expect("search"), Some("model-a".to_owned()));

    // The configured model changes to B.
    store.state.lock().expect("lock").during.clear();
    let new = governed(&rig, &Fake::new("model-b"), Duration::from_secs(1));
    let report = reembed(&store, &new, &stop).await.expect("re-embed");
    assert_eq!((report.embedded, report.removed, report.activated), (200, 200, true));
    let state = store.state.lock().expect("lock");
    assert_eq!(state.during.len(), 4, "64 + 64 + 64 + 8");
    for (old_vectors, search) in &state.during {
        assert_eq!(*old_vectors, 200, "every old vector kept while B was written");
        assert_eq!(search.as_deref(), Some("model-a"), "search stayed on A");
    }
    assert_eq!(state.search.as_deref(), Some("model-b"));
    assert!(state.vectors.keys().all(|(model, _)| model == "model-b"));
    assert_eq!(state.vectors.len(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reembed_goes_recent_first_waits_for_the_governor_and_skips_refused_chunks() {
    let rig = rig(1);
    let mut store = MemoryStore::with(70);
    store.chunks[5].text = PEM.to_owned();
    let stop = AtomicBool::new(false);
    let fake = Fake::new("model-b");
    let embedder = governed(&rig, &fake, Duration::from_millis(100));

    // On battery: nothing may run, so nothing is stored and A stays.
    rig.inputs.set_power(PowerSnapshot::battery(20));
    rig.governor.poll_now();
    let paused =
        tokio::time::timeout(Duration::from_millis(1_500), reembed(&store, &embedder, &stop)).await;
    assert!(paused.is_err(), "still waiting for a permit");
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
    assert_eq!(store.count("model-b"), 0);

    rig.inputs.set_power(PowerSnapshot::ac());
    rig.governor.poll_now();
    let report = reembed(&store, &embedder, &stop).await.expect("re-embed");
    assert_eq!(report.refused, 1, "the chunk with a key block is refused, not embedded");
    assert_eq!(report.embedded, 69);
    assert!(report.activated);
    assert!(!store.state.lock().expect("lock").vectors.contains_key(&("model-b".to_owned(), 5)));
    // Recent first: the first stored batch was the newest 64 chunks.
    let first = fake_vector("chunk 69 text about planning", EmbedKind::Passage);
    assert_eq!(store.state.lock().expect("lock").vectors[&("model-b".to_owned(), 69)], first);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_reembed_keeps_the_old_model_and_continues_later() {
    let rig = rig(2);
    let store = MemoryStore::with(10);
    let stop = AtomicBool::new(true);
    let embedder = governed(&rig, &Fake::new("model-b"), Duration::from_secs(1));
    let report = reembed(&store, &embedder, &stop).await.expect("stopped");
    assert!(!report.activated);
    assert_eq!(store.search_model().await.expect("search"), None);
    stop.store(false, Ordering::SeqCst);
    assert!(reembed(&store, &embedder, &stop).await.expect("continue").activated);
}

#[test]
fn chunk_debug_hides_the_text() {
    let chunk = ChunkText { id: 7, text: "private words".to_owned() };
    let shown = format!("{chunk:?}");
    assert!(shown.contains('7') && !shown.contains("private"));
}
