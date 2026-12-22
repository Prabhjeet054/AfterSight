//! Live tests against real Windows audio (P2-07 testing, items 1 to 9).
//! Every test is `#[ignore]`: run them on a Windows 11 desktop session, one
//! at a time, following docs/testing/windows-audio.md, which says what to do
//! while each runs:
//!
//! ```powershell
//! cargo test -p aftersight-audio-windows --test live_windows -- --ignored --nocapture --test-threads 1 t2_
//! ```
//!
//! `cargo test` also builds `examples/tone_player.rs`, the tone fixture.
//! Tests copy it as `aftersight-fake-meeting.exe` (a meeting app on the
//! test's meeting list) and `aftersight-other-player.exe` (another player,
//! or the excluded app), since Windows names processes by image.
//!
//! Each test prints `RESULT <test> key=value ...` lines: those numbers go in
//! the run sheet's results table.

#![cfg(windows)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::too_many_lines
)]

#[path = "support/tone.rs"]
mod tone;

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aftersight_audio::conformance::{audio_source, locked_session_keeps_no_audio};
use aftersight_audio::engine::mic::{
    MicConfig, MicParts, MicPlatform, MicReason, MicSupervisor, Wake,
};
use aftersight_audio::engine::signals::{BrowserUrls, PlatformSignals};
use aftersight_audio::engine::system::{
    SplitSource, SystemConfig, SystemParts, SystemPlatform, SystemReason, SystemScope,
    SystemSupervisor, TapPlan,
};
use aftersight_audio::mock::{CannedStt, EnergyVad, MockAudioStore};
use aftersight_audio::{
    ring_for, AudioDeviceInfo, AudioError, AudioGate, AudioParts, AudioPipeline, AudioSource,
    AudioSystemState, DeviceKind, MeetingApps, MeetingSignalSource, MeetingStateMachine,
    MeetingTimings, MeetingTransition, PipelineConfig, RingConsumer, RingProducer, VadFactory,
};
use aftersight_audio_windows::model::{
    AudioOs, Endpoint, Flow, MicPrivacy, OpenRequest, ProcessEntry, Session, StreamCounters,
    TopWindow,
};
use aftersight_audio_windows::rules::{self, endpoint_device_id};
use aftersight_audio_windows::win::{DeviceNotifier, WinAudioOs, WinStream};
use aftersight_audio_windows::{WindowsMeetingPlatform, WindowsMicrophone, WindowsSystemAudio};
use aftersight_core::{HealthState, SystemClock};
use aftersight_platform::SessionState;

const DEADLINE: Duration = Duration::from_secs(3);
const FAKE_MEETING: &str = "aftersight-fake-meeting.exe";
const OTHER_PLAYER: &str = "aftersight-other-player.exe";
/// Added to the built-in meeting list for item 4.
const FAKE_MEETING_LINE: &str =
    "app      aftersight-fake-meeting.exe   Fake meeting (live tests)\n";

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

// ---------------------------------------------------------------------------
// The tone fixture
// ---------------------------------------------------------------------------

fn fixture_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("aftersight-audio-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn tone_player_exe() -> PathBuf {
    if let Some(path) = std::env::var_os("AFTERSIGHT_TONE_PLAYER_EXE") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("test exe");
    exe.ancestors()
        .map(|dir| dir.join("examples").join("tone_player.exe"))
        .find(|candidate| candidate.is_file())
        .expect("tone_player.exe not found: run through `cargo test` (it builds examples) or set AFTERSIGHT_TONE_PLAYER_EXE")
}

/// A `tone_player` copy running as `image`. Killed on drop.
struct Player {
    child: Child,
    pid: u32,
}

impl Player {
    fn start(image: &str, hz: u32, seconds: u32) -> Self {
        let path = fixture_dir().join(image);
        if !path.is_file() {
            std::fs::copy(tone_player_exe(), &path).unwrap();
        }
        let mut child = Command::new(&path)
            .args(["--freq", &hz.to_string(), "--seconds", &seconds.to_string()])
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the tone player");
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = tx.send(line);
        });
        let line = rx.recv_timeout(Duration::from_secs(10)).expect("player ready line");
        assert!(line.starts_with("ready"), "player said {line:?}");
        let pid = child.id();
        // Let its audio session become active.
        std::thread::sleep(Duration::from_millis(500));
        Self { child, pid }
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------
// Recording raw audio, and a recording OS
// ---------------------------------------------------------------------------

