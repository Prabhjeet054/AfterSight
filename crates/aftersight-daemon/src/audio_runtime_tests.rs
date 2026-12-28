//! The audio stack over mocks: a mock source and microphone platform, an
//! energy VAD, canned speech to text, an in-memory store.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_audio::mock::{
    CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState,
};
use aftersight_audio::{
    AudioDeviceInfo, AudioError, AudioStore, DeviceKind, MeetingStore, VadFactory,
};
use aftersight_audio_macos::{MicPermission, MicPlatform, MicSnapshot, Wake};
use aftersight_config::{AudioMode, Settings};
use aftersight_core::{
    AudioDeviceKind, AudioReason, AudioState, Clock, MeetingId, Metrics, TestClock, TokenId,
};
use aftersight_governor::Governor;

use super::{sample, AudioDeps, AudioEngines, AudioPlatform, AudioStack};
use crate::audio_supervisor::{AudioEffect, AudioSupervisor};

const T0: i64 = 1_797_000_000_000;
const RATE: u32 = 16_000;

struct Platform {
    snapshot: Mutex<MicSnapshot>,
}

impl MicPlatform for Platform {
    fn snapshot(&self, _: Instant) -> Option<MicSnapshot> {
        Some(self.snapshot.lock().expect("lock").clone())
    }
}

/// Meetings are not part of these tests: nothing is stored.
struct NoMeetings;

impl MeetingStore for NoMeetings {
    fn close_open_meetings(&self) -> Result<u64, AudioError> {
        Ok(0)
    }
    fn meeting_consent(
        &self,
        _: aftersight_db::ConsentKind,
        _: &str,
        _: u32,
        _: i64,
    ) -> Result<Option<i64>, AudioError> {
        Ok(None)
    }
    fn record_consent(
        &self,
        _: aftersight_db::ConsentKind,
        _: &str,
        _: u32,
        _: i64,
    ) -> Result<i64, AudioError> {
        Err(AudioError::Store("not in this test"))
    }
    fn forget_meeting(
        &self,
        _: MeetingId,
        _: i64,
    ) -> Result<aftersight_db::MeetingForgotten, AudioError> {
        Ok(aftersight_db::MeetingForgotten::default())
    }
    fn start_meeting(&self, _: aftersight_db::MeetingStart) -> Result<MeetingId, AudioError> {
        Err(AudioError::Store("not in this test"))
    }
    fn end_meeting(&self, _: MeetingId, _: i64) -> Result<(), AudioError> {
        Ok(())
    }
    fn set_meeting_consent(&self, _: MeetingId, _: i64) -> Result<(), AudioError> {
        Ok(())
    }
    fn audit_meeting(
        &self,
        _: i64,
        _: Option<TokenId>,
        _: &'static str,
        _: Option<MeetingId>,
        _: &'static str,
    ) -> Result<(), AudioError> {
        Ok(())
    }
}

struct Rig {
    stack: AudioStack,
    source: Arc<MockAudioSource>,
    store: Arc<MockAudioStore>,
    clock: Arc<TestClock>,
    device: AudioDeviceInfo,
}

