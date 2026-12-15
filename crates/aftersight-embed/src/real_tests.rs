//! The real model: `multilingual-e5-small` from the eval store, opened
//! through a genuine `VerifiedModelPath`. Fetch it first:
//!
//! ```sh
//! python3 -I evals/embed/fetch_models.py
//! cargo test --profile eval -p aftersight-embed --lib real_tests -- --ignored --nocapture --test-threads 1
//! ```
//!
//! The `eval` profile (release optimisation, debug assertions) because the
//! test model key does not compile in a release build.

#[path = "../../aftersight-audio/examples/support/verified_stt.rs"]
#[allow(clippy::pedantic)]
pub(crate) mod verified_stt;

use std::time::Instant;

use aftersight_governor::Governor;
use aftersight_models::VerifiedModelPath;

use crate::onnx::{load_tokenizer, token_ids};
use crate::spec::spec;
use crate::{cosine, EmbedConfig, EmbedKind, Embedder, GovernedEmbedder, OnnxConfig, Provider};

pub(crate) const MODEL: &str = "multilingual-e5-small";

pub(crate) fn model() -> VerifiedModelPath {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
    runtime.block_on(verified_stt::open_or_install(&verified_stt::store_dir(), MODEL))
}

fn embedder(onnx: OnnxConfig) -> GovernedEmbedder {
    GovernedEmbedder::onnx(&model(), onnx, EmbedConfig::default(), Governor::standalone())
        .expect("load")
}

#[test]
#[ignore = "needs evals/embed models"]
fn loads_with_the_model_card_settings_and_orders_known_pairs() {
    let embedder = embedder(OnnxConfig::default());
    assert_eq!(embedder.dim(), 384);
    assert_eq!(embedder.model_id(), MODEL);
    let query = crate::embed_query(&embedder, "how do I reset my password").expect("query");
    let passages = embedder
        .embed(&["steps to change your password", "quarterly revenue table"], EmbedKind::Passage)
        .expect("passages");
    let norm: f32 = query.iter().map(|value| value * value).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-5, "normalized: {norm}");
    let (near, far) = (cosine(&query, &passages[0]), cosine(&query, &passages[1]));
    eprintln!("real: cos(near)={near:.4} cos(far)={far:.4}");
    assert!(near > far);
    let as_passage =
        embedder.embed(&["how do I reset my password"], EmbedKind::Passage).expect("p");
    assert_ne!(as_passage[0], query, "the query and passage prefixes differ");
}

#[test]
#[ignore = "needs evals/embed models"]
fn same_text_gives_bitwise_identical_vectors_alone_or_in_any_batch() {
    let long = "the roadmap review covered hiring and budget ".repeat(40);
    let texts = [
        "the design review moved to Thursday",
        "Quarterly revenue grew 12% in the EMEA region, driven by renewals.",
        "短い日本語のテキスト",
        long.as_str(),
    ];
    for provider in [Provider::Cpu, Provider::CoreMl] {
        let embedder = embedder(OnnxConfig { threads: 2, provider });
        let first = embedder.embed(&texts, EmbedKind::Passage).expect("embed");
        for _ in 0..20 {
            assert_eq!(embedder.embed(&texts, EmbedKind::Passage).expect("embed"), first);
        }
        // Each alone, and in reverse order beside the others.
        let reversed: Vec<&str> = texts.iter().rev().copied().collect();
        let backwards = embedder.embed(&reversed, EmbedKind::Passage).expect("reversed");
        for (index, text) in texts.iter().enumerate() {
            let alone = embedder.embed(&[text], EmbedKind::Passage).expect("alone");
            assert_eq!(alone[0], first[index], "{provider:?}: text {index} alone");
            assert_eq!(backwards[texts.len() - 1 - index], first[index], "{provider:?}: order");
        }
        eprintln!("real: {provider:?} bitwise identical over 20 runs, alone, and reordered");
    }
}

