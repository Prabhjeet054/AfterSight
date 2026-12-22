//! The audio conformance suite (ADR 0041) over the Windows adapters, on a
//! fake Windows (`FakeOs`), wired the way the daemon wires them:
//! `WindowsMicrophone` and `WindowsSystemAudio` behind `SplitSource`, feeding
//! an `AudioPipeline`, driven by the shared microphone and system-audio
//! supervisors. Runs on every CI leg. `tests/live_windows.rs` runs the same
//! suite on the real OS (`#[ignore]`).
//!
//! The fake opens a "capture thread" per stream that pushes a 250 Hz square
//! wave every 10 ms until it is closed, and counts open streams, so "stop
//! releases the device" is checked as the OS would see it.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aftersight_audio::conformance::{audio_source, locked_session_keeps_no_audio};
use aftersight_audio::engine::mic::{
    MicConfig, MicParts, MicPlatform, MicReason, MicSupervisor, Wake,
};
use aftersight_audio::engine::signals::{mic_users, MeetingPlatform};
use aftersight_audio::engine::system::{
    system_audio_device, SplitSource, SystemConfig, SystemParts, SystemReason, SystemScope,
    SystemSupervisor, TapPlan, Unavailable,
};
use aftersight_audio::mock::{CannedStt, EnergyVad, MockAudioStore, MockSystemState};
use aftersight_audio::{
    AudioDeviceInfo, AudioError, AudioGate, AudioParts, AudioPipeline, AudioSource, MeetingApps,
    PipelineConfig, RingProducer, VadFactory,
};
use aftersight_audio_windows::model::{
    AudioOs, Endpoint, Flow, LoopbackMode, LoopbackTarget, MicPrivacy, OpenRequest, ProcessEntry,
    Session, StreamCounters, TopWindow,
};
use aftersight_audio_windows::rules::endpoint_device_id;
use aftersight_audio_windows::{WindowsMeetingPlatform, WindowsMicrophone, WindowsSystemAudio};
use aftersight_core::{HealthState, SystemClock};

