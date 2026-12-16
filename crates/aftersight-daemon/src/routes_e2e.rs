//! Route checks against mock capture and a real database.
//!
//! This does not call [`crate::run`]. That opens the login keychain.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{
    create_token_local, serve, ApiConfig, ApiDeps, CaptureControl, LiveEvent, PauseGate, Scope,
    SettingsHandle, ROUTES,
};
use aftersight_capture::{
    AxSnapshot, DbMediaSealer, DbWriterSink, MockOcr, MockScreen, MockSystem, MockText, Pipeline,
    PipelineConfig, PipelineEvent, PipelineParts, TextBlock, Trigger, TriggerKind,
};
use aftersight_config::Settings;
use aftersight_core::{
    FrameId, HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock,
};
use aftersight_crypto::{derive_key, encrypt_to_file, KeyClass, MasterKey};
use aftersight_db::{
    CaptureDb, FrameWrite, NopMediaCleanup, TextSource as StoredText, WriterSecrets,
    DEFAULT_READER_COUNT,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

const FRAME_COUNT: i64 = 1_000;
const BASE_TS: i64 = 1_700_000_000_000;
const IMAGE_ID: i64 = 9_001;
const SENTINEL: &str = "ZZCAPTURETEXT99";

struct Seed {
    ids: HashSet<i64>,
    mail_ids: HashSet<i64>,
    forgotten: HashSet<i64>,
    jpeg: Vec<u8>,
}

struct World {
    root: PathBuf,
    socket: PathBuf,
    admin: String,
    db: CaptureDb,
    pipeline: Pipeline,
    events: broadcast::Sender<LiveEvent>,
    health_tx: watch::Sender<HealthReport>,
    running: aftersight_api::RunningApi,
    forward: JoinHandle<()>,
    seed: Seed,
}

struct Walk {
    hits: Vec<Value>,
    pages: usize,
}

#[tokio::test]
async fn routes_against_mock_capture_and_a_real_database() {
    let world = World::start().await;
    check_catalog(&world).await;
    check_validation(&world).await;
    check_image(&world).await;
    check_tokens(&world).await;
    check_settings(&world).await;
    check_events(&world).await;
    check_governor(&world).await;
    check_index(&world).await;
    check_forget(&world).await;
    world.finish().await;
}

/// `GET /v1/ping` is the only route without a scope, audio reads need
/// `read_audio`, and chat routes need `chat`.
#[test]
fn every_route_declares_a_scope() {
    let mut open = 0_usize;
    assert!(!ROUTES.is_empty());
    for spec in ROUTES {
        match spec.scope {
            None => {
                assert_eq!(spec.path, "/v1/ping");
                open += 1;
            }
            Some(scope) => {
                // ADR 0026: what was said is read only with `read_audio`;
                // chat routes, and only they, need `chat` (Prompt 21).
                if spec.path.starts_with("/v1/chat/") || spec.path == "/v1/chat" {
                    assert_eq!(scope, Scope::Chat, "{}", spec.path);
                    continue;
                }
                let reads_audio = spec.method.as_str() == "GET"
                    && ["/v1/meetings", "/v1/transcripts", "/v1/audio/chunks"]
                        .iter()
                        .any(|prefix| spec.path.starts_with(prefix));
                if reads_audio {
                    assert_eq!(scope, Scope::ReadAudio, "{}", spec.path);
                } else {
                    assert!(
                        matches!(scope, Scope::Read | Scope::Control | Scope::Admin),
                        "{}",
                        spec.path
                    );
                }
            }
        }
    }
    assert_eq!(open, 1);
}

impl World {
    async fn start() -> Self {
        let root = PathBuf::from(format!("/tmp/as-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data")).expect("data");
        fs::create_dir_all(root.join("media")).expect("media");
        fs::create_dir_all(root.join("config")).expect("config");
        let master = MasterKey::generate().expect("rng");
        let db_key = derive_key(&master, KeyClass::Db, b"").expect("phase 0 key class");
        let token_key = derive_key(&master, KeyClass::TokenHmac, b"").expect("phase 0 key class");
        let secrets = WriterSecrets {
            media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class"),
            audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("phase 1 key class"),
            audit_key: derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class"),
        };
        let db = CaptureDb::open(
            &root.join("data"),
            &db_key,
            secrets,
            Arc::new(NopMediaCleanup),
            "0.1.0-test",
            &SystemClock,
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("open");
        drop(master);
        let seed = seed_frames(&db, &root.join("media")).await;
        let (events, _hold) = broadcast::channel(1_024);
        let (health_tx, health_rx) = health();
        let gate = Arc::new(PauseGate::new());
        let mut deps = ApiDeps::local(
            db.reader().clone(),
            db.writer().clone(),
            token_key,
            Arc::new(SystemClock),
            health_rx,
        );
        deps.control = Some(Arc::clone(&gate) as Arc<dyn CaptureControl>);
        deps.events = events.clone();
        deps.settings = SettingsHandle::persisted(Settings::default(), root.join("config"));
        deps.media_dir = root.join("media");
        let pipeline = start_pipeline(&db, &root.join("media"), &gate);
        let mut rx = pipeline.subscribe();
        let tx = events.clone();
        let forward = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let _ = tx.send(crate::local_api::live_event(event));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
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
        let admin = create_token_local(&socket, "agent", "admin").await.expect("peer token");
        assert!(admin.starts_with("as_admin_"));
        Self { root, socket, admin, db, pipeline, events, health_tx, running, forward, seed }
    }

    async fn finish(self) {
        self.running.shutdown().await.expect("shutdown");
        drop(self.health_tx);
        self.forward.abort();
        drop(self.pipeline);
        drop(self.db);
        let _ = fs::remove_dir_all(&self.root);
    }
}

async fn seed_frames(db: &CaptureDb, media: &Path) -> Seed {
    let notes = db.writer().upsert_app("com.example.notes", "Notes").await.expect("notes");
    let mail = db.writer().upsert_app("com.example.mail", "Mail").await.expect("mail");
    let segment = db.writer().segment_for(BASE_TS).await.expect("segment");
    let opened = db.writer().open_segment_key(BASE_TS).await.expect("key");
    let jpeg = fixture_jpeg();
    let relative = format!("{}/{IMAGE_ID}.asm", segment.as_raw());
    let path = media.join(&relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    encrypt_to_file(
        &opened.key,
        &opened.key_id,
        FrameId::from_raw(IMAGE_ID),
        jpeg.as_slice(),
        &path,
    )
    .expect("seal");
    let mut waiting = Vec::with_capacity(usize::try_from(FRAME_COUNT).unwrap_or(0));
    for index in 0..FRAME_COUNT {
        let image = index == 0;
        let frame = FrameWrite {
            id: image.then(|| FrameId::from_raw(IMAGE_ID)),
            ts: BASE_TS + index,
            segment_id: segment,
            monitor_id: 1,
            app_id: if index < 700 { notes } else { mail },
            window_title: Some(format!("{SENTINEL} {index}")),
            url: None,
            media_path: image.then(|| relative.clone()),
            phash: None,
            text_source: StoredText::Ax,
            redaction_count: 0,
            text: format!("alpha uniq{index:04}"),
        };
        waiting.push(db.writer().try_insert_frame(frame).expect("queue"));
    }
    let mut ids = HashSet::new();
    let mut mail_ids = HashSet::new();
    let mut forgotten = HashSet::new();
    for (index, rx) in waiting.into_iter().enumerate() {
        let id = rx.await.expect("reply").expect("insert").as_raw();
        assert!(ids.insert(id));
        if index >= 700 {
            assert!(mail_ids.insert(id));
        }
        if (700..750).contains(&index) {
            assert!(forgotten.insert(id));
        }
    }
    assert_eq!(ids.len(), 1_000);
    assert!(ids.contains(&IMAGE_ID));
    db.writer().flush_and_checkpoint().await.expect("flush");
    Seed { ids, mail_ids, forgotten, jpeg }
}

fn start_pipeline(db: &CaptureDb, media: &Path, gate: &Arc<PauseGate>) -> Pipeline {
    let snapshot = AxSnapshot {
        bundle_id: "com.example.capture".to_owned(),
        app_name: "Capture".to_owned(),
        window_title: Some(SENTINEL.to_owned()),
        url: Some("https://example.test/secret-path".to_owned()),
        text_nodes: vec![SENTINEL.to_owned()],
        contains_secure_field: false,
        is_private_window: false,
        truncated: false,
    };
    let mut config = PipelineConfig::from_settings(&Settings::default());
    config.min_interval_ms = 0;
    let system =
        Arc::new(crate::local_api::UserPause::new(Arc::new(MockSystem::new()), Arc::clone(gate)));
    Pipeline::start(PipelineParts {
        screen: Arc::new(MockScreen::new(1, 8, 8, 40)),
        text: Arc::new(MockText::new(snapshot)),
        ocr: Arc::new(MockOcr::new(Vec::<TextBlock>::new(), Duration::ZERO)),
        system,
        sink: Arc::new(DbWriterSink::new(db.writer().clone())),
        sealer: Arc::new(DbMediaSealer::new(db.writer().clone(), media)),
        config,
        metrics: Arc::new(Metrics::new()),
    })
}

fn fixture_jpeg() -> Vec<u8> {
    let pixels = [180_u8; 16];
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 70)
        .encode(&pixels, 2, 2, jpeg_encoder::ColorType::Rgba)
        .expect("jpeg");
    assert!(jpeg.starts_with(&[0xFF, 0xD8]), "fixture is a JPEG");
    assert!(jpeg.ends_with(&[0xFF, 0xD9]), "fixture is a JPEG");
    jpeg
}

fn health() -> (watch::Sender<HealthReport>, watch::Receiver<HealthReport>) {
    watch::channel(HealthReport::from_observation(HealthObservation {
        state: HealthState::Running,
        reasons: Vec::new(),
        last_frame_persisted_at: Some(1),
        last_trigger_at: Some(1),
        progress_stale: false,
        metrics: Metrics::new().snapshot(),
        disk_free_bytes: Some(1),
        db_ok: true,
        permissions: Permissions { screen_recording: true, accessibility: true },
        recovery: None,
    }))
}

async fn check_catalog(world: &World) {
    let search = walk(&world.socket, &world.admin, "/v1/search?q=alpha&limit=200").await;
    assert_eq!(search.pages, 5, "1000 frames take five pages of 200");
    assert_eq!(search.hits.len(), 1_000);
    assert_eq!(id_set(&search.hits), world.seed.ids);
    assert!(search.hits.iter().all(|hit| hit["snippet"].as_str().unwrap_or("").contains("alpha")));
    let notes = search.hits.iter().filter(|hit| hit["app"] == "Notes").count();
    let mail = search.hits.iter().filter(|hit| hit["app"] == "Mail").count();
    assert_eq!(notes, 700);
    assert_eq!(mail, 300);

    let timeline = walk(&world.socket, &world.admin, "/v1/timeline?limit=200").await;
    assert_eq!(timeline.pages, 5);
    assert_eq!(timeline.hits.len(), 1_000);
    assert_eq!(id_set(&timeline.hits), world.seed.ids);
    let mut previous = i64::MAX;
    for hit in &timeline.hits {
        let ts = hit["ts"].as_i64().expect("ts");
        assert!(ts < previous);
        previous = ts;
    }
    assert_eq!(timeline.hits.first().and_then(|hit| hit["ts"].as_i64()), Some(BASE_TS + 999));
    assert_eq!(timeline.hits.last().and_then(|hit| hit["ts"].as_i64()), Some(BASE_TS));

    let mail_hits =
        walk(&world.socket, &world.admin, "/v1/search?q=alpha&app=com.example.mail&limit=200")
            .await;
    assert_eq!(mail_hits.pages, 2);
    assert_eq!(id_set(&mail_hits.hits), world.seed.mail_ids);

    let frame = json_of(
        &authed(&world.socket, &world.admin, &format!("GET /v1/frames/{IMAGE_ID} HTTP/1.1")).await,
    );
    assert_eq!(frame["untrusted"], true);
    assert_eq!(frame["frame"]["text"], "alpha uniq0000");
    assert_eq!(frame["frame"]["id"], IMAGE_ID);
    assert!(frame["frame"]["window_title"].as_str().unwrap_or("").contains(SENTINEL));
    assert!(frame.get("media_path").is_none());
    assert!(frame["frame"].get("media_path").is_none());

    let apps = json_of(&authed(&world.socket, &world.admin, "GET /v1/apps HTTP/1.1").await);
    assert_eq!(apps["untrusted"], true);
    let rows = apps["apps"].as_array().expect("apps");
    assert_eq!(rows.len(), 2);
    assert_eq!(frames_for(rows, "com.example.notes"), 700);
    assert_eq!(frames_for(rows, "com.example.mail"), 300);
}

async fn check_validation(world: &World) {
    expect_400(
        &world.socket,
        &world.admin,
        "GET /v1/search?limit=0 HTTP/1.1",
        "limit is out of range",
    )
    .await;
    expect_400(
        &world.socket,
        &world.admin,
        "GET /v1/search?limit=10000 HTTP/1.1",
        "limit is out of range",
    )
    .await;
    expect_400(
        &world.socket,
        &world.admin,
        "GET /v1/timeline?from=20&to=10 HTTP/1.1",
        "from is after to",
    )
    .await;
    for path in ["/v1/frames/0", "/v1/frames/abc", "/v1/frames/00", "/v1/frames/-1"] {
        expect_400(
            &world.socket,
            &world.admin,
            &format!("GET {path} HTTP/1.1"),
            "the id is invalid",
        )
        .await;
    }
    let raw = exchange(
        &world.socket,
        b"GET /v1/search?q=%FF HTTP/1.1\r\nAuthorization: Bearer ",
        world.admin.as_bytes(),
        b"\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(!raw.contains(&0xFF), "non-utf8 query bytes were echoed");
    let (headers, body) = split_http(&raw);
    assert_eq!(status_of(&headers), 400);
    let value: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(value["code"], "AS-API-400");
    assert_eq!(value["message"], "the request is invalid");
}

async fn check_image(world: &World) {
    let raw =
        authed(&world.socket, &world.admin, &format!("GET /v1/frames/{IMAGE_ID}/image HTTP/1.1"))
            .await;
    let (headers, body) = split_http(&raw);
    let headers_lower = headers.to_ascii_lowercase();
    assert_eq!(status_of(&headers), 200);
    assert!(headers_lower.contains("content-type: image/jpeg"));
    assert!(headers_lower.contains("cache-control: no-store"));
    assert_eq!(body, world.seed.jpeg);
    let audit = world.db.reader().audit_log().await.expect("audit");
    assert!(audit.iter().any(|row| {
        row.action == "frames.image" && row.result == "ok" && row.target.as_deref() == Some("9001")
    }));
}

async fn check_tokens(world: &World) {
    let created = json_of(
        &post(
            &world.socket,
            &world.admin,
            "/v1/tokens",
            "{\"name\":\"lifecycle\",\"scope\":\"read\"}",
        )
        .await,
    );
    let bearer = created["token"].as_str().expect("shown once").to_owned();
    let id = created["id"].as_i64().expect("id");
    assert!(bearer.starts_with("as_read_"));
    let listed = authed(&world.socket, &world.admin, "GET /v1/tokens HTTP/1.1").await;
    let listed_text = String::from_utf8_lossy(&listed);
    assert!(listed_text.contains("\"name\":\"lifecycle\""));
    assert!(!listed_text.contains(&bearer), "list returned the bearer");
    assert!(!listed_text.contains("hmac"), "list returned a hash");
    let revoked = json_of(
        &authed(&world.socket, &world.admin, &format!("DELETE /v1/tokens/{id} HTTP/1.1")).await,
    );
    assert_eq!(revoked["revoked"], true);
    let after = authed(&world.socket, &bearer, "GET /v1/health HTTP/1.1").await;
    let (headers, body) = split_http(&after);
    assert_eq!(status_of(&headers), 401);
    let value: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(value["code"], "AS-API-401");
    assert!(!String::from_utf8_lossy(&body).contains(&bearer));
}

async fn check_settings(world: &World) {
    let current = Settings::default();
    let mut added = current.privacy.excluded_bundle_ids.clone();
    added.push("com.example.extra".to_owned());
    let add_body = json!({ "privacy": { "excluded_bundle_ids": added } }).to_string();
    let stricter = json_of(&patch(&world.socket, &world.admin, "/v1/settings", &add_body).await);
    let bundles = stricter["privacy"]["excluded_bundle_ids"].as_array().expect("bundles");
    assert!(bundles.iter().any(|id| id == "com.example.extra"));

    let mut removed = current.privacy.excluded_bundle_ids.clone();
    let dropped = removed.pop().expect("default exclusion");
    let drop_body = json!({ "privacy": { "excluded_bundle_ids": removed } }).to_string();
    let blocked = patch(&world.socket, &world.admin, "/v1/settings", &drop_body).await;
    let (headers, body) = split_http(&blocked);
    assert_eq!(status_of(&headers), 409);
    let value: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(value["code"], "AS-API-409");
    assert!(value["message"].as_str().unwrap_or("").contains("confirm_weaken"));
    assert!(!String::from_utf8_lossy(&body).contains(&dropped));

    let confirm = json!({
        "confirm_weaken": true,
        "privacy": { "excluded_bundle_ids": removed }
    })
    .to_string();
    let weakened = json_of(&patch(&world.socket, &world.admin, "/v1/settings", &confirm).await);
    assert!(weakened["privacy"]["excluded_bundle_ids"]
        .as_array()
        .expect("bundles")
        .iter()
        .all(|id| id != dropped.as_str()));
    let audit = world.db.reader().audit_log().await.expect("audit");
    assert!(audit.iter().any(|row| {
        row.action == "settings.weaken"
            && row.target.as_deref() == Some("privacy.excluded_bundle_ids")
    }));
}

async fn check_events(world: &World) {
    let query = exchange(
        &world.socket,
        b"GET /v1/events?token=QUERY-SECRET HTTP/1.1\r\nConnection: close\r\n\r\n",
        b"",
        b"",
    )
    .await;
    let query_text = String::from_utf8_lossy(&query);
    assert!(query_text.starts_with("HTTP/1.1 400"), "{query_text}");
    assert!(!query_text.contains("QUERY-SECRET"));
    let value: Value = serde_json::from_slice(&split_http(&query).1).expect("json");
    assert_eq!(value["code"], "AS-API-400");

    let (mut stream, mut pending, handshake) = open_events(&world.socket, &world.admin).await;
    assert!(handshake.to_ascii_lowercase().contains("sec-websocket-protocol: aftersight"));
    assert!(!handshake.contains(&world.admin), "handshake echoed the bearer");
    let mut messages = Vec::new();
    push_frames(&mut pending, &mut messages);
    assert!(messages.iter().any(|message| message.contains("\"kind\":\"state\"")));

    for index in 0..500 {
        let _ = world.events.send(LiveEvent::Persisted { monitor_id: 1, ts: index });
    }
    let mut capture = world.pipeline.subscribe();
    world.pipeline.push(Trigger::one(TriggerKind::Manual, 50_000, 1));
    tokio::time::timeout(Duration::from_secs(10), world.pipeline.settled())
        .await
        .expect("pipeline settle");
    let outcome = tokio::time::timeout(Duration::from_secs(2), capture.recv())
        .await
        .expect("capture timed out");
    assert!(
        matches!(outcome, Ok(PipelineEvent::FramePersisted { ts: 50_000, .. })),
        "mock capture did not persist"
    );
    read_events(&mut stream, &mut pending, &mut messages).await;
    assert!(messages.len() >= 500, "saw {} events", messages.len());
    assert!(
        messages.iter().any(|message| message.contains("\"ts\":50000")),
        "the mock capture event was not on the socket"
    );
    for message in &messages {
        assert_event_has_no_capture(message);
    }
}

/// Prompt P1-14: the governor's state is in `/v1/health` and on the
/// websocket, as a `governor` event when a decision changes, not per sample.
async fn check_governor(world: &World) {
    use aftersight_governor::{
        FixedInputs, Governor, GovernorConfig, GovernorSources, PowerSnapshot,
    };

    let health = json_of(&authed(&world.socket, &world.admin, "GET /v1/health HTTP/1.1").await);
    assert!(health["governor"].is_null(), "no governor section before it runs");

    let inputs = Arc::new(FixedInputs::new());
    inputs.set_power(PowerSnapshot::battery(12));
    let governor = Governor::new(
        GovernorConfig::default(),
        GovernorSources::fixed(&inputs),
        Arc::new(Metrics::new()),
    );
    governor.poll_now();
    let (mut stream, mut pending, _) = open_events(&world.socket, &world.admin).await;
    let mut messages = Vec::new();
    push_frames(&mut pending, &mut messages);
    world.health_tx.send_modify(|report| report.governor = Some(governor.state()));
    // A sample-only change (CPU, capture p95) is not announced again.
    world.health_tx.send_modify(|report| {
        if let Some(state) = report.governor.as_mut() {
            state.process_cpu_percent = Some(42);
            state.capture_p95_ms = Some(250);
        }
    });
    read_events(&mut stream, &mut pending, &mut messages).await;
    let announced: Vec<Value> = messages
        .iter()
        .map(|message| serde_json::from_str::<Value>(message).expect("event json"))
        .filter(|event| event["kind"] == "governor")
        .collect();
    assert_eq!(announced.len(), 1, "{messages:?}");
    let event = &announced[0]["governor"];
    assert_eq!(event["power"], "battery");
    assert_eq!(event["battery_percent"], 12);
    assert_eq!(event["stt"], "meetings_only");
    assert_eq!(event["embed"], false);
    assert_eq!(event["reasons"], json!(["battery_low"]));
    for message in &messages {
        assert_event_has_no_capture(message);
    }

    let health = json_of(&authed(&world.socket, &world.admin, "GET /v1/health HTTP/1.1").await);
    let section = &health["governor"];
    assert_eq!(section["power"], "battery");
    assert_eq!(section["process_cpu_percent"], 42);
    assert_eq!(section["capture_p95_ms"], 250);
    assert_eq!(section["max_ml_cores"], 2);
    assert_eq!(section.as_object().map(serde_json::Map::len), Some(15), "{section}");
    world.health_tx.send_modify(|report| report.governor = None);
}

/// Prompt 16: the index section of `/v1/health` (counts only) and the
/// rebuild route, which needs `control`.
async fn check_index(world: &World) {
    let health = json_of(&authed(&world.socket, &world.admin, "GET /v1/health HTTP/1.1").await);
    assert!(health["index"].is_null(), "no index section before it is reported");
    world.health_tx.send_modify(|report| {
        report.index = Some(aftersight_core::IndexHealth {
            indexed: 900,
            total: 1_000,
            capped: 100,
            max_vectors: 1_000,
            model: Some("multilingual-e5-small".to_owned()),
            running: true,
            ..aftersight_core::IndexHealth::default()
        });
    });
    let health = json_of(&authed(&world.socket, &world.admin, "GET /v1/health HTTP/1.1").await);
    let section = &health["index"];
    assert_eq!(section["indexed"], 900);
    assert_eq!(section["capped"], 100);
    assert_eq!(section["model"], "multilingual-e5-small");
    assert_eq!(section.as_object().map(serde_json::Map::len), Some(15), "{section}");
    assert_eq!(
        (section["lag_ms"].clone(), section["paused"].clone()),
        (serde_json::Value::Null, false.into())
    );
    world.health_tx.send_modify(|report| report.index = None);

    let reader = create_token_local(&world.socket, "index-reader", "read").await.expect("token");
    let refused = post(&world.socket, &reader, "/v1/index/rebuild", "{}").await;
    assert_eq!(status_of(&split_http(&refused).0), 403);
    let rebuilt = json_of(&post(&world.socket, &world.admin, "/v1/index/rebuild", "{}").await);
    assert_eq!(rebuilt, json!({ "chunks_removed": 0, "rebuilding": false }));
    let audited: Vec<String> = world
        .db
        .reader()
        .read(|conn| {
            let mut statement = conn
                .prepare("SELECT result FROM audit_log WHERE action = 'index.rebuild' ORDER BY id")
                .map_err(|_| aftersight_db::DbError::Operation)?;
            let rows = statement
                .query_map([], |row| row.get(0))
                .and_then(Iterator::collect)
                .map_err(|_| aftersight_db::DbError::Operation);
            rows
        })
        .await
        .expect("audit");
    assert_eq!(audited.len(), 2, "the refused call and the rebuild are both audited: {audited:?}");
    assert_ne!(audited[0], audited[1]);
}

async fn check_forget(world: &World) {
    let body = json!({ "from": BASE_TS + 700, "to": BASE_TS + 749 }).to_string();
    let forgotten = json_of(&post(&world.socket, &world.admin, "/v1/forget", &body).await);
    assert_eq!(forgotten["frames_removed"], 50);
    let search = walk(&world.socket, &world.admin, "/v1/search?q=alpha&limit=200").await;
    assert_eq!(search.hits.len(), 950);
    let left = id_set(&search.hits);
    assert!(world.seed.forgotten.is_disjoint(&left));
    assert_eq!(left.len(), 950);
    let gone = walk(&world.socket, &world.admin, "/v1/search?q=uniq0700&limit=200").await;
    assert_eq!(gone.hits.len(), 0);
    let kept = walk(&world.socket, &world.admin, "/v1/search?q=uniq0800&limit=200").await;
    assert_eq!(kept.hits.len(), 1);
}

fn assert_event_has_no_capture(message: &str) {
    let value: Value = serde_json::from_str(message).expect("event json");
    let object = value.as_object().expect("object");
    for key in ["window_title", "snippet", "url", "text", "title", "bundle_id"] {
        assert!(!object.contains_key(key), "{message}");
    }
    assert!(!message.contains(SENTINEL), "{message}");
    assert!(!message.contains("example.test"), "{message}");
    assert!(!message.contains("secret-path"), "{message}");
}

async fn walk(socket: &Path, token: &str, path: &str) -> Walk {
    let mut cursor: Option<String> = None;
    let mut hits = Vec::new();
    let mut pages = 0_usize;
    for _ in 0..30 {
        let route = match &cursor {
            None => path.to_owned(),
            Some(value) => format!("{path}&cursor={value}"),
        };
        let page = json_of(&authed(socket, token, &format!("GET {route} HTTP/1.1")).await);
        pages += 1;
        assert_eq!(page["untrusted"], true);
        let batch = page["hits"].as_array().cloned().unwrap_or_default();
        if batch.is_empty() {
            assert!(page["next"].is_null());
            break;
        }
        hits.extend(batch);
        match page["next"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    assert!(pages < 30, "pagination did not end");
    Walk { hits, pages }
}

fn id_set(hits: &[Value]) -> HashSet<i64> {
    hits.iter().map(|hit| hit["frame_id"].as_i64().expect("frame_id")).collect()
}

fn frames_for(rows: &[Value], bundle: &str) -> i64 {
    rows.iter()
        .find(|row| row["bundle_id"] == bundle)
        .and_then(|row| row["frames"].as_i64())
        .unwrap_or(0)
}

async fn expect_400(socket: &Path, token: &str, start: &str, message: &str) {
    let raw = authed(socket, token, start).await;
    let (headers, body) = split_http(&raw);
    assert_eq!(status_of(&headers), 400, "{headers}");
    let value: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(value["code"], "AS-API-400");
    assert_eq!(value["message"], message);
}

fn json_of(raw: &[u8]) -> Value {
    let (headers, body) = split_http(raw);
    assert_eq!(status_of(&headers), 200, "{headers}");
    serde_json::from_slice(&body).expect("json")
}

fn status_of(headers: &str) -> u16 {
    headers.split_whitespace().nth(1).unwrap_or("0").parse().unwrap_or(0)
}

fn split_http(bytes: &[u8]) -> (String, Vec<u8>) {
    let split = bytes.windows(4).position(|window| window == b"\r\n\r\n").expect("headers");
    let headers = String::from_utf8_lossy(&bytes[..split]).into_owned();
    let rest = &bytes[split + 4..];
    let body = if headers.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunks(rest)
    } else if let Some(len) = content_length(&headers) {
        rest[..len.min(rest.len())].to_vec()
    } else {
        rest.to_vec()
    };
    (headers, body)
}

fn content_length(headers: &str) -> Option<usize> {
    headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("content-length") {
            value.trim().parse().ok()
        } else {
            None
        }
    })
}

fn decode_chunks(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") {
        let line = std::str::from_utf8(&rest[..line_end]).unwrap_or("0");
        let size =
            usize::from_str_radix(line.split(';').next().unwrap_or(line).trim(), 16).unwrap_or(0);
        rest = &rest[line_end + 2..];
        if size == 0 || rest.len() < size + 2 {
            break;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
    out
}

async fn authed(path: &Path, token: &str, start: &str) -> Vec<u8> {
    let head = format!("{start}\r\nAuthorization: Bearer ");
    exchange(path, head.as_bytes(), token.as_bytes(), b"\r\nConnection: close\r\n\r\n").await
}

async fn post(path: &Path, token: &str, route: &str, body: &str) -> Vec<u8> {
    let head = format!(
        "POST {route} HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    exchange(path, head.as_bytes(), body.as_bytes(), b"").await
}

async fn patch(path: &Path, token: &str, route: &str, body: &str) -> Vec<u8> {
    let head = format!(
        "PATCH {route} HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    exchange(path, head.as_bytes(), body.as_bytes(), b"").await
}

async fn exchange(path: &Path, head: &[u8], mid: &[u8], tail: &[u8]) -> Vec<u8> {
    let mut request = Vec::with_capacity(head.len() + mid.len() + tail.len());
    request.extend_from_slice(head);
    request.extend_from_slice(mid);
    request.extend_from_slice(tail);
    let mut attempt = 0_u8;
    loop {
        let bytes = once(path, &request).await;
        if is_429(&bytes) && attempt < 3 {
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(1_100)).await;
            continue;
        }
        return bytes;
    }
}

fn is_429(bytes: &[u8]) -> bool {
    let end = bytes.iter().position(|byte| *byte == b'\n').unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).split_whitespace().nth(1) == Some("429")
}

async fn once(path: &Path, request: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(path).await.expect("uds");
    stream.write_all(request).await.expect("write");
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf).await;
    buf
}

async fn open_events(path: &Path, token: &str) -> (UnixStream, Vec<u8>, String) {
    let request = format!(
        "GET /v1/events HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: aftersight, {token}\r\n\r\n"
    );
    let mut stream = UnixStream::connect(path).await.expect("uds");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !buf.windows(4).any(|window| window == b"\r\n\r\n") {
        read_some(&mut stream, &mut buf, deadline).await;
    }
    let split = buf.windows(4).position(|window| window == b"\r\n\r\n").expect("split");
    let handshake = String::from_utf8_lossy(&buf[..split]).into_owned();
    assert!(handshake.starts_with("HTTP/1.1 101"), "{handshake}");
    let pending = buf.split_off(split + 4);
    (stream, pending, handshake)
}

async fn read_events(stream: &mut UnixStream, pending: &mut Vec<u8>, messages: &mut Vec<String>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        let _ = tokio::time::timeout(Duration::from_millis(200), read_some_until(stream, pending))
            .await;
        push_frames(pending, messages);
        let saw_capture = messages.iter().any(|message| message.contains("\"ts\":50000"));
        if messages.len() >= 500 && saw_capture {
            let _ =
                tokio::time::timeout(Duration::from_millis(300), read_some_until(stream, pending))
                    .await;
            push_frames(pending, messages);
            return;
        }
    }
}

async fn read_some(stream: &mut UnixStream, buf: &mut Vec<u8>, deadline: tokio::time::Instant) {
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    let mut tmp = [0_u8; 8_192];
    if let Ok(Ok(n)) = tokio::time::timeout(left, stream.read(&mut tmp)).await {
        if n > 0 {
            buf.extend_from_slice(&tmp[..n]);
        }
    }
}

async fn read_some_until(stream: &mut UnixStream, buf: &mut Vec<u8>) {
    let mut tmp = [0_u8; 8_192];
    if let Ok(n) = stream.read(&mut tmp).await {
        if n > 0 {
            buf.extend_from_slice(&tmp[..n]);
        }
    }
}

fn push_frames(buf: &mut Vec<u8>, out: &mut Vec<String>) {
    while buf.len() >= 2 && buf[0] & 0x80 != 0 {
        let opcode = buf[0] & 0x0f;
        let masked = buf[1] & 0x80 != 0;
        let short = usize::from(buf[1] & 0x7f);
        let (len, header) = if short < 126 {
            (short, 2)
        } else if short == 126 && buf.len() >= 4 {
            (usize::from(u16::from_be_bytes([buf[2], buf[3]])), 4)
        } else {
            return;
        };
        let mask_len = usize::from(masked) * 4;
        let total = header + mask_len + len;
        if buf.len() < total {
            return;
        }
        let mut payload = buf[header + mask_len..total].to_vec();
        if masked {
            let mask = buf[header..header + 4].to_vec();
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        buf.drain(..total);
        if opcode == 0x1 {
            out.push(String::from_utf8(payload).unwrap_or_default());
        } else if opcode == 0x8 {
            return;
        }
    }
}
