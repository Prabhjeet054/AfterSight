//! Testing prompt 07: system audio on a real Mac.
//!
//! Tests that create a process tap are `#[ignore]`: starting a tap shows the
//! system-audio prompt the first time, and they play tones. Run them on
//! macOS 14.2+ with the steps in docs/testing/macos-audio-system.md:
//!
//! ```text
//! cargo test -p aftersight-audio-macos --test system_live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The detector and the simulated-old-macOS path run in every test pass.
#![cfg(target_os = "macos")]

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_audio::mock::{
    CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState,
};
use aftersight_audio::{
    AudioDeviceInfo, AudioParts, AudioPipeline, AudioSource, DeviceKind, PipelineConfig, VadFactory,
};
use aftersight_audio_macos::{
    audio_object_counts, plan, system_audio_device, MacSystemAudio, MicConfig, MicParts,
    MicPermission, MicPlatform, MicSnapshot, MicSupervisor, SplitSource, SystemConfig, SystemParts,
    SystemPlatform, SystemReason, SystemScope, SystemSupervisor, TapPlan, Unavailable, Wake,
};
use aftersight_core::{HealthState, TestClock};
use common::live::{afplay, capture, deadline, music, temp_dir};
use common::{absent, present, strength, write_tone};

fn report(label: &str, hz: f32, strengths: &[f32]) {
    let shown: Vec<String> = strengths.iter().map(|s| format!("{s:.0}")).collect();
    println!("{label} {hz} Hz strength per second (x median): [{}]", shown.join(", "));
}

// ----------------------------------------------------------------------------
// Runs everywhere
// ----------------------------------------------------------------------------

#[test]
fn the_detector_tells_a_present_tone_from_an_absent_one() {
    let mut mixed = common::tone(16_000, 2_000.0, 6.0, 0.3);
    let mut noise = 0x9e37_79b9_u32;
    for sample in &mut mixed {
        noise ^= noise << 13;
        noise ^= noise >> 17;
        noise ^= noise << 5;
        #[allow(clippy::cast_precision_loss)]
        let n = (noise as f32 / u32::MAX as f32 - 0.5) * 0.02;
        *sample += n;
    }
    assert!(present(&strength(&mixed, 2_000.0)));
    assert!(absent(&strength(&mixed, 1_000.0)), "{:?}", strength(&mixed, 1_000.0));
    // A faint 1 kHz leak (-30 dB under the 2 kHz tone) is not "absent".
    let leak = common::tone(16_000, 1_000.0, 6.0, 0.01);
    let leaky: Vec<f32> = mixed.iter().zip(&leak).map(|(a, b)| a + b).collect();
    assert!(!absent(&strength(&leaky, 1_000.0)));
}

struct MicFake(MicSnapshot);

impl MicPlatform for MicFake {
    fn snapshot(&self, _: Instant) -> Option<MicSnapshot> {
        Some(self.0.clone())
    }
}

struct Rig {
    sys: SystemSupervisor,
    mic: MicSupervisor,
    audio: Arc<MacSystemAudio>,
    mic_source: Arc<MockAudioSource>,
    mic_device: AudioDeviceInfo,
    state: Arc<MockSystemState>,
    clock: Arc<TestClock>,
}

