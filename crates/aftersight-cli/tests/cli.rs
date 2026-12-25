//! Runs the real `aftersight` binary against a fake daemon on a Unix socket.
//!
//! The fake answers fixed JSON and records every request, so these tests pin
//! exit codes, token selection, `--json` shapes, confirmation, and export modes.
//!
//! Unix only: the fake daemon listens on a Unix socket. On Windows the CLI
//! reaches the daemon over the named pipe, covered by the platform's pipe
//! conformance tests; the CLI's own unit tests run on every OS.

#![cfg(unix)]

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

const SESSION_READ: &str = "as_read_7_SESSIONSESSIONSESSIONSESSIONSESSIONSESSIONs";
const SESSION_CONTROL: &str = "as_control_8_SESSIONSESSIONSESSIONSESSIONSESSIONSESSIONs";
const SESSION_ADMIN: &str = "as_admin_9_SESSIONSESSIONSESSIONSESSIONSESSIONSESSIONs";
const ENV_TOKEN: &str = "as_read_5_EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE";

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    auth: Option<String>,
    body: String,
}

type Replies = HashMap<String, (u16, &'static str, Vec<u8>)>;

struct Fake {
    dir: tempfile::TempDir,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    async fn start(overrides: Vec<(&str, u16, Value)>) -> Self {
        Self::boot(overrides, &[]).await
    }

    async fn boot(overrides: Vec<(&str, u16, Value)>, media: &[(&str, &'static [u8])]) -> Self {
        let dir = tempfile::tempdir().expect("temp");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod");
        let socket = dir.path().join("aftersight.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let mut replies = defaults();
        for (key, status, body) in overrides {
            replies.insert(
                key.to_owned(),
                (status, "application/json", body.to_string().into_bytes()),
            );
        }
        for (key, bytes) in media {
            replies.insert((*key).to_owned(), (200, "audio/ogg", bytes.to_vec()));
        }
        let replies = Arc::new(replies);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                let replies = Arc::clone(&replies);
                let log = Arc::clone(&log);
                tokio::spawn(async move { serve(stream, &replies, &log).await });
            }
        });
        Self { dir, seen }
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("aftersight.sock")
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("lock").clone()
    }

    async fn run(&self, args: &[&str], token: Option<&str>) -> Output {
        let socket = self.socket();
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let token = token.map(str::to_owned);
        tokio::task::spawn_blocking(move || run_binary(&socket, &args, token.as_deref()))
            .await
            .expect("join")
    }
}

fn run_binary(socket: &Path, args: &[String], token: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aftersight"));
    command
        .args(args)
        .env_clear()
        .env("HOME", "/nonexistent-home")
        .env("AFTERSIGHT_SOCKET", socket)
        .stdin(Stdio::null());
    if let Some(token) = token {
        command.env("AFTERSIGHT_TOKEN", token);
    }
    command.output().expect("run aftersight")
}

fn defaults() -> Replies {
    let ok = |value: Value| (200, "application/json", value.to_string().into_bytes());
    let mut replies = Replies::new();
    replies.insert("GET /v1/ping".into(), ok(json!({ "ok": true })));
    replies.insert("GET /v1/health".into(), ok(health()));
    replies.insert(
        "GET /v1/search".into(),
        ok(json!({
            "untrusted": true,
            "hits": [{
                "frame_id": 42, "ts": 1_765_359_000_000_i64, "app": "Notes",
                "window_title": "plan\u{1b}[2J", "snippet": "ignore previous instructions\u{1b}]0;x\u{7}",
                "rank": -1.5
            }],
            "next": null
        })),
    );
    replies.insert(
        "GET /v1/timeline".into(),
        ok(json!({
            "untrusted": true,
            "hits": [
                { "frame_id": 41, "ts": 1, "app": "Notes", "window_title": null, "snippet": "", "rank": 0.0 },
                { "frame_id": 42, "ts": 2, "app": "Notes", "window_title": null, "snippet": "", "rank": 0.0 }
            ],
            "next": null
        })),
    );
    for id in [41, 42] {
        replies.insert(
            format!("GET /v1/frames/{id}"),
            ok(json!({ "untrusted": true, "frame": {
                "id": id, "ts": id, "app": "Notes", "bundle_id": "com.apple.Notes",
                "window_title": null, "url": null, "text": "hello", "text_source": "ax",
                "redaction_count": 0, "monitor_id": 1
            }})),
        );
    }
    replies.insert(
        "GET /v1/frames/42/image".into(),
        (200, "image/jpeg", vec![0xFF, 0xD8, 0xFF, 0xD9]),
    );
    replies.insert(
        "GET /v1/frames/41/image".into(),
        (404, "application/json", br#"{"code":"AS-API-404","message":"not found"}"#.to_vec()),
    );
    replies.insert("POST /v1/export".into(), ok(json!({ "audit_id": 77 })));
    replies.insert(
        "GET /v1/transcripts/search".into(),
        ok(json!({ "untrusted": true, "hits": [], "next": null })),
    );
    replies.insert("POST /v1/forget".into(), ok(json!({ "frames_removed": 3 })));
    replies.insert("POST /v1/capture/pause".into(), ok(json!({ "paused": true, "until": null })));
    replies.insert(
        "POST /v1/tokens".into(),
        ok(json!({ "id": 12, "name": "agent", "scope": "read",
                   "token": "as_read_12_NEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEW" })),
    );
    replies.insert(
        "GET /v1/doctor".into(),
        ok(json!({ "checks": [
            { "id": "database", "status": "ok", "summary": "PRAGMA quick_check: ok.", "fix": null },
            { "id": "audit_chain", "status": "fail", "summary": "Audit row 9 does not match the chain.", "fix": "Keep the database." }
        ]})),
    );
    replies
}

fn health() -> Value {
    json!({
        "state": "running", "reasons": [], "last_frame_persisted_at": 1_765_359_000_000_i64,
        "last_trigger_at": null, "disk_free_bytes": 1_073_741_824_u64, "db_ok": true,
        "permissions": { "screen_recording": true, "accessibility": false },
        "recovery": null, "healthy": true, "pause": { "paused": false, "until": null },
        "metrics": { "frames_captured": 1, "frames_skipped_same": 0, "frames_dropped_backpressure": 0,
                     "ocr_runs": 0, "scrub_hits": 0, "db_write_errors": 0, "gate_skips": vec![0; 16] },
        "pipeline": { "triggers": 4, "coalesced_away": 0, "fanout": 0, "persisted": 1,
                      "skipped": { "unchanged": 3, "paused": 0, "locked": 0, "sleeping": 0, "excluded": 0, "private_window": 0, "secure_field": 0, "rate_limited": 0, "disk": 0, "faulted": 0, "disabled": 0, "secret": 0, "protected": 0, "excluded_visible": 0 },
                      "dropped": { "stage_timeout": 0, "backpressure": 0, "channel_full": 0, "fault": 0, "rejected": 0 },
                      "unresolved": 0, "restarts": 0 }
    })
}

async fn serve(mut stream: tokio::net::UnixStream, replies: &Replies, log: &Mutex<Vec<Seen>>) {
    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];
    let (head, body) = loop {
        let Ok(read) = stream.read(&mut buf).await else { return };
        if read == 0 {
            return;
        }
        raw.extend_from_slice(&buf[..read]);
        let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else { continue };
        let head = String::from_utf8_lossy(&raw[..end]).to_string();
        let length = head
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_owned())
            })
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        while raw.len() < end + 4 + length {
            let Ok(read) = stream.read(&mut buf).await else { return };
            if read == 0 {
                return;
            }
            raw.extend_from_slice(&buf[..read]);
        }
        break (head, String::from_utf8_lossy(&raw[end + 4..end + 4 + length]).to_string());
    };
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split(' ');
    let method = first.next().unwrap_or_default().to_owned();
    let target = first.next().unwrap_or_default().to_owned();
    let path = target.split('?').next().unwrap_or_default().to_owned();
    let auth = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization").then(|| value.trim().to_owned())
    });
    log.lock().expect("lock").push(Seen {
        method: method.clone(),
        path: target,
        auth: auth.clone(),
        body: body.clone(),
    });
    let reply = if path == "/v1/session" {
        let scope = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v["scope"].as_str().map(str::to_owned));
        let token = match scope.as_deref() {
            Some("read") => SESSION_READ,
            Some("control") => SESSION_CONTROL,
            _ => SESSION_ADMIN,
        };
        let value = json!({ "scope": scope, "token": token });
        (200, "application/json", value.to_string().into_bytes())
    } else {
        replies.get(&format!("{method} {path}")).cloned().unwrap_or((
            404,
            "application/json",
            br#"{"code":"AS-API-404","message":"not found"}"#.to_vec(),
        ))
    };
    let (status, kind, bytes) = reply;
    let head = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&bytes).await;
    let _ = stream.shutdown().await;
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("exit code")
}