/// Drains `consumer` for `duration` into one buffer.
fn record(consumer: &mut RingConsumer, duration: Duration) -> Vec<f32> {
    let mut all = Vec::new();
    let mut scratch = Vec::with_capacity(consumer.capacity());
    let started = Instant::now();
    while started.elapsed() < duration {
        std::thread::sleep(Duration::from_millis(100));
        consumer.drain(&mut scratch);
        all.extend_from_slice(&scratch);
    }
    consumer.drain(&mut scratch);
    all.extend_from_slice(&scratch);
    all
}

/// The real OS, noting every microphone stream it opens (for the restart
/// guard).
#[derive(Default)]
struct Recorded {
    os: WinAudioOs,
    opens: std::sync::Mutex<Vec<(Instant, String)>>,
}

impl AudioOs for Recorded {
    type Stream = WinStream;
    fn endpoints(&self) -> Result<Vec<Endpoint>, AudioError> {
        self.os.endpoints()
    }
    fn default_capture(&self) -> Option<String> {
        self.os.default_capture()
    }
    fn default_render(&self) -> Option<Endpoint> {
        self.os.default_render()
    }
    fn mic_privacy(&self) -> MicPrivacy {
        self.os.mic_privacy()
    }
    fn sessions(&self) -> Vec<Session> {
        self.os.sessions()
    }
    fn processes(&self) -> Vec<ProcessEntry> {
        self.os.processes()
    }
    fn consent_in_use(&self) -> Vec<String> {
        self.os.consent_in_use()
    }
    fn windows(&self) -> (Vec<TopWindow>, Option<u32>) {
        self.os.windows()
    }
    fn build(&self) -> u32 {
        self.os.build()
    }
    fn own_pid(&self) -> u32 {
        self.os.own_pid()
    }
    fn open(
        &self,
        request: &OpenRequest,
        sink: RingProducer,
        counters: Arc<StreamCounters>,
        deadline: Instant,
    ) -> Result<WinStream, AudioError> {
        if let OpenRequest::Mic { endpoint, .. } = request {
            self.opens.lock().unwrap().push((Instant::now(), endpoint.clone()));
        }
        self.os.open(request, sink, counters, deadline)
    }
    fn close(&self, stream: WinStream) -> Result<(), AudioError> {
        self.os.close(stream)
    }
}

// ---------------------------------------------------------------------------
// The pipeline harness: real adapters, real session state, in-memory store
// ---------------------------------------------------------------------------

/// The real lock signal, read as the daemon reads it.
struct LiveState(Arc<dyn SessionState>);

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

struct Harness {
    mic: MicSupervisor,
    system: SystemSupervisor,
    pipeline: AudioPipeline,
    store: Arc<MockAudioStore>,
    mic_wake: Arc<Wake>,
    system_wake: Arc<Wake>,
}