impl Rig {
    fn new(audio: MacSystemAudio) -> Self {
        let audio = Arc::new(audio);
        let mic_device =
            MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, 48_000, 1);
        let mic_source = Arc::new(MockAudioSource::new(vec![mic_device.clone()]));
        let state = Arc::new(MockSystemState::default());
        let clock = Arc::new(TestClock::new(1_700_000_000_000));
        let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
        let pipeline = AudioPipeline::new(AudioParts {
            source: Arc::new(SplitSource { mic: mic_source.clone(), system: audio.clone() }),
            vad,
            stt: Arc::new(CannedStt::new(&["x"])),
            diarizer: None,
            gate: aftersight_audio::AudioGate::always(state.clone()),
            store: Arc::new(MockAudioStore::default()),
            clock: clock.clone(),
            config: PipelineConfig::default(),
        });
        let sys = SystemSupervisor::new(SystemParts {
            pipeline: pipeline.clone(),
            platform: audio.clone(),
            system: state.clone(),
            clock: clock.clone(),
            wake: Arc::new(Wake::default()),
            config: SystemConfig::default(),
        });
        let mic = MicSupervisor::new(MicParts {
            pipeline,
            platform: Arc::new(MicFake(MicSnapshot {
                permission: MicPermission::Authorized,
                devices: vec![mic_device.clone()],
                default_input: Some(mic_device.uid_hash),
                default_input_running: None,
            })),
            system: state.clone(),
            clock: clock.clone(),
            wake: Arc::new(Wake::default()),
            config: MicConfig::default(),
        });
        sys.set_enabled(true);
        mic.set_enabled(true);
        Self { sys, mic, audio, mic_source, mic_device, state, clock }
    }

    fn tick(&self) {
        self.clock.advance(1_000);
        self.sys.tick();
        self.mic.tick();
    }

    fn system(&self) -> (HealthState, Option<SystemReason>) {
        let health = self.sys.health();
        (health.state, health.reason)
    }
}

/// Item 5, with the "test flag": the same Mac, behaving as macOS 14.1.
#[test]
fn without_taps_system_audio_is_unavailable_and_the_mic_keeps_running() {
    let before = audio_object_counts();
    let audio = MacSystemAudio::simulating_macos(Arc::new(Wake::default()), 14, 1).unwrap();
    assert_eq!(audio.availability(), Err(Unavailable::OsTooOld { major: 14, minor: 1 }));
    let rig = Rig::new(audio);
    for _ in 0..5 {
        rig.tick();
    }
    assert_eq!(
        rig.system(),
        (
            HealthState::Stopped,
            Some(SystemReason::Unavailable(Unavailable::OsTooOld { major: 14, minor: 1 }))
        )
    );
    let guidance = rig.sys.health().guidance().unwrap();
    assert!(
        guidance.contains("macOS 14.2") && guidance.contains("microphone keeps recording"),
        "{guidance}"
    );
    assert_eq!(rig.mic.health().state, HealthState::Running);
    assert!(rig.mic_source.is_started(&rig.mic_device.uid_hash), "the microphone stream runs");
    // Even asked directly, no tap is made: the tap functions were never resolved.
    let (producer, _consumer) = aftersight_audio::ring_for(48_000, 1);
    rig.audio.set_plan(TapPlan::GlobalExcluding(Vec::new()));
    assert!(rig.audio.start(&system_audio_device(), producer, deadline()).is_err());
    assert_eq!(rig.audio.tap_callbacks(), (0, 0));
    assert_eq!(audio_object_counts().1, before.1, "no tap exists");
}

// ----------------------------------------------------------------------------
// Live (#[ignore]): docs/testing/macos-audio-system.md
// ----------------------------------------------------------------------------

/// Item 3, without a tap: while this process plays, the HAL lists it as a
/// playing audio process, and the global plan excludes exactly it.
#[test]
#[ignore = "plays a quiet 1 kHz tone for 2 s"]
fn our_own_playing_process_is_listed_and_excluded_from_every_plan() {
    let audio = MacSystemAudio::new(Arc::new(Wake::default())).unwrap();
    let _tone = common::player::play(1_000.0, 0.05);
    std::thread::sleep(Duration::from_millis(1_500));
    let snapshot = audio.snapshot(deadline()).expect("snapshot");
    let own: Vec<_> = snapshot.processes.iter().filter(|p| p.pid == snapshot.own_pid).collect();
    println!("own process objects: {own:?}");
    assert_eq!(own.len(), 1, "this process should be one HAL audio process");
    assert!(own[0].running_output, "this process is playing");
    let global = plan(&SystemScope::Global, &[], &snapshot).unwrap();
    assert!(!global.captures(own[0].object));
    let ours =
        SystemScope::Apps(vec![own[0].bundle_id.clone().unwrap_or_else(|| "none".to_owned())]);
    assert!(plan(&ours, &[], &snapshot).is_none_or(|only| !only.captures(own[0].object)));
}

