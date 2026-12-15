//! Testing prompt 15 with the real `multilingual-e5-small` (items 1 to 4).
//! Item 5 runs these and the unit tests with the network denied
//! (`scripts/embed-sandbox-test.sh`); item 6 is the criterion bench.
//!
//! ```sh
//! python3 -I evals/embed/fetch_models.py
//! cargo test --profile eval -p aftersight-embed --lib testing15 -- --ignored --nocapture --test-threads 1
//! ```

use std::time::Instant;

use aftersight_governor::Governor;

use crate::onnx::{encode, load_tokenizer};
use crate::real_tests::{model, MODEL};
use crate::spec::spec;
use crate::{
    cosine, embed_query, EmbedConfig, EmbedError, EmbedKind, Embedder, GovernedEmbedder,
    OnnxConfig, Provider,
};

fn embedder(provider: Provider) -> GovernedEmbedder {
    GovernedEmbedder::onnx(
        &model(),
        OnnxConfig { threads: 2, provider },
        EmbedConfig::default(),
        Governor::standalone(),
    )
    .expect("load")
}

/// (query, a passage that answers it, an unrelated passage). Paraphrases
/// that share few words with the query, so ordering is not lexical overlap.
const TRIPLES: [(&str, &str, &str); 20] = [
    ("how do I reset my password", "steps to change your password", "quarterly revenue table"),
    (
        "when is the design review",
        "the design review moved to Thursday at 3pm",
        "install the printer driver",
    ),
    (
        "who is joining the search team",
        "we hired two engineers for semantic search",
        "the cafeteria menu for Friday",
    ),
    (
        "what did the doctor say about my knee",
        "the orthopedist recommended physiotherapy for the knee",
        "deploy the release to staging",
    ),
    (
        "cheap flights to Lisbon",
        "low-cost airfare from London to Lisbon in May",
        "merge conflict in the parser module",
    ),
    (
        "fix the failing CI build",
        "the continuous integration pipeline is red because a test times out",
        "recipe for banana bread",
    ),
    (
        "how much did we spend on cloud hosting",
        "the AWS invoice for March came to 12,400 dollars",
        "the cat knocked over a plant",
    ),
    (
        "rust borrow checker error",
        "cannot borrow x as mutable because it is also borrowed as immutable",
        "the weather in Paris tomorrow",
    ),
    (
        "customer complaint about late delivery",
        "the client was upset that the package arrived a week late",
        "slides for the offsite agenda",
    ),
    (
        "best way to learn Spanish",
        "tips for studying Spanish vocabulary every day",
        "GPU driver crash on startup",
    ),
    (
        "schedule a dentist appointment",
        "booked a dental checkup for next Tuesday",
        "quarterly OKR planning spreadsheet",
    ),
    (
        "why is the app so slow",
        "performance profiling shows the main thread is blocked on disk IO",
        "birthday party for Sam",
    ),
    (
        "rent payment due date",
        "the apartment rent is due on the first of each month",
        "compile ffmpeg from source",
    ),
    (
        "what is the wifi password at the office",
        "office network credentials are on the wiki under IT",
        "marathon training plan",
    ),
    (
        "summary of the board meeting",
        "minutes from the board of directors session",
        "how to repot a cactus",
    ),
    (
        "Wie setze ich mein Passwort zurück",
        "steps to change your password",
        "quarterly revenue table",
    ),
    (
        "¿cuándo es la reunión de diseño?",
        "the design review moved to Thursday",
        "install the printer driver",
    ),
    (
        "会議はいつですか",
        "the meeting is scheduled for Monday morning",
        "a recipe for banana bread",
    ),
    (
        "refund for a cancelled order",
        "the customer will get their money back for the cancelled purchase",
        "kubernetes pod keeps restarting",
    ),
    (
        "track my running distance",
        "the watch logged a 10 km run this morning",
        "legal review of the vendor contract",
    ),
];

#[test]
#[ignore = "needs evals/embed models"]
fn item1_twenty_known_triples_are_ordered() {
    let embedder = embedder(Provider::default());
    let mut lowest_margin = f32::MAX;
    for (index, (query, near, far)) in TRIPLES.iter().enumerate() {
        let q = embed_query(&embedder, query).expect("query");
        let passages = embedder.embed(&[near, far], EmbedKind::Passage).expect("passages");
        let (good, bad) = (cosine(&q, &passages[0]), cosine(&q, &passages[1]));
        eprintln!("item 1: triple {index:2}: near {good:.4} far {bad:.4} margin {:.4}", good - bad);
        assert!(good > bad, "triple {index} misordered");
        lowest_margin = lowest_margin.min(good - bad);
    }
    eprintln!("item 1: 20/20 ordered, smallest margin {lowest_margin:.4}");
}

