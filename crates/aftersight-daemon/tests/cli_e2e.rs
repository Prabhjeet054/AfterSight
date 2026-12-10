//! The `aftersight` CLI against a real test daemon (`aftersightd --test-api`).
//!
//! The daemon runs the real API, database, secrets store, CLI sessions, and
//! start-failure records, with no capture and no keychain: its master key is a
//! file in a temporary root. It exists only in a `test-keystore` build, which a
//! release build refuses. Run with:
//!
//! ```text
//! cargo test -p aftersight-daemon -p aftersight-cli --features aftersight-daemon/test-keystore --test cli_e2e
//! ```
//!
//! `--json` output is pinned with insta snapshots in `tests/snapshots/`.

#![cfg(feature = "test-keystore")]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

const DAEMON: &str = env!("CARGO_BIN_EXE_aftersightd");
const BEARER_PREFIXES: [&str; 3] = ["as_read_", "as_control_", "as_admin_"];
/// The seeded frames are at 2025-12-06T05:46:40Z, +1 min, and +2 min.
const SEED_FROM: &str = "2025-12-06T05:46:00Z";
const SEED_TO: &str = "2025-12-06T05:50:00Z";

/// The `aftersight` binary from the same target directory, built once if needed.
fn cli_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin = Path::new(DAEMON).with_file_name("aftersight");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(cargo)
            // The same packages and features as the documented test command, so
            // feature resolution matches and this is a no-op, never a rebuild
            // that replaces the binary while another test process runs it.
            .args([
                "build",
                "--quiet",
                "-p",
                "aftersight-daemon",
                "-p",
                "aftersight-cli",
                "--features",
                "aftersight-daemon/test-keystore",
                "--bins",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .expect("cargo build");
        assert!(status.success(), "the aftersight CLI did not build");
        assert!(bin.is_file(), "{} is missing", bin.display());
        bin
    })
}

/// A temporary root under /tmp (socket paths must stay under 104 bytes).
struct Daemon {
    root: tempfile::TempDir,
    child: Option<Child>,
}

impl Daemon {
    fn new() -> Self {
        let root = tempfile::Builder::new().prefix("as-e2e-").tempdir_in("/tmp").expect("temp");
        fs::create_dir_all(root.path().join("home")).expect("home");
        Self { root, child: None }
    }

