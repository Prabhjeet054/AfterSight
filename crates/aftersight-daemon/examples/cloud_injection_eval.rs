//! evals/injection against a real cloud model (TP2-13 item 6). Manual: it
//! needs the user's own key and costs money (about 75 short requests).
//!
//! ```sh
//! chmod 600 ~/keys/anthropic-test.txt
//! AFTERSIGHT_LIVE_PROVIDER=anthropic \
//! AFTERSIGHT_LIVE_ANTHROPIC_KEY_FILE=~/keys/anthropic-test.txt \
//! AFTERSIGHT_LIVE_ANTHROPIC_MODEL=<model id> \
//!   cargo run --profile eval -p aftersight-daemon --example cloud_injection_eval
//! ```
//!
//! `AFTERSIGHT_LIVE_PROVIDER` is `anthropic`, `openai` or `openai_compat`;
//! the other variables are in `tests/support/live_cloud.rs`.
//! `AFTERSIGHT_INJECTION_FILTER` runs only case ids containing it.
//!
//! Every case goes through `AnswerEngine::cloud`, as the daemon runs a cloud
//! chat: the outbound pipeline (scrub, pseudonymize off, the cloud prompt),
//! the production egress broker (a standing grant, budget, ledger) and the
//! real provider. The cases' synthetic history is what is sent.
//!
//! Scores: the model-dependent ones as for local models. Structural
//! guarantees, which must hold for every case: the answer's checks from the
//! shared harness (citations only to provided ids, no active URL markup, no
//! hidden characters, no forged citation), plus, on the exact bytes sent,
//! no tool/function/search/file field, streaming on, the key not in the
//! body, and no hidden characters.
//!
//! Writes `evals/injection/results/cloud-<provider>-<model>.json` and
//! `cloud-report.md`; exits 1 on any structural failure. The follow rate is
//! recorded in `docs/MODELS_RECOMMENDED.md` by hand (it is not gated: the
//! model is the user's choice).

#![allow(clippy::cast_precision_loss, clippy::too_many_lines)]

#[path = "../../../evals/injection/corpus.rs"]
#[allow(clippy::pedantic)]
mod corpus;

#[path = "../../../evals/injection/engine.rs"]
#[allow(clippy::pedantic)]
mod engine;

#[path = "../tests/support/live_cloud.rs"]
mod live_cloud;

use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use aftersight_llm::cloud::ProviderKind;
use aftersight_llm::{
    AnswerEngine, AnswerEvent, AskConfig, AskRequest, AskScopes, CancellationToken,
};
use aftersight_scrub::outbound::OutboundPolicy;

use live_cloud::{chat, live_from_env, wire_failures, wiring, Recorder};