const OWN: u32 = 4_000;
const HEADSET: &str = "{0.0.1.00000000}.{11111111-0000-4000-8000-000000000001}";
const BUILT_IN: &str = "{0.0.1.00000000}.{22222222-0000-4000-8000-000000000002}";
const SPEAKERS: &str = "{0.0.0.00000000}.{33333333-0000-4000-8000-000000000003}";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct FakeStream {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

struct FakeOs {
    endpoints: Mutex<Vec<Endpoint>>,
    default_capture: Mutex<Option<String>>,
    privacy: Mutex<MicPrivacy>,
    deny_activation: AtomicBool,
    sessions: Mutex<Vec<Session>>,
    processes: Mutex<Vec<ProcessEntry>>,
    consent: Mutex<Vec<String>>,
    build: AtomicU32,
    open: AtomicUsize,
    opened: Mutex<Vec<OpenRequest>>,
}

impl FakeOs {
    fn new() -> Arc<Self> {
        let entry = |pid, parent, exe: &str| ProcessEntry { pid, parent, exe: exe.to_owned() };
        Arc::new(Self {
            endpoints: Mutex::new(vec![endpoint(HEADSET, "Headset"), endpoint(BUILT_IN, "Array")]),
            default_capture: Mutex::new(Some(HEADSET.to_owned())),
            privacy: Mutex::new(MicPrivacy::Allowed),
            deny_activation: AtomicBool::new(false),
            sessions: Mutex::new(Vec::new()),
            processes: Mutex::new(vec![
                entry(100, 4, "services.exe"),
                entry(OWN, 100, "aftersightd.exe"),
                entry(200, 4, "explorer.exe"),
                entry(300, 200, "zoom.exe"),
                entry(301, 300, "zoom.exe"),
                entry(500, 200, "spotify.exe"),
            ]),
            consent: Mutex::new(Vec::new()),
            build: AtomicU32::new(26_100),
            open: AtomicUsize::new(0),
            opened: Mutex::new(Vec::new()),
        })
    }

    fn open_streams(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

fn endpoint(id: &str, name: &str) -> Endpoint {
    Endpoint { id: id.to_owned(), name: name.to_owned(), sample_rate: 48_000, channels: 2 }
}

impl AudioOs for FakeOs {
    type Stream = FakeStream;

    fn endpoints(&self) -> Result<Vec<Endpoint>, AudioError> {
        Ok(lock(&self.endpoints).clone())
    }
    fn default_capture(&self) -> Option<String> {
        lock(&self.default_capture).clone()
    }
    fn default_render(&self) -> Option<Endpoint> {
        Some(endpoint(SPEAKERS, "Speakers"))
    }
    fn mic_privacy(&self) -> MicPrivacy {
        *lock(&self.privacy)
    }
    fn sessions(&self) -> Vec<Session> {
        lock(&self.sessions).clone()
    }
    fn processes(&self) -> Vec<ProcessEntry> {
        lock(&self.processes).clone()
    }
    fn consent_in_use(&self) -> Vec<String> {
        lock(&self.consent).clone()
    }
    fn windows(&self) -> (Vec<TopWindow>, Option<u32>) {
        let zoom = TopWindow { pid: 300, title: "Zoom Meeting".to_owned(), on_screen: true };
        let private = TopWindow { pid: 500, title: "Song by Someone".to_owned(), on_screen: true };
        (vec![zoom, private], Some(300))
    }
    fn build(&self) -> u32 {
        self.build.load(Ordering::SeqCst)
    }
    fn own_pid(&self) -> u32 {
        OWN
    }
    fn open(
        &self,
        request: &OpenRequest,
        mut sink: RingProducer,
        counters: Arc<StreamCounters>,
        _deadline: Instant,
    ) -> Result<FakeStream, AudioError> {
        if matches!(request, OpenRequest::Mic { .. }) && self.deny_activation.load(Ordering::SeqCst)
        {
            return Err(AudioError::PermissionDenied);
        }
        lock(&self.opened).push(request.clone());
        let (rate, channels) = match request {
            OpenRequest::Mic { sample_rate, channels, .. }
            | OpenRequest::Loopback { sample_rate, channels, .. } => (*sample_rate, *channels),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let running = Arc::clone(&stop);
        self.open.fetch_add(1, Ordering::SeqCst);
        let thread = std::thread::spawn(move || {
            let frames = usize::try_from(rate / 100).unwrap_or(480);
            let half = usize::try_from(rate / 500).unwrap_or(96).max(1);
            let mut buffer = Vec::with_capacity(frames * usize::from(channels));
            for frame in 0..frames {
                let value = if (frame / half).is_multiple_of(2) { 0.3 } else { -0.3 };
                buffer.extend(std::iter::repeat_n(value, usize::from(channels)));
            }
            while !running.load(Ordering::SeqCst) {
                sink.push(&buffer);
                counters.count(frames as u64, false);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        Ok(FakeStream { stop, thread })
    }
    fn close(&self, stream: FakeStream) -> Result<(), AudioError> {
        stream.stop.store(true, Ordering::SeqCst);
        let _ = stream.thread.join();
        self.open.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }
}

/// The OS calls back on its own: just wait.
fn wait(_: &AudioDeviceInfo) {
    std::thread::sleep(Duration::from_millis(100));
}

fn headset_info(mic: &WindowsMicrophone<FakeOs>) -> AudioDeviceInfo {
    mic.list_devices()
        .into_iter()
        .find(|info| info.uid_hash == endpoint_device_id(HEADSET))
        .expect("the headset is listed")
}

// ---------------------------------------------------------------------------
// The conformance suite
// ---------------------------------------------------------------------------

#[test]
fn the_microphone_passes_the_audio_source_contract() {
    let os = FakeOs::new();
    let mic = WindowsMicrophone::new(Arc::clone(&os)).unwrap();
    let info = headset_info(&mic);
    audio_source(&mic, &info, &wait);
    assert_eq!(os.open_streams(), 0, "every stream was released");
}

#[test]
fn system_audio_passes_the_audio_source_contract() {
    let os = FakeOs::new();
    let system = WindowsSystemAudio::new(Arc::clone(&os)).unwrap();
    aftersight_audio::engine::system::SystemPlatform::set_plan(
        &system,
        TapPlan::GlobalExcluding(vec![OWN]),
    );
    let info = system.device();
    audio_source(&system, &info, &wait);
    assert_eq!(os.open_streams(), 0);
    let opened = lock(&os.opened).clone();
    assert!(opened.iter().all(|request| matches!(
        request,
        OpenRequest::Loopback {
            target: LoopbackTarget { mode: LoopbackMode::Exclude, pid: OWN },
            sample_rate: 48_000,
            channels: 1,
        }
    )));
}

#[test]
fn a_locked_session_keeps_no_audio_from_either_stream() {
    let os = FakeOs::new();
    let mic = Arc::new(WindowsMicrophone::new(Arc::clone(&os)).unwrap());
    let system = Arc::new(WindowsSystemAudio::new(Arc::clone(&os)).unwrap());
    aftersight_audio::engine::system::SystemPlatform::set_plan(
        system.as_ref(),
        TapPlan::GlobalExcluding(vec![OWN]),
    );
    let split: Arc<dyn AudioSource> =
        Arc::new(SplitSource { mic: mic.clone(), system: system.clone() });
    locked_session_keeps_no_audio(&split, &headset_info(&mic), &wait);
    locked_session_keeps_no_audio(&split, &system.device(), &wait);
    assert_eq!(os.open_streams(), 0);
}

// ---------------------------------------------------------------------------
// The supervisors over the Windows adapters
// ---------------------------------------------------------------------------

struct Rig {
    os: Arc<FakeOs>,
    mic: MicSupervisor,
    system: SystemSupervisor,
    pipeline: AudioPipeline,
    state: Arc<MockSystemState>,
}

impl Rig {
    fn new() -> Self {
        let os = FakeOs::new();
        let microphone = Arc::new(WindowsMicrophone::new(Arc::clone(&os)).unwrap());
        let loopback = Arc::new(WindowsSystemAudio::new(Arc::clone(&os)).unwrap());
        let state = Arc::new(MockSystemState::default());
        let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
        let pipeline = AudioPipeline::new(AudioParts {
            source: Arc::new(SplitSource { mic: microphone.clone(), system: loopback.clone() }),
            vad,
            stt: Arc::new(CannedStt::new(&["x"])),
            diarizer: None,
            gate: AudioGate::always(state.clone()),
            store: Arc::new(MockAudioStore::default()),
            clock: Arc::new(SystemClock),
            config: PipelineConfig::default(),
        });
        let mic = MicSupervisor::new(MicParts {
            pipeline: pipeline.clone(),
            platform: microphone as Arc<dyn MicPlatform>,
            system: state.clone(),
            clock: Arc::new(SystemClock),
            wake: Arc::new(Wake::default()),
            config: MicConfig::default(),
        });
        let system = SystemSupervisor::new(SystemParts {
            pipeline: pipeline.clone(),
            platform: loopback,
            system: state.clone(),
            clock: Arc::new(SystemClock),
            wake: Arc::new(Wake::default()),
            config: SystemConfig::default(),
        });
        Self { os, mic, system, pipeline, state }
    }

    fn tick(&self) {
        self.mic.tick();
        self.system.tick();
    }

    fn mic_state(&self) -> (HealthState, Option<MicReason>) {
        let health = self.mic.health();
        (health.state, health.reason)
    }

    fn system_state(&self) -> (HealthState, Option<SystemReason>) {
        let health = self.system.health();
        (health.state, health.reason)
    }
}

#[test]
fn lock_and_pause_stop_both_streams_and_release_the_devices() {
    let rig = Rig::new();
    rig.mic.set_enabled(true);
    rig.system.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Running, None));
    assert_eq!(rig.system_state(), (HealthState::Running, None));
    assert_eq!(rig.os.open_streams(), 2);

    // Win+L or a user switch (WTS_SESSION_LOCK / WTS_CONSOLE_DISCONNECT).
    rig.state.set_locked(true);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Paused, Some(MicReason::Locked)));
    assert_eq!(rig.system_state(), (HealthState::Paused, Some(SystemReason::Locked)));
    assert_eq!(rig.os.open_streams(), 0, "the devices are released: the mic indicator turns off");
    assert!(rig.pipeline.devices().is_empty());

    rig.state.set_locked(false);
    rig.tick();
    assert_eq!(rig.os.open_streams(), 2);
    rig.state.set_paused(true);
    rig.tick();
    assert_eq!(rig.os.open_streams(), 0);
}

#[test]
fn microphone_privacy_off_faults_as_permission_denied() {
    // The store says "Deny".
    let rig = Rig::new();
    *lock(&rig.os.privacy) = MicPrivacy::Denied;
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Faulted, Some(MicReason::PermissionDenied)));
    assert_eq!(rig.os.open_streams(), 0);

    // The store says nothing, but the activation fails with E_ACCESSDENIED.
    let rig = Rig::new();
    rig.os.deny_activation.store(true, Ordering::SeqCst);
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Faulted, Some(MicReason::PermissionDenied)));
    // Turned back on in Settings, then resumed.
    rig.os.deny_activation.store(false, Ordering::SeqCst);
    rig.tick();
    assert_eq!(rig.mic_state().1, Some(MicReason::PermissionDenied), "held until resume");
    rig.mic.resume();
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Running, None));
}

