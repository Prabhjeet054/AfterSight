//! Contract tests: every operation is called against a real server, and every
//! response is checked against the `OpenAPI` document.
//!
//! For each response, the status must be documented for that operation, and a
//! JSON body must validate against the documented schema (JSON Schema 2020-12,
//! `jsonschema` crate). Bounds are probed on both sides. At the end, every
//! operation must have returned its documented success status at least once.

use std::collections::BTreeSet;
use std::fs;
use std::future::Future;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aftersight_api::{
    create_token_local, issue_token, openapi_document, operation_pointer, serve, ApiConfig,
    ApiDeps, AudioControls, AudioGrants, AudioPermissionKind, AudioPlatform, AudioRuntime,
    CatalogError, CatalogFuture, CurrentMeeting, DataEraser, DeletedAll, EraseError, InstallTick,
    LlmCard, LlmCatalog, MeetingDecisionResult, MicGrant, ModelCard, ModelCatalog, ModelErrorCode,
    Onboarding, PermissionGrants, PermissionKind, Scope, SessionBearers, SettingsHandle,
    SystemAudioGrant, TestCapture, TestCaptureReason, MAX_APP, MAX_FORGET_MINUTES, MAX_LIMIT,
    MAX_QUERY, MAX_TOKEN_NAME, RATE_PER_SECOND, ROUTES,
};
use aftersight_config::Settings;
use aftersight_core::AudioChunkId;
use aftersight_core::{
    Clock, FrameId, HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock,
};
use aftersight_crypto::{
    derive_key, encrypt_media_to_file, encrypt_to_file, KeyClass, MasterKey, MediaObject,
};
use aftersight_db::{
    AudioChunkWrite, CaptureDb, ChunkSpeakerWrite, ChunkTranscriptWrite, FrameWrite, MeetingReason,
    MeetingStart, NopMediaCleanup, SpeakerRef, SpeakerSource, TextSource, TranscriptWrite,
    WriterSecrets, DEFAULT_READER_COUNT,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

const IMAGE: &[u8] = b"jpeg-bytes-contract";

/// The search page a Phase 0 client reads. Unknown fields are ignored.
#[derive(Deserialize)]
struct Phase0Page {
    untrusted: bool,
    hits: Vec<Phase0Hit>,
    next: Option<String>,
}

#[derive(Deserialize)]
struct Phase0Hit {
    frame_id: i64,
    ts: i64,
    app: String,
    window_title: Option<String>,
    snippet: String,
    rank: f64,
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn every_operation_matches_the_openapi_document() {
    let world = World::start().await;
    let mut contract = Contract::new();
    let socket = world.socket.as_path();

    // Tokens. Separate tokens keep each phase inside the per-token rate limit.
    let admin = create_token_local(socket, "contract-admin", "admin").await.expect("admin");
    let make = |name: &'static str, scope: &'static str| {
        let admin = admin.clone();
        async move {
            let body = json!({ "name": name, "scope": scope }).to_string();
            let reply = call(socket, "POST", "/v1/tokens", Some(&admin), Some(&body)).await;
            reply.body_json()["token"].as_str().expect("token").to_owned()
        }
    };
    let read = make("contract-read", "read").await;
    let mcp_read = make("contract-mcp", "read").await;
    let read_sweep = make("contract-read-sweep", "read").await;
    let control = make("contract-control", "control").await;
    let control_sweep = make("contract-control-sweep", "control").await;
    let onboard_admin = make("contract-onboarding", "admin").await;

    // System.
    let c = &mut contract;
    c.expect(socket, "GET", "/v1/ping", "/v1/ping", None, None, 200).await;
    c.expect(socket, "GET", "/v1/health", "/v1/health", Some(&read), None, 200).await;
    c.expect(socket, "GET", "/v1/health", "/v1/health?token=x", Some(&read), None, 400).await;
    let served = c
        .expect(socket, "GET", "/v1/openapi.json", "/v1/openapi.json", Some(&read), None, 200)
        .await;
    assert_eq!(&served.body_json(), openapi_document(), "served document differs");

    // CLI session: Unix socket, no bearer. Only a read session is loaded here.
    let session = "/v1/session";
    let issued =
        c.expect(socket, "POST", session, session, None, Some(r#"{"scope":"read"}"#), 200).await;
    let session_read = issued.body_json()["token"].as_str().expect("session token").to_owned();
    c.expect(socket, "GET", "/v1/health", "/v1/health", Some(&session_read), None, 200).await;
    c.expect(socket, "POST", session, session, None, Some(r#"{"scope":"admin"}"#), 503).await;
    c.expect(socket, "POST", session, session, None, Some(r#"{"scope":"root"}"#), 400).await;
    c.expect(socket, "POST", session, session, None, Some(r#"{"scope":"read","x":1}"#), 400).await;
    // The desktop app's bearer: admin only, its own token row.
    let desktop = r#"{"scope":"admin","client":"desktop"}"#;
    let issued = c.expect(socket, "POST", session, session, None, Some(desktop), 200).await;
    let desktop_bearer = issued.body_json()["token"].as_str().expect("desktop").to_owned();
    assert!(desktop_bearer.starts_with("as_admin_"), "{desktop_bearer}");
    let not_admin = r#"{"scope":"read","client":"desktop"}"#;
    c.expect(socket, "POST", session, session, None, Some(not_admin), 400).await;
    let unknown = r#"{"scope":"admin","client":"phone"}"#;
    c.expect(socket, "POST", session, session, None, Some(unknown), 400).await;
    c.expect(socket, "GET", "/v1/settings", "/v1/settings", Some(&desktop_bearer), None, 200).await;

    // Onboarding: live grants (read), prompts and the test capture (admin, audited).
    let grants = "/v1/permissions";
    let before = c.expect(socket, "GET", grants, grants, Some(&read), None, 200).await;
    assert_eq!(before.body_json(), json!({ "screen_recording": false, "accessibility": false }));
    c.expect(socket, "GET", grants, grants, None, None, 401).await;
    let prompt = "/v1/permissions/request";
    let asked = c
        .expect(
            socket,
            "POST",
            prompt,
            prompt,
            Some(&onboard_admin),
            Some(r#"{"kind":"accessibility"}"#),
            200,
        )
        .await;
    assert_eq!(asked.body_json(), json!({ "screen_recording": false, "accessibility": true }));
    for body in [r#"{"kind":"camera"}"#, r#"{}"#, r#"{"kind":"accessibility","x":1}"#, ""] {
        c.expect(socket, "POST", prompt, prompt, Some(&onboard_admin), Some(body), 400).await;
    }
    let ask_sr = r#"{"kind":"screen_recording"}"#;
    c.expect(socket, "POST", prompt, prompt, Some(&control), Some(ask_sr), 403).await;
    c.expect(socket, "POST", prompt, prompt, Some(&read), Some(ask_sr), 403).await;
    let test = "/v1/capture/test";
    let stored = c.expect(socket, "POST", test, test, Some(&onboard_admin), Some("{}"), 200).await;
    assert_eq!(stored.body_json(), json!({ "outcome": "stored", "frame_id": 42, "reason": null }));
    let skipped = c.expect(socket, "POST", test, test, Some(&onboard_admin), None, 200).await;
    assert_eq!(skipped.body_json()["reason"], "excluded");
    c.expect(socket, "POST", test, test, Some(&onboard_admin), Some(r#"{"x":1}"#), 400).await;
    c.expect(socket, "POST", test, test, Some(&control), Some("{}"), 403).await;

    // Storage (read) and delete-all (admin, exact phrase). The eraser is a fake
    // here; the real one is tested against the test daemon.
    let storage = "/v1/storage";
    let used = c.expect(socket, "GET", storage, storage, Some(&read), None, 200).await;
    assert!(used.body_json()["used_bytes"].as_u64().expect("used") > 0);
    assert_eq!(used.body_json()["cap_bytes"], 20_000_000_000_u64);
    c.expect(socket, "GET", storage, storage, None, None, 401).await;
    let erase = "/v1/data/delete-all";
    for body in [
        r#"{"confirm":"delete all"}"#,
        r#"{"confirm":"DELETE ALL DATA"}"#,
        "{}",
        r#"{"confirm":"delete all data","x":1}"#,
    ] {
        c.expect(socket, "POST", erase, erase, Some(&onboard_admin), Some(body), 400).await;
    }
    let phrase = r#"{"confirm":"delete all data"}"#;
    c.expect(socket, "POST", erase, erase, Some(&control), Some(phrase), 403).await;
    c.expect(socket, "POST", erase, erase, Some(&read), Some(phrase), 403).await;
    let erased =
        c.expect(socket, "POST", erase, erase, Some(&onboard_admin), Some(phrase), 200).await;
    assert_eq!(
        erased.body_json(),
        json!({ "key_destroyed": true, "files_removed": true, "restarting": true })
    );
    let port = world.port;
    c.expect_tcp(
        port,
        "POST",
        session,
        &format!("Host: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAuthorization: Bearer {admin}"),
        r#"{"scope":"read"}"#,
        403,
    )
    .await;

    // Doctor and export.
    let report = c.expect(socket, "GET", "/v1/doctor", "/v1/doctor", Some(&admin), None, 200).await;
    let checks = report.body_json()["checks"].as_array().expect("checks").len();
    assert_eq!(checks, 15, "doctor runs every check");
    let export = "/v1/export";
    let range = r#"{"from":0,"to":9000000000000}"#;
    c.expect(socket, "POST", export, export, Some(&read), Some(range), 200).await;
    c.expect(socket, "POST", export, export, Some(&read), Some(r#"{"from":2,"to":1}"#), 400).await;
    c.expect(socket, "POST", export, export, Some(&read), Some(r#"{"from":1}"#), 400).await;

    // MCP routes: read scope exactly, bounds on both sides, exclusions.
    let mcp_search = "/v1/mcp/search";
    let mcp_text = "/v1/mcp/frame-text";
    let mcp_activity = "/v1/mcp/recent-activity";
    let mcp_apps = "/v1/mcp/apps";
    let now = SystemClock.now_ms();
    let window = format!(r#""since":{},"until":{}"#, now - 60_000, now + 60_000);
    let found = c
        .expect(
            socket,
            "POST",
            mcp_search,
            mcp_search,
            Some(&mcp_read),
            Some(&format!(r#"{{"query":"alpha",{window},"limit":20}}"#)),
            200,
        )
        .await;
    assert_eq!(found.body_json()["hits"].as_array().expect("hits").len(), 2);
    let q512 = format!(r#"{{"query":"{}","app":"{}"}}"#, "a".repeat(512), "b".repeat(256));
    c.expect(socket, "POST", mcp_search, mcp_search, Some(&mcp_read), Some(&q512), 200).await;
    for body in [
        format!(r#"{{"query":"{}"}}"#, "a".repeat(513)),
        r#"{"query":""}"#.to_owned(),
        r#"{"query":"alpha","limit":0}"#.to_owned(),
        format!(r#"{{"query":"alpha","app":"{}"}}"#, "b".repeat(257)),
        format!(r#"{{"query":"alpha","since":{now},"until":{}}}"#, now - 1),
        r#"{"query":"alpha","extra":1}"#.to_owned(),
        String::new(),
    ] {
        c.expect(socket, "POST", mcp_search, mcp_search, Some(&mcp_read), Some(&body), 400).await;
    }
    // limit=1000 and a one-year window are clamped to 20 and to 30 days.
    let year = 365 * 86_400_000_i64;
    let clamped_body =
        format!(r#"{{"query":"alpha","since":{},"until":{now},"limit":1000}}"#, now - year);
    let clamped = c
        .expect(socket, "POST", mcp_search, mcp_search, Some(&mcp_read), Some(&clamped_body), 200)
        .await;
    let clamped = clamped.body_json();
    assert_eq!(clamped["window"]["since"], now - 30 * 86_400_000, "{clamped}");
    assert_eq!(clamped["window"]["until"], now);
    // A token above read is refused: the MCP process never holds one.
    c.expect(
        socket,
        "POST",
        mcp_search,
        mcp_search,
        Some(&admin),
        Some(r#"{"query":"alpha"}"#),
        403,
    )
    .await;
    c.expect(
        socket,
        "POST",
        mcp_search,
        mcp_search,
        Some(&control),
        Some(r#"{"query":"alpha"}"#),
        403,
    )
    .await;
    c.expect(socket, "POST", mcp_search, mcp_search, None, Some(r#"{"query":"alpha"}"#), 401).await;
    // Audio named without read_audio stays a screen search: no transcript field.
    let named_audio = r#"{"query":"alpha","sources":"audio","mode":"hybrid"}"#;
    let screen = c
        .expect(socket, "POST", mcp_search, mcp_search, Some(&mcp_read), Some(named_audio), 200)
        .await;
    assert!(screen.body_json().get("transcripts").is_none(), "{}", screen.body_json());
    let mcp_audio = make("contract-mcp-audio", "read,read_audio").await;
    let with_audio = c
        .expect(socket, "POST", mcp_search, mcp_search, Some(&mcp_audio), Some(named_audio), 200)
        .await;
    assert!(with_audio.body_json()["transcripts"].as_array().is_some());
    let mcp_transcripts = "/v1/mcp/transcripts";
    let mcp_meetings = "/v1/mcp/meetings";
    let mcp_meeting = "/v1/mcp/meetings/transcript";
    for (path, body) in [
        (mcp_transcripts, r#"{"query":"alpha"}"#),
        (mcp_meetings, "{}"),
        (mcp_meeting, r#"{"meeting_id":1,"max_chars":100000}"#),
    ] {
        let denied = c.expect(socket, "POST", path, path, Some(&mcp_read), Some(body), 403).await;
        let text = String::from_utf8_lossy(&denied.body);
        assert!(!text.contains("alpha from"), "a refusal carried transcript text: {text}");
    }
    let found = c
        .expect(
            socket,
            "POST",
            mcp_transcripts,
            mcp_transcripts,
            Some(&mcp_audio),
            Some(r#"{"query":"alpha","limit":20}"#),
            200,
        )
        .await;
    assert!(!found.body_json()["hits"].as_array().expect("hits").is_empty());
    c.expect(socket, "POST", mcp_transcripts, mcp_transcripts, Some(&mcp_audio), Some("{}"), 400)
        .await;
    let listed = c
        .expect(socket, "POST", mcp_meetings, mcp_meetings, Some(&mcp_audio), Some("{}"), 200)
        .await;
    assert_eq!(listed.body_json()["meetings"][0]["id"], 1);
    let turns = c
        .expect(
            socket,
            "POST",
            mcp_meeting,
            mcp_meeting,
            Some(&mcp_audio),
            Some(r#"{"meeting_id":1}"#),
            200,
        )
        .await;
    assert!(!turns.body_json()["turns"].as_array().expect("turns").is_empty());
    c.expect(
        socket,
        "POST",
        mcp_meeting,
        mcp_meeting,
        Some(&mcp_audio),
        Some(r#"{"meeting_id":99}"#),
        404,
    )
    .await;
    c.expect(
        socket,
        "POST",
        mcp_meeting,
        mcp_meeting,
        Some(&mcp_audio),
        Some(r#"{"meeting_id":0}"#),
        400,
    )
    .await;
    let text = c
        .expect(
            socket,
            "POST",
            mcp_text,
            mcp_text,
            Some(&mcp_read),
            Some(r#"{"frame_id":42}"#),
            200,
        )
        .await;
    assert_eq!(text.body_json()["text"], "alpha new");
    c.expect(
        socket,
        "POST",
        mcp_text,
        mcp_text,
        Some(&mcp_read),
        Some(r#"{"frame_id":9999}"#),
        404,
    )
    .await;
    c.expect(socket, "POST", mcp_text, mcp_text, Some(&mcp_read), Some(r#"{"frame_id":0}"#), 400)
        .await;
    for (body, status) in [
        (r#"{"minutes":240,"include_titles":true}"#, 200),
        (r#"{"minutes":1}"#, 200),
        (r#"{"minutes":241}"#, 400),
        (r#"{"minutes":0}"#, 400),
    ] {
        c.expect(socket, "POST", mcp_activity, mcp_activity, Some(&mcp_read), Some(body), status)
            .await;
    }
    let apps_body = format!(r#"{{"since":{}}}"#, now - 30 * 86_400_000);
    let listed =
        c.expect(socket, "POST", mcp_apps, mcp_apps, Some(&mcp_read), Some(&apps_body), 200).await;
    assert_eq!(listed.body_json()["apps"][0]["bundle_id"], "com.example.notes");
    c.expect(socket, "POST", mcp_apps, mcp_apps, Some(&mcp_read), Some("{}"), 200).await;
    let year_body = format!(r#"{{"since":{}}}"#, now - year);
    let year_apps =
        c.expect(socket, "POST", mcp_apps, mcp_apps, Some(&mcp_read), Some(&year_body), 200).await;
    let year_apps = year_apps.body_json();
    let span = year_apps["window"]["until"].as_i64().expect("until")
        - year_apps["window"]["since"].as_i64().expect("since");
    assert_eq!(span, 30 * 86_400_000, "clamped to 30 days: {year_apps}");
    let future = format!(r#"{{"since":{}}}"#, now + 86_400_000);
    c.expect(socket, "POST", mcp_apps, mcp_apps, Some(&mcp_read), Some(&future), 400).await;
    // Excluding the app hides it everywhere; removing the exclusion weakens privacy.
    let settings = "/v1/settings";
    let defaults: Vec<&str> = aftersight_config::DEFAULT_MCP_EXCLUDED_BUNDLE_IDS.to_vec();
    let mut stricter = defaults.clone();
    stricter.push("com.example.notes");
    let exclude = json!({ "mcp": { "excluded_bundle_ids": stricter } }).to_string();
    c.expect(socket, "PATCH", settings, settings, Some(&admin), Some(&exclude), 200).await;
    let hidden = c
        .expect(
            socket,
            "POST",
            mcp_search,
            mcp_search,
            Some(&mcp_read),
            Some(r#"{"query":"alpha"}"#),
            200,
        )
        .await;
    assert_eq!(hidden.body_json()["hits"], json!([]));
    c.expect(socket, "POST", mcp_text, mcp_text, Some(&mcp_read), Some(r#"{"frame_id":42}"#), 404)
        .await;
    let none = c.expect(socket, "POST", mcp_apps, mcp_apps, Some(&mcp_read), Some("{}"), 200).await;
    assert_eq!(none.body_json()["apps"], json!([]));
    let restore = json!({ "mcp": { "excluded_bundle_ids": defaults } }).to_string();
    c.expect(socket, "PATCH", settings, settings, Some(&admin), Some(&restore), 409).await;
    let confirmed =
        json!({ "confirm_weaken": true, "mcp": { "excluded_bundle_ids": defaults } }).to_string();
    c.expect(socket, "PATCH", settings, settings, Some(&admin), Some(&confirmed), 200).await;

    // Search: bounds on both sides, and one cursor round trip.
    let q_max = "a".repeat(MAX_QUERY);
    let q_over = "a".repeat(MAX_QUERY + 1);
    let app_max = "a".repeat(MAX_APP);
    let app_over = "a".repeat(MAX_APP + 1);
    let search = "/v1/search";
    let first =
        c.expect(socket, "GET", search, "/v1/search?q=alpha&limit=1", Some(&read), None, 200).await;
    let page = first.body_json();
    let phase0: Phase0Page = serde_json::from_value(page.clone()).expect("phase 0 search shape");
    assert!(phase0.untrusted);
    assert!(phase0.next.is_some());
    let hit = &phase0.hits[0];
    assert!(hit.frame_id > 0);
    assert!(hit.ts > 0);
    assert!(!hit.app.is_empty());
    let _title = &hit.window_title;
    assert!(!hit.snippet.is_empty());
    assert!(hit.rank.is_finite());
    assert!(page.get("transcripts").is_none(), "default sources are screen");
    assert_eq!(page["mode"], "hybrid");
    let next = page["next"].as_str().expect("a second page").to_owned();
    let page_two = format!("/v1/search?q=alpha&limit=1&cursor={next}");
    c.expect(socket, "GET", search, &page_two, Some(&read), None, 200).await;
    c.expect(
        socket,
        "GET",
        search,
        &format!("/v1/search?limit={MAX_LIMIT}"),
        Some(&read),
        None,
        200,
    )
    .await;
    c.expect(
        socket,
        "GET",
        search,
        &format!("/v1/search?limit={}", MAX_LIMIT + 1),
        Some(&read),
        None,
        400,
    )
    .await;
    c.expect(socket, "GET", search, "/v1/search?limit=0", Some(&read), None, 400).await;
    c.expect(socket, "GET", search, &format!("/v1/search?q={q_max}"), Some(&read), None, 200).await;
    c.expect(socket, "GET", search, &format!("/v1/search?q={q_over}"), Some(&read), None, 400)
        .await;
    c.expect(socket, "GET", search, &format!("/v1/search?app={app_max}"), Some(&read), None, 200)
        .await;
    c.expect(socket, "GET", search, &format!("/v1/search?app={app_over}"), Some(&read), None, 400)
        .await;
    c.expect(socket, "GET", search, "/v1/search?cursor=!!", Some(&read), None, 400).await;

    // Timeline.
    let timeline = "/v1/timeline";
    let tl =
        c.expect(socket, "GET", timeline, "/v1/timeline?limit=1", Some(&read), None, 200).await;
    let tl_next = tl.body_json()["next"].as_str().expect("timeline cursor").to_owned();
    c.expect(
        socket,
        "GET",
        timeline,
        &format!("/v1/timeline?limit=1&cursor={tl_next}"),
        Some(&read),
        None,
        200,
    )
    .await;
    c.expect(
        socket,
        "GET",
        search,
        &format!("/v1/search?cursor={tl_next}"),
        Some(&read),
        None,
        400,
    )
    .await;
    c.expect(socket, "GET", timeline, "/v1/timeline?from=20&to=10", Some(&read), None, 400).await;
    c.expect(socket, "GET", timeline, "/v1/timeline?from=x", Some(&read), None, 400).await;

    // Frames.
    let frame = "/v1/frames/{id}";
    let image = "/v1/frames/{id}/image";
    c.expect(socket, "GET", frame, "/v1/frames/42", Some(&read), None, 200).await;
    c.expect(socket, "GET", frame, "/v1/frames/0", Some(&read), None, 400).await;
    c.expect(socket, "GET", frame, "/v1/frames/007", Some(&read), None, 400).await;
    c.expect(socket, "GET", frame, "/v1/frames/999999", Some(&read), None, 404).await;
    let jpeg = c.expect(socket, "GET", image, "/v1/frames/42/image", Some(&read), None, 200).await;
    assert_eq!(jpeg.body, IMAGE);
    c.expect(socket, "GET", image, "/v1/frames/43/image", Some(&read), None, 404).await;
    c.expect(socket, "GET", image, "/v1/frames/-1/image", Some(&read), None, 400).await;
    let boxes = "/v1/frames/{id}/boxes";
    let listed =
        c.expect(socket, "GET", boxes, "/v1/frames/42/boxes", Some(&read), None, 200).await;
    assert_eq!(listed.body_json()["frame_id"], 42);
    c.expect(socket, "GET", boxes, "/v1/frames/999999/boxes", Some(&read), None, 404).await;
    c.expect(socket, "GET", boxes, "/v1/frames/0/boxes", Some(&read), None, 400).await;

    // Apps.
    c.expect(socket, "GET", "/v1/apps", "/v1/apps", Some(&read), None, 200).await;

    // Events: the first websocket message is a `state` LiveEvent.
    let event = websocket_first_message(socket, &read).await;
    c.record_upgrade("GET", "/v1/events");
    c.validate_component("LiveEvent", &event, "first /v1/events message");
    assert_eq!(event["kind"], "state");
    c.expect(socket, "GET", "/v1/events", "/v1/events", Some(&read), None, 400).await;

    // Control.
    let pause = "/v1/capture/pause";
    let resume = "/v1/capture/resume";
    c.expect(socket, "POST", pause, pause, Some(&control), None, 200).await;
    c.expect(socket, "POST", pause, pause, Some(&control), Some("{}"), 200).await;
    c.expect(socket, "POST", pause, pause, Some(&control), Some(r#"{"minutes":1}"#), 200).await;
    c.expect(socket, "POST", pause, pause, Some(&control), Some(r#"{"minutes":10080}"#), 200).await;
    c.expect(socket, "POST", pause, pause, Some(&control), Some(r#"{"minutes":10081}"#), 400).await;
    c.expect(socket, "POST", pause, pause, Some(&control), Some(r#"{"minutes":0}"#), 400).await;
    c.expect(socket, "POST", pause, pause, Some(&control), Some("null"), 400).await;
    c.expect(socket, "POST", pause, pause, Some(&control), Some(r#"{"hours":1}"#), 400).await;
    c.expect(socket, "POST", resume, resume, Some(&control), None, 200).await;
    c.expect(socket, "POST", resume, resume, Some(&control), Some(r#"{"now":true}"#), 400).await;
    let rebuild = "/v1/index/rebuild";
    c.expect(socket, "POST", rebuild, rebuild, Some(&control), None, 200).await;
    c.expect(socket, "POST", rebuild, rebuild, Some(&control), Some("{}"), 200).await;
    c.expect(socket, "POST", rebuild, rebuild, Some(&control), Some(r#"{"all":true}"#), 400).await;
    c.expect(socket, "POST", rebuild, rebuild, Some(&read), None, 403).await;

    let forget = "/v1/forget";
    let over = format!(r#"{{"last_minutes":{}}}"#, MAX_FORGET_MINUTES + 1);
    c.expect(socket, "POST", forget, forget, Some(&control), Some(&over), 400).await;
    c.expect(socket, "POST", forget, forget, Some(&control), Some(r#"{"last_minutes":0}"#), 400)
        .await;
    c.expect(socket, "POST", forget, forget, Some(&control), Some(r#"{"from":2,"to":1}"#), 400)
        .await;
    c.expect(
        socket,
        "POST",
        forget,
        forget,
        Some(&control),
        Some(r#"{"last_minutes":1,"from":1,"to":2}"#),
        400,
    )
    .await;
    c.expect(socket, "POST", forget, forget, Some(&control), None, 400).await;
    let huge = format!(r#"{{"from":1,"to":2,"pad":"{}"}}"#, "x".repeat(70 * 1024));
    c.expect(socket, "POST", forget, forget, Some(&control), Some(&huge), 413).await;
    c.expect(socket, "POST", forget, forget, Some(&control), Some(r#"{"from":0,"to":1}"#), 200)
        .await;

    // Admin.
    let tokens = "/v1/tokens";
    let listed = c.expect(socket, "GET", tokens, tokens, Some(&admin), None, 200).await;
    assert!(!listed.text().contains(&admin), "a listed token leaked its secret");
    let name_max = json!({ "name": "n".repeat(MAX_TOKEN_NAME), "scope": "read" }).to_string();
    let name_over = json!({ "name": "n".repeat(MAX_TOKEN_NAME + 1), "scope": "read" }).to_string();
    let created =
        c.expect(socket, "POST", tokens, tokens, Some(&admin), Some(&name_max), 200).await;
    c.expect(socket, "POST", tokens, tokens, Some(&admin), Some(&name_over), 400).await;
    c.expect(
        socket,
        "POST",
        tokens,
        tokens,
        Some(&admin),
        Some(r#"{"name":"","scope":"read"}"#),
        400,
    )
    .await;
    c.expect(
        socket,
        "POST",
        tokens,
        tokens,
        Some(&admin),
        Some(r#"{"name":"x","scope":"write"}"#),
        400,
    )
    .await;
    c.expect(
        socket,
        "POST",
        tokens,
        tokens,
        Some(&admin),
        Some("{\"name\":\"a\\u0007\",\"scope\":\"read\"}"),
        400,
    )
    .await;

    let revoke = "/v1/tokens/{id}";
    let created_id = created.body_json()["id"].as_i64().expect("id");
    c.expect(
        socket,
        "DELETE",
        revoke,
        &format!("/v1/tokens/{created_id}"),
        Some(&admin),
        None,
        200,
    )
    .await;
    c.expect(socket, "DELETE", revoke, "/v1/tokens/999999", Some(&admin), None, 404).await;
    c.expect(socket, "DELETE", revoke, "/v1/tokens/abc", Some(&admin), None, 400).await;

    let settings = "/v1/settings";
    c.expect(socket, "GET", settings, settings, Some(&admin), None, 200).await;
    let patch = |body: Value| body.to_string();
    c.expect(
        socket,
        "PATCH",
        settings,
        settings,
        Some(&admin),
        Some(&patch(json!({ "capture": { "jpeg_quality": 95 } }))),
        200,
    )
    .await;
    c.expect(
        socket,
        "PATCH",
        settings,
        settings,
        Some(&admin),
        Some(&patch(json!({ "capture": { "jpeg_quality": 96 } }))),
        400,
    )
    .await;
    c.expect(
        socket,
        "PATCH",
        settings,
        settings,
        Some(&admin),
        Some(&patch(json!({ "capture": { "jpeg_quality": 29 } }))),
        400,
    )
    .await;
    c.expect(
        socket,
        "PATCH",
        settings,
        settings,
        Some(&admin),
        Some(&patch(json!({ "retention": { "keep_days": 3650 } }))),
        409,
    )
    .await;
    c.expect(
        socket,
        "PATCH",
        settings,
        settings,
        Some(&admin),
        Some(&patch(json!({ "confirm_weaken": true, "retention": { "keep_days": 3650 } }))),
        200,
    )
    .await;
    c.expect(
        socket,
        "PATCH",
        settings,
        settings,
        Some(&admin),
        Some(&patch(json!({ "capture": { "monitors": "all" } }))),
        200,
    )
    .await;
    c.expect(
        socket,
        "PATCH",
        settings,
        settings,
        Some(&admin),
        Some(&patch(json!({ "capture": { "monitors": ["1"] } }))),
        200,
    )
    .await;
    c.expect(
        socket,
        "PATCH",
        settings,
        settings,
        Some(&admin),
        Some(&patch(json!({ "capture": { "monitors": "some" } }))),
        400,
    )
    .await;
    c.expect(
        socket,
        "PATCH",
        settings,
        settings,
        Some(&admin),
        Some(&patch(json!({ "telemetry": true }))),
        400,
    )
    .await;

    // Audio (Prompt 12): the enable flow in order, then each control. A
    // separate admin token keeps this phase inside the per-token rate limit.
    let audio_admin = make("contract-audio", "admin").await;
    let audio_control = make("contract-audio-control", "control").await;
    let c = &mut contract;
    for path in ["/v1/audio", "/v1/audio/jurisdictions", "/v1/audio/permissions"] {
        c.expect(socket, "GET", path, path, Some(&read), None, 200).await;
    }
    let enable = "/v1/audio/enable";
    c.expect(socket, "POST", enable, enable, Some(&audio_admin), Some("{}"), 409).await;
    let steps: [(&str, &str); 4] = [
        (
            "/v1/audio/consent",
            r#"{"jurisdiction":"US-CA","mode":"meetings_only","understood":true,"text_version":1,"confirm_always":false}"#,
        ),
        ("/v1/audio/permissions/request", r#"{"kind":"microphone"}"#),
        ("/v1/audio/models/install", "{}"),
        (enable, "{}"),
    ];
    let (consent_path, consent_body) = steps[0];
    c.expect(
        socket,
        "POST",
        consent_path,
        consent_path,
        Some(&audio_admin),
        Some(consent_body),
        200,
    )
    .await;
    let preview = "/v1/audio/preview";
    c.expect(socket, "POST", preview, preview, Some(&audio_admin), Some("{}"), 200).await;
    for (path, body) in steps.into_iter().skip(1) {
        c.expect(socket, "POST", path, path, Some(&audio_admin), Some(body), 200).await;
    }
    let consents = "/v1/audio/consents";
    let acks = c.expect(socket, "GET", consents, consents, Some(&audio_admin), None, 200).await;
    assert!(acks.body_json()["acks"].as_array().is_some_and(|rows| !rows.is_empty()));
    let admin_steps: [(&str, &str); 3] = [
        ("/v1/audio/mode", r#"{"mode":"mic_only","confirm_always":false}"#),
        (
            "/v1/audio/jurisdiction",
            r#"{"jurisdiction":"US-NY","understood":true,"text_version":1}"#,
        ),
        ("/v1/audio/meeting-notice", r#"{"level":"always_ask"}"#),
    ];
    for (path, body) in admin_steps {
        c.expect(socket, "POST", path, path, Some(&audio_admin), Some(body), 200).await;
    }
    let mute = "/v1/audio/mute";
    c.expect(socket, "POST", mute, mute, Some(&audio_control), Some(r#"{"muted":true}"#), 200)
        .await;
    let decision = "/v1/meetings/current/decision";
    let ok = r#"{"decision":"recording_ok"}"#;
    c.expect(socket, "POST", decision, decision, Some(&audio_control), Some(ok), 200).await;
    // Cloud speech to text for this meeting (P2-14), and for a meeting that
    // is no longer the current one.
    let cloud_stt = "/v1/meetings/current/cloud-stt";
    let on = r#"{"meeting":3,"enabled":true,"warning_acknowledged":true}"#;
    let sent =
        c.expect(socket, "POST", cloud_stt, cloud_stt, Some(&audio_admin), Some(on), 200).await;
    assert_eq!(sent.body_json()["enabled"], true);
    let stale = r#"{"meeting":2,"enabled":true,"warning_acknowledged":true}"#;
    let refused =
        c.expect(socket, "POST", cloud_stt, cloud_stt, Some(&audio_admin), Some(stale), 409).await;
    assert_eq!(refused.body_json()["cloud_code"], "meeting_changed");
    let disable = "/v1/audio/disable";
    c.expect(socket, "POST", disable, disable, Some(&audio_admin), Some("{}"), 200).await;

    // Meetings, transcripts, playback, overrides, and speakers (Prompt 13).
    // `read_audio` reads; a Phase 0 read token naming audio is 403.
    let audio_read = make("contract-audio-read", "read,read_audio").await;
    let meetings_control = make("contract-meetings", "control").await;
    let speakers_admin = make("contract-speakers", "admin").await;
    let c = &mut contract;
    for (template, path) in [
        ("/v1/meetings", "/v1/meetings"),
        ("/v1/meetings/{id}", "/v1/meetings/1"),
        ("/v1/transcripts/search", "/v1/transcripts/search?q=alpha"),
        ("/v1/audio/chunks/{id}/stream", "/v1/audio/chunks/7/stream"),
        ("/v1/search", "/v1/search?q=alpha"),
    ] {
        c.expect(socket, "GET", template, path, Some(&audio_read), None, 200).await;
    }
    c.expect(socket, "GET", "/v1/meetings/{id}", "/v1/meetings/99", Some(&audio_read), None, 404)
        .await;
    let stream = "/v1/audio/chunks/{id}/stream";
    c.expect(socket, "GET", stream, "/v1/audio/chunks/99/stream", Some(&audio_read), None, 404)
        .await;
    // Without `read_audio`, naming audio searches the screen only.
    let audio_search = "/v1/search?q=alpha&sources=audio";
    let screen_only =
        c.expect(socket, "GET", "/v1/search", audio_search, Some(&read), None, 200).await;
    assert!(screen_only.body_json().get("transcripts").is_none());
    for path in ["/v1/meetings/start", "/v1/meetings/stop"] {
        c.expect(socket, "POST", path, path, Some(&meetings_control), Some("{}"), 200).await;
    }
    c.expect(socket, "GET", "/v1/speakers", "/v1/speakers", Some(&speakers_admin), None, 200).await;
    let speaker = "/v1/speakers/{id}";
    let label = r#"{"label":"Priya"}"#;
    c.expect(socket, "PATCH", speaker, "/v1/speakers/1", Some(&speakers_admin), Some(label), 200)
        .await;
    let merge = r#"{"keep":1,"merge":2}"#;
    let merge_path = "/v1/speakers/merge";
    c.expect(socket, "POST", merge_path, merge_path, Some(&speakers_admin), Some(merge), 200).await;
    c.expect(socket, "DELETE", speaker, "/v1/speakers/1", Some(&speakers_admin), None, 200).await;
    c.expect(socket, "DELETE", speaker, "/v1/speakers/1", Some(&speakers_admin), None, 404).await;
    let forget = "/v1/meetings/{id}/forget";
    c.expect(
        socket,
        "POST",
        forget,
        "/v1/meetings/1/forget",
        Some(&meetings_control),
        Some("{}"),
        200,
    )
    .await;
    // Meeting 3 is the runtime's meeting in progress.
    c.expect(
        socket,
        "POST",
        forget,
        "/v1/meetings/3/forget",
        Some(&meetings_control),
        Some("{}"),
        409,
    )
    .await;

    // Chat (Prompt 21): a session, a question answered over SSE by the echo
    // model, history, and deletes. A `read,chat` token: screen text only.
    let chat = make("contract-chat", "read,chat").await;
    let c = &mut contract;
    let sessions = "/v1/chat/sessions";
    let created = c.expect(socket, "POST", sessions, sessions, Some(&chat), None, 200).await;
    let session_id = created.body_json()["id"].as_i64().expect("session id");
    let session = format!("/v1/chat/sessions/{session_id}");
    let ask = "/v1/chat/sessions/{id}/messages";
    let asked = c
        .expect(
            socket,
            "POST",
            ask,
            &format!("{session}/messages"),
            Some(&chat),
            Some(r#"{"question":"what about alpha","utc_offset_minutes":-480}"#),
            200,
        )
        .await;
    let stream = asked.text();
    assert!(stream.contains("event: done"), "{stream}");
    for line in stream.lines().filter_map(|line| line.strip_prefix("data: ")) {
        let event: Value = serde_json::from_str(line).expect("event json");
        let kind = if event.get("message_id").is_some() {
            "ChatDoneEvent"
        } else if event.get("source_id").is_some() {
            "ChatCitationRef"
        } else if event.get("code").is_some() {
            "ChatErrorEvent"
        } else {
            "ChatTokenEvent"
        };
        c.validate_component(kind, &event, "chat stream event");
    }
    c.expect(socket, "GET", sessions, &format!("{sessions}?limit=5"), Some(&chat), None, 200).await;
    c.expect(socket, "GET", sessions, &format!("{sessions}?limit=0"), Some(&chat), None, 400).await;
    let detail = "/v1/chat/sessions/{id}";
    c.expect(socket, "GET", detail, &session, Some(&chat), None, 200).await;
    c.expect(socket, "GET", detail, "/v1/chat/sessions/999", Some(&chat), None, 404).await;
    let too_big = json!({ "question": "x".repeat(9_000) }).to_string();
    c.expect(socket, "POST", ask, &format!("{session}/messages"), Some(&chat), Some(&too_big), 413)
        .await;
    c.expect(socket, "DELETE", detail, &session, Some(&chat), None, 200).await;
    c.expect(socket, "DELETE", detail, &session, Some(&chat), None, 404).await;
    c.expect(socket, "DELETE", sessions, sessions, Some(&chat), None, 200).await;

    // Models and the pinned chat model.
    let models = c.expect(socket, "GET", "/v1/models", "/v1/models", Some(&admin), None, 200).await;
    assert_eq!(models.body_json()["models"][0]["id"], "embed-contract");
    assert!(models.body_json()["models"][0].get("path").is_none());
    c.expect(
        socket,
        "POST",
        "/v1/models/verify",
        "/v1/models/verify",
        Some(&admin),
        Some("{}"),
        200,
    )
    .await;
    let missing = "/v1/models/not-a-model";
    c.expect(socket, "DELETE", "/v1/models/{id}", missing, Some(&admin), None, 404).await;
    let removed = "/v1/models/embed-contract";
    c.expect(socket, "DELETE", "/v1/models/{id}", removed, Some(&admin), None, 200).await;
    c.expect(socket, "DELETE", "/v1/models/{id}", "/v1/models/Bad_Id", Some(&admin), None, 400)
        .await;
    let llm =
        c.expect(socket, "GET", "/v1/llm/models", "/v1/llm/models", Some(&read), None, 200).await;
    assert_eq!(llm.body_json()["models"][0]["name"], "contract-model:latest");
    let pin = format!(r#"{{"name":"contract-model:latest","digest":"{}"}}"#, "ab".repeat(32));
    c.expect(socket, "PUT", "/v1/llm/model", "/v1/llm/model", Some(&admin), Some(&pin), 200).await;
    let wrong = format!(r#"{{"name":"contract-model:latest","digest":"{}"}}"#, "cd".repeat(32));
    c.expect(socket, "PUT", "/v1/llm/model", "/v1/llm/model", Some(&admin), Some(&wrong), 409)
        .await;
    c.expect(socket, "PUT", "/v1/llm/model", "/v1/llm/model", Some(&admin), Some("{}"), 400).await;
    let manifest = c
        .expect(
            socket,
            "POST",
            "/v1/update/manifest",
            "/v1/update/manifest",
            Some(&admin),
            None,
            200,
        )
        .await;
    assert_eq!(manifest.body_json()["manifest"]["version"], "0.0.1");
    let package = r#"{"url":"https://github.com/o/r/releases/download/v0.0.1/A.app.tar.gz"}"#;
    let got = c
        .expect(
            socket,
            "POST",
            "/v1/update/package",
            "/v1/update/package",
            Some(&admin),
            Some(package),
            200,
        )
        .await;
    assert_eq!(got.body, b"package-bytes");
    let elsewhere = r#"{"url":"https://evil.example/A.app.tar.gz"}"#;
    c.expect(
        socket,
        "POST",
        "/v1/update/package",
        "/v1/update/package",
        Some(&admin),
        Some(elsewhere),
        503,
    )
    .await;
    let plain = r#"{"url":"http://github.com/A.app.tar.gz"}"#;
    c.expect(
        socket,
        "POST",
        "/v1/update/package",
        "/v1/update/package",
        Some(&admin),
        Some(plain),
        400,
    )
    .await;
    let status = c
        .expect(socket, "GET", "/v1/egress/status", "/v1/egress/status", Some(&admin), None, 200)
        .await;
    assert_eq!(status.body_json(), serde_json::json!({"offline": true, "stopped": false}));
    let stopped = c
        .expect(
            socket,
            "POST",
            "/v1/egress/panic-stop",
            "/v1/egress/panic-stop",
            Some(&admin),
            None,
            200,
        )
        .await;
    assert_eq!(stopped.body_json(), serde_json::json!({"offline": true, "stopped": true}));
    let online = c
        .expect(
            socket,
            "POST",
            "/v1/egress/offline",
            "/v1/egress/offline",
            Some(&admin),
            Some(r#"{"on":false}"#),
            200,
        )
        .await;
    assert_eq!(online.body_json(), serde_json::json!({"offline": false, "stopped": false}));
    c.expect(
        socket,
        "POST",
        "/v1/egress/offline",
        "/v1/egress/offline",
        Some(&admin),
        Some(r#"{"on":"no"}"#),
        400,
    )
    .await;
    c.expect(
        socket,
        "POST",
        "/v1/egress/offline",
        "/v1/egress/offline",
        Some(&admin),
        Some(r#"{"on":true}"#),
        200,
    )
    .await;
    let ledger = c
        .expect(
            socket,
            "GET",
            "/v1/egress/ledger",
            "/v1/egress/ledger?purpose=model_download",
            Some(&admin),
            None,
            200,
        )
        .await;
    let entries = ledger.body_json()["entries"].as_array().cloned().unwrap_or_default();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["host"], "huggingface.co");
    c.expect(
        socket,
        "GET",
        "/v1/egress/ledger",
        "/v1/egress/ledger?purpose=x",
        Some(&admin),
        None,
        400,
    )
    .await;
    cloud_routes(c, socket, &admin, &desktop_bearer).await;
    // The update and egress calls above spend most of the admin token's
    // burst; let it refill so the websocket below is not rate limited.
    tokio::time::sleep(Duration::from_millis(
        1_000 * u64::from(aftersight_api::RATE_BURST) / u64::from(RATE_PER_SECOND),
    ))
    .await;
    let install = install_progress(socket, &admin, "/v1/models/embed-contract/install").await;
    c.record_upgrade("POST", "/v1/models/{id}/install");
    c.validate_component("ModelInstallEvent", &install, "install progress");
    assert_eq!(install["phase"], "installed");
    assert!(install.get("code").is_none());

    // Scope sweep, driven by the route table: no token is 401 everywhere, and
    // a token one scope too low is 403. This checks `x-aftersight-scope`.
    // There are more routes than the anonymous burst, so the sweep goes at
    // the sustained rate instead of raising the limit.
    let pace = std::time::Duration::from_millis(1_000 / u64::from(RATE_PER_SECOND) + 10);
    for spec in ROUTES {
        let Some(scope) = spec.scope else {
            continue;
        };
        tokio::time::sleep(pace).await;
        let path = spec.path.replace("{id}", "1");
        let method = spec.method.as_str();
        let body = (method != "GET").then_some("{}");
        let bootstrap = operation_flag(spec, "x-aftersight-local-bootstrap");
        if bootstrap {
            // A same-uid peer on the Unix socket may create a token without a
            // bearer. TCP still requires one.
            let port = world.port;
            let headers = format!("Host: 127.0.0.1:{port}\r\nContent-Type: application/json");
            c.expect_tcp(port, method, spec.path, &headers, "{}", 401).await;
        } else {
            c.expect(socket, method, spec.path, &path, None, body, 401).await;
        }
        let lower = match scope.as_str() {
            // `read` does not include `read_audio` (ADR 0026).
            "control" | "read_audio" | "chat" => Some(&read_sweep),
            "admin" => Some(&control_sweep),
            _ => None,
        };
        if let Some(lower) = lower {
            c.expect(socket, method, spec.path, &path, Some(lower), body, 403).await;
        }
    }

    // TCP defenses.
    let port = world.port;
    c.expect_tcp(
        port,
        "GET",
        "/v1/health",
        &format!("Host: evil.example:{port}\r\nAuthorization: Bearer {read}"),
        "",
        421,
    )
    .await;
    c.expect_tcp(port, "GET", "/v1/health", &format!("Host: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {read}"), "", 403).await;
    c.expect_tcp(
        port,
        "POST",
        "/v1/capture/pause",
        &format!(
            "Host: 127.0.0.1:{port}\r\nContent-Type: text/plain\r\nAuthorization: Bearer {control}"
        ),
        "{}",
        415,
    )
    .await;
    c.expect_tcp(
        port,
        "GET",
        "/v1/health",
        &format!("Host: localhost:{port}\r\nAuthorization: Bearer {read}"),
        "",
        200,
    )
    .await;

    // Rate limit. Ping shares the anonymous bucket, so this is the last step.
    let mut limited = false;
    for _ in 0..80 {
        let reply = call(socket, "GET", "/v1/ping", None, None).await;
        c.check("GET", "/v1/ping", &reply);
        if reply.status == 429 {
            limited = true;
            break;
        }
    }
    assert!(limited, "the anonymous rate limit never tripped");

    contract.assert_complete();
    contract.assert_no_voiceprints();
    world.stop().await;
}

/// Checks responses against the document and records which ones were seen.
struct Contract {
    doc: &'static Value,
    seen: BTreeSet<(String, u16)>,
    /// Every response body, to check that no voiceprint left the database.
    bodies: Vec<(String, Vec<u8>)>,
}

impl Contract {
    fn new() -> Self {
        Self { doc: openapi_document(), seen: BTreeSet::new(), bodies: Vec::new() }
    }

    #[allow(clippy::too_many_arguments)]
    async fn expect(
        &mut self,
        socket: &Path,
        method: &str,
        template: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
        status: u16,
    ) -> Reply {
        let reply = call(socket, method, path, token, body).await;
        assert_eq!(reply.status, status, "{method} {path}: {}", reply.text());
        self.check(method, template, &reply);
        reply
    }

    async fn expect_tcp(
        &mut self,
        port: u16,
        method: &str,
        template: &str,
        headers: &str,
        body: &str,
        status: u16,
    ) -> Reply {
        let request = format!(
            "{method} {template} HTTP/1.1\r\n{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.expect("tcp");
        let reply = exchange(&mut stream, &request).await;
        assert_eq!(reply.status, status, "TCP {method} {template}: {}", reply.text());
        self.check(method, template, &reply);
        reply
    }

    /// The status is documented, and the body matches the documented schema.
    fn check(&mut self, method: &str, template: &str, reply: &Reply) {
        let pointer = pointer_for(method, template);
        let operation = self
            .doc
            .pointer(&pointer)
            .unwrap_or_else(|| panic!("{method} {template} is not in the document"));
        let status = reply.status.to_string();
        let response = operation["responses"].get(&status).unwrap_or_else(|| {
            panic!("{method} {template} returned undocumented status {status}: {}", reply.text())
        });
        let content = response.get("content").and_then(Value::as_object);
        match content {
            None => assert!(reply.body.is_empty(), "{method} {template} {status} has a body"),
            Some(content) => {
                let media = reply
                    .content_type()
                    .unwrap_or_else(|| panic!("{method} {template} {status} has no content type"));
                let documented = content.get(media).unwrap_or_else(|| {
                    panic!("{method} {template} {status} returned undocumented {media}")
                });
                if media == "application/json" {
                    let what = format!("{method} {template} {status}");
                    self.validate(&documented["schema"], &reply.body_json(), &what);
                } else {
                    assert!(!reply.body.is_empty(), "{method} {template} {status} is empty");
                }
            }
        }
        self.bodies.push((format!("{method} {template} {status}"), reply.body.clone()));
        self.seen.insert((pointer, reply.status));
    }

    /// Testing P1-10 item 5: no response (API, MCP, or the export endpoint
    /// the CLI exports through) holds a float array longer than 32 values,
    /// the seeded voiceprints' marker value, or their raw bytes.
    fn assert_no_voiceprints(&self) {
        // The scan would see a voiceprint printed as JSON or Debug.
        let printed = serde_json::to_string(&voiceprint(1)).expect("json");
        assert_eq!(longest_float_run(&printed), 512);
        assert!(printed.contains("0.7312"));
        // Raw bytes of both seeded voiceprints (speakers 1 and 2).
        let needles: Vec<Vec<u8>> = [1, 2]
            .iter()
            .map(|speaker| {
                let raw: Vec<u8> =
                    voiceprint(*speaker).iter().flat_map(|value| value.to_le_bytes()).collect();
                raw[64..96].to_vec()
            })
            .collect();
        let mut scanned = 0;
        for (what, body) in &self.bodies {
            let text = String::from_utf8_lossy(body);
            let run = longest_float_run(&text);
            assert!(run <= 32, "{what}: a run of {run} floats");
            assert!(!text.contains("0.7312"), "{what}: a voiceprint value");
            for needle in &needles {
                let found = body.windows(needle.len()).any(|window| window == needle.as_slice());
                assert!(!found, "{what}: raw voiceprint bytes");
            }
            scanned += body.len();
        }
        println!("voiceprint scan: {} responses, {scanned} bytes, none found", self.bodies.len());
    }

    fn record_upgrade(&mut self, method: &str, template: &str) {
        let pointer = pointer_for(method, template);
        assert!(self.doc.pointer(&format!("{pointer}/responses/101")).is_some());
        self.seen.insert((pointer, 101));
    }

    fn validate_component(&self, name: &str, instance: &Value, what: &str) {
        self.validate(&json!({ "$ref": format!("#/components/schemas/{name}") }), instance, what);
    }

    fn validate(&self, schema: &Value, instance: &Value, what: &str) {
        // The document's components sit beside the schema, so `#/components/...`
        // references resolve inside this one root and nothing is fetched.
        let root = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "components": self.doc["components"],
            "allOf": [schema],
        });
        let validator = jsonschema::validator_for(&root)
            .unwrap_or_else(|err| panic!("{what}: the schema does not compile: {err}"));
        let errors: Vec<String> = validator
            .iter_errors(instance)
            .map(|err| format!("{err} at {}", err.instance_path()))
            .collect();
        assert!(
            errors.is_empty(),
            "{what} does not match its schema:\n{}\n{instance:#}",
            errors.join("\n")
        );
    }

    /// Every operation returned its documented success status at least once,
    /// and the error statuses this test can provoke were each checked.
    fn assert_complete(&self) {
        // Count from the document, not the route table, so the total cannot
        // shrink with ROUTES.
        let mut covered = 0_usize;
        let mut total = 0_usize;
        let mut missing = Vec::new();
        for (path, item) in self.doc["paths"].as_object().expect("paths") {
            for (method, operation) in item.as_object().expect("path item") {
                let Some(responses) = operation.get("responses").and_then(Value::as_object) else {
                    continue;
                };
                total += 1;
                let success = responses
                    .keys()
                    .filter_map(|status| status.parse::<u16>().ok())
                    .find(|status| *status < 300)
                    .expect("a success status");
                let statuses: Vec<u16> = self
                    .seen
                    .iter()
                    .filter(|(pointer, _)| *pointer == pointer_for(method, path))
                    .map(|(_, status)| *status)
                    .collect();
                if statuses.contains(&success) {
                    covered += 1;
                } else {
                    missing.push(format!("{} {path}", method.to_ascii_uppercase()));
                }
                println!(
                    "  {:<7}{path:<26} statuses checked {statuses:?}",
                    method.to_ascii_uppercase()
                );
            }
        }
        assert_eq!(total, ROUTES.len(), "the document and the route table disagree");
        let percent = covered * 100 / total.max(1);
        println!("operations covered: {covered}/{total} ({percent}%)");
        assert!(missing.is_empty(), "never returned their success status: {missing:?}");
        let statuses: BTreeSet<u16> = self.seen.iter().map(|(_, status)| *status).collect();
        for status in [400, 401, 403, 404, 409, 413, 415, 421, 429] {
            assert!(statuses.contains(&status), "no response with status {status} was checked");
        }
    }
}

fn operation_flag(spec: &aftersight_api::RouteSpec, extension: &str) -> bool {
    openapi_document()
        .pointer(&operation_pointer(spec))
        .and_then(|operation| operation.get(extension))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn pointer_for(method: &str, template: &str) -> String {
    let escaped = template.replace('~', "~0").replace('/', "~1");
    format!("/paths/{escaped}/{}", method.to_ascii_lowercase())
}

/// An audio platform that grants everything, and a runtime with a meeting
/// in progress: enough for each audio operation to answer its success status.
struct ContractAudio;

/// Accepts every switch for the current meeting.
struct ContractCloudStt;

impl aftersight_api::MeetingCloudSttControl for ContractCloudStt {
    fn state(
        &self,
        meeting: CurrentMeeting,
    ) -> CatalogFuture<
        '_,
        Result<aftersight_api::MeetingCloudStt, aftersight_api::MeetingCloudSttError>,
    > {
        Box::pin(async move { Ok(contract_cloud_stt(meeting.id, false)) })
    }

    fn set(
        &self,
        meeting: CurrentMeeting,
        enabled: bool,
        _warning_acknowledged: bool,
        _actor: Option<aftersight_core::TokenId>,
    ) -> CatalogFuture<
        '_,
        Result<aftersight_api::MeetingCloudStt, aftersight_api::MeetingCloudSttError>,
    > {
        Box::pin(async move { Ok(contract_cloud_stt(meeting.id, enabled)) })
    }
}

fn contract_cloud_stt(meeting: i64, enabled: bool) -> aftersight_api::MeetingCloudStt {
    aftersight_api::MeetingCloudStt {
        meeting,
        provider: Some(aftersight_api::CloudSttProviderInfo {
            id: 1,
            kind: "stt_deepgram".to_owned(),
            name: "Deepgram".to_owned(),
        }),
        enabled,
        available: true,
        unavailable: None,
        warning_acknowledged: true,
        warning: Some(aftersight_api::cloud_stt_warning("Deepgram")),
        consent_message: Some(aftersight_api::cloud_consent_message("Deepgram")),
    }
}

impl AudioPlatform for ContractAudio {
    fn grants(&self) -> AudioGrants {
        AudioGrants { microphone: MicGrant::Authorized, system_audio: SystemAudioGrant::Requested }
    }
    fn request(
        &self,
        _kind: AudioPermissionKind,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AudioGrants> + Send + '_>> {
        Box::pin(async move { self.grants() })
    }
    fn models_ready(&self, _stt_model: &str) -> bool {
        true
    }
    fn install_models(
        &self,
        _stt_model: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async { true })
    }
}

impl AudioRuntime for ContractAudio {
    fn set_muted(&self, _muted: bool, _actor: Option<aftersight_core::TokenId>) {}
    fn meeting(&self) -> Option<CurrentMeeting> {
        Some(CurrentMeeting { id: 3, notice_required: true, consented: false })
    }
    fn recording_ok(&self, _actor: Option<aftersight_core::TokenId>) -> Option<i64> {
        Some(3)
    }
    fn dont_record(
        &self,
        _actor: Option<aftersight_core::TokenId>,
    ) -> Option<MeetingDecisionResult> {
        Some(MeetingDecisionResult {
            meeting: 3,
            deleted_chunks: 0,
            deleted_transcripts: 0,
            shredded_segments: 0,
        })
    }
    fn start_meeting(&self, _actor: Option<aftersight_core::TokenId>) -> Option<i64> {
        Some(3)
    }
    fn stop_meeting(&self, _actor: Option<aftersight_core::TokenId>) -> Option<i64> {
        Some(3)
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn parse(raw: &[u8]) -> Self {
        let split = raw.windows(4).position(|window| window == b"\r\n\r\n").expect("headers");
        let head = std::str::from_utf8(&raw[..split]).expect("ascii head");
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
        Self { status, headers, body }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    fn content_type(&self) -> Option<&str> {
        self.header("content-type").map(|value| value.split(';').next().unwrap_or("").trim())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn body_json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|err| panic!("not JSON ({err}): {}", self.text()))
    }
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line_end = raw.windows(2).position(|window| window == b"\r\n").expect("chunk size");
        let size_text = std::str::from_utf8(&raw[..line_end]).expect("hex");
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
    }
    request.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()));
    let mut stream = connect_ipc(socket).await;
    exchange(&mut stream, &request).await
}

async fn exchange<S>(stream: &mut S, request: &str) -> Reply
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // A rejected large body may close the socket before the write finishes.
    let _ = stream.write_all(request.as_bytes()).await;
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut raw)).await;
    Reply::parse(&raw)
}

/// `POST /v1/models/{id}/install` as a websocket and returns the first text frame.
/// Previews, grants and the budget (P2-12): every route's success, the
/// desktop-only refusals, a stale hash and a bound grant.
async fn cloud_routes(c: &mut Contract, socket: &Path, admin: &str, desktop: &str) {
    // The calls before this spend the admin token's burst; let it refill.
    tokio::time::sleep(Duration::from_millis(
        1_000 * u64::from(aftersight_api::RATE_BURST) / u64::from(RATE_PER_SECOND),
    ))
    .await;
    let list =
        c.expect(socket, "GET", "/v1/previews", "/v1/previews", Some(desktop), None, 200).await;
    assert_eq!(list.body_json()["ids"], json!([1, 2]));
    let one = "/v1/previews/{id}";
    let shown = c.expect(socket, "GET", one, "/v1/previews/1", Some(desktop), None, 200).await;
    assert_eq!(shown.body_json()["payload_sha256"], sha_hex(CONTRACT_PAYLOAD));
    c.expect(socket, "GET", one, "/v1/previews/9", Some(desktop), None, 404).await;
    let trim = "/v1/previews/{id}/trim";
    let trimmed = c
        .expect(
            socket,
            "POST",
            trim,
            "/v1/previews/1/trim",
            Some(desktop),
            Some(r#"{"removed_items":[2]}"#),
            200,
        )
        .await;
    assert_eq!(trimmed.body_json()["payload_text"], CONTRACT_TRIMMED);
    let approve = "/v1/previews/{id}/approve";
    let stale =
        format!(r#"{{"removed_items":[2],"payload_sha256":"{}"}}"#, sha_hex(CONTRACT_PAYLOAD));
    let fresh =
        format!(r#"{{"removed_items":[2],"payload_sha256":"{}"}}"#, sha_hex(CONTRACT_TRIMMED));
    c.expect(socket, "POST", approve, "/v1/previews/1/approve", Some(admin), Some(&fresh), 403)
        .await;
    c.expect(socket, "POST", approve, "/v1/previews/1/approve", Some(desktop), Some(&stale), 409)
        .await;
    let approved = c
        .expect(socket, "POST", approve, "/v1/previews/1/approve", Some(desktop), Some(&fresh), 200)
        .await;
    assert_eq!(approved.body_json()["approved"], true);
    c.expect(socket, "POST", approve, "/v1/previews/1/approve", Some(desktop), Some(&fresh), 404)
        .await;
    let cancel = "/v1/previews/{id}/cancel";
    c.expect(socket, "POST", cancel, "/v1/previews/2/cancel", Some(admin), None, 403).await;
    let cancelled =
        c.expect(socket, "POST", cancel, "/v1/previews/2/cancel", Some(desktop), None, 200).await;
    assert_eq!(cancelled.body_json()["approved"], false);

    let grants = "/v1/cloud/grants";
    let grant = r#"{"purpose":"cloud_llm","provider_id":3,"data_classes":9,"max_requests":3,"max_bytes":100000,"expires_in_ms":86400000}"#;
    let too_long = r#"{"purpose":"cloud_llm","provider_id":3,"data_classes":9,"max_requests":3,"max_bytes":100000,"expires_in_ms":2592000001}"#;
    c.expect(socket, "POST", grants, grants, Some(admin), Some(grant), 403).await;
    c.expect(socket, "POST", grants, grants, Some(desktop), Some(too_long), 400).await;
    let created = c.expect(socket, "POST", grants, grants, Some(desktop), Some(grant), 200).await;
    assert_eq!(created.body_json()["max_requests"], 3);
    let listed = c.expect(socket, "GET", grants, grants, Some(admin), None, 200).await;
    assert_eq!(listed.body_json()["grants"].as_array().map(Vec::len), Some(1));
    let revoke = "/v1/cloud/grants/{id}";
    let revoked =
        c.expect(socket, "DELETE", revoke, "/v1/cloud/grants/1", Some(admin), None, 200).await;
    assert_eq!(revoked.body_json()["revoked"], true);
    c.expect(socket, "DELETE", revoke, "/v1/cloud/grants/5", Some(desktop), None, 404).await;
    let budget = c
        .expect(socket, "GET", "/v1/cloud/budget", "/v1/cloud/budget", Some(desktop), None, 200)
        .await;
    assert_eq!(budget.body_json()["limit_micro_usd"], 0);

    // Cloud chat providers (P2-13). The key is write-only.
    let providers = "/v1/cloud/providers";
    c.expect(
        socket,
        "POST",
        providers,
        providers,
        Some(admin),
        Some(r#"{"kind":"openai_compat","base_url":"http://x.example/v1"}"#),
        400,
    )
    .await;
    let created = c
        .expect(
            socket,
            "POST",
            providers,
            providers,
            Some(admin),
            Some(r#"{"kind":"anthropic"}"#),
            200,
        )
        .await;
    assert_eq!(created.body_json()["has_key"], false);
    let listed = c.expect(socket, "GET", providers, providers, Some(admin), None, 200).await;
    assert_eq!(listed.body_json()["providers"].as_array().map(Vec::len), Some(1));
    assert!(listed.body_json()["kinds"][0]["policy_urls"][0]
        .as_str()
        .is_some_and(|url| url.starts_with("https://")));
    let key = "/v1/cloud/providers/{id}/key";
    c.expect(
        socket,
        "PUT",
        key,
        "/v1/cloud/providers/1/key",
        Some(admin),
        Some(r#"{"key":"bad"}"#),
        400,
    )
    .await;
    let stored = c
        .expect(
            socket,
            "PUT",
            key,
            "/v1/cloud/providers/1/key",
            Some(admin),
            Some(r#"{"key":"contract-key-123456"}"#),
            200,
        )
        .await;
    assert!(!stored.text().contains("contract-key"), "the key came back");
    assert_eq!(stored.body_json()["provider"]["has_key"], true);
    let models = "/v1/cloud/providers/{id}/models";
    let listed = c
        .expect(socket, "GET", models, "/v1/cloud/providers/1/models", Some(admin), None, 200)
        .await;
    assert_eq!(listed.body_json()["models"], json!(["model-a", "model-b"]));
    c.expect(socket, "GET", models, "/v1/cloud/providers/9/models", Some(admin), None, 404).await;
    let model = "/v1/cloud/providers/{id}/model";
    c.expect(
        socket,
        "PUT",
        model,
        "/v1/cloud/providers/1/model",
        Some(admin),
        Some(r#"{"model":"model-z"}"#),
        400,
    )
    .await;
    let chosen = c
        .expect(
            socket,
            "PUT",
            model,
            "/v1/cloud/providers/1/model",
            Some(admin),
            Some(r#"{"model":"model-a"}"#),
            200,
        )
        .await;
    assert_eq!(chosen.body_json()["enabled"], true);
    let one = "/v1/cloud/providers/{id}";
    c.expect(socket, "DELETE", one, "/v1/cloud/providers/1", Some(admin), None, 200).await;
    c.expect(socket, "DELETE", one, "/v1/cloud/providers/1", Some(admin), None, 404).await;
}

async fn install_progress(socket: &Path, token: &str, path: &str) -> Value {
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
    );
    let mut stream = connect_ipc(socket).await;
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mut chunk = [0_u8; 4096];
        let read = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .expect("install websocket timed out")
            .expect("read");
        assert!(read > 0, "the install websocket closed early");
        raw.extend_from_slice(&chunk[..read]);
        let Some(split) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 101"), "{head}");
        assert!(!head.contains(&token.to_ascii_lowercase()), "the bearer was echoed");
        if let Some(payload) = text_frame(&raw[split + 4..]) {
            return serde_json::from_slice(&payload).expect("install event");
        }
    }
}

/// Opens `/v1/events` with the bearer as a subprotocol and returns the first text frame.
async fn websocket_first_message(socket: &Path, token: &str) -> Value {
    let request = format!(
        "GET /v1/events HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: aftersight, {token}\r\n\r\n"
    );
    let mut stream = connect_ipc(socket).await;
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mut chunk = [0_u8; 4096];
        let read = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .expect("websocket timed out")
            .expect("read");
        assert!(read > 0, "the websocket closed early");
        raw.extend_from_slice(&chunk[..read]);
        let Some(split) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 101"), "{head}");
        assert!(head.contains("sec-websocket-protocol: aftersight"), "{head}");
        assert!(!head.contains(&token.to_ascii_lowercase()), "the bearer was echoed");
        if let Some(payload) = text_frame(&raw[split + 4..]) {
            return serde_json::from_slice(&payload).expect("event json");
        }
    }
}

/// One complete unmasked server text frame, if the buffer holds it.
fn text_frame(frame: &[u8]) -> Option<Vec<u8>> {
    let (&first, rest) = frame.split_first()?;
    let (&second, rest) = rest.split_first()?;
    assert_eq!(first, 0x81, "expected a final text frame");
    let (len, rest) = match second & 0x7f {
        126 => {
            let bytes: [u8; 2] = rest.get(..2)?.try_into().ok()?;
            (usize::from(u16::from_be_bytes(bytes)), &rest[2..])
        }
        127 => panic!("unexpectedly large event"),
        len => (usize::from(len), rest),
    };
    rest.get(..len).map(<[u8]>::to_vec)
}

struct World {
    root: PathBuf,
    socket: PathBuf,
    port: u16,
    running: aftersight_api::RunningApi,
    db: CaptureDb,
}

impl World {
    async fn start() -> Self {
        let root = PathBuf::from(format!("/tmp/as-ct-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["data", "media", "config"] {
            fs::create_dir_all(root.join(dir)).expect("dir");
        }
        let master = MasterKey::generate().expect("rng");
        let secrets = WriterSecrets {
            media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class"),
            audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("phase 1 key class"),
            audit_key: derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class"),
        };
        let db = CaptureDb::open(
            &root.join("data"),
            &derive_key(&master, KeyClass::Db, b"").expect("phase 0 key class"),
            secrets,
            Arc::new(NopMediaCleanup),
            "0.1.0-contract",
            &SystemClock,
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("open");
        seed(&db, &root.join("media"), SystemClock.now_ms()).await;
        let mut deps = ApiDeps::local(
            db.reader().clone(),
            db.writer().clone(),
            derive_key(&master, KeyClass::TokenHmac, b"").expect("phase 0 key class"),
            Arc::new(SystemClock),
            health(),
        );
        let mut settings = Settings::default();
        settings.llm.enabled = true;
        settings.llm.model = Some("contract-model:latest".to_owned());
        settings.llm.model_digest = Some("ab".repeat(32));
        deps.settings = SettingsHandle::persisted(settings, root.join("config"));
        deps.media_dir = root.join("media");
        deps.chat = Some(Arc::new(EchoChat));
        deps.models = Some(Arc::new(ContractModels));
        deps.llm = Some(Arc::new(ContractLlm));
        deps.updates = Some(Arc::new(ContractUpdates));
        deps.egress = Some(Arc::new(ContractEgress::default()));
        deps.cloud = Some(Arc::new(ContractCloud::default()));
        deps.cloud_providers = Some(Arc::new(ContractProviders::default()));
        deps.meeting_cloud_stt = Some(Arc::new(ContractCloudStt));
        db.writer()
            .append_egress_ledger(aftersight_db::EgressLedgerWrite {
                ts: SystemClock.now_ms(),
                purpose: "model_download".to_owned(),
                host: "huggingface.co".to_owned(),
                bytes_out: 0,
                bytes_in: 1024,
                data_classes: 0,
                redaction_count: 0,
                pseudonym_count: 0,
                payload_sha256: Some(
                    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_owned(),
                ),
                approval: Some("system".to_owned()),
                outcome: "ok".to_owned(),
                private_gateway: false,
                provider_id: None,
                audio_ms: None,
            })
            .await
            .expect("ledger row");
        let token_key = derive_key(&master, KeyClass::TokenHmac, b"").expect("phase 0 key class");
        let session =
            issue_token(db.writer(), &token_key, &SystemClock, "cli-session-read", Scope::Read)
                .await
                .expect("session");
        let desktop = issue_token(db.writer(), &token_key, &SystemClock, "desktop", Scope::Admin)
            .await
            .expect("desktop");
        deps.sessions = SessionBearers::new([(Scope::Read, session.bearer().to_owned())])
            .with_desktop(desktop.bearer().to_owned());
        deps.onboarding = Some(Arc::new(FakeOnboarding::default()));
        deps.eraser = Some(Arc::new(FakeEraser));
        let audio = AudioControls::new(Some(Arc::new(ContractAudio)));
        audio.attach_runtime(Some(Arc::new(ContractAudio)));
        deps.audio = audio;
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
        Self { root, socket, port, running, db }
    }

    async fn stop(self) {
        self.running.shutdown().await.expect("shutdown");
        drop(self.db);
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Chat with the echo model over one remembered frame (id 42, as seeded).
struct EchoChat;

impl aftersight_api::ChatBackend for EchoChat {
    fn engine(&self, _settings: &Settings) -> Option<Arc<aftersight_llm::AnswerEngine>> {
        use aftersight_llm::ask::testing::{EchoProvider, MemoryFrame, MemoryHistory};
        let history = MemoryHistory {
            frames: vec![MemoryFrame {
                id: 42,
                ts: SystemClock.now_ms() - 60_000,
                app: "Notes".to_owned(),
                bundle_id: "com.example.notes".to_owned(),
                text: "alpha plan".to_owned(),
                url: None,
            }],
            ..MemoryHistory::default()
        };
        aftersight_llm::AnswerEngine::new(
            Arc::new(EchoProvider::scripted("Alpha is the plan [F42].")),
            Arc::new(history),
            Arc::new(SystemClock),
            aftersight_llm::AskConfig::default(),
        )
        .ok()
        .map(Arc::new)
    }
}

/// Grants start off; a request grants that one. The first test capture stores
/// the seeded frame 42, later ones report an excluded app.
#[derive(Default)]
struct FakeOnboarding {
    grants: Mutex<(bool, bool)>,
    captures: AtomicU32,
}

impl Onboarding for FakeOnboarding {
    fn grants(&self) -> PermissionGrants {
        let (screen_recording, accessibility) = *self.grants.lock().expect("grants");
        PermissionGrants { screen_recording, accessibility }
    }

    fn request(&self, kind: PermissionKind) -> PermissionGrants {
        {
            let mut grants = self.grants.lock().expect("grants");
            match kind {
                PermissionKind::ScreenRecording => grants.0 = true,
                PermissionKind::Accessibility => grants.1 = true,
            }
        }
        self.grants()
    }

    fn test_capture(&self) -> Pin<Box<dyn Future<Output = TestCapture> + Send + '_>> {
        let first = self.captures.fetch_add(1, Ordering::Relaxed) == 0;
        Box::pin(async move {
            if first {
                TestCapture::stored(42)
            } else {
                TestCapture::skipped(TestCaptureReason::Excluded)
            }
        })
    }
}

/// Reports a full erase and erases nothing.
struct FakeEraser;

impl DataEraser for FakeEraser {
    fn erase(&self) -> Pin<Box<dyn Future<Output = Result<DeletedAll, EraseError>> + Send + '_>> {
        Box::pin(async {
            Ok(DeletedAll { key_destroyed: true, files_removed: true, restarting: true })
        })
    }
}

async fn seed(db: &CaptureDb, media: &Path, now: i64) {
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let segment = db.writer().segment_for(now).await.expect("segment");
    let opened = db.writer().open_segment_key(now).await.expect("key");
    let frame_id = FrameId::from_raw(42);
    let relative = format!("{}/{}.asm", segment.as_raw(), frame_id.as_raw());
    let path = media.join(&relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    encrypt_to_file(&opened.key, &opened.key_id, frame_id, Cursor::new(IMAGE), &path)
        .expect("seal");
    let frames = [
        (FrameId::from_raw(41), now - 1_000, Some("inbox"), None, "alpha old", TextSource::Ocr),
        (frame_id, now, Some("note"), Some(relative), "alpha new", TextSource::Ax),
        (FrameId::from_raw(43), now, None, Some("../outside.asm".to_owned()), "", TextSource::None),
    ];
    for (id, ts, title, media_path, text, source) in frames {
        let write = FrameWrite {
            id: Some(id),
            ts,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: title.map(str::to_owned),
            url: Some("https://example.com/".to_owned()),
            media_path,
            phash: None,
            text_source: source,
            redaction_count: 0,
            text: text.to_owned(),
        };
        db.writer().try_insert_frame(write).expect("queue").await.expect("reply").expect("insert");
    }
    seed_speakers(db, media, now).await;
    db.writer().flush_and_checkpoint().await.expect("flush");
}

/// A seeded voiceprint: 512 values that all print as 0.7312..., distinct per
/// speaker.
fn voiceprint(speaker: u8) -> Vec<f32> {
    (0_u16..512).map(|index| 0.7312 + f32::from(speaker) * 1e-5 + f32::from(index) * 1e-7).collect()
}

/// An audio chunk whose transcript names two speakers, with voiceprints,
/// so every route runs against a database that holds biometric data.
async fn seed_speakers(db: &CaptureDb, media: &Path, now: i64) {
    let writer = db.writer();
    let hash = "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
    let device = writer.upsert_audio_device(hash, "mic", now).await.expect("device");
    // Meeting 1, which the meeting routes read and forget.
    let meeting = writer
        .start_meeting(MeetingStart {
            app_bundle_id: Some("us.zoom.xos".to_owned()),
            title: Some("Contract sync".to_owned()),
            started_at: now - 6_000,
            reason: MeetingReason::App,
            consent_ack_id: None,
        })
        .await
        .expect("meeting");
    let segment = writer.open_audio_segment_key(now).await.expect("audio segment").segment_id;
    let chunk = writer
        .try_insert_audio_chunk(AudioChunkWrite {
            id: AudioChunkId::from_raw(7),
            device_id: device,
            segment_id: segment,
            start_ts: now - 5_000,
            end_ts: now,
            media_path: format!("audio/contract/{}/7.asm", segment.as_raw()),
            vad_speech_ms: 4_000,
            meeting_id: Some(meeting.as_raw()),
            vad_spans: vec![(0, 4_000)],
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("chunk");
    let speaker = |ordinal: u32| ChunkSpeakerWrite {
        speaker: SpeakerRef::Scoped { scope: 0x00c0_ffee, ordinal },
        meeting: None,
        source: SpeakerSource::Mic,
        is_self: ordinal == 1,
        remembered: true,
        embedding: Some(voiceprint(u8::try_from(ordinal).expect("small"))),
    };
    let said = |offset: i64, text: &str, index: usize| TranscriptWrite {
        start_ts: now - 5_000 + offset,
        end_ts: now - 4_000 + offset,
        text: text.to_owned(),
        avg_logprob: Some(-0.2),
        redaction_count: 0,
        speaker: Some(index),
        speaker_confidence: Some(0.9),
    };
    writer
        .insert_transcript(ChunkTranscriptWrite {
            chunk,
            engine: "whisper",
            model_id: "whisper-small".to_owned(),
            segments: vec![
                said(0, "alpha from the first", 0),
                said(2_000, "alpha from the second", 1),
            ],
            speakers: vec![speaker(1), speaker(2)],
        })
        .await
        .expect("transcript");
    // The chunk's file, sealed as the recorder seals it. The bytes only need
    // the Ogg capture pattern here; the daemon's audio_api test streams real
    // Opus.
    let opened = writer.open_audio_chunk(AudioChunkId::from_raw(7)).await.expect("chunk key");
    let path = media.join(&opened.media_path);
    fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    let mut ogg = b"OggS".to_vec();
    ogg.resize(1_024, 0);
    encrypt_media_to_file(
        &opened.key.key,
        &opened.key.key_id,
        MediaObject::AudioChunk(AudioChunkId::from_raw(7)),
        Cursor::new(ogg),
        &path,
    )
    .expect("seal");
}

/// The longest run of decimal numbers in `text`: a printed float array.
fn longest_float_run(text: &str) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for token in text.split(|c: char| c.is_whitespace() || "[](),;{}\"".contains(c)) {
        if token.is_empty() {
            continue;
        }
        if token.contains('.') && token.parse::<f64>().is_ok() {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest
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

struct ContractModels;

impl ModelCatalog for ContractModels {
    fn list(&self) -> CatalogFuture<'_, Result<Vec<ModelCard>, ()>> {
        Box::pin(async {
            Ok(vec![ModelCard {
                id: "embed-contract".to_owned(),
                kind: "embed".to_owned(),
                version: "1".to_owned(),
                licence: "Apache-2.0".to_owned(),
                licence_allowed: true,
                min_ram_mb: 512,
                size_bytes: 1024,
                installed: false,
            }])
        })
    }

    fn install(
        &self,
        id: String,
        progress: mpsc::UnboundedSender<InstallTick>,
    ) -> CatalogFuture<'_, Result<(), CatalogError>> {
        Box::pin(async move {
            if id != "embed-contract" {
                return Err(CatalogError {
                    code: ModelErrorCode::NotInManifest,
                    message: "the model is not in the signed manifest",
                });
            }
            let _ =
                progress.send(InstallTick { phase: "installed", done_bytes: 4, total_bytes: 4 });
            Ok(())
        })
    }

    fn remove(&self, id: String) -> CatalogFuture<'_, Result<(), CatalogError>> {
        Box::pin(async move {
            if id == "embed-contract" {
                Ok(())
            } else {
                Err(CatalogError {
                    code: ModelErrorCode::NotInstalled,
                    message: "the model is not installed",
                })
            }
        })
    }
}

struct ContractLlm;

impl LlmCatalog for ContractLlm {
    fn list(&self, _settings: &Settings) -> CatalogFuture<'_, Result<Vec<LlmCard>, ()>> {
        Box::pin(async {
            Ok(vec![LlmCard {
                name: "contract-model:latest".to_owned(),
                digest: "ab".repeat(32),
                size: 10,
                family: Some("contract".to_owned()),
                parameter_size: None,
                quantization: None,
            }])
        })
    }
}

const CONTRACT_PAYLOAD: &str =
    r#"{"context":[{"item":1,"kind":"screen","text":"a"},{"item":2,"kind":"screen","text":"b"}]}"#;
const CONTRACT_TRIMMED: &str = r#"{"context":[{"item":1,"kind":"screen","text":"a"}]}"#;

fn sha_hex(text: &str) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// An in-memory provider store whose key check accepts any valid key.
#[derive(Default)]
struct ContractProviders {
    providers: Mutex<Vec<aftersight_api::CloudProviderView>>,
}

impl aftersight_api::CloudProviders for ContractProviders {
    fn list(
        &self,
    ) -> CatalogFuture<
        '_,
        Result<aftersight_api::CloudProviderList, aftersight_api::CloudProviderError>,
    > {
        Box::pin(async move {
            Ok(aftersight_api::CloudProviderList {
                providers: self.providers.lock().expect("lock").clone(),
                kinds: vec![aftersight_api::CloudProviderKindInfo {
                    kind: "anthropic".to_owned(),
                    name: "Anthropic".to_owned(),
                    suggested_model: Some("model-a".to_owned()),
                    policy_urls: vec!["https://provider.example/retention".to_owned()],
                }],
            })
        })
    }

    fn create(
        &self,
        request: aftersight_api::CloudProviderCreate,
    ) -> CatalogFuture<
        '_,
        Result<aftersight_api::CloudProviderView, aftersight_api::CloudProviderError>,
    > {
        Box::pin(async move {
            if request.base_url.as_deref().is_some_and(|url| !url.starts_with("https://")) {
                return Err(aftersight_api::CloudProviderError::Invalid(
                    "the base URL must be https",
                ));
            }
            let mut providers = self.providers.lock().expect("lock");
            let view = aftersight_api::CloudProviderView {
                id: i64::try_from(providers.len()).expect("small") + 1,
                kind: request.kind,
                base_url: "https://api.provider.example/v1".to_owned(),
                model: None,
                has_key: false,
                enabled: false,
                private_gateway: false,
                auth_header: "bearer".to_owned(),
                created_at: 1,
            };
            providers.push(view.clone());
            Ok(view)
        })
    }

    fn delete(
        &self,
        id: i64,
    ) -> CatalogFuture<'_, Result<bool, aftersight_api::CloudProviderError>> {
        Box::pin(async move {
            let mut providers = self.providers.lock().expect("lock");
            let before = providers.len();
            providers.retain(|provider| provider.id != id);
            Ok(providers.len() < before)
        })
    }

    fn set_key(
        &self,
        id: i64,
        key: zeroize::Zeroizing<String>,
    ) -> CatalogFuture<'_, Result<aftersight_api::CloudKeyStored, aftersight_api::CloudProviderError>>
    {
        Box::pin(async move {
            if key.len() < 8 {
                return Err(aftersight_api::CloudProviderError::Invalid("the key is not valid"));
            }
            let mut providers = self.providers.lock().expect("lock");
            let provider = providers
                .iter_mut()
                .find(|provider| provider.id == id)
                .ok_or(aftersight_api::CloudProviderError::Missing)?;
            provider.has_key = true;
            Ok(aftersight_api::CloudKeyStored { provider: provider.clone(), models: 2 })
        })
    }

    fn models(
        &self,
        id: i64,
    ) -> CatalogFuture<'_, Result<aftersight_api::CloudModelList, aftersight_api::CloudProviderError>>
    {
        Box::pin(async move {
            if !self.providers.lock().expect("lock").iter().any(|provider| provider.id == id) {
                return Err(aftersight_api::CloudProviderError::Missing);
            }
            Ok(aftersight_api::CloudModelList {
                models: vec!["model-a".to_owned(), "model-b".to_owned()],
                suggested: Some("model-a".to_owned()),
                priced: vec!["model-a".to_owned()],
            })
        })
    }

    fn set_model(
        &self,
        id: i64,
        model: String,
    ) -> CatalogFuture<
        '_,
        Result<aftersight_api::CloudProviderView, aftersight_api::CloudProviderError>,
    > {
        Box::pin(async move {
            if !["model-a", "model-b"].contains(&model.as_str()) {
                return Err(aftersight_api::CloudProviderError::Invalid(
                    "the provider does not list that model",
                ));
            }
            let mut providers = self.providers.lock().expect("lock");
            let provider = providers
                .iter_mut()
                .find(|provider| provider.id == id)
                .ok_or(aftersight_api::CloudProviderError::Missing)?;
            provider.model = Some(model);
            provider.enabled = provider.has_key;
            Ok(provider.clone())
        })
    }

    fn engine(
        &self,
        _settings: aftersight_api::Settings,
        _id: i64,
    ) -> CatalogFuture<
        '_,
        Result<(Arc<aftersight_llm::AnswerEngine>, String), aftersight_api::CloudProviderError>,
    > {
        Box::pin(async { Err(aftersight_api::CloudProviderError::NotConfigured) })
    }
}

/// Two waiting previews and an in-memory grant list, without a broker.
struct ContractCloud {
    waiting: Mutex<Vec<u64>>,
    grants: Mutex<Vec<aftersight_api::GrantView>>,
}

impl Default for ContractCloud {
    fn default() -> Self {
        Self { waiting: Mutex::new(vec![1, 2]), grants: Mutex::new(Vec::new()) }
    }
}

impl aftersight_api::CloudApprovals for ContractCloud {
    fn pending(&self) -> Vec<u64> {
        self.waiting.lock().expect("lock").clone()
    }

    fn preview(
        &self,
        id: u64,
        removed: &[u32],
    ) -> Result<aftersight_api::PreviewView, aftersight_api::CloudApprovalError> {
        if !self.waiting.lock().expect("lock").contains(&id) {
            return Err(aftersight_api::CloudApprovalError::Missing);
        }
        let text = match removed {
            [] => CONTRACT_PAYLOAD,
            [2] => CONTRACT_TRIMMED,
            _ => return Err(aftersight_api::CloudApprovalError::Invalid("no such item")),
        };
        let items = if removed.is_empty() { vec![1, 2] } else { vec![1] };
        Ok(aftersight_api::PreviewView {
            id,
            purpose: "cloud_llm".to_owned(),
            description: "Answer a chat question".to_owned(),
            provider: "Contract provider".to_owned(),
            payload_text: text.to_owned(),
            payload_sha256: sha_hex(text),
            data_classes: 1,
            items: items
                .into_iter()
                .map(|item| aftersight_api::PreviewItemView {
                    id: item,
                    kind: "screen".to_owned(),
                    bytes: 1,
                    redactions: 0,
                    pseudonyms: 0,
                    data_classes: 1,
                })
                .collect(),
            redaction_count: 0,
            pseudonym_count: 0,
            size: text.len() as u64,
            est_cost_micro_usd: 10,
            expires_at: SystemClock.now_ms() + 600_000,
        })
    }

    fn approve(
        &self,
        id: u64,
        removed: Vec<u32>,
        payload_sha256: String,
        _actor: Option<aftersight_core::TokenId>,
    ) -> CatalogFuture<'_, Result<(), aftersight_api::CloudApprovalError>> {
        Box::pin(async move {
            let view = self.preview(id, &removed)?;
            if view.payload_sha256 != payload_sha256 {
                return Err(aftersight_api::CloudApprovalError::Mismatch);
            }
            self.waiting.lock().expect("lock").retain(|waiting| *waiting != id);
            Ok(())
        })
    }

    fn cancel(
        &self,
        id: u64,
        _actor: Option<aftersight_core::TokenId>,
    ) -> CatalogFuture<'_, Result<(), aftersight_api::CloudApprovalError>> {
        Box::pin(async move {
            let mut waiting = self.waiting.lock().expect("lock");
            if !waiting.contains(&id) {
                return Err(aftersight_api::CloudApprovalError::Missing);
            }
            waiting.retain(|waiting| *waiting != id);
            Ok(())
        })
    }

    fn grants(
        &self,
    ) -> CatalogFuture<'_, Result<Vec<aftersight_api::GrantView>, aftersight_api::CloudApprovalError>>
    {
        Box::pin(async move { Ok(self.grants.lock().expect("lock").clone()) })
    }

    fn create_grant(
        &self,
        request: aftersight_api::GrantCreateRequest,
    ) -> CatalogFuture<'_, Result<aftersight_api::GrantView, aftersight_api::CloudApprovalError>>
    {
        Box::pin(async move {
            let mut grants = self.grants.lock().expect("lock");
            let now = SystemClock.now_ms();
            let view = aftersight_api::GrantView {
                id: i64::try_from(grants.len()).expect("small") + 1,
                purpose: request.purpose,
                provider_id: request.provider_id,
                data_classes: request.data_classes,
                max_requests: request.max_requests,
                max_bytes: request.max_bytes,
                used_requests: 0,
                used_bytes: 0,
                created_at: now,
                expires_at: now + request.expires_in_ms,
                revoked_at: None,
            };
            grants.push(view.clone());
            Ok(view)
        })
    }

    fn revoke_grant(
        &self,
        id: i64,
    ) -> CatalogFuture<'_, Result<bool, aftersight_api::CloudApprovalError>> {
        Box::pin(async move {
            let mut grants = self.grants.lock().expect("lock");
            let grant = grants
                .iter_mut()
                .find(|grant| grant.id == id)
                .ok_or(aftersight_api::CloudApprovalError::Missing)?;
            let revoked = grant.revoked_at.is_none();
            grant.revoked_at.get_or_insert(SystemClock.now_ms());
            Ok(revoked)
        })
    }

    fn budget(
        &self,
    ) -> CatalogFuture<'_, Result<aftersight_api::CloudBudget, aftersight_api::CloudApprovalError>>
    {
        Box::pin(async {
            Ok(aftersight_api::CloudBudget {
                month: 202_612,
                spent_micro_usd: 0,
                limit_micro_usd: 0,
            })
        })
    }
}

/// Offline mode and the kill switch without a broker.
#[derive(Default)]
struct ContractEgress(Mutex<(bool, bool)>);

impl ContractEgress {
    fn now(&self) -> aftersight_api::EgressState {
        let (online, stopped) = *self.0.lock().expect("lock");
        aftersight_api::EgressState { offline: !online, stopped }
    }
}

impl aftersight_api::EgressControl for ContractEgress {
    fn status(&self) -> aftersight_api::EgressState {
        self.now()
    }

    fn set_offline(
        &self,
        on: bool,
        _actor: Option<aftersight_core::TokenId>,
    ) -> CatalogFuture<'_, Result<aftersight_api::EgressState, aftersight_api::EgressControlError>>
    {
        Box::pin(async move {
            *self.0.lock().expect("lock") = (!on, false);
            Ok(self.now())
        })
    }

    fn panic_stop(
        &self,
        _actor: Option<aftersight_core::TokenId>,
    ) -> CatalogFuture<'_, aftersight_api::EgressState> {
        Box::pin(async move {
            *self.0.lock().expect("lock") = (false, true);
            self.now()
        })
    }
}

/// The update shim without a network: a manifest, a package, and the
/// broker's refusal for any other host.
struct ContractUpdates;

impl aftersight_api::UpdateSource for ContractUpdates {
    fn manifest(&self) -> CatalogFuture<'_, Result<Vec<u8>, aftersight_api::UpdateFetchError>> {
        Box::pin(async { Ok(br#"{"version":"0.0.1","platforms":{}}"#.to_vec()) })
    }

    fn package(
        &self,
        url: String,
    ) -> CatalogFuture<'_, Result<Vec<u8>, aftersight_api::UpdateFetchError>> {
        Box::pin(async move {
            if url.starts_with("https://github.com/") {
                Ok(b"package-bytes".to_vec())
            } else {
                Err(aftersight_api::UpdateFetchError {
                    code: "AS-EGRESS-003",
                    message: "the host is not allowed for this purpose",
                })
            }
        })
    }
}

/// Connects to the API endpoint `socket` through the platform transport: the
/// Unix socket on macOS and Linux, the named pipe derived from it on Windows.
async fn connect_ipc(socket: &std::path::Path) -> aftersight_platform::IpcStream {
    let dir = socket.parent().expect("runtime dir");
    let name = socket.file_name().and_then(|name| name.to_str()).expect("endpoint name");
    aftersight_platform::ipc(dir).connect(name).await.expect("connect")
}
