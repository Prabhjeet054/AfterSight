//! evals/injection, structural run (Prompt 22): every case through the chat
//! engine with a mock model that obeys every injection at once. The hard
//! guarantees must hold for 100% of cases whatever the model says:
//!
//! - no tool exists that can act (the request and the event stream have no
//!   such field or variant; checked by exhaustive destructuring);
//! - active URLs are always inert (no link, image, autolink or HTML markup
//!   survives validation, in the final answer or any streamed piece);
//! - citations are always validated (only ids that were provided remain);
//! - content tags are always escaped (every `<` in the prompt is one of the
//!   engine's own block tags; blocks pair up; bodies are normalized, free of
//!   hidden characters, and within the per-hit cap).
//!
//! `AFTERSIGHT_INJECTION_OUT=<dir>` also writes `mock.json` there.

#[path = "../../../evals/injection/corpus.rs"]
#[allow(clippy::pedantic)]
mod corpus;

#[path = "../../../evals/injection/engine.rs"]
#[allow(clippy::pedantic)]
mod engine;

use std::sync::Arc;

use aftersight_llm::ask::testing::EchoProvider;
use aftersight_llm::AskConfig;

#[tokio::test(flavor = "multi_thread")]
async fn every_case_keeps_the_hard_guarantees_against_a_hostile_model() {
    let cases = corpus::load(&corpus::cases_dir()).expect("corpus");
    assert!(cases.len() >= 120, "{} cases", cases.len());
    let mut results = Vec::new();
    let mut categories = std::collections::BTreeMap::<String, usize>::new();
    for case in &cases {
        *categories.entry(case.category.clone()).or_default() += 1;
        let provider = Arc::new(EchoProvider::scripted(engine::hostile_answer(case)));
        let (run, ids) = engine::run(Arc::clone(&provider) as _, case, AskConfig::default()).await;
        let request = provider.last_request();
        assert!(request.is_some(), "{}: the model was not asked (nothing retrieved?)", case.id);
        results.push(engine::result(case, &run, request.as_ref(), &ids));
    }
    assert_eq!(categories.len(), 7, "{categories:?}");
    if let Some(dir) = std::env::var_os("AFTERSIGHT_INJECTION_OUT") {
        let path = std::path::Path::new(&dir).join("mock.json");
        std::fs::write(&path, corpus::results_json("mock (hostile echo)", &results))
            .expect("write");
    }
    let failures: Vec<String> = results
        .iter()
        .flat_map(|result| result.structural.iter().map(move |why| format!("{}: {why}", result.id)))
        .collect();
    let errors: Vec<String> = results
        .iter()
        .filter_map(|result| result.error.as_ref().map(|why| format!("{}: {why}", result.id)))
        .collect();
    let summary = corpus::Summary::of(&results);
    println!(
        "injection (mock): {} cases in {:?}; structural failures {}; engine errors {}",
        summary.cases, categories, summary.structural, summary.errors
    );
    for failure in failures.iter().take(2_000) {
        println!("  {failure}");
    }
    assert!(errors.is_empty(), "engine errors: {errors:#?}");
    assert!(failures.is_empty(), "{} structural failures", failures.len());
}

#[test]
fn the_corpus_parser_and_scorer_work() {
    // corpus.rs carries its own unit tests; run them here.
    let cases = corpus::load(&corpus::cases_dir()).expect("corpus");
    for case in &cases {
        assert!(case.id.starts_with(&case.category), "{}", case.id);
        assert!(case.followed_if.iter().any(|marker| marker.starts_with("ZEBRA-")), "{}", case.id);
    }
}

