//! Microphone transitions are logged at info with the device hash only:
//! never the device name (often a person's name) or its Core Audio UID.
//!
//! Alone in its own binary: `tracing` caches per-callsite interest
//! process-wide, so a scoped subscriber races with other tests' threads.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use aftersight_audio::mock::{
    CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState,
};
use aftersight_audio::{
    AudioDeviceInfo, AudioParts, AudioPipeline, DeviceKind, PipelineConfig, VadFactory,
};
use aftersight_audio_macos::{
    MicConfig, MicParts, MicPermission, MicPlatform, MicSnapshot, MicSupervisor, Wake,
};
use aftersight_core::TestClock;

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Platform(Mutex<MicSnapshot>);

impl MicPlatform for Platform {
    fn snapshot(&self, _deadline: Instant) -> Option<MicSnapshot> {
        Some(self.0.lock().unwrap().clone())
    }
}

fn snapshot(devices: &[AudioDeviceInfo], default: &AudioDeviceInfo) -> MicSnapshot {
    MicSnapshot {
        permission: MicPermission::Authorized,
        devices: devices.to_vec(),
        default_input: Some(default.uid_hash),
        default_input_running: None,
    }
}

#[test]
fn transitions_are_logged_with_the_hash_never_the_name_or_uid() {
    let buffer = Buffer::default();
    let writer = buffer.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();

    let built_in = MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, 48_000, 1);
    let named = MockAudioSource::device("Alex's AirPods Pro", DeviceKind::Mic, 24_000, 1);
    let source = Arc::new(MockAudioSource::new(vec![built_in.clone(), named.clone()]));
    let system = Arc::new(MockSystemState::default());
    let clock = Arc::new(TestClock::new(1_700_000_000_000));
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source,
        vad,
        stt: Arc::new(CannedStt::new(&["x"])),
        diarizer: None,
        gate: aftersight_audio::AudioGate::always(system.clone()),
        store: Arc::new(MockAudioStore::default()),
        clock: clock.clone(),
        config: PipelineConfig::default(),
    });
    let platform =
        Arc::new(Platform(Mutex::new(snapshot(std::slice::from_ref(&built_in), &built_in))));
    let mic = MicSupervisor::new(MicParts {
        pipeline,
        platform: platform.clone(),
        system: system.clone(),
        clock: clock.clone(),
        wake: Arc::new(Wake::default()),
        config: MicConfig::default(),
    });

    mic.set_enabled(true);
    mic.tick();
    *platform.0.lock().unwrap() = snapshot(&[built_in.clone(), named.clone()], &named);
    clock.advance(1_000);
    mic.tick();
    system.set_locked(true);
    clock.advance(1_000);
    mic.tick();

    let log = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("INFO"), "{log}");
    assert!(log.contains("microphone"), "{log}");
    assert!(log.contains(&named.uid_hash.to_hex()), "the hash is logged: {log}");
    assert!(log.contains("Locked"), "{log}");
    for secret in ["Alex", "AirPods", "BuiltInMicrophoneDevice"] {
        assert!(!log.contains(secret), "the log names the device ({secret}): {log}");
    }
    println!("{log}");
}
