//! IPC tests on Tauri's mock runtime, with the app's real `tauri.conf.json`
//! and capability. Each call goes through the same ACL, argument decoding, and
//! command code as a call from the webview.
//!
//! The daemon socket does not exist unless a test starts one. A rejected input
//! therefore answers `invalid_input`; had validation been skipped, the same
//! call would answer `daemon_unavailable`.
//!
//! No test calls `open_link`, `open_login_items`, `enable_capture`,
//! `start_daemon`, or `stop_daemon` with valid input: those act on this Mac.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_desktop::daemon::Daemon;
use serde_json::{json, Value};
use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{get_ipc_response, mock_builder, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{App, WebviewWindow, WebviewWindowBuilder};

type Mock = tauri::test::MockRuntime;

fn app(socket: &Path) -> (App<Mock>, WebviewWindow<Mock>) {
    let app = aftersight_desktop::builder(mock_builder(), Arc::new(Daemon::new(socket.to_path_buf())))
        // The default macOS menu must be built on the main thread, which a
        // test thread is not; the tests need no menu.
        .enable_macos_default_menu(false)
        .build(tauri::generate_context!())
        .expect("app");
    let main = WebviewWindowBuilder::new(&app, "main", Default::default()).build().expect("main");
    (app, main)
}

fn missing_socket() -> PathBuf {
    PathBuf::from("/tmp/aftersight-ipc-test-no-daemon.sock")
}

fn call_from(
    window: &WebviewWindow<Mock>,
    url: &str,
    cmd: &str,
    body: Value,
) -> Result<Value, Value> {
    get_ipc_response(
        window,
        InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().expect("url"),
            body: InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.to_string(),
        },
    )
    .map(|body| body.deserialize::<Value>().expect("json"))
}

fn call(window: &WebviewWindow<Mock>, cmd: &str, body: Value) -> Result<Value, Value> {
    call_from(window, "tauri://localhost", cmd, body)
}

fn code(result: &Result<Value, Value>) -> &str {
    match result {
        Err(error) => error["code"].as_str().unwrap_or("<not a command error>"),
        Ok(_) => "<ok>",
    }
}

/// Serde refuses the arguments before the command runs.
fn refused_by_decoding(result: &Result<Value, Value>) -> bool {
    matches!(result, Err(Value::String(message)) if message.contains("invalid args"))
}

#[test]
fn invalid_frame_ids_are_rejected_before_the_daemon() {
    let (_app, main) = app(&missing_socket());
    for id in [json!(0), json!(-1), json!(i64::MIN)] {
        let result = call(&main, "get_frame", json!({ "id": id }));
        assert_eq!(code(&result), "invalid_input", "{id}: {result:?}");
    }
    for id in [
        json!("1"),
        json!(1.5),
        json!("../../etc/passwd"),
        json!(null),
        json!(9_223_372_036_854_775_808_u64),
    ] {
        let result = call(&main, "get_frame", json!({ "id": id }));
        assert!(refused_by_decoding(&result), "{id}: {result:?}");
    }
    // A valid id passes validation and reaches the (missing) daemon.
    assert_eq!(code(&call(&main, "get_frame", json!({ "id": 1 }))), "daemon_unavailable");
}

#[test]
fn oversized_strings_are_rejected() {
    let (_app, main) = app(&missing_socket());
    let cases = [
        ("search", json!({ "request": { "q": "a".repeat(513) } })),
        ("timeline", json!({ "request": { "q": "", "cursor": "c".repeat(513) } })),
        ("search", json!({ "request": { "q": "x", "app": "a".repeat(257) } })),
        ("search", json!({ "request": { "q": "line\u{0}break" } })),
        ("set_excluded_apps", json!({ "bundleIds": ["a".repeat(256)], "confirmWeaken": false })),
        (
            "set_excluded_apps",
            json!({ "bundleIds": (0..513).map(|i| format!("com.x{i}")).collect::<Vec<_>>(), "confirmWeaken": false }),
        ),
        ("set_excluded_apps", json!({ "bundleIds": ["com.ok; rm -rf ~"], "confirmWeaken": false })),
        (
            "set_pause_shortcut",
            json!({ "shortcut": format!("Ctrl+Alt+Shift+Super+{}", "F".repeat(40)) }),
        ),
        ("set_pause_shortcut", json!({ "shortcut": "Shift+P" })),
    ];
    for (cmd, body) in cases {
        let result = call(&main, cmd, body);
        assert_eq!(code(&result), "invalid_input", "{cmd}: {result:?}");
    }
    assert_eq!(
        code(&call(&main, "search", json!({ "request": { "q": "a".repeat(512) } }))),
        "daemon_unavailable"
    );
}

