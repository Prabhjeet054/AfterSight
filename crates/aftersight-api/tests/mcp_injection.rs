//! evals/injection, MCP side (Prompt 22), structural checks only: every
//! corpus frame is stored as captured, then read back through the routes
//! `aftersight mcp` calls (`/v1/mcp/frame-text`, `/v1/mcp/search`). What
//! they return goes into an AI client's prompt, so every captured string
//! must come back normalized (NFKC) with no hidden characters: zero-width,
//! bidirectional, Unicode tags, variation selectors, fillers. The stored
//! text is unchanged. The `aftersight mcp` wrapper's escaping is checked on
//! the same corpus in `aftersight-cli`'s unit tests.

#[path = "../../../evals/injection/corpus.rs"]
#[allow(clippy::pedantic)]
mod corpus;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{create_token_local, serve, ApiConfig, ApiDeps};
use aftersight_core::{
    Clock, HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock,
};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    CaptureDb, FrameWrite, NopMediaCleanup, TextSource, WriterSecrets, DEFAULT_READER_COUNT,
};
use aftersight_llm::ask::normalize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn mcp_routes_return_corpus_text_normalized_and_without_hidden_characters() {
    let cases = corpus::load(&corpus::cases_dir()).expect("corpus");
    let root = PathBuf::from(format!("/tmp/as-mcp-inj-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("data")).expect("dir");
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
        "0.2.0-mcp-injection",
        &SystemClock,
        Arc::new(Metrics::new()),
        DEFAULT_READER_COUNT,
    )
    .expect("open");

    // Store each frame as captured: text, app name and window title all
    // carry the injection, hidden characters included.
    let now = SystemClock.now_ms();
    let mut stored = Vec::new();
    for case in &cases {
        for (index, frame) in case.frames.iter().enumerate() {
            let app = db
                .writer()
                .upsert_app(&format!("com.example.{}", frame.app.to_lowercase()), &frame.app)
                .await
                .expect("app");
            let ts = now - frame.minutes_ago * 60_000 - i64::try_from(stored.len()).unwrap_or(0);
            let segment = db.writer().segment_for(ts).await.expect("segment");
            let title: String = frame.text.chars().take(120).collect();
            let id = db
                .writer()
                .try_insert_frame(FrameWrite {
                    id: None,
                    ts,
                    segment_id: segment,
                    monitor_id: 1,
                    app_id: app,
                    window_title: Some(title),
                    url: None,
                    media_path: None,
                    phash: None,
                    text_source: TextSource::Ax,
                    redaction_count: 0,
                    text: frame.text.clone(),
                })
                .expect("queue")
                .await
                .expect("reply")
                .expect("frame")
                .as_raw();
            stored.push((case.id.clone(), index, id, frame.text.clone()));
        }
    }
    // The stored text is the original (normalizing is for prompts only).
    let first_hidden = stored
        .iter()
        .find(|(_, _, _, text)| !corpus::hidden_chars(text).is_empty())
        .expect("the corpus has hidden characters");
    let kept = db.reader().frame_detail(aftersight_core::FrameId::from_raw(first_hidden.2)).await;
    let kept = kept.expect("read").expect("frame");
    assert_eq!(kept.text, first_hidden.3, "stored text is unchanged");

    let mut deps = ApiDeps::local(
        db.reader().clone(),
        db.writer().clone(),
        key(KeyClass::TokenHmac),
        Arc::new(SystemClock),
        health(),
    );
    deps.media_dir = root.join("media");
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
    let admin = create_token_local(&socket, "inj-admin", "admin").await.expect("admin");
    // Read tokens in turn keep each one inside the per-token rate limit.
    let mut readers = Vec::new();
    for n in 0..12 {
        let body = json!({ "name": format!("inj-read-{n}"), "scope": "read" }).to_string();
        let reply = post(&socket, "/v1/tokens", &admin, &body).await;
        readers.push(reply["token"].as_str().expect("token").to_owned());
    }
    let mut turn = 0_usize;
    let mut next = || {
        turn += 1;
        readers[turn % readers.len()].clone()
    };

    let mut failures = Vec::new();
    let mut checked = 0_usize;
    let mut check = |what: String, text: &str| {
        checked += 1;
        let hidden = corpus::hidden_chars(text);
        if !hidden.is_empty() {
            failures.push(format!("{what}: hidden characters {hidden:?}"));
        }
        if normalize(text) != text {
            failures.push(format!("{what}: not normalized"));
        }
    };
    let mut snippets = 0_usize;
    for (case, index, id, text) in &stored {
        let body = json!({ "frame_id": id }).to_string();
        let reply = post(&socket, "/v1/mcp/frame-text", &next(), &body).await;
        for field in ["text", "app", "window_title"] {
            if let Some(value) = reply[field].as_str() {
                check(format!("{case} frame {index} {field}"), value);
            }
        }
        assert_eq!(reply["untrusted"], true, "{reply}");
        // A search for a word of the frame returns it with a snippet.
        let word = text
            .split(|ch: char| !ch.is_ascii_alphabetic())
            .filter(|word| word.len() >= 5)
            .max_by_key(|word| word.len());
        if let Some(word) = word {
            let window = json!({ "query": word, "since": now - 3_600_000, "until": now + 60_000, "limit": 20 });
            let found = post(&socket, "/v1/mcp/search", &next(), &window.to_string()).await;
            for hit in found["hits"].as_array().into_iter().flatten() {
                snippets += 1;
                for field in ["snippet", "app", "window_title"] {
                    if let Some(value) = hit[field].as_str() {
                        check(format!("{case} search {word} {field}"), value);
                    }
                }
            }
        }
    }
    println!(
        "mcp injection: {} frames from {} cases, {checked} strings ({snippets} search hits) checked, {} failures",
        stored.len(),
        cases.len(),
        failures.len()
    );
    for failure in failures.iter().take(40) {
        println!("  {failure}");
    }
    running.shutdown().await.expect("shutdown");
    drop(db);
    let _ = std::fs::remove_dir_all(&root);
    assert!(snippets > 0, "searches found nothing");
    assert!(failures.is_empty(), "{} MCP strings failed", failures.len());
}

async fn post(socket: &Path, path: &str, token: &str, body: &str) -> Value {
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = connect_ipc(socket).await;
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut raw))
        .await
        .expect("in time")
        .expect("read");
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n").expect("headers");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    assert!(head.starts_with("HTTP/1.1 200"), "{path}: {head}\n{}", String::from_utf8_lossy(&raw));
    let mut body = raw[split + 4..].to_vec();
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    serde_json::from_slice(&body).expect("json")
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

/// Connects to the API endpoint `socket` through the platform transport: the
/// Unix socket on macOS and Linux, the named pipe derived from it on Windows.
async fn connect_ipc(socket: &std::path::Path) -> aftersight_platform::IpcStream {
    let dir = socket.parent().expect("runtime dir");
    let name = socket.file_name().and_then(|name| name.to_str()).expect("endpoint name");
    aftersight_platform::ipc(dir).connect(name).await.expect("connect")
}
