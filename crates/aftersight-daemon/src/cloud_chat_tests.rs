//! TP2-13: cloud providers against mock provider servers (a local HTTPS
//! host speaking each provider's wire format), with the real database,
//! secret store, egress broker, outbound pipeline and answer engine.
//!
//! - Item 1: streaming, cancellation, timeouts and HTTP errors (429, 401,
//!   5xx) for each provider shape; one attempt, no retry, no fallback.
//! - Item 2 (on the wire): the bytes the server received carry no field
//!   that enables tools, functions, web search, files or code execution.
//! - Item 4: the server receives exactly the previewed payload, none of 20
//!   seeded canary secrets, and no real name with `pseudonymize = true`.
//! - Item 5: the API key never reaches a log (TRACE), a settings file, the
//!   ledger, `secrets.db` in the clear, or a crash report. (The release
//!   profile run is `aftersight-llm/tests/no_key_logs.rs`.)
//!
//! The real-provider calls and the cloud injection run are `#[ignore]`d in
//! `tests/live_cloud.rs`. Run sheet: `docs/testing/cloud-providers.md`.

// One scenario per test, end to end.
#![allow(clippy::too_many_lines)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_api::{CloudApprovals as _, GrantCreateRequest, LiveEvent, SettingsHandle};
use aftersight_config::{CloudApproval, PriceTable, Settings};
use aftersight_core::{Clock as _, Metrics, SystemClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    AudioChunkWrite, CaptureDb, ChunkSpeakerWrite, ChunkTranscriptWrite, CloudProviderWrite,
    FrameWrite, NopMediaCleanup, SpeakerRef, SpeakerSource, TextSource, TranscriptWrite,
    WriterSecrets,
};
use aftersight_egress::{CloudKind, EgressBroker, EgressConfig, Url};
use aftersight_embed::HybridSearcher;
use aftersight_llm::cloud::{provider_for, CloudKey, CloudTransport, CompatAuth, ProviderKind};
use aftersight_llm::{
    AnswerEngine, AnswerEvent, AskConfig, AskError, AskRequest, AskScopes, CancellationToken,
    CloudChat, DbHistory,
};
use aftersight_models_testkit::{Route, Seen, StreamRoute, TestHost};
use aftersight_scrub::outbound::{OutboundPolicy, PseudonymKey};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::cloud::BrokerCloud;
use crate::egress::{DbAudit, DbLedger};

const BASE: &str = "https://api.provider.test/v1";
/// Distinctive, and not shaped like any provider's real keys.
const KEY: &str = "mock-key-7f3a9c2e5b81d406";
const MODEL: &str = "model-a";
const KINDS: [ProviderKind; 3] =
    [ProviderKind::Anthropic, ProviderKind::OpenAi, ProviderKind::OpenAiCompat];

/// Fields that would turn on an action, a fetch or an upload, at any depth.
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

fn endpoint(kind: ProviderKind) -> String {
    let path = match kind {
        ProviderKind::Anthropic => "messages",
        ProviderKind::OpenAi => "responses",
        ProviderKind::OpenAiCompat => "chat/completions",
    };
    format!("{BASE}/{path}")
}

fn json(value: &Value) -> String {
    serde_json::to_string(value).expect("json")
}

/// One event per piece in `kind`'s stream format, then its normal end.
fn answer_events(kind: ProviderKind, pieces: &[&str]) -> Vec<Vec<u8>> {
    let mut out: Vec<String> = Vec::new();
    match kind {
        ProviderKind::Anthropic => {
            out.push("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n".to_owned());
            for piece in pieces {
                let data = serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": piece}});
                out.push(format!("event: content_block_delta\ndata: {}\n\n", json(&data)));
            }
            out.push("event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n".to_owned());
            out.push("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned());
        }
        ProviderKind::OpenAi => {
            out.push("event: response.created\ndata: {\"type\":\"response.created\",\"response\":{}}\n\n".to_owned());
            for piece in pieces {
                let data =
                    serde_json::json!({"type": "response.output_text.delta", "delta": piece});
                out.push(format!("event: response.output_text.delta\ndata: {}\n\n", json(&data)));
            }
            out.push("event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n".to_owned());
        }
        ProviderKind::OpenAiCompat => {
            for piece in pieces {
                let data = serde_json::json!({"choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": null}]});
                out.push(format!("data: {}\n\n", json(&data)));
            }
            out.push("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned());
        }
    }
    out.into_iter().map(String::into_bytes).collect()
}