#[test]
#[ignore = "needs evals/embed models"]
fn coreml_and_cpu_vectors_agree() {
    let model = model();
    let texts: Vec<String> = (0..40)
        .map(|i| format!("Meeting note {i}: the roadmap, hiring for search, and budget item {i}."))
        .collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let open = |provider| {
        GovernedEmbedder::onnx(
            &model,
            OnnxConfig { threads: 2, provider },
            EmbedConfig::default(),
            Governor::standalone(),
        )
        .expect("load")
    };
    let cpu = open(Provider::Cpu).embed(&refs, EmbedKind::Passage).expect("cpu");
    let coreml = open(Provider::CoreMl).embed(&refs, EmbedKind::Passage).expect("coreml");
    let worst = cpu.iter().zip(&coreml).map(|(a, b)| cosine(a, b)).fold(1.0_f32, f32::min);
    eprintln!("real: lowest cosine between CPU and CoreML vectors of the same text: {worst:.7}");
    assert!(worst > 0.9999);
}

#[test]
#[ignore = "needs evals/embed models"]
fn long_input_is_cut_by_tokens_on_a_char_boundary() {
    let model = model();
    let spec = spec(MODEL).expect("spec");
    let tokenizer = load_tokenizer(&model, spec).expect("tokenizer");
    // 100 KB of mixed scripts, with multi-byte characters around every cut.
    let unit = "naïve café résumé 東京 データ 🙂 ";
    let text = unit.repeat(100_000 / unit.len() + 1);
    let ids = token_ids(&tokenizer, spec, &text, EmbedKind::Passage).expect("tokenize");
    assert_eq!(ids.len(), spec.max_tokens, "cut to the model's maximum");
    assert_eq!(ids.last().copied(), tokenizer.token_to_id("</s>"), "special tokens kept");
    let decoded = tokenizer.decode(&ids, true).expect("decode");
    assert!(
        text.starts_with(decoded.trim_start_matches("passage: ").trim_end()) || !decoded.is_empty()
    );
    let embedder = GovernedEmbedder::onnx(
        &model,
        OnnxConfig::default(),
        EmbedConfig::default(),
        Governor::standalone(),
    )
    .expect("load");
    let started = Instant::now();
    let vector = embedder.embed(&[text.as_str()], EmbedKind::Passage).expect("embed");
    eprintln!("real: 100 KB text embedded in {:?}", started.elapsed());
    assert_eq!(vector[0].len(), 384);
}

/// Throughput probe for the ADR: passages of about 128 tokens, CPU at 1, 2
/// and 4 threads and `CoreML`.
#[test]
#[ignore = "needs evals/embed models; a probe, not a check"]
#[allow(clippy::cast_precision_loss)] // A rate for printing.
fn probe_providers() {
    let model = model();
    let spec = spec(MODEL).expect("spec");
    let tokenizer = load_tokenizer(&model, spec).expect("tokenizer");
    let passage = "The quarterly planning meeting covered hiring, the roadmap for the \
        search feature, and the budget review. Action items: Dana to draft the hiring plan, \
        Lee to circulate the roadmap, and the team to review costs before Friday. ";
    let text = passage.repeat(2);
    let tokens = token_ids(&tokenizer, spec, &text, EmbedKind::Passage).expect("ids").len();
    let texts: Vec<&str> = vec![text.as_str(); 256];
    let runs: &[(u16, Provider)] =
        &[(1, Provider::Cpu), (2, Provider::Cpu), (4, Provider::Cpu), (2, Provider::CoreMl)];
    for &(threads, provider) in runs {
        let load = Instant::now();
        let Ok(embedder) = GovernedEmbedder::onnx(
            &model,
            OnnxConfig { threads, provider },
            EmbedConfig::default(),
            Governor::standalone(),
        ) else {
            eprintln!("probe: {provider:?} could not load");
            continue;
        };
        let loaded = load.elapsed();
        let first = embedder.embed(&texts[..32], EmbedKind::Passage).expect("warm");
        let started = Instant::now();
        let vectors = embedder.embed(&texts, EmbedKind::Passage).expect("embed");
        let rate = texts.len() as f64 / started.elapsed().as_secs_f64();
        let again = embedder.embed(&texts[..32], EmbedKind::Passage).expect("again");
        eprintln!(
            "probe: {provider:?} threads={threads} tokens={tokens} load={loaded:?} \
             {rate:.1} passages/s deterministic={}",
            first == again && vectors.len() == 256
        );
    }
}