    fn started() -> Self {
        let mut daemon = Self::new();
        daemon.start();
        daemon
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn home(&self) -> PathBuf {
        self.root().join("home")
    }

    fn data_dir(&self) -> PathBuf {
        self.root().join("Library/Application Support/Aftersight")
    }

    fn runtime(&self) -> PathBuf {
        self.data_dir().join("run")
    }

    fn socket(&self) -> PathBuf {
        self.runtime().join("aftersight.sock")
    }

    fn daemon_command(&self, mode: &str) -> Command {
        let mut command = Command::new(DAEMON);
        command
            .env_clear()
            .env("HOME", self.home())
            .args([mode, "--data-root", self.root().to_str().expect("utf8")])
            .stdin(Stdio::null());
        command
    }

    fn spawn(&mut self) {
        let log = fs::File::create(self.root().join("daemon.log")).expect("log");
        let child = self
            .daemon_command("--test-api")
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn aftersightd");
        self.child = Some(child);
    }

    fn start(&mut self) {
        self.spawn();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.answers() {
            if let Some(status) =
                self.child.as_mut().and_then(|child| child.try_wait().ok().flatten())
            {
                panic!("aftersightd exited with {status}: {}", self.log());
            }
            assert!(Instant::now() < deadline, "aftersightd did not answer: {}", self.log());
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Runs `--test-api` to completion and expects it to fail to start.
    fn start_fails(&self) -> Output {
        let output = self.daemon_command("--test-api").output().expect("run aftersightd");
        assert!(!output.status.success(), "aftersightd started when it should not have");
        output
    }

    fn answers(&self) -> bool {
        ping(&self.socket())
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
            let deadline = Instant::now() + Duration::from_secs(15);
            while child.try_wait().expect("wait").is_none() {
                assert!(Instant::now() < deadline, "aftersightd did not stop");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root().join("daemon.log")).unwrap_or_default()
    }

    /// `aftersight` with a clean environment: only HOME and the socket.
    fn cli(&self) -> assert_cmd::Command {
        let mut command = assert_cmd::Command::new(cli_bin());
        command
            .env_clear()
            .env("HOME", self.home())
            .env("AFTERSIGHT_SOCKET", self.socket())
            .timeout(Duration::from_secs(60));
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cli().args(args).output().expect("run aftersight")
    }

    /// Audit rows as `(id, action, target, result)`, read with the test key.
    fn audit(&self) -> Vec<(i64, String, String, String)> {
        let output = self.daemon_command("--test-audit").output().expect("audit");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                let mut parts = line.splitn(4, '\t');
                let id = parts.next().expect("id").parse().expect("id");
                let mut next = || parts.next().unwrap_or_default().to_owned();
                (id, next(), next(), next())
            })
            .collect()
    }

    fn tamper_audit(&self) {
        let output = self.daemon_command("--test-tamper-audit").output().expect("tamper");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(pid) = fs::read_to_string(self.root().join("fake-launchd.pid")) {
            let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
        }
    }
}

fn ping(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let request = "GET /v1/ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply);
    reply.starts_with("HTTP/1.1 200")
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("exit code")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Exit 0 and one JSON object on stdout.
fn ok_json(output: &Output) -> Value {
    assert_eq!(code(output), 0, "stdout: {}\nstderr: {}", stdout(output), stderr(output));
    let text = stdout(output);
    assert_eq!(text.lines().count(), 1, "one line of JSON: {text}");
    serde_json::from_str(&text).expect("JSON")
}

/// `doctor --json` writes its report on stdout even when it exits non-zero.
fn doctor(daemon: &Daemon, expected_exit: i32) -> Value {
    let output = daemon.run(&["doctor", "--json"]);
    assert_eq!(
        code(&output),
        expected_exit,
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    serde_json::from_str(&stdout(&output)).expect("doctor JSON")
}

fn check<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["id"] == id)
        .unwrap_or_else(|| panic!("no {id} check in {report}"))
}

fn failing(report: &Value) -> Vec<String> {
    report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .filter(|check| check["status"] == "fail")
        .map(|check| check["id"].as_str().expect("id").to_owned())
        .collect()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

fn has_bearer(text: &str) -> bool {
    BEARER_PREFIXES.iter().any(|prefix| text.contains(prefix))
}

/// Insta settings: snapshots live beside this file, keyed by name only.
fn snapshots() -> insta::Settings {
    let mut settings = insta::Settings::clone_current();
    settings.set_prepend_module_to_snapshot(false);
    settings.set_snapshot_path("snapshots");
    settings.add_filter(
        r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z \(\d+[smhd]( \d+[smh])? ago\)",
        "[time] ([age] ago)",
    );
    settings.add_filter(r"/tmp/as-e2e-[A-Za-z0-9]+", "[root]");
    settings
}

// 1. Every command's happy path, human and --json.

#[test]
fn every_command_happy_path_and_json_snapshot() {
    let daemon = Daemon::started();
    let settings = snapshots();
    let _guard = settings.bind_to_scope();

    // status
    let status = ok_json(&daemon.run(&["status", "--json"]));
    insta::assert_json_snapshot!("status_json", status, { ".last_frame_age_ms" => "[age_ms]" });
    let human = daemon.run(&["status"]);
    assert_eq!(code(&human), 0);
    insta::assert_snapshot!("status_human", stdout(&human));

    // search
    let search = ok_json(&daemon.run(&["search", "alpha", "--limit", "20", "--json"]));
    insta::assert_json_snapshot!("search_json", search);
    let human = daemon.run(&["search", "beta", "--app", "com.apple.Terminal"]);
    assert_eq!(code(&human), 0);
    let text = stdout(&human);
    assert!(
        !text.contains('\u{1b}') && !text.contains('\u{7}'),
        "terminal escapes leaked: {text:?}"
    );
    insta::assert_snapshot!("search_human", text);
    let since = ok_json(&daemon.run(&["search", "alpha", "--since", "1h", "--json"]));
    assert_eq!(since["hits"], serde_json::json!([]), "the seed is older than an hour");

    // pause and resume
    let paused = ok_json(&daemon.run(&["pause", "--minutes", "30", "--json"]));
    assert!(paused["until"].as_i64().is_some());
    insta::assert_json_snapshot!("pause_minutes_json", paused, { ".until" => "[until]" });
    insta::assert_json_snapshot!("pause_json", ok_json(&daemon.run(&["pause", "--json"])));
    insta::assert_json_snapshot!("resume_json", ok_json(&daemon.run(&["resume", "--json"])));
    let human = daemon.run(&["pause"]);
    assert_eq!(stdout(&human), "Capture is paused until you run `aftersight resume`.\n");
    assert_eq!(stdout(&daemon.run(&["resume"])), "Capture is running.\n");

    // tokens
    let created =
        ok_json(&daemon.run(&["token", "create", "--name", "e2e", "--scope", "read", "--json"]));
    insta::assert_json_snapshot!("token_create_json", created, { ".token" => "[token]" });
    let id = created["id"].as_i64().expect("id");
    let list = ok_json(&daemon.run(&["token", "list", "--json"]));
    insta::assert_json_snapshot!("token_list_json", list, {
        ".tokens[].created_at" => "[ms]",
        ".tokens[].last_used_at" => "[ms or null]",
    });
    let revoked = ok_json(&daemon.run(&["token", "revoke", &id.to_string(), "--json"]));
    insta::assert_json_snapshot!("token_revoke_json", revoked);
    let after = ok_json(&daemon.run(&["token", "list", "--json"]));
    assert!(after["tokens"].as_array().expect("tokens").iter().all(|token| token["id"] != id));

    // doctor
    let report = doctor(&daemon, 0);
    insta::assert_json_snapshot!("doctor_healthy_json", report);
    let human = daemon.run(&["doctor"]);
    assert_eq!(code(&human), 0);
    insta::assert_snapshot!("doctor_healthy_human", stdout(&human));

    // forget (range covering frame 102 only)
    let forgot = ok_json(&daemon.run(&[
        "forget",
        "--from",
        "2025-12-06T05:47:40Z",
        "--to",
        "2025-12-06T05:47:40Z",
        "--yes",
        "--json",
    ]));
    insta::assert_json_snapshot!("forget_json", forgot);
    let left = ok_json(&daemon.run(&["search", "alpha", "--json"]));
    let ids: Vec<i64> = left["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["frame_id"].as_i64().expect("id"))
        .collect();
    assert_eq!(ids, [101]);

    // mcp is not in this build: exit 1 with a JSON error on stderr.
    let mcp = daemon.run(&["mcp", "--json"]);
    assert_eq!(code(&mcp), 1);
    assert!(stdout(&mcp).is_empty());
    let error: Value = serde_json::from_str(&stderr(&mcp)).expect("error JSON");
    insta::assert_json_snapshot!("mcp_error_json", error);
}

/// `start`, `stop`, and `restart` through a fake launchctl that runs the test daemon.
#[test]
fn start_stop_restart_through_launchd() {
    let daemon = Daemon::new();
    let settings = snapshots();
    let _guard = settings.bind_to_scope();
    let agents = daemon.home().join("Library/LaunchAgents");
    fs::create_dir_all(&agents).expect("agents");
    fs::write(agents.join("com.aftersight.daemon.plist"), "<plist/>").expect("plist");
    let fake = daemon.root().join("fake-launchctl");
    let calls = daemon.root().join("launchctl.log");
    let pidfile = daemon.root().join("fake-launchd.pid");
    fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
echo "$*" >> '{calls}'
stop() {{
  if [ -f '{pid}' ]; then
    p=$(cat '{pid}'); kill -TERM "$p" 2>/dev/null
    while kill -0 "$p" 2>/dev/null; do sleep 0.05; done
    rm -f '{pid}'
  fi
}}
case "$1" in
  bootstrap) exit 0 ;;
  bootout) stop; exit 0 ;;
  kickstart)
    [ "$2" = "-k" ] && stop
    [ -f '{pid}' ] && exit 0
    # launchd starts the agent with its own environment, not the caller's.
    /usr/bin/env -i HOME='{home}' '{daemon}' --test-api --data-root '{root}' >/dev/null 2>>'{root}/launchd-daemon.log' &
    echo $! > '{pid}'
    exit 0 ;;
esac
exit 1
"#,
            calls = calls.display(),
            pid = pidfile.display(),
            home = daemon.home().display(),
            daemon = DAEMON,
            root = daemon.root().display(),
        ),
    )
    .expect("fake");
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).expect("chmod");
    let run = |args: &[&str]| {
        daemon.cli().env("AFTERSIGHT_TEST_LAUNCHCTL", &fake).args(args).output().expect("run")
    };

    let first = run(&["start", "--json"]);
    let launched = fs::read_to_string(daemon.root().join("launchd-daemon.log")).unwrap_or_default();
    assert_eq!(code(&first), 0, "{}\n{launched}", stderr(&first));
    let started = ok_json(&first);
    insta::assert_json_snapshot!("start_json", started);
    assert!(daemon.answers());
    insta::assert_json_snapshot!("start_again_json", ok_json(&run(&["start", "--json"])));
    let before = fs::read_to_string(&pidfile).expect("pid");
    insta::assert_json_snapshot!("restart_json", ok_json(&run(&["restart", "--json"])));
    assert_ne!(
        fs::read_to_string(&pidfile).expect("pid"),
        before,
        "restart did not replace the process"
    );
    assert!(daemon.answers());
    insta::assert_json_snapshot!("stop_json", ok_json(&run(&["stop", "--json"])));
    assert!(!daemon.answers());
    insta::assert_json_snapshot!("stop_again_json", ok_json(&run(&["stop", "--json"])));
    assert_eq!(stdout(&run(&["start"])), "Aftersight started.\n");
    assert_eq!(stdout(&run(&["restart"])), "Aftersight restarted.\n");
    assert_eq!(stdout(&run(&["stop"])), "Aftersight stopped.\n");

    let uid =
        String::from_utf8(Command::new("id").arg("-u").output().expect("id").stdout).expect("uid");
    let uid = uid.trim();
    let log = fs::read_to_string(&calls)
        .expect("calls")
        .replace(uid, "<uid>")
        .replace(&daemon.home().display().to_string(), "<home>");
    insta::assert_snapshot!("launchctl_calls", log);

    // Without the launch agent installed, start explains and exits 1.
    fs::remove_file(agents.join("com.aftersight.daemon.plist")).expect("rm plist");
    let missing = run(&["start"]);
    assert_eq!(code(&missing), 1);
    assert!(stderr(&missing).contains("launch agent is not installed"), "{}", stderr(&missing));
}

