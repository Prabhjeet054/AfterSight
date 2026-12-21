//! The audio conformance suite (ADR 0041) over the macOS microphone, wired
//! the way the daemon wires it (`aftersight-daemon/src/audio_runtime.rs`):
//! `MacMicrophone` behind `SplitSource`, feeding an `AudioPipeline`, started
//! and stopped by `MicSupervisor`, which reads lock and pause from the
//! daemon's `AudioSystemState`.
//!
//! All `#[ignore]`: they open the default input, so they need Microphone
//! permission for the terminal running them, and they refuse to start without
//! it (opening an input while permission is undetermined shows the prompt).
//! Nothing is played; any room sound will do.
//!
//! ```text
//! cargo test -p aftersight-audio-macos --test conformance -- --ignored --nocapture --test-threads=1
//! ```
//!
//! System audio (the process tap) is left out: its first start shows the
//! system-audio prompt. `SplitSource` gets a stand-in that lists no device, so
//! every call here is routed to the microphone. `tests/system_live.rs` covers
//! the tap manually.

#![cfg(target_os = "macos")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::conformance::{audio_source, locked_session_keeps_no_audio};
use aftersight_audio::mock::{CannedStt, EnergyVad, MockAudioStore, MockSystemState};
use aftersight_audio::{
    AudioDeviceId, AudioDeviceInfo, AudioError, AudioGate, AudioParts, AudioPipeline, AudioSource,
    PipelineConfig, RingProducer, VadFactory,
};
use aftersight_audio_macos::{
    device_is_running_somewhere, microphone_permission, MacMicrophone, MicConfig, MicParts,
    MicPermission, MicPlatform, MicReason, MicSupervisor, SplitSource, Wake,
};
use aftersight_core::{HealthState, SystemClock};

const OS_TIMEOUT: Duration = Duration::from_secs(2);

/// The real microphone and its default input. Panics, without opening
/// anything, when Microphone is not granted.
fn microphone() -> (Arc<MacMicrophone>, Arc<Wake>, AudioDeviceInfo) {
    let permission = microphone_permission();
    assert_eq!(
        permission,
        MicPermission::Authorized,
        "Microphone is {permission:?} for this process. Grant it to the terminal app in System \
         Settings > Privacy & Security > Microphone and run again from that terminal. Not opening \
         the microphone, which would prompt."
    );
    let wake = Arc::new(Wake::default());
    let mic = MacMicrophone::new(Arc::clone(&wake)).expect("microphone control thread");
    let snapshot = mic.snapshot(Instant::now() + OS_TIMEOUT).expect("device snapshot");
    let default = snapshot.default_input.expect("a default input device");
    let info = snapshot
        .devices
        .iter()
        .find(|info| info.uid_hash == default)
        .expect("the default input is listed")
        .clone();
    println!("default input {:?}: {} Hz, {} ch", info.uid_hash, info.sample_rate, info.channels);
    (Arc::new(mic), wake, info)
}

/// The daemon's source: microphones and system audio behind one router.
fn daemon_source(mic: &Arc<MacMicrophone>) -> Arc<dyn AudioSource> {
    Arc::new(SplitSource { mic: Arc::clone(mic) as Arc<dyn AudioSource>, system: Arc::new(NoTap) })
}

/// System audio that is not there: lists nothing, starts nothing.
struct NoTap;

impl AudioSource for NoTap {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        Vec::new()
    }

    fn start(&self, _: &AudioDeviceId, _: RingProducer, _: Instant) -> Result<(), AudioError> {
        Err(AudioError::Device("system audio is not part of this test"))
    }

    fn stop(&self, _: &AudioDeviceId, _: Instant) -> Result<(), AudioError> {
        Ok(())
    }
}

/// The OS delivers on its own; "playing" is waiting.
fn wait(_: &AudioDeviceInfo) {
    std::thread::sleep(Duration::from_millis(100));
}

/// Whether any process has `device` running, polled until it equals `want`
/// or two seconds pass. `None` when Core Audio does not say.
fn os_running(device: &AudioDeviceId, want: bool) -> Option<bool> {
    let started = Instant::now();
    loop {
        let now = device_is_running_somewhere(device);
        if now == Some(want) || now.is_none() || started.elapsed() > OS_TIMEOUT {
            return now;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Another app (a call, a dictation tool) holding the input hides whether we
/// released it, so the OS-level checks only run when the input starts idle.
fn idle_before(device: &AudioDeviceId) -> bool {
    let idle = device_is_running_somewhere(device) == Some(false);
    if !idle {
        println!("the default input is in use elsewhere; skipping the OS-level release checks");
    }
    idle
}

#[test]
#[ignore = "needs Microphone permission; does not prompt"]
fn the_microphone_meets_the_contract() {
    let (mic, _wake, info) = microphone();
    let idle = idle_before(&info.uid_hash);
    audio_source(&*mic, &info, &wait);
    if idle {
        assert_eq!(
            os_running(&info.uid_hash, false),
            Some(false),
            "the OS still has the input running"
        );
    }
}

#[test]
#[ignore = "needs Microphone permission; does not prompt"]
fn the_daemon_source_routes_the_microphone_and_meets_the_contract() {
    let (mic, _wake, info) = microphone();
    let source = daemon_source(&mic);
    audio_source(&*source, &info, &wait);
    locked_session_keeps_no_audio(&source, &info, &wait);
    assert!(!source.list_devices().is_empty());
}

#[test]
#[ignore = "needs Microphone permission; does not prompt"]
fn the_supervisor_releases_the_microphone_on_lock_pause_and_disable() {
    let (mic, wake, info) = microphone();
    let idle = idle_before(&info.uid_hash);
    let system = Arc::new(MockSystemState::default());
    let store = Arc::new(MockAudioStore::default());
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source: daemon_source(&mic),
        vad,
        stt: Arc::new(CannedStt::new(&["conformance"])),
        diarizer: None,
        gate: AudioGate::always(system.clone()),
        store,
        clock: Arc::new(SystemClock),
        config: PipelineConfig::default(),
    });
    let supervisor = MicSupervisor::new(MicParts {
        pipeline: pipeline.clone(),
        platform: mic.clone(),
        system: system.clone(),
        clock: Arc::new(SystemClock),
        wake,
        config: MicConfig::default(),
    });
    let state = || {
        let health = supervisor.health();
        (health.state, health.reason)
    };
    let running = |why: &str| {
        supervisor.tick();
        assert_eq!(state(), (HealthState::Running, None), "{why}");
        assert_eq!(pipeline.devices().len(), 1, "{why}: one stream");
        if idle {
            assert_eq!(
                os_running(&info.uid_hash, true),
                Some(true),
                "{why}: the OS sees the input"
            );
        }
    };
    let released = |reason: MicReason, health: HealthState| {
        supervisor.tick();
        assert_eq!(state(), (health, Some(reason)));
        assert!(pipeline.devices().is_empty(), "{reason:?}: the stream is stopped, not muted");
        if idle {
            assert_eq!(
                os_running(&info.uid_hash, false),
                Some(false),
                "{reason:?}: the OS still has the input running (mic indicator on)"
            );
        }
    };

    supervisor.set_enabled(true);
    running("enabled");

    system.set_locked(true);
    released(MicReason::Locked, HealthState::Paused);
    system.set_locked(false);
    running("unlocked");

    system.set_paused(true);
    released(MicReason::Paused, HealthState::Paused);
    system.set_paused(false);
    running("resumed");

    supervisor.set_enabled(false);
    released(MicReason::Disabled, HealthState::Stopped);
}
