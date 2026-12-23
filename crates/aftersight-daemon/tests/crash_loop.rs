//! Process crash loop. Three panic starts, then the fourth stays stopped.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn three_panics_then_the_fourth_start_stays_stopped() {
    let root = tempfile::tempdir().expect("temp");
    let home = root.path().join("home");
    let data_root = root.path().join("data");
    let runtime = root.path().join("runtime");
    fs::create_dir_all(&home).expect("home");
    fs::create_dir_all(&data_root).expect("data");
    fs::create_dir_all(&runtime).expect("runtime");
    let bin = env!("CARGO_BIN_EXE_aftersightd");

    let mut exits = Vec::new();
    for _ in 0..3 {
        let output = Command::new(bin)
            .env("HOME", &home)
            .env_remove("AFTERSIGHT_SUPERVISOR_PANIC")
            .args([
                "--panic-on-start",
                "--runtime-dir",
                runtime.to_str().expect("utf8"),
                "--data-root",
                data_root.to_str().expect("utf8"),
            ])
            .output()
            .expect("spawn");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("aftersightd panicked:"), "{stderr}");
        assert!(!stderr.contains("thread 'main' panicked"), "{stderr}");
        exits.push(output.status.code());
    }
    assert_eq!(exits, vec![Some(101), Some(101), Some(101)]);

    let crashes = fs::read_to_string(runtime.join("supervisor.crashes")).expect("crashes");
    let lines = crashes.lines().filter(|line| !line.is_empty()).count();
    assert_eq!(lines, 2, "the fourth start records the third crash");
    assert!(runtime.join("supervisor.running").is_file());

    let mut child = Command::new(bin)
        .env("HOME", &home)
        .env_remove("AFTERSIGHT_SUPERVISOR_PANIC")
        .args([
            "--runtime-dir",
            runtime.to_str().expect("utf8"),
            "--data-root",
            data_root.to_str().expect("utf8"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("fourth start");
    let log = aftersight_fs::AppPaths::from_root(&data_root)
        .expect("layout")
        .logs_dir()
        .join("aftersight.log");
    let started = Instant::now();
    let mut saw_stop = false;
    while started.elapsed() < Duration::from_secs(8) {
        if fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("capture stayed stopped after repeated crashes")
        {
            saw_stop = true;
            break;
        }
        if child.try_wait().expect("try wait").is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(saw_stop, "log={}", fs::read_to_string(&log).unwrap_or_default());
    let after = fs::read_to_string(runtime.join("supervisor.crashes")).expect("crashes");
    assert_eq!(after.lines().filter(|line| !line.is_empty()).count(), 3);
    thread::sleep(Duration::from_millis(200));
    assert!(child.try_wait().expect("still stopped").is_none());
    assert!(!db_path(&data_root).exists());

    let status =
        Command::new("kill").args(["-TERM", &child.id().to_string()]).status().expect("sigterm");
    assert!(status.success());
    let finished = child.wait().expect("wait");
    assert!(finished.success(), "{finished}");
    assert!(!runtime.join("supervisor.running").exists());
    assert!(!db_path(&data_root).exists());
}

fn db_path(data_root: &Path) -> std::path::PathBuf {
    aftersight_fs::AppPaths::from_root(data_root).expect("layout").data_dir().join("capture.db")
}
