//! The audio conformance suite (ADR 0041) over the Linux adapters, on a fake
//! PipeWire graph (`FakeOs`), wired the way the daemon wires them:
//! `LinuxMicrophone` and `LinuxSystemAudio` behind `SplitSource`, feeding an
//! `AudioPipeline`, driven by the shared microphone and system-audio
//! supervisors. Runs on every CI leg. `tests/live_linux.rs` runs the same
//! suite on a real PipeWire session (`#[ignore]`).
//!
//! The fake opens a "data thread" per stream that pushes a 250 Hz square
//! wave every 10 ms until it is closed, and counts open streams, so "stop
//! releases the device" is checked as the graph would show it. The
//! system-audio capture links what the current link policy says, while it
//! is open, the way the real PipeWire thread does on registry events.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aftersight_audio::conformance::{audio_source, locked_session_keeps_no_audio};
use aftersight_audio::engine::mic::{
    MicConfig, MicParts, MicPlatform, MicReason, MicSupervisor, Wake,
};
use aftersight_audio::engine::signals::{mic_users, MeetingPlatform};
use aftersight_audio::engine::system::{
    system_audio_device, SplitSource, SystemConfig, SystemParts, SystemPlatform, SystemReason,
    SystemScope, SystemSupervisor, TapPlan, Unavailable,
};
use aftersight_audio::mock::{CannedStt, EnergyVad, MockAudioStore, MockSystemState};
use aftersight_audio::{
    AudioDeviceInfo, AudioError, AudioGate, AudioParts, AudioPipeline, AudioSource, PipelineConfig,
    RingProducer, VadFactory,
};
use aftersight_audio_linux::model::{
    AudioOs, Graph, Link, LinkPolicy, MediaClass, Node, OpenRequest, ProcessEntry, Server,
    StreamCounters,
};
use aftersight_audio_linux::rules::{self, source_device_id};
use aftersight_audio_linux::{LinuxMeetingPlatform, LinuxMicrophone, LinuxSystemAudio};
use aftersight_core::{HealthState, SystemClock};

const OWN: u32 = 4_000;
const BUILT_IN: &str = "alsa_input.pci-0000_00_1f.3.analog-stereo";
const HEADSET: &str = "alsa_input.usb-Headset-00.mono-fallback";
const SPEAKERS: &str = "alsa_output.pci-0000_00_1f.3.analog-stereo";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| (*s).to_owned()).collect()
}

fn device(id: u32, class: MediaClass, name: &str) -> Node {
    Node { id, class, name: name.to_owned(), description: name.to_owned(), ..Node::default() }
}

fn stream(id: u32, class: MediaClass, pid: u32, ids: &[&str]) -> Node {
    Node {
        id,
        class,
        name: format!("stream-{id}"),
        pid: Some(pid),
        app_ids: strings(ids),
        running: true,
        ..Node::default()
    }
}

fn desktop() -> Graph {
    Graph {
        nodes: vec![
            device(40, MediaClass::Source, BUILT_IN),
            Node {
                device_serial: Some("H1".to_owned()),
                ..device(41, MediaClass::Source, HEADSET)
            },
            device(50, MediaClass::Sink, SPEAKERS),
            stream(60, MediaClass::StreamOutput, 300, &["us.zoom.zoom", "zoom"]),
            stream(61, MediaClass::StreamOutput, 500, &["com.spotify.client", "spotify"]),
        ],
        links: vec![
            Link { output_node: 60, input_node: 50 },
            Link { output_node: 61, input_node: 50 },
        ],
        default_source: Some(BUILT_IN.to_owned()),
        default_sink: Some(SPEAKERS.to_owned()),
        clock_rate: Some(48_000),
    }
}

struct FakeStream {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    mix: bool,
    node: u32,
}

struct FakeOs {
    graph: Mutex<Graph>,
    processes: Mutex<Vec<ProcessEntry>>,
    server: Mutex<Server>,
    refused: AtomicBool,
    deny_open: AtomicBool,
    policy: Mutex<Option<LinkPolicy>>,
    open: AtomicUsize,
    mix_open: AtomicBool,
    opened: Mutex<Vec<OpenRequest>>,
}

