//! Live tests on a real PipeWire session (`#[ignore]`). Run sheet and
//! results: `docs/testing/linux-audio.md`.
//!
//! ```sh
//! cargo test -p aftersight-audio-linux --test live_linux -- --ignored --nocapture --test-threads=1
//! ```
//!
//! - `l1`..`l6` check the backend's parts (graph, microphone, links, lock,
//!   default source, meeting signal).
//! - `t1`..`t6` are the P2-10 testing items on GNOME Wayland: the
//!   conformance suite, the microphone tone and device switching, per-app
//!   capture, our own audio, live linking, and the lock. Item 7 (a real
//!   Google Meet call) is `aftersight-daemon/tests/live_linux_meeting.rs`; item 8 (RTF per backend)
//!   is `scripts/bench/linux-stt-rtf.sh`.
//!
//! They make their own devices and apps, so they also run on a machine
//! without audio hardware: a virtual microphone (`pw-loopback`, whose
//! playback side is an `Audio/Source` fed by `pw-play`) and `pw-play`
//! players tagged by `application.process.binary`, `application.name` and
//! `node.name`. Tones are measured with the shared FFT
//! (`aftersight_audio::conformance::tone`) and links read from the graph.
//! Needs `pw-loopback`, `pw-play`, `pw-record`, `pw-link`, `pw-cli`,
//! `pw-metadata`, `wpctl` and `loginctl`.
//!
//! Environment:
//! - `AFTERSIGHT_LIVE_DRIVER=vm` makes `t2b` change devices itself (an
//!   `snd-aloop` card unbound and rebound as the USB microphone, a
//!   `pw-loopback` source as the Bluetooth headset; needs `sudo -n`).
//!   Unset, it asks you to plug and unplug real devices.
//! - `AFTERSIGHT_LIVE_LOCK=loginctl` makes `t6` lock and unlock the
//!   session itself. Unset, it asks you to press Super+L and unlock.
//! - Over SSH, set `XDG_SESSION_ID` to the desktop's session (`loginctl
//!   list-sessions`, the one on `seat0`) so the lock signal reads it.
#![cfg(target_os = "linux")]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]

use std::collections::HashMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aftersight_audio::conformance::{audio_source, locked_session_keeps_no_audio, tone};
use aftersight_audio::engine::mic::{
    MicConfig, MicParts, MicPlatform, MicReason, MicSupervisor, Wake,
};
use aftersight_audio::engine::signals::{mic_users, MeetingPlatform};
use aftersight_audio::engine::system::{
    SplitSource, SystemConfig, SystemParts, SystemPlatform, SystemReason, SystemScope,
    SystemSupervisor,
};
use aftersight_audio::mock::{CannedStt, EnergyVad, MockAudioStore, MockSystemState};
use aftersight_audio::{
    ring_for, AudioDeviceInfo, AudioError, AudioGate, AudioParts, AudioPipeline, AudioSource,
    AudioSystemState, DeviceKind, MeetingApps, PipelineConfig, RingConsumer, RingProducer,
    VadFactory,
};
use aftersight_audio_linux::model::{
    AudioOs, Graph, LinkPolicy, MediaClass, OpenRequest, ProcessEntry, Server, StreamCounters,
};
use aftersight_audio_linux::rules::source_device_id;
use aftersight_audio_linux::sys::PipeWireOs;
use aftersight_audio_linux::{LinuxMeetingPlatform, LinuxMicrophone, LinuxSystemAudio};
use aftersight_core::{HealthState, SystemClock};

const RATE: u32 = 48_000;
const MIC: &str = "test-virtual-mic";
const MIC_FEED: &str = "test-virtual-mic-feed";

/// A child process killed on drop.
struct Spawned(Child);

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(program: &str, args: &[&str]) -> Spawned {
    let child = Command::new(program)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("{program}: {e}"));
    Spawned(child)
}

fn output(program: &str, args: &[&str]) -> String {
    let out =
        Command::new(program).args(args).output().unwrap_or_else(|e| panic!("{program}: {e}"));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A 60 s mono 16-bit tone, written once per frequency.
fn tone(freq: u32) -> PathBuf {
    let path = std::env::temp_dir().join(format!("aftersight-tone-{freq}.wav"));
    if path.exists() {
        return path;
    }
    let samples = RATE * 60;
    let mut bytes = Vec::with_capacity(44 + samples as usize * 2);
    let data_len = samples * 2;
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2).to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for n in 0..samples {
        let t = f64::from(n) / f64::from(RATE);
        let value = (t * f64::from(freq) * std::f64::consts::TAU).sin() * 0.4 * f64::from(i16::MAX);
        #[allow(clippy::cast_possible_truncation)]
        bytes.extend_from_slice(&(value as i16).to_le_bytes());
    }
    let mut file = std::fs::File::create(&path).expect("tone file");
    file.write_all(&bytes).expect("tone written");
    path
}

/// An app playing `freq` to the default sink, known as `name`.
fn player(name: &str, freq: u32) -> Spawned {
    let props = format!("{{ application.name = \"{name}\" node.name = \"{name}\" }}");
    let path = tone(freq);
    spawn("pw-play", &["-P", &props, path.to_str().expect("utf-8 path")])
}

/// The virtual microphone: an `Audio/Source` fed through its sink side.
fn virtual_mic() -> (Spawned, Spawned) {
    let loopback = spawn(
        "pw-loopback",
        &[
            "--capture-props",
            &format!(
                "{{ media.class = Audio/Sink node.name = {MIC_FEED} audio.position = [ MONO ] }}"
            ),
            "--playback-props",
            &format!(
                "{{ media.class = Audio/Source node.name = {MIC} audio.position = [ MONO ] }}"
            ),
        ],
    );
    std::thread::sleep(Duration::from_millis(800));
    let path = tone(300);
    let feed = spawn("pw-play", &["--target", MIC_FEED, path.to_str().expect("utf-8 path")]);
    (loopback, feed)
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn node_id(os: &PipeWireOs, name: &str) -> Option<u32> {
    os.graph().nodes.iter().find(|node| node.name == name).map(|node| node.id)
}

fn set_default(os: &PipeWireOs, name: &str) {
    let id = node_id(os, name).unwrap_or_else(|| panic!("{name} is in the graph"));
    let _ = output("wpctl", &["set-default", &id.to_string()]);
}

fn our_nodes() -> Vec<String> {
    output("pw-cli", &["ls", "Node"])
        .lines()
        .filter_map(|line| {
            line.split_once("node.name = ")
                .map(|(_, name)| name.trim().trim_matches('"').to_owned())
        })
        .filter(|name| name.starts_with("aftersight"))
        .collect()
}

/// Links into our system-audio capture, by output node name (`pw-link -l`).
fn links_into_capture() -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    for line in output("pw-link", &["-l"]).lines() {
        if !line.starts_with(' ') {
            current = line.split(':').next().map(str::to_owned);
        } else if line.contains("|->") && line.contains("aftersight-system-audio") {
            if let Some(name) = &current {
                if !out.contains(name) {
                    out.push(name.clone());
                }
            }
        }
    }
    out.sort();
    out
}

/// Energy of `freq` in `samples` (Goertzel), relative to the total.
fn share(samples: &[f32], freq: f32) -> f32 {
    let w = std::f32::consts::TAU * freq / RATE as f32;
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0_f32, 0.0_f32);
    for sample in samples {
        let s0 = sample + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    let total: f32 = samples.iter().map(|s| s * s).sum::<f32>() * samples.len() as f32 / 2.0;
    if total <= f32::EPSILON {
        0.0
    } else {
        power / total
    }
}