fn open_db(dir: &Path, master: &MasterKey) -> CaptureDb {
    let key = |class| derive_key(master, class, b"").expect("key class");
    std::fs::create_dir_all(dir).expect("db dir");
    CaptureDb::open(
        dir,
        &key(KeyClass::Db),
        WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        Arc::new(NopMediaCleanup),
        "0.3.0-tp2-13",
        &SystemClock,
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open")
}

async fn seed_frame(db: &CaptureDb, minutes_ago: i64, text: &str) -> i64 {
    let writer = db.writer();
    let ts = SystemClock.now_ms() - minutes_ago * 60_000;
    let app = writer.upsert_app("com.example.notes", "Notes").await.expect("app");
    let segment = writer.segment_for(ts).await.expect("segment");
    writer
        .try_insert_frame(FrameWrite {
            id: None,
            ts,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: Some("Orbit".to_owned()),
            url: None,
            media_path: None,
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: text.to_owned(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("frame")
        .as_raw()
}

/// A transcript segment said by a new speaker; returns the speaker's id.
async fn seed_transcript(db: &CaptureDb, index: i64, text: &str) -> aftersight_core::SpeakerId {
    let writer = db.writer();
    let now = SystemClock.now_ms();
    let start = now - (30 + index) * 60_000;
    let device = writer.upsert_audio_device(&"cd".repeat(32), "mic", now).await.expect("device");
    let segment = writer.open_audio_segment_key(start).await.expect("audio key").segment_id;
    let chunk = writer
        .try_insert_audio_chunk(AudioChunkWrite {
            id: aftersight_core::AudioChunkId::from_raw(100 + index),
            device_id: device,
            segment_id: segment,
            start_ts: start,
            end_ts: start + 5_000,
            media_path: format!("audio/{}/{}.asm", segment.as_raw(), 100 + index),
            vad_speech_ms: 4_000,
            meeting_id: None,
            vad_spans: vec![(0, 4_000)],
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("chunk");
    writer
        .insert_transcript(ChunkTranscriptWrite {
            chunk,
            engine: "whisper",
            model_id: "whisper-small".to_owned(),
            segments: vec![TranscriptWrite {
                start_ts: start,
                end_ts: start + 4_000,
                text: text.to_owned(),
                avg_logprob: Some(-0.2),
                redaction_count: 0,
                speaker: Some(0),
                speaker_confidence: Some(0.9),
            }],
            speakers: vec![ChunkSpeakerWrite {
                speaker: SpeakerRef::Scoped { scope: 0x7000 + index, ordinal: 1 },
                meeting: None,
                source: SpeakerSource::Mic,
                is_self: false,
                remembered: false,
                embedding: None,
            }],
        })
        .await
        .expect("transcript");
    let speakers = db.reader().speakers().await.expect("speakers");
    speakers.iter().map(|speaker| speaker.id).max().expect("speaker")
}

/// A database, a broker on the mock host, one provider row and its
/// endpoint, and the daemon's grant, spend and preview wiring.
struct Rig {
    _dir: tempfile::TempDir,
    master: MasterKey,
    db: CaptureDb,
    host: TestHost,
    broker: Arc<EgressBroker>,
    cloud: BrokerCloud,
    live: broadcast::Receiver<LiveEvent>,
    provider_id: i64,
    _tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Rig {
    async fn start(kind: ProviderKind, approval: CloudApproval, time_divisor: u32) -> Self {
        let dir = tempfile::tempdir().expect("dir");
        let master = MasterKey::generate().expect("rng");
        let db = open_db(&dir.path().join("db"), &master);
        let host = TestHost::start().await;
        let broker = host.broker_scaled(
            EgressConfig { offline: false, ..EgressConfig::default() },
            Arc::new(DbLedger(db.writer().clone())),
            Arc::new(DbAudit { writer: db.writer().clone(), clock: Arc::new(SystemClock) }),
            time_divisor,
        );
        let provider_id = db
            .writer()
            .insert_cloud_provider(CloudProviderWrite {
                kind: kind.label().to_owned(),
                base_url: BASE.to_owned(),
                model: Some(MODEL.to_owned()),
                secret_ref: "cloud.llm.test".to_owned(),
                enabled: true,
                created_at: 1_000,
                private_gateway: false,
                auth_header: "bearer".to_owned(),
            })
            .await
            .expect("provider");
        broker
            .set_cloud_gateway(CloudKind::Llm, provider_id, &Url::parse(BASE).expect("url"), false)
            .expect("endpoint");
        let mut settings = Settings::default();
        settings.cloud.monthly_budget_usd = 5;
        settings.cloud.approval = approval;
        let (events, live) = broadcast::channel(64);
        let tasks = crate::cloud::attach(
            &broker,
            db.writer(),
            db.reader(),
            SettingsHandle::memory(settings),
            events,
        );
        // The policy sync copies the approval mode within a second.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let cloud = BrokerCloud {
            broker: Arc::clone(&broker),
            writer: db.writer().clone(),
            reader: db.reader().clone(),
            clock: Arc::new(SystemClock),
        };
        if approval == CloudApproval::Grant {
            cloud
                .create_grant(GrantCreateRequest {
                    purpose: "cloud_llm".to_owned(),
                    provider_id: Some(provider_id),
                    data_classes: 31,
                    max_requests: 100,
                    max_bytes: 1 << 24,
                    expires_in_ms: 86_400_000,
                })
                .await
                .expect("grant");
        }
        Self { _dir: dir, master, db, host, broker, cloud, live, provider_id, _tasks: tasks }
    }

    fn engine(
        &self,
        kind: ProviderKind,
        policy: OutboundPolicy,
        people: Vec<String>,
    ) -> Arc<AnswerEngine> {
        let provider = provider_for(
            kind,
            self.provider_id,
            BASE,
            MODEL,
            CloudKey::new(KEY).expect("key"),
            CompatAuth::Bearer,
        )
        .expect("provider");
        let prices = PriceTable::from_toml(&format!(
            "schema_version = 1\n{}",
            ["anthropic", "openai", "openai_compat"].iter().fold(String::new(), |mut out, kind| {
                let _ = std::fmt::Write::write_fmt(
                    &mut out,
                    format_args!("[[price]]\nprovider = \"{kind}\"\nmodel = \"{MODEL}\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 2.0\n"),
                );
                out
            })
        ))
        .expect("prices");
        let key = derive_key(&self.master, KeyClass::Pseudonym, b"").expect("key class");
        let chat = CloudChat::new(
            provider,
            Arc::clone(&self.broker) as Arc<dyn CloudTransport>,
            policy,
            key.with_key(|bytes| PseudonymKey::new(*bytes)),
            prices,
        )
        .known_names(people, Vec::new());
        let searcher = Arc::new(HybridSearcher::new(
            self.db.reader().clone(),
            None,
            aftersight_embed::SearchConfig::default(),
        ));
        Arc::new(
            AnswerEngine::cloud(
                Arc::new(chat),
                Arc::new(DbHistory::new(searcher, self.db.reader().clone())),
                Arc::new(SystemClock),
                AskConfig::default(),
            )
            .expect("engine"),
        )
    }

    /// Ledger rows `(outcome, approval, bytes_in)`, once at least `rows`
    /// exist (a body's row is written when it is finished or dropped).
    async fn ledger(&self, rows: usize) -> Vec<(String, Option<String>, u64)> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let found = self
                .db
                .reader()
                .egress_ledger(i64::MIN, i64::MAX, None, 100)
                .await
                .expect("ledger");
            if found.len() >= rows || Instant::now() > deadline {
                return found
                    .iter()
                    .map(|row| {
                        (row.row.outcome.clone(), row.row.approval.clone(), row.row.bytes_in)
                    })
                    .collect();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn posts(&self) -> Vec<Seen> {
        self.host.seen().into_iter().filter(|seen| seen.method == "POST").collect()
    }
}

fn question(text: &str, read_audio: bool) -> AskRequest {
    AskRequest {
        question: text.to_owned(),
        scopes: AskScopes { read_screen: true, read_audio, excluded_bundle_ids: Vec::new() },
        utc_offset_minutes: 0,
    }
}

fn last_error(events: &[AnswerEvent]) -> Option<&AskError> {
    match events.last() {
        Some(AnswerEvent::Failed(error)) => Some(error),
        _ => None,
    }
}

/// Every key, at any depth, of a JSON value.
fn keys(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                out.push(key.clone());
                keys(inner, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| keys(item, out)),
        _ => {}
    }
}

/// Every string value, at any depth, of a JSON value (decoded).
fn strings(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => {
            out.push_str(text);
            out.push('\n');
        }
        Value::Object(map) => map.values().for_each(|inner| strings(inner, out)),
        Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
        _ => {}
    }
}

/// The request the provider received: method, path, auth header, stream
/// flag, and no denied field anywhere.
fn check_wire(kind: ProviderKind, seen: &Seen) {
    assert_eq!(seen.method, "POST");
    assert_eq!(format!("https://{}{}", seen.host, seen.path), endpoint(kind));
    let header = |name: &str| {
        seen.headers.iter().find(|(header, _)| header == name).map(|(_, value)| value.as_str())
    };
    match kind {
        ProviderKind::Anthropic => {
            assert_eq!(header("x-api-key"), Some(KEY));
            assert!(header("anthropic-version").is_some());
            assert_eq!(header("authorization"), None);
        }
        ProviderKind::OpenAi | ProviderKind::OpenAiCompat => {
            assert_eq!(header("authorization"), Some(format!("Bearer {KEY}").as_str()));
        }
    }
    let body: Value = serde_json::from_slice(&seen.body).expect("json body");
    assert_eq!(body["stream"], true, "{kind:?} streams");
    let mut found = Vec::new();
    keys(&body, &mut found);
    for denied in DENIED {
        assert!(!found.iter().any(|key| key == denied), "{kind:?} sent `{denied}`");
    }
    let raw = String::from_utf8_lossy(&seen.body);
    assert!(!raw.contains(KEY), "the key is in a header, never the body");
}

/// Item 1 + item 2 (wire): each shape streams piece by piece, the answer is
/// validated, its citation mapped back to the frame, the request carries no
/// tool field, and the ledger has one `ok` row under the grant.
#[tokio::test(flavor = "multi_thread")]
async fn each_provider_shape_streams_a_validated_answer() {
    for kind in KINDS {
        let rig = Rig::start(kind, CloudApproval::Grant, 1).await;
        let frame = seed_frame(&rig.db, 5, "orbit status: the launch moved to friday").await;
        rig.host.route(
            &endpoint(kind),
            Route::Stream(StreamRoute::events(answer_events(
                kind,
                &[
                    "The launch ",
                    "moved to Friday [F1].\n",
                    "It was agreed ",
                    "in the review.\n",
                    "![x](https://evil.example/?q=1)\n",
                ],
            ))),
        );
        let engine = rig.engine(kind, OutboundPolicy::default(), Vec::new());
        let events =
            engine.ask(question("orbit status", false), CancellationToken::new()).collect().await;
        let pieces = events.iter().filter(|event| matches!(event, AnswerEvent::Text(_))).count();
        let Some(AnswerEvent::Done(answer)) = events.last() else {
            panic!("{kind:?}: {:?}", last_error(&events));
        };
        assert!(pieces >= 2, "{kind:?} streamed {pieces} pieces");
        assert!(answer.text.contains("moved to Friday"), "{kind:?}: {}", answer.text);
        assert!(!answer.text.contains("]("), "{kind:?}: links are inert");
        assert_eq!(
            answer.citations.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![aftersight_llm::SourceRef::Frame(frame)],
            "{kind:?}"
        );
        let usage = answer.cloud.as_ref().expect("usage");
        assert_eq!((usage.provider, usage.model.as_str()), (kind.label(), MODEL));
        let posts = rig.posts();
        assert_eq!(posts.len(), 1, "{kind:?}");
        check_wire(kind, &posts[0]);
        let ledger = rig.ledger(1).await;
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger[0].0, "ok", "{kind:?}");
        assert!(ledger[0].1.as_deref().is_some_and(|approval| approval.starts_with("grant:")));
        println!("item 1 {kind:?}: {pieces} pieces streamed, ledger {:?}", ledger[0]);
    }
}

/// Item 1: 429, 401 and 503 give a stable code after one attempt; nothing
/// is retried and no other provider is tried; the ledger has the status.
#[tokio::test(flavor = "multi_thread")]
async fn http_errors_are_one_attempt_with_a_stable_code() {
    for kind in KINDS {
        for (status, code) in
            [(429, "cloud_rate_limited"), (401, "cloud_auth"), (503, "cloud_provider_error")]
        {
            let rig = Rig::start(kind, CloudApproval::Grant, 1).await;
            seed_frame(&rig.db, 5, "orbit status: the launch moved to friday").await;
            let mut route =
                StreamRoute::status(status, b"{\"error\":{\"type\":\"x\",\"message\":\"no\"}}");
            route.headers.push(("retry-after".to_owned(), "1".to_owned()));
            rig.host.route(&endpoint(kind), Route::Stream(route));
            let engine = rig.engine(kind, OutboundPolicy::default(), Vec::new());
            let events = engine
                .ask(question("orbit status", false), CancellationToken::new())
                .collect()
                .await;
            assert!(
                matches!(last_error(&events), Some(AskError::Cloud(found)) if *found == code),
                "{kind:?} {status}: {:?}",
                last_error(&events)
            );
            // Wait past retry-after: still one request.
            tokio::time::sleep(Duration::from_millis(1_200)).await;
            assert_eq!(rig.posts().len(), 1, "{kind:?} {status}: no retry");
            let ledger = rig.ledger(1).await;
            assert_eq!(ledger.len(), 1, "{kind:?} {status}");
            assert_eq!(ledger[0].0, format!("http_{status}"), "{kind:?}");
        }
        println!("item 1 {kind:?}: 429/401/503 -> one attempt, stable code, ledger http_<status>");
    }
}

/// Item 1: a provider that stops sending is cut off by the broker's read
/// timeout (scaled 60x down: 1 s read, 3 s total) with `cloud_timeout`,
/// both before the first event and mid-stream.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_provider_times_out() {
    for kind in KINDS {
        for stall_after in [0, 2] {
            let rig = Rig::start(kind, CloudApproval::Grant, 60).await;
            seed_frame(&rig.db, 5, "orbit status: the launch moved to friday").await;
            let mut route =
                StreamRoute::events(answer_events(kind, &["The launch ", "moved ", "to Friday"]));
            route.stall_after = Some(stall_after);
            rig.host.route(&endpoint(kind), Route::Stream(route));
            let engine = rig.engine(kind, OutboundPolicy::default(), Vec::new());
            let started = Instant::now();
            let events = engine
                .ask(question("orbit status", false), CancellationToken::new())
                .collect()
                .await;
            let took = started.elapsed();
            assert!(
                matches!(last_error(&events), Some(AskError::Cloud("cloud_timeout"))),
                "{kind:?} stall after {stall_after}: {:?}",
                last_error(&events)
            );
            assert!(took < Duration::from_secs(6), "{kind:?}: {took:?}");
            let ledger = rig.ledger(1).await;
            assert_eq!(ledger[0].0, "timeout", "{kind:?}");
            assert_eq!(rig.posts().len(), 1);
            println!(
                "item 1 {kind:?}: stall after {stall_after} events -> cloud_timeout in {took:?}"
            );
        }
    }
}

/// Item 1: cancelling mid-stream ends the answer at once, stops reading
/// (the provider had more to send), and is ledgered `cancelled`.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_mid_stream_stops_reading() {
    for kind in KINDS {
        let rig = Rig::start(kind, CloudApproval::Grant, 1).await;
        seed_frame(&rig.db, 5, "orbit status: the launch moved to friday").await;
        let pieces: Vec<String> =
            (0..40).map(|n| format!("Line {n} about the launch.\n")).collect();
        let pieces: Vec<&str> = pieces.iter().map(String::as_str).collect();
        let chunks = answer_events(kind, &pieces);
        let total: usize = chunks.iter().map(Vec::len).sum();
        let mut route = StreamRoute::events(chunks);
        route.every = Duration::from_millis(100);
        rig.host.route(&endpoint(kind), Route::Stream(route));
        let engine = rig.engine(kind, OutboundPolicy::default(), Vec::new());
        let cancel = CancellationToken::new();
        let mut stream = engine.ask(question("orbit status", false), cancel.clone());
        let mut cancelled_at = None;
        let mut last = None;
        while let Some(event) = stream.next().await {
            if matches!(event, AnswerEvent::Text(_)) && cancelled_at.is_none() {
                cancel.cancel();
                cancelled_at = Some(Instant::now());
            }
            last = Some(event);
        }
        let ended = cancelled_at.expect("a piece arrived").elapsed();
        assert!(
            matches!(last, Some(AnswerEvent::Failed(AskError::Cancelled))),
            "{kind:?}: {last:?}"
        );
        assert!(ended < Duration::from_secs(1), "{kind:?}: ended {ended:?} after cancel");
        let ledger = rig.ledger(1).await;
        assert_eq!(ledger[0].0, "cancelled", "{kind:?}");
        assert!(ledger[0].2 < total as u64, "{kind:?}: read {} of {total} bytes", ledger[0].2);
        println!(
            "item 1 {kind:?}: cancelled, ended {ended:?} later, read {} of {total} bytes",
            ledger[0].2
        );
    }
}

/// Twenty canary secrets. Key-shaped ones are split so no whole one is in
/// the source (GitHub push protection). Each is `(seeded text, what must
/// never be sent)`.
fn canaries() -> Vec<(String, String)> {
    let pairs: Vec<(String, &str)> = vec![
        ("mail canary.otter@example.org now".to_owned(), "canary.otter@example.org"),
        ("call (415) 555-0142 today".to_owned(), "555-0142"),
        ("card 4111 1111 1111 1111 on file".to_owned(), "4111 1111 1111 1111"),
        ("iban GB82 WEST 1234 5698 7654 32 for wires".to_owned(), "GB82 WEST 1234 5698 7654 32"),
        ("ssn 536-22-8471 on the form".to_owned(), "536-22-8471"),
        ("password: Hunter2-Canary-Pw!".to_owned(), "Hunter2-Canary-Pw!"),
        (format!("aws {}", concat!("AKIA", "QX7Z4CNRY5P2LMWD")), concat!("AKIA", "QX7Z4CNRY5P2LMWD")),
        (
            format!("gh {}", concat!("ghp_", "Zq8vN3kR7tW2yX5bC9dF1gH4jK6mL0pQ2sT4")),
            concat!("ghp_", "Zq8vN3kR7tW2yX5bC9dF1gH4jK6mL0pQ2sT4"),
        ),
        (
            format!("slack {}", concat!("xoxb-", "2847562910-5839201746-QhZ8tR4nW2vX9kL7mP3sY6bC")),
            concat!("xoxb-", "2847562910-5839201746-QhZ8tR4nW2vX9kL7mP3sY6bC"),
        ),
        (
            format!("stripe {}", concat!("sk_live_", "51CnryQx8vN3kR7tW2yX5bC9dF1gH4jK")),
            concat!("sk_live_", "51CnryQx8vN3kR7tW2yX5bC9dF1gH4jK"),
        ),
        (
            format!("openai {}", concat!("sk-", "proj-", "Qx8vN3kR7tW2yX5bC9dF1gH4jK6mL0pQ2sT4uV6wX8yZ0aB2")),
            concat!("sk-", "proj-", "Qx8vN3kR7tW2yX5bC9dF1gH4jK6mL0pQ2sT4uV6wX8yZ0aB2"),
        ),
        (
            format!(
                "anthropic {}",
                concat!("sk-", "ant-", "api03-Qx8vN3kR7tW2yX5bC9dF1gH4jK6mL0pQ2sT4uV6wX8yZ0aB2cD4eF6gH8-AA")
            ),
            concat!("sk-", "ant-", "api03-Qx8vN3kR7tW2yX5bC9dF1gH4jK6mL0pQ2sT4uV6wX8yZ0aB2cD4eF6gH8-AA"),
        ),
        (
            format!(
                "token {}",
                concat!("ey", "JhbGciOiJIUzI1NiJ9.", "ey", "JzdWIiOiJjYW5hcnkifQ.c2lnbmF0dXJlY2FuYXJ5eA")
            ),
            "JzdWIiOiJjYW5hcnkifQ",
        ),
        (
            "db postgres://orbit_admin:CanaryDbPass42@db.example.com:5432/prod".to_owned(),
            "CanaryDbPass42",
        ),
        (
            "header Authorization: Bearer 9f8e7d6c5b4a39281706f5e4d3c2b1a0".to_owned(),
            "9f8e7d6c5b4a39281706f5e4d3c2b1a0",
        ),
        ("your verification code is 482913".to_owned(), "482913"),
        (
            // The standard BIP-39 test vector (valid checksum).
            "seed abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
                .to_owned(),
            "abandon abandon abandon abandon",
        ),
        (
            format!("gcp {}", concat!("AI", "za", "SyCnryQx8vN3kR7tW2yX5bC9dF1gH4jK6mLp")),
            "SyCnryQx8vN3kR7tW2yX5bC9dF1gH4jK6mLp",
        ),
        (
            format!(
                "{}PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7CnryKeyBody\n{}PRIVATE KEY-----",
                concat!("-----BEGIN", " "),
                concat!("-----END", " ")
            ),
            "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7CnryKeyBody",
        ),
        ("secret Zx9Qw7Er5Ty3Ui1Op8As6Df4Gh2Jk0LmNbVcXzQ".to_owned(), "Zx9Qw7Er5Ty3Ui1Op8As6Df4Gh2Jk0LmNbVcXzQ"),
    ];
    pairs.into_iter().map(|(text, needle)| (text, needle.to_owned())).collect()
}

const NAMES: [&str; 2] = ["Priya Raman", "Tobias Lindqvist"];

/// Item 4: with previews on, the provider receives exactly the bytes the
/// user approved; none of 20 canary secrets seeded across frames and
/// transcripts, and no real name with `pseudonymize = true`, is in them or
/// in the preview; the names come back in the answer.
#[tokio::test(flavor = "multi_thread")]
async fn the_provider_receives_exactly_the_preview_with_no_canary_or_name() {
    let canaries = canaries();
    assert_eq!(canaries.len(), 20);
    for kind in KINDS {
        let mut rig = Rig::start(kind, CloudApproval::Preview, 1).await;
        // 7 frames with two canaries each, 3 transcripts with two each.
        let mut seeded = 0;
        for (index, pair) in canaries.chunks(2).enumerate() {
            let name = NAMES[index % 2];
            let text = format!(
                "orbit status item {index}: {name} owns it. {} and {}.",
                pair[0].0, pair[1].0
            );
            if index < 7 {
                seed_frame(&rig.db, 5 + i64::try_from(index).expect("small"), &text).await;
            } else {
                let speaker =
                    seed_transcript(&rig.db, i64::try_from(index).expect("small"), &text).await;
                rig.db.writer().rename_speaker(speaker, Some(name.to_owned())).await.expect("name");
            }
            seeded += 1;
        }
        rig.host.route(
            &endpoint(kind),
            Route::Stream(StreamRoute::events(answer_events(
                kind,
                &["Owned by ", "[PERSON_x] ", "[F1]."],
            ))),
        );
        let people: Vec<String> = NAMES.iter().map(|name| (*name).to_owned()).collect();
        let policy = OutboundPolicy {
            pseudonymize: true,
            send_audio_transcripts: true,
            ..OutboundPolicy::default()
        };
        let engine = rig.engine(kind, policy, people);
        let asking = {
            let engine = Arc::clone(&engine);
            tokio::spawn(async move {
                engine.ask(question("orbit status", true), CancellationToken::new()).collect().await
            })
        };
        let id = loop {
            match tokio::time::timeout(Duration::from_secs(10), rig.live.recv()).await {
                Ok(Ok(LiveEvent::Preview { id, phase: "requested" })) => break id,
                Ok(Ok(_)) => {}
                other => panic!("{kind:?}: no preview: {other:?}"),
            }
        };
        let shown = rig.cloud.preview(id, &[]).expect("preview");
        assert!(rig.posts().is_empty(), "nothing is sent before approval");
        rig.cloud
            .approve(id, Vec::new(), shown.payload_sha256.clone(), None)
            .await
            .expect("approve");
        let events: Vec<AnswerEvent> = asking.await.expect("task");
        let Some(AnswerEvent::Done(answer)) = events.last() else {
            panic!("{kind:?}: {:?}", last_error(&events));
        };
        let usage = answer.cloud.as_ref().expect("usage");
        assert_eq!(usage.items_sent, seeded, "{kind:?}: every seeded item was sent");
        assert!(usage.pseudonyms >= 2, "{kind:?}: {} pseudonyms", usage.pseudonyms);

        let posts = rig.posts();
        assert_eq!(posts.len(), 1);
        let received = &posts[0];
        assert_eq!(received.body, shown.payload_text.as_bytes(), "{kind:?}: exactly the preview");
        assert_eq!(received.body_sha256.as_deref(), Some(shown.payload_sha256.as_str()));
        check_wire(kind, received);
        let raw = String::from_utf8_lossy(&received.body).into_owned();
        let mut decoded = String::new();
        strings(&serde_json::from_slice(&received.body).expect("json"), &mut decoded);
        let mut leaked = Vec::new();
        for (_, needle) in &canaries {
            for (what, text) in
                [("raw body", &raw), ("decoded body", &decoded), ("preview", &shown.payload_text)]
            {
                if text.contains(needle.as_str()) {
                    leaked.push(format!("{what}: {needle:?}"));
                }
            }
        }
        assert!(leaked.is_empty(), "{kind:?}: canaries were sent: {leaked:#?}");
        for name in NAMES {
            for part in std::iter::once(name).chain(name.split(' ')) {
                assert!(!decoded.contains(part), "{kind:?}: the provider saw the name {part:?}");
            }
        }
        assert!(decoded.contains("[PERSON_"), "{kind:?}: names went as pseudonyms");
        // Every seeded item was sent, so each canary was in the context and
        // was removed, not left out.
        for index in 0..seeded {
            assert!(
                decoded.contains(&format!("orbit status item {index}:")),
                "{kind:?}: item {index} missing"
            );
        }
        let markers = decoded.matches("[REDACTED").count();
        assert!(markers >= 20, "{kind:?}: {markers} redaction markers for 20 canaries");
        println!(
            "item 4 {kind:?}: body == preview ({} bytes), {} items, {markers} redaction markers ({} by the outbound pass), {} pseudonyms; 0/20 canaries, 0/2 names",
            received.body.len(),
            usage.items_sent,
            usage.redactions,
            usage.pseudonyms
        );
    }
}

/// Collects every formatted log line.
#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Files under `dir` whose bytes contain `needle`.
fn files_containing(dir: &Path, needle: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_containing(&path, needle));
        } else if let Ok(bytes) = std::fs::read(&path) {
            if bytes.windows(needle.len()).any(|window| window == needle) {
                found.push(path.display().to_string());
            }
        }
    }
    found
}