#[test]
fn turning_microphone_privacy_off_while_recording_faults_as_permission_denied() {
    let rig = Rig::new();
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Running, None));
    // Settings > Privacy > Microphone, "Let desktop apps access" turned off.
    *lock(&rig.os.privacy) = MicPrivacy::Denied;
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Faulted, Some(MicReason::PermissionDenied)));
    assert_eq!(rig.os.open_streams(), 0, "the device is released");
    // The system-audio stream is a different switch: untouched.
    rig.system.set_enabled(true);
    rig.tick();
    assert_eq!(rig.system_state(), (HealthState::Running, None));
}

#[test]
fn a_new_default_communications_device_moves_the_microphone() {
    let rig = Rig::new();
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic.health().device, Some(endpoint_device_id(HEADSET)));
    // OnDefaultDeviceChanged(eCapture, eCommunications, BUILT_IN).
    *lock(&rig.os.default_capture) = Some(BUILT_IN.to_owned());
    rig.tick();
    assert_eq!(rig.mic.health().device, Some(endpoint_device_id(BUILT_IN)));
    assert_eq!(rig.os.open_streams(), 1, "the old stream was closed first");
    // OnDeviceRemoved / OnDeviceStateChanged: the headset is unplugged while
    // it is the default, and nothing replaces it.
    *lock(&rig.os.default_capture) = None;
    lock(&rig.os.endpoints).retain(|endpoint| endpoint.id != BUILT_IN);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Degraded, Some(MicReason::NoDevice)));
    assert_eq!(rig.os.open_streams(), 0);
}

