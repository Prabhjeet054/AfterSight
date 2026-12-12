//! macOS microphone tests. None of them can show the permission prompt: the
//! live test opens the microphone only when permission is already granted.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::{ring_for, AudioDeviceId, AudioSource};

use super::{hal, microphone_permission, MacMicrophone};
use crate::supervisor::{MicPermission, MicPlatform, Wake};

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