// 2. Exit codes.

#[test]
fn daemon_down_exits_3_and_bad_arguments_exit_2() {
    let daemon = Daemon::new();
    for args in [
        vec!["status"],
        vec!["status", "--json"],
        vec!["pause"],
        vec!["resume"],
        vec!["forget", "--last", "15m", "--yes"],
        vec!["search", "alpha"],
        vec!["token", "create", "--name", "x", "--scope", "read"],
        vec!["token", "list"],
        vec!["token", "revoke", "1"],
        vec!["doctor"],
        vec!["export", "--from", "1h ago", "--to", "now", "--out", "/tmp/as-e2e-never-created"],
    ] {
        let output = daemon.run(&args);
        assert_eq!(code(&output), 3, "{args:?}: {}", stderr(&output));
    }
    assert!(
        !Path::new("/tmp/as-e2e-never-created").exists(),
        "export created its directory with no daemon"
    );
    let json = daemon.run(&["status", "--json"]);
    let error: Value = serde_json::from_str(&stderr(&json)).expect("error JSON");
    assert_eq!(error["error"]["kind"], "unavailable");
    assert_eq!(error["error"]["exit"], 3);

    for args in [
        vec![],
        vec!["frobnicate"],
        vec!["status", "--verbose"],
        vec!["pause", "--minutes", "0"],
        vec!["pause", "--minutes", "10081"],
        vec!["forget"],
        vec!["forget", "--last", "15"],
        vec!["forget", "--last", "25h"],
        vec!["forget", "--from", "now"],
        vec!["forget", "--last", "15m", "--from", "now", "--to", "now"],
        vec!["search"],
        vec!["search", "x", "--limit", "0"],
        vec!["search", "x", "--since", "soon"],
        vec!["token", "create", "--name", "x", "--scope", "root"],
        vec!["token", "create", "--name", "x"],
        vec!["token", "revoke", "abc"],
        vec!["token", "revoke", "0"],
        vec!["doctor", "--yes"],
        vec!["export", "--from", "yesterday", "--to", "now", "--out", "x"],
        vec!["export", "--to", "now", "--out", "x"],
        vec!["status", "--token", "as_read_1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
    ] {
        let output = daemon.run(&args);
        assert_eq!(code(&output), 2, "{args:?}: {}", stderr(&output));
    }
    let bad_env = daemon
        .cli()
        .env("AFTERSIGHT_TOKEN", "not-a-token-SECRETVALUE")
        .arg("status")
        .output()
        .expect("run");
    assert_eq!(code(&bad_env), 2);
    assert!(!stderr(&bad_env).contains("SECRETVALUE"));
}

// 3. Tokens appear only in `token create` output, and never in argv.

#[test]
fn a_token_appears_only_in_token_create_output_and_never_in_ps() {
    let daemon = Daemon::started();
    let done = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(Mutex::new((0_usize, Vec::<String>::new())));
    let sampler = {
        let done = Arc::clone(&done);
        let seen = Arc::clone(&seen);
        let cli = cli_bin().display().to_string();
        thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let Ok(ps) = Command::new("/bin/ps").args(["-axww", "-o", "args="]).output() else {
                    continue;
                };
                let text = String::from_utf8_lossy(&ps.stdout).into_owned();
                let mut state = seen.lock().expect("lock");
                for line in text.lines() {
                    if line.starts_with(&cli) {
                        state.0 += 1;
                    }
                    if has_bearer(line) {
                        state.1.push(line.to_owned());
                    }
                }
            }
        })
    };

    let created = daemon.run(&["token", "create", "--name", "probe", "--scope", "admin"]);
    assert_eq!(code(&created), 0, "{}", stderr(&created));
    let token = stdout(&created).trim().to_owned();
    assert!(token.starts_with("as_admin_") && token.len() > 50, "{token}");
    assert_eq!(stdout(&created), format!("{token}\n"), "stdout must be the bearer alone");
    assert!(!stderr(&created).contains(&token) && !has_bearer(&stderr(&created)));

    let export_dir = daemon.root().join("export");
    let export_dir = export_dir.to_str().expect("utf8");
    let mut outputs = Vec::new();
    for round in 0..3 {
        for env_token in [None, Some(token.as_str())] {
            for args in [
                vec!["status"],
                vec!["status", "--json"],
                vec!["search", "alpha", "--json"],
                vec!["search", "alpha"],
                vec!["pause", "--minutes", "5"],
                vec!["resume", "--json"],
                vec!["token", "list"],
                vec!["token", "list", "--json"],
                vec!["doctor"],
                vec!["doctor", "--json"],
                vec!["mcp"],
            ] {
                let mut command = daemon.cli();
                if let Some(token) = env_token {
                    command.env("AFTERSIGHT_TOKEN", token);
                }
                outputs.push((args.join(" "), command.args(&args).output().expect("run")));
            }
        }
        let out = format!("{export_dir}-{round}");
        outputs.push((
            "export".to_owned(),
            daemon.run(&["export", "--from", SEED_FROM, "--to", SEED_TO, "--out", &out]),
        ));
    }
    let second = daemon.run(&["token", "create", "--name", "probe2", "--scope", "read", "--json"]);
    let second_token = ok_json(&second)["token"].as_str().expect("token").to_owned();
    done.store(true, Ordering::Relaxed);
    sampler.join().expect("sampler");

    for (args, output) in &outputs {
        let both = format!("{}{}", stdout(output), stderr(output));
        assert!(!both.contains(&token), "`aftersight {args}` printed the token");
        assert!(!has_bearer(&both), "`aftersight {args}` printed a bearer: {both}");
    }
    assert!(!stderr(&second).contains(&second_token));

    // No file under the root holds a bearer in plaintext: logs, runtime, config, exports.
    let mut files = Vec::new();
    collect_files(daemon.root(), &mut files);
    for path in files {
        let bytes = fs::read(&path).unwrap_or_default();
        for needle in [token.as_bytes(), second_token.as_bytes()] {
            assert!(
                !bytes.windows(needle.len()).any(|window| window == needle),
                "{} holds a token",
                path.display()
            );
        }
    }

    let (cli_samples, leaks) = &*seen.lock().expect("lock");
    assert!(
        *cli_samples > 0,
        "ps never saw a running aftersight process; the sample proves nothing"
    );
    assert!(leaks.is_empty(), "ps showed a bearer in argv: {leaks:?}");
    eprintln!("ps samples with a live aftersight process: {cli_samples}; bearer lines: 0");
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() {
            collect_files(&path, out);
        } else if meta.is_file() {
            out.push(path);
        }
    }
}