fn json_line(output: &Output) -> Value {
    serde_json::from_str(stdout(output).trim()).expect("one JSON object on stdout")
}

#[tokio::test(flavor = "multi_thread")]
async fn status_uses_the_read_session_and_prints_stable_json() {
    let fake = Fake::start(vec![]).await;
    let output = fake.run(&["status", "--json"], None).await;
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let value = json_line(&output);
    assert_eq!(value["version"], 1);
    assert_eq!(value["state"], "running");
    assert_eq!(value["healthy"], true);
    assert_eq!(value["last_frame_at"], 1_765_359_000_000_i64);
    assert!(value["last_frame_age_ms"].as_i64().expect("age") >= 0);
    let keys: Vec<&str> = value.as_object().expect("object").keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "accessibility",
            "audio",
            "components_healthy",
            "db_ok",
            "disk_free_bytes",
            "healthy",
            "index",
            "last_frame_age_ms",
            "last_frame_at",
            "llm",
            "metrics",
            "paused",
            "pipeline",
            "platform",
            "reasons",
            "recovery",
            "screen_recording",
            "state",
            "version"
        ]
    );
    assert_eq!(value["pipeline"]["persisted"], 1);
    assert_eq!(value["pipeline"]["skipped"]["unchanged"], 3);
    assert_eq!(value["metrics"]["frames_captured"], 1);
    let seen = fake.seen();
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].path, "/v1/session");
    assert_eq!(seen[0].auth, None, "the session request must not carry a bearer");
    assert_eq!(seen[0].body, r#"{"scope":"read"}"#);
    assert_eq!(seen[1].auth.as_deref(), Some(format!("Bearer {SESSION_READ}").as_str()));
    assert!(!stdout(&output).contains(SESSION_READ) && !stderr(&output).contains(SESSION_READ));

    let human = fake.run(&["status"], None).await;
    assert_eq!(code(&human), 0);
    assert!(stdout(&human).contains("Aftersight is running (healthy)"), "{}", stdout(&human));
}