impl Harness {
    fn new<O: AudioOs>(os: Arc<O>) -> Self {
        let microphone = Arc::new(WindowsMicrophone::new(Arc::clone(&os)).unwrap());
        let loopback = Arc::new(WindowsSystemAudio::new(os).unwrap());
        let state: Arc<dyn AudioSystemState> =
            Arc::new(LiveState(aftersight_platform::session_state()));
        // Every frame counts as speech: the gate alone decides what is kept.
        let vad: VadFactory = Arc::new(|| {
            let mut vad = EnergyVad::default();
            vad.threshold = -1.0;
            Box::new(vad)
        });
        let store = Arc::new(MockAudioStore::default());
        let pipeline = AudioPipeline::new(AudioParts {
            source: Arc::new(SplitSource { mic: microphone.clone(), system: loopback.clone() }),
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
        let mic = MicSupervisor::new(MicParts {
            pipeline: pipeline.clone(),
            platform: microphone as Arc<dyn MicPlatform>,
            system: Arc::clone(&state),
            clock: Arc::new(SystemClock),
            wake: Arc::clone(&mic_wake),
            config: MicConfig::default(),
        });
        let system = SystemSupervisor::new(SystemParts {
            pipeline: pipeline.clone(),
            platform: loopback,
            system: state,
            clock: Arc::new(SystemClock),
            wake: Arc::clone(&system_wake),
            config: SystemConfig::default(),
        });
        Self { mic, system, pipeline, store, mic_wake, system_wake }
    }

    /// One 250 ms step: the supervisors tick (as their workers do), the
    /// pipeline pumps and persists.
    fn step(&self) {
        self.mic.tick();
        self.system.tick();
        for _ in 0..2 {
            self.pipeline.pump();
            self.pipeline.persist_ready();
            std::thread::sleep(Duration::from_millis(125));
        }
    }

    /// Cuts the open chunks so they persist now: short chunks give the lock
    /// and pause checks their time resolution.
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

/// Runs harness steps for `duration`, cutting chunks every 5 s.
fn run_for(harness: &Harness, duration: Duration, mut each: impl FnMut()) {
    let started = Instant::now();
    let mut last_cut = Instant::now();
    while started.elapsed() < duration {
        harness.step();
        each();
        if last_cut.elapsed() >= Duration::from_secs(5) {
            harness.cut();
            last_cut = Instant::now();
        }
    }
    harness.cut();
}

fn default_mic(os: &impl AudioOs) -> Endpoint {
    let id = os.default_capture().expect("a default capture endpoint");
    os.endpoints().unwrap().into_iter().find(|endpoint| endpoint.id == id).expect("listed")
}

fn own_capture_sessions(os: &impl AudioOs) -> usize {
    let own = os.own_pid();
    os.sessions()
        .into_iter()
        .filter(|s| s.pid == own && s.flow == Flow::Capture && s.active)
        .count()
}

fn own_image() -> String {
    std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().to_lowercase()
}

fn mic_request(endpoint: &Endpoint) -> OpenRequest {
    OpenRequest::Mic {
        endpoint: endpoint.id.clone(),
        sample_rate: endpoint.sample_rate,
        channels: endpoint.channels,
    }
}

// ---------------------------------------------------------------------------
// 1. The audio conformance suite
// ---------------------------------------------------------------------------

/// Item 1. Speak while it runs; the fixture plays a 440 Hz tone for the
/// system-audio half.
#[test]
#[ignore = "live: a Windows microphone and speakers"]
fn t1_the_audio_conformance_suite_passes_on_real_devices() {
    let os = Arc::new(WinAudioOs);
    rules::loopback_availability(os.build()).expect("process loopback on this build");
    let _music = Player::start(OTHER_PLAYER, 440, 120);
    let mic = Arc::new(WindowsMicrophone::new(Arc::clone(&os)).unwrap());
    let system = Arc::new(WindowsSystemAudio::new(Arc::clone(&os)).unwrap());
    system.set_plan(TapPlan::GlobalExcluding(vec![os.own_pid()]));
    let mic_info = rules::endpoint_info(&default_mic(os.as_ref()));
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
    result(
        "t1",
        &[
            ("mic_device", format!("{:?}", mic_info.name).replace(' ', "_")),
            ("mic_contract_s", format!("{:.1}", mic_s.as_secs_f64())),
            ("system_contract_s", format!("{:.1}", system_s.as_secs_f64())),
            ("locked_session_kept", "0".to_owned()),
        ],
    );
}

// ---------------------------------------------------------------------------
// 2. Microphone: a 1 kHz tone through a speaker
// ---------------------------------------------------------------------------

/// Item 2. Put the speaker near the microphone, at a normal volume.
#[test]
#[ignore = "live: a speaker the microphone can hear"]
fn t2_the_microphone_hears_a_1khz_tone_for_30_s() {
    let os = WinAudioOs;
    let endpoint = default_mic(&os);
    let (rate, channels) = (endpoint.sample_rate, endpoint.channels);
    let player = Player::start(OTHER_PLAYER, 1_000, 40);
    let (producer, mut consumer) = ring_for(rate, channels);
    let counters = Arc::new(StreamCounters::default());
    let stream = os
        .open(&mic_request(&endpoint), producer, Arc::clone(&counters), Instant::now() + DEADLINE)
        .unwrap();
    let samples = record(&mut consumer, Duration::from_secs(30));
    os.close(stream).unwrap();
    player.stop();

    let mono = tone::first_channel(&samples, channels);
    let seconds = mono.len() as f64 / f64::from(rate);
    let spectrum = tone::spectrum(&mono, rate);
    let peak = spectrum.peak_hz(100.0, 8_000.0);
    let above = spectrum.band_db(1_000.0, 10.0) - spectrum.floor_db(100.0, 8_000.0, 10.0);
    let (non_zero, zero) = counters.buffers();
    result(
        "t2",
        &[
            ("device", format!("{:?}", endpoint.name).replace(' ', "_")),
            ("rate", rate.to_string()),
            ("channels", channels.to_string()),
            ("recorded_s", format!("{seconds:.2}")),
            ("peak_hz", format!("{peak:.1}")),
            ("tone_above_floor_db", format!("{above:.1}")),
            ("buffers_non_zero", non_zero.to_string()),
            ("buffers_silent", zero.to_string()),
        ],
    );
    assert!(seconds > 29.5, "only {seconds:.2} s of 30 s arrived");
    assert!((peak - 1_000.0).abs() < 10.0, "the strongest tone is at {peak:.1} Hz");
    assert!(above > 20.0, "the 1 kHz peak is only {above:.1} dB above the floor");
}

// ---------------------------------------------------------------------------
// 3. Device changes: the microphone follows the default, one restart per 10 s
// ---------------------------------------------------------------------------

/// Item 3. When prompted, make 10 device changes (unplug the USB microphone,
/// plug it back, connect the Bluetooth headphones, disconnect them, ...),
/// waiting for each `followed` line before the next.
#[test]
#[ignore = "live: a USB microphone and Bluetooth headphones"]
fn t3_capture_follows_the_default_device_with_one_restart_per_10_s() {
    let os = Arc::new(Recorded::default());
    let harness = Harness::new(Arc::clone(&os));
    let _notifier = DeviceNotifier::register(
        Arc::clone(&harness.mic_wake),
        Some(Arc::clone(&harness.system_wake)),
    )
    .expect("device notifications");
    // The supervisor's own worker, woken by the notifier as in the daemon.
    let worker = harness.mic.spawn().unwrap();
    harness.mic.set_enabled(true);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(harness.mic.health().state, HealthState::Running);

    say("Make 10 device changes (USB mic out/in, Bluetooth headphones on/off). Wait for each `followed` line.");
    let mut changes = 0;
    let mut follow_ms: Vec<u128> = Vec::new();
    let mut last_default = os.default_capture();
    let started = Instant::now();
    while changes < 10 && started.elapsed() < Duration::from_secs(900) {
        std::thread::sleep(Duration::from_millis(100));
        let current = os.default_capture();
        if current == last_default {
            continue;
        }
        changes += 1;
        let changed_at = Instant::now();
        last_default.clone_from(&current);
        // Followed: running on the new default, or Degraded(NoDevice) when
        // none is left. Allowed: the 10 s guard plus 2.5 s.
        let followed = loop {
            let health = harness.mic.health();
            let on_new = match &current {
                Some(id) => health.device == Some(endpoint_device_id(id)),
                None => health.reason == Some(MicReason::NoDevice),
            };
            if on_new {
                break Some(changed_at.elapsed());
            }
            if changed_at.elapsed() > Duration::from_millis(12_500)
                || os.default_capture() != current
            {
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        match followed {
            Some(elapsed) => {
                println!("change {changes}: followed {current:?} in {} ms", elapsed.as_millis());
                follow_ms.push(elapsed.as_millis());
            }
            None if os.default_capture() != current => {
                println!("change {changes}: superseded by another change before following");
            }
            None => panic!("change {changes}: did not follow {current:?} within 12.5 s"),
        }
    }
    drop(worker);

    // At most one stream open per device in any 10 s window.
    let opens = os.opens.lock().unwrap().clone();
    let mut by_device: HashMap<String, Vec<Instant>> = HashMap::new();
    for (at, id) in &opens {
        by_device.entry(id.clone()).or_default().push(*at);
    }
    let closest = by_device
        .values()
        .flat_map(|times| times.windows(2).map(|pair| pair[1] - pair[0]).collect::<Vec<_>>())
        .min();
    result(
        "t3",
        &[
            ("changes", changes.to_string()),
            ("followed", follow_ms.len().to_string()),
            ("follow_ms_max", follow_ms.iter().max().copied().unwrap_or(0).to_string()),
            ("stream_opens", opens.len().to_string()),
            ("supervisor_restarts", harness.mic.restarts().to_string()),
            (
                "closest_reopen_same_device_s",
                closest.map_or("none".to_owned(), |d| format!("{:.1}", d.as_secs_f64())),
            ),
        ],
    );
    assert_eq!(changes, 10, "fewer than 10 device changes were seen");
    assert!(
        closest.is_none_or(|gap| gap >= Duration::from_secs(10)),
        "a device was reopened within 10 s"
    );
}

// ---------------------------------------------------------------------------
// 4. Include mode: only the meeting app is heard
// ---------------------------------------------------------------------------

/// Item 4. Nothing else should play sound during the test.
#[test]
#[ignore = "live: speakers (or any render device)"]
fn t4_include_mode_captures_only_the_meeting_apps_tone() {
    let os = Arc::new(WinAudioOs);
    rules::loopback_availability(os.build()).expect("process loopback on this build");
    let list = format!(
        "{}{FAKE_MEETING_LINE}",
        include_str!("../../aftersight-audio/data/meeting_apps.txt")
    );
    MeetingApps::parse(&list).expect("the test's meeting list parses");
    let meeting = Player::start(FAKE_MEETING, 1_000, 60);
    let other = Player::start(OTHER_PLAYER, 2_000, 60);

    let system = WindowsSystemAudio::new(Arc::clone(&os)).unwrap();
    let snapshot = system.snapshot(Instant::now() + DEADLINE).expect("a snapshot");
    let scope = SystemScope::Apps(vec![FAKE_MEETING.to_owned()]);
    let plan = system.plan(&scope, &[], &snapshot).expect("a plan for the meeting app");
    assert_eq!(plan, TapPlan::Only(vec![meeting.pid]), "include mode targets the meeting's root");
    system.set_plan(plan);
    let device = system.device();
    let (producer, mut consumer) = ring_for(device.sample_rate, device.channels);
    system.start(&device.uid_hash, producer, Instant::now() + DEADLINE).unwrap();
    let samples = record(&mut consumer, Duration::from_secs(10));
    system.stop(&device.uid_hash, Instant::now() + DEADLINE).unwrap();
    let (meeting_pid, other_pid) = (meeting.pid, other.pid);
    meeting.stop();
    other.stop();

    let spectrum = tone::spectrum(&samples, device.sample_rate);
    let one = spectrum.band_db(1_000.0, 10.0);
    let two = spectrum.band_db(2_000.0, 10.0);
    let floor = spectrum.floor_db(100.0, 8_000.0, 10.0);
    let peak = spectrum.peak_hz(100.0, 8_000.0);
    result(
        "t4",
        &[
            ("meeting_pid", meeting_pid.to_string()),
            ("other_pid", other_pid.to_string()),
            ("peak_hz", format!("{peak:.1}")),
            ("db_1khz_minus_2khz", format!("{:.1}", one - two)),
            ("db_2khz_above_floor", format!("{:.1}", two - floor)),
        ],
    );
    assert!((peak - 1_000.0).abs() < 10.0, "the strongest tone is at {peak:.1} Hz");
    assert!(one - two > 40.0, "the 2 kHz player leaked in: only {:.1} dB below", one - two);
}

// ---------------------------------------------------------------------------
// 5. Exclude mode: an excluded app playing pauses system audio
// ---------------------------------------------------------------------------

/// Item 5. Nothing else should play sound during the test.
#[test]
#[ignore = "live: speakers (or any render device)"]
fn t5_an_excluded_app_playing_keeps_no_system_audio_and_capture_resumes_after() {
    let os = Arc::new(WinAudioOs);
    rules::loopback_availability(os.build()).expect("process loopback on this build");
    let harness = Harness::new(Arc::clone(&os));
    harness.system.set_scope(SystemScope::Global);
    harness.system.set_excluded(vec![OTHER_PLAYER.to_owned()]);
    let dropped = || harness.pipeline.gate().metrics().snapshot().audio_dropped_excluded_app_active;

    // A tone that is not excluded plays throughout.
    let audible = Player::start(FAKE_MEETING, 1_000, 120);
    let excluded = Player::start(OTHER_PLAYER, 2_000, 120);
    harness.system.set_enabled(true);
    let dropped_before = dropped();
    let phase_a = now_ms();
    let mut paused_at = None;
    run_for(&harness, Duration::from_secs(20), || {
        if paused_at.is_none()
            && harness.system.health().reason == Some(SystemReason::ExcludedAppActive)
        {
            paused_at = Some(now_ms());
        }
    });
    let phase_a_end = now_ms();
    let paused_at = paused_at.expect("system audio never paused for the excluded app");
    let kept_during = harness.chunks_between(Some(DeviceKind::System), paused_at, phase_a_end);
    let dropped_during = dropped() - dropped_before;

    // The excluded app stops.
    excluded.stop();
    let stopped_at = Instant::now();
    let mut resumed_after = None;
    run_for(&harness, Duration::from_secs(40), || {
        if resumed_after.is_none() && harness.system.health().state == HealthState::Running {
            resumed_after = Some(stopped_at.elapsed());
        }
    });
    harness.system.set_enabled(false);
    harness.step();
    audible.stop();
    let kept_after = harness.chunks_between(Some(DeviceKind::System), phase_a_end, now_ms());
    result(
        "t5",
        &[
            ("pause_after_ms", (paused_at - phase_a).to_string()),
            ("system_chunks_kept_while_excluded", kept_during.to_string()),
            ("gate_dropped_excluded_ms", dropped_during.to_string()),
            ("resume_after_ms", ms(resumed_after)),
            ("system_chunks_kept_after", kept_after.to_string()),
        ],
    );
    assert_eq!(kept_during, 0, "system audio was kept while the excluded app played");
    assert!(dropped_during > 0, "the gate counter did not count the pause");
    assert!(resumed_after.is_some(), "capture did not resume after the excluded app stopped");
    assert!(kept_after > 0, "nothing was kept after the resume");
}

// ---------------------------------------------------------------------------
// 6. Microphone privacy turned off while recording
// ---------------------------------------------------------------------------

/// Item 6. When prompted, turn off Settings > Privacy & security >
/// Microphone > "Let desktop apps access your microphone"; when prompted
/// again, turn it back on. "Screen capture continues" is checked through
/// the daemon (run sheet D2): this crate does not capture the screen.
#[test]
#[ignore = "live: toggle microphone privacy while it runs"]
fn t6_privacy_off_while_recording_faults_as_permission_denied_within_10_s() {
    let os = Arc::new(WinAudioOs);
    let harness = Harness::new(Arc::clone(&os));
    harness.mic.set_enabled(true);
    for _ in 0..8 {
        harness.step();
    }
    assert_eq!(harness.mic.health().state, HealthState::Running);

    say("Turn OFF \"Let desktop apps access your microphone\" now.");
    let prompted = Instant::now();
    let mut off_seen = None;
    let mut faulted_after = None;
    while prompted.elapsed() < Duration::from_secs(180) {
        harness.step();
        if off_seen.is_none() && os.mic_privacy() == MicPrivacy::Denied {
            off_seen = Some(Instant::now());
        }
        let health = harness.mic.health();
        if let Some(off) = off_seen {
            if health.state == HealthState::Faulted
                && health.reason == Some(MicReason::PermissionDenied)
            {
                faulted_after = Some(off.elapsed());
                break;
            }
            if off.elapsed() > Duration::from_secs(15) {
                break;
            }
        }
    }
    let released = own_capture_sessions(os.as_ref()) == 0;
    say("Turn microphone access back ON now.");
    let mut back_on = false;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(180) {
        harness.step();
        if os.mic_privacy() == MicPrivacy::Allowed {
            back_on = true;
            break;
        }
    }
    let held = harness.mic.health().reason == Some(MicReason::PermissionDenied);
    harness.mic.resume();
    for _ in 0..8 {
        harness.step();
    }
    let resumed = harness.mic.health().state == HealthState::Running;
    result(
        "t6",
        &[
            ("off_detected", off_seen.is_some().to_string()),
            ("faulted_after_ms", ms(faulted_after)),
            ("device_released", released.to_string()),
            ("fault_held_until_resume", held.to_string()),
            ("running_after_resume", resumed.to_string()),
        ],
    );
    assert!(off_seen.is_some(), "the privacy switch was never read as off");
    let faulted = faulted_after.expect("no Faulted(PermissionDenied) within 15 s");
    assert!(faulted <= Duration::from_secs(10), "Faulted(PermissionDenied) took {faulted:?}");
    assert!(released, "the microphone stayed open after the fault");
    assert!(back_on && resumed, "the microphone did not run again after access was restored");
}

// ---------------------------------------------------------------------------
// 7. Win+L: devices released within 2 s, nothing kept while locked
// ---------------------------------------------------------------------------

/// Item 7. When prompted, press Win+L, wait about 20 s, and unlock.
///
/// The taskbar indicator cannot be seen from the lock screen, so the test
/// measures what drives it: our active capture session (the audio-session
/// list) and the consent store's "in use" mark. The run sheet also has a
/// visual check of the indicator around the lock.
#[test]
#[ignore = "live: lock and unlock the PC while it runs"]
fn t7_locking_releases_the_microphone_within_2_s_and_keeps_nothing() {
    let os = Arc::new(WinAudioOs);
    let image = own_image();
    let harness = Harness::new(Arc::clone(&os));
    let session = aftersight_platform::session_state();
    let _music = Player::start(OTHER_PLAYER, 440, 300);
    harness.mic.set_enabled(true);
    harness.system.set_enabled(rules::loopback_availability(os.build()).is_ok());
    for _ in 0..8 {
        harness.step();
    }
    assert!(own_capture_sessions(os.as_ref()) > 0, "the microphone is not recording");
    say("Press Win+L now. Wait about 20 s on the lock screen, then unlock.");
    let mut locked_at: Option<(Instant, i64)> = None;
    let mut unlocked_ms: Option<i64> = None;
    let (mut session_gone, mut consent_off) = (None, None);
    let started = Instant::now();
    let mut last_cut = Instant::now();
    while started.elapsed() < Duration::from_secs(300) && unlocked_ms.is_none() {
        let locked = session.is_locked() || session.is_fast_user_switched_away();
        if locked && locked_at.is_none() {
            locked_at = Some((Instant::now(), now_ms()));
        }
        if let Some((at, _)) = locked_at {
            if session_gone.is_none() && own_capture_sessions(os.as_ref()) == 0 {
                session_gone = Some(at.elapsed());
            }
            if consent_off.is_none() && !os.consent_in_use().contains(&image) {
                consent_off = Some(at.elapsed());
            }
            if !locked {
                unlocked_ms = Some(now_ms());
            }
        }
        harness.step();
        if last_cut.elapsed() >= Duration::from_secs(5) {
            harness.cut();
            last_cut = Instant::now();
        }
    }
    run_for(&harness, Duration::from_secs(3), || {});
    let recording_again = own_capture_sessions(os.as_ref()) > 0;
    let (_, lock_ms) = locked_at.expect("the session never locked");
    let unlock_ms = unlocked_ms.expect("the session never unlocked");
    let kept = harness.chunks_between(None, lock_ms, unlock_ms);
    result(
        "t7",
        &[
            ("locked_s", format!("{:.1}", (unlock_ms - lock_ms) as f64 / 1_000.0)),
            ("capture_session_gone_ms", ms(session_gone)),
            ("consent_store_off_ms", ms(consent_off)),
            ("chunks_kept_while_locked", kept.to_string()),
            ("recording_after_unlock", recording_again.to_string()),
        ],
    );
    let gone = session_gone.expect("our capture session never ended while locked");
    assert!(gone <= Duration::from_secs(2), "the microphone was released only after {gone:?}");
    assert_eq!(kept, 0, "audio was kept while the session was locked");
    assert!(recording_again, "recording did not resume after unlock");
}

// ---------------------------------------------------------------------------
// 8. A real Teams or Zoom call
// ---------------------------------------------------------------------------

/// Item 8. When `JOIN NOW` prints, join a Teams or Zoom call with the
/// microphone on; stay until `LEAVE NOW` prints (3 minutes after
/// detection), then leave the call. The times include your reaction time.
#[test]
#[ignore = "live: a real Teams or Zoom call"]
fn t8_a_real_call_is_detected_within_15_s_and_ends_within_90_s() {
    let apps = MeetingApps::builtin();
    let platform = WindowsMeetingPlatform::new(Arc::new(WinAudioOs), apps.clone());
    let mut source = PlatformSignals::new(platform, apps.clone(), BrowserUrls::default());
    let mut machine = MeetingStateMachine::new(apps, MeetingTimings::default());
    let poll = aftersight_audio::MEETING_POLL;

    say("JOIN NOW: join the Teams or Zoom call.");
    let join = Instant::now();
    let mut detected = None;
    let mut context = String::new();
    while join.elapsed() < Duration::from_secs(300) && detected.is_none() {
        let signals = source.poll();
        for transition in machine.observe(now_ms(), &signals) {
            if let MeetingTransition::Started { context: seen, .. } = transition {
                detected = Some(join.elapsed());
                context = format!("{seen:?}");
            }
        }
        std::thread::sleep(poll);
    }
    let detected = detected.expect("the call was not detected within 5 minutes");
    println!("detected after {detected:?}: {context}");

    let mut interruptions = 0;
    let in_call = Instant::now();
    while in_call.elapsed() < Duration::from_secs(180) {
        let signals = source.poll();
        for transition in machine.observe(now_ms(), &signals) {
            match transition {
                MeetingTransition::Paused { .. } => interruptions += 1,
                MeetingTransition::Ended { .. } => panic!("the meeting ended during the call"),
                _ => {}
            }
        }
        std::thread::sleep(poll);
    }

    say("LEAVE NOW: leave the call (closing the app is fine).");
    let leave = Instant::now();
    let mut ended = None;
    while leave.elapsed() < Duration::from_secs(300) && ended.is_none() {
        let signals = source.poll();
        for transition in machine.observe(now_ms(), &signals) {
            if matches!(transition, MeetingTransition::Ended { .. }) {
                ended = Some(leave.elapsed());
            }
        }
        std::thread::sleep(poll);
    }
    let ended = ended.expect("the meeting did not end within 5 minutes of leaving");
    result(
        "t8",
        &[
            ("detected_after_s", format!("{:.1}", detected.as_secs_f64())),
            ("paused_during_call", interruptions.to_string()),
            ("ended_after_s", format!("{:.1}", ended.as_secs_f64())),
            ("context", context.replace(' ', "")),
        ],
    );
    assert!(detected <= Duration::from_secs(15), "detection took {detected:?}");
    assert!(ended <= Duration::from_secs(90), "the end took {ended:?}");
}

// Item 9 (STT RTF per backend) is a bench, not a test:
// scripts/bench/windows-stt-rtf.ps1 runs `stt_eval` for each build.

// ---------------------------------------------------------------------------
// Extra checks kept from the P2-07 run sheet
// ---------------------------------------------------------------------------

/// With "Let desktop apps access your microphone" off before the start (run
/// with `AFTERSIGHT_EXPECT_MIC_DENIED=1`), the activation itself fails as
/// `PermissionDenied` (`E_ACCESSDENIED`, undocumented by Microsoft).
#[test]
#[ignore = "live: microphone access off before the test"]
fn x1_privacy_off_at_start_refuses_the_activation() {
    assert_eq!(std::env::var("AFTERSIGHT_EXPECT_MIC_DENIED").as_deref(), Ok("1"));
    let os = WinAudioOs;
    let endpoint = default_mic(&os);
    let (producer, _consumer) = ring_for(endpoint.sample_rate, endpoint.channels);
    let opened =
        os.open(&mic_request(&endpoint), producer, Arc::default(), Instant::now() + DEADLINE);
    let error = opened.as_ref().err().map(|e| format!("{e:?}"));
    result(
        "x1",
        &[("privacy", format!("{:?}", os.mic_privacy())), ("open_error", format!("{error:?}"))],
    );
    match opened {
        Ok(stream) => {
            os.close(stream).unwrap();
            panic!("the activation was not refused");
        }
        Err(error) => assert!(matches!(error, AudioError::PermissionDenied), "{error:?}"),
    }
}

/// The consent store's `LastUsedTimeStop == 0` pattern (undocumented) marks
/// this test binary while its microphone is open, and not after.
#[test]
#[ignore = "live: needs microphone access"]
fn x2_the_consent_store_marks_an_open_microphone() {
    let os = WinAudioOs;
    let image = own_image();
    let endpoint = default_mic(&os);
    let (producer, _consumer) = ring_for(endpoint.sample_rate, endpoint.channels);
    let stream = os
        .open(&mic_request(&endpoint), producer, Arc::default(), Instant::now() + DEADLINE)
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let during = os.consent_in_use().contains(&image);
    os.close(stream).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let after = os.consent_in_use().contains(&image);
    result("x2", &[("marked_open", during.to_string()), ("marked_after_close", after.to_string())]);
    assert!(during && !after);
}

/// This PC's audio facts, for the results table.
#[test]
#[ignore = "live: prints this PC's audio facts"]
fn x3_print_the_audio_facts() {
    let os = WinAudioOs;
    let build = os.build();
    result(
        "x3",
        &[
            ("build", build.to_string()),
            ("process_loopback", rules::loopback_availability(build).is_ok().to_string()),
            ("privacy", format!("{:?}", os.mic_privacy())),
            ("capture_endpoints", os.endpoints().map_or(0, |list| list.len()).to_string()),
            (
                "default_render",
                format!("{:?}", os.default_render().map(|e| e.name)).replace(' ', "_"),
            ),
        ],
    );
    for endpoint in os.endpoints().unwrap() {
        println!(
            "capture endpoint {:?} {} Hz {} ch",
            endpoint.name, endpoint.sample_rate, endpoint.channels
        );
    }
}
