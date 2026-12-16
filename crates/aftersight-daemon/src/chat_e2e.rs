//! Chat against the daemon's own chat backend (Testing P1-21): the real
//! database, hybrid search over it, the ML governor, and the API server, with
//! a mock model in place of Ollama.
//!
//! This does not call [`crate::run`]. That opens the login keychain.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{create_token_local, serve, ApiConfig, ApiDeps, ChatBackend, SettingsHandle};
use aftersight_config::Settings;
use aftersight_core::{
    AudioChunkId, Clock, HealthObservation, HealthReport, HealthState, Metrics, Permissions,
    SystemClock,
};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    AudioChunkWrite, CaptureDb, ChunkTranscriptWrite, DbError, FrameWrite, NopMediaCleanup,
    TextSource, TranscriptWrite, WriterSecrets, DEFAULT_READER_COUNT,
};
use aftersight_governor::{FixedInputs, Governor, GovernorConfig, GovernorSources};
use aftersight_llm::ask::testing::EchoProvider;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::chat::DaemonChat;

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const MINUTE: i64 = 60_000;

/// What the seeded history holds.
struct Seed {
    /// "orbit" on screen 5 minutes ago (inside a 15-minute forget).
    recent_frame: i64,
    /// "orbit" on screen 2 hours ago (outside it).
    old_frame: i64,
    /// "orbit" said in a meeting 3 minutes ago.
    transcripts: Vec<i64>,
}

/// How the mock model answers.
enum Model {
    /// Cites every block it was given.
    Echo,
    /// A fixed answer, built from the seeded ids.
    Script(fn(&Seed) -> String),
}

struct World {
    root: PathBuf,
    socket: PathBuf,
    admin: String,
    db: CaptureDb,
    running: aftersight_api::RunningApi,
    provider: Arc<EchoProvider>,
    settings: SettingsHandle,
    seed: Seed,
}

