//! Chat routes (Prompt 21) against a real server and database, with the echo
//! model: availability (409 + hint), the SSE stream, scopes for retrieval
//! and for reading history back, scrubbed questions and titles, the audit
//! row, the question rate limit, one answer per token, body limits, deletes,
//! and forget with "delete chats that cited it".

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aftersight_api::{create_token_local, serve, ApiConfig, ApiDeps, ChatBackend, SettingsHandle};
use aftersight_config::Settings;
use aftersight_core::{
    Clock, HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock,
};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    CaptureDb, FrameWrite, NopMediaCleanup, TextSource, WriterSecrets, DEFAULT_READER_COUNT,
};
use aftersight_llm::ask::testing::{EchoProvider, MemoryFrame, MemoryHistory, MemoryTranscript};
use aftersight_llm::{AnswerEngine, AskConfig};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Builds an echo engine per question; remembers the last provider so a
/// test can read the prompt it was given.
struct TestChat {
    frame: Mutex<i64>,
    script: Mutex<String>,
    delay: Mutex<Duration>,
    last: Mutex<Option<Arc<EchoProvider>>>,
}

impl TestChat {
    fn prompt(&self) -> String {
        self.last
            .lock()
            .expect("lock")
            .as_ref()
            .and_then(|provider| provider.last_request())
            .map(|request| request.messages.iter().map(|m| m.content.clone()).collect())
            .unwrap_or_default()
    }

    fn calls(&self) -> usize {
        self.last.lock().expect("lock").as_ref().map_or(0, |provider| provider.calls())
    }
}

impl ChatBackend for TestChat {
    fn engine(&self, _settings: &Settings) -> Option<Arc<AnswerEngine>> {
        let now = SystemClock.now_ms();
        let history = MemoryHistory {
            frames: vec![MemoryFrame {
                id: *self.frame.lock().expect("lock"),
                ts: now - 60_000,
                app: "Notes".to_owned(),
                bundle_id: "com.example.notes".to_owned(),
                text: "alpha launch plan SCREENMARK".to_owned(),
                url: None,
            }],
            transcripts: vec![MemoryTranscript {
                id: 7,
                ts: now - 120_000,
                meeting: None,
                speaker: Some("Speaker 1".to_owned()),
                text: "alpha launch moves AUDIOMARK".to_owned(),
            }],
            ..MemoryHistory::default()
        };
        let delay = *self.delay.lock().expect("lock");
        let provider = Arc::new(
            EchoProvider::scripted(self.script.lock().expect("lock").clone())
                .with_token_delay(delay),
        );
        *self.last.lock().expect("lock") = Some(Arc::clone(&provider));
        AnswerEngine::new(provider, Arc::new(history), Arc::new(SystemClock), AskConfig::default())
            .ok()
            .map(Arc::new)
    }
}

/// A cloud provider store whose engine is the echo model, so the routing
/// and its checks can be tested without a network (P2-13).
struct TestProviders {
    chat: Arc<TestChat>,
    engines: Mutex<usize>,
}

impl aftersight_api::CloudProviders for TestProviders {
    fn list(&self) -> Fut<'_, aftersight_api::CloudProviderList> {
        Box::pin(async { Err(aftersight_api::CloudProviderError::Unavailable) })
    }
    fn create(
        &self,
        _request: aftersight_api::CloudProviderCreate,
    ) -> Fut<'_, aftersight_api::CloudProviderView> {
        Box::pin(async { Err(aftersight_api::CloudProviderError::Unavailable) })
    }
    fn delete(&self, _id: i64) -> Fut<'_, bool> {
        Box::pin(async { Err(aftersight_api::CloudProviderError::Unavailable) })
    }
    fn set_key(
        &self,
        _id: i64,
        _key: zeroize::Zeroizing<String>,
    ) -> Fut<'_, aftersight_api::CloudKeyStored> {
        Box::pin(async { Err(aftersight_api::CloudProviderError::Unavailable) })
    }
    fn models(&self, _id: i64) -> Fut<'_, aftersight_api::CloudModelList> {
        Box::pin(async { Err(aftersight_api::CloudProviderError::Unavailable) })
    }
    fn set_model(&self, _id: i64, _model: String) -> Fut<'_, aftersight_api::CloudProviderView> {
        Box::pin(async { Err(aftersight_api::CloudProviderError::Unavailable) })
    }
    fn engine(&self, settings: Settings, id: i64) -> Fut<'_, (Arc<AnswerEngine>, String)> {
        Box::pin(async move {
            if id != 3 {
                return Err(aftersight_api::CloudProviderError::Missing);
            }
            *self.engines.lock().expect("lock") += 1;
            let engine = self
                .chat
                .engine(&settings)
                .ok_or(aftersight_api::CloudProviderError::Unavailable)?;
            Ok((engine, "cloud-model".to_owned()))
        })
    }
}