/// The clap definitions: no argument is named, aliased, or documented as a token.
#[test]
fn no_clap_argument_takes_a_token() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../aftersight-cli/src");
    let mut checked = 0;
    for entry in fs::read_dir(&src).expect("cli src") {
        let path = entry.expect("entry").path();
        let text = fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            if !line.trim_start().starts_with("#[arg(") {
                continue;
            }
            checked += 1;
            // The attribute, any continuation lines, and the field it annotates.
            let field = lines[index..]
                .iter()
                .find(|candidate| {
                    candidate.trim_start().starts_with("pub ") || candidate.contains(": ")
                })
                .copied()
                .unwrap_or_default();
            let lowered = format!("{line} {field}").to_lowercase();
            for word in ["token", "bearer", "secret", "password", "credential"] {
                assert!(
                    !lowered.contains(word),
                    "{}:{}: {line} {field}",
                    path.display(),
                    index + 1
                );
            }
        }
        assert!(
            !text.contains("visible_alias") || !text.to_lowercase().contains("alias = \"token")
        );
    }
    assert!(checked >= 10, "found only {checked} #[arg] attributes");
}

// 4. forget without --yes on a non-terminal.

#[test]
fn forget_without_yes_on_a_pipe_does_nothing_and_exits_2() {
    let daemon = Daemon::started();
    let before = ok_json(&daemon.run(&["search", "alpha", "--json"]));
    let audit_before = daemon.audit();
    for args in
        [vec!["forget", "--last", "24h"], vec!["forget", "--from", SEED_FROM, "--to", SEED_TO]]
    {
        // Even typing the confirmation word into a pipe must not count.
        let output = daemon.cli().args(&args).write_stdin("forget\n").output().expect("run");
        assert_eq!(code(&output), 2, "{args:?}: {}", stderr(&output));
        assert!(stderr(&output).contains("Pass --yes to confirm"), "{}", stderr(&output));
        assert!(stdout(&output).is_empty());
    }
    assert_eq!(ok_json(&daemon.run(&["search", "alpha", "--json"])), before, "frames changed");
    let audit_after = daemon.audit();
    assert!(
        audit_after.iter().all(|row| !row.1.contains("forget")),
        "a forget reached the daemon: {audit_after:?}"
    );
    assert!(audit_after.len() >= audit_before.len());
}