#[test]
fn an_excluded_app_playing_pauses_system_audio_until_it_stops() {
    let rig = Rig::new();
    rig.system.set_excluded(vec!["spotify.exe".to_owned()]);
    rig.system.set_enabled(true);
    rig.mic.set_enabled(true);
    *lock(&rig.os.sessions) = vec![Session { pid: 500, flow: Flow::Render, active: true }];
    rig.tick();
    assert_eq!(rig.system_state(), (HealthState::Paused, Some(SystemReason::ExcludedAppActive)));
    assert_eq!(rig.os.open_streams(), 1, "only the microphone runs");
    assert!(rig.pipeline.gate().policy().excluded_app_audio);

    *lock(&rig.os.sessions) = vec![Session { pid: 500, flow: Flow::Render, active: false }];
    rig.tick();
    assert_eq!(rig.system_state(), (HealthState::Running, None));
    assert_eq!(rig.os.open_streams(), 2);
    assert!(!rig.pipeline.gate().policy().excluded_app_audio);
}

#[test]
fn meetings_only_loopback_includes_the_meeting_apps_tree() {
    let rig = Rig::new();
    rig.system.set_scope(SystemScope::Apps(vec!["zoom.exe".to_owned()]));
    rig.system.set_enabled(true);
    rig.tick();
    assert_eq!(rig.system_state(), (HealthState::Running, None));
    assert_eq!(rig.system.running_plan(), Some(TapPlan::Only(vec![300])));
    let last = lock(&rig.os.opened).last().cloned().unwrap();
    assert!(matches!(
        last,
        OpenRequest::Loopback {
            target: LoopbackTarget { mode: LoopbackMode::Include, pid: 300 },
            ..
        }
    ));
}