type Fut<'a, T> = aftersight_api::CatalogFuture<'a, Result<T, aftersight_api::CloudProviderError>>;

/// Offline mode, switchable by the test.
#[derive(Default)]
struct TestEgress {
    offline: Mutex<bool>,
}

impl aftersight_api::EgressControl for TestEgress {
    fn status(&self) -> aftersight_api::EgressState {
        aftersight_api::EgressState { offline: *self.offline.lock().expect("lock"), stopped: false }
    }
    fn set_offline(
        &self,
        on: bool,
        _actor: Option<aftersight_core::TokenId>,
    ) -> aftersight_api::CatalogFuture<
        '_,
        Result<aftersight_api::EgressState, aftersight_api::EgressControlError>,
    > {
        *self.offline.lock().expect("lock") = on;
        Box::pin(async move { Ok(aftersight_api::EgressState { offline: on, stopped: false }) })
    }
    fn panic_stop(
        &self,
        _actor: Option<aftersight_core::TokenId>,
    ) -> aftersight_api::CatalogFuture<'_, aftersight_api::EgressState> {
        Box::pin(async { aftersight_api::EgressState { offline: true, stopped: true } })
    }
}

struct World {
    root: PathBuf,
    socket: PathBuf,
    running: aftersight_api::RunningApi,
    db: CaptureDb,
    settings: SettingsHandle,
    chat: Arc<TestChat>,
    providers: Arc<TestProviders>,
    egress: Arc<TestEgress>,
    admin: String,
}

