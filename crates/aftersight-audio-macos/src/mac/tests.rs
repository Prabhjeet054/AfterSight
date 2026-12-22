//! macOS microphone and system-audio tests. None of them can show a
//! permission prompt: the live microphone test opens the microphone only
//! when permission is already granted, and no test creates a process tap or
//! starts an aggregate device (that is what shows the system-audio prompt).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::{ring_for, AudioDeviceId, AudioSource};

use super::{
    hal, microphone_permission, system_audio_availability, tap, MacMicrophone, MacSystemAudio,
};
use aftersight_audio::engine::mic::{MicPermission, MicPlatform, Wake};
use aftersight_audio::engine::system::{system_audio_device, SystemPlatform, Unavailable};

#[test]
fn the_permission_check_never_prompts() {
    // `authorizationStatusForMediaType` only reads; this is the call the
    // supervisor polls.
    let first = microphone_permission();
    assert_eq!(first, microphone_permission());
}

#[test]
fn devices_carry_a_hash_of_the_uid_and_never_the_uid_or_name() {
    for device in hal::input_devices() {
        let uid = hal::raw_uid(device.object).expect("uid");
        assert_eq!(device.info.uid_hash, AudioDeviceId::from_uid(&uid));
        assert!(device.info.channels > 0);
        let printed = format!("{:?}", device.info);
        assert!(!printed.contains(&uid), "the raw uid leaked into Debug");
        if !device.info.name.is_empty() {
            assert!(!printed.contains(&device.info.name), "the device name leaked into Debug");
        }
    }
}

#[test]
fn the_snapshot_answers_inside_its_deadline_without_opening_anything() {
    let mic = MacMicrophone::new(Arc::new(Wake::default())).unwrap();
    let started = Instant::now();
    let snapshot = mic.snapshot(Instant::now() + Duration::from_secs(2)).expect("snapshot");
    assert!(started.elapsed() < Duration::from_secs(2));
    if let Some(default) = snapshot.default_input {
        assert!(snapshot.devices.iter().any(|info| info.uid_hash == default));
    }
    assert_eq!(mic.list_devices(), snapshot.devices);
}

#[test]
fn stopping_a_device_that_never_started_is_harmless() {
    let mic = MacMicrophone::new(Arc::new(Wake::default())).unwrap();
    let ghost = AudioDeviceId::from_uid("not-a-device");
    assert!(mic.stop(&ghost, Instant::now() + Duration::from_secs(2)).is_ok());
    let (producer, _consumer) = ring_for(48_000, 1);
    assert!(mic.start(&ghost, producer, Instant::now() + Duration::from_secs(2)).is_err());
}

#[test]
fn live_capture_delivers_buffers_and_stop_releases_the_microphone() {
    if microphone_permission() != MicPermission::Authorized {
        // Opening the input now would show the prompt; that belongs to the
        // consent button.
        eprintln!("skipped: microphone permission is not granted to this process");
        return;
    }
    let mic = MacMicrophone::new(Arc::new(Wake::default())).unwrap();
    let snapshot = mic.snapshot(Instant::now() + Duration::from_secs(2)).expect("snapshot");
    let Some(default) = snapshot.default_input else {
        eprintln!("skipped: no input device");
        return;
    };
    let info = snapshot.devices.iter().find(|info| info.uid_hash == default).unwrap().clone();
    let (producer, mut consumer) = ring_for(info.sample_rate, info.channels);
    mic.start(&default, producer, Instant::now() + Duration::from_secs(2)).expect("start");
    std::thread::sleep(Duration::from_millis(500));
    let mut out = Vec::new();
    let drained = consumer.drain(&mut out);
    assert!(consumer.callbacks() > 0, "no callbacks in 500 ms");
    assert!(mic.stream_counters().callbacks.load(Ordering::Relaxed) > 0);
    assert_eq!(mic.stream_counters().render_errors.load(Ordering::Relaxed), 0);
    assert!(drained.samples > 0);
    mic.stop(&default, Instant::now() + Duration::from_secs(2)).expect("stop");
    let after_stop = consumer.callbacks();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(consumer.callbacks(), after_stop, "callbacks continued after stop");
    eprintln!("live: {after_stop} callbacks, {} samples drained", drained.samples);
}