/// Item 1 (system half).
#[test]
#[ignore = "creates a process tap (system-audio prompt) and plays a 1 kHz tone"]
fn the_system_stream_contains_a_played_tone() {
    let dir = temp_dir("tone");
    let path = dir.0.join("tone-1k.wav");
    write_tone(&path, 1_000.0, 20.0, 0.5);
    let _player = afplay(&path);
    let got = capture(&[], 15);
    let strengths = strength(&got.mono16, 1_000.0);
    report("system", 1_000.0, &strengths);
    println!(
        "blocks with sound {} / silent {}; overruns {}",
        got.blocks.0, got.blocks.1, got.overruns
    );
    assert!(present(&strengths), "1 kHz not found in the system stream");
    assert_eq!(got.overruns, 0);
}

/// Item 1 (microphone half): wear headphones in a quiet room.
#[test]
#[ignore = "needs Microphone permission and headphones; plays a 1 kHz tone"]
fn the_mic_stream_does_not_contain_the_tone_with_headphones() {
    use aftersight_audio::{ring_for, Resampler16k};
    use aftersight_audio_macos::{microphone_permission, MacMicrophone};

    assert_eq!(
        microphone_permission(),
        MicPermission::Authorized,
        "grant Microphone to this terminal first; not opening the microphone, which would prompt"
    );
    let dir = temp_dir("tone");
    let path = dir.0.join("tone-1k.wav");
    write_tone(&path, 1_000.0, 20.0, 0.5);
    let mic = MacMicrophone::new(Arc::new(Wake::default())).unwrap();
    let snapshot = mic.snapshot(deadline()).expect("snapshot");
    let default = snapshot.default_input.expect("an input device");
    let info = snapshot.devices.iter().find(|info| info.uid_hash == default).unwrap().clone();
    let _player = afplay(&path);
    let (producer, mut consumer) = ring_for(info.sample_rate, info.channels);
    let mut resampler =
        Resampler16k::new(info.sample_rate, info.channels, consumer.capacity()).unwrap();
    mic.start(&default, producer, deadline()).expect("start");
    let (mut raw, mut mono16) = (Vec::new(), Vec::new());
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(50));
        raw.clear();
        consumer.drain(&mut raw);
        resampler.process(&raw, &mut mono16).unwrap();
    }
    mic.stop(&default, deadline()).expect("stop");
    let strengths = strength(&mono16[32_000.min(mono16.len())..], 1_000.0);
    report("mic", 1_000.0, &strengths);
    assert!(absent(&strengths), "the microphone picked up the tone: are headphones on?");
}

/// Item 2.
#[test]
#[ignore = "creates a process tap, controls Music (Automation prompt), plays 1 kHz and 2 kHz tones"]
fn an_excluded_app_is_absent_while_other_sound_is_captured() {
    let dir = temp_dir("exclusion");
    let (one, two) = (dir.0.join("tone-1k.wav"), dir.0.join("tone-2k.wav"));
    write_tone(&one, 1_000.0, 30.0, 0.5);
    write_tone(&two, 2_000.0, 30.0, 0.5);
    let _music = music(&one);
    let _afplay = afplay(&two);
    std::thread::sleep(Duration::from_secs(2));
    let excluded = vec!["com.apple.Music".to_owned()];
    let got = capture(&excluded, 15);
    let music_processes: Vec<_> = got
        .snapshot
        .processes
        .iter()
        .filter(|p| {
            p.bundle_id
                .as_deref()
                .is_some_and(|b| aftersight_audio_macos::bundle_matches(b, "com.apple.Music"))
        })
        .collect();
    println!("Music processes: {music_processes:?}; plan {:?}", got.plan);
    assert!(
        music_processes.iter().any(|p| p.running_output),
        "Music is not playing; the test would prove nothing"
    );
    assert!(music_processes.iter().all(|p| !got.plan.captures(p.object)));
    let (k1, k2) = (strength(&got.mono16, 1_000.0), strength(&got.mono16, 2_000.0));
    report("system", 1_000.0, &k1);
    report("system", 2_000.0, &k2);
    assert!(present(&k2), "afplay's 2 kHz tone is missing");
    assert!(absent(&k1), "Music's 1 kHz tone reached the tap");
}

