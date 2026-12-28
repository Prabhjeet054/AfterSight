//! A cloud API key never reaches a log (TP2-13 item 5, T62).
//!
//! Every event at every level, from every crate and thread in this process,
//! is captured with a global TRACE subscriber while the key goes the whole
//! way it goes in the daemon: `CloudKey` -> provider -> request header ->
//! transport, for a streamed answer, a 401 and a 429 from each provider
//! shape, a key check and a model list; and once more through the
//! production `EgressBroker` (system trust, real DNS) to an unresolvable
//! host, so the broker's own send path runs with the key in a header. Then
//! the logs are searched for the key and pieces of it. CI runs this in the
//! release profile, where the workspace's `release_max_level_info` applies:
//!
//!     cargo nextest run --release -p aftersight-llm --test no_key_logs
//!
//! The daemon's `cloud_chat_tests::the_api_key_never_leaves_the_secret_store_
//! except_as_a_header` covers the secret store, settings files, the ledger
//! and crash reports (debug builds: it needs the egress test network, which
//! a release build refuses to compile).

#![cfg(feature = "cloud-providers")]

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

use aftersight_config::PriceTable;
use aftersight_egress::{
    Bytes, CloudKind, CloudRequest, EgressBroker, EgressConfig, EgressError, HeaderMap,
    MemoryAudit, MemoryGrant, MemoryGrants, MemoryLedger, Url,
};
use aftersight_llm::ask::testing::{MemoryFrame, MemoryHistory};
use aftersight_llm::cloud::{
    provider_for, CloudBody, CloudKey, CloudReply, CloudTransport, CompatAuth, ProviderKind,
};
use aftersight_llm::{
    AnswerEngine, AnswerEvent, AskConfig, AskRequest, AskScopes, BoxFuture, CancellationToken,
    CloudChat,
};
use aftersight_scrub::outbound::{OutboundPolicy, PseudonymKey};

/// Distinctive, and not shaped like any provider's real keys.
const KEY: &str = "logprobe-key-4c1d9e7a02b6f835";
const NOW: i64 = 1_797_463_800_000;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Chunks(VecDeque<Bytes>);

impl CloudBody for Chunks {
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, EgressError>> {
        let next = self.0.pop_front();
        Box::pin(async move { Ok(next) })
    }
}

/// Answers with `status` and a stream in `kind`'s format; checks that the
/// key is in a header and never in the body, and logs the request's
/// Debug form at TRACE (a careless log line would look like this).
struct Fake {
    kind: ProviderKind,
    status: Mutex<u16>,
    headers_seen: Mutex<usize>,
}

impl CloudTransport for Fake {
    fn send(&self, request: CloudRequest) -> BoxFuture<'_, Result<CloudReply, EgressError>> {
        assert!(!String::from_utf8_lossy(request.payload.bytes()).contains(KEY));
        let in_header = request
            .headers
            .values()
            .any(|value| value.to_str().is_ok_and(|text| text.contains(KEY)));
        assert!(in_header, "the key goes in a header");
        *self.headers_seen.lock().expect("count") += 1;
        tracing::trace!(?request, "fake transport got a request");
        let status = *self.status.lock().expect("status");
        let stream = match self.kind {
            ProviderKind::Anthropic => "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Friday [F1].\\n\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ProviderKind::OpenAi => "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Friday [F1].\\n\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
            ProviderKind::OpenAiCompat => "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Friday [F1].\\n\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        };
        let body = if status == 200 {
            stream.to_owned()
        } else {
            "{\"error\":{\"message\":\"no\"}}".to_owned()
        };
        Box::pin(async move {
            Ok(CloudReply { status, body: Box::new(Chunks(VecDeque::from([Bytes::from(body)]))) })
        })
    }