impl FakeOs {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            graph: Mutex::new(desktop()),
            processes: Mutex::new(vec![
                ProcessEntry { pid: OWN, ids: strings(&["aftersightd"]) },
                ProcessEntry { pid: 300, ids: strings(&["us.zoom.zoom", "zoom"]) },
                ProcessEntry { pid: 500, ids: strings(&["com.spotify.client", "spotify"]) },
            ]),
            server: Mutex::new(Server::PipeWire),
            refused: AtomicBool::new(false),
            deny_open: AtomicBool::new(false),
            policy: Mutex::new(None),
            open: AtomicUsize::new(0),
            mix_open: AtomicBool::new(false),
            opened: Mutex::new(Vec::new()),
        })
    }

    fn open_streams(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// The app streams linked to the system-audio capture now.
    fn linked(&self) -> Vec<u32> {
        if !self.mix_open.load(Ordering::SeqCst) {
            return Vec::new();
        }
        lock(&self.policy)
            .as_ref()
            .map_or_else(Vec::new, |policy| rules::linked_nodes(&lock(&self.graph), policy))
    }

    /// Our streams as nodes in the graph (what `pw-cli ls Node` shows).
    fn our_nodes(&self) -> usize {
        lock(&self.graph).nodes.iter().filter(|node| node.pid == Some(OWN)).count()
    }

    fn add(&self, node: Node) {
        lock(&self.graph).nodes.push(node);
    }

    fn remove(&self, id: u32) {
        let mut graph = lock(&self.graph);
        graph.nodes.retain(|node| node.id != id);
        graph.links.retain(|link| link.output_node != id && link.input_node != id);
    }
}

impl AudioOs for FakeOs {
    type Stream = FakeStream;

