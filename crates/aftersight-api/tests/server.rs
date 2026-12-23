//! The listeners, auth, and browser defenses against a temporary database.

use std::fs;
use std::sync::Arc;

use aftersight_api::{current_uid, issue_token, serve, ApiConfig, ApiDeps, Scope, SOCKET_NAME};
use aftersight_core::{
    HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock,
};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    verify_audit_chain, CaptureDb, NopMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;

#[tokio::test]
async fn listeners_enforce_auth_host_and_the_audit_chain() {
    let root = std::path::PathBuf::from(format!("/tmp/as-api-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("root");
    let data = root.join("data");
    let runtime = root.join("run");
    fs::create_dir_all(&data).expect("data");
    let master = MasterKey::generate().expect("rng");
    let db_key = derive_key(&master, KeyClass::Db, b"").expect("phase 0 key class");
    let secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class"),
        audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("phase 1 key class"),
        audit_key: derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class"),
    };
    let audit_key = derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class");
    let token_key = derive_key(&master, KeyClass::TokenHmac, b"").expect("phase 0 key class");
    let metrics = Arc::new(Metrics::new());
    let db = CaptureDb::open(
        &data,
        &db_key,
        secrets,
        Arc::new(NopMediaCleanup),
        "0.1.0-test",
        &SystemClock,
        metrics,
        DEFAULT_READER_COUNT,
    )
    .expect("open");
    let read = issue_token(db.writer(), &token_key, &SystemClock, "read", Scope::Read)
        .await
        .expect("read token");
    let (_health_tx, health_rx) = watch::channel(sample_health());
    let running = serve(
        ApiConfig {
            runtime_dir: runtime.clone(),
            uds_enabled: true,
            tcp_enabled: true,
            tcp_port: 0,
        },
        ApiDeps::local(
            db.reader().clone(),
            db.writer().clone(),
            derive_key(&master, KeyClass::TokenHmac, b"").expect("phase 0 key class"),
            Arc::new(SystemClock),
            health_rx,
        ),
    )
    .await
    .expect("serve");
    let socket = running.socket_path().expect("socket").to_path_buf();
    let port = running.tcp_port().expect("port");

    // Owner-only; the exact POSIX modes are pinned by the platform
    // conformance suite.
    let perms = aftersight_platform::secure_perms();
    let sock = perms.verify(&socket);
    let dir = perms.verify(&runtime);
    assert!(sock.owner_only && sock.owned_by_current_user, "{sock:?}");
    assert!(dir.owner_only && dir.owned_by_current_user, "{dir:?}");
    assert_eq!(socket.file_name().and_then(|name| name.to_str()), Some(SOCKET_NAME));

    let transport = aftersight_platform::ipc(socket.parent().expect("runtime dir"));
    let client = transport.connect(SOCKET_NAME).await.expect("connect");
    let server = transport.peer_identity(&client).expect("peer");
    assert!(server.is_current_user());
    assert_eq!(server.user, aftersight_platform::UserId::Uid(current_uid()));
    assert_eq!(server.pid, Some(std::process::id()), "the server is this test process");
    let stranger = aftersight_platform::PeerIdentity {
        user: aftersight_platform::UserId::Uid(current_uid().wrapping_add(1)),
        ..server
    };
    assert!(!stranger.is_current_user());
    drop(client);

    let mut bodies = Vec::new();
    let ping = uds(&socket, "GET /v1/ping HTTP/1.1\r\nConnection: close\r\n\r\n").await;
    assert!(ping.contains("{\"ok\":true}"), "{ping}");
    bodies.push(ping);

    let anonymous = uds(&socket, "GET /v1/health HTTP/1.1\r\nConnection: close\r\n\r\n").await;
    assert!(anonymous.contains("401"), "{anonymous}");
    assert!(anonymous.contains("AS-API-401"), "{anonymous}");
    bodies.push(anonymous);

    let health = uds(
        &socket,
        &format!(
            "GET /v1/health HTTP/1.1\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            read.bearer()
        ),
    )
    .await;
    assert!(health.contains("200"), "{health}");
    assert!(health.contains("\"healthy\":"), "{health}");
    bodies.push(health);

    let denied = uds(
        &socket,
        &format!(
            "POST /v1/capture/pause HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            read.bearer()
        ),
    )
    .await;
    assert!(denied.contains("403"), "{denied}");
    assert!(denied.contains("AS-API-403"), "{denied}");
    bodies.push(denied);

    let rows = db.reader().audit_log().await.expect("audit");
    assert!(rows.iter().any(|row| row.action == "capture.pause" && row.result == "denied"));
    assert!(verify_audit_chain(&rows, &audit_key).is_ok());

    let rebound = tcp(
        port,
        &format!("GET /v1/health HTTP/1.1\r\nHost: evil.com:{port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(rebound.contains("421"), "{rebound}");
    bodies.push(rebound);

    let allowed = tcp(
        port,
        &format!(
            "GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            read.bearer()
        ),
    )
    .await;
    assert!(allowed.contains("200"), "{allowed}");
    bodies.push(allowed);

    let origin = tcp(
        port,
        &format!(
            "GET /v1/health HTTP/1.1\r\nHost: localhost:{port}\r\nOrigin: https://evil.com\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            read.bearer()
        ),
    )
    .await;
    assert!(origin.contains("403"), "{origin}");
    assert!(!origin.to_ascii_lowercase().contains("access-control-"), "{origin}");
    bodies.push(origin);

    let form = tcp(
        port,
        &format!(
            "POST /v1/capture/pause HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert!(form.contains("415"), "{form}");
    bodies.push(form);

    let huge = tcp(
        port,
        &format!(
            "POST /v1/forget HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 66560\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(huge.contains("413"), "{huge}");
    bodies.push(huge);

    let mut limited = false;
    for _ in 0..50 {
        let ping = uds(&socket, "GET /v1/ping HTTP/1.1\r\nConnection: close\r\n\r\n").await;
        if ping.contains("429") {
            assert!(ping.contains("AS-API-429"), "{ping}");
            bodies.push(ping);
            limited = true;
            break;
        }
    }
    assert!(limited, "the burst of 40 was not enforced");

    for body in &bodies {
        let lower = body.to_ascii_lowercase();
        assert!(!body.contains("/Users/"), "{body}");
        assert!(!lower.contains("select"), "{body}");
        assert!(!lower.contains("panicked"), "{body}");
    }

    running.shutdown().await.expect("shutdown");
    drop(db);
    let _ = fs::remove_dir_all(&root);
}

fn sample_health() -> HealthReport {
    HealthReport::from_observation(HealthObservation {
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
    })
}

async fn uds(path: &std::path::Path, request: &str) -> String {
    let mut stream = connect_ipc(path).await;
    exchange(&mut stream, request).await
}

async fn tcp(port: u16, request: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.expect("tcp");
    exchange(&mut stream, request).await
}

async fn exchange(
    stream: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    request: &str,
) -> String {
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// Connects to the API endpoint `socket` through the platform transport: the
/// Unix socket on macOS and Linux, the named pipe derived from it on Windows.
async fn connect_ipc(socket: &std::path::Path) -> aftersight_platform::IpcStream {
    let dir = socket.parent().expect("runtime dir");
    let name = socket.file_name().and_then(|name| name.to_str()).expect("endpoint name");
    aftersight_platform::ipc(dir).connect(name).await.expect("connect")
}