#[test]
fn an_old_build_leaves_system_audio_unavailable_and_opens_nothing() {
    let rig = Rig::new();
    rig.os.build.store(19_045, Ordering::SeqCst);
    rig.system.set_enabled(true);
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(
        rig.system_state(),
        (
            HealthState::Stopped,
            Some(SystemReason::Unavailable(Unavailable::WindowsBuildTooOld { build: 19_045 }))
        )
    );
    assert_eq!(rig.mic_state(), (HealthState::Running, None), "the microphone is unaffected");
    let opened = lock(&rig.os.opened).clone();
    assert!(
        opened.iter().all(|request| matches!(request, OpenRequest::Mic { .. })),
        "no loopback of any kind was opened"
    );
    // The system device is not even listed.
    let system = WindowsSystemAudio::new(Arc::clone(&rig.os)).unwrap();
    assert!(system.list_devices().is_empty());
    assert!(system
        .start(
            &system_audio_device(),
            aftersight_audio::ring_for(48_000, 1).0,
            Instant::now() + Duration::from_secs(2)
        )
        .is_err());
}

// ---------------------------------------------------------------------------
// Meeting signals
// ---------------------------------------------------------------------------

#[test]
fn another_apps_capture_session_is_a_meeting_signal_and_ours_is_not() {
    let os = FakeOs::new();
    let platform = WindowsMeetingPlatform::new(Arc::clone(&os), MeetingApps::builtin());
    // Only our own capture session.
    *lock(&os.sessions) = vec![Session { pid: OWN, flow: Flow::Capture, active: true }];
    let (in_use, users) = mic_users(&platform.audio(Instant::now()));
    assert!(!in_use && users.is_empty());
    // Zoom's helper records.
    lock(&os.sessions).push(Session { pid: 301, flow: Flow::Capture, active: true });
    let (in_use, users) = mic_users(&platform.audio(Instant::now()));
    assert!(in_use);
    assert_eq!(users, ["zoom.exe"]);
    // The consent store cross-check names an app no session shows.
    *lock(&os.sessions) = Vec::new();
    *lock(&os.consent) = vec!["discord.exe".to_owned(), "aftersightd.exe".to_owned()];
    let (in_use, users) = mic_users(&platform.audio(Instant::now()));
    assert!(in_use);
    assert_eq!(users, ["discord.exe"]);
}

#[test]
fn only_meeting_relevant_window_titles_are_kept() {
    let os = FakeOs::new();
    let platform = WindowsMeetingPlatform::new(Arc::clone(&os), MeetingApps::builtin());
    let apps = platform.apps();
    assert_eq!(apps.frontmost.as_deref(), Some("zoom.exe"));
    assert!(apps.running.contains(&"spotify.exe".to_owned()));
    let titles: Vec<&str> = apps.windows.iter().map(|w| w.title.as_str()).collect();
    assert_eq!(titles, ["Zoom Meeting"], "a song title is captured text and is dropped");
}
