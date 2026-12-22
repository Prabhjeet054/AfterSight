use std::sync::atomic::AtomicU64;

use crate::mock::{CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState};
use crate::{AudioParts, AudioSource, PipelineConfig, RingProducer, VadFactory};
use aftersight_core::TestClock;

use super::*;
use crate::engine::mic::{
    MicConfig, MicParts, MicPermission, MicPlatform, MicSnapshot, MicSupervisor,
};

const OWN_PID: i32 = 4_242;

fn process(object: u32, pid: i32, bundle: &str, playing: bool) -> AudioProcess {
    AudioProcess {
        object,
        pid,
        bundle_id: Some(bundle.to_owned()),
        running_output: playing,
        running_input: false,
    }
}

fn snapshot(processes: Vec<AudioProcess>, output: Option<(u8, u32)>) -> SystemSnapshot {
    SystemSnapshot {
        output: output.map(|(n, rate)| OutputDevice {
            uid_hash: AudioDeviceId::from_uid(&format!("output-{n}")),
            sample_rate: rate,
        }),
        processes,
        own_pid: OWN_PID,
        tap_rate: None,
    }
}

fn desktop() -> Vec<AudioProcess> {
    vec![
        process(10, OWN_PID, "com.aftersight.daemon", false),
        process(11, 500, "com.aftersight.app", false),
        process(20, 600, "us.zoom.xos", false),
        process(30, 700, "com.google.Chrome", false),
        process(31, 701, "com.google.Chrome.helper", true),
        process(40, 800, "com.spotify.client", true),
    ]
}

// ----------------------------------------------------------------------------
// Pure rules
// ----------------------------------------------------------------------------

#[test]
fn a_bundle_id_covers_its_helpers_and_nothing_else() {
    assert!(bundle_matches("com.google.Chrome", "com.google.Chrome"));
    assert!(bundle_matches("com.google.Chrome.helper.renderer", "com.google.Chrome"));
    assert!(!bundle_matches("com.google.ChromeCanary", "com.google.Chrome"));
    assert!(!bundle_matches("com.google", "com.google.Chrome"));
}

#[test]
fn the_global_tap_excludes_us_and_excluded_apps_with_their_helpers() {
    let excluded = vec!["com.google.Chrome".to_owned()];
    let plan = plan(&SystemScope::Global, &excluded, &snapshot(desktop(), Some((1, 48_000))));
    assert_eq!(plan, Some(TapPlan::GlobalExcluding(vec![10, 11, 30, 31])));
    let plan = plan.unwrap();
    assert!(plan.captures(20) && plan.captures(40));
    assert!(!plan.captures(10) && !plan.captures(31));
}

#[test]
fn a_meeting_scope_taps_only_the_meeting_app() {
    let zoom = SystemScope::Apps(vec!["us.zoom.xos".to_owned()]);
    assert_eq!(
        plan(&zoom, &[], &snapshot(desktop(), Some((1, 48_000)))),
        Some(TapPlan::Only(vec![20]))
    );
    // An excluded meeting app is never tapped, and we are never tapped.
    let both = SystemScope::Apps(vec!["us.zoom.xos".to_owned(), "com.aftersight.app".to_owned()]);
    assert_eq!(
        plan(&both, &["us.zoom.xos".to_owned()], &snapshot(desktop(), Some((1, 48_000)))),
        None
    );
    // The app has no audio process yet.
    let teams = SystemScope::Apps(vec!["com.microsoft.teams2".to_owned()]);
    assert_eq!(plan(&teams, &[], &snapshot(desktop(), Some((1, 48_000)))), None);
}

// ----------------------------------------------------------------------------
// Supervisor
// ----------------------------------------------------------------------------

struct FakePlatform {
    available: Mutex<Result<(), Unavailable>>,
    snapshot: Mutex<Option<SystemSnapshot>>,
    plans: Mutex<Vec<TapPlan>>,
    non_zero: AtomicU64,
    zero: AtomicU64,
    /// Behaves like Windows process loopback: one tree only.
    one_tree: std::sync::atomic::AtomicBool,
}