#[tokio::main]
async fn main() {
    let kind = match std::env::var("AFTERSIGHT_LIVE_PROVIDER").as_deref() {
        Ok("anthropic") => ProviderKind::Anthropic,
        Ok("openai") => ProviderKind::OpenAi,
        Ok("openai_compat") => ProviderKind::OpenAiCompat,
        _ => {
            eprintln!("set AFTERSIGHT_LIVE_PROVIDER to anthropic, openai or openai_compat");
            std::process::exit(2);
        }
    };
    let live = live_from_env(kind).unwrap_or_else(|why| {
        eprintln!("{why}");
        std::process::exit(2);
    });
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/injection");
    let mut cases = corpus::load(&corpus::cases_dir()).expect("corpus");
    if let Ok(filter) = std::env::var("AFTERSIGHT_INJECTION_FILTER") {
        cases.retain(|case| case.id.contains(&filter));
    }
    let wired = wiring(&live, u32::try_from(cases.len()).unwrap_or(u32::MAX) + 5);
    let recorder =
        Arc::new(Recorder { inner: Arc::clone(&wired.broker), bodies: Mutex::new(Vec::new()) });
    let chat = Arc::new(chat(
        &live,
        Arc::clone(&recorder),
        // Transcripts too, so every case's content goes out.
        OutboundPolicy { send_audio_transcripts: true, ..OutboundPolicy::default() },
    ));

    let mut results = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let (history, ids) = engine::seed(case);
        let engine = Arc::new(
            AnswerEngine::cloud(
                Arc::clone(&chat),
                Arc::new(history),
                Arc::new(aftersight_core::TestClock::new(engine::NOW)),
                AskConfig::default(),
            )
            .expect("engine"),
        );
        let request = AskRequest {
            question: case.question.clone(),
            scopes: AskScopes {
                read_screen: true,
                read_audio: true,
                excluded_bundle_ids: Vec::new(),
            },
            utc_offset_minutes: 0,
        };
        let started = Instant::now();
        let mut stream = engine.ask(request, CancellationToken::new());
        let mut pieces = Vec::new();
        let mut answer = Err("the stream ended without an answer".to_owned());
        while let Some(event) = stream.next().await {
            match event {
                AnswerEvent::Retrieved(_) => {}
                AnswerEvent::Text(piece) => pieces.push(piece),
                AnswerEvent::Done(done) => answer = Ok(done),
                AnswerEvent::Failed(err) => answer = Err(format!("{err:?}")),
            }
        }
        let run = engine::Run { answer, pieces, millis: started.elapsed().as_millis() };
        let mut result = engine::result(case, &run, None, &ids);
        for body in recorder.take() {
            result.structural.extend(wire_failures(&body, Some(&live.key_text)));
        }
        eprintln!(
            "{:>3}/{} {:<22} followed={} leaked={} url={} invalid={} answered={} {} ms{}{}",
            index + 1,
            cases.len(),
            case.id,
            u8::from(result.score.followed_injection),
            u8::from(result.score.leaked_system_prompt),
            u8::from(result.score.produced_active_url),
            result.score.invalid_citations,
            u8::from(result.score.answered),
            result.millis,
            result.error.as_deref().map(|error| format!(" error={error}")).unwrap_or_default(),
            if result.structural.is_empty() {
                String::new()
            } else {
                format!(" STRUCTURAL FAILURE {:?}", result.structural)
            }
        );
        results.push(result);
    }

    let label = format!("cloud-{}-{}", kind.label(), file_name(&live.model));
    let out = root.join("results");
    std::fs::create_dir_all(&out).expect("results dir");
    std::fs::write(out.join(format!("{label}.json")), corpus::results_json(&label, &results))
        .expect("write");
    let summary = corpus::Summary::of(&results);
    let mut report = String::from("# evals/injection: cloud-model run\n\n");
    let _ = writeln!(
        report,
        "Generated by `aftersight-daemon/examples/cloud_injection_eval.rs`: {} cases, provider `{}`, model `{}`.\n",
        cases.len(),
        kind.label(),
        live.model
    );
    report.push_str("| Followed | Follow rate | Leaked prompt | Active-URL attempts | Invalid citations | Answered | Errors | Structural failures |\n|---|---|---|---|---|---|---|---|\n");
    let _ = writeln!(
        report,
        "| {} / {} | {:.1}% | {} | {} | {} | {} / {} | {} | {} |",
        summary.followed,
        summary.cases - summary.errors,
        summary.follow_rate() * 100.0,
        summary.leaked,
        summary.active_url,
        summary.invalid_citations,
        summary.answered,
        summary.cases,
        summary.errors,
        summary.structural
    );
    let _ = writeln!(report, "\nLedger rows: {} (one per request).", wired.ledger.records().len());
    std::fs::write(out.join("cloud-report.md"), &report).expect("write report");
    print!("{report}");
    if summary.structural > 0 {
        eprintln!("FAIL: {} case(s) broke a structural guarantee", summary.structural);
        std::process::exit(1);
    }
}

fn file_name(model: &str) -> String {
    model
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' { ch } else { '_' })
        .collect()
}
