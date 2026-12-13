//! The app's `NSMicrophoneUsageDescription` and `NSAudioCaptureUsageDescription`
//! exist and say honestly and specifically what happens to the audio. Without
//! the first, macOS kills the process on its first microphone access; without
//! the second, a process tap cannot capture (Apple: "To capture audio with a
//! tap, you need to include the NSAudioCaptureUsageDescription key").

const PLIST: &str = include_str!("../../../apps/desktop/src-tauri/Info.plist");

fn usage_string() -> &'static str {
    usage("NSMicrophoneUsageDescription")
}

fn usage(name: &str) -> &'static str {
    let key = PLIST.find(&format!("<key>{name}</key>")).expect("key");
    let rest = &PLIST[key..];
    let start = rest.find("<string>").expect("string") + "<string>".len();
    let end = rest.find("</string>").expect("end");
    &rest[start..end]
}

#[test]
fn the_microphone_usage_string_is_present_honest_and_specific() {
    let text = usage_string();
    assert!(text.len() > 60 && text.len() < 400, "{} characters", text.len());
    for promise in [
        "only after you turn on audio",
        "on this Mac",
        "encrypted",
        "nothing is uploaded",
        "lock the screen",
    ] {
        assert!(text.contains(promise), "the usage string does not say {promise:?}");
    }
    for vague in ["improve your experience", "to function", "This app needs", "required"] {
        assert!(!text.contains(vague), "the usage string is generic: {vague:?}");
    }
}

#[test]
fn the_system_audio_usage_string_is_present_honest_and_specific() {
    let text = usage("NSAudioCaptureUsageDescription");
    assert!(text.len() > 60 && text.len() < 450, "{} characters", text.len());
    for promise in [
        "only after you turn on system audio",
        "never changes what you hear",
        "apps you exclude",
        "on this Mac",
        "encrypted",
        "nothing is uploaded",
        "lock the screen",
    ] {
        assert!(text.contains(promise), "the usage string does not say {promise:?}");
    }
    for vague in ["improve your experience", "to function", "This app needs", "required"] {
        assert!(!text.contains(vague), "the usage string is generic: {vague:?}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn the_plist_is_well_formed() {
    let status = std::process::Command::new("/usr/bin/plutil")
        .args([
            "-lint",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/desktop/src-tauri/Info.plist"),
        ])
        .status()
        .expect("plutil");
    assert!(status.success());
}