impl SystemPlatform for FakePlatform {
    fn availability(&self) -> Result<(), Unavailable> {
        *lock(&self.available)
    }
    fn snapshot(&self, _: Instant) -> Option<SystemSnapshot> {
        lock(&self.snapshot).clone()
    }
    fn set_plan(&self, plan: TapPlan) {
        lock(&self.plans).push(plan);
    }
    fn tap_callbacks(&self) -> (u64, u64) {
        (self.non_zero.load(Ordering::SeqCst), self.zero.load(Ordering::SeqCst))
    }
    fn plan(
        &self,
        scope: &SystemScope,
        excluded: &[String],
        snapshot: &SystemSnapshot,
    ) -> Option<TapPlan> {
        if !self.one_tree.load(Ordering::SeqCst) {
            return plan(scope, excluded, snapshot);
        }
        match plan(scope, excluded, snapshot)? {
            TapPlan::GlobalExcluding(_) => {
                Some(TapPlan::GlobalExcluding(vec![u32::try_from(snapshot.own_pid).ok()?]))
            }
            TapPlan::Only(objects) => Some(TapPlan::Only(objects.into_iter().take(1).collect())),
        }
    }
    fn must_pause(&self, plan: &TapPlan, excluded: &[String], snapshot: &SystemSnapshot) -> bool {
        self.one_tree.load(Ordering::SeqCst)
            && matches!(plan, TapPlan::GlobalExcluding(_))
            && snapshot.processes.iter().any(|p| {
                p.running_output
                    && p.pid != snapshot.own_pid
                    && p.bundle_id
                        .as_deref()
                        .is_some_and(|b| excluded.iter().any(|id| bundle_matches(b, id)))
            })
    }
    fn detects_denial(&self) -> bool {
        !self.one_tree.load(Ordering::SeqCst)
    }
}

struct MicFake(Mutex<MicSnapshot>);

impl MicPlatform for MicFake {
    fn snapshot(&self, _: Instant) -> Option<MicSnapshot> {
        Some(lock(&self.0).clone())
    }
}

struct Rig {
    sys: SystemSupervisor,
    mic: MicSupervisor,
    mic_device: AudioDeviceInfo,
    source: Arc<MockAudioSource>,
    platform: Arc<FakePlatform>,
    state: Arc<MockSystemState>,
    clock: Arc<TestClock>,
    gate: crate::AudioGate,
}

impl Rig {
    fn new() -> Self {
        let mic_device =
            MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, 48_000, 1);
        let system_device = AudioDeviceInfo {
            uid_hash: system_audio_device(),
            kind: DeviceKind::System,
            name: "System audio".to_owned(),
            sample_rate: 48_000,
            channels: 1,
        };
        let source = Arc::new(MockAudioSource::new(vec![mic_device.clone(), system_device]));
        let state = Arc::new(MockSystemState::default());
        let clock = Arc::new(TestClock::new(1_700_000_000_000));
        let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
        let pipeline = AudioPipeline::new(AudioParts {
            source: source.clone(),
            vad,
            stt: Arc::new(CannedStt::new(&["x"])),
            diarizer: None,
            gate: crate::AudioGate::always(state.clone()),
            store: Arc::new(MockAudioStore::default()),
            clock: clock.clone(),
            config: PipelineConfig::default(),
        });
        let platform = Arc::new(FakePlatform {
            available: Mutex::new(Ok(())),
            snapshot: Mutex::new(Some(snapshot(desktop(), Some((1, 48_000))))),
            plans: Mutex::new(Vec::new()),
            non_zero: AtomicU64::new(0),
            zero: AtomicU64::new(0),
            one_tree: std::sync::atomic::AtomicBool::new(false),
        });
        let gate = pipeline.gate().clone();
        let sys = SystemSupervisor::new(SystemParts {
            pipeline: pipeline.clone(),
            platform: platform.clone(),
            system: state.clone(),
            clock: clock.clone(),
            wake: Arc::new(Wake::default()),
            config: SystemConfig::default(),
        });
        let mic = MicSupervisor::new(MicParts {
            pipeline,
            platform: Arc::new(MicFake(Mutex::new(MicSnapshot {
                permission: MicPermission::Authorized,
                devices: vec![mic_device.clone()],
                default_input: Some(mic_device.uid_hash),
                default_input_running: None,
            }))),
            system: state.clone(),
            clock: clock.clone(),
            wake: Arc::new(Wake::default()),
            config: MicConfig::default(),
        });
        Self { sys, mic, mic_device, source, platform, state, clock, gate }
    }

    fn at_ms(&self, ms: i64) {
        self.clock.advance(1_700_000_000_000 + ms - self.clock.now_ms());
        self.sys.tick();
        self.mic.tick();
    }

    fn at(&self, seconds: i64) {
        self.at_ms(seconds * 1_000);
    }

    fn tapping(&self) -> bool {
        self.source.is_started(&system_audio_device())
    }

    fn mic_running(&self) -> bool {
        self.source.is_started(&self.mic_device.uid_hash)
    }

    fn state(&self) -> (HealthState, Option<SystemReason>) {
        let health = self.sys.health();
        (health.state, health.reason)
    }

    fn processes(&self, processes: Vec<AudioProcess>) {
        lock(&self.platform.snapshot).as_mut().unwrap().processes = processes;
    }

    fn output(&self, n: u8, rate: u32) {
        lock(&self.platform.snapshot).as_mut().unwrap().output = Some(OutputDevice {
            uid_hash: AudioDeviceId::from_uid(&format!("output-{n}")),
            sample_rate: rate,
        });
    }

    /// The tap delivered real sound.
    fn hear_sound(&self) {
        self.platform.non_zero.fetch_add(1, Ordering::SeqCst);
    }
}

