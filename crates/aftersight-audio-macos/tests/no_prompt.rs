//! Testing prompt 06, item 6 (and Prompt 07 for system audio): nothing can
//! show the microphone or system-audio prompt except the consent paths. Every API that can prompt (asking for access,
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
        &[
            "crates/aftersight-audio-macos/src/mac/permission.rs",
            "crates/aftersight-audio-macos/src/mac/tests.rs",
            "crates/aftersight-daemon/src/audio_consent.rs",
        ],
        "the definition, an #[ignore] test, and the one real caller: the consent flow's \
         POST /v1/audio/permissions/request (Prompt 12), refused without \"I understand\"",
    ),
    ("requestAccessForMediaType", &["crates/aftersight-audio-macos/src/mac/permission.rs"], "the only request"),
    (
        "AudioOutputUnitStart",
        &["crates/aftersight-audio-macos/src/mac/auhal.rs", "crates/aftersight-audio-macos/tests/common/player.rs"],
        "auhal opens input only after Authorized; the test player is a DefaultOutput unit (output only, cannot prompt)",
    ),
    ("requestRecordPermission", &[], "never"),
    ("AVCaptureDeviceInput", &[], "never: creating one prompts"),
    ("AVAudioEngine", &[], "never: its input node prompts"),
    ("AVAudioRecorder", &[], "never"),
    (
        "AudioDeviceStart",
        &["crates/aftersight-audio-macos/src/mac/tap.rs"],
        "starting a tap's aggregate device shows the system-audio prompt; only after the user enables system audio",
    ),
    ("AudioHardwareCreateProcessTap", &["crates/aftersight-audio-macos/src/mac/tap.rs"], "weakly resolved, tap thread only"),
    ("AudioHardwareCreateAggregateDevice", &["crates/aftersight-audio-macos/src/mac/tap.rs"], "the tap's aggregate"),
    ("CATapDescription", &["crates/aftersight-audio-macos/src/mac/tap.rs"], "the tap's aggregate"),
    ("MacSystemAudio", &[
        "crates/aftersight-audio-macos/src/mac/mod.rs",
        "crates/aftersight-audio-macos/src/mac/tests.rs",
        "crates/aftersight-audio-macos/src/lib.rs",
        "crates/aftersight-audio-macos/tests/system_live.rs",
        "crates/aftersight-audio-macos/tests/common/live.rs",
        "crates/aftersight-daemon/src/audio_consent.rs",
    ], "the consent flow's system-audio prompt (Prompt 12, only after \"I understand\"); the live tests that start a tap are #[ignore]"),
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
fn only_the_daemon_consent_flow_links_the_audio_backend() {
    // The desktop app never links it: the daemon is the process macOS asks.
    let desktop = "apps/desktop/src-tauri/Cargo.toml";
    let text = std::fs::read_to_string(Path::new(ROOT).join(desktop)).unwrap();
    assert!(
        !text.contains("aftersight-audio-macos"),
        "{desktop} depends on aftersight-audio-macos"
    );
    // The daemon links it in three files.
    // - The consent flow (Prompt 12) holds every prompt-capable name (the
    //   test above) and builds the system-audio tap, which starts only after
    //   its prompt was answered there.
    // - The audio runtime (Prompt 23) captures. Its microphone supervisor
    //   opens the device only once permission is `Authorized`, so the
    //   daemon's start cannot prompt.
    // - The runtime's tests, which use fakes.
    // A change to this list means re-running the launch check in
    // docs/testing/macos-audio-mic.md (item 5).
    let root = Path::new(ROOT).canonicalize().unwrap();
    let mut files = Vec::new();
    rust_files(&root.join("crates/aftersight-daemon/src"), &mut files);
    let mut users: Vec<String> = files
        .iter()
        .filter(|file| std::fs::read_to_string(file).unwrap().contains("aftersight_audio_macos"))
        .map(|file| file.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"))
        .collect();
    users.sort();
    assert_eq!(
        users,
        [
            "crates/aftersight-daemon/src/audio_consent.rs",
            "crates/aftersight-daemon/src/audio_runtime.rs",
            "crates/aftersight-daemon/src/audio_runtime_tests.rs",
        ]
    );
    let consent =
        std::fs::read_to_string(root.join("crates/aftersight-daemon/src/audio_consent.rs"))
            .unwrap();
    assert!(
        !consent.contains("MicSupervisor") && !consent.contains("MacMicrophone"),
        "no capture here"
    );
    // Startup reads the microphone permission; it never asks.
    for start in ["boot.rs", "desktop.rs", "os_mac.rs", "audio_runtime.rs", "audio_boot.rs"] {
        let text =
            std::fs::read_to_string(root.join("crates/aftersight-daemon/src").join(start)).unwrap();
        assert!(
            !text.contains("ask_microphone")
                && !text.contains("ask_system_audio")
                && !text.contains("request_microphone_access"),
            "{start}: startup never asks"
        );
    }
}

/// Prompt 07: the tap functions exist only from macOS 14.2 while the app
/// supports 14.0, so they must be resolved at run time, never linked: a
/// strong import of a missing symbol stops the binary from launching. The
/// test binary links the whole crate, so its undefined symbols show what any
/// binary using the crate would import.
#[cfg(target_os = "macos")]
#[test]
fn the_tap_functions_are_not_linked_so_the_app_launches_on_macos_14_0() {
    // Keep the tap code in this binary (taking the address, not calling it).
    std::hint::black_box(aftersight_audio_macos::MacSystemAudio::new as fn(_) -> _);
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new("/usr/bin/nm").arg("-u").arg(&exe).output().expect("nm");
    assert!(out.status.success());
    let undefined = String::from_utf8_lossy(&out.stdout);
    // Make sure nm saw Core Audio at all, so the check is not vacuous.
    assert!(
        undefined.contains("_AudioObjectGetPropertyData"),
        "nm did not list Core Audio imports"
    );
    for symbol in ["_AudioHardwareCreateProcessTap", "_AudioHardwareDestroyProcessTap"] {
        assert!(
            !undefined.lines().any(|line| line.trim() == symbol),
            "{symbol} is imported by name: the binary would not launch on macOS 14.0-14.1"
        );
    }
}