    fn server(&self) -> Server {
        *lock(&self.server)
    }
    fn sandboxed(&self) -> bool {
        false
    }
    fn graph(&self) -> Graph {
        if self.server() == Server::PipeWire {
            lock(&self.graph).clone()
        } else {
            Graph::default()
        }
    }
    fn processes(&self) -> Vec<ProcessEntry> {
        lock(&self.processes).clone()
    }
    fn own_pid(&self) -> u32 {
        OWN
    }
    fn links_refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }
    fn set_policy(&self, policy: LinkPolicy) {
        *lock(&self.policy) = Some(policy);
    }
    fn open(
        &self,
        request: &OpenRequest,
        mut sink: RingProducer,
        counters: Arc<StreamCounters>,
        _deadline: Instant,
    ) -> Result<FakeStream, AudioError> {
        if self.deny_open.load(Ordering::SeqCst) {
            return Err(AudioError::PermissionDenied);
        }
        lock(&self.opened).push(request.clone());
        let (rate, mix) = match request {
            OpenRequest::Mic { sample_rate, .. } => (*sample_rate, false),
            OpenRequest::Mix { sample_rate } => (*sample_rate, true),
        };
        // Our node joins the graph: the mic is linked to its source.
        let node = 900 + u32::try_from(self.open.fetch_add(1, Ordering::SeqCst)).unwrap_or(0);
        {
            let mut graph = lock(&self.graph);
            let mut ours = stream(node, MediaClass::StreamInput, OWN, &["aftersightd"]);
            ours.name = if mix { "aftersight-system-audio" } else { "aftersight-mic" }.to_owned();
            graph.nodes.push(ours);
            if let OpenRequest::Mic { node: target, .. } = request {
                if let Some(source) = graph.nodes.iter().find(|n| n.name == *target).map(|n| n.id) {
                    graph.links.push(Link { output_node: source, input_node: node });
                }
            }
        }
        if mix {
            self.mix_open.store(true, Ordering::SeqCst);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let running = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let frames = usize::try_from(rate / 100).unwrap_or(480);
            let half = usize::try_from(rate / 500).unwrap_or(96).max(1);
            let buffer: Vec<f32> = (0..frames)
                .map(|frame| if (frame / half).is_multiple_of(2) { 0.3 } else { -0.3 })
                .collect();
            while !running.load(Ordering::SeqCst) {
                sink.push(&buffer);
                counters.count(frames as u64, false);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        Ok(FakeStream { stop, thread, mix, node })
    }
    fn close(&self, stream: FakeStream) -> Result<(), AudioError> {
        stream.stop.store(true, Ordering::SeqCst);
        let _ = stream.thread.join();
        if stream.mix {
            self.mix_open.store(false, Ordering::SeqCst);
        }
        self.remove(stream.node);
        self.open.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }
}

/// The OS calls back on its own: just wait.
fn wait(_: &AudioDeviceInfo) {
    std::thread::sleep(Duration::from_millis(100));
}

fn built_in_info(mic: &LinuxMicrophone<FakeOs>) -> AudioDeviceInfo {
    mic.list_devices()
        .into_iter()
        .find(|info| info.uid_hash == source_device_id(BUILT_IN, None))
        .expect("the built-in microphone is listed")
}

/// Plans `always` on a fresh snapshot, as the supervisor would.
fn plan_always(system: &LinuxSystemAudio<FakeOs>) {
    let snapshot = system.snapshot(Instant::now() + Duration::from_secs(2)).expect("a snapshot");
    let plan = system.plan(&SystemScope::Global, &[], &snapshot).expect("a plan");
    system.set_plan(plan);
}

// ---------------------------------------------------------------------------
// The conformance suite
// ---------------------------------------------------------------------------

#[test]
fn the_microphone_passes_the_audio_source_contract() {
    let os = FakeOs::new();
    let mic = LinuxMicrophone::new(Arc::clone(&os)).unwrap();
    let info = built_in_info(&mic);
    assert_eq!((info.sample_rate, info.channels), (48_000, 1));
    audio_source(&mic, &info, &wait);
    assert_eq!(os.open_streams(), 0, "every stream was released");
    assert_eq!(os.our_nodes(), 0, "and left the graph");
    let opened = lock(&os.opened).clone();
    assert!(opened.iter().all(|request| *request
        == OpenRequest::Mic { node: BUILT_IN.to_owned(), sample_rate: 48_000, channels: 1 }));
}

#[test]
fn system_audio_passes_the_audio_source_contract() {
    let os = FakeOs::new();
    let system = LinuxSystemAudio::new(Arc::clone(&os)).unwrap();
    plan_always(&system);
    let info = system.device();
    assert_eq!((info.sample_rate, info.channels), (48_000, 1));
    audio_source(&system, &info, &wait);
    assert_eq!(os.open_streams(), 0);
    let opened = lock(&os.opened).clone();
    assert!(opened.iter().all(|request| *request == OpenRequest::Mix { sample_rate: 48_000 }));
}

#[test]
fn a_locked_session_keeps_no_audio_from_either_stream() {
    let os = FakeOs::new();
    let mic = Arc::new(LinuxMicrophone::new(Arc::clone(&os)).unwrap());
    let system = Arc::new(LinuxSystemAudio::new(Arc::clone(&os)).unwrap());
    plan_always(&system);
    let split: Arc<dyn AudioSource> =
        Arc::new(SplitSource { mic: mic.clone(), system: system.clone() });
    locked_session_keeps_no_audio(&split, &built_in_info(&mic), &wait);
    locked_session_keeps_no_audio(&split, &system.device(), &wait);
    assert_eq!(os.open_streams(), 0);
}

// ---------------------------------------------------------------------------
// The supervisors over the Linux adapters
// ---------------------------------------------------------------------------

struct Rig {
    os: Arc<FakeOs>,
    mic: MicSupervisor,
    system: SystemSupervisor,
    pipeline: AudioPipeline,
    state: Arc<MockSystemState>,
    microphone: Arc<LinuxMicrophone<FakeOs>>,
}

impl Rig {
    fn new() -> Self {
        let os = FakeOs::new();
        let microphone = Arc::new(LinuxMicrophone::new(Arc::clone(&os)).unwrap());
        let capture = Arc::new(LinuxSystemAudio::new(Arc::clone(&os)).unwrap());
        let state = Arc::new(MockSystemState::default());
        let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
        let pipeline = AudioPipeline::new(AudioParts {
            source: Arc::new(SplitSource { mic: microphone.clone(), system: capture.clone() }),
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
            platform: microphone.clone() as Arc<dyn MicPlatform>,
            system: state.clone(),
            clock: Arc::new(SystemClock),
            wake: Arc::new(Wake::default()),
            config: MicConfig::default(),
        });
        let system = SystemSupervisor::new(SystemParts {
            pipeline: pipeline.clone(),
            platform: capture,
            system: state.clone(),
            clock: Arc::new(SystemClock),
            wake: Arc::new(Wake::default()),
            config: SystemConfig::default(),
        });
        Self { os, mic, system, pipeline, state, microphone }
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
fn lock_and_pause_destroy_both_streams_and_release_the_microphone() {
    let rig = Rig::new();
    rig.mic.set_enabled(true);
    rig.system.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Running, None));
    assert_eq!(rig.system_state(), (HealthState::Running, None));
    assert_eq!(rig.os.open_streams(), 2);
    assert_eq!(rig.os.our_nodes(), 2);

    // The screen locks (logind LockedHint) or the user switches away.
    rig.state.set_locked(true);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Paused, Some(MicReason::Locked)));
    assert_eq!(rig.system_state(), (HealthState::Paused, Some(SystemReason::Locked)));
    assert_eq!(rig.os.open_streams(), 0);
    assert_eq!(rig.os.our_nodes(), 0, "our nodes left the graph: the mic indicator turns off");
    assert_eq!(rig.os.linked(), Vec::<u32>::new(), "and every link went with them");
    assert!(rig.pipeline.devices().is_empty());

    rig.state.set_locked(false);
    rig.tick();
    assert_eq!(rig.os.open_streams(), 2);
    rig.state.set_paused(true);
    rig.tick();
    assert_eq!(rig.os.open_streams(), 0);
    assert_eq!(rig.os.our_nodes(), 0);
}