fn enabled() -> Rig {
    let rig = Rig::new();
    rig.sys.set_excluded(vec!["com.google.Chrome".to_owned()]);
    rig.sys.set_enabled(true);
    rig.mic.set_enabled(true);
    rig
}

#[test]
fn nothing_is_tapped_until_system_audio_is_enabled() {
    let rig = Rig::new();
    rig.at(0);
    assert_eq!(rig.state(), (HealthState::Stopped, Some(SystemReason::Disabled)));
    assert!(!rig.tapping());
    assert!(lock(&rig.platform.plans).is_empty());
}

#[test]
fn an_enabled_tap_excludes_us_and_excluded_apps() {
    let rig = enabled();
    rig.at(0);
    assert_eq!(rig.state(), (HealthState::Running, None));
    assert!(rig.tapping());
    assert_eq!(
        lock(&rig.platform.plans).last(),
        Some(&TapPlan::GlobalExcluding(vec![10, 11, 30, 31]))
    );
}

#[test]
fn old_macos_makes_system_audio_unavailable_and_the_mic_keeps_going() {
    let rig = enabled();
    *lock(&rig.platform.available) = Err(Unavailable::OsTooOld { major: 14, minor: 1 });
    rig.at(0);
    let health = rig.sys.health();
    assert_eq!(
        (health.state, health.reason),
        (
            HealthState::Stopped,
            Some(SystemReason::Unavailable(Unavailable::OsTooOld { major: 14, minor: 1 }))
        )
    );
    assert!(health.guidance().unwrap().contains("14.2"));
    assert!(!rig.tapping());
    assert!(rig.mic_running(), "the microphone is unaffected");
}

#[test]
fn an_excluded_app_starting_audio_is_cut_out_at_once_even_inside_the_window() {
    let rig = enabled();
    rig.at(0);
    rig.output(2, 48_000);
    rig.at(1); // output change: restart, opens the 10 s window
    assert_eq!(rig.sys.restarts(), 1);
    // A Chrome renderer starts audio 1 s later: excluded right away.
    let mut processes = desktop();
    processes.push(process(32, 702, "com.google.Chrome.helper.renderer", true));
    rig.processes(processes);
    rig.at(2);
    assert_eq!(rig.sys.running_plan(), Some(TapPlan::GlobalExcluding(vec![10, 11, 30, 31, 32])));
    assert_eq!(rig.state(), (HealthState::Running, None));
}