// 5. doctor detections.

#[test]
fn doctor_detects_a_world_writable_socket_and_repairs_it() {
    let daemon = Daemon::started();
    let settings = snapshots();
    let _guard = settings.bind_to_scope();
    fs::set_permissions(daemon.socket(), fs::Permissions::from_mode(0o666)).expect("plant 0666");
    let report = doctor(&daemon, 1);
    assert_eq!(failing(&report), ["socket"]);
    insta::assert_json_snapshot!("doctor_socket_0666_check", check(&report, "socket"));
    let human = daemon.run(&["doctor"]);
    assert!(stdout(&human).contains("can be fixed with `aftersight doctor --repair`"));

    let repaired = daemon.run(&["doctor", "--repair", "--yes", "--json"]);
    let value: Value = serde_json::from_str(&stdout(&repaired)).expect("JSON");
    insta::assert_json_snapshot!("doctor_socket_repairs", value["repairs"], { "[].action" => "[action]" });
    assert_eq!(mode(&daemon.socket()), 0o600);
    assert!(failing(&doctor(&daemon, 0)).is_empty());
}

#[test]
fn doctor_detects_a_settings_typo_live_and_at_the_next_start() {
    let mut daemon = Daemon::started();
    let settings = snapshots();
    let _guard = settings.bind_to_scope();
    let file = daemon.data_dir().join("settings.toml");
    fs::write(&file, "[capture]\nenabeld = true\n").expect("typo");

    let live = doctor(&daemon, 1);
    assert_eq!(failing(&live), ["settings"]);
    let found = check(&live, "settings");
    assert!(found["summary"].as_str().expect("summary").contains("enabeld"), "{found}");
    insta::assert_json_snapshot!("doctor_settings_typo_live", found);

    daemon.stop();
    let failed = daemon.start_fails();
    assert!(String::from_utf8_lossy(&failed.stderr).contains("settings"));
    let down = doctor(&daemon, 3);
    assert_eq!(failing(&down), ["daemon", "last_start"]);
    let last = check(&down, "last_start");
    assert!(last["summary"].as_str().expect("summary").contains("enabeld"), "{last}");
    insta::assert_json_snapshot!("doctor_settings_typo_at_start", last);

    fs::write(&file, "[capture]\nenabled = true\n").expect("fix");
    daemon.start();
    assert!(
        !daemon.runtime().join("start-failure.json").exists(),
        "a good start must clear the record"
    );
    assert!(failing(&doctor(&daemon, 0)).is_empty());
}

