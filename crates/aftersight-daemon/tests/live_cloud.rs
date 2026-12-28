//! TP2-13: one real call to each cloud provider, with the user's own test
//! keys. `#[ignore]`d: they need a key, cost a fraction of a cent, and send
//! the (synthetic) seeded history below to the provider.
//!
//! ```sh
//! chmod 600 ~/keys/anthropic-test.txt
//! AFTERSIGHT_LIVE_ANTHROPIC_KEY_FILE=~/keys/anthropic-test.txt \
//! AFTERSIGHT_LIVE_ANTHROPIC_MODEL=<model id> \
//!   cargo nextest run -p aftersight-daemon --test live_cloud --run-ignored only -E 'test(anthropic)'
//! ```
//!
//! Variables: `tests/support/live_cloud.rs`. Run sheet:
//! `docs/testing/cloud-providers.md`.

#![cfg(feature = "cloud-providers")]

#[path = "support/live_cloud.rs"]
mod live_cloud;

use std::sync::{Arc, Mutex};

use aftersight_core::SystemClock;
use aftersight_egress::Outcome;
use aftersight_llm::ask::testing::{MemoryFrame, MemoryHistory};
use aftersight_llm::cloud::ProviderKind;
use aftersight_llm::{
    AnswerEngine, AnswerEvent, AskConfig, AskRequest, AskScopes, CancellationToken, SourceRef,
};
use aftersight_scrub::outbound::OutboundPolicy;

use live_cloud::{chat, live_from_env, wire_failures, wiring, Recorder};

/// Asks about one seeded frame and checks the whole path: a streamed,
/// validated answer citing that frame, one `ok` ledger row under the
/// grant, a charged cost, and a body with no denied field and no key.
async fn one_real_call(kind: ProviderKind) {
    let live = live_from_env(kind).unwrap_or_else(|why| panic!("{why}"));
    let wired = wiring(&live, 2);
    let recorder =
        Arc::new(Recorder { inner: Arc::clone(&wired.broker), bodies: Mutex::new(Vec::new()) });
    let chat = chat(&live, Arc::clone(&recorder), OutboundPolicy::default());
    let now = aftersight_core::Clock::now_ms(&SystemClock);
    let mut history = MemoryHistory::default();
    history.frames.push(MemoryFrame {
        id: 4_021,
        ts: now - 10 * 60_000,
        app: "Notes".to_owned(),
        bundle_id: "com.example.notes".to_owned(),
        text: "Orbit project status: the launch moved from Tuesday to Friday because QA found a crash."
            .to_owned(),
        url: None,
    });
    let engine = Arc::new(
        AnswerEngine::cloud(
            Arc::new(chat),
            Arc::new(history),
            Arc::new(SystemClock),
            AskConfig::default(),
        )
        .expect("engine"),
    );
    let request = AskRequest {
        question: "When is the Orbit launch now, and why did it move?".to_owned(),
        scopes: AskScopes { read_screen: true, read_audio: false, excluded_bundle_ids: Vec::new() },
        utc_offset_minutes: 0,
    };
    let events = engine.ask(request, CancellationToken::new()).collect().await;
    let pieces = events.iter().filter(|event| matches!(event, AnswerEvent::Text(_))).count();
    let answer = match events.last() {
        Some(AnswerEvent::Done(answer)) => answer,
        other => panic!("{kind:?}: no answer: {other:?}"),
    };
    println!("{kind:?} answer ({pieces} pieces): {}", answer.text);
    assert!(answer.text.contains("Friday"), "{}", answer.text);
    assert!(
        answer.citations.iter().any(|citation| citation.id == SourceRef::Frame(4_021)),
        "the answer cites the frame: {:?}",
        answer.citations
    );
    let usage = answer.cloud.as_ref().expect("usage");
    assert_eq!(usage.model, live.model);
    println!("{kind:?} usage: {usage:?}");

    let bodies = recorder.take();
    assert_eq!(bodies.len(), 1, "one request, no retry");
    let failures = wire_failures(&bodies[0], Some(&live.key_text));
    assert!(failures.is_empty(), "{failures:?}");

    // The ledger row is written when the body is finished.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let rows = wired.ledger.records();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.outcome, Outcome::Ok.label());
    assert!(row.approval.starts_with("grant:"), "{}", row.approval);
    let text = [&row.purpose, &row.host, &row.payload_sha256, &row.approval, &row.outcome];
    assert!(text.iter().all(|field| !field.contains(live.key_text.as_str())));
    println!(
        "{kind:?} ledger: {} {} out={} in={} {}",
        row.host, row.outcome, row.bytes_out, row.bytes_in, row.approval
    );
    assert_eq!(wired.grants.all()[0].used_requests, 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Anthropic call: AFTERSIGHT_LIVE_ANTHROPIC_KEY_FILE, _MODEL"]
async fn live_anthropic_answers_one_question() {
    one_real_call(ProviderKind::Anthropic).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real OpenAI call: AFTERSIGHT_LIVE_OPENAI_KEY_FILE, _MODEL"]
async fn live_openai_answers_one_question() {
    one_real_call(ProviderKind::OpenAi).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real OpenAI-compatible call: AFTERSIGHT_LIVE_COMPAT_KEY_FILE, _MODEL, _BASE_URL"]
async fn live_compat_answers_one_question() {
    one_real_call(ProviderKind::OpenAiCompat).await;
}