#[test]
fn an_excluded_app_quitting_waits_for_the_window() {
    let rig = enabled();
    rig.at(0);
    rig.output(2, 48_000);
    rig.at(1); // window until 11
               // Chrome quits: the tap could exclude less, which captures more. It waits.
    rig.processes(desktop().into_iter().filter(|p| p.object < 30 || p.object >= 40).collect());
    rig.at(2);
    assert_eq!(rig.state(), (HealthState::Degraded, Some(SystemReason::RestartDeferred)));
    assert_eq!(rig.sys.running_plan(), Some(TapPlan::GlobalExcluding(vec![10, 11, 30, 31])));
    rig.at(11);
    assert_eq!(rig.sys.running_plan(), Some(TapPlan::GlobalExcluding(vec![10, 11])));
}

#[test]
fn output_device_flapping_restarts_the_tap_at_most_once_per_ten_seconds() {
    let rig = enabled();
    rig.at(0);
    let mut restarts_at = Vec::new();
    for tenth in 1..=200 {
        // AirPods and speakers trade places every 100 ms for 20 s.
        rig.output(
            if tenth % 2 == 0 { 1 } else { 2 },
            if tenth % 2 == 0 { 48_000 } else { 24_000 },
        );
        let before = rig.sys.restarts();
        rig.at_ms(tenth * 100);
        if rig.sys.restarts() > before {
            restarts_at.push(tenth * 100);
        }
    }
    assert!(restarts_at.windows(2).all(|pair| pair[1] - pair[0] >= 10_000), "{restarts_at:?}");
    assert!(restarts_at.len() <= 2, "{restarts_at:?}");
}

#[test]
fn locking_or_pausing_destroys_the_tap() {
    let rig = enabled();
    rig.at(0);
    assert!(rig.tapping());
    rig.state.set_locked(true);
    rig.at(1);
    assert!(!rig.tapping(), "locked: the tap is released, not muted");
    assert_eq!(rig.state(), (HealthState::Paused, Some(SystemReason::Locked)));
    assert!(!rig.mic_running(), "the microphone is released too");
    rig.state.set_locked(false);
    rig.at(2);
    assert!(rig.tapping(), "unlock restarts at once");
    rig.state.set_paused(true);
    rig.at(3);
    assert!(!rig.tapping());
    assert_eq!(rig.state(), (HealthState::Paused, Some(SystemReason::Paused)));
}

#[test]
fn a_meeting_scope_taps_only_the_meeting_app_and_waits_for_it() {
    let rig = enabled();
    rig.sys.set_scope(SystemScope::Apps(vec!["com.microsoft.teams2".to_owned()]));
    rig.at(0);
    assert_eq!(rig.state(), (HealthState::Paused, Some(SystemReason::NoMatchingProcess)));
    assert!(!rig.tapping());
    let mut processes = desktop();
    processes.push(process(50, 900, "com.microsoft.teams2", true));
    processes.push(process(51, 901, "com.microsoft.teams2.helper", true));
    rig.processes(processes);
    rig.at(1);
    assert_eq!(rig.sys.running_plan(), Some(TapPlan::Only(vec![50, 51])));
}

#[test]
fn a_tap_that_never_hears_sound_while_apps_play_is_treated_as_denied() {
    let rig = enabled();
    rig.at(0);
    // Spotify plays (running output) but the tap only ever delivers zeros.
    for second in 1..30 {
        rig.platform.zero.fetch_add(100, Ordering::SeqCst);
        rig.at(second);
    }
    assert_eq!(rig.state(), (HealthState::Running, None), "29 s is not enough");
    rig.at(30);
    assert_eq!(rig.state(), (HealthState::Faulted, Some(SystemReason::PermissionDenied)));
    assert!(rig.sys.health().guidance().unwrap().contains("Screen & System Audio Recording"));
    assert!(!rig.tapping(), "the tap is released");
    assert!(rig.mic_running(), "the microphone continues");
    // Stays faulted until resume.
    rig.at(40);
    assert_eq!(rig.state(), (HealthState::Faulted, Some(SystemReason::PermissionDenied)));
    rig.sys.resume();
    rig.at(41);
    assert_eq!(rig.state(), (HealthState::Running, None));
}