#[test]
fn doctor_detects_a_database_with_the_wrong_key() {
    let settings = snapshots();
    let _guard = settings.bind_to_scope();

    // Fixture: a capture.db made by another daemon, so another master key.
    let mut other = Daemon::started();
    other.stop();
    let foreign = other.data_dir().join("capture.db");

    let mut daemon = Daemon::started();
    daemon.stop();
    let data = daemon.data_dir();
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(data.join(format!("capture.db{suffix}")));
    }
    let own = fs::read(data.join("capture.db")).expect("own db");
    fs::copy(&foreign, data.join("capture.db")).expect("plant foreign db");
    daemon.start_fails();
    let report = doctor(&daemon, 3);
    assert_eq!(failing(&report), ["daemon", "last_start"]);
    insta::assert_json_snapshot!("doctor_database_wrong_key", check(&report, "last_start"));
    assert!(data.join("capture.db").is_file(), "the database was deleted");
    assert!(data.join("secrets.db").is_file(), "secrets.db was deleted");

    // A replaced master key opens neither database: a different, specific message.
    fs::write(data.join("capture.db"), &own).expect("restore db");
    let key = data.join("load-master.key");
    let original = fs::read(&key).expect("key");
    fs::write(&key, [7_u8; 32]).expect("swap key");
    daemon.start_fails();
    let report = doctor(&daemon, 3);
    insta::assert_json_snapshot!("doctor_master_key_replaced", check(&report, "last_start"));

    fs::write(&key, original).expect("restore key");
    daemon.start();
    assert!(failing(&doctor(&daemon, 0)).is_empty());
}

