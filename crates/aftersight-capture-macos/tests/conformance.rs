//! The capture conformance suite (ADR 0041) over the macOS backends.
//!
//! Vision OCR and the trigger observers need no permission and run in every
//! test pass. The screen and accessibility checks are `#[ignore]`: they need
//! Screen Recording or Accessibility for the terminal running them and never
//! prompt.
//!
//! ```text
//! cargo test -p aftersight-capture-macos --test conformance -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The password-field rule for the real accessibility walk is the Safari
//! login fixture in `tests/ax_live.rs` (a canary typed into a password field
//! never reaches the database); `text_source_secure_field` covers the mocks.

#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime};

use aftersight_capture::conformance::{ocr_engine, text_source, trigger_source};
use aftersight_capture_macos::{
    accessibility_trusted, preflight_screen_recording, MacOcrEngine, MacTextSource,
    MacTriggerSource,
};

#[test]
fn vision_ocr_meets_the_contract() {
    ocr_engine(&MacOcrEngine::new());
}

#[test]
fn the_trigger_observers_meet_the_contract() {
    let source = MacTriggerSource::start(Duration::from_secs(60));
    trigger_source(&source);
}

#[test]
#[ignore = "needs Accessibility for this terminal; does not prompt"]
fn the_accessibility_walk_meets_the_contract() {
    assert!(accessibility_trusted(), "grant Accessibility to this terminal first");
    text_source(&MacTextSource::start());
}

/// `ScreenCaptureKit` needs the main thread, so the checks run in the
/// `sck_live` binary (harness = false) with `AFTERSIGHT_SCK_PHASE=conformance`.
#[test]
#[ignore = "grabs the screen; needs Screen Recording and does not prompt"]
fn screen_capture_kit_meets_the_contract() {
    assert!(preflight_screen_recording(), "grant Screen Recording to this terminal first");
    let output = Command::new(sck_live())
        .env("AFTERSIGHT_SCK_LIVE", "1")
        .env("AFTERSIGHT_SCK_PHASE", "conformance")
        .output()
        .expect("run sck_live");
    let stdout = String::from_utf8_lossy(&output.stdout);
    eprintln!("{stdout}{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "sck_live status {}", output.status);
    assert!(stdout.contains("conformance privacy_gate=pass"));
}

/// The newest `sck_live-<hash>` next to this test binary, or in a sibling
/// `build/<crate>/<hash>/out` directory (the layout of this workspace's
/// target directory).
fn sck_live() -> PathBuf {
    let exe = std::env::current_exe().expect("current exe");
    let mut dirs = Vec::new();
    if let Some(dir) = exe.parent() {
        dirs.push(dir.to_path_buf());
        if let Some(crate_dir) = dir.parent().and_then(|hash| hash.parent()) {
            if let Ok(hashes) = std::fs::read_dir(crate_dir) {
                dirs.extend(hashes.filter_map(Result::ok).map(|hash| hash.path().join("out")));
            }
        }
    }
    let mut found: Vec<PathBuf> = dirs
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.filter_map(Result::ok).map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("sck_live-") && !name.contains('.'))
        })
        .collect();
    found.sort_by_key(|path| {
        std::fs::metadata(path).and_then(|meta| meta.modified()).unwrap_or(SystemTime::UNIX_EPOCH)
    });
    found.pop().expect("sck_live binary; build with cargo test -p aftersight-capture-macos")
}