#[test]
fn one_real_sample_disarms_the_denial_check_for_that_tap() {
    let rig = enabled();
    rig.at(0);
    rig.at(1);
    rig.hear_sound();
    // A long, fully silent meeting afterwards is not a denial.
    for second in 2..=120 {
        rig.at(second);
    }
    assert_eq!(rig.state(), (HealthState::Running, None));
}

#[test]
fn silence_while_nothing_plays_is_never_a_denial() {
    let rig = enabled();
    rig.processes(
        desktop().into_iter().map(|p| AudioProcess { running_output: false, ..p }).collect(),
    );
    for second in 0..=300 {
        rig.at(second);
    }
    assert_eq!(rig.state(), (HealthState::Running, None));
}

#[test]
fn only_captured_processes_playing_count_toward_a_denial() {
    let rig = enabled();
    // Only Chrome (excluded) is playing: its silence in our tap is expected.
    rig.processes(
        desktop()
            .into_iter()
            .map(|p| AudioProcess { running_output: p.object == 31, ..p })
            .collect(),
    );
    for second in 0..=120 {
        rig.at(second);
    }
    assert_eq!(rig.state(), (HealthState::Running, None));
}

#[test]
fn no_output_device_is_degraded_and_a_wedge_keeps_the_tap() {
    let rig = enabled();
    rig.at(0);
    *lock(&rig.platform.snapshot) = None;
    rig.at(1);
    assert_eq!(rig.state(), (HealthState::Degraded, Some(SystemReason::Wedged)));
    assert!(rig.tapping());
    *lock(&rig.platform.snapshot) = Some(snapshot(desktop(), None));
    rig.at(2);
    assert_eq!(rig.state(), (HealthState::Degraded, Some(SystemReason::NoOutputDevice)));
    assert!(!rig.tapping());
}

#[test]
fn disabling_releases_the_tap_and_leaves_the_mic() {
    let rig = enabled();
    rig.at(0);
    rig.sys.set_enabled(false); // e.g. mic_only mode
    rig.at(1);
    assert!(!rig.tapping());
    assert!(rig.mic_running());
}

#[test]
fn the_split_source_sends_each_stream_to_its_own_backend() {
    let mic_device = MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, 48_000, 1);
    let system_device = AudioDeviceInfo {
        uid_hash: system_audio_device(),
        kind: DeviceKind::System,
        name: "System audio".to_owned(),
        sample_rate: 48_000,
        channels: 1,
    };
    let mic = Arc::new(MockAudioSource::new(vec![mic_device.clone()]));
    let system = Arc::new(MockAudioSource::new(vec![system_device.clone()]));
    let split = SplitSource { mic: mic.clone(), system: system.clone() };
    assert_eq!(split.list_devices().len(), 2);
    let deadline = Instant::now() + Duration::from_secs(1);
    let (producer, _consumer) = crate::ring_for(48_000, 1);
    split.start(&system_device.uid_hash, producer, deadline).unwrap();
    assert!(system.is_started(&system_device.uid_hash));
    assert!(!mic.is_started(&system_device.uid_hash));
    let (producer, _consumer) = crate::ring_for(48_000, 1);
    split.start(&mic_device.uid_hash, producer, deadline).unwrap();
    assert!(mic.is_started(&mic_device.uid_hash));
    split.stop(&system_device.uid_hash, deadline).unwrap();
    assert!(!system.is_started(&system_device.uid_hash));
    assert!(mic.is_started(&mic_device.uid_hash), "stopping system audio leaves the microphone");
}

/// Like the real tap: refuses any rate but the tap's own, and reports it to
/// the platform once it has "seen" the tap.
struct TapRateSource {
    inner: Arc<MockAudioSource>,
    tap_rate: u32,
    platform: Arc<FakePlatform>,
    opens: AtomicU64,
}