fn rig(mode: AudioMode, devices: Vec<AudioDeviceInfo>) -> Rig {
    let device = MockAudioSource::device("rig-mic", DeviceKind::Mic, RATE, 1);
    let source = Arc::new(MockAudioSource::new(vec![device.clone()]));
    let store = Arc::new(MockAudioStore::default());
    let clock = Arc::new(TestClock::new(T0));
    let mut settings = Settings::default();
    settings.audio.enabled = true;
    settings.audio.mode = mode;
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let stack = AudioStack::start(
        AudioDeps {
            settings,
            stores: {
                let store = Arc::clone(&store) as Arc<dyn AudioStore>;
                Box::new(move |_| (store, Arc::new(NoMeetings) as Arc<dyn MeetingStore>))
            },
            system_state: Arc::new(MockSystemState::default()),
            metrics: Arc::new(Metrics::new()),
            governor: Governor::standalone(),
            clock: Arc::clone(&clock) as Arc<dyn Clock>,
            cloud_stt: None,
        },
        AudioPlatform {
            mic_source: Arc::clone(&source) as Arc<dyn aftersight_audio::AudioSource>,
            mic_platform: Arc::new(Platform {
                snapshot: Mutex::new(MicSnapshot {
                    permission: MicPermission::Authorized,
                    default_input: devices.first().map(|info| info.uid_hash),
                    devices,
                    default_input_running: None,
                }),
            }),
            mic_wake: Arc::new(Wake::default()),
            system: None,
        },
        AudioEngines {
            vad,
            stt: Arc::new(CannedStt::new(&["hello there"])),
            smallest_stt: None,
            diarizer: None,
            stt_fallback: false,
        },
    )
    .expect("the stack starts");
    Rig { stack, source, store, clock, device }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A square wave the energy VAD calls speech.
fn speech(ms: u32) -> Vec<f32> {
    let frames = usize::try_from(RATE / 1_000 * ms).expect("frames");
    (0..frames).map(|i| if (i / 16) % 2 == 0 { 0.3 } else { -0.3 }).collect()
}

#[test]
fn always_mode_opens_the_microphone_and_a_stall_restarts_it_once() {
    let device = MockAudioSource::device("rig-mic", DeviceKind::Mic, RATE, 1);
    let rig = rig(AudioMode::Always, vec![device]);
    let id = rig.device.uid_hash;
    wait_for("the microphone to start", || rig.source.is_started(&id));

    let mut supervisor = AudioSupervisor::new(AudioMode::Always, None, T0);
    rig.source.deliver(&id, &speech(200), 160);
    wait_for("a buffer", || {
        rig.stack.devices().iter().any(|device| device.last_buffer_at.is_some())
    });
    let effects = supervisor.poll(&sample(Some(&rig.stack), T0, false, false, None, (0, None)));
    assert!(effects.is_empty(), "{effects:?}");
    let health = supervisor.health(T0);
    assert_eq!(health.state, AudioState::Running);
    assert_eq!(health.devices[0].kind, AudioDeviceKind::Mic);

    // No buffers for 11 s of supervisor time: one restart.
    rig.clock.advance(11_000);
    wait_for("the stall to be seen", || {
        let now = rig.clock.now_ms();
        let effects =
            supervisor.poll(&sample(Some(&rig.stack), now, false, false, None, (0, None)));
        if effects.contains(&AudioEffect::RestartDevice(id)) {
            for effect in effects {
                rig.stack.apply(effect);
            }
            return true;
        }
        false
    });
    assert_eq!(supervisor.health(rig.clock.now_ms()).reasons, vec![AudioReason::Stalled]);
    wait_for("the microphone to be started again", || {
        rig.stack.devices().iter().any(|device| device.started_at == Some(T0 + 11_000))
    });
    // Buffers again: running.
    rig.source.deliver(&id, &speech(100), 160);
    rig.clock.advance(100);
    wait_for("buffers after the restart", || {
        let now = rig.clock.now_ms();
        let _ = supervisor.poll(&sample(Some(&rig.stack), now, false, false, None, (0, None)));
        supervisor.health(now).state == AudioState::Running
    });
}

#[test]
fn shutdown_releases_the_device_and_keeps_the_partial_speech_chunk() {
    let device = MockAudioSource::device("rig-mic", DeviceKind::Mic, RATE, 1);
    let rig = rig(AudioMode::Always, vec![device]);
    let id = rig.device.uid_hash;
    wait_for("the microphone to start", || rig.source.is_started(&id));
    // 2 s of speech and no silence after it: the chunk is still open.
    rig.source.deliver(&id, &speech(2_000), 160);
    wait_for("the speech to be read", || {
        rig.stack.devices().iter().any(|device| device.last_buffer_at.is_some())
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(rig.store.chunks().is_empty(), "nothing cut yet");

    rig.stack.stop_sources();
    assert!(!rig.source.is_started(&id), "the microphone is released first");
    rig.stack.flush_chunker();
    rig.stack.stop_stt();
    let chunks = rig.store.chunks();
    assert_eq!(chunks.len(), 1, "the partial chunk was stored");
    assert!(chunks[0].1.samples.len() >= usize::try_from(RATE).expect("rate"), "about 2 s");
}

#[test]
fn a_missing_microphone_is_reported_by_kind_without_its_id() {
    let rig = rig(AudioMode::Always, Vec::new());
    wait_for("the supervisor to see no device", || {
        rig.stack.devices().iter().any(|device| device.platform == Some(AudioReason::NoDevice))
    });
    let mut supervisor = AudioSupervisor::new(AudioMode::Always, None, T0);
    let _ = supervisor.poll(&sample(Some(&rig.stack), T0, false, false, None, (0, None)));
    let health = supervisor.health(T0);
    assert_eq!(health.state, AudioState::Degraded);
    assert_eq!(health.reasons, vec![AudioReason::NoDevice]);
    assert_eq!(health.devices[0].kind, AudioDeviceKind::Mic);
    assert_eq!(health.devices[0].state, AudioState::Degraded);
}

#[test]
fn meetings_only_keeps_devices_closed_between_meetings() {
    let device = MockAudioSource::device("rig-mic", DeviceKind::Mic, RATE, 1);
    let rig = rig(AudioMode::MeetingsOnly, vec![device]);
    std::thread::sleep(Duration::from_millis(600));
    assert!(!rig.source.is_started(&rig.device.uid_hash), "no meeting, no microphone");
    let mut supervisor = AudioSupervisor::new(AudioMode::MeetingsOnly, None, T0);
    let _ = supervisor.poll(&sample(Some(&rig.stack), T0 + 60_000, false, false, None, (0, None)));
    assert_eq!(supervisor.health(T0 + 60_000).state, AudioState::Running);
}
