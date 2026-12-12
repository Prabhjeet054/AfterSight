//! Testing prompt 06, item 6: nothing can show the microphone prompt except
//! the consent button's call. Every API that can prompt (asking for access,
//! or opening an input, which prompts when permission is undetermined) is
//! allowed in one place only, across the whole workspace and the desktop app.
//! The supervisor test `undetermined_permission_never_opens_the_microphone`
//! covers the runtime side: no open while permission is undetermined.

use std::path::{Path, PathBuf};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// (call, files allowed to contain it, why).
const ALLOWED: &[(&str, &[&str], &str)] = &[
    (
        "request_microphone_access(",
        &["crates/aftersight-audio-macos/src/mac/permission.rs", "crates/aftersight-audio-macos/src/mac/tests.rs"],
        "the definition, and an #[ignore] test; the consent button (Prompt 12) adds the one real caller",
    ),
    ("requestAccessForMediaType", &["crates/aftersight-audio-macos/src/mac/permission.rs"], "the only request"),
    ("AudioOutputUnitStart", &["crates/aftersight-audio-macos/src/mac/auhal.rs"], "opens only after Authorized"),
    ("requestRecordPermission", &[], "never"),
    ("AVCaptureDeviceInput", &[], "never: creating one prompts"),
    ("AVAudioEngine", &[], "never: its input node prompts"),
    ("AVAudioRecorder", &[], "never"),
    ("AudioDeviceStart", &[], "never: AUHAL only"),
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if !matches!(name.as_ref(), "target" | "node_modules" | "gen" | ".git") {
                rust_files(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

#[test]
fn only_the_consent_call_can_prompt_for_the_microphone() {
    let root = Path::new(ROOT).canonicalize().unwrap();
    let mut files = Vec::new();
    for dir in ["crates", "apps/desktop/src-tauri/src", "apps/desktop/src-tauri/tests"] {
        rust_files(&root.join(dir), &mut files);
    }
    assert!(files.len() > 100, "scanned {} files", files.len());
    let this_file = root.join("crates/aftersight-audio-macos/tests/no_prompt.rs");
    let mut violations = Vec::new();
    for file in files.iter().filter(|file| **file != this_file) {
        let text = std::fs::read_to_string(file).unwrap();
        let rel = file.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
        for (call, allowed, _why) in ALLOWED {
            if text.contains(call) && !allowed.contains(&rel.as_str()) {
                violations.push(format!("{rel}: {call}"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "prompt-capable calls outside their allowed file: {violations:#?}"
    );
}

#[test]
fn the_daemon_and_desktop_app_do_not_link_the_microphone_yet() {
    // Until the consent flow (Prompt 12) wires audio in, neither binary
    // depends on the audio backend, so neither can prompt at startup.
    for manifest in ["crates/aftersight-daemon/Cargo.toml", "apps/desktop/src-tauri/Cargo.toml"] {
        let text = std::fs::read_to_string(Path::new(ROOT).join(manifest)).unwrap();
        assert!(
            !text.contains("aftersight-audio-macos"),
            "{manifest} now depends on aftersight-audio-macos: re-run the launch check in docs/testing/macos-audio-mic.md and update this test"
        );
    }
}