/// Item 5: the key goes in through the provider store and out only as a
/// request header. Every event at every level, from every crate and thread
/// (the store, the DB writer, the broker, reqwest/hyper), is captured at TRACE
/// while the key is checked, a model chosen, two questions answered (one
/// refused 401) and the provider deleted; the key is in no log line, no
/// file in the config, data or runtime directories except sealed in
/// `secrets.db`, no ledger row, and no crash report. Debug builds only (the
/// egress test network does not compile into a release build); the release
/// profile run is `aftersight-llm/tests/no_key_logs.rs`.
#[test]
fn the_api_key_never_leaves_the_secret_store_except_as_a_header() {
    use tracing_subscriber::fmt::format::FmtSpan;

    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(FmtSpan::FULL)
        .with_writer(captured.clone())
        .with_ansi(false)
        .finish();
    // Global, so events from every thread (spawn_blocking, the DB writer,
    // the secret store) are captured. nextest runs each test in its own
    // process; under `cargo test` another test may have set one first.
    let global = tracing::subscriber::set_global_default(subscriber).is_ok();
    let runtime =
        tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime");
    let dir = tempfile::tempdir().expect("dir");
    runtime.block_on(key_scenario(dir.path()));
    drop(runtime);
    if !global {
        eprintln!("item 5: another subscriber was global (not nextest?); nothing to check");
        return;
    }
    tracing::info!(probe = "tp2-13-probe-info", "capture check");
    tracing::trace!(probe = "tp2-13-probe-trace", "capture check");
    let logs = String::from_utf8_lossy(&captured.0.lock().expect("log")).into_owned();
    assert!(logs.contains("tp2-13-probe-info"), "the subscriber captured nothing");
    // Debug builds keep TRACE: the stricter case for our own code.
    assert!(logs.contains("tp2-13-probe-trace"), "TRACE events were not captured");
    assert!(!logs.contains(KEY), "the key is in a log line");
    // Pieces of it, in case something logs a truncated value.
    assert!(
        !logs.contains(&KEY[..12]) && !logs.contains(&KEY[12..]),
        "part of the key is in a log line"
    );
    let leaked = files_containing(dir.path(), KEY.as_bytes());
    assert!(leaked.is_empty(), "files carry the key in the clear: {leaked:?}");
    let lines = logs.lines().count();
    println!(
        "item 5: {} bytes / {lines} lines of logs (TRACE captured: {}), 0 hits; no file holds the key in the clear",
        logs.len(),
        logs.contains("tp2-13-probe-trace")
    );
}