/// Item 3.
#[test]
#[ignore = "creates a process tap and plays 1 kHz (from this process) and 2 kHz (afplay)"]
fn our_own_sound_never_reaches_the_tap() {
    let dir = temp_dir("own");
    let two = dir.0.join("tone-2k.wav");
    write_tone(&two, 2_000.0, 25.0, 0.5);
    let _ours = common::player::play(1_000.0, 0.5);
    let _afplay = afplay(&two);
    std::thread::sleep(Duration::from_secs(2));
    let got = capture(&[], 15);
    let own = got
        .snapshot
        .processes
        .iter()
        .find(|p| p.pid == got.snapshot.own_pid)
        .expect("we are an audio process");
    assert!(own.running_output);
    assert!(!got.plan.captures(own.object));
    let (k1, k2) = (strength(&got.mono16, 1_000.0), strength(&got.mono16, 2_000.0));
    report("system", 1_000.0, &k1);
    report("system", 2_000.0, &k2);
    assert!(present(&k2), "afplay's 2 kHz tone is missing");
    assert!(absent(&k1), "our own 1 kHz tone reached the tap");
}

/// Waits up to 2 s for the in-process (devices, taps) count to equal
/// `want`; returns how long it took.
fn settle_to(want: (usize, usize)) -> Duration {
    let started = Instant::now();
    while audio_object_counts() != want && started.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(5));
    }
    started.elapsed()
}

fn public_device_count() -> usize {
    let out = std::process::Command::new("/usr/sbin/system_profiler")
        .args(["SPAudioDataType", "-json"])
        .output()
        .expect("system_profiler");
    String::from_utf8_lossy(&out.stdout).matches("\"coreaudio_device_srate\"").count()
}

/// Item 6.
#[test]
#[ignore = "creates and destroys a process tap 40 times (system-audio prompt on first use)"]
fn twenty_lock_and_pause_cycles_leave_no_tap_or_aggregate_behind() {
    let before = (audio_object_counts(), public_device_count());
    println!(
        "before: (devices, taps) seen here {:?}; system_profiler devices {}",
        before.0, before.1
    );
    {
        let rig = Rig::new(MacSystemAudio::new(Arc::new(Wake::default())).unwrap());
        let wait_running = |rig: &Rig| {
            // A first start may fail on the format (then waits out the 10 s window).
            for _ in 0..15 {
                rig.tick();
                if rig.system() == (HealthState::Running, None) {
                    return;
                }
            }
            panic!("system audio did not start: {:?}", rig.system());
        };
        wait_running(&rig);
        let running = audio_object_counts();
        println!("running: {running:?}");
        assert_eq!(running.1, before.0 .1 + 1, "one tap while running");
        let release_times = Mutex::new(Vec::new());
        let mut settle_times = Vec::new();
        for cycle in 0..20 {
            for (lock, pause) in [(true, false), (false, true)] {
                rig.state.set_locked(lock);
                rig.state.set_paused(pause);
                let started = Instant::now();
                rig.tick();
                release_times.lock().unwrap().push(started.elapsed());
                assert_eq!(rig.system().0, HealthState::Paused, "cycle {cycle}");
                // Core Audio may update its object lists after a destroy returns.
                settle_times.push(settle_to(before.0));
                assert_eq!(
                    audio_object_counts(),
                    before.0,
                    "cycle {cycle}: tap and aggregate released"
                );
                rig.state.set_locked(false);
                rig.state.set_paused(false);
                wait_running(&rig);
                settle_to(running);
                assert_eq!(audio_object_counts(), running, "cycle {cycle}: recreated");
            }
        }
        let times = release_times.into_inner().unwrap();
        let worst = times.iter().max().unwrap();
        let settle_worst = settle_times.iter().max().unwrap();
        println!(
            "{} releases, worst release {worst:?}, worst until the object lists showed it {settle_worst:?}; restarts {}",
            times.len(),
            rig.sys.restarts()
        );
        assert!(*worst < Duration::from_secs(2));
        rig.sys.set_enabled(false);
        rig.tick();
    }
    let settle = settle_to(before.0);
    let after = (audio_object_counts(), public_device_count());
    println!("final release showed in the object lists after {settle:?}");
    println!("after: {:?}; system_profiler devices {}", after.0, after.1);
    assert_eq!(after, before, "a tap or aggregate device leaked");
}