/// What a source delivers for `secs` seconds (the last second only, so
/// changes made just before have settled).
fn record(source: &dyn AudioSource, device: &AudioDeviceInfo, secs: u64) -> Vec<f32> {
    let (producer, mut consumer) = ring_for(device.sample_rate, device.channels);
    source
        .start(&device.uid_hash, producer, Instant::now() + Duration::from_secs(2))
        .expect("started");
    let mut all = Vec::new();
    let mut scratch = Vec::new();
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
        // `drain` clears its output: collect each batch.
        let _ = consumer.drain(&mut scratch);
        all.extend_from_slice(&scratch);
    }
    source.stop(&device.uid_hash, Instant::now() + Duration::from_secs(2)).expect("stopped");
    let keep = device.sample_rate as usize;
    all.split_off(all.len().saturating_sub(keep))
}

/// What the system-audio capture delivers for 1.5 s while open.
fn drain_for(consumer: &mut aftersight_audio::RingConsumer, secs: f32) -> Vec<f32> {
    let mut all = Vec::new();
    let mut scratch = Vec::new();
    let until = Instant::now() + Duration::from_secs_f32(secs);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
        let _ = consumer.drain(&mut scratch);
        all.extend_from_slice(&scratch);
    }
    let keep = RATE as usize;
    all.split_off(all.len().saturating_sub(keep))
}

fn plan(system: &LinuxSystemAudio<PipeWireOs>, scope: &SystemScope, excluded: &[&str]) {
    let excluded: Vec<String> = excluded.iter().map(|s| (*s).to_owned()).collect();
    let snapshot = system.snapshot(Instant::now() + Duration::from_secs(2)).expect("snapshot");
    let plan = system.plan(scope, &excluded, &snapshot).expect("a plan");
    system.set_plan(plan);
}

// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs a PipeWire session"]
fn l1_the_server_and_the_graph_are_read() {
    let os = PipeWireOs::start().expect("thread");
    assert_eq!(os.server(), Server::PipeWire);
    let graph = os.graph();
    assert!(graph.nodes.iter().any(|node| node.class == MediaClass::Sink), "a sink: {graph:?}");
    assert!(graph.default_sink.is_some(), "the default metadata is read");
    assert!(graph.clock_rate.is_some(), "the settings metadata is read");
    let processes = os.processes();
    assert!(processes.iter().any(|p| p.pid == std::process::id()));
}

#[test]
#[ignore = "needs a PipeWire session"]
fn l2_the_microphone_passes_the_contract_on_a_virtual_source() {
    let os = PipeWireOs::start().expect("thread");
    let _mic = virtual_mic();
    wait_for("the virtual microphone", || node_id(&os, MIC).is_some());
    set_default(&os, MIC);
    let mic = LinuxMicrophone::new(Arc::clone(&os)).expect("mic");
    let info = mic
        .list_devices()
        .into_iter()
        .find(|info| info.uid_hash == source_device_id(MIC, None))
        .expect("the virtual microphone is listed");
    assert_eq!((info.sample_rate, info.channels), (48_000, 1));
    audio_source(&mic, &info, &|_| std::thread::sleep(Duration::from_millis(100)));
    // It is our tone that arrives.
    let heard = record(&mic, &info, 2);
    assert!(
        share(&heard, 300.0) > 0.5,
        "the 300 Hz feed reaches the ring: {}",
        share(&heard, 300.0)
    );
    wait_for("our microphone node to leave the graph", || our_nodes().is_empty());
    let split: Arc<dyn AudioSource> = Arc::new(mic.clone());
    locked_session_keeps_no_audio(&split, &info, &|_| {
        std::thread::sleep(Duration::from_millis(100))
    });
}

struct Rig {
    os: Arc<PipeWireOs>,
    mic: MicSupervisor,
    system: SystemSupervisor,
    state: Arc<MockSystemState>,
    capture: Arc<LinuxSystemAudio<PipeWireOs>>,
    mic_wake: Arc<Wake>,
}

impl Rig {
    fn new() -> Self {
        let os = PipeWireOs::start().expect("thread");
        let microphone = Arc::new(LinuxMicrophone::new(Arc::clone(&os)).expect("mic"));
        let capture = Arc::new(LinuxSystemAudio::new(Arc::clone(&os)).expect("system"));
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
        let mic_wake = Arc::new(Wake::default());
        let system_wake = Arc::new(Wake::default());
        os.set_wakes(Some(Arc::clone(&mic_wake)), Some(Arc::clone(&system_wake)));
        let mic = MicSupervisor::new(MicParts {
            pipeline: pipeline.clone(),
            platform: microphone as Arc<dyn MicPlatform>,
            system: state.clone(),
            clock: Arc::new(SystemClock),
            wake: Arc::clone(&mic_wake),
            config: MicConfig::default(),
        });
        let system = SystemSupervisor::new(SystemParts {
            pipeline,
            platform: capture.clone(),
            system: state.clone(),
            clock: Arc::new(SystemClock),
            wake: system_wake,
            config: SystemConfig::default(),
        });
        Self { os, mic, system, state, capture, mic_wake }
    }

