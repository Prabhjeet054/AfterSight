//! Planted fixture (P2-04 item 5): a data directory that holds encrypted data
//! but whose master key item is gone. The real daemon binary must exit with
//! `key_missing` and the recovery text, and must not create a key.
//!
//! The daemon runs against the real login keychain under a throwaway service
//! name (`AFTERSIGHTD_TEST_KEYCHAIN_SERVICE`, honoured only by `test-keystore`
//! builds), so the user's own `com.aftersight.master` item is never read,
//! replaced or deleted. `#[ignore]` because it uses the login keychain:
//!
//! ```text
//! cargo test -p aftersight-daemon --features test-keystore --test key_missing -- --ignored --nocapture
//! ```

#![cfg(all(target_os = "macos", feature = "test-keystore"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use aftersight_api::{read_start_failure, StartFailureKind};

fn item_exists(service: &str) -> bool {
    Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service])
        .output()
        .expect("security")
        .status
        .success()
}

fn data_dir(data_root: &Path) -> std::path::PathBuf {
    data_root.join("Library").join("Application Support").join("Aftersight")
}

#[test]
#[ignore = "uses the login keychain under a throwaway service name"]
fn a_missing_key_on_existing_data_stops_the_daemon_and_creates_nothing() {
    let service = format!("com.aftersight.test.keymissing.{}", std::process::id());
    assert!(!item_exists(&service), "the throwaway item {service} already exists");

    let root = tempfile::tempdir().expect("temp");
    let home = root.path().join("home");
    let data_root = root.path().join("data");
    let runtime = root.path().join("runtime");
    for dir in [&home, &runtime] {
        fs::create_dir_all(dir).expect("dir");
    }
    // Planted: an existing capture database (its bytes never matter: boot
    // stops at the key step, before anything opens it).
    let data = data_dir(&data_root);
    fs::create_dir_all(&data).expect("data dir");
    // Owner-only, as a real install leaves it.
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).expect("chmod");
    let planted = b"SQLite format 3\0planted encrypted capture database";
    fs::write(data.join("capture.db"), planted).expect("plant capture.db");

    let output = Command::new(env!("CARGO_BIN_EXE_aftersightd"))
        .env("HOME", &home)
        .env("AFTERSIGHTD_TEST_KEYCHAIN_SERVICE", &service)
        .env_remove("AFTERSIGHT_SUPERVISOR_PANIC")
        .args([
            "--runtime-dir",
            runtime.to_str().expect("utf8"),
            "--data-root",
            data_root.to_str().expect("utf8"),
        ])
        .output()
        .expect("spawn aftersightd");
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("exit {:?}\nstderr: {stderr}", output.status.code());

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("master key is missing"), "{stderr}");

    // The record lives in the data directory's run/, where `aftersight` reads
    // it (`--runtime-dir` holds only the supervisor's crash files).
    let failure = read_start_failure(&data.join("run")).expect("start-failure.json");
    assert_eq!(failure.kind, StartFailureKind::KeyMissing);
    println!("summary: {}\nfix: {}", failure.summary(), failure.fix());
    assert!(failure.summary().contains("no new key was created"));
    assert!(failure.fix().starts_with("Nothing was deleted."));
    assert!(failure.fix().contains("com.aftersight.master"));
    assert!(failure.fix().contains("move the data directory aside (keep it)"));

    assert!(!item_exists(&service), "the daemon created a key item for existing data");
    assert_eq!(fs::read(data.join("capture.db")).expect("capture.db"), planted, "data was changed");
    assert!(!data.join("capture.db-wal").exists());
}