impl World {
    async fn start(name: &str, model: Model, token_delay: Duration) -> Self {
        let root = PathBuf::from(format!("/tmp/as-chat-e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["data", "media", "config"] {
            fs::create_dir_all(root.join(dir)).expect("dir");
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
            "0.2.0-chat-e2e",
            &SystemClock,
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("open");
        let seed = seed(&db).await;
        let provider = Arc::new(
            match model {
                Model::Echo => EchoProvider::new(),
                Model::Script(script) => EchoProvider::scripted(script(&seed)),
            }
            .with_token_delay(token_delay),
        );

        // The daemon's backend: governor, hybrid search, engine cache.
        let inputs = Arc::new(FixedInputs::new());
        let governor = Governor::new(
            GovernorConfig::default(),
            GovernorSources::fixed(&inputs),
            Arc::new(Metrics::new()),
        );
        governor.poll_now();
        let searcher = Arc::new(aftersight_embed::HybridSearcher::new(
            db.reader().clone(),
            None,
            aftersight_embed::SearchConfig::default(),
        ));
        let chat =
            DaemonChat::new(db.reader().clone(), searcher, Some(governor), Arc::new(SystemClock))
                .with_mock_provider(Arc::clone(&provider) as Arc<dyn aftersight_llm::LlmProvider>);

        let mut settings = Settings::default();
        settings.llm.enabled = true;
        settings.llm.model = Some("mock:latest".to_owned());
        settings.llm.model_digest = Some(DIGEST.to_owned());
        let mut deps = ApiDeps::local(
            db.reader().clone(),
            db.writer().clone(),
            key(KeyClass::TokenHmac),
            Arc::new(SystemClock),
            health(),
        );
        let handle = SettingsHandle::persisted(settings, root.join("config"));
        deps.settings = handle.clone();
        deps.media_dir = root.join("media");
        deps.chat = Some(Arc::new(chat) as Arc<dyn ChatBackend>);
        drop(master);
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
        let admin = create_token_local(&socket, "chat-e2e", "admin").await.expect("admin");
        Self { root, socket, admin, db, running, provider, settings: handle, seed }
    }

    async fn token(&self, name: &str, scope: &str) -> String {
        let body = json!({ "name": name, "scope": scope }).to_string();
        let reply = call(&self.socket, "POST", "/v1/tokens", Some(&self.admin), &body).await;
        reply.json()["token"].as_str().unwrap_or_else(|| panic!("{}", reply.text())).to_owned()
    }

    async fn session(&self, token: &str) -> i64 {
        let reply = call(&self.socket, "POST", "/v1/chat/sessions", Some(token), "").await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["id"].as_i64().expect("id")
    }

    async fn ask(&self, token: &str, session: i64, question: &str) -> Reply {
        let body = json!({ "question": question }).to_string();
        let path = format!("/v1/chat/sessions/{session}/messages");
        call(&self.socket, "POST", &path, Some(token), &body).await
    }

    /// Raw bytes of the database file and its WAL.
    fn files_contain(&self, needle: &str) -> bool {
        ["capture.db", "capture.db-wal", "capture.db-shm"].iter().any(|name| {
            fs::read(self.root.join("data").join(name)).is_ok_and(|bytes| {
                bytes.windows(needle.len()).any(|window| window == needle.as_bytes())
            })
        })
    }

    /// Decrypted: any chat message (or audit row) holding `needle`.
    async fn stored(&self, needle: &str) -> (usize, usize) {
        let needle = needle.to_owned();
        self.db
            .reader()
            .read(move |conn| {
                let count = |sql: &str| -> Result<usize, DbError> {
                    conn.query_row(sql, [&needle], |row| row.get::<_, i64>(0))
                        .map(|n| usize::try_from(n).unwrap_or(0))
                        .map_err(|_| DbError::Operation)
                };
                Ok((
                    count("SELECT count(*) FROM chat_messages WHERE instr(content, ?1) > 0")?,
                    count(
                        "SELECT count(*) FROM audit_log WHERE instr(action || ' ' || \
                         coalesce(target, '') || ' ' || result, ?1) > 0",
                    )?,
                ))
            })
            .await
            .expect("read")
    }

    async fn finish(self) {
        self.running.shutdown().await.expect("shutdown");
        drop(self.db);
        let _ = fs::remove_dir_all(&self.root);
    }
}

async fn seed(db: &CaptureDb) -> Seed {
    let now = SystemClock.now_ms();
    let writer = db.writer();
    let app = writer.upsert_app("com.example.notes", "Notes").await.expect("app");
    let frame = |ts: i64, text: &str| FrameWrite {
        id: None,
        ts,
        segment_id: aftersight_core::SegmentId::from_raw(0),
        monitor_id: 1,
        app_id: app,
        window_title: Some("Plans".to_owned()),
        url: None,
        media_path: None,
        phash: None,
        text_source: TextSource::Ax,
        redaction_count: 0,
        text: text.to_owned(),
    };
    let mut ids = Vec::new();
    for (ts, text) in [
        (now - 2 * 60 * MINUTE, "orbit plan draft from the spring"),
        (now - 5 * MINUTE, "orbit plan launch moved to friday"),
    ] {
        let segment = writer.segment_for(ts).await.expect("segment");
        let write = FrameWrite { segment_id: segment, ..frame(ts, text) };
        let id = writer.try_insert_frame(write).expect("queue").await.expect("reply");
        ids.push(id.expect("frame").as_raw());
    }

    let device = writer.upsert_audio_device(&"ab".repeat(32), "mic", now).await.expect("device");
    let segment = writer.open_audio_segment_key(now).await.expect("audio key").segment_id;
    let chunk = writer
        .try_insert_audio_chunk(AudioChunkWrite {
            id: AudioChunkId::from_raw(1),
            device_id: device,
            segment_id: segment,
            start_ts: now - 3 * MINUTE,
            end_ts: now - 3 * MINUTE + 5_000,
            media_path: format!("audio/{}/1.asm", segment.as_raw()),
            vad_speech_ms: 4_000,
            meeting_id: None,
            vad_spans: vec![(0, 4_000)],
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("chunk");
    let transcripts = writer
        .insert_transcript(ChunkTranscriptWrite {
            chunk,
            engine: "whisper",
            model_id: "whisper-small".to_owned(),
            segments: vec![TranscriptWrite {
                start_ts: now - 3 * MINUTE,
                end_ts: now - 3 * MINUTE + 4_000,
                text: "the orbit plan launch slips a week".to_owned(),
                avg_logprob: Some(-0.2),
                redaction_count: 0,
                speaker: None,
                speaker_confidence: None,
            }],
            speakers: Vec::new(),
        })
        .await
        .expect("transcript");
    writer.flush_and_checkpoint().await.expect("flush");
    Seed { old_frame: ids[0], recent_frame: ids[1], transcripts }
}

/// Item 1: create, ask (SSE in order), list, get, delete.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_streams_its_answer_and_is_listed_read_and_deleted() {
    let world = World::start("flow", Model::Echo, Duration::ZERO).await;
    let token = world.token("flow", "read,chat").await;
    let session = world.session(&token).await;
    let reply = world.ask(&token, session, "what is the orbit plan?").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.header("content-type"), Some("text/event-stream"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    let events = events(&reply);
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    let first_citation = names.iter().position(|name| *name == "citation").expect("citation");
    let last_token = names.iter().rposition(|name| *name == "token").expect("token");
    assert_eq!(names[0], "token", "{names:?}");
    assert!(last_token < first_citation, "tokens, then citations: {names:?}");
    assert_eq!(names.last(), Some(&"done"), "{names:?}");
    assert_eq!(names.iter().filter(|name| **name == "done").count(), 1);
    assert!(!names.contains(&"error"), "{names:?}");
    let done = &events.last().expect("done").1;
    assert_eq!(done["grounded"], true, "{done}");
    let cited: Vec<i64> = cited_frames(&events);
    assert!(cited.contains(&world.seed.recent_frame), "{cited:?}");
    println!("item 1: event order {names:?}");

    let list = call(&world.socket, "GET", "/v1/chat/sessions?limit=10", Some(&token), "").await;
    assert_eq!(list.status, 200);
    let listed = list.json();
    assert_eq!(listed["sessions"][0]["id"], session);
    assert_eq!(listed["sessions"][0]["title"], "what is the orbit plan?");
    assert_eq!(listed["sessions"][0]["messages"], 2);
    let path = format!("/v1/chat/sessions/{session}");
    let detail = call(&world.socket, "GET", &path, Some(&token), "").await.json();
    assert_eq!(detail["messages"][0]["role"], "user");
    assert_eq!(detail["messages"][1]["role"], "assistant");
    assert_eq!(detail["messages"][1]["text"], done["text"]);
    let deleted = call(&world.socket, "DELETE", &path, Some(&token), "").await;
    assert_eq!(deleted.status, 200, "{}", deleted.text());
    assert_eq!(call(&world.socket, "GET", &path, Some(&token), "").await.status, 404);
    let list = call(&world.socket, "GET", "/v1/chat/sessions", Some(&token), "").await.json();
    assert_eq!(list["sessions"], json!([]));
    world.finish().await;
}

/// Item 2: `read` alone is 403; transcripts only with `read_audio`; admin.
#[tokio::test(flavor = "multi_thread")]
async fn scopes_decide_who_may_chat_and_what_an_answer_may_cite() {
    let world = World::start("scopes", Model::Echo, Duration::ZERO).await;
    let read = world.token("read", "read").await;
    let routes = [
        ("POST", "/v1/chat/sessions".to_owned(), String::new()),
        ("GET", "/v1/chat/sessions".to_owned(), String::new()),
        ("DELETE", "/v1/chat/sessions".to_owned(), String::new()),
        ("GET", "/v1/chat/sessions/1".to_owned(), String::new()),
        ("DELETE", "/v1/chat/sessions/1".to_owned(), String::new()),
        ("POST", "/v1/chat/sessions/1/messages".to_owned(), json!({"question": "q"}).to_string()),
    ];
    for (method, path, body) in &routes {
        let reply = call(&world.socket, method, path, Some(&read), body).await;
        assert_eq!(reply.status, 403, "{method} {path}: {}", reply.text());
        assert_eq!(reply.json()["code"], "AS-API-403");
    }

    // Asked with each token, the echo model cites every block it was given.
    let mut seen = Vec::new();
    let mut transcript_ids = Vec::new();
    for (name, scope) in [
        ("chat", "chat"),
        ("read-chat", "read,chat"),
        ("audio-chat", "read_audio,chat"),
        ("all-chat", "read,read_audio,chat"),
    ] {
        let token = world.token(name, scope).await;
        let session = world.session(&token).await;
        let reply = world.ask(&token, session, "what is the orbit plan?").await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        let events = events(&reply);
        transcript_ids.extend(
            events
                .iter()
                .filter(|(name, data)| name == "citation" && data["kind"] == "transcript")
                .filter_map(|(_, data)| data["source_id"].as_i64()),
        );
        let kinds: Vec<String> = events
            .iter()
            .filter(|(name, _)| name == "citation")
            .map(|(_, data)| data["kind"].as_str().unwrap_or("").to_owned())
            .collect();
        seen.push((scope, kinds));
    }
    let admin_session = world.session(&world.admin).await;
    let reply = world.ask(&world.admin, admin_session, "what is the orbit plan?").await;
    assert_eq!(reply.status, 200);
    let admin_kinds: Vec<String> = events(&reply)
        .iter()
        .filter(|(name, _)| name == "citation")
        .map(|(_, data)| data["kind"].as_str().unwrap_or("").to_owned())
        .collect();
    seen.push(("admin", admin_kinds));
    assert!(
        transcript_ids.iter().all(|id| world.seed.transcripts.contains(id)),
        "{transcript_ids:?} are the seeded segments {:?}",
        world.seed.transcripts
    );
    for (scope, kinds) in &seen {
        println!("item 2: {scope:<22} citation kinds {kinds:?}");
        let audio = scope.contains("read_audio") || *scope == "admin";
        let screen = scope.contains("read,") || scope.starts_with("read,") || *scope == "admin";
        assert_eq!(kinds.iter().any(|kind| kind == "transcript"), audio, "{scope}: {kinds:?}");
        assert_eq!(kinds.iter().any(|kind| kind == "frame"), screen, "{scope}: {kinds:?}");
    }
    world.finish().await;
}

/// Item 3: 11th question in a minute, a second answer at once, 9 KB.
#[tokio::test(flavor = "multi_thread")]
async fn ten_questions_a_minute_one_answer_at_a_time_and_8_kb_bodies() {
    let world = World::start("limits", Model::Echo, Duration::ZERO).await;
    let token = world.token("limits", "read,chat").await;
    let session = world.session(&token).await;
    let path = format!("/v1/chat/sessions/{session}/messages");
    let body = json!({ "question": format!("orbit {}", "x".repeat(9 * 1_024)) }).to_string();
    let big = call(&world.socket, "POST", &path, Some(&token), &body).await;
    assert_eq!(big.status, 413, "{}", big.text());
    for n in 1..=10 {
        let reply = world.ask(&token, session, "what is the orbit plan?").await;
        assert_eq!(reply.status, 200, "question {n}: {}", reply.text());
    }
    let eleventh = world.ask(&token, session, "what is the orbit plan?").await;
    assert_eq!(eleventh.status, 429, "{}", eleventh.text());
    assert_eq!(eleventh.json()["code"], "AS-API-429");
    let other = world.token("limits-other", "read,chat").await;
    let other_session = world.session(&other).await;
    assert_eq!(world.ask(&other, other_session, "orbit plan?").await.status, 200);
    println!("item 3: 9 KB body -> 413; questions 1-10 -> 200; 11th -> 429; other token -> 200");
    world.finish().await;

    // A slow model: the first answer holds the token's slot.
    let world = World::start("slots", Model::Echo, Duration::from_millis(80)).await;
    let token = world.token("slots", "read,chat").await;
    let session = world.session(&token).await;
    let socket = world.socket.clone();
    let slow_token = token.clone();
    let slow = tokio::spawn(async move {
        let body = json!({ "question": "what is the orbit plan?" }).to_string();
        let path = format!("/v1/chat/sessions/{session}/messages");
        call(&socket, "POST", &path, Some(&slow_token), &body).await
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    let second = world.ask(&token, session, "and the orbit launch?").await;
    assert_eq!(second.status, 429, "{}", second.text());
    let first = slow.await.expect("first");
    assert_eq!(first.status, 200);
    assert_eq!(events(&first).last().map(|(name, _)| name.as_str()), Some("done"));
    let after = world.ask(&token, session, "and the orbit launch?").await;
    assert_eq!(after.status, 200, "the slot is free once the answer is done");
    println!("item 3: second concurrent ask -> 429 ({}); after done -> 200", second.text());
    world.finish().await;
}

/// Item 4: the question is in the database, encrypted, and not in the audit log.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_stored_encrypted_and_never_audited() {
    let world = World::start("canary", Model::Echo, Duration::ZERO).await;
    let token = world.token("canary", "read,chat").await;
    let session = world.session(&token).await;
    let canary = "QCANARY7319orbitxyz";
    let reply = world.ask(&token, session, &format!("{canary} what is the orbit plan?")).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    world.db.writer().flush_and_checkpoint().await.expect("checkpoint");
    let (messages, audit) = world.stored(canary).await;
    assert_eq!(messages, 1, "the question was stored (decrypted read)");
    assert_eq!(audit, 0, "no audit row holds the question");
    assert!(!world.files_contain(canary), "the question is in the raw file bytes");
    // The WAL before a checkpoint, too: ask again and look straight away.
    let second = "QCANARY8442orbitxyz";
    world.ask(&token, session, &format!("{second} orbit plan?")).await;
    assert_eq!(world.stored(second).await.0, 1);
    assert!(!world.files_contain(second));
    let rows = world.db.reader().audit_log().await.expect("audit");
    let asked: Vec<_> = rows.iter().filter(|row| row.action == "chat.ask").collect();
    assert_eq!(asked.len(), 2);
    for row in &asked {
        let target = row.target.as_deref().unwrap_or("");
        assert!(target.starts_with(&format!("session={session} hits=")), "{target}");
        assert!(target.ends_with(&format!("model=sha256:{DIGEST}")), "{target}");
        assert!(row.actor_token_id.is_some());
        println!("item 4: audit chat.ask target={target:?} result={}", row.result);
    }
    world.finish().await;
}

fn forget_script(seed: &Seed) -> String {
    format!(
        "ACANARY5521 the launch moved to friday [F{}], first drafted in spring [F{}].",
        seed.recent_frame, seed.old_frame
    )
}

/// Item 5: forget the last 15 minutes with "delete chats that cited it" off,
/// then on.
#[tokio::test(flavor = "multi_thread")]
async fn forget_last_15_unlinks_or_deletes_the_chats_that_cited_it() {
    for delete_cited in [false, true] {
        let name = if delete_cited { "forget-on" } else { "forget-off" };
        let world = World::start(name, Model::Script(forget_script), Duration::ZERO).await;
        let token = world.token(name, "read,chat").await;
        let control = world.token("forget-control", "control").await;
        let session = world.session(&token).await;
        let reply = world.ask(&token, session, "when is the orbit launch?").await;
        let frames = cited_frames(&events(&reply));
        let (recent, old) = (world.seed.recent_frame, world.seed.old_frame);
        assert_eq!(frames, [recent, old], "{}", reply.text());
        assert_eq!(world.stored("ACANARY5521").await.0, 1, "the answer was stored");

        let body = json!({ "last_minutes": 15, "delete_cited_chats": delete_cited }).to_string();
        let forgot = call(&world.socket, "POST", "/v1/forget", Some(&control), &body).await;
        assert_eq!(forgot.status, 200, "{}", forgot.text());
        let outcome = forgot.json();
        println!("item 5 ({name}): {outcome}");
        assert_eq!(outcome["frames_removed"], 1, "{outcome}");
        let frame = format!("/v1/frames/{recent}");
        assert_eq!(call(&world.socket, "GET", &frame, Some(&world.admin), "").await.status, 404);
        let older = format!("/v1/frames/{old}");
        assert_eq!(call(&world.socket, "GET", &older, Some(&world.admin), "").await.status, 200);

        let path = format!("/v1/chat/sessions/{session}");
        let detail = call(&world.socket, "GET", &path, Some(&token), "").await;
        if delete_cited {
            assert_eq!(outcome["chat_messages_deleted"], 2, "{outcome}");
            assert_eq!(detail.status, 404, "the emptied session is gone");
            assert_eq!(world.stored("ACANARY5521").await.0, 0);
            // The forget checkpoints before it returns; grep as it left them.
            assert!(!world.files_contain("ACANARY5521"));
        } else {
            assert_eq!(outcome["chat_messages_marked"], 1, "{outcome}");
            let detail = detail.json();
            let answer = &detail["messages"][1];
            assert!(answer["text"].as_str().expect("text").starts_with("ACANARY5521"));
            assert_eq!(answer["sources_forgotten"], true, "{detail}");
            let kept: Vec<i64> = answer["citations"]
                .as_array()
                .expect("citations")
                .iter()
                .filter_map(|citation| citation["source_id"].as_i64())
                .collect();
            assert_eq!(kept, [old], "only the forgotten citation is removed");
            assert_eq!(world.stored("ACANARY5521").await.0, 1);
        }
        world.finish().await;
    }
}

/// Item 6: chat off is 409 with the stable code; history stays readable.
#[tokio::test(flavor = "multi_thread")]
async fn chat_turned_off_is_409_with_a_stable_code() {
    let world = World::start("off", Model::Echo, Duration::ZERO).await;
    let token = world.token("off", "read,chat").await;
    let session = world.session(&token).await;
    // `PATCH /v1/settings` has no `llm` section yet (the model routes come
    // later); turn chat off the way a config-file change does.
    let mut settings = world.settings.get();
    settings.llm.enabled = false;
    world.settings.replace(settings).expect("settings");
    let calls = world.provider.calls();
    for reply in [
        call(&world.socket, "POST", "/v1/chat/sessions", Some(&token), "").await,
        world.ask(&token, session, "what is the orbit plan?").await,
    ] {
        assert_eq!(reply.status, 409, "{}", reply.text());
        let body = reply.json();
        assert_eq!(body["code"], "AS-API-409");
        assert_eq!(body["hint"], "enable_chat");
        println!("item 6: {body}");
    }
    assert_eq!(world.provider.calls(), calls, "the model was not asked");
    let list = call(&world.socket, "GET", "/v1/chat/sessions", Some(&token), "").await;
    assert_eq!(list.status, 200, "history is readable while chat is off");
    world.finish().await;
}

fn cited_frames(events: &[(String, Value)]) -> Vec<i64> {
    events
        .iter()
        .filter(|(name, data)| name == "citation" && data["kind"] == "frame")
        .filter_map(|(_, data)| data["source_id"].as_i64())
        .collect()
}

/// (event, data) pairs of an SSE body.
fn events(reply: &Reply) -> Vec<(String, Value)> {
    reply
        .text()
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            let mut event = String::new();
            let mut data = Value::Null;
            for line in block.lines() {
                if let Some(name) = line.strip_prefix("event: ") {
                    name.clone_into(&mut event);
                } else if let Some(json) = line.strip_prefix("data: ") {
                    data = serde_json::from_str(json).expect("data json");
                }
            }
            (event, data)
        })
        .collect()
}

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

async fn call(socket: &Path, method: &str, path: &str, token: Option<&str>, body: &str) -> Reply {
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    if let Some(token) = token {
        let _ = write!(request, "Authorization: Bearer {token}\r\n");
    }
    if !body.is_empty() || method != "GET" {
        request.push_str("Content-Type: application/json\r\n");
        let _ = write!(request, "Content-Length: {}\r\n", body.len());
    }
    request.push_str("Connection: close\r\n\r\n");
    request.push_str(body);
    let mut stream = UnixStream::connect(socket).await.expect("connect");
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
    while let Some(line_end) = raw.windows(2).position(|window| window == b"\r\n") {
        let size_text = String::from_utf8_lossy(&raw[..line_end]).into_owned();
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .expect("chunk size");
        raw = &raw[line_end + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
    out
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
            permissions: Permissions { screen_recording: true, accessibility: true },
            recovery: None,
        }));
    receiver
}