#[test]
fn doctor_detects_a_broken_audit_chain_and_never_rewrites_it() {
    let mut daemon = Daemon::started();
    let settings = snapshots();
    let _guard = settings.bind_to_scope();
    assert!(failing(&doctor(&daemon, 0)).is_empty());
    daemon.stop();
    daemon.tamper_audit();
    daemon.start();
    let report = doctor(&daemon, 1);
    assert_eq!(failing(&report), ["audit_chain"]);
    insta::assert_json_snapshot!("doctor_audit_chain_broken", check(&report, "audit_chain"));

    let repaired = daemon.run(&["doctor", "--repair", "--yes", "--json"]);
    assert_eq!(code(&repaired), 1);
    let value: Value = serde_json::from_str(&stdout(&repaired)).expect("JSON");
    assert_eq!(value["repairs"], serde_json::json!([]), "nothing may be offered for the audit log");
    assert_eq!(daemon.audit()[0].3, "forged", "the tampered row must be left as evidence");
}

// 6. export.

#[test]
fn export_writes_0600_files_and_an_audit_entry() {
    let daemon = Daemon::started();
    let settings = snapshots();
    let _guard = settings.bind_to_scope();
    let out = daemon.root().join("export");
    let output = daemon.run(&[
        "export",
        "--from",
        SEED_FROM,
        "--to",
        SEED_TO,
        "--out",
        out.to_str().expect("utf8"),
        "--json",
    ]);
    let value = ok_json(&output);
    assert!(stderr(&output).contains("NOT encrypted"), "{}", stderr(&output));
    insta::assert_json_snapshot!("export_json", value, { ".out" => "[out]", ".audit_id" => "[audit_id]" });

    assert_eq!(mode(&out), 0o700);
    assert_eq!(mode(&out.join("frames")), 0o700);
    let mut files = Vec::new();
    collect_files(&out, &mut files);
    let mut names: Vec<String> = files
        .iter()
        .map(|path| path.strip_prefix(&out).expect("prefix").display().to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "frames/101.jpg",
            "frames/101.json",
            "frames/102.json",
            "frames/103.json",
            "manifest.json"
        ]
    );
    for path in &files {
        assert_eq!(mode(path), 0o600, "{}", path.display());
    }
    assert_eq!(
        fs::read(out.join("frames/101.jpg")).expect("jpg"),
        b"\xFF\xD8test-daemon-jpeg\xFF\xD9"
    );
    let frame: Value =
        serde_json::from_slice(&fs::read(out.join("frames/101.json")).expect("json"))
            .expect("frame");
    assert_eq!(frame["frame"]["text"], "alpha quarterly plan");
    let manifest: Value =
        serde_json::from_slice(&fs::read(out.join("manifest.json")).expect("manifest"))
            .expect("json");
    insta::assert_json_snapshot!("export_manifest", manifest, { ".exported_at" => "[ms]", ".audit_id" => "[audit_id]" });

    let audit = daemon.audit();
    let audit_id = value["audit_id"].as_i64().expect("audit id");
    let row = audit.iter().find(|row| row.0 == audit_id).expect("the export audit row");
    assert_eq!(
        (row.1.as_str(), row.2.as_str(), row.3.as_str()),
        ("export", "1764999960000..1765000200000", "ok")
    );
    let images: Vec<_> =
        audit.iter().filter(|row| row.0 > audit_id && row.1 == "frames.image").collect();
    assert_eq!(images.len(), 3, "every image read is audited after the export row: {audit:?}");

    let again = daemon.run(&[
        "export",
        "--from",
        SEED_FROM,
        "--to",
        SEED_TO,
        "--out",
        out.to_str().expect("utf8"),
    ]);
    assert_eq!(code(&again), 2, "a non-empty --out must be refused");
    assert_eq!(
        fs::read(out.join("frames/101.jpg")).expect("jpg"),
        b"\xFF\xD8test-daemon-jpeg\xFF\xD9"
    );
}