    fn tick(&self) {
        self.mic.tick();
        self.system.tick();
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
#[ignore = "needs a PipeWire session"]
fn l3_system_audio_links_apps_by_policy_and_follows_new_streams() {
    let os = PipeWireOs::start().expect("thread");
    let _zoom = player("FakeZoom", 440);
    let _spotify = player("FakeSpotify", 1000);
    wait_for("both players", || {
        node_id(&os, "FakeZoom").is_some() && node_id(&os, "FakeSpotify").is_some()
    });
    let system = LinuxSystemAudio::new(Arc::clone(&os)).expect("system");
    let device = system.device();
    // `always`, Spotify excluded.
    plan(&system, &SystemScope::Global, &["FakeSpotify"]);
    let (producer, mut consumer) = ring_for(device.sample_rate, 1);
    system
        .start(&device.uid_hash, producer, Instant::now() + Duration::from_secs(2))
        .expect("started");
    wait_for("Zoom's link", || links_into_capture() == ["FakeZoom"]);
    let heard = drain_for(&mut consumer, 1.5);
    let (zoom, spotify) = (share(&heard, 440.0), share(&heard, 1000.0));
    eprintln!("always, Spotify excluded: 440 Hz {zoom:.3}, 1000 Hz {spotify:.3}");
    assert!(zoom > 0.5 && spotify < 0.01, "only Zoom is heard");

    // A new app starts playing: linked as it appears, no restart.
    let _vlc = player("FakeVlc", 700);
    wait_for("VLC's link", || links_into_capture() == ["FakeVlc", "FakeZoom"]);
    let heard = drain_for(&mut consumer, 1.5);
    eprintln!(
        "VLC joined: 700 Hz {:.3}, 1000 Hz {:.3}",
        share(&heard, 700.0),
        share(&heard, 1000.0)
    );
    assert!(share(&heard, 700.0) > 0.2 && share(&heard, 1000.0) < 0.01);

    // `meetings_only` for Spotify, live: Zoom and VLC unlinked at once.
    plan(&system, &SystemScope::Apps(vec!["fakespotify".to_owned()]), &[]);
    wait_for("only Spotify's link", || links_into_capture() == ["FakeSpotify"]);
    let heard = drain_for(&mut consumer, 1.5);
    eprintln!(
        "meetings_only Spotify: 1000 Hz {:.3}, 440 Hz {:.3}",
        share(&heard, 1000.0),
        share(&heard, 440.0)
    );
    assert!(share(&heard, 1000.0) > 0.5 && share(&heard, 440.0) < 0.01);
    system.stop(&device.uid_hash, Instant::now() + Duration::from_secs(2)).expect("stopped");
    wait_for("every link to go", || links_into_capture().is_empty());
    wait_for("our capture node to go", || our_nodes().is_empty());
}

#[test]
#[ignore = "needs a PipeWire session"]
fn l4_lock_and_pause_destroy_our_nodes_and_links() {
    let rig = Rig::new();
    let _mic = virtual_mic();
    let _zoom = player("FakeZoom", 440);
    wait_for("the devices", || {
        node_id(&rig.os, MIC).is_some() && node_id(&rig.os, "FakeZoom").is_some()
    });
    set_default(&rig.os, MIC);
    rig.mic.set_enabled(true);
    rig.system.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic.health().state, HealthState::Running, "{:?}", rig.mic.health());
    assert_eq!(rig.system.health().state, HealthState::Running, "{:?}", rig.system.health());
    wait_for("both our nodes", || our_nodes().len() == 2);
    // `always`: every app stream, the virtual microphone's feeder included.
    wait_for("Zoom linked", || links_into_capture().contains(&"FakeZoom".to_owned()));

    rig.state.set_locked(true);
    rig.tick();
    assert_eq!(rig.mic.health().reason, Some(MicReason::Locked));
    assert_eq!(rig.system.health().reason, Some(SystemReason::Locked));
    assert_eq!(our_nodes(), Vec::<String>::new(), "no node of ours: the mic indicator turns off");
    assert_eq!(links_into_capture(), Vec::<String>::new());

    rig.state.set_locked(false);
    rig.tick();
    wait_for("both back", || our_nodes().len() == 2);
    rig.state.set_paused(true);
    rig.tick();
    assert_eq!(our_nodes(), Vec::<String>::new());
    let _ = rig.capture.counters();
}

#[test]
#[ignore = "needs a PipeWire session"]
fn l5_a_new_default_source_moves_the_microphone() {
    let rig = Rig::new();
    let _mic = virtual_mic();
    let second = spawn(
        "pw-loopback",
        &[
            "--capture-props",
            "{ media.class = Audio/Sink node.name = test-second-feed }",
            "--playback-props",
            "{ media.class = Audio/Source node.name = test-second-mic audio.position = [ MONO ] }",
        ],
    );
    wait_for("two sources", || {
        node_id(&rig.os, MIC).is_some() && node_id(&rig.os, "test-second-mic").is_some()
    });
    set_default(&rig.os, MIC);
    rig.mic.set_enabled(true);
    rig.tick();
    assert_eq!(rig.mic.health().device, Some(source_device_id(MIC, None)));
    // The metadata change wakes the supervisor: the test only ticks when
    // woken, as the supervisor's worker does.
    while rig.mic_wake.wait(Duration::from_millis(10)) {}
    set_default(&rig.os, "test-second-mic");
    assert!(rig.mic_wake.wait(Duration::from_secs(5)), "default.audio.source woke the microphone");
    rig.mic.tick();
    assert_eq!(
        rig.mic.health().device,
        Some(source_device_id("test-second-mic", None)),
        "{:?}",
        rig.mic.health()
    );
    assert_eq!(rig.mic.health().state, HealthState::Running);
    drop(second);
}

#[test]
#[ignore = "needs a PipeWire session"]
fn l6_another_client_recording_the_default_source_is_a_meeting_signal() {
    let os = PipeWireOs::start().expect("thread");
    let _mic = virtual_mic();
    wait_for("the virtual microphone", || node_id(&os, MIC).is_some());
    set_default(&os, MIC);
    let platform = LinuxMeetingPlatform::new(Arc::clone(&os));
    let (in_use, _) = mic_users(&platform.audio(Instant::now()));
    assert!(!in_use, "nobody records yet");
    let out = std::env::temp_dir().join("aftersight-live-record.wav");
    let recorder = spawn(
        "pw-record",
        &["-P", "{ application.name = FakeMeet }", out.to_str().expect("utf-8")],
    );
    let mut users = Vec::new();
    wait_for("pw-record to be seen recording", || {
        let (in_use, found) = mic_users(&platform.audio(Instant::now()));
        users = found;
        in_use
    });
    eprintln!("mic users: {users:?}");
    assert!(users.iter().any(|id| id == "fakemeet" || id == "pw-record"), "{users:?}");
    drop(recorder);
    wait_for("the recorder to stop", || !mic_users(&platform.audio(Instant::now())).0);
    let apps = platform.apps();
    assert!(apps.frontmost.is_none() && apps.windows.is_empty());
}

// ===========================================================================
// P2-10 testing items 1 to 6 (GNOME Wayland). Each prints `RESULT <test>
// key=value ...` lines for the run sheet's results table.
// ===========================================================================

const DEADLINE: Duration = Duration::from_secs(3);
/// The fake meeting app and the other player of items 3 to 5: tagged by
/// binary, name and node name. Not `aftersight…`: that prefix is ours.
const FAKE_MEETING: &str = "fake-meeting-app";
const OTHER_PLAYER: &str = "other-player-app";
/// Added to the built-in meeting list for item 3.
const FAKE_MEETING_LINE: &str = "app      fake-meeting-app             Fake meeting (live tests)\n";
const MIX_NODE: &str = "aftersight-system-audio";

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn result(test: &str, pairs: &[(&str, String)]) {
    let fields: Vec<String> = pairs.iter().map(|(key, value)| format!("{key}={value}")).collect();
    println!("RESULT {test} {}", fields.join(" "));
}

fn say(text: &str) {
    println!("\n>>> {text}\n");
}

fn ms(value: Option<Duration>) -> String {
    value.map_or("never".to_owned(), |d| d.as_millis().to_string())
}

/// A player of `freq` to the default sink, tagged as the app `id` by
/// binary, name and node name (how Linux apps are recognised).
fn tagged_player(id: &str, freq: u32) -> Spawned {
    let props = format!(
        "{{ application.name = \"{id}\" application.process.binary = \"{id}\" node.name = \"{id}\" }}"
    );
    let path = tone(freq);
    spawn("pw-play", &["-P", &props, path.to_str().expect("utf-8 path")])
}

/// A virtual source `name` fed with `freq`, at session priority `priority`
/// (WirePlumber picks the default source by priority when none is
/// configured).
fn virtual_source(name: &str, freq: u32, priority: u32) -> (Spawned, Spawned) {
    let feed = format!("{name}-feed");
    let loopback = spawn(
        "pw-loopback",
        &[
            "--capture-props",
            &format!("{{ media.class = Audio/Sink node.name = {feed} audio.position = [ MONO ] }}"),
            "--playback-props",
            &format!(
                "{{ media.class = Audio/Source node.name = {name} audio.position = [ MONO ] priority.session = {priority} priority.driver = {priority} }}"
            ),
        ],
    );
    std::thread::sleep(Duration::from_millis(800));
    let path = tone(freq);
    let player = spawn("pw-play", &["--target", &feed, path.to_str().expect("utf-8 path")]);
    (loopback, player)
}

/// Forgets the user's chosen default source, so WirePlumber follows
/// priorities (a plugged device takes over, as on a fresh desktop).
fn clear_configured_default() {
    let _ = output("pw-metadata", &["-d", "0", "default.configured.audio.source"]);
}

fn mix_node(graph: &Graph) -> Option<u32> {
    graph.nodes.iter().find(|node| node.name == MIX_NODE).map(|node| node.id)
}

fn linked_into_mix(graph: &Graph, node: u32) -> bool {
    mix_node(graph).is_some_and(|mix| {
        graph.links.iter().any(|link| link.output_node == node && link.input_node == mix)
    })
}

/// Our nodes now: by pid or by our name prefix.
fn own_nodes(graph: &Graph) -> usize {
    let own = std::process::id();
    graph
        .nodes
        .iter()
        .filter(|node| node.pid == Some(own) || node.name.starts_with("aftersight"))
        .count()
}

/// Drains `consumer` for `duration` into one buffer.
fn record_ring(consumer: &mut RingConsumer, duration: Duration) -> Vec<f32> {
    let mut all = Vec::new();
    let mut scratch = Vec::with_capacity(consumer.capacity());
    let started = Instant::now();
    while started.elapsed() < duration {
        std::thread::sleep(Duration::from_millis(50));
        // `drain` clears its output: collect each batch.
        let _ = consumer.drain(&mut scratch);
        all.extend_from_slice(&scratch);
    }
    let _ = consumer.drain(&mut scratch);
    all.extend_from_slice(&scratch);
    all
}

// ---------------------------------------------------------------------------
// The real OS, noting every microphone stream it opens (the restart guard)
// ---------------------------------------------------------------------------

struct Recorded {
    os: Arc<PipeWireOs>,
    opens: Mutex<Vec<(Instant, String)>>,
}

impl AudioOs for Recorded {
    type Stream = <PipeWireOs as AudioOs>::Stream;
    fn server(&self) -> Server {
        self.os.server()
    }
    fn sandboxed(&self) -> bool {
        self.os.sandboxed()
    }
    fn graph(&self) -> Graph {
        self.os.graph()
    }
    fn processes(&self) -> Vec<ProcessEntry> {
        self.os.processes()
    }
    fn own_pid(&self) -> u32 {
        self.os.own_pid()
    }
    fn links_refused(&self) -> bool {
        self.os.links_refused()
    }
    fn set_policy(&self, policy: LinkPolicy) {
        self.os.set_policy(policy);
    }
    fn open(
        &self,
        request: &OpenRequest,
        sink: RingProducer,
        counters: Arc<StreamCounters>,
        deadline: Instant,
    ) -> Result<Self::Stream, AudioError> {
        if let OpenRequest::Mic { node, .. } = request {
            self.opens.lock().unwrap().push((Instant::now(), node.clone()));
        }
        self.os.open(request, sink, counters, deadline)
    }
    fn close(&self, stream: Self::Stream) -> Result<(), AudioError> {
        self.os.close(stream)
    }
}

// ---------------------------------------------------------------------------
// The pipeline harness: real adapters, a given session state, in-memory store
// ---------------------------------------------------------------------------

/// The real lock signal, read as the daemon reads it.
struct LiveState(Arc<dyn aftersight_platform::SessionState>);

impl AudioSystemState for LiveState {
    fn mic_in_use_by_others(&self) -> bool {
        false
    }
    fn is_screen_locked(&self) -> bool {
        self.0.is_locked() || self.0.is_fast_user_switched_away()
    }
    fn is_paused(&self) -> bool {
        self.is_screen_locked()
    }
}

struct Harness<O: AudioOs> {
    mic: MicSupervisor,
    system: SystemSupervisor,
    capture: Arc<LinuxSystemAudio<O>>,
    pipeline: AudioPipeline,
    store: Arc<MockAudioStore>,
}

impl<O: AudioOs> Harness<O> {
    fn new(os: Arc<O>, pw: &PipeWireOs, state: Arc<dyn AudioSystemState>) -> Self {
        let microphone = Arc::new(LinuxMicrophone::new(Arc::clone(&os)).expect("mic"));
        let capture = Arc::new(LinuxSystemAudio::new(os).expect("system"));
        // Every frame counts as speech: the gate alone decides what is kept.
        let vad: VadFactory = Arc::new(|| {
            let mut vad = EnergyVad::default();
            vad.threshold = -1.0;
            Box::new(vad)
        });
        let store = Arc::new(MockAudioStore::default());
        let pipeline = AudioPipeline::new(AudioParts {
            source: Arc::new(SplitSource { mic: microphone.clone(), system: capture.clone() }),
            vad,
            stt: Arc::new(CannedStt::new(&["live"])),
            diarizer: None,
            gate: AudioGate::always(Arc::clone(&state)),
            store: Arc::clone(&store) as Arc<dyn aftersight_audio::AudioStore>,
            clock: Arc::new(SystemClock),
            config: PipelineConfig::default(),
        });
        let mic_wake = Arc::new(Wake::default());
        let system_wake = Arc::new(Wake::default());
        pw.set_wakes(Some(Arc::clone(&mic_wake)), Some(Arc::clone(&system_wake)));
        let mic = MicSupervisor::new(MicParts {
            pipeline: pipeline.clone(),
            platform: microphone as Arc<dyn MicPlatform>,
            system: Arc::clone(&state),
            clock: Arc::new(SystemClock),
            wake: mic_wake,
            config: MicConfig::default(),
        });
        let system = SystemSupervisor::new(SystemParts {
            pipeline: pipeline.clone(),
            platform: capture.clone(),
            system: state,
            clock: Arc::new(SystemClock),
            wake: system_wake,
            config: SystemConfig::default(),
        });
        Self { mic, system, capture, pipeline, store }
    }