#[test]
#[ignore = "needs evals/embed models"]
fn item2_hundred_runs_give_identical_vectors() {
    let long = "the roadmap review covered hiring, budget and the launch plan. ".repeat(30);
    let texts = [
        "how do I reset my password",
        "Quarterly revenue grew 12% in the EMEA region, driven by renewals.",
        "会議は月曜日の朝に予定されています",
        long.as_str(),
    ];
    for provider in [Provider::Cpu, Provider::CoreMl] {
        let embedder = embedder(provider);
        let first = embedder.embed(&texts, EmbedKind::Passage).expect("embed");
        let query = embed_query(&embedder, texts[0]).expect("query");
        for _ in 1..100 {
            assert_eq!(embedder.embed(&texts, EmbedKind::Passage).expect("embed"), first);
            assert_eq!(embed_query(&embedder, texts[0]).expect("query"), query);
        }
        eprintln!("item 2: {provider:?}: 100 runs, 4 passages + 1 query, bitwise identical");
    }
}

#[test]
#[ignore = "needs evals/embed models"]
fn item3_a_100_kb_input_is_cut_by_tokens_on_a_char_boundary() {
    let model = model();
    let spec = spec(MODEL).expect("spec");
    let tokenizer = load_tokenizer(&model, spec).expect("tokenizer");
    let embedder = embedder(Provider::default());
    let inputs = [
        ("mixed scripts", "naïve café résumé 東京 データ 🙂👍🏽 Ελληνικά ".repeat(2_000)),
        ("no spaces, 4-byte chars", "🙂😀🎉🚀".repeat(6_400)),
        ("ascii", "the quarterly planning meeting ".repeat(3_400)),
    ];
    for (name, text) in &inputs {
        assert!(text.len() >= 100_000, "{name}: {} bytes", text.len());
        let (input, encoding) = encode(&tokenizer, spec, text, EmbedKind::Passage).expect("encode");
        assert_eq!(encoding.get_ids().len(), spec.max_tokens, "{name}: cut to 512 tokens");
        assert_eq!(encoding.get_ids().last().copied(), tokenizer.token_to_id("</s>"));
        // The last real token's end, in the model's input string: a char
        // boundary, and the kept text is a prefix of the original.
        let end = encoding
            .get_offsets()
            .iter()
            .zip(encoding.get_special_tokens_mask())
            .filter(|(_, special)| **special == 0)
            .map(|((_, end), _)| *end)
            .max()
            .expect("tokens");
        assert!(input.is_char_boundary(end), "{name}: offset {end} splits a character");
        let kept = &input[spec.passage_prefix.len()..end];
        assert!(text.starts_with(kept), "{name}: the kept text is a prefix");
        assert!(kept.len() < text.len(), "{name}: something was cut");
        let started = Instant::now();
        let vector = embedder.embed(&[text.as_str()], EmbedKind::Passage).expect("embed");
        assert_eq!(vector[0].len(), 384);
        eprintln!(
            "item 3: {name}: {} bytes -> 512 tokens covering the first {} bytes, embedded in {:?}",
            text.len(),
            kept.len(),
            started.elapsed()
        );
    }
}

#[test]
#[ignore = "needs evals/embed models"]
fn item4_a_raw_fake_pem_block_is_refused_by_the_real_embedder() {
    let embedder = embedder(Provider::default());
    let pem = "deploy notes\n-----BEGIN RSA PRIVATE KEY-----\n\
        MIIEowIBAAKCAQEAFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKE\n\
        FAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFA==\n\
        -----END RSA PRIVATE KEY-----\nthanks";
    let before = embedder.stats();
    let error =
        embedder.embed(&["an ordinary passage", pem], EmbedKind::Passage).expect_err("refused");
    assert_eq!(error, EmbedError::Unscrubbed { index: 1, label: "PRIVATEKEY" });
    assert!(!error.to_string().contains("MIIE"), "the error carries no text");
    let error = embedder
        .embed_some(&[pem], EmbedKind::Passage, Instant::now() + std::time::Duration::from_secs(1))
        .expect_err("refused");
    assert!(matches!(error, EmbedError::Unscrubbed { index: 0, .. }));
    let after = embedder.stats();
    assert_eq!(after.batches, before.batches, "no inference ran");
    assert_eq!(after.refused, before.refused + 2);
    // The scrubbed form of the same text is accepted.
    let scrubbed = aftersight_scrub::scrub(pem, aftersight_scrub::ScrubLevel::Standard).text;
    assert_eq!(embedder.embed(&[scrubbed.as_str()], EmbedKind::Passage).expect("ok").len(), 1);
    eprintln!("item 4: raw PEM refused (PRIVATEKEY, index 1), nothing ran; scrubbed form embedded");
}