#[test]
fn a_new_default_source_moves_the_microphone_once_per_guard() {
    let rig = Rig::new();
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic.health().device, Some(source_device_id(BUILT_IN, None)));
    // `default.audio.source` changes in the `default` metadata.
    lock(&rig.os.graph).default_source = Some(HEADSET.to_owned());
    rig.tick();
    assert_eq!(rig.mic.health().device, Some(source_device_id(HEADSET, Some("H1"))));
    assert_eq!(rig.os.open_streams(), 1, "the old stream was destroyed first");
    // A second change inside the restart guard waits (single-fire): the
    // headset stream keeps running until the guard ends.
    lock(&rig.os.graph).default_source = Some(BUILT_IN.to_owned());
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Degraded, Some(MicReason::RestartDeferred)));
    let last = lock(&rig.os.opened).last().cloned();
    assert_eq!(
        last,
        Some(OpenRequest::Mic { node: HEADSET.to_owned(), sample_rate: 48_000, channels: 1 }),
        "still on the headset"
    );
    assert_eq!(lock(&rig.os.opened).len(), 2, "one start, one move; the second move waits");
    assert_eq!(rig.os.open_streams(), 1);
}

#[test]
fn an_unplugged_default_source_with_nothing_left_is_no_device() {
    let rig = Rig::new();
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Running, None));
    {
        let mut graph = lock(&rig.os.graph);
        graph.nodes.retain(|node| node.class != MediaClass::Source);
        graph.default_source = None;
    }
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Degraded, Some(MicReason::NoDevice)));
    assert_eq!(rig.os.open_streams(), 0);
}

#[test]
fn a_refused_stream_is_a_permission_fault() {
    let rig = Rig::new();
    rig.os.deny_open.store(true, Ordering::SeqCst);
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Faulted, Some(MicReason::PermissionDenied)));
    assert_eq!(rig.os.open_streams(), 0);
    rig.os.deny_open.store(false, Ordering::SeqCst);
    rig.mic.resume();
    rig.tick();
    assert_eq!(rig.mic_state(), (HealthState::Running, None));
}

#[test]
fn always_links_new_app_streams_as_they_appear_without_a_restart() {
    let rig = Rig::new();
    // Settings keep ids as the desktop names them; nodes carry them lowercase.
    rig.system.set_excluded(strings(&["com.spotify.Client"]));
    rig.system.set_enabled(true);
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(rig.system_state(), (HealthState::Running, None));
    assert_eq!(rig.system.running_plan(), Some(TapPlan::GlobalExcluding(Vec::new())));
    // Zoom is linked; Spotify (excluded) and our own streams are not.
    assert_eq!(rig.os.linked(), vec![60]);
    assert!(!rig.pipeline.gate().policy().excluded_app_audio, "nothing to pause for");

    // A video starts in Firefox: linked at once, no restart.
    rig.os.add(stream(62, MediaClass::StreamOutput, 610, &["org.mozilla.firefox", "firefox"]));
    assert_eq!(rig.os.linked(), vec![60, 62]);
    // A second Spotify stream appears: still never linked.
    rig.os.add(stream(63, MediaClass::StreamOutput, 500, &["com.spotify.client", "spotify"]));
    rig.tick();
    assert_eq!(rig.os.linked(), vec![60, 62]);
    // Zoom's stream ends: unlinked.
    rig.os.remove(60);
    rig.tick();
    assert_eq!(rig.os.linked(), vec![62]);
    assert_eq!(rig.system_state(), (HealthState::Running, None));
    assert_eq!(rig.system.restarts(), 0, "links changed; the capture never restarted");
    assert_eq!(rig.os.open_streams(), 2);

    // Excluding Firefox while it plays unlinks it on the next tick, without
    // waiting for the restart guard.
    rig.system.set_excluded(strings(&["com.spotify.client", "org.mozilla.firefox"]));
    rig.tick();
    assert_eq!(rig.os.linked(), Vec::<u32>::new());
    assert_eq!(rig.system_state(), (HealthState::Running, None));
}