    /// One 250 ms step: the supervisors tick, the pipeline pumps and persists.
    fn step(&self) {
        self.mic.tick();
        self.system.tick();
        for _ in 0..2 {
            self.pipeline.pump();
            self.pipeline.persist_ready();
            std::thread::sleep(Duration::from_millis(125));
        }
    }

    fn cut(&self) {
        self.pipeline.cut();
        self.pipeline.persist_ready();
    }

    /// Stored chunks (of `kind`, or any) overlapping `[from, to)`, Unix ms.
    fn chunks_between(&self, kind: Option<DeviceKind>, from: i64, to: i64) -> usize {
        self.store
            .chunks()
            .iter()
            .filter(|(_, chunk)| kind.is_none_or(|kind| chunk.kind == kind))
            .filter(|(_, chunk)| {
                let end = chunk.start_ts + (chunk.samples.len() as i64 * 1_000 / 16_000);
                chunk.start_ts < to && end > from
            })
            .count()
    }
}

// ---------------------------------------------------------------------------
// A playback stream inside this process (item 4)
// ---------------------------------------------------------------------------

/// Plays `freq` from this process: its node carries our pid and nothing
/// else of ours (not our name prefix, not our app ids), so only the pid
/// rule can keep it out of the capture.
struct OwnTone {
    quit: pipewire::channel::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl OwnTone {
    fn start(name: &str, freq: f32) -> Self {
        use pipewire as pw;
        use pw::spa;
        let (quit, quit_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let name = name.to_owned();
        let thread = std::thread::spawn(move || {
            let mainloop = pw::main_loop::MainLoopRc::new(None).expect("main loop");
            let context = pw::context::ContextRc::new(&mainloop, None).expect("context");
            let core = context.connect_rc(None).expect("core");
            let mut props = pw::properties::PropertiesBox::new();
            props.insert("media.type", "Audio");
            props.insert("media.category", "Playback");
            props.insert("media.role", "Music");
            props.insert("node.name", name.as_str());
            props.insert("application.name", name.as_str());
            let stream = pw::stream::StreamRc::new(core.clone(), &name, props).expect("stream");
            let step = std::f32::consts::TAU * freq / RATE as f32;
            let mut phase = 0.0_f32;
            let _listener = stream
                .add_local_listener_with_user_data(())
                .process(move |stream, ()| {
                    let Some(mut buffer) = stream.dequeue_buffer() else { return };
                    let Some(data) = buffer.datas_mut().first_mut() else { return };
                    let frames = match data.data() {
                        Some(bytes) => {
                            for sample in bytes.as_chunks_mut::<4>().0 {
                                sample.copy_from_slice(&(phase.sin() * 0.4).to_le_bytes());
                                phase = (phase + step) % std::f32::consts::TAU;
                            }
                            bytes.len() / 4
                        }
                        None => return,
                    };
                    let chunk = data.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = 4;
                    *chunk.size_mut() = (frames * 4) as u32;
                })
                .register()
                .expect("listener");
            let mut info = spa::param::audio::AudioInfoRaw::new();
            info.set_format(spa::param::audio::AudioFormat::F32LE);
            info.set_rate(RATE);
            info.set_channels(1);
            let mut position = [0_u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
            info.set_position(position);
            let object = spa::pod::Object {
                type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
                id: spa::param::ParamType::EnumFormat.as_raw(),
                properties: info.into(),
            };
            let (cursor, _) = spa::pod::serialize::PodSerializer::serialize(
                std::io::Cursor::new(Vec::new()),
                &spa::pod::Value::Object(object),
            )
            .expect("format");
            let bytes = cursor.into_inner();
            let pod = spa::pod::Pod::from_bytes(&bytes).expect("pod");
            stream
                .connect(
                    spa::utils::Direction::Output,
                    None,
                    pw::stream::StreamFlags::AUTOCONNECT
                        | pw::stream::StreamFlags::MAP_BUFFERS
                        | pw::stream::StreamFlags::RT_PROCESS,
                    &mut [pod],
                )
                .expect("connect");
            let weak = mainloop.downgrade();
            let _attached = quit_rx.attach(mainloop.loop_(), move |()| {
                if let Some(mainloop) = weak.upgrade() {
                    mainloop.quit();
                }
            });
            let _ = ready_tx.send(());
            mainloop.run();
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).expect("own tone started");
        Self { quit, thread: Some(thread) }
    }
}

impl Drop for OwnTone {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ---------------------------------------------------------------------------
// The desktop session's lock (item 6)
// ---------------------------------------------------------------------------

/// The logind session on `seat0` for this user (the desktop).
fn desktop_session() -> String {
    let uid = output("id", &["-u"]).trim().to_owned();
    output("loginctl", &["list-sessions", "--no-legend"])
        .lines()
        .map(str::split_whitespace)
        .filter_map(|mut columns| {
            let (id, user_id) = (columns.next()?, columns.next()?);
            let _user = columns.next()?;
            let seat = columns.next()?;
            (user_id == uid && seat == "seat0").then(|| id.to_owned())
        })
        .next()
        .expect("a desktop session on seat0")
}

fn locked_hint(session: &str) -> bool {
    output("loginctl", &["show-session", session, "-p", "LockedHint", "--value"]).trim() == "yes"
}

// ---------------------------------------------------------------------------
// 1. The audio conformance suite on real PipeWire
// ---------------------------------------------------------------------------

/// Item 1. The shared `AudioSource` contract on the PipeWire microphone (a
/// virtual source) and on per-app system audio (a player linked), and the
/// locked-session contract on both.
#[test]
#[ignore = "needs a PipeWire session"]
fn t1_the_audio_conformance_suite_passes_on_real_pipewire() {
    let os = PipeWireOs::start().expect("thread");
    let _mic = virtual_mic();
    let _music = tagged_player(OTHER_PLAYER, 440);
    wait_for("the devices", || node_id(&os, MIC).is_some() && node_id(&os, OTHER_PLAYER).is_some());
    set_default(&os, MIC);
    let mic = Arc::new(LinuxMicrophone::new(Arc::clone(&os)).expect("mic"));
    let system = Arc::new(LinuxSystemAudio::new(Arc::clone(&os)).expect("system"));
    plan(&system, &SystemScope::Global, &[]);
    let mic_info = mic
        .list_devices()
        .into_iter()
        .find(|info| info.uid_hash == source_device_id(MIC, None))
        .expect("the virtual microphone is listed");
    let wait = |_: &AudioDeviceInfo| std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    audio_source(mic.as_ref(), &mic_info, &wait);
    let mic_s = started.elapsed();
    let started = Instant::now();
    audio_source(system.as_ref(), &system.device(), &wait);
    let system_s = started.elapsed();
    let split: Arc<dyn AudioSource> =
        Arc::new(SplitSource { mic: mic.clone(), system: system.clone() });
    locked_session_keeps_no_audio(&split, &mic_info, &wait);
    locked_session_keeps_no_audio(&split, &system.device(), &wait);
    wait_for("our nodes to leave the graph", || own_nodes(&os.graph()) == 0);
    result(
        "t1",
        &[
            ("mic_contract_s", format!("{:.1}", mic_s.as_secs_f64())),
            ("system_contract_s", format!("{:.1}", system_s.as_secs_f64())),
            ("locked_session_kept", "0".to_owned()),
        ],
    );
}

// ---------------------------------------------------------------------------
// 2. Microphone: a 1 kHz tone, and following the default source
// ---------------------------------------------------------------------------

/// Item 2a. 30 s from the default source while it carries 1 kHz (a virtual
/// source fed 1 kHz; on real hardware, point `pw-play` at a speaker the
/// microphone hears and set that microphone as default instead). Welch FFT
/// (2^15 points): the peak within 10 Hz of 1 kHz and at least 20 dB above
/// the floor.
#[test]
#[ignore = "needs a PipeWire session"]
fn t2a_the_microphone_hears_a_1khz_tone_for_30_s() {
    let os = PipeWireOs::start().expect("thread");
    let name = "test-tone-mic";
    let _mic = virtual_source(name, 1_000, 1_500);
    wait_for("the tone microphone", || node_id(&os, name).is_some());
    set_default(&os, name);
    let mic = LinuxMicrophone::new(Arc::clone(&os)).expect("mic");
    let info = mic
        .list_devices()
        .into_iter()
        .find(|info| info.uid_hash == source_device_id(name, None))
        .expect("listed");
    let (producer, mut consumer) = ring_for(info.sample_rate, info.channels);
    mic.start(&info.uid_hash, producer, Instant::now() + DEADLINE).expect("started");
    let samples = record_ring(&mut consumer, Duration::from_secs(30));
    mic.stop(&info.uid_hash, Instant::now() + DEADLINE).expect("stopped");
    clear_configured_default();

    let mono = tone::first_channel(&samples, info.channels);
    let seconds = mono.len() as f64 / f64::from(info.sample_rate);
    let spectrum = tone::spectrum(&mono, info.sample_rate);
    let peak = spectrum.peak_hz(100.0, 8_000.0);
    let above = spectrum.band_db(1_000.0, 10.0) - spectrum.floor_db(100.0, 8_000.0, 10.0);
    result(
        "t2a",
        &[
            ("rate", info.sample_rate.to_string()),
            ("channels", info.channels.to_string()),
            ("recorded_s", format!("{seconds:.2}")),
            ("peak_hz", format!("{peak:.1}")),
            ("tone_above_floor_db", format!("{above:.1}")),
        ],
    );
    assert!(seconds > 29.5, "only {seconds:.2} s of 30 s arrived");
    assert!((peak - 1_000.0).abs() < 10.0, "the strongest tone is at {peak:.1} Hz");
    assert!(above > 20.0, "the 1 kHz peak is only {above:.1} dB above the floor");
}

/// The simulated devices of `t2b` under `AFTERSIGHT_LIVE_DRIVER=vm`.
struct VmDevices {
    headset: Option<(Spawned, Spawned)>,
}

impl VmDevices {
    const USB: &'static str = "snd_aloop.0";

    fn usb(plugged: bool) {
        let bound =
            std::path::Path::new("/sys/bus/platform/drivers/snd_aloop").join(Self::USB).exists();
        if bound == plugged {
            return;
        }
        let verb = if plugged { "bind" } else { "unbind" };
        let status = Command::new("sudo")
            .args([
                "-n",
                "sh",
                "-c",
                &format!("echo {} > /sys/bus/platform/drivers/snd_aloop/{verb}", Self::USB),
            ])
            .status()
            .expect("sudo");
        assert!(
            status.success(),
            "could not {verb} the snd-aloop card (sudo -n, modprobe snd-aloop)"
        );
    }

    fn headset(&mut self, connected: bool) {
        self.headset = connected.then(|| virtual_source("test-bluetooth-headset", 700, 3_000));
    }
}

/// Item 2b. Capture follows the default source through device changes, and
/// opens no device twice within 10 s. The supervisor's own worker runs,
/// woken by the `default` metadata, as in the daemon. For each change: the
/// time until a stream opens on the new default (at most 12.5 s: the 10 s
/// guard plus slack), or `NoDevice` when none is left.
///
/// With real devices: when prompted, make 10 changes (unplug the USB
/// microphone, plug it back, connect the Bluetooth headset, disconnect it,
/// ...), waiting for each `followed` line. With `AFTERSIGHT_LIVE_DRIVER=vm`
/// the test makes them: an `snd-aloop` card (a kernel sound card, unbound
/// and rebound like a USB unplug) and a `pw-loopback` source at headset
/// priority. The last two changes come 3 s apart, to show the guard.
#[test]
#[ignore = "needs a PipeWire session and device changes"]
fn t2b_capture_follows_the_default_source_with_one_restart_per_device_per_10_s() {
    let simulated = std::env::var("AFTERSIGHT_LIVE_DRIVER").as_deref() == Ok("vm");
    let pw = PipeWireOs::start().expect("thread");
    let os = Arc::new(Recorded { os: Arc::clone(&pw), opens: Mutex::new(Vec::new()) });
    let state = Arc::new(MockSystemState::default());
    let harness = Harness::new(Arc::clone(&os), &pw, state);
    clear_configured_default();
    // A built-in microphone, below everything else.
    let _builtin = virtual_source("test-builtin-mic", 300, 500);
    let mut devices = VmDevices { headset: None };
    if simulated {
        let _ = Command::new("sudo").args(["-n", "modprobe", "snd-aloop"]).status();
        VmDevices::usb(true);
    }
    wait_for("a default source", || pw.graph().default_source.is_some());
    let worker = harness.mic.spawn().expect("worker");
    harness.mic.set_enabled(true);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(harness.mic.health().state, HealthState::Running, "{:?}", harness.mic.health());

    let stop = Arc::new(AtomicBool::new(false));
    let driver = simulated.then(|| {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            // Each step changes the default: USB 2009 > built-in 500;
            // headset 3000 > USB.
            let steps: [(&str, bool, u64); 12] = [
                ("usb", false, 15),
                ("usb", true, 15),
                ("headset", true, 15),
                ("headset", false, 15),
                ("usb", false, 15),
                ("headset", true, 15),
                ("headset", false, 15),
                ("usb", true, 15),
                ("headset", true, 15),
                ("headset", false, 15),
                ("headset", true, 3),
                ("headset", false, 15),
            ];
            for (device, on, then_wait) in steps {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if device == "usb" {
                    VmDevices::usb(on);
                } else {
                    devices.headset(on);
                }
                std::thread::sleep(Duration::from_secs(then_wait));
            }
            devices
        })
    });
    if !simulated {
        say("Make 10 device changes (USB mic out/in, Bluetooth headset on/off). Wait for each `followed` line.");
    }

    let wanted_changes = if simulated { 12 } else { 10 };
    let default_now = || pw.graph().default_source;
    let mut last = default_now();
    let (mut changes, mut follow_ms, mut superseded) = (0, Vec::<u128>::new(), 0);
    let started = Instant::now();
    while changes < wanted_changes && started.elapsed() < Duration::from_secs(900) {
        std::thread::sleep(Duration::from_millis(50));
        let current = default_now();
        if current == last {
            continue;
        }
        let seen_at = Instant::now();
        // Settled: the same for 300 ms (a removal can pass through none).
        std::thread::sleep(Duration::from_millis(300));
        if default_now() != current {
            continue;
        }
        changes += 1;
        // The supervisor is woken by the metadata event and may open before
        // this 50 ms poll sees the change: opens from 1 s before count, and
        // the time is measured from when the change was seen (50 ms
        // resolution; 0 means the stream opened before the poll saw it).
        let changed_at = seen_at;
        let window = seen_at - Duration::from_secs(1);
        last.clone_from(&current);
        let followed = loop {
            let opened = os
                .opens
                .lock()
                .unwrap()
                .iter()
                .find(|(at, node)| *at >= window && Some(node) == current.as_ref())
                .map(|(at, _)| *at);
            let on_new = match &current {
                Some(_) => opened.map(|at| at.saturating_duration_since(changed_at)),
                None => (harness.mic.health().reason == Some(MicReason::NoDevice))
                    .then(|| changed_at.elapsed()),
            };
            if let Some(elapsed) = on_new {
                break Some(elapsed);
            }
            if changed_at.elapsed() > Duration::from_millis(12_500) || default_now() != current {
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        match followed {
            Some(elapsed) => {
                println!("change {changes}: followed in {} ms", elapsed.as_millis());
                follow_ms.push(elapsed.as_millis());
            }
            None if default_now() != current => {
                superseded += 1;
                println!("change {changes}: superseded by another change before following");
            }
            None => panic!("change {changes}: not followed within 12.5 s"),
        }
    }
    stop.store(true, Ordering::Relaxed);
    if let Some(driver) = driver {
        drop(driver.join());
    }
    if simulated {
        VmDevices::usb(true);
    }
    drop(worker);

    let opens = os.opens.lock().unwrap().clone();
    let mut by_device: HashMap<String, Vec<Instant>> = HashMap::new();
    for (at, node) in &opens {
        by_device.entry(node.clone()).or_default().push(*at);
    }
    let closest = by_device
        .values()
        .flat_map(|times| times.windows(2).map(|pair| pair[1] - pair[0]).collect::<Vec<_>>())
        .min();
    result(
        "t2b",
        &[
            ("driver", if simulated { "vm" } else { "hands" }.to_owned()),
            ("changes", changes.to_string()),
            ("followed", follow_ms.len().to_string()),
            ("superseded", superseded.to_string()),
            ("follow_ms_max", follow_ms.iter().max().copied().unwrap_or(0).to_string()),
            ("stream_opens", opens.len().to_string()),
            ("supervisor_restarts", harness.mic.restarts().to_string()),
            (
                "closest_reopen_same_device_s",
                closest.map_or("none".to_owned(), |d| format!("{:.1}", d.as_secs_f64())),
            ),
        ],
    );
    assert_eq!(changes, wanted_changes, "fewer device changes were seen than made");
    assert!(
        closest.is_none_or(|gap| gap >= Duration::from_secs(10)),
        "a device was reopened within 10 s"
    );
}

// ---------------------------------------------------------------------------
// 3. Per-app capture: only the meeting app's 1 kHz
// ---------------------------------------------------------------------------

fn capture_spectrum(system: &LinuxSystemAudio<PipeWireOs>, seconds: u64) -> (tone::Spectrum, u32) {
    let device = system.device();
    let (producer, mut consumer) = ring_for(device.sample_rate, 1);
    system.start(&device.uid_hash, producer, Instant::now() + DEADLINE).expect("started");
    // Links are made as the policy applies: skip the first half second.
    std::thread::sleep(Duration::from_millis(500));
    let _ = record_ring(&mut consumer, Duration::from_millis(100));
    let samples = record_ring(&mut consumer, Duration::from_secs(seconds));
    system.stop(&device.uid_hash, Instant::now() + DEADLINE).expect("stopped");
    (tone::spectrum(&samples, device.sample_rate), device.sample_rate)
}

/// Item 3. `fake-meeting-app` (on the test's meeting list) plays 1 kHz and
/// `other-player-app` 2 kHz. `meetings_only` for the meeting app, then
/// `always` with the other player excluded: each captures 1 kHz with
/// 2 kHz more than 40 dB lower.
#[test]
#[ignore = "needs a PipeWire session"]
fn t3_per_app_capture_keeps_only_the_meeting_apps_1khz() {
    let list = format!(
        "{}{FAKE_MEETING_LINE}",
        include_str!("../../aftersight-audio/data/meeting_apps.txt")
    );
    MeetingApps::parse(&list).expect("the test's meeting list parses");
    let os = PipeWireOs::start().expect("thread");
    let _meeting = tagged_player(FAKE_MEETING, 1_000);
    let _other = tagged_player(OTHER_PLAYER, 2_000);
    wait_for("both players", || {
        node_id(&os, FAKE_MEETING).is_some() && node_id(&os, OTHER_PLAYER).is_some()
    });
    let system = LinuxSystemAudio::new(Arc::clone(&os)).expect("system");
    let mut rows = Vec::new();
    for (mode, scope, excluded) in [
        ("meetings_only", SystemScope::Apps(vec![FAKE_MEETING.to_owned()]), vec![]),
        ("always_excluding_other", SystemScope::Global, vec![OTHER_PLAYER]),
    ] {
        plan(&system, &scope, &excluded);
        let (spectrum, _) = capture_spectrum(&system, 10);
        let peak = spectrum.peak_hz(100.0, 8_000.0);
        let gap = spectrum.band_db(1_000.0, 10.0) - spectrum.band_db(2_000.0, 10.0);
        let two_above_floor =
            spectrum.band_db(2_000.0, 10.0) - spectrum.floor_db(100.0, 8_000.0, 10.0);
        rows.push((mode, peak, gap, two_above_floor));
    }
    for (mode, peak, gap, two) in &rows {
        result(
            &format!("t3_{mode}"),
            &[
                ("peak_hz", format!("{peak:.1}")),
                ("db_1khz_minus_2khz", format!("{gap:.1}")),
                ("db_2khz_above_floor", format!("{two:.1}")),
            ],
        );
    }
    for (mode, peak, gap, _) in rows {
        assert!((peak - 1_000.0).abs() < 10.0, "{mode}: the strongest tone is at {peak:.1} Hz");
        assert!(gap > 40.0, "{mode}: the 2 kHz player leaked in, only {gap:.1} dB below");
    }
}

// ---------------------------------------------------------------------------
// 4. Our own audio is never captured
// ---------------------------------------------------------------------------

/// Item 4. This process plays 3.3 kHz (a node with our pid but neither our
/// name prefix nor our app ids) while the fake meeting app plays 1 kHz;
/// `always`, nothing excluded. Our node is never linked, 1 kHz is the peak,
/// and 3.3 kHz is more than 60 dB below it. (Not 3 kHz: that is an odd
/// harmonic of the 16-bit 1 kHz tone, about 92 dB down. The floor of
/// synthetic audio is near zero, so "above the floor" is no measure here.)
#[test]
#[ignore = "needs a PipeWire session"]
fn t4_our_own_playback_never_reaches_the_capture() {
    let os = PipeWireOs::start().expect("thread");
    let own = OwnTone::start("own-process-tone", 3_300.0);
    let _meeting = tagged_player(FAKE_MEETING, 1_000);
    wait_for("both players", || {
        node_id(&os, "own-process-tone").is_some() && node_id(&os, FAKE_MEETING).is_some()
    });
    let graph = os.graph();
    let own_node = graph.nodes.iter().find(|node| node.name == "own-process-tone").expect("ours");
    assert_eq!(own_node.pid, Some(std::process::id()), "our playback node carries our pid");
    let own_id = own_node.id;
    let system = LinuxSystemAudio::new(Arc::clone(&os)).expect("system");
    plan(&system, &SystemScope::Global, &[]);
    let device = system.device();
    let (producer, mut consumer) = ring_for(device.sample_rate, 1);
    system.start(&device.uid_hash, producer, Instant::now() + DEADLINE).expect("started");
    let meeting_id = node_id(&os, FAKE_MEETING).expect("meeting node");
    wait_for("the meeting app's link", || linked_into_mix(&os.graph(), meeting_id));
    let mut own_linked = false;
    let mut samples = Vec::new();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        own_linked |= linked_into_mix(&os.graph(), own_id);
        samples.extend(record_ring(&mut consumer, Duration::from_millis(200)));
    }
    system.stop(&device.uid_hash, Instant::now() + DEADLINE).expect("stopped");
    drop(own);
    let spectrum = tone::spectrum(&samples, device.sample_rate);
    let peak = spectrum.peak_hz(100.0, 8_000.0);
    let own_above = spectrum.band_db(3_300.0, 10.0) - spectrum.floor_db(100.0, 8_000.0, 10.0);
    let gap = spectrum.band_db(1_000.0, 10.0) - spectrum.band_db(3_300.0, 10.0);
    result(
        "t4",
        &[
            ("own_node_linked", own_linked.to_string()),
            ("peak_hz", format!("{peak:.1}")),
            ("db_3_3khz_above_floor", format!("{own_above:.1}")),
            ("db_1khz_minus_3_3khz", format!("{gap:.1}")),
        ],
    );
    assert!(!own_linked, "our own playback node was linked");
    assert!((peak - 1_000.0).abs() < 10.0, "the strongest tone is at {peak:.1} Hz");
    assert!(gap > 60.0, "our 3.3 kHz reached the capture: only {gap:.1} dB below 1 kHz");
}

// ---------------------------------------------------------------------------
// 5. A new app is linked within 1 s; an excluded one never
// ---------------------------------------------------------------------------

/// Item 5. `always`, `other-player-app` excluded, the capture running. Five
/// new players start one after another: the time from each node appearing
/// in the graph to its link into our capture (at most 1 s), and from the
/// process start. Then the excluded app starts twice and is watched for
/// 5 s each: never linked, and its 2 kHz stays out.
#[test]
#[ignore = "needs a PipeWire session"]
fn t5_a_new_app_is_linked_within_1_s_and_an_excluded_app_never() {
    let os = PipeWireOs::start().expect("thread");
    let system = LinuxSystemAudio::new(Arc::clone(&os)).expect("system");
    plan(&system, &SystemScope::Global, &[OTHER_PLAYER]);
    let device = system.device();
    let (producer, mut consumer) = ring_for(device.sample_rate, 1);
    system.start(&device.uid_hash, producer, Instant::now() + DEADLINE).expect("started");
    wait_for("our capture node", || mix_node(&os.graph()).is_some());

    let (mut from_node, mut from_spawn) = (Vec::new(), Vec::new());
    for n in 0..5 {
        let name = format!("late-player-{n}");
        let spawned_at = Instant::now();
        let player = tagged_player(&name, 700);
        let mut node_at = None;
        let mut link_at = None;
        while link_at.is_none() && spawned_at.elapsed() < Duration::from_secs(10) {
            let graph = os.graph();
            if let Some(node) = graph.nodes.iter().find(|node| node.name == name) {
                node_at.get_or_insert_with(Instant::now);
                if linked_into_mix(&graph, node.id) {
                    link_at = Some(Instant::now());
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let (node_at, link_at) =
            (node_at.expect("the player's node appeared"), link_at.expect("the player was linked"));
        from_node.push(link_at - node_at);
        from_spawn.push(link_at - spawned_at);
        let _ = record_ring(&mut consumer, Duration::from_millis(300));
        drop(player);
        std::thread::sleep(Duration::from_millis(500));
    }

    let mut excluded_linked = false;
    let mut samples = Vec::new();
    for _ in 0..2 {
        let player = tagged_player(OTHER_PLAYER, 2_000);
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            let graph = os.graph();
            if let Some(node) = graph.nodes.iter().find(|node| node.name == OTHER_PLAYER) {
                excluded_linked |= linked_into_mix(&graph, node.id);
            }
            samples.extend(record_ring(&mut consumer, Duration::from_millis(100)));
        }
        drop(player);
    }
    system.stop(&device.uid_hash, Instant::now() + DEADLINE).expect("stopped");
    let spectrum = tone::spectrum(&samples, device.sample_rate);
    let two_above = spectrum.band_db(2_000.0, 10.0) - spectrum.floor_db(100.0, 8_000.0, 10.0);
    let max_node = from_node.iter().max().copied().unwrap_or_default();
    let max_spawn = from_spawn.iter().max().copied().unwrap_or_default();
    result(
        "t5",
        &[
            ("joins", from_node.len().to_string()),
            (
                "node_to_link_ms",
                from_node.iter().map(|d| d.as_millis().to_string()).collect::<Vec<_>>().join(","),
            ),
            ("node_to_link_ms_max", max_node.as_millis().to_string()),
            ("spawn_to_link_ms_max", max_spawn.as_millis().to_string()),
            ("excluded_linked", excluded_linked.to_string()),
            ("db_2khz_above_floor", format!("{two_above:.1}")),
        ],
    );
    assert!(max_node <= Duration::from_secs(1), "a new app was linked only after {max_node:?}");
    assert!(!excluded_linked, "the excluded app was linked");
    assert!(two_above < 6.0, "the excluded app's 2 kHz reached the capture: {two_above:.1} dB");
}

// ---------------------------------------------------------------------------
// 6. Locking: our nodes gone (the mic indicator off) within 2 s, nothing kept
// ---------------------------------------------------------------------------

/// Item 6. Both streams recording (the virtual microphone and a player in
/// `always`), with the real lock signal as the daemon reads it. Lock the
/// session (Super+L, or `AFTERSIGHT_LIVE_LOCK=loginctl`): the time from
/// logind's `LockedHint` turning on (polled every 50 ms) to the last node
/// of ours leaving the graph, at most 2 s. GNOME's microphone indicator
/// shows while any recording stream exists, so this is when it turns off;
/// the run sheet adds screenshots. Zero chunks of either kind may overlap
/// the locked interval, and recording resumes after unlock.
#[test]
#[ignore = "needs a GNOME session and a lock"]
fn t6_locking_turns_the_mic_indicator_off_within_2_s_and_keeps_nothing() {
    let self_lock = std::env::var("AFTERSIGHT_LIVE_LOCK").as_deref() == Ok("loginctl");
    let session = desktop_session();
    let pw = PipeWireOs::start().expect("thread");
    let _mic = virtual_mic();
    let _music = tagged_player(OTHER_PLAYER, 440);
    wait_for("the devices", || node_id(&pw, MIC).is_some() && node_id(&pw, OTHER_PLAYER).is_some());
    set_default(&pw, MIC);
    let state: Arc<dyn AudioSystemState> =
        Arc::new(LiveState(aftersight_platform::session_state()));
    assert!(
        !state.is_screen_locked(),
        "the session reads as locked before the test (XDG_SESSION_ID?)"
    );
    let harness = Harness::new(Arc::clone(&pw), &pw, state);
    harness.mic.set_enabled(true);
    harness.system.set_enabled(true);
    for _ in 0..8 {
        harness.step();
    }
    assert_eq!(own_nodes(&pw.graph()), 2, "both streams record before the lock");
    println!("PHASE recording");
    // Recording before the lock, kept as chunks (and, when the test locks
    // itself, time for a screenshot of the indicator on).
    for _ in 0..20 {
        harness.step();
    }
    harness.cut();
    let before_lock_ms = now_ms();
    let kept_before = harness.chunks_between(None, 0, before_lock_ms);

    // logind's LockedHint, polled on its own thread.
    let hint: Arc<Mutex<(Option<Instant>, Option<Instant>)>> = Arc::default();
    let watching = Arc::new(AtomicBool::new(true));
    let poller = {
        let (hint, watching, session) = (Arc::clone(&hint), Arc::clone(&watching), session.clone());
        std::thread::spawn(move || {
            while watching.load(Ordering::Relaxed) {
                let locked = locked_hint(&session);
                let mut seen = hint.lock().unwrap();
                if locked && seen.0.is_none() {
                    seen.0 = Some(Instant::now());
                }
                if !locked && seen.0.is_some() && seen.1.is_none() {
                    seen.1 = Some(Instant::now());
                }
                drop(seen);
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let lock_cmd_at = Instant::now();
    if self_lock {
        let _ = output("loginctl", &["lock-session", &session]);
    } else {
        say("Press Super+L now. Wait about 20 s on the lock screen, then unlock.");
    }
    let (mut lock_ms, mut unlock_ms) = (None, None);
    let mut nodes_gone_at = None;
    let started = Instant::now();
    let mut last_cut = Instant::now();
    while started.elapsed() < Duration::from_secs(300) {
        let (locked_at, unlocked_at) = *hint.lock().unwrap();
        if locked_at.is_some() && lock_ms.is_none() {
            lock_ms = Some(now_ms() - locked_at.map_or(0, |at| at.elapsed().as_millis() as i64));
            println!("PHASE locked");
        }
        if locked_at.is_some() && nodes_gone_at.is_none() && own_nodes(&pw.graph()) == 0 {
            nodes_gone_at = Some(Instant::now());
        }
        if self_lock
            && locked_at.is_some_and(|at| at.elapsed() > Duration::from_secs(20))
            && unlocked_at.is_none()
        {
            let _ = output("loginctl", &["unlock-session", &session]);
        }
        if let Some(at) = unlocked_at {
            unlock_ms = Some(now_ms() - at.elapsed().as_millis() as i64);
            println!("PHASE unlocked");
            break;
        }
        harness.step();
        if last_cut.elapsed() >= Duration::from_secs(5) {
            harness.cut();
            last_cut = Instant::now();
        }
    }
    let resume_started = Instant::now();
    let mut resumed = None;
    while resume_started.elapsed() < Duration::from_secs(10) && resumed.is_none() {
        harness.step();
        if own_nodes(&pw.graph()) == 2 {
            resumed = Some(resume_started.elapsed());
        }
    }
    // Recording after unlock, kept as chunks.
    let after_unlock_ms = now_ms();
    for _ in 0..12 {
        harness.step();
    }
    harness.cut();
    let kept_after = harness.chunks_between(None, after_unlock_ms, i64::MAX);
    watching.store(false, Ordering::Relaxed);
    let _ = poller.join();
    let (locked_at, _) = *hint.lock().unwrap();
    let locked_at = locked_at.expect("the session never locked");
    let lock_ms = lock_ms.expect("lock time");
    let unlock_ms = unlock_ms.expect("the session never unlocked");
    let gone = nodes_gone_at.map(|at| at.saturating_duration_since(locked_at));
    let kept = harness.chunks_between(None, lock_ms, unlock_ms);
    result(
        "t6",
        &[
            ("lock", if self_lock { "loginctl" } else { "keyboard" }.to_owned()),
            (
                "command_to_locked_hint_ms",
                if self_lock { ms(Some(locked_at - lock_cmd_at)) } else { "n/a".to_owned() },
            ),
            ("locked_s", format!("{:.1}", (unlock_ms - lock_ms) as f64 / 1_000.0)),
            ("locked_hint_to_nodes_gone_ms", ms(gone)),
            ("chunks_kept_while_locked", kept.to_string()),
            ("chunks_before_lock", kept_before.to_string()),
            ("chunks_after_unlock", kept_after.to_string()),
            (
                "mic_chunks_total",
                harness.chunks_between(Some(DeviceKind::Mic), 0, i64::MAX).to_string(),
            ),
            (
                "system_chunks_total",
                harness.chunks_between(Some(DeviceKind::System), 0, i64::MAX).to_string(),
            ),
            ("resumed_after_unlock_ms", ms(resumed)),
        ],
    );
    let gone = gone.expect("our nodes never left the graph while locked");
    assert!(gone <= Duration::from_secs(2), "the microphone was released only after {gone:?}");
    assert!(kept_before > 0, "nothing was kept before the lock: the check below would be empty");
    assert_eq!(kept, 0, "audio was kept while the session was locked");
    assert!(kept_after > 0, "nothing was kept after unlock");
    assert!(resumed.is_some(), "recording did not resume after unlock");
    let _ = harness.capture.counters();
}

// Item 8 (STT RTF per backend) is a bench, not a test:
// scripts/bench/linux-stt-rtf.sh runs `stt_eval` for each build.
