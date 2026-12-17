//! `POST /v1/models/{id}/install` against a fixture host that flips a byte.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{create_token_local, serve, ApiConfig, ApiDeps};
use aftersight_core::{
    HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock,
};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};
use aftersight_models::{Manifest, ModelStore};
use aftersight_models_testkit::{
    sign_test_manifest, test_manifest_key, FileRoute, Route, TestHost,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c/ggml-test.bin";

#[tokio::test]
async fn a_tampered_install_fails_with_the_integrity_code_and_an_audit_row() {
    let root = std::path::PathBuf::from(format!("/tmp/as-mi-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let data = root.join("data");
    fs::create_dir_all(&data).expect("data");
    fs::create_dir_all(root.join("run")).expect("run");
    let master = MasterKey::generate().expect("rng");
    let db = open_db(&data, &master);
    let body = [0x6c, 0x6d, 0x67, 0x67].repeat(1024);
    let sha = hex(&Sha256::digest(&body));
    let json = serde_json::to_vec(&serde_json::json!({
        "schema": 1,
        "models": [{
            "id": "whisper-test", "kind": "stt", "version": "5359861c", "url": URL,
            "sha256": sha, "size_bytes": body.len(), "licence": "MIT",
            "min_ram_mb": 64, "notes": "test model"
        }]
    }))
    .expect("json");
    let manifest = Manifest::verify(&json, &sign_test_manifest(&json), &test_manifest_key())
        .expect("manifest");
    let host = TestHost::start().await;
    host.route(URL, Route::File(FileRoute { flip_at: Some(8), ..FileRoute::new(body) }));
    let store = Arc::new(
        ModelStore::with_transport(&data, manifest, Arc::new(SystemClock), host.transport())
            .expect("store")
            .with_disk_probe(Arc::new(|_: &Path| Ok(u64::MAX))),
    );
    let (_tx, health) = health_channel();
    let mut deps = ApiDeps::local(
        db.reader().clone(),
        db.writer().clone(),
        derive_key(&master, KeyClass::TokenHmac, b"").expect("key"),
        Arc::new(SystemClock),
        health,
    );
    deps.models = Some(Arc::new(crate::model_api::StoreCatalog::new(
        store,
        db.reader().clone(),
        db.writer().clone(),
        Arc::new(SystemClock),
    )));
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
    let socket = running.socket_path().expect("socket");
    let token = create_token_local(socket, "model-admin", "admin").await.expect("token");
    let frames = install_frames(socket, &token, "/v1/models/whisper-test/install").await;
    let failed = frames
        .iter()
        .find(|frame| frame["phase"] == "failed" && !frame["code"].is_null())
        .expect("a failed frame");
    assert_eq!(failed["code"], "AS-MODEL-003");
    let mut rows = Vec::new();
    for _ in 0..25 {
        rows = db.reader().audit_log().await.expect("audit");
        if rows.iter().any(|row| row.action == "models.install" && row.result == "AS-MODEL-003") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        rows.iter().any(|row| row.action == "models.install" && row.result == "AS-MODEL-003"),
        "expected an integrity audit row, saw {}",
        rows.iter()
            .map(|row| format!("{} {}", row.action, row.result))
            .collect::<Vec<_>>()
            .join(", ")
    );
    running.shutdown().await.expect("shutdown");
    drop(db);
    let _ = fs::remove_dir_all(&root);
}

fn open_db(data: &Path, master: &MasterKey) -> CaptureDb {
    CaptureDb::open(
        data,
        &derive_key(master, KeyClass::Db, b"").expect("key"),
        WriterSecrets {
            media_root: derive_key(master, KeyClass::MediaRoot, b"").expect("key"),
            audio_root: derive_key(master, KeyClass::AudioRoot, b"").expect("key"),
            audit_key: derive_key(master, KeyClass::Audit, b"").expect("key"),
        },
        Arc::new(NopMediaCleanup),
        "0.1.0-install",
        &SystemClock,
        Arc::new(Metrics::new()),
        DEFAULT_READER_COUNT,
    )
    .expect("db")
}

fn health_channel(
) -> (tokio::sync::watch::Sender<HealthReport>, tokio::sync::watch::Receiver<HealthReport>) {
    tokio::sync::watch::channel(HealthReport::from_observation(HealthObservation {
        state: HealthState::Running,
        reasons: Vec::new(),
        last_frame_persisted_at: Some(1),
        last_trigger_at: None,
        progress_stale: false,
        metrics: Metrics::new().snapshot(),
        disk_free_bytes: Some(u64::MAX / 2),
        db_ok: true,
        permissions: Permissions { screen_recording: true, accessibility: true },
        recovery: None,
    }))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
        out
    })
}

async fn install_frames(socket: &Path, token: &str, path: &str) -> Vec<serde_json::Value> {
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
    );
    let mut stream = UnixStream::connect(socket).await.expect("uds");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    let mut frames = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let mut chunk = [0_u8; 8192];
        let read = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .expect("install timed out")
            .expect("read");
        assert!(read > 0, "the install socket closed before a failed frame");
        raw.extend_from_slice(&chunk[..read]);
        if frames.is_empty() {
            let Some(split) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
            assert!(head.starts_with("http/1.1 101"), "{head}");
            raw.drain(..split + 4);
        }
        while let Some((payload, used)) = take_text_frame(&raw) {
            raw.drain(..used);
            let event: serde_json::Value = serde_json::from_slice(&payload).expect("event");
            let failed = event["phase"] == "failed" && !event["code"].is_null();
            frames.push(event);
            if failed {
                tokio::time::sleep(Duration::from_millis(200)).await;
                return frames;
            }
        }
    }
}

fn take_text_frame(frame: &[u8]) -> Option<(Vec<u8>, usize)> {
    let (&first, rest) = frame.split_first()?;
    if first != 0x81 {
        return None;
    }
    let (&second, rest) = rest.split_first()?;
    let (len, header) = match second & 0x7f {
        126 => {
            let bytes: [u8; 2] = rest.get(..2)?.try_into().ok()?;
            (usize::from(u16::from_be_bytes(bytes)), 4)
        }
        127 => return None,
        len => (usize::from(len), 2),
    };
    let payload = frame.get(header..header + len)?;
    Some((payload.to_vec(), header + len))
}