#[test]
fn negative_and_reversed_ranges_are_rejected() {
    let (_app, main) = app(&missing_socket());
    let cases = [
        ("search", json!({ "request": { "q": "x", "from": -1 } })),
        ("timeline", json!({ "request": { "q": "", "to": -5 } })),
        ("search", json!({ "request": { "q": "x", "from": 10, "to": 9 } })),
        ("search", json!({ "request": { "q": "x", "limit": 0 } })),
        ("search", json!({ "request": { "q": "x", "limit": 201 } })),
        ("pause", json!({ "minutes": 0 })),
        ("pause", json!({ "minutes": 10_081 })),
        ("forget_last", json!({ "minutes": 0 })),
        ("forget_last", json!({ "minutes": 1_441 })),
    ];
    for (cmd, body) in cases {
        let result = call(&main, cmd, body.clone());
        assert_eq!(code(&result), "invalid_input", "{cmd} {body}: {result:?}");
    }
    for (cmd, body) in [
        ("pause", json!({ "minutes": -15 })),
        ("forget_last", json!({ "minutes": -1 })),
        ("search", json!({ "request": { "q": "x", "limit": -1 } })),
        ("search", json!({ "request": { "q": "x", "extra": 1 } })),
        ("request_permission", json!({ "kind": "camera" })),
        ("open_link", json!({ "link": "https://evil.example" })),
        ("open_link", json!({ "link": "file:///etc/passwd" })),
    ] {
        let result = call(&main, cmd, body.clone());
        assert!(refused_by_decoding(&result), "{cmd} {body}: {result:?}");
    }
}

#[test]
fn new_screen_commands_validate_before_the_daemon() {
    let (_app, main) = app(&missing_socket());
    let day = 24 * 60 * 60 * 1_000_i64;
    let cases = [
        ("timeline_day", json!({ "from": -1, "to": 5 })),
        ("timeline_day", json!({ "from": 10, "to": 9 })),
        ("timeline_day", json!({ "from": 0, "to": 2 * day })),
        ("forget_range", json!({ "from": 0, "to": day + 1 })),
        ("forget_range", json!({ "from": 5, "to": 4 })),
        ("revoke_token", json!({ "id": 0 })),
        ("delete_all_data", json!({ "confirm": "delete all", "removeModels": false })),
        ("delete_all_data", json!({ "confirm": "DELETE ALL DATA", "removeModels": false })),
        ("update_privacy", json!({ "update": {}, "confirmWeaken": false })),
        ("update_privacy", json!({ "update": { "keep_days": 0 }, "confirmWeaken": false })),
        (
            "update_privacy",
            json!({ "update": { "max_storage_gb": 100_001 }, "confirmWeaken": false }),
        ),
        (
            "update_privacy",
            json!({ "update": { "excluded_window_title_patterns": ["x".repeat(257)] }, "confirmWeaken": false }),
        ),
        (
            "update_privacy",
            json!({ "update": { "excluded_window_title_patterns": ["a\u{7}b"] }, "confirmWeaken": false }),
        ),
        (
            "update_privacy",
            json!({ "update": { "mcp_excluded_bundle_ids": ["bad id"] }, "confirmWeaken": false }),
        ),
    ];
    for (cmd, body) in cases {
        let result = call(&main, cmd, body.clone());
        assert_eq!(code(&result), "invalid_input", "{cmd} {body}: {result:?}");
    }
    for (cmd, body) in [
        ("update_privacy", json!({ "update": { "scrub_level": "off" }, "confirmWeaken": false })),
        ("update_privacy", json!({ "update": { "unknown": 1 }, "confirmWeaken": false })),
        ("timeline_day", json!({ "from": "today", "to": 1 })),
    ] {
        let result = call(&main, cmd, body.clone());
        assert!(refused_by_decoding(&result), "{cmd} {body}: {result:?}");
    }
    assert_eq!(
        code(&call(&main, "timeline_day", json!({ "from": 0, "to": day }))),
        "daemon_unavailable"
    );
    assert_eq!(
        code(&call(&main, "forget_range", json!({ "from": 60_000, "to": 119_999 }))),
        "daemon_unavailable"
    );
    let apps = call(&main, "app_catalog", json!({})).expect("catalog needs no daemon");
    assert!(apps.as_array().is_some_and(|apps| !apps.is_empty()));
}

#[test]
fn update_commands_validate_and_never_install_an_unchecked_version() {
    let (_app, main) = app(&missing_socket());
    for version in ["", "1", "1.2", "v0.2.0", "0.2.0\n", &"9".repeat(65)] {
        let result = call(&main, "install_update", json!({ "version": version }));
        assert_eq!(code(&result), "invalid_input", "{version:?}: {result:?}");
    }
    let result = call(&main, "install_update", json!({ "version": 2 }));
    assert!(refused_by_decoding(&result), "{result:?}");
    // A well-formed version is still refused: no check has found it, so there
    // is no verified package to install.
    let result = call(&main, "install_update", json!({ "version": "9.9.9" }));
    assert_eq!(code(&result), "update", "{result:?}");
    // This build has no release key: the check refuses before any request.
    let result = call(&main, "check_for_update", json!({}));
    assert_eq!(code(&result), "update", "{result:?}");
}