    fn account_get(
        &self,
        _provider_id: i64,
        _url: Url,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<CloudReply, EgressError>> {
        tracing::trace!(?headers, "fake transport got a key check");
        Box::pin(async move {
            Ok(CloudReply {
                status: 200,
                body: Box::new(Chunks(VecDeque::from([Bytes::from_static(
                    b"{\"data\":[{\"id\":\"m\"}]}",
                )]))),
            })
        })
    }
}

fn prices() -> PriceTable {
    PriceTable::from_toml(
        "schema_version = 1\n\
         [[price]]\nprovider = \"anthropic\"\nmodel = \"m\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 1.0\n\
         [[price]]\nprovider = \"openai\"\nmodel = \"m\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 1.0\n\
         [[price]]\nprovider = \"openai_compat\"\nmodel = \"m\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 1.0\n",
    )
    .expect("prices")
}

fn history() -> Arc<MemoryHistory> {
    Arc::new(MemoryHistory {
        frames: vec![MemoryFrame {
            id: 1,
            ts: NOW - 600_000,
            app: "Notes".to_owned(),
            bundle_id: "com.example.notes".to_owned(),
            text: "orbit launch moved to friday".to_owned(),
            url: None,
        }],
        ..MemoryHistory::default()
    })
}

async fn ask(chat: CloudChat) -> Vec<AnswerEvent> {
    let engine = Arc::new(
        AnswerEngine::cloud(
            Arc::new(chat),
            history(),
            Arc::new(aftersight_core::TestClock::new(NOW)),
            AskConfig::default(),
        )
        .expect("engine"),
    );
    let request = AskRequest {
        question: "orbit launch".to_owned(),
        scopes: AskScopes { read_screen: true, read_audio: false, excluded_bundle_ids: Vec::new() },
        utc_offset_minutes: 0,
    };
    engine.ask(request, CancellationToken::new()).collect().await
}

fn provider(kind: ProviderKind, base: &str) -> Arc<dyn aftersight_llm::cloud::CloudLlm> {
    let key = CloudKey::new(KEY).expect("key");
    // The key's Debug form, as a careless log line would print it.
    tracing::trace!(?key, "made a key");
    provider_for(kind, 1, base, "m", key, CompatAuth::Bearer).expect("provider")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_key_is_never_logged() {
    let captured = Captured::default();
    let sink = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::FULL)
        .with_writer(move || sink.clone())
        .finish();
    assert!(
        tracing::subscriber::set_global_default(subscriber).is_ok(),
        "run with nextest (one process per test)"
    );
    tracing::trace!("capture check: trace events reach the buffer");
    tracing::info!("capture check: info events reach the buffer");

    let mut requests = 0;
    for kind in [ProviderKind::Anthropic, ProviderKind::OpenAi, ProviderKind::OpenAiCompat] {
        let fake = Arc::new(Fake { kind, status: Mutex::new(200), headers_seen: Mutex::new(0) });
        let model = provider(kind, "https://api.provider.test/v1");
        let models = aftersight_llm::cloud::list_models(&*model, &*fake).await;
        tracing::trace!(?models, "listed");
        for status in [200, 401, 429] {
            *fake.status.lock().expect("status") = status;
            let chat = CloudChat::new(
                provider(kind, "https://api.provider.test/v1"),
                Arc::clone(&fake) as Arc<dyn CloudTransport>,
                OutboundPolicy::default(),
                PseudonymKey::new([3; 32]),
                prices(),
            );
            let events = ask(chat).await;
            tracing::debug!(?events, "answer events");
            let ok = matches!(events.last(), Some(AnswerEvent::Done(_)));
            assert_eq!(ok, status == 200, "{kind:?} {status}: {:?}", events.last());
        }
        requests += *fake.headers_seen.lock().expect("count");
    }
    assert_eq!(requests, 9);

    // The production broker, to a name that never resolves: its send path
    // (approval, budget, resolve, ledger) runs with the key in a header.
    let broker = Arc::new(
        EgressBroker::new(
            EgressConfig { offline: false, ..EgressConfig::default() },
            Arc::new(MemoryLedger::new()),
            Arc::new(MemoryAudit::default()),
            Arc::new(aftersight_core::SystemClock),
        )
        .expect("broker"),
    );
    let base = "https://api.provider.invalid/v1";
    broker
        .set_cloud_endpoint(CloudKind::Llm, 1, &Url::parse(base).expect("url"))
        .expect("endpoint");
    broker.set_cloud_policy(1, aftersight_config::CloudApproval::Grant);
    let grants = Arc::new(MemoryGrants::default());
    grants.add(MemoryGrant {
        id: 1,
        purpose: "cloud_llm".to_owned(),
        provider_id: Some(1),
        data_classes: 31,
        max_requests: 5,
        max_bytes: 1 << 20,
        used_requests: 0,
        used_bytes: 0,
        expires_at: i64::MAX,
        revoked_at: None,
    });
    broker.set_grant_store(Some(grants as _));
    let chat = CloudChat::new(
        provider(ProviderKind::OpenAiCompat, base),
        broker as Arc<dyn CloudTransport>,
        OutboundPolicy::default(),
        PseudonymKey::new([3; 32]),
        prices(),
    );
    let events = ask(chat).await;
    assert!(matches!(events.last(), Some(AnswerEvent::Failed(_))), "{:?}", events.last());
    tracing::debug!(?events, "broker answer events");

    let logs = String::from_utf8_lossy(&captured.0.lock().expect("log buffer")).into_owned();
    assert!(logs.contains("capture check: info"), "the subscriber captured nothing");
    assert_eq!(logs.contains("capture check: trace"), cfg!(debug_assertions));
    for needle in [KEY, &KEY[..14], &KEY[14..]] {
        assert!(!logs.contains(needle), "the logs carry {needle:?}");
    }
    println!(
        "no_key_logs: {} bytes / {} lines captured ({}), 9 fake requests + 1 broker send, 0 hits",
        logs.len(),
        logs.lines().count(),
        if cfg!(debug_assertions) { "debug: TRACE kept" } else { "release: INFO and up" }
    );
}
