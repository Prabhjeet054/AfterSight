//! Passages per second for `multilingual-e5-small`, 128-token passages
//! (prefix and special tokens included), batches of 32, under governor
//! permits as in the daemon. Needs the eval model:
//!
//! ```sh
//! python3 -I evals/embed/fetch_models.py
//! cargo bench --profile eval -p aftersight-embed --bench embed
//! ```
//!
//! The `eval` profile (release optimisation, debug assertions) because the
//! test model key that installs the eval model does not compile in release.

#[path = "../../aftersight-audio/examples/support/verified_stt.rs"]
#[allow(clippy::pedantic)]
mod verified_stt;

use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion, Throughput};

use aftersight_embed::{EmbedConfig, EmbedKind, Embedder, GovernedEmbedder, OnnxConfig, Provider};
use aftersight_governor::Governor;

const MODEL: &str = "multilingual-e5-small";
const TOKENS: usize = 128;

/// Distinct meeting-note passages of exactly [`TOKENS`] tokens each.
fn passages(embedder: &GovernedEmbedder, count: usize) -> Vec<String> {
    let words = "the quarterly planning meeting covered hiring for the search team the \
        roadmap for semantic indexing budget review action items for Dana and Lee and a \
        follow up on the customer escalation from last week before the Friday release";
    let words: Vec<&str> = words.split_whitespace().collect();
    (0..count)
        .map(|index| {
            let mut text = format!("note {index}:");
            let mut word = index;
            while embedder.token_count(&text, EmbedKind::Passage).expect("tokens") < TOKENS {
                text.push(' ');
                text.push_str(words[word % words.len()]);
                word += 1;
            }
            while embedder.token_count(&text, EmbedKind::Passage).expect("tokens") > TOKENS {
                text.pop();
            }
            text
        })
        .collect()
}

fn bench(c: &mut Criterion) {
    if !verified_stt::is_fetched(MODEL) {
        eprintln!("skipped: run python3 -I evals/embed/fetch_models.py first");
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
    let model = runtime.block_on(verified_stt::open_or_install(&verified_stt::store_dir(), MODEL));
    let mut group = c.benchmark_group("embed_128_token_passages");
    group.sample_size(10).measurement_time(Duration::from_secs(20));
    for (name, threads, provider, count) in [
        ("cpu_2_threads", 2, Provider::Cpu, 32),
        ("cpu_4_threads", 4, Provider::Cpu, 32),
        ("coreml", 2, Provider::CoreMl, 256),
        // The CPU unless built for Windows with `--features directml`.
        ("directml", 2, Provider::DirectMl, 256),
    ] {
        let embedder = GovernedEmbedder::onnx(
            &model,
            OnnxConfig { threads, provider },
            EmbedConfig::default(),
            Governor::standalone(),
        )
        .expect("load");
        let texts = passages(&embedder, count);
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        group.throughput(Throughput::Elements(count as u64));
        group.bench_function(name, |b| {
            b.iter(|| black_box(embedder.embed(&refs, EmbedKind::Passage).expect("embed")));
        });
    }
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
