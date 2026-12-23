//! SIGTERM and kill -9 against a mock capture process.
//!
//! The child uses `--load-test`, which exists only in a `test-keystore` build.
//! That build cannot be a release daemon. Nothing here opens the login keychain
//! or ScreenCaptureKit. `HOME` and `--data-root` are temporary directories.

#![cfg(feature = "test-keystore")]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use std::os::unix::process::ExitStatusExt;

#[test]
fn sigterm_during_load_keeps_every_acknowledged_frame() {
    let ctx = TestHome::new();
    let mut child = ctx.spawn("sigterm", &["--load-test"]);
    let acked_live = wait_persisted(&ctx.status(), "sigterm", 24);
    sigterm(&mut child);
    let report = read_report(&ctx.runtime());
    assert_eq!(report.checkpoint, "ok");
    assert!(report.acked >= acked_live, "acked {} live {acked_live}", report.acked);
    let tmp = tmp_files(&ctx.data_dir());
    let wal = wal_len(&ctx.data_dir());
    assert_eq!(tmp, Vec::<PathBuf>::new(), "tmp files left: {tmp:?}");
    assert_eq!(wal, 0, "wal bytes {wal}");
    let census = ctx.inspect(false);
    assert_eq!(census.frames, i64::try_from(report.acked).expect("fit"));
    assert_eq!(census.stop, "sigterm");
    assert_eq!(census.quick, "ok");
    assert!(census.frames >= 24);
    assert!(census.media > 0);
    eprintln!(
        "sigterm frames={} acked={} live={} tmp=0 wal={wal} media={} quick=ok stop=sigterm",
        census.frames, report.acked, acked_live, census.media
    );
}

#[test]
fn kill_dash_nine_restarts_and_the_orphan_sweep_reconciles_media() {
    let ctx = TestHome::new();
    let mut child = ctx.spawn("kill", &["--load-test"]);
    let live = wait_persisted(&ctx.status(), "kill", 24);
    thread::sleep(Duration::from_millis(500));
    let killed = Command::new("kill").args(["-9", &child.id().to_string()]).status().expect("kill");
    assert!(killed.success());
    let status = child.wait().expect("wait");
    assert_eq!(status.signal(), Some(9), "{status}");

    let after_kill = ctx.inspect(false);
    assert_eq!(after_kill.quick, "ok");
    assert!(after_kill.frames > 0, "live pipeline count was {live}");
    assert_eq!(after_kill.stop, "-");

    let orphan = ctx.media_dir().join("orphan-planted.bin");
    fs::write(&orphan, b"orphan").expect("plant");
    // What a kill between write and rename leaves. The kill above lands there
    // only sometimes, so plant one every time.
    let half_written = ctx.runtime().join("load-status.tmp.planted");
    fs::write(&half_written, b"half").expect("plant tmp");
    let mut restarted = ctx.spawn("restart", &["--load-test"]);
    let swept = wait_swept(&ctx.swept(), "restart");
    assert!(swept >= 1, "swept {swept}");
    assert!(!orphan.exists(), "orphan remained");
    assert!(!half_written.exists(), "a temporary file from the killed run remained");
    let _ = wait_persisted(&ctx.status(), "restart", 1);
    sigterm(&mut restarted);

    let tmp = tmp_files(&ctx.data_dir());
    let wal = wal_len(&ctx.data_dir());
    assert_eq!(tmp, Vec::<PathBuf>::new(), "tmp files left: {tmp:?}");
    let census = ctx.inspect(true);
    assert_eq!(census.quick, "ok");
    assert!(census.frames > after_kill.frames);
    assert_eq!(census.stop, "sigterm");
    assert_eq!(census.swept, 0);
    assert!(!orphan.exists());
    assert!(census.media > 0);
    eprintln!(
        "kill9 live={live} frames_after_kill={} frames_after_restart={} swept={swept} wal={wal} quick=ok",
        after_kill.frames, census.frames
    );
}

struct TestHome {
    _root: tempfile::TempDir,
    home: PathBuf,
    data_root: PathBuf,
    bin: &'static str,
}

struct Census {
    frames: i64,
    stop: String,
    quick: String,
    swept: u64,
    media: u64,
}

struct Report {
    acked: u64,
    checkpoint: String,
}