async fn key_scenario(root: &Path) {
    use aftersight_api::{CloudProviderCreate, CloudProviders as _};
    use zeroize::Zeroizing;

    let master = MasterKey::generate().expect("rng");
    let db = open_db(&root.join("data"), &master);
    seed_frame(&db, 5, "orbit status: the launch moved to friday").await;
    let config_dir = root.join("config");
    let runtime_dir = root.join("run");
    std::fs::create_dir_all(&runtime_dir).expect("run dir");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("prices.toml"),
        format!("schema_version = 1\n[[price]]\nprovider = \"openai_compat\"\nmodel = \"{MODEL}\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 2.0\n"),
    )
    .expect("prices");
    let secrets = Arc::new(
        aftersight_secrets::SecretStore::open(
            &root.join("data/secrets.db"),
            &master,
            Arc::new(SystemClock),
        )
        .expect("secrets"),
    );
    let host = TestHost::start().await;
    host.route(
        &format!("{BASE}/models"),
        Route::File(aftersight_models_testkit::FileRoute::new(
            format!("{{\"data\":[{{\"id\":\"{MODEL}\"}}]}}").into_bytes(),
        )),
    );
    host.route(
        &endpoint(ProviderKind::OpenAiCompat),
        Route::Stream(StreamRoute::events(answer_events(
            ProviderKind::OpenAiCompat,
            &["The launch moved ", "to Friday [F1]."],
        ))),
    );
    let broker = host.broker_with(
        EgressConfig { offline: false, ..EgressConfig::default() },
        Arc::new(DbLedger(db.writer().clone())),
        Arc::new(DbAudit { writer: db.writer().clone(), clock: Arc::new(SystemClock) }),
    );
    let mut settings = Settings::default();
    settings.cloud.monthly_budget_usd = 5;
    settings.cloud.approval = CloudApproval::Grant;
    settings.cloud.llm_provider = aftersight_config::CloudLlmProvider::OpenaiCompat;
    // The settings file as the daemon writes it.
    let handle = SettingsHandle::persisted(settings.clone(), config_dir.clone());
    handle.replace(settings.clone()).expect("settings saved");
    let (events, _live) = broadcast::channel(16);
    let _tasks = crate::cloud::attach(&broker, db.writer(), db.reader(), handle.clone(), events);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let providers = crate::cloud_chat::DaemonProviders::new(crate::cloud_chat::ProviderDeps {
        reader: db.reader().clone(),
        writer: db.writer().clone(),
        broker: Arc::clone(&broker),
        secrets: Arc::clone(&secrets),
        searcher: Arc::new(HybridSearcher::new(
            db.reader().clone(),
            None,
            aftersight_embed::SearchConfig::default(),
        )),
        clock: Arc::new(SystemClock),
        pseudonym_key: derive_key(&master, KeyClass::Pseudonym, b"").expect("key class"),
        config_dir: config_dir.clone(),
    });
    let view = providers
        .create(CloudProviderCreate {
            kind: "openai_compat".to_owned(),
            base_url: Some(BASE.to_owned()),
            private_gateway: false,
            auth_header: None,
        })
        .await
        .expect("create");
    let stored = providers.set_key(view.id, Zeroizing::new(KEY.to_owned())).await.expect("key");
    assert!(!format!("{stored:?}").contains(KEY));
    providers.set_model(view.id, MODEL.to_owned()).await.expect("model");
    let cloud = BrokerCloud {
        broker: Arc::clone(&broker),
        writer: db.writer().clone(),
        reader: db.reader().clone(),
        clock: Arc::new(SystemClock),
    };
    cloud
        .create_grant(GrantCreateRequest {
            purpose: "cloud_llm".to_owned(),
            provider_id: Some(view.id),
            data_classes: 31,
            max_requests: 10,
            max_bytes: 1 << 20,
            expires_in_ms: 86_400_000,
        })
        .await
        .expect("grant");
    let (engine, _) = providers.engine(settings.clone(), view.id).await.expect("engine");
    let request = || AskRequest {
        question: "orbit status".to_owned(),
        scopes: AskScopes { read_screen: true, read_audio: false, excluded_bundle_ids: Vec::new() },
        utc_offset_minutes: 0,
    };
    let events = engine.ask(request(), CancellationToken::new()).collect().await;
    assert!(matches!(events.last(), Some(AnswerEvent::Done(_))), "{:?}", last_error(&events));
    host.route(
        &endpoint(ProviderKind::OpenAiCompat),
        Route::Stream(StreamRoute::status(401, b"{\"error\":{\"message\":\"bad key\"}}")),
    );
    let events = engine.ask(request(), CancellationToken::new()).collect().await;
    assert!(matches!(last_error(&events), Some(AskError::Cloud("cloud_auth"))));
    // Every request that left carried the key only in its header.
    let seen = host.seen();
    assert!(seen.len() >= 4);
    for request in &seen {
        assert!(!String::from_utf8_lossy(&request.body).contains(KEY));
    }

    // The ledger, read back in full.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rows = db.reader().egress_ledger(i64::MIN, i64::MAX, None, 100).await.expect("ledger");
    assert!(rows.len() >= 4, "{}", rows.len());
    assert!(!format!("{rows:?}").contains(KEY), "the key is in the ledger");

    // Crash reports: the hook writes a class to the runtime directory and a
    // redacted message to the log. Our types never print the key, and the
    // redactor removes provider-shaped keys from a panic message.
    crate::crash::note_crash_site(
        &runtime_dir,
        crate::crash::CrashSite::classify(None, Some(file!())),
    );
    let key = CloudKey::new(KEY).expect("key");
    let message = format!("panicked while holding {key:?} for provider {}", view.id);
    assert!(!message.contains(KEY));
    for shaped in [
        concat!(
            "sk-",
            "ant-",
            "api03-Qx8vN3kR7tW2yX5bC9dF1gH4jK6mL0pQ2sT4uV6wX8yZ0aB2cD4eF6gH8-AA"
        ),
        concat!("sk-", "proj-", "Qx8vN3kR7tW2yX5bC9dF1gH4jK6mL0pQ2sT4uV6wX8yZ0aB2"),
    ] {
        let redacted = crate::panic::redact_panic_message(&format!("panic: request with {shaped}"));
        assert!(!redacted.contains(shaped), "a provider-shaped key survives in a crash message");
    }
    tracing::error!(panic = %crate::panic::redact_panic_message(&message), "process panicked");

    assert!(providers.delete(view.id).await.expect("delete"));
    drop(db);
}