impl AudioSource for TapRateSource {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        self.inner.list_devices()
    }
    fn start(
        &self,
        device: &AudioDeviceId,
        sink: RingProducer,
        deadline: Instant,
    ) -> Result<(), AudioError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        lock(&self.platform.snapshot).as_mut().unwrap().tap_rate = Some(self.tap_rate);
        if sink.sample_rate() != self.tap_rate {
            return Err(AudioError::Format("the system audio format changed"));
        }
        self.inner.start(device, sink, deadline)
    }
    fn stop(&self, device: &AudioDeviceId, deadline: Instant) -> Result<(), AudioError> {
        self.inner.stop(device, deadline)
    }
}

#[test]
fn a_tap_rate_unlike_the_output_rate_is_retried_at_once_not_after_ten_seconds() {
    let rig = Rig::new();
    let source = Arc::new(TapRateSource {
        inner: rig.source.clone(),
        tap_rate: 44_100,
        platform: rig.platform.clone(),
        opens: AtomicU64::new(0),
    });
    let pipeline = AudioPipeline::new(AudioParts {
        source: source.clone(),
        vad: Arc::new(|| Box::new(EnergyVad::default())),
        stt: Arc::new(CannedStt::new(&["x"])),
        diarizer: None,
        gate: crate::AudioGate::always(rig.state.clone()),
        store: Arc::new(MockAudioStore::default()),
        clock: rig.clock.clone(),
        config: PipelineConfig::default(),
    });
    let sys = SystemSupervisor::new(SystemParts {
        pipeline,
        platform: rig.platform.clone(),
        system: rig.state.clone(),
        clock: rig.clock.clone(),
        wake: Arc::new(Wake::default()),
        config: SystemConfig::default(),
    });
    sys.set_enabled(true);
    let at = |ms: i64| {
        rig.clock.advance(1_700_000_000_000 + ms - rig.clock.now_ms());
        sys.tick();
        sys.health()
    };
    // The output says 48 kHz; the tap turns out to be 44.1 kHz.
    assert_eq!(at(0).reason, Some(SystemReason::StartFailed));
    assert_eq!(at(250), SystemHealth::new(HealthState::Running, None), "retried on the next tick");
    assert_eq!(source.opens.load(Ordering::SeqCst), 2);
    assert_eq!(sys.restarts(), 0);
}

// Same rate, but the source always refuses: a format we cannot read.
struct Refuse(Arc<TapRateSource>);
impl AudioSource for Refuse {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        Vec::new()
    }
    fn start(&self, _: &AudioDeviceId, _: RingProducer, _: Instant) -> Result<(), AudioError> {
        self.0.opens.fetch_add(1, Ordering::SeqCst);
        Err(AudioError::Format("the system audio format changed"))
    }
    fn stop(&self, _: &AudioDeviceId, _: Instant) -> Result<(), AudioError> {
        Ok(())
    }
}

#[test]
fn an_unreadable_tap_format_is_still_retried_only_once_per_window() {
    let rig = Rig::new();
    let source = Arc::new(TapRateSource {
        inner: rig.source.clone(),
        tap_rate: 48_000,
        platform: rig.platform.clone(),
        opens: AtomicU64::new(0),
    });
    let pipeline = AudioPipeline::new(AudioParts {
        source: Arc::new(Refuse(source.clone())),
        vad: Arc::new(|| Box::new(EnergyVad::default())),
        stt: Arc::new(CannedStt::new(&["x"])),
        diarizer: None,
        gate: crate::AudioGate::always(rig.state.clone()),
        store: Arc::new(MockAudioStore::default()),
        clock: rig.clock.clone(),
        config: PipelineConfig::default(),
    });
    let sys = SystemSupervisor::new(SystemParts {
        pipeline,
        platform: rig.platform.clone(),
        system: rig.state.clone(),
        clock: rig.clock.clone(),
        wake: Arc::new(Wake::default()),
        config: SystemConfig::default(),
    });
    sys.set_enabled(true);
    for tenth in 0..=200 {
        rig.clock.advance(1_700_000_000_000 + tenth * 100 - rig.clock.now_ms());
        sys.tick();
    }
    // 20 s: the first try, then one per 10 s window.
    assert_eq!(source.opens.load(Ordering::SeqCst), 3);
}