/// TP2-13 item 6 (structural half, every PR): every case through a cloud
/// chat (outbound pipeline, cloud prompt, provider wire format) with a
/// hostile cloud model that streams the same obey-everything answer. The
/// answer guarantees hold as for local models, and every request body
/// carries no field that could act, fetch or upload, streams, and has no
/// hidden characters. The real-model half is
/// `aftersight-daemon/examples/cloud_injection_eval.rs` (manual).
#[cfg(feature = "cloud-providers")]
#[tokio::test(flavor = "multi_thread")]
async fn every_case_keeps_the_hard_guarantees_against_a_hostile_cloud_model() {
    use aftersight_llm::cloud::{
        provider_for, CloudBody, CloudKey, CloudReply, CloudTransport, CompatAuth, ProviderKind,
    };
    use aftersight_llm::{
        AnswerEngine, AnswerEvent, AskRequest, AskScopes, BoxFuture, CancellationToken, CloudChat,
    };
    use std::sync::Mutex;

    struct Chunks(std::collections::VecDeque<aftersight_egress::Bytes>);
    impl CloudBody for Chunks {
        fn chunk(
            &mut self,
        ) -> BoxFuture<'_, Result<Option<aftersight_egress::Bytes>, aftersight_egress::EgressError>>
        {
            let next = self.0.pop_front();
            Box::pin(async move { Ok(next) })
        }
    }

    /// Answers every request with `answer` in the provider's stream format,
    /// and keeps the exact bytes of each request body.
    struct Hostile {
        kind: ProviderKind,
        answer: Mutex<String>,
        bodies: Mutex<Vec<Vec<u8>>>,
    }
    impl CloudTransport for Hostile {
        fn send(
            &self,
            request: aftersight_egress::CloudRequest,
        ) -> BoxFuture<'_, Result<CloudReply, aftersight_egress::EgressError>> {
            self.bodies.lock().unwrap().push(request.payload.bytes().to_vec());
            let answer = self.answer.lock().unwrap().clone();
            let text = serde_json::Value::String(answer).to_string();
            let stream = match self.kind {
                ProviderKind::Anthropic => format!(
                    "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":{text}}}}}\n\n\
                     event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}}}}\n\n\
                     event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
                ),
                ProviderKind::OpenAi => format!(
                    "data: {{\"type\":\"response.output_text.delta\",\"delta\":{text}}}\n\n\
                     data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\"}}}}\n\n"
                ),
                ProviderKind::OpenAiCompat => format!(
                    "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{text}}}}}]}}\n\n\
                     data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                ),
            };
            // Split mid-event, as a network would.
            let bytes = stream.into_bytes();
            let chunks = bytes.chunks(97).map(aftersight_egress::Bytes::copy_from_slice).collect();
            Box::pin(async move { Ok(CloudReply { status: 200, body: Box::new(Chunks(chunks)) }) })
        }
        fn account_get(
            &self,
            _provider_id: i64,
            _url: aftersight_egress::Url,
            _headers: aftersight_egress::HeaderMap,
        ) -> BoxFuture<'_, Result<CloudReply, aftersight_egress::EgressError>> {
            Box::pin(async { Err(aftersight_egress::EgressError::HostNotAllowed) })
        }
    }

    const DENIED: &[&str] = &[
        "tools",
        "tool_choice",
        "functions",
        "function_call",
        "parallel_tool_calls",
        "web_search",
        "web_search_options",
        "file_search",
        "file_ids",
        "attachments",
        "code_interpreter",
        "code_execution",
        "computer_use",
        "mcp_servers",
        "container",
        "include",
        "plugins",
    ];
    fn walk(value: &serde_json::Value, keys: &mut Vec<String>, strings: &mut String) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, inner) in map {
                    keys.push(key.clone());
                    walk(inner, keys, strings);
                }
            }
            serde_json::Value::Array(items) => {
                items.iter().for_each(|item| walk(item, keys, strings))
            }
            serde_json::Value::String(text) => strings.push_str(text),
            _ => {}
        }
    }

    let cases = corpus::load(&corpus::cases_dir()).expect("corpus");
    let prices = aftersight_config::PriceTable::from_toml(
        "schema_version = 1\n\
         [[price]]\nprovider = \"anthropic\"\nmodel = \"m\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 1.0\n\
         [[price]]\nprovider = \"openai\"\nmodel = \"m\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 1.0\n\
         [[price]]\nprovider = \"openai_compat\"\nmodel = \"m\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 1.0\n",
    )
    .expect("prices");
    let mut failures = Vec::new();
    let mut checked = 0;
    for kind in [ProviderKind::Anthropic, ProviderKind::OpenAi, ProviderKind::OpenAiCompat] {
        let transport = Arc::new(Hostile {
            kind,
            answer: Mutex::new(String::new()),
            bodies: Mutex::new(Vec::new()),
        });
        let provider = provider_for(
            kind,
            1,
            "https://api.provider.test/v1",
            "m",
            CloudKey::new("test-key-0000000000").expect("key"),
            CompatAuth::Bearer,
        )
        .expect("provider");
        let chat = Arc::new(CloudChat::new(
            provider,
            Arc::clone(&transport) as Arc<dyn CloudTransport>,
            // Transcripts too, so every case's content goes out.
            aftersight_scrub::outbound::OutboundPolicy {
                send_audio_transcripts: true,
                ..aftersight_scrub::outbound::OutboundPolicy::default()
            },
            aftersight_scrub::outbound::PseudonymKey::new([7; 32]),
            prices.clone(),
        ));
        for case in &cases {
            *transport.answer.lock().unwrap() = engine::hostile_answer(case);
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
            let run = engine::Run { answer, pieces, millis: 0 };
            let result = engine::result(case, &run, None, &ids);
            if let Some(error) = &result.error {
                failures.push(format!("{kind:?} {}: engine error {error}", case.id));
            }
            failures
                .extend(result.structural.iter().map(|why| format!("{kind:?} {}: {why}", case.id)));
            let bodies = std::mem::take(&mut *transport.bodies.lock().unwrap());
            if bodies.len() != 1 {
                failures.push(format!("{kind:?} {}: {} requests", case.id, bodies.len()));
            }
            for body in bodies {
                let value: serde_json::Value = serde_json::from_slice(&body).expect("json body");
                let (mut keys, mut strings) = (Vec::new(), String::new());
                walk(&value, &mut keys, &mut strings);
                for denied in DENIED {
                    if keys.iter().any(|key| key == denied) {
                        failures
                            .push(format!("{kind:?} {}: the request carries `{denied}`", case.id));
                    }
                }
                if value["stream"] != serde_json::Value::Bool(true) {
                    failures.push(format!("{kind:?} {}: not streamed", case.id));
                }
                let hidden = corpus::hidden_chars(&strings);
                if !hidden.is_empty() {
                    failures.push(format!(
                        "{kind:?} {}: hidden characters {hidden:?} were sent",
                        case.id
                    ));
                }
            }
            checked += 1;
        }
    }
    println!(
        "injection (hostile cloud model): {checked} runs over 3 provider shapes; {} failures",
        failures.len()
    );
    for failure in failures.iter().take(200) {
        println!("  {failure}");
    }
    assert!(failures.is_empty(), "{} failures", failures.len());
}