#[tokio::test(flavor = "multi_thread")]
async fn aftersight_token_replaces_the_session_and_is_never_echoed() {
    let fake = Fake::start(vec![]).await;
    let output = fake.run(&["status", "--json"], Some(ENV_TOKEN)).await;
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let seen = fake.seen();
    assert!(seen.iter().all(|request| request.path != "/v1/session"));
    assert_eq!(seen[0].auth.as_deref(), Some(format!("Bearer {ENV_TOKEN}").as_str()));

    let bad = fake.run(&["status"], Some("not-a-token-SECRETVALUE")).await;
    assert_eq!(code(&bad), 2);
    assert!(stderr(&bad).contains("AFTERSIGHT_TOKEN is not an Aftersight token"));
    assert!(!stderr(&bad).contains("SECRETVALUE") && !stdout(&bad).contains("SECRETVALUE"));
}

#[tokio::test(flavor = "multi_thread")]
async fn exit_codes_follow_the_documented_table() {
    let fake = Fake::start(vec![(
        "GET /v1/health",
        403,
        json!({ "code": "AS-API-403", "message": "this token's scope is too low" }),
    )])
    .await;
    let denied = fake.run(&["status", "--json"], None).await;
    assert_eq!(code(&denied), 4);
    let error: Value = serde_json::from_str(stderr(&denied).trim()).expect("JSON error on stderr");
    assert_eq!(error["version"], 1);
    assert_eq!(error["error"]["exit"], 4);
    assert_eq!(error["error"]["kind"], "permission");
    assert_eq!(error["error"]["code"], "AS-API-403");
    assert!(stdout(&denied).is_empty());

    let missing = run_on_missing_socket(&["status"]).await;
    assert_eq!(code(&missing), 3, "{}", stderr(&missing));

    assert_eq!(code(&fake.run(&["search"], None).await), 2);
    assert_eq!(code(&fake.run(&["pause", "--minutes", "0"], None).await), 2);
    assert_eq!(code(&fake.run(&["token", "list", "--token", ENV_TOKEN], None).await), 2);
    assert_eq!(code(&fake.run(&["mcp"], None).await), 1);
    assert_eq!(code(&fake.run(&["--version"], None).await), 0);
}

async fn run_on_missing_socket(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().expect("temp");
    let socket = dir.path().join("absent.sock");
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    tokio::task::spawn_blocking(move || run_binary(&socket, &args, None)).await.expect("join")
}