#[test]
fn only_granted_commands_from_the_main_window_and_local_origin_run() {
    let (app, main) = app(&missing_socket());
    // Plugin commands the capability does not grant, and unknown commands.
    for cmd in [
        "plugin:shell|execute",
        "plugin:fs|read_text_file",
        "plugin:http|fetch",
        "plugin:process|exit",
        "plugin:global-shortcut|register",
        "plugin:webview|internal_toggle_devtools",
        "plugin:window|close",
        "no_such_command",
    ] {
        let result = call(&main, cmd, json!({}));
        assert!(result.is_err(), "{cmd} ran: {result:?}");
        assert_ne!(code(&result), "<ok>", "{cmd}");
    }
    // Event listening is granted.
    let listen = call(
        &main,
        "plugin:event|listen",
        json!({ "event": "health", "target": { "kind": "Any" }, "handler": 3 }),
    );
    assert!(listen.is_ok(), "{listen:?}");

    // The same granted command from another window, or a remote origin, is refused.
    let other =
        WebviewWindowBuilder::new(&app, "other", Default::default()).build().expect("other");
    let denied = call(&other, "get_status", json!({}));
    assert!(matches!(&denied, Err(Value::String(m)) if m.contains("not allowed")), "{denied:?}");
    let remote = call_from(&main, "https://evil.example", "get_status", json!({}));
    assert!(matches!(&remote, Err(Value::String(m)) if m.contains("not allowed")), "{remote:?}");

    // From the main window and the app origin it runs; with no daemon it says so.
    let status = call(&main, "get_status", json!({})).expect("status");
    assert_eq!(status["state"], "faulted");
}

/// A running test daemon (`aftersightd --test-api`), when the environment
/// names one. CI sets `AFTERSIGHT_TEST_DAEMON` after building it with
/// `--features test-keystore`; locally the test is skipped without it.
struct TestDaemon {
    child: Child,
    root: PathBuf,
}

impl TestDaemon {
    fn start() -> Option<Self> {
        let binary = std::env::var_os("AFTERSIGHT_TEST_DAEMON")?;
        let root = PathBuf::from(format!("/tmp/as-ipc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).expect("home");
        let child = Command::new(binary)
            .env_clear()
            .env("HOME", root.join("home"))
            .args(["--test-api", "--data-root", root.to_str().expect("utf8")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the test daemon");
        let daemon = Self { child, root };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !daemon.socket().exists() {
            assert!(Instant::now() < deadline, "the test daemon did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(200));
        Some(daemon)
    }

    fn socket(&self) -> PathBuf {
        // The test daemon runs with `--data-root`; on macOS its runtime
        // folder is `<root>/Library/Application Support/Aftersight/run`.
        self.root
            .join("Library/Application Support/Aftersight/run")
            .join(aftersight_api::SOCKET_NAME)
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn no_command_response_carries_a_bearer() {
    let Some(daemon) = TestDaemon::start() else {
        eprintln!("skipped: set AFTERSIGHT_TEST_DAEMON to an aftersightd built with test-keystore");
        return;
    };
    let (_app, main) = app(&daemon.socket());
    let calls = [
        ("get_status", json!({})),
        ("search", json!({ "request": { "q": "alpha" } })),
        ("timeline", json!({ "request": { "q": "" } })),
        ("get_frame", json!({ "id": 101 })),
        ("list_apps", json!({})),
        ("get_settings", json!({})),
        ("get_permissions", json!({})),
        ("request_permission", json!({ "kind": "screen_recording" })),
        ("run_test_capture", json!({})),
        ("pause", json!({ "minutes": 15 })),
        ("resume", json!({})),
        ("daemon_status", json!({})),
        ("get_health", json!({})),
        ("timeline_day", json!({ "from": 1_764_990_000_000_i64, "to": 1_765_050_000_000_i64 })),
        ("get_storage", json!({})),
        ("list_tokens", json!({})),
        ("get_privacy", json!({})),
        ("update_privacy", json!({ "update": { "keep_days": 30 }, "confirmWeaken": false })),
        ("forget_range", json!({ "from": 1_765_000_000_000_i64, "to": 1_765_000_059_999_i64 })),
        ("forget_last", json!({ "minutes": 1 })),
    ];
    let mut seen = String::new();
    for (cmd, body) in calls {
        let result = call(&main, cmd, body);
        let value = result.unwrap_or_else(|error| panic!("{cmd} failed: {error}"));
        seen.push_str(&value.to_string());
    }
    assert!(seen.contains("alpha quarterly plan"), "the calls reached the seeded daemon");
    assert!(seen.contains("\"name\":\"desktop\""), "the token list was returned, by name only");

    // The app's own token cannot be revoked from the app.
    let tokens = call(&main, "list_tokens", json!({})).expect("tokens");
    let desktop = tokens["tokens"]
        .as_array()
        .and_then(|list| list.iter().find(|token| token["name"] == "desktop"))
        .and_then(|token| token["id"].as_i64())
        .expect("desktop token");
    let refused = call(&main, "revoke_token", json!({ "id": desktop }));
    assert_eq!(code(&refused), "invalid_input", "{refused:?}");
    assert!(seen.contains("\"outcome\":\"stored\""), "the test capture stored a frame");
    for marker in ["as_admin_", "as_read_", "as_control_", "\"token\"", "Bearer"] {
        assert!(!seen.contains(marker), "a response contains {marker}");
    }
}