#[test]
fn meetings_only_links_only_the_meeting_apps_streams() {
    let rig = Rig::new();
    rig.system.set_scope(SystemScope::Apps(strings(&["us.zoom"])));
    rig.system.set_enabled(true);
    rig.tick();
    assert_eq!(rig.system_state(), (HealthState::Running, None));
    assert_eq!(rig.system.running_plan(), Some(TapPlan::Only(Vec::new())));
    assert_eq!(rig.os.linked(), vec![60], "Zoom only; never Spotify");
    // Zoom opens a second stream (a ringtone): linked as it appears.
    rig.os.add(stream(64, MediaClass::StreamOutput, 300, &["us.zoom.zoom", "zoom"]));
    assert_eq!(rig.os.linked(), vec![60, 64]);
    // Zoom quits: nothing to capture, the capture is released.
    rig.os.remove(60);
    rig.os.remove(64);
    lock(&rig.os.processes).retain(|process| process.pid != 300);
    rig.tick();
    assert_eq!(rig.system_state(), (HealthState::Paused, Some(SystemReason::NoMatchingProcess)));
    assert_eq!(rig.os.open_streams(), 0);
}

#[test]
fn a_pulseaudio_only_system_leaves_audio_unavailable_and_opens_nothing() {
    let rig = Rig::new();
    *lock(&rig.os.server) = Server::PulseAudioOnly;
    rig.system.set_enabled(true);
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(
        rig.system_state(),
        (
            HealthState::Stopped,
            Some(SystemReason::Unavailable(Unavailable::NoPipeWire { pulseaudio: true }))
        )
    );
    assert_eq!(rig.mic_state(), (HealthState::Degraded, Some(MicReason::NoDevice)));
    assert!(lock(&rig.os.opened).is_empty(), "no stream of any kind, no sink monitor");
    assert!(rig.system.health().guidance().is_some_and(|text| text.contains("pipewire-pulse")));
    assert_eq!(
        rules::server_guidance(Server::PulseAudioOnly, false),
        rig.system.health().guidance()
    );
    // PipeWire is installed and started: both come up.
    *lock(&rig.os.server) = Server::PipeWire;
    rig.tick();
    assert_eq!(rig.system_state(), (HealthState::Running, None));
}

#[test]
fn refused_links_leave_system_audio_unavailable_and_the_microphone_running() {
    let rig = Rig::new();
    rig.os.refused.store(true, Ordering::SeqCst);
    rig.system.set_enabled(true);
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(
        rig.system_state(),
        (HealthState::Stopped, Some(SystemReason::Unavailable(Unavailable::AppAudioRefused)))
    );
    assert_eq!(rig.mic_state(), (HealthState::Running, None));
    let system = LinuxSystemAudio::new(Arc::clone(&rig.os)).unwrap();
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
fn another_apps_input_stream_on_the_default_source_is_a_meeting_signal_and_ours_is_not() {
    let rig = Rig::new();
    let platform = LinuxMeetingPlatform::new(Arc::clone(&rig.os));
    // Only our own microphone stream records.
    rig.mic.set_enabled(true);
    rig.tick();
    let (in_use, users) = mic_users(&platform.audio(Instant::now()));
    assert!(!in_use && users.is_empty());
    // Zoom records from the default source.
    rig.os.add(stream(70, MediaClass::StreamInput, 300, &["us.zoom.zoom", "zoom"]));
    lock(&rig.os.graph).links.push(Link { output_node: 40, input_node: 70 });
    let (in_use, users) = mic_users(&platform.audio(Instant::now()));
    assert!(in_use);
    assert_eq!(users, ["us.zoom.zoom", "zoom"]);
    // Recording from another source is not using "the" microphone.
    {
        let mut graph = lock(&rig.os.graph);
        graph.links.retain(|link| link.input_node != 70);
        graph.links.push(Link { output_node: 41, input_node: 70 });
    }
    let (in_use, users) = mic_users(&platform.audio(Instant::now()));
    assert!(!in_use && users.is_empty());
    drop(rig.microphone);
}

#[test]
fn running_apps_come_from_processes_and_streams_without_windows() {
    let os = FakeOs::new();
    let platform = LinuxMeetingPlatform::new(Arc::clone(&os));
    os.add(stream(
        71,
        MediaClass::StreamOutput,
        800,
        &["org.chromium.chromium", "chromium-browser"],
    ));
    let apps = platform.apps();
    assert_eq!(apps.frontmost, None, "Wayland has no frontmost app for a background process");
    assert!(apps.windows.is_empty());
    for id in ["zoom", "us.zoom.zoom", "spotify", "chromium-browser", "org.chromium.chromium"] {
        assert!(apps.running.contains(&id.to_owned()), "{id}");
    }
    // Without PipeWire nobody is known to record.
    *lock(&os.server) = Server::None;
    assert_eq!(platform.audio(Instant::now()).default_input_running, None);
}