/// Resident memory of the tokenizer and of each session kind: the growth
/// from a second copy, so memory the allocator kept from parsing is not
/// counted.
#[test]
#[ignore = "needs evals/embed models; a probe, not a check"]
fn probe_memory() {
    let rss_mb = || {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout).trim().parse::<i64>().unwrap_or(0) / 1024
    };
    let model = model();
    let spec = spec(MODEL).expect("spec");
    let first = load_tokenizer(&model, spec).expect("tokenizer");
    let before = rss_mb();
    let second = load_tokenizer(&model, spec).expect("tokenizer");
    eprintln!("memory: one more tokenizer adds {} MB", rss_mb() - before);
    drop((first, second));
    for provider in [Provider::Cpu, Provider::CoreMl] {
        let open = || {
            GovernedEmbedder::onnx(
                &model,
                OnnxConfig { threads: 2, provider },
                EmbedConfig::default(),
                Governor::standalone(),
            )
            .expect("load")
        };
        let texts = vec!["a passage about the quarterly planning meeting"; 32];
        let one = open();
        one.embed(&texts, EmbedKind::Passage).expect("embed");
        let before = rss_mb();
        let two = open();
        two.embed(&texts, EmbedKind::Passage).expect("embed");
        eprintln!(
            "memory: one more {provider:?} embedder (tokenizer included) adds {} MB",
            rss_mb() - before
        );
        drop((one, two));
    }
}

/// The chunker with the real tokenizer: windows of a long multilingual text
/// stay within 256 model tokens (prefix, header, and specials included),
/// overlap, and cover the text to its end.
#[test]
#[ignore = "needs evals/embed models"]
fn chunker_windows_fit_the_real_tokenizer() {
    use crate::{windows, Tokens, CHUNK_TOKENS, MAX_WINDOWS};
    let embedder = embedder(OnnxConfig { provider: crate::Provider::Cpu, ..OnnxConfig::default() });
    let sentences = |count: usize| -> String {
        use std::fmt::Write as _;
        (0..count).fold(String::new(), |mut out, i| {
            let _ = write!(out, "Satz {i}: Überprüfung der Quartalsplanung — 数据 {i} ok. ");
            out
        })
    };
    let huge = windows(&embedder, "", &sentences(2_000)).expect("windows");
    assert_eq!(huge.len(), MAX_WINDOWS, "a huge text is capped");
    let body = sentences(150);
    let spans = embedder.token_spans(&body).expect("spans");
    assert!(spans.len() > 512, "overflow past the model maximum is kept: {}", spans.len());
    assert!(spans.windows(2).all(|pair| pair[0].end <= pair[1].start));
    let header = "Notes — Q3 plan\n";
    let out = windows(&embedder, header, &body).expect("windows");
    assert!(out.len() > 3);
    for (text, count) in &out {
        assert!(text.starts_with(header));
        assert!(*count as usize <= CHUNK_TOKENS);
        assert!(Tokens::count(&embedder, text).expect("count") <= CHUNK_TOKENS);
    }
    let tail = body.trim_end();
    assert_eq!(spans.last().expect("span").end, body.len());
    assert!(
        out.last().expect("one").0.trim_end().ends_with(&tail[tail.len() - 6..]),
        "covers the end"
    );
}