impl TestHome {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temp");
        let home = root.path().join("home");
        let data_root = root.path().join("data");
        fs::create_dir_all(&home).expect("home");
        fs::create_dir_all(&data_root).expect("data");
        Self { _root: root, home, data_root, bin: env!("CARGO_BIN_EXE_aftersightd") }
    }

    fn spawn(&self, token: &str, extra: &[&str]) -> Child {
        let mut args = vec!["--data-root", self.data_root.to_str().expect("utf8")];
        args.extend_from_slice(extra);
        Command::new(self.bin)
            .env("HOME", &self.home)
            .env("AFTERSIGHT_LOAD_TOKEN", token)
            .env_remove("AFTERSIGHT_SUPERVISOR_PANIC")
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn")
    }

    fn inspect(&self, sweep: bool) -> Census {
        let mut args =
            vec!["--data-root", self.data_root.to_str().expect("utf8"), "--load-inspect"];
        if sweep {
            args.push("--load-sweep");
        }
        let output = Command::new(self.bin)
            .env("HOME", &self.home)
            .env_remove("AFTERSIGHT_SUPERVISOR_PANIC")
            .args(&args)
            .output()
            .expect("inspect");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(output.status.success(), "inspect failed: {stderr}\n{stdout}");
        parse_census(&stdout)
    }

    fn status(&self) -> PathBuf {
        self.runtime().join("load-status")
    }

    fn swept(&self) -> PathBuf {
        self.runtime().join("load-swept")
    }

    fn runtime(&self) -> PathBuf {
        self.data_dir().join("run")
    }

    fn data_dir(&self) -> PathBuf {
        aftersight_fs::AppPaths::from_root(&self.data_root)
            .expect("layout")
            .data_dir()
            .to_path_buf()
    }

    fn media_dir(&self) -> PathBuf {
        self.data_dir().join("media")
    }
}

fn sigterm(child: &mut Child) {
    let status =
        Command::new("kill").args(["-TERM", &child.id().to_string()]).status().expect("sigterm");
    assert!(status.success());
    let finished = child.wait().expect("wait");
    if !finished.success() {
        let err = read_stderr(child);
        panic!("load exit {finished}: {err}");
    }
}

fn wait_persisted(path: &Path, token: &str, min: u64) -> u64 {
    let started = Instant::now();
    loop {
        if let Some(value) = field(path, token, "persisted") {
            if value >= min {
                return value;
            }
        }
        if started.elapsed() > Duration::from_secs(60) {
            let body = fs::read_to_string(path).unwrap_or_default();
            panic!("persisted stayed below {min}: {body}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_swept(path: &Path, token: &str) -> u64 {
    let started = Instant::now();
    loop {
        if let Some(value) = field(path, token, "swept") {
            return value;
        }
        if started.elapsed() > Duration::from_secs(30) {
            let body = fs::read_to_string(path).unwrap_or_default();
            panic!("sweep status missing: {body}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn field(path: &Path, token: &str, key: &str) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    if !text.contains(&format!("token={token}")) {
        return None;
    }
    let prefix = format!("{key}=");
    let value = text.split_whitespace().find_map(|part| part.strip_prefix(&prefix))?;
    value.parse().ok()
}

fn read_report(runtime: &Path) -> Report {
    let text = fs::read_to_string(runtime.join("load-report")).expect("report");
    let acked = text
        .split_whitespace()
        .find_map(|part| part.strip_prefix("acked="))
        .and_then(|value| value.parse().ok())
        .expect("acked");
    let checkpoint = text
        .split_whitespace()
        .find_map(|part| part.strip_prefix("checkpoint="))
        .unwrap_or("missing")
        .to_owned();
    Report { acked, checkpoint }
}

fn parse_census(line: &str) -> Census {
    let mut frames = None;
    let mut stop = None;
    let mut quick = None;
    let mut swept = None;
    let mut media = None;
    for part in line.split_whitespace() {
        if let Some(value) = part.strip_prefix("frames=") {
            frames = value.parse().ok();
        } else if let Some(value) = part.strip_prefix("stop=") {
            stop = Some(value.to_owned());
        } else if let Some(value) = part.strip_prefix("quick=") {
            quick = Some(value.to_owned());
        } else if let Some(value) = part.strip_prefix("swept=") {
            swept = value.parse().ok();
        } else if let Some(value) = part.strip_prefix("media=") {
            media = value.parse().ok();
        }
    }
    Census {
        frames: frames.expect("frames"),
        stop: stop.expect("stop"),
        quick: quick.expect("quick"),
        swept: swept.expect("swept"),
        media: media.expect("media"),
    }
}

fn wal_len(data_dir: &Path) -> u64 {
    fs::symlink_metadata(data_dir.join("capture.db-wal")).map(|meta| meta.len()).unwrap_or(0)
}

fn tmp_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(path);
                continue;
            }
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(".tmp."))
            {
                found.push(path);
            }
        }
    }
    found
}

fn read_stderr(child: &mut Child) -> String {
    let Some(stderr) = child.stderr.as_mut() else {
        return String::new();
    };
    let mut buf = String::new();
    let _ = stderr.read_to_string(&mut buf);
    buf
}