// ----------------------------------------------------------------------------
// Live (#[ignore]): meeting detection on a real call (Testing P1-11 item 6)
// ----------------------------------------------------------------------------

/// Join a real Zoom (app) call within the first minute, stay about 3
/// minutes, leave, and let the test run on. It reads the real signals once
/// a second (snapshots only: no stream, no tap, no prompt) and checks that
/// the meeting starts within 15 s of another app taking the microphone and
/// ends within 90 s of it letting go. Prints bundle ids and times only,
/// never window titles.
///
/// For a browser call, give the meeting URL screen capture would have seen:
/// `AFTERSIGHT_MEETING_URL=https://meet.google.com/... AFTERSIGHT_MEETING_BROWSER=com.google.Chrome`.
/// Length: `AFTERSIGHT_MEETING_LIVE_SECS` (default 360).
///
/// ```text
/// cargo test -p aftersight-audio-macos --test system_live meeting_detection_on_a_real_call -- --ignored --nocapture
/// ```
#[test]
#[ignore = "needs a person to join and leave a real call"]
fn meeting_detection_on_a_real_call() {
    use aftersight_audio::{
        MeetingApps, MeetingSignalSource, MeetingStateMachine, MeetingTimings, MeetingTransition,
    };
    use aftersight_audio_macos::{BrowserUrls, MacMeetingPlatform, MacMicrophone, PlatformSignals};

    let seconds: u64 = std::env::var("AFTERSIGHT_MEETING_LIVE_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(360);
    let wake = Arc::new(Wake::default());
    let mic = MacMicrophone::new(Arc::clone(&wake)).expect("mic control thread");
    let system = MacSystemAudio::new(wake).expect("tap control thread");
    let apps = MeetingApps::builtin();
    let urls = BrowserUrls::default();
    let browser_url = std::env::var("AFTERSIGHT_MEETING_URL").ok();
    let browser = std::env::var("AFTERSIGHT_MEETING_BROWSER").unwrap_or_default();
    let mut source =
        PlatformSignals::new(MacMeetingPlatform::new(mic, system), apps.clone(), urls.clone());
    let mut machine = MeetingStateMachine::new(apps.clone(), MeetingTimings::default());

    let begin = Instant::now();
    let mut mic_first: Option<u64> = None;
    let mut mic_last: Option<u64> = None;
    let mut started: Option<u64> = None;
    let mut ended: Option<u64> = None;
    println!("join a call now; polling for {seconds} s");
    for second in 0..seconds {
        if let Some(url) = &browser_url {
            urls.note(&apps, &browser, url, Instant::now());
        }
        let signals = source.poll();
        let context = aftersight_audio::classify(&apps, &signals);
        if context.is_some() {
            mic_first.get_or_insert(second);
            mic_last = Some(second);
        }
        let now = i64::try_from(second * 1_000).expect("ms");
        for transition in machine.observe(now, &signals) {
            match transition {
                MeetingTransition::Started { context, .. } => {
                    started.get_or_insert(second);
                    println!("{second:>4} s  started: {:?} by {:?}", context.app, context.reason);
                }
                MeetingTransition::Ended { .. } => {
                    ended.get_or_insert(second);
                    println!("{second:>4} s  ended");
                }
                other => println!("{second:>4} s  {other:?}"),
            }
        }
        if second % 15 == 0 {
            println!(
                "{second:>4} s  phase {:?}; mic by others {}; mic users {:?}",
                machine.phase(),
                signals.mic_in_use_by_others,
                signals.mic_users
            );
        }
        let next = begin + Duration::from_secs(second + 1);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    let first = mic_first.expect("a meeting context was seen (did you join a call?)");
    let start = started.expect("a meeting started");
    println!("meeting signals from {first} s to {mic_last:?} s; started at {start} s, ended at {ended:?} s");
    assert!(start - first <= 15, "detected {} s after the call took the mic", start - first);
    let last = mic_last.expect("last sighting");
    let end = ended.expect("the meeting ended (leave the call at least 90 s before the end)");
    assert!(end - last <= 90, "ended {} s after leaving", end - last);
}