#[test]
fn the_input_callback_uses_no_allocation_lock_or_logging() {
    let source = include_str!("auhal.rs");
    let start = source.find("unsafe extern \"C-unwind\" fn input_proc").expect("callback");
    let body = &source[start..];
    for banned in [
        "Vec",
        "vec!",
        "Box::new",
        "String",
        "format!",
        "to_vec",
        "collect",
        "clone(",
        "lock(",
        "Mutex",
        "println",
        "eprintln",
        "tracing",
        "log::",
        "sleep",
        "Instant",
        "SystemTime",
        "unwrap",
        "expect(",
        "panic!",
        "[..",
        "send(",
    ] {
        assert!(!body.contains(banned), "the input callback mentions {banned}");
    }
}

#[test]
#[ignore = "shows the microphone prompt; the audio consent button only"]
fn request_microphone_access_is_manual() {
    let _ = super::request_microphone_access(|_| {});
}

#[test]
fn availability_follows_the_os_version_and_the_tap_symbols() {
    let (major, minor) = tap::os_version();
    assert!(major >= 14, "the app's minimum is macOS 14.0, got {major}.{minor}");
    let expected =
        if (major, minor) < (14, 2) { Err(Unavailable::OsTooOld { major, minor }) } else { Ok(()) };
    // Resolving the symbols only looks them up in loaded images.
    assert_eq!(tap::tap_api().is_some(), expected.is_ok());
    assert_eq!(system_audio_availability(), expected);
}

#[test]
fn the_system_audio_snapshot_reads_processes_without_creating_a_tap() {
    let audio = MacSystemAudio::new(Arc::new(Wake::default())).unwrap();
    let started = Instant::now();
    let snapshot = audio
        .snapshot(Instant::now() + Duration::from_secs(2))
        .expect("answer inside the deadline");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(snapshot.own_pid, i32::try_from(std::process::id()).unwrap());
    assert_eq!(snapshot.tap_rate, None, "no tap was created");
    for process in &snapshot.processes {
        assert!(process.object != 0 && process.pid > 0, "{process:?}");
    }
    assert_eq!(audio.tap_callbacks(), (0, 0));
    assert_eq!(audio.list_devices().len(), 0);
}

#[test]
fn starting_system_audio_without_a_plan_fails_before_creating_a_tap() {
    let audio = MacSystemAudio::new(Arc::new(Wake::default())).unwrap();
    let (producer, _consumer) = ring_for(48_000, 1);
    let result =
        audio.start(&system_audio_device(), producer, Instant::now() + Duration::from_secs(2));
    assert!(result.is_err());
    assert_eq!(audio.tap_callbacks(), (0, 0));
}

#[test]
fn every_tap_is_unmuted_and_private() {
    let source = include_str!("tap.rs");
    assert!(source.contains("setMuteBehavior(CATapMuteBehavior::Unmuted)"));
    assert!(source.contains("tap.setPrivate(true)"));
    assert!(
        source.contains("&*cf_key(kAudioAggregateDeviceIsPrivateKey)")
            || source.contains("cf_key(kAudioAggregateDeviceIsPrivateKey)")
    );
    for banned in
        ["CATapMuteBehavior::Muted", "MutedWhenTapped", "setMuteBehavior(CATapMuteBehavior(1"]
    {
        assert!(!source.contains(banned), "a muting tap: {banned}");
    }
    // No virtual audio driver: nothing installs or talks to an AudioServerPlugIn.
    for banned in ["AudioServerPlugIn", "/Library/Audio/Plug-Ins/HAL", "BlackHole", "Soundflower"] {
        assert!(!source.contains(banned), "{banned}");
    }
}

#[test]
fn the_tap_callback_uses_no_allocation_lock_or_logging() {
    let source = include_str!("tap.rs");
    let start = source.find("unsafe extern \"C-unwind\" fn io_proc").expect("callback");
    let body = &source[start..];
    for banned in [
        "Vec",
        "vec!",
        "Box::new",
        "String",
        "format!",
        "to_vec",
        "collect",
        "clone(",
        "lock(",
        "Mutex",
        "println",
        "eprintln",
        "tracing",
        "log::",
        "sleep",
        "Instant",
        "SystemTime",
        "unwrap",
        "expect(",
        "panic!",
        "[..",
        "send(",
    ] {
        assert!(!body.contains(banned), "the tap callback mentions {banned}");
    }
}