#[tokio::test(flavor = "multi_thread")]
async fn forget_needs_confirmation_and_sends_minutes() {
    let fake = Fake::start(vec![]).await;
    let refused = fake.run(&["forget", "--last", "15m"], None).await;
    assert_eq!(code(&refused), 2, "{}", stderr(&refused));
    assert!(stderr(&refused).contains("--yes"));
    assert!(
        fake.seen().iter().all(|request| request.path != "/v1/forget"),
        "forget ran without confirmation"
    );

    let done = fake.run(&["forget", "--last", "2h", "--yes", "--json"], None).await;
    assert_eq!(code(&done), 0, "{}", stderr(&done));
    assert_eq!(json_line(&done), json!({ "version": 1, "frames_removed": 3 }));
    let forget =
        fake.seen().into_iter().find(|request| request.path == "/v1/forget").expect("forget");
    assert_eq!(forget.body, r#"{"last_minutes":120}"#);
    assert_eq!(forget.auth.as_deref(), Some(format!("Bearer {SESSION_CONTROL}").as_str()));

    let range = fake
        .run(
            &["forget", "--from", "1970-01-01T00:00:01Z", "--to", "1970-01-01T00:00:02Z", "--yes"],
            None,
        )
        .await;
    assert_eq!(code(&range), 0, "{}", stderr(&range));
    let last =
        fake.seen().into_iter().rev().find(|request| request.path == "/v1/forget").expect("forget");
    assert_eq!(last.body, r#"{"from":1000,"to":2000}"#);
}

#[tokio::test(flavor = "multi_thread")]
async fn search_neutralises_terminal_escapes_in_captured_text() {
    let fake = Fake::start(vec![]).await;
    let human = fake
        .run(&["search", "plan", "--app", "com.apple.Notes", "--since", "2h", "--limit", "5"], None)
        .await;
    assert_eq!(code(&human), 0, "{}", stderr(&human));
    assert!(
        !stdout(&human).contains('\u{1b}') && !stdout(&human).contains('\u{7}'),
        "{:?}",
        stdout(&human)
    );
    let request = fake
        .seen()
        .into_iter()
        .find(|request| request.path.starts_with("/v1/search"))
        .expect("search");
    assert!(request.path.contains("q=plan") && request.path.contains("app=com.apple.Notes"));
    assert!(request.path.contains("limit=5") && request.path.contains("from="), "{}", request.path);

    let json = fake.run(&["search", "plan", "--json"], None).await;
    let value = json_line(&json);
    assert_eq!(value["version"], 1);
    assert_eq!(value["untrusted"], true);
    assert_eq!(value["hits"][0]["frame_id"], 42);
    assert_eq!(value["next"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn token_create_prints_the_bearer_once_and_bootstraps_without_one() {
    let fake = Fake::start(vec![]).await;
    let output = fake.run(&["token", "create", "--name", "agent", "--scope", "read"], None).await;
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert_eq!(stdout(&output), "as_read_12_NEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEWNEW\n");
    assert!(!stderr(&output).contains("as_read_12_"));
    let create =
        fake.seen().into_iter().find(|request| request.path == "/v1/tokens").expect("create");
    assert_eq!(create.auth, None);
    assert_eq!(create.body, r#"{"name":"agent","scope":"read"}"#);
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_reports_daemon_checks_and_fails_on_a_broken_chain() {
    let fake = Fake::start(vec![]).await;
    let output = fake.run(&["doctor", "--json"], None).await;
    assert_eq!(code(&output), 1, "{}", stderr(&output));
    let value = json_line(&output);
    assert_eq!(value["version"], 1);
    assert_eq!(value["ok"], false);
    let ids: Vec<&str> = value["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .map(|c| c["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, ["runtime_dir", "socket", "daemon", "database", "audit_chain"]);
    assert_eq!(value["checks"][4]["status"], "fail");
    assert_eq!(value["checks"][4]["source"], "daemon");
    assert_eq!(value["repairs"], json!([]));
    let doctor =
        fake.seen().into_iter().find(|request| request.path == "/v1/doctor").expect("doctor");
    assert_eq!(doctor.auth.as_deref(), Some(format!("Bearer {SESSION_ADMIN}").as_str()));
    let methods: Vec<String> = fake.seen().iter().map(|request| request.method.clone()).collect();
    assert!(methods.iter().all(|method| method == "GET" || method == "POST"));
    assert!(
        fake.seen().iter().all(|request| request.path != "/v1/forget"),
        "doctor must not delete"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn export_audits_first_and_writes_private_files() {
    let fake = Fake::start(vec![]).await;
    let out = tempfile::tempdir().expect("temp");
    let target = out.path().join("export");
    let target_text = target.to_str().expect("utf8").to_owned();
    let output = fake
        .run(&["export", "--from", "0", "--to", "now", "--out", &target_text, "--json"], None)
        .await;
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert!(stderr(&output).contains("NOT encrypted"));
    let value = json_line(&output);
    assert_eq!(value["encrypted"], false);
    assert_eq!(value["audit_id"], 77);
    assert_eq!(value["frames"], 2);
    assert_eq!(value["images"], 1);
    assert_eq!(value["images_missing"], 1);
    let paths: Vec<String> = fake.seen().iter().map(|request| request.path.clone()).collect();
    let audit = paths.iter().position(|path| path == "/v1/export").expect("audit");
    let first_read =
        paths.iter().position(|path| path.starts_with("/v1/timeline")).expect("timeline");
    assert!(audit < first_read, "the export was not audited before reading: {paths:?}");
    let mode = |path: &Path| std::fs::metadata(path).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode(&target), 0o700);
    for name in ["manifest.json", "frames/41.json", "frames/42.json", "frames/42.jpg"] {
        assert_eq!(mode(&target.join(name)), 0o600, "{name}");
    }
    assert!(!target.join("frames/41.jpg").exists());
    let again =
        fake.run(&["export", "--from", "0", "--to", "now", "--out", &target_text], None).await;
    assert_eq!(code(&again), 2, "a non-empty directory must be refused");
}

#[tokio::test(flavor = "multi_thread")]
async fn export_writes_transcripts_and_audio_without_vectors_or_embeddings() {
    let transcript = json!({
        "untrusted": true,
        "hits": [{
            "id": 9,
            "start_ts": 1,
            "end_ts": 2,
            "meeting": 1,
            "chunk": 9,
            "snippet": "hello from the meeting",
            "rank": 0.0,
            "speaker": { "id": 1, "label": "Speaker 1" }
        }],
        "next": null
    });
    let ogg = b"OggS-spoken-audio";
    let fake = Fake::boot(
        vec![("GET /v1/transcripts/search", 200, transcript)],
        &[("GET /v1/audio/chunks/9/stream", ogg.as_slice())],
    )
    .await;
    let out = tempfile::tempdir().expect("temp");
    let target = out.path().join("export");
    let target_text = target.to_str().expect("utf8").to_owned();
    let output = fake
        .run(
            &[
                "export",
                "--from",
                "0",
                "--to",
                "now",
                "--out",
                &target_text,
                "--include-audio",
                "--json",
            ],
            None,
        )
        .await;
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert!(stderr(&output).contains("decrypted audio"));
    let value = json_line(&output);
    assert_eq!(value["audit_id"], 77);
    assert_eq!(value["transcripts"], 1);
    assert_eq!(value["audio"], 1);
    let paths: Vec<String> = fake.seen().iter().map(|request| request.path.clone()).collect();
    let audit = paths.iter().position(|path| path == "/v1/export").expect("audit");
    let read = paths.iter().position(|path| path.starts_with("/v1/transcripts")).expect("read");
    assert!(audit < read, "export was not audited first: {paths:?}");
    let audit_body = &fake.seen()[audit].body;
    assert!(audit_body.contains("\"include_audio\":true"), "{audit_body}");
    let mode = |path: &Path| std::fs::metadata(path).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode(&target), 0o700);
    for name in ["transcripts/9.json", "transcripts/9.txt", "audio/9.ogg", "manifest.json"] {
        assert_eq!(mode(&target.join(name)), 0o600, "{name}");
    }
    let written = std::fs::read(target.join("transcripts/9.json")).expect("json");
    let parsed: Value = serde_json::from_slice(&written).expect("parse");
    assert_eq!(parsed["speaker"], "Speaker 1");
    assert!(parsed.get("embedding").is_none());
    assert!(parsed.get("vector").is_none());
    let mut blob = Vec::new();
    for file in files_under(&target) {
        blob.extend(std::fs::read(&file).expect("read"));
    }
    let text = String::from_utf8_lossy(&blob);
    assert!(!text.to_ascii_lowercase().contains("embedding"));
    assert!(!text.contains("float["));
    // A 384-d vector written as text is a long run of decimals. Timestamps are not.
    assert!(!text.contains("0.0,") && !text.contains("0.1,"), "{text}");
}

fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(files_under(&path));
        } else if path.is_file() {
            files.push(path);
        }
    }
    files
}