// ----------------------------------------------------------------------------
// One process tree (Windows process loopback)
// ----------------------------------------------------------------------------

fn one_tree() -> Rig {
    let rig = Rig::new();
    rig.platform.one_tree.store(true, Ordering::SeqCst);
    rig.sys.set_excluded(vec!["com.spotify.client".to_owned()]);
    rig.sys.set_enabled(true);
    rig.mic.set_enabled(true);
    rig
}

fn spotify(playing: bool) -> Vec<AudioProcess> {
    let mut processes = desktop();
    for process in &mut processes {
        if process.bundle_id.as_deref() == Some("com.spotify.client") {
            process.running_output = playing;
        }
    }
    processes
}

#[test]
fn an_excluded_app_playing_pauses_a_one_tree_tap_and_closes_the_gate() {
    let rig = one_tree();
    rig.processes(spotify(true));
    rig.at(0);
    assert_eq!(rig.state(), (HealthState::Paused, Some(SystemReason::ExcludedAppActive)));
    assert!(!rig.tapping(), "the loopback would have heard the excluded app");
    assert!(rig.mic_running(), "the microphone is not affected");
    assert!(rig.gate.policy().excluded_app_audio);
    assert!(rig.sys.health().guidance().unwrap().contains("excluded"));
    rig.at(3);
    let dropped = rig.gate.metrics().snapshot().audio_dropped_excluded_app_active;
    assert_eq!(dropped, 3_000, "the paused time is counted under its reason");

    // It stops playing: the tap comes back, excluding only our own tree.
    rig.processes(spotify(false));
    rig.at(4);
    assert_eq!(rig.state(), (HealthState::Running, None));
    assert!(rig.tapping());
    assert!(!rig.gate.policy().excluded_app_audio);
    let own = u32::try_from(OWN_PID).unwrap();
    assert_eq!(rig.sys.running_plan(), Some(TapPlan::GlobalExcluding(vec![own])));
}

#[test]
fn an_excluded_app_starting_to_play_releases_a_running_tap_at_once() {
    let rig = one_tree();
    rig.processes(spotify(false));
    rig.at(0);
    assert!(rig.tapping());
    // Well inside the restart window: a pause is never held back.
    rig.processes(spotify(true));
    rig.at_ms(250);
    assert!(!rig.tapping());
    assert_eq!(rig.state(), (HealthState::Paused, Some(SystemReason::ExcludedAppActive)));
}

#[test]
fn a_meeting_scope_is_not_paused_by_an_excluded_app_outside_it() {
    let rig = one_tree();
    rig.processes(spotify(true));
    rig.sys.set_scope(SystemScope::Apps(vec!["com.google.Chrome".to_owned()]));
    rig.at(0);
    assert_eq!(rig.state(), (HealthState::Running, None));
    assert_eq!(rig.sys.running_plan(), Some(TapPlan::Only(vec![30])));
    assert!(!rig.gate.policy().excluded_app_audio);
}

#[test]
fn a_one_tree_tap_hearing_only_zeros_is_not_called_denied() {
    // Windows has no system-audio permission; silence is just silence.
    let rig = one_tree();
    rig.processes(spotify(false));
    let mut processes = spotify(false);
    processes[4].running_output = true; // Chrome helper plays, captured
    rig.processes(processes);
    for second in 0..120 {
        rig.at(second);
    }
    assert_eq!(rig.state(), (HealthState::Running, None));
}

#[test]
fn windows_too_old_for_process_loopback_is_unavailable_with_guidance() {
    let rig = one_tree();
    *lock(&rig.platform.available) = Err(Unavailable::WindowsBuildTooOld { build: 19_045 });
    rig.at(0);
    assert_eq!(
        rig.state(),
        (
            HealthState::Stopped,
            Some(SystemReason::Unavailable(Unavailable::WindowsBuildTooOld { build: 19_045 }))
        )
    );
    assert!(!rig.tapping(), "never a capture that could include excluded apps");
    assert!(rig.mic_running());
    assert!(rig.sys.health().guidance().unwrap().contains("20348"));
}