impl World {
    async fn start(name: &str) -> Self {
        let root = PathBuf::from(format!("/tmp/as-chat-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["data", "media"] {
            std::fs::create_dir_all(root.join(dir)).expect("dir");
        }
        let master = MasterKey::generate().expect("rng");
        let key = |class| derive_key(&master, class, b"").expect("key class");
        let db = CaptureDb::open(
            &root.join("data"),
            &key(KeyClass::Db),
            WriterSecrets {
                media_root: key(KeyClass::MediaRoot),
                audio_root: key(KeyClass::AudioRoot),
                audit_key: key(KeyClass::Audit),
            },
            Arc::new(NopMediaCleanup),
            "0.2.0-chat",
            &SystemClock,
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("open");
        let frame = seed_frame(&db).await;
        let mut settings = Settings::default();
        settings.llm.enabled = true;
        settings.llm.model = Some("echo:latest".to_owned());
        settings.llm.model_digest = Some(DIGEST.to_owned());
        let handle = SettingsHandle::memory(settings);
        let chat = Arc::new(TestChat {
            frame: Mutex::new(frame),
            script: Mutex::new(format!("Alpha ships Friday [F{frame}].")),
            delay: Mutex::new(Duration::ZERO),
            last: Mutex::new(None),
        });
        let mut deps = ApiDeps::local(
            db.reader().clone(),
            db.writer().clone(),
            key(KeyClass::TokenHmac),
            Arc::new(SystemClock),
            health(),
        );
        deps.settings = handle.clone();
        deps.chat = Some(Arc::clone(&chat) as Arc<dyn ChatBackend>);
        let providers = Arc::new(TestProviders { chat: Arc::clone(&chat), engines: Mutex::new(0) });
        deps.cloud_providers =
            Some(Arc::clone(&providers) as Arc<dyn aftersight_api::CloudProviders>);
        let egress = Arc::new(TestEgress::default());
        deps.egress = Some(Arc::clone(&egress) as Arc<dyn aftersight_api::EgressControl>);
        let running = serve(
            ApiConfig {
                runtime_dir: root.join("run"),
                uds_enabled: true,
                tcp_enabled: false,
                tcp_port: 0,
            },
            deps,
        )
        .await
        .expect("serve");
        let socket = running.socket_path().expect("socket").to_path_buf();
        let admin = create_token_local(&socket, "chat-admin", "admin").await.expect("admin");
        Self { root, socket, running, db, settings: handle, chat, providers, egress, admin }
    }

    async fn token(&self, name: &str, scope: &str) -> String {
        let body = json!({ "name": name, "scope": scope }).to_string();
        let reply = call(&self.socket, "POST", "/v1/tokens", Some(&self.admin), Some(&body)).await;
        reply.json()["token"].as_str().unwrap_or_else(|| panic!("{}", reply.text())).to_owned()
    }

    async fn session(&self, token: &str) -> i64 {
        let reply = call(&self.socket, "POST", "/v1/chat/sessions", Some(token), None).await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["id"].as_i64().expect("id")
    }

    async fn ask(&self, token: &str, session: i64, question: &str) -> Reply {
        let body = json!({ "question": question, "utc_offset_minutes": 0 }).to_string();
        let path = format!("/v1/chat/sessions/{session}/messages");
        call(&self.socket, "POST", &path, Some(token), Some(&body)).await
    }

    async fn audit(&self) -> Vec<aftersight_db::AuditLogRow> {
        self.db.reader().audit_log().await.expect("audit")
    }

    async fn stop(self) {
        self.running.shutdown().await.expect("shutdown");
        drop(self.db);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn seed_frame(db: &CaptureDb) -> i64 {
    let now = SystemClock.now_ms();
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let segment = db.writer().segment_for(now).await.expect("segment");
    db.writer()
        .try_insert_frame(FrameWrite {
            id: None,
            ts: now - 60_000,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: Some("Plan".to_owned()),
            url: None,
            media_path: None,
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: "alpha launch plan".to_owned(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("frame")
        .as_raw()
}

/// (event, data) pairs of an SSE body.
fn events(reply: &Reply) -> Vec<(String, Value)> {
    let text = reply.text();
    text.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            let mut event = String::new();
            let mut data = Value::Null;
            for line in block.lines() {
                if let Some(name) = line.strip_prefix("event: ") {
                    event = name.to_owned();
                } else if let Some(json) = line.strip_prefix("data: ") {
                    data = serde_json::from_str(json).expect("data json");
                }
            }
            (event, data)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_off_or_no_model_is_409_with_a_hint_and_history_stays_readable() {
    let world = World::start("off").await;
    let token = world.token("off", "read,chat").await;
    let session = world.session(&token).await;
    let mut settings = world.settings.get();
    settings.llm.enabled = false;
    world.settings.replace(settings.clone()).expect("settings");
    for reply in [
        call(&world.socket, "POST", "/v1/chat/sessions", Some(&token), None).await,
        world.ask(&token, session, "alpha?").await,
    ] {
        assert_eq!(reply.status, 409, "{}", reply.text());
        assert_eq!(reply.json()["code"], "AS-API-409");
        assert_eq!(reply.json()["hint"], "enable_chat");
    }
    // (Chat on with no model fails settings validation; the handler's
    // `choose_model` case is a unit test in `chat_routes`.)
    assert_eq!(world.chat.calls(), 0, "no engine was asked");
    // Reading and deleting history work while chat is off.
    let list = call(&world.socket, "GET", "/v1/chat/sessions", Some(&token), None).await;
    assert_eq!(list.status, 200);
    let path = format!("/v1/chat/sessions/{session}");
    assert_eq!(call(&world.socket, "DELETE", &path, Some(&token), None).await.status, 200);
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_streams_tokens_citations_and_done_and_is_saved_scrubbed_and_audited() {
    let world = World::start("ask").await;
    let token = world.token("asker", "read,chat").await;
    let session = world.session(&token).await;
    let key = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");
    let question = format!("QUESTIONMARK what is the alpha launch plan, and is {key} our key");
    let reply = world.ask(&token, session, &question).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.header("content-type"), Some("text/event-stream"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    let events = events(&reply);
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert!(names.first() == Some(&"token"), "{names:?}");
    assert_eq!(names.last(), Some(&"done"), "{names:?}");
    let frame = *world.chat.frame.lock().expect("lock");
    let citation = events.iter().find(|(name, _)| name == "citation").expect("citation");
    assert_eq!(citation.1["id"], format!("F{frame}"));
    assert_eq!(citation.1["kind"], "frame");
    let done = &events.last().expect("done").1;
    assert_eq!(done["grounded"], true);
    assert_eq!(done["untrusted"], true);
    assert_eq!(done["text"], format!("Alpha ships Friday [F{frame}]."));
    // Retrieval used screen text (the token holds `read`) and no transcript.
    let prompt = world.chat.prompt();
    assert!(prompt.contains("SCREENMARK"), "{prompt}");
    assert!(!prompt.contains("AUDIOMARK"), "{prompt}");

    // Saved: the question scrubbed, the title scrubbed and cut, citations by id.
    let detail =
        call(&world.socket, "GET", &format!("/v1/chat/sessions/{session}"), Some(&token), None)
            .await;
    let body = detail.json();
    assert_eq!(body["untrusted"], true);
    let messages = body["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2);
    let saved_question = messages[0]["text"].as_str().expect("question");
    assert!(saved_question.contains("QUESTIONMARK"), "{saved_question}");
    assert!(!saved_question.contains(key), "{saved_question}");
    assert_eq!(messages[1]["citations"][0]["source_id"], frame);
    assert_eq!(messages[1]["withheld"], false);
    let title = body["session"]["title"].as_str().expect("title");
    assert!(title.chars().count() <= 60 && title.starts_with("QUESTIONMARK"), "{title}");
    assert!(!detail.text().contains(key));

    // One audit row: token, session, hits, digest; never the question.
    let rows = world.audit().await;
    let asked: Vec<_> = rows.iter().filter(|row| row.action == "chat.ask").collect();
    assert_eq!(asked.len(), 1);
    let target = asked[0].target.clone().expect("target");
    assert!(target.starts_with(&format!("session={session} hits=")), "{target}");
    assert!(target.ends_with(&format!("model=sha256:{DIGEST}")), "{target}");
    assert!(asked[0].actor_token_id.is_some());
    for row in &rows {
        let text = format!("{} {:?} {}", row.action, row.target, row.result);
        assert!(!text.contains("QUESTIONMARK") && !text.contains("alpha"), "{text}");
    }
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn retrieval_and_reading_back_follow_the_other_scopes() {
    let world = World::start("scopes").await;
    // Chat alone: nothing may be retrieved, so the model is not called.
    let chat_only = world.token("chat-only", "chat").await;
    let session = world.session(&chat_only).await;
    let reply = world.ask(&chat_only, session, "alpha launch?").await;
    let done = events(&reply).pop().expect("done").1;
    assert_eq!(done["not_found"], true, "{done}");
    assert_eq!(world.chat.calls(), 0);

    // Chat with read_audio: transcripts only.
    let audio = world.token("chat-audio", "read_audio,chat").await;
    *world.chat.script.lock().expect("lock") = "It moves [T7].".to_owned();
    let audio_session = world.session(&audio).await;
    let reply = world.ask(&audio, audio_session, "alpha launch?").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let prompt = world.chat.prompt();
    assert!(prompt.contains("AUDIOMARK") && !prompt.contains("SCREENMARK"), "{prompt}");

    // That answer used transcripts: a token without read_audio sees it withheld.
    let screen = world.token("chat-screen", "read,chat").await;
    let path = format!("/v1/chat/sessions/{audio_session}");
    let seen = call(&world.socket, "GET", &path, Some(&screen), None).await.json();
    let answer = &seen["messages"][1];
    assert_eq!(answer["withheld"], true, "{seen}");
    assert_eq!(answer["text"], Value::Null);
    assert_eq!(answer["citations"], json!([]));
    let own = call(&world.socket, "GET", &path, Some(&audio), None).await.json();
    assert_eq!(own["messages"][1]["withheld"], false);

    // Without `chat`, every chat route is 403.
    let read = world.token("read-only", "read").await;
    let denied = call(&world.socket, "GET", "/v1/chat/sessions", Some(&read), None).await;
    assert_eq!(denied.status, 403);
    world.stop().await;
}

/// P2-13 item 5: a cloud session needs `chat_cloud`, `cloud.llm_provider`
/// and Offline mode off, checked when it is created and at every question;
/// its answer comes from the provider's engine; `local: true` answers with
/// the local model instead.
#[tokio::test(flavor = "multi_thread")]
async fn cloud_sessions_need_chat_cloud_a_provider_and_offline_off() {
    let world = World::start("cloud").await;
    let create = |token: String, body: &'static str| {
        let socket = world.socket.clone();
        async move { call(&socket, "POST", "/v1/chat/sessions", Some(&token), Some(body)).await }
    };
    let cloud3 = r#"{"provider":"cloud:3"}"#;
    // Without chat_cloud: 403, whatever else is set.
    let plain = world.token("plain", "read,chat").await;
    let mut settings = world.settings.get();
    settings.cloud.llm_provider = aftersight_config::CloudLlmProvider::Anthropic;
    world.settings.replace(settings.clone()).expect("settings");
    assert_eq!(create(plain.clone(), cloud3).await.status, 403);

    let cloud = world.token("cloud", "read,chat,chat_cloud").await;
    // No cloud.llm_provider: 409.
    settings.cloud.llm_provider = aftersight_config::CloudLlmProvider::None;
    world.settings.replace(settings.clone()).expect("settings");
    let reply = create(cloud.clone(), cloud3).await;
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(reply.json()["cloud_code"], "cloud_not_configured");
    // Offline mode on: 409.
    settings.cloud.llm_provider = aftersight_config::CloudLlmProvider::Anthropic;
    world.settings.replace(settings.clone()).expect("settings");
    *world.egress.offline.lock().expect("lock") = true;
    let reply = create(cloud.clone(), cloud3).await;
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert!(reply.text().contains("Offline"));
    assert_eq!(reply.json()["cloud_code"], "cloud_offline");
    *world.egress.offline.lock().expect("lock") = false;
    // An unknown provider, a malformed one.
    assert_eq!(create(cloud.clone(), r#"{"provider":"cloud:9"}"#).await.status, 404);
    assert_eq!(create(cloud.clone(), r#"{"provider":"remote"}"#).await.status, 400);

    // Created: the provider's model and id are recorded.
    let reply = create(cloud.clone(), cloud3).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["provider"], "cloud:3");
    assert_eq!(reply.json()["model"], "cloud-model");
    let session = reply.json()["id"].as_i64().expect("id");
    let engines = *world.providers.engines.lock().expect("lock");

    // A question in it is answered through the provider backend.
    let reply = world.ask(&cloud, session, "alpha launch?").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(*world.providers.engines.lock().expect("lock"), engines + 1);
    let audit = world.audit().await;
    let row = audit.iter().rev().find(|row| row.action == "chat.ask").expect("audit");
    assert!(
        row.target.as_deref().is_some_and(|t| t.contains("provider=cloud:3 model=cloud-model")),
        "{row:?}"
    );

    // The same session is refused once Offline mode is on, or for a token
    // without chat_cloud; `local: true` still answers locally.
    *world.egress.offline.lock().expect("lock") = true;
    let refused = world.ask(&cloud, session, "alpha launch?").await;
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(refused.json()["cloud_code"], "cloud_offline");
    assert_eq!(world.ask(&plain, session, "alpha launch?").await.status, 403);
    let body = json!({ "question": "alpha launch?", "local": true }).to_string();
    let path = format!("/v1/chat/sessions/{session}/messages");
    let reply = call(&world.socket, "POST", &path, Some(&plain), Some(&body)).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(*world.providers.engines.lock().expect("lock"), engines + 1, "not the cloud engine");
    let listed = call(&world.socket, "GET", "/v1/chat/sessions", Some(&cloud), None).await.json();
    assert_eq!(listed["sessions"][0]["provider"], "cloud:3");
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ten_questions_a_minute_one_answer_at_a_time_and_small_bodies() {
    let world = World::start("limits").await;
    let token = world.token("limits", "read,chat").await;
    let session = world.session(&token).await;
    let path = format!("/v1/chat/sessions/{session}/messages");
    let huge = json!({ "question": "a".repeat(8_200) }).to_string();
    let reply = call(&world.socket, "POST", &path, Some(&token), Some(&huge)).await;
    assert_eq!(reply.status, 413, "{}", reply.text());
    for bad in [
        r#"{"question":"  "}"#,
        r#"{"question":"q","x":1}"#,
        r#"{"question":"q","utc_offset_minutes":900}"#,
        "",
    ] {
        let reply = call(&world.socket, "POST", &path, Some(&token), Some(bad)).await;
        assert_eq!(reply.status, 400, "{bad}: {}", reply.text());
    }
    let unknown = world.ask(&token, 999_999, "alpha?").await;
    assert_eq!(unknown.status, 404);

    // One answer per token: a slow answer holds the slot.
    *world.chat.delay.lock().expect("lock") = Duration::from_millis(150);
    let socket = world.socket.clone();
    let slow_token = token.clone();
    let slow_path = path.clone();
    let slow = tokio::spawn(async move {
        let body = json!({ "question": "alpha?" }).to_string();
        call(&socket, "POST", &slow_path, Some(&slow_token), Some(&body)).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let busy = world.ask(&token, session, "alpha again?").await;
    assert_eq!(busy.status, 429, "{}", busy.text());
    assert!(busy.text().contains("already in progress"));
    let other = world.token("other", "read,chat").await;
    let other_session = world.session(&other).await;
    let parallel = world.ask(&other, other_session, "alpha?").await;
    assert_eq!(parallel.status, 200, "another token is not blocked");
    let first = slow.await.expect("slow");
    assert_eq!(events(&first).last().map(|(name, _)| name.clone()).as_deref(), Some("done"));
    *world.chat.delay.lock().expect("lock") = Duration::ZERO;

    // Ten questions a minute: the slow one and the busy refusal did not count
    // the same way (the refusal came after the limiter), so count to the limit.
    let mut answered = 2; // the slow question and the refused one
    loop {
        let reply = world.ask(&token, session, "alpha?").await;
        if reply.status == 429 {
            assert!(reply.text().contains("too many questions"), "{}", reply.text());
            break;
        }
        assert_eq!(reply.status, 200, "{}", reply.text());
        answered += 1;
        assert!(answered <= 10, "more than ten questions a minute were answered");
    }
    assert_eq!(answered, 10);
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deletes_are_audited_and_forget_honours_delete_cited_chats() {
    let world = World::start("forget").await;
    let token = world.token("forget", "read,chat").await;
    let control = world.token("forget-control", "control").await;

    // Keep the chat: the citation goes, the answer is marked.
    let kept = world.session(&token).await;
    assert_eq!(world.ask(&token, kept, "alpha?").await.status, 200);
    let now = SystemClock.now_ms();
    let body =
        json!({ "from": now - 3_600_000, "to": now, "delete_cited_chats": false }).to_string();
    let forgot = call(&world.socket, "POST", "/v1/forget", Some(&control), Some(&body)).await;
    assert_eq!(forgot.status, 200, "{}", forgot.text());
    assert_eq!(forgot.json()["frames_removed"], 1);
    assert_eq!(forgot.json()["chat_messages_marked"], 1);
    let path = format!("/v1/chat/sessions/{kept}");
    let detail = call(&world.socket, "GET", &path, Some(&token), None).await.json();
    assert_eq!(detail["messages"][1]["sources_forgotten"], true);
    assert_eq!(detail["messages"][1]["citations"], json!([]));

    // The default deletes chats that cited what is forgotten.
    let frame = seed_frame(&world.db).await;
    *world.chat.frame.lock().expect("lock") = frame;
    *world.chat.script.lock().expect("lock") = format!("Alpha [F{frame}].");
    let cited = world.session(&token).await;
    let reply = world.ask(&token, cited, "alpha?").await;
    assert_eq!(events(&reply).pop().expect("done").1["grounded"], true, "{}", reply.text());
    let now = SystemClock.now_ms();
    let body = json!({ "from": now - 3_600_000, "to": now }).to_string();
    let forgot = call(&world.socket, "POST", "/v1/forget", Some(&control), Some(&body)).await;
    assert_eq!(forgot.json()["chat_messages_deleted"], 2, "{}", forgot.text());
    let path = format!("/v1/chat/sessions/{cited}");
    assert_eq!(call(&world.socket, "GET", &path, Some(&token), None).await.status, 404);

    // Delete one session, then all history: both audited.
    let path = format!("/v1/chat/sessions/{kept}");
    assert_eq!(call(&world.socket, "DELETE", &path, Some(&token), None).await.status, 200);
    let another = world.session(&token).await;
    let all = call(&world.socket, "DELETE", "/v1/chat/sessions", Some(&token), None).await;
    assert_eq!(all.json()["sessions_deleted"], 1, "{}", all.text());
    let rows = world.audit().await;
    let deleted = rows.iter().find(|row| row.action == "chat.delete").expect("chat.delete");
    assert_eq!(deleted.target.as_deref(), Some(kept.to_string().as_str()));
    assert!(rows.iter().any(|row| row.action == "chat.delete_all"));
    let path = format!("/v1/chat/sessions/{another}");
    assert_eq!(call(&world.socket, "GET", &path, Some(&token), None).await.status, 404);
    world.stop().await;
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|err| panic!("not JSON ({err}): {}", self.text()))
    }
}

async fn call(
    socket: &Path,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> Reply {
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    let body = body.unwrap_or("");
    if !body.is_empty() || method != "GET" {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("Connection: close\r\n\r\n");
    request.push_str(body);
    let mut stream = connect_ipc(socket).await;
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut raw))
        .await
        .expect("reply in time")
        .expect("read");
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n").expect("headers");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("status");
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    if headers.iter().any(|(name, value)| name == "transfer-encoding" && value == "chunked") {
        body = dechunk(&body);
    }
    Reply { status, headers, body }
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = raw.windows(2).position(|window| window == b"\r\n") else {
            return out;
        };
        let size_text = String::from_utf8_lossy(&raw[..line_end]).into_owned();
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .expect("chunk size");
        raw = &raw[line_end + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

fn health() -> tokio::sync::watch::Receiver<HealthReport> {
    let (_sender, receiver) =
        tokio::sync::watch::channel(HealthReport::from_observation(HealthObservation {
            state: HealthState::Running,
            reasons: Vec::new(),
            last_frame_persisted_at: Some(1),
            last_trigger_at: None,
            progress_stale: false,
            metrics: Metrics::new().snapshot(),
            disk_free_bytes: Some(1),
            db_ok: true,
            permissions: Permissions { screen_recording: true, accessibility: false },
            recovery: None,
        }));
    receiver
}

/// Connects to the API endpoint `socket` through the platform transport: the
/// Unix socket on macOS and Linux, the named pipe derived from it on Windows.
async fn connect_ipc(socket: &std::path::Path) -> aftersight_platform::IpcStream {
    let dir = socket.parent().expect("runtime dir");
    let name = socket.file_name().and_then(|name| name.to_str()).expect("endpoint name");
    aftersight_platform::ipc(dir).connect(name).await.expect("connect")
}
