//! Phase 0 routes against a temporary database.

use std::fs;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{create_token_local, serve, ApiConfig, ApiDeps, LiveEvent, SettingsHandle};
use aftersight_config::Settings;
use aftersight_core::{
    Clock, FrameId, HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock,
};
use aftersight_crypto::{derive_key, encrypt_to_file, KeyClass, MasterKey};
use aftersight_db::{
    CaptureDb, FrameWrite, NopMediaCleanup, TextSource, WriterSecrets, DEFAULT_READER_COUNT,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn routes_validate_tokens_settings_and_frames() {
    let root = std::path::PathBuf::from(format!("/tmp/as-rt-{}", std::process::id()));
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
    let now = SystemClock.now_ms();
    let image_id = seed_frames(&db, &root.join("media"), now).await;
    let (events, _hold) = tokio::sync::broadcast::channel(16);
    let mut deps = ApiDeps::local(
        db.reader().clone(),
        db.writer().clone(),
        token_key,
        Arc::new(SystemClock),
        health(),
    );
    deps.settings = SettingsHandle::persisted(Settings::default(), root.join("config"));
    deps.media_dir = root.join("media");
    deps.events = events.clone();
    let running = serve(
        ApiConfig {
            runtime_dir: root.join("run"),
            uds_enabled: true,
            tcp_enabled: true,
            tcp_port: 0,
        },
        deps,
    )
    .await
    .expect("serve");
    let socket = running.socket_path().expect("socket").to_path_buf();
    let port = running.tcp_port().expect("port");

    let admin = create_token_local(&socket, "agent", "admin").await.expect("peer token");
    assert!(admin.starts_with("as_admin_"));
    let listed = uds(
        &socket,
        &format!(
            "GET /v1/tokens HTTP/1.1\r\nAuthorization: Bearer {admin}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(listed.contains("\"name\":\"agent\""), "{listed}");
    assert!(!listed.contains(&admin), "{listed}");
    assert!(!listed.contains("hmac"), "{listed}");

    let tcp_anon = tcp(
        port,
        &format!(
            "POST /v1/tokens HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert!(tcp_anon.contains("401"), "{tcp_anon}");
    assert!(!tcp_anon.contains(&admin));

    let bad_limit = authed(&socket, &admin, "GET /v1/search?limit=0 HTTP/1.1").await;
    assert!(bad_limit.contains("400"), "{bad_limit}");
    assert!(bad_limit.contains("limit is out of range"), "{bad_limit}");
    let huge_limit = authed(&socket, &admin, "GET /v1/search?limit=10000 HTTP/1.1").await;
    assert!(huge_limit.contains("400"), "{huge_limit}");
    let backwards = authed(&socket, &admin, "GET /v1/timeline?from=20&to=10 HTTP/1.1").await;
    assert!(backwards.contains("from is after to"), "{backwards}");

    let found = authed(&socket, &admin, "GET /v1/search?q=alpha&limit=10 HTTP/1.1").await;
    assert!(found.contains("\"untrusted\":true"), "{found}");
    assert!(found.contains("alpha"), "{found}");
    let timeline = authed(&socket, &admin, "GET /v1/timeline?limit=10 HTTP/1.1").await;
    assert!(timeline.contains("\"untrusted\":true"), "{timeline}");
    let frame = authed(&socket, &admin, &format!("GET /v1/frames/{image_id} HTTP/1.1")).await;
    assert!(frame.contains("\"text\":\"alpha new\""), "{frame}");
    assert!(!frame.contains(".asm"), "{frame}");

    let image =
        authed_bytes(&socket, &admin, &format!("GET /v1/frames/{image_id}/image HTTP/1.1")).await;
    let image_text = String::from_utf8_lossy(&image);
    assert!(image_text.contains("image/jpeg"), "{image_text}");
    assert!(image_text.to_ascii_lowercase().contains("no-store"), "{image_text}");
    assert!(image_text.contains("jpeg-bytes-roundtrip"), "{image_text}");
    let escaped = authed(&socket, &admin, "GET /v1/frames/43/image HTTP/1.1").await;
    assert!(escaped.contains("404"), "{escaped}");
    assert!(!escaped.contains("outside"), "{escaped}");

    let apps = authed(&socket, &admin, "GET /v1/apps HTTP/1.1").await;
    assert!(apps.contains("com.example.notes"), "{apps}");

    let paused = post(&socket, &admin, "/v1/capture/pause", "{\"minutes\":5}").await;
    assert!(paused.contains("\"paused\":true"), "{paused}");
    let resumed = post(&socket, &admin, "/v1/capture/resume", "{}").await;
    assert!(resumed.contains("\"paused\":false"), "{resumed}");

    let read =
        post(&socket, &admin, "/v1/tokens", "{\"name\":\"reader\",\"scope\":\"read\"}").await;
    let read_token = json_string(&read, "token");
    let denied = post(&socket, &read_token, "/v1/capture/pause", "{}").await;
    assert!(denied.contains("403"), "{denied}");

    let current = Settings::default();
    let mut added = current.privacy.excluded_bundle_ids.clone();
    added.push("com.example.extra".to_owned());
    let add_body = serde_json::json!({ "privacy": { "excluded_bundle_ids": added } }).to_string();
    let stricter = patch(&socket, &admin, "/v1/settings", &add_body).await;
    assert!(stricter.contains("200"), "{stricter}");
    assert!(stricter.contains("com.example.extra"), "{stricter}");

    let mut removed = current.privacy.excluded_bundle_ids.clone();
    let dropped = removed.pop().expect("default exclusion");
    let drop_body =
        serde_json::json!({ "privacy": { "excluded_bundle_ids": removed } }).to_string();
    let blocked = patch(&socket, &admin, "/v1/settings", &drop_body).await;
    assert!(blocked.contains("409"), "{blocked}");
    assert!(blocked.contains("confirm_weaken"), "{blocked}");
    assert!(!blocked.contains(&dropped), "{blocked}");
    let confirm = serde_json::json!({
        "confirm_weaken": true,
        "privacy": { "excluded_bundle_ids": removed }
    })
    .to_string();
    let weakened = patch(&socket, &admin, "/v1/settings", &confirm).await;
    assert!(weakened.starts_with("HTTP/1.1 200") || weakened.contains(" 200 "), "{weakened}");
    let audit = db.reader().audit_log().await.expect("audit");
    assert!(audit.iter().any(|row| {
        row.action == "settings.weaken"
            && row.target.as_deref() == Some("privacy.excluded_bundle_ids")
    }));

    let query_token = authed(&socket, &admin, "GET /v1/health?token=QUERY-SECRET HTTP/1.1").await;
    assert!(query_token.contains("400"), "{query_token}");
    assert!(!query_token.contains("QUERY-SECRET"), "{query_token}");

    let events_query = authed(&socket, &admin, "GET /v1/events?token=QUERY-SECRET HTTP/1.1").await;
    assert!(events_query.contains("400"), "{events_query}");
    assert!(!events_query.contains("QUERY-SECRET"));

    let socket_events = events_upgrade(&socket, &admin).await;
    let events_text = String::from_utf8_lossy(&socket_events);
    assert!(events_text.contains("101"), "{events_text}");
    assert!(
        events_text.to_ascii_lowercase().contains("sec-websocket-protocol: aftersight"),
        "{events_text}"
    );
    assert!(!events_text.contains(&admin), "{events_text}");
    assert!(events_text.contains("\"kind\":\"state\""), "{events_text}");
    let _ = events.send(LiveEvent::Skipped { reason: "paused" });

    let forgotten = post(&socket, &admin, "/v1/forget", "{\"last_minutes\":0}").await;
    assert!(forgotten.contains("400"), "{forgotten}");
    let forgot = post(&socket, &admin, "/v1/forget", "{\"last_minutes\":5}").await;
    assert!(forgot.contains("\"frames_removed\":2"), "{forgot}");

    let id = json_string(&listed, "id");
    // The list payload has one id. Revoke that token and require auth again.
    let revoked = authed(&socket, &admin, &format!("DELETE /v1/tokens/{id} HTTP/1.1")).await;
    assert!(revoked.contains("\"revoked\":true"), "{revoked}");
    let after = authed(&socket, &admin, "GET /v1/health HTTP/1.1").await;
    assert!(after.contains("401"), "{after}");

    running.shutdown().await.expect("shutdown");
    drop(db);
    let _ = fs::remove_dir_all(&root);
}

async fn seed_frames(db: &CaptureDb, media: &std::path::Path, now: i64) -> i64 {
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let old_segment = db.writer().segment_for(now - 86_400_000 * 2).await.expect("old segment");
    let old = FrameWrite {
        id: None,
        ts: now - 86_400_000 * 2,
        segment_id: old_segment,
        monitor_id: 1,
        app_id: app,
        window_title: Some("inbox".to_owned()),
        url: None,
        media_path: None,
        phash: None,
        text_source: TextSource::Ax,
        redaction_count: 0,
        text: "alpha old".to_owned(),
    };
    db.writer().try_insert_frame(old).expect("queue").await.expect("reply").expect("insert");

    let segment = db.writer().segment_for(now).await.expect("segment");
    let opened = db.writer().open_segment_key(now).await.expect("key");
    let frame_id = FrameId::from_raw(42);
    let relative = format!("{}/{}.asm", segment.as_raw(), frame_id.as_raw());
    let path = media.join(&relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    encrypt_to_file(
        &opened.key,
        &opened.key_id,
        frame_id,
        Cursor::new(b"jpeg-bytes-roundtrip"),
        &path,
    )
    .expect("seal");
    let frame = FrameWrite {
        id: Some(frame_id),
        ts: now,
        segment_id: segment,
        monitor_id: 1,
        app_id: app,
        window_title: Some("note".to_owned()),
        url: None,
        media_path: Some(relative),
        phash: None,
        text_source: TextSource::Ax,
        redaction_count: 0,
        text: "alpha new".to_owned(),
    };
    db.writer().try_insert_frame(frame).expect("queue").await.expect("reply").expect("insert");
    let escaped = FrameWrite {
        id: Some(FrameId::from_raw(43)),
        ts: now,
        segment_id: segment,
        monitor_id: 1,
        app_id: app,
        window_title: None,
        url: None,
        media_path: Some("../outside.asm".to_owned()),
        phash: None,
        text_source: TextSource::None,
        redaction_count: 0,
        text: String::new(),
    };
    db.writer().try_insert_frame(escaped).expect("queue").await.expect("reply").expect("insert");
    db.writer().flush_and_checkpoint().await.expect("flush");
    42
}

fn health() -> tokio::sync::watch::Receiver<HealthReport> {
    let (_tx, rx) =
        tokio::sync::watch::channel(HealthReport::from_observation(HealthObservation {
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
        }));
    rx
}

async fn authed(path: &std::path::Path, token: &str, start: &str) -> String {
    let request = format!("{start}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n");
    uds(path, &request).await
}

async fn authed_bytes(path: &std::path::Path, token: &str, start: &str) -> Vec<u8> {
    let request = format!("{start}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n");
    uds_bytes(path, &request).await
}

async fn patch(path: &std::path::Path, token: &str, route: &str, body: &str) -> String {
    let request = format!(
        "PATCH {route} HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    uds(path, &request).await
}

async fn post(path: &std::path::Path, token: &str, route: &str, body: &str) -> String {
    let request = format!(
        "POST {route} HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    uds(path, &request).await
}

async fn uds(path: &std::path::Path, request: &str) -> String {
    String::from_utf8_lossy(&uds_bytes(path, request).await).into_owned()
}

async fn uds_bytes(path: &std::path::Path, request: &str) -> Vec<u8> {
    let mut stream = connect_ipc(path).await;
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf).await;
    buf
}

async fn tcp(port: u16, request: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.expect("tcp");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).into_owned()
}

async fn events_upgrade(path: &std::path::Path, token: &str) -> Vec<u8> {
    let request = format!(
        "GET /v1/events HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: aftersight, {token}\r\n\r\n"
    );
    let mut stream = connect_ipc(path).await;
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut buf = vec![0_u8; 2048];
    let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
        .await
        .expect("timed")
        .expect("read");
    buf.truncate(n);
    buf
}

fn json_string(response: &str, key: &str) -> String {
    let body = response.split("\r\n\r\n").nth(1).unwrap_or("");
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    if key == "id" {
        value["tokens"][0]["id"].to_string()
    } else {
        value[key].as_str().unwrap_or("").to_owned()
    }
}

/// Connects to the API endpoint `socket` through the platform transport: the
/// Unix socket on macOS and Linux, the named pipe derived from it on Windows.
async fn connect_ipc(socket: &std::path::Path) -> aftersight_platform::IpcStream {
    let dir = socket.parent().expect("runtime dir");
    let name = socket.file_name().and_then(|name| name.to_str()).expect("endpoint name");
    aftersight_platform::ipc(dir).connect(name).await.expect("connect")
}
