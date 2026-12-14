//! Prompt 11: meeting signals, the state machine on a test clock, the
//! controller's effects, and `meetings_only` end to end on the real store.

#![allow(clippy::cast_possible_truncation)] // RATE (16 kHz) fits every integer type used.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aftersight_config::AudioMode;
use aftersight_core::{AudioDropReason, Clock, MeetingId, Metrics, TestClock, TokenId};
use aftersight_db::{ConsentKind, DbError, MeetingReason, MeetingStart};

use crate::meeting::{
    classify, BrowserUrl, MeetingApps, MeetingPhase, MeetingSignals, MeetingStateMachine,
    MeetingTimings, MeetingTransition, WindowSignal,
};
use crate::meeting_ctl::{MeetingConfig, MeetingController};
use crate::mock::{CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState};
use crate::storage_tests::{script, Env, RATE, START_TS};
use crate::traits::{MeetingCapture, MeetingStore};
use crate::{
    AudioError, AudioEvent, AudioGate, AudioParts, AudioPipeline, DeviceKind, GatePolicy,
    PipelineConfig, VadFactory,
};

const ZOOM: &str = "us.zoom.xos";
const SAFARI: &str = "com.apple.Safari";

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn window(bundle: &str, title: &str) -> WindowSignal {
    WindowSignal { bundle: bundle.to_owned(), title: title.to_owned() }
}

/// Zoom in a call: running, in front, using the microphone.
fn zoom_call() -> MeetingSignals {
    MeetingSignals {
        frontmost: Some(ZOOM.to_owned()),
        running: strings(&[ZOOM, SAFARI]),
        mic_in_use_by_others: true,
        mic_users: strings(&[ZOOM]),
        windows: vec![window(ZOOM, "Zoom Meeting")],
        browser_urls: Vec::new(),
    }
}

/// Zoom open, nobody using the microphone (screen share, or before a call).
fn zoom_idle() -> MeetingSignals {
    MeetingSignals { mic_in_use_by_others: false, mic_users: Vec::new(), ..zoom_call() }
}

// ------------------------------------------------------------- signals --

#[test]
fn builtin_list_parses() {
    let text = include_str!("../data/meeting_apps.txt");
    let apps = MeetingApps::parse(text).expect("the compiled-in list parses");
    assert_eq!(apps, MeetingApps::builtin());
    assert_ne!(apps, MeetingApps::empty());
    for bad in ["app", "app bad!bundle", "browser x mic=", "host", "host /x", "nonsense x"] {
        assert!(MeetingApps::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn meeting_sites_match_by_scrubbed_host_and_path() {
    let apps = MeetingApps::builtin();
    let on = |url: &str| {
        let signals = MeetingSignals {
            running: strings(&[SAFARI]),
            mic_in_use_by_others: true,
            mic_users: strings(&["com.apple.WebKit.GPU"]),
            browser_urls: vec![BrowserUrl { bundle: SAFARI.to_owned(), url: url.to_owned() }],
            ..MeetingSignals::default()
        };
        classify(&apps, &signals).map(|context| context.reason)
    };
    let browser = Some(MeetingReason::Browser);
    assert_eq!(on("https://meet.google.com/abc-defg-hij"), browser);
    assert_eq!(on("https://MEET.google.com:443/abc"), browser);
    assert_eq!(on("https://teams.microsoft.com/v2/"), browser);
    assert_eq!(on("https://acme.zoom.us/wc/123456/join"), browser);
    assert_eq!(on("https://zoom.us/wc"), browser);
    assert_eq!(on("https://whereby.com/room"), browser);
    assert_eq!(on("https://acme.zoom.us/pricing"), None, "zoom.us outside /wc");
    assert_eq!(on("https://zoom.us/wcx"), None);
    assert_eq!(on("https://meet.google.com.evil.example/abc"), None);
    assert_eq!(on("https://notmeet.google.com/abc"), None);
    assert_eq!(on("https://user@evil.example/meet.google.com"), None);
    assert_eq!(on("https://www.youtube.com/watch?v=x"), None);
    assert_eq!(on("file:///meet.google.com"), None);
}

#[test]
fn classify_needs_the_microphone_and_the_right_app_using_it() {
    let apps = MeetingApps::builtin();
    let context = classify(&apps, &zoom_call()).expect("zoom call");
    assert_eq!(context.app.as_deref(), Some(ZOOM));
    assert_eq!(context.reason, MeetingReason::App);
    assert_eq!(context.title.as_deref(), Some("Zoom Meeting"));

    // Screen share only, or Zoom open with the mic off: no meeting.
    assert_eq!(classify(&apps, &zoom_idle()), None);
    // The mic is used, but by a dictation app, not Zoom.
    let dictation = MeetingSignals { mic_users: strings(&["com.apple.VoiceMemos"]), ..zoom_call() };
    assert_eq!(classify(&apps, &dictation), None);
    // The OS cannot say who uses the mic: a running meeting app counts.
    let unknown = MeetingSignals { mic_users: Vec::new(), ..zoom_call() };
    assert_eq!(classify(&apps, &unknown).and_then(|context| context.app), Some(ZOOM.to_owned()));
    // A Zoom helper process holding the mic counts as Zoom.
    let helper = MeetingSignals { mic_users: strings(&["us.zoom.CptHost"]), ..zoom_call() };
    assert!(classify(&apps, &helper).is_some());

    // Slack is open all day: only when it is the one on the microphone.
    let slack = "com.tinyspeck.slackmacgap";
    let slack_open = MeetingSignals {
        running: strings(&[slack]),
        mic_in_use_by_others: true,
        ..MeetingSignals::default()
    };
    assert_eq!(classify(&apps, &slack_open), None, "strict app, mic user unknown");
    let huddle = MeetingSignals { mic_users: strings(&[slack]), ..slack_open.clone() };
    assert_eq!(classify(&apps, &huddle).and_then(|context| context.app), Some(slack.to_owned()));

    // YouTube in Safari with the mic unused: nothing.
    let youtube = MeetingSignals {
        frontmost: Some(SAFARI.to_owned()),
        running: strings(&[SAFARI]),
        mic_in_use_by_others: false,
        windows: vec![window(SAFARI, "Funny cats - YouTube")],
        browser_urls: vec![BrowserUrl {
            bundle: SAFARI.to_owned(),
            url: "https://www.youtube.com/watch?v=x".to_owned(),
        }],
        ..MeetingSignals::default()
    };
    assert_eq!(classify(&apps, &youtube), None);
    // ...even with another app on the mic.
    let other_mic = MeetingSignals {
        mic_in_use_by_others: true,
        mic_users: strings(&["com.apple.VoiceMemos"]),
        ..youtube
    };
    assert_eq!(classify(&apps, &other_mic), None);

    // A window title names a meeting in an app not on the list.
    let titled = MeetingSignals {
        running: strings(&["com.example.Chat"]),
        mic_in_use_by_others: true,
        mic_users: strings(&["com.example.Chat"]),
        windows: vec![window("com.example.Chat", "Meeting with Dana")],
        ..MeetingSignals::default()
    };
    let context = classify(&apps, &titled).expect("titled");
    assert_eq!(context.reason, MeetingReason::Title);
}

#[test]
fn the_frontmost_meeting_wins() {
    let apps = MeetingApps::builtin();
    let teams = "com.microsoft.teams2";
    let both = MeetingSignals {
        frontmost: Some(teams.to_owned()),
        running: strings(&[ZOOM, teams]),
        mic_in_use_by_others: true,
        mic_users: Vec::new(),
        ..MeetingSignals::default()
    };
    assert_eq!(classify(&apps, &both).and_then(|context| context.app), Some(teams.to_owned()));
}

#[test]
fn debug_output_has_no_titles_or_urls() {
    let mut signals = zoom_call();
    signals.windows = vec![window(ZOOM, "Meeting with secret-project-x")];
    signals.browser_urls =
        vec![BrowserUrl { bundle: SAFARI.to_owned(), url: "https://x.example/secret".to_owned() }];
    let context = classify(&MeetingApps::builtin(), &signals).expect("call");
    let printed = format!("{signals:?} {context:?}");
    assert!(!printed.contains("secret"), "{printed}");
}

// ------------------------------------------------------- state machine --

/// Polls once a second from `0` to `end_s`, with `at(second)` giving the
/// signals. Returns `(start_s, end_s)` of each meeting.
fn meetings(at: impl Fn(i64) -> MeetingSignals, end_s: i64) -> Vec<(i64, i64)> {
    let mut machine = MeetingStateMachine::new(MeetingApps::builtin(), MeetingTimings::default());
    let mut started = None;
    let mut out = Vec::new();
    for second in 0..=end_s {
        for transition in machine.observe(second * 1_000, &at(second)) {
            match transition {
                MeetingTransition::Started { started_at, .. } => started = Some(started_at),
                MeetingTransition::Ended { ended_at, .. } => {
                    out.push((started.take().expect("started") / 1_000, ended_at / 1_000));
                }
                MeetingTransition::Paused { .. } | MeetingTransition::Resumed { .. } => {}
            }
        }
    }
    out
}

fn call_between(spans: &'static [(i64, i64)]) -> impl Fn(i64) -> MeetingSignals {
    move |second| {
        if spans.iter().any(|&(from, to)| (from..to).contains(&second)) {
            zoom_call()
        } else {
            zoom_idle()
        }
    }
}

#[test]
fn a_call_starts_after_five_seconds_and_ends_when_its_signals_stop() {
    assert_eq!(meetings(call_between(&[(30, 330)]), 500), [(30, 330)]);
    // Seen at five polls (30 s to 34 s) is not a meeting; at six it is.
    assert_eq!(meetings(call_between(&[(30, 35)]), 200), []);
    assert_eq!(meetings(call_between(&[(30, 36)]), 200), [(30, 36)]);
}

#[test]
fn a_mic_glitch_or_a_gap_under_the_grace_period_stays_one_meeting() {
    // A 3 s glitch, and a 10 s gap between back-to-back calls in one app.
    assert_eq!(meetings(call_between(&[(10, 100), (103, 200)]), 400), [(10, 200)]);
    assert_eq!(meetings(call_between(&[(10, 100), (110, 200)]), 400), [(10, 200)]);
    // 59 s released: still one. 61 s released: two meetings.
    assert_eq!(meetings(call_between(&[(10, 100), (159, 200)]), 400), [(10, 200)]);
    assert_eq!(meetings(call_between(&[(10, 100), (161, 200)]), 400), [(10, 100), (161, 200)]);
}

#[test]
fn a_different_app_after_a_gap_is_a_new_meeting() {
    let teams = "com.microsoft.teams2";
    let at = |second: i64| match second {
        10..100 => zoom_call(),
        110..200 => MeetingSignals {
            frontmost: Some(teams.to_owned()),
            running: strings(&[teams]),
            mic_in_use_by_others: true,
            mic_users: strings(&[teams]),
            ..MeetingSignals::default()
        },
        _ => MeetingSignals::default(),
    };
    assert_eq!(meetings(at, 400), [(10, 100), (110, 200)]);
}

#[test]
fn manual_start_and_stop_win_over_the_signals() {
    let apps = MeetingApps::builtin();
    let mut machine = MeetingStateMachine::new(apps, MeetingTimings::default());
    let quiet = MeetingSignals::default();
    // Manual start with no signals: active at once, and signals cannot end it.
    let started = machine.manual_start(1_000, None);
    assert!(matches!(
        started.as_slice(),
        [MeetingTransition::Started { started_at: 1_000, manual: true, .. }]
    ));
    for second in 2..400 {
        assert_eq!(machine.observe(second * 1_000, &quiet), []);
    }
    assert_eq!(machine.phase(), MeetingPhase::Active);
    assert_eq!(
        machine.manual_stop(400_000),
        [MeetingTransition::Ended { ended_at: 400_000, manual: true }]
    );

    // Manual stop during a detected call: it is not detected again while
    // the call goes on, only after its signals are gone for the grace period.
    let mut machine = MeetingStateMachine::new(MeetingApps::builtin(), MeetingTimings::default());
    for second in 0..=10 {
        machine.observe(second * 1_000, &zoom_call());
    }
    assert_eq!(machine.phase(), MeetingPhase::Active);
    assert_eq!(
        machine.manual_stop(10_500),
        [MeetingTransition::Ended { ended_at: 10_500, manual: true }]
    );
    for second in 11..300 {
        assert_eq!(machine.observe(second * 1_000, &zoom_call()), [], "suppressed");
    }
    for second in 300..330 {
        machine.observe(second * 1_000, &quiet);
    }
    for second in 330..336 {
        machine.observe(second * 1_000, &zoom_call());
    }
    assert_eq!(machine.phase(), MeetingPhase::Idle, "30 s quiet is under the grace period");
    for second in 336..=400 {
        machine.observe(second * 1_000, &quiet);
    }
    for second in 401..407 {
        machine.observe(second * 1_000, &zoom_call());
    }
    assert_eq!(machine.phase(), MeetingPhase::Active, "the next call is detected");
}

// ------------------------------------------------------------ controller --

/// (actor, action, meeting, result) of one audit row.
type Audit = (Option<TokenId>, &'static str, Option<MeetingId>, &'static str);

#[derive(Default)]
struct FakeStore {
    ack: Mutex<Option<i64>>,
    started: Mutex<Vec<MeetingStart>>,
    ended: Mutex<Vec<(MeetingId, i64)>>,
    consent: Mutex<Vec<(MeetingId, i64)>>,
    audits: Mutex<Vec<Audit>>,
    failing: std::sync::atomic::AtomicBool,
}

impl FakeStore {
    fn fail(&self) -> Result<(), AudioError> {
        if self.failing.load(Ordering::SeqCst) {
            Err(AudioError::Store("injected"))
        } else {
            Ok(())
        }
    }
}

impl MeetingStore for FakeStore {
    fn close_open_meetings(&self) -> Result<u64, AudioError> {
        Ok(0)
    }
    fn meeting_consent(
        &self,
        jurisdiction: &str,
        min_version: u32,
    ) -> Result<Option<i64>, AudioError> {
        assert_eq!(
            (jurisdiction, min_version),
            ("US-CA", aftersight_config::MEETING_NOTICE_VERSION)
        );
        Ok(*self.ack.lock().unwrap())
    }
    fn start_meeting(&self, start: MeetingStart) -> Result<MeetingId, AudioError> {
        self.fail()?;
        let mut started = self.started.lock().unwrap();
        started.push(start);
        Ok(MeetingId::from(i64::try_from(started.len()).unwrap()))
    }
    fn end_meeting(&self, meeting: MeetingId, ended_at: i64) -> Result<(), AudioError> {
        self.ended.lock().unwrap().push((meeting, ended_at));
        Ok(())
    }
    fn set_meeting_consent(&self, meeting: MeetingId, ack: i64) -> Result<(), AudioError> {
        self.consent.lock().unwrap().push((meeting, ack));
        Ok(())
    }
    fn audit_meeting(
        &self,
        _at: i64,
        actor: Option<TokenId>,
        action: &'static str,
        meeting: Option<MeetingId>,
        result: &'static str,
    ) -> Result<(), AudioError> {
        self.audits.lock().unwrap().push((actor, action, meeting, result));
        Ok(())
    }
}

#[derive(Default)]
struct FakeCapture {
    starts: Mutex<Vec<Option<String>>>,
    stops: AtomicU64,
}

impl MeetingCapture for FakeCapture {
    fn start(&self, app: Option<&str>) {
        self.starts.lock().unwrap().push(app.map(str::to_owned));
    }
    fn stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
    }
}

struct Rig {
    controller: MeetingController,
    store: Arc<FakeStore>,
    capture: Arc<FakeCapture>,
    gate: AudioGate,
    clock: Arc<TestClock>,
    events: tokio::sync::broadcast::Receiver<AudioEvent>,
}

fn rig(mode: AudioMode) -> Rig {
    let system = Arc::new(MockSystemState::default());
    let gate =
        AudioGate::new(system.clone(), Arc::new(Metrics::new()), GatePolicy::recording(mode));
    let clock = Arc::new(TestClock::new(START_TS));
    let pipeline = AudioPipeline::new(AudioParts {
        source: Arc::new(MockAudioSource::new(Vec::new())),
        vad: Arc::new(|| Box::new(EnergyVad::default())),
        stt: Arc::new(CannedStt::new(&["unused"])),
        diarizer: None,
        gate: gate.clone(),
        store: Arc::new(MockAudioStore::default()),
        clock: clock.clone(),
        config: PipelineConfig::default(),
    });
    let events = pipeline.subscribe();
    let store = Arc::new(FakeStore::default());
    let capture = Arc::new(FakeCapture::default());
    let controller = MeetingController::new(
        MeetingConfig {
            mode,
            jurisdiction: "US-CA".to_owned(),
            timings: MeetingTimings::default(),
        },
        MeetingApps::builtin(),
        store.clone(),
        capture.clone(),
        gate.clone(),
        pipeline,
        clock.clone(),
    );
    Rig { controller, store, capture, gate, clock, events }
}

impl Rig {
    fn run(&self, seconds: i64, signals: &MeetingSignals) {
        for _ in 0..seconds {
            self.controller.observe(signals);
            self.clock.advance(1_000);
        }
    }
}

#[test]
fn without_the_notice_a_meeting_keeps_the_mic_and_not_system_audio() {
    let mut rig = rig(AudioMode::MeetingsOnly);
    assert_eq!(rig.gate.check(DeviceKind::Mic), Err(AudioDropReason::NoMeeting));
    rig.run(10, &zoom_call());
    let (phase, meeting) = rig.controller.state();
    assert_eq!(phase, MeetingPhase::Active);
    let meeting = meeting.expect("a meetings row");
    {
        let started = rig.store.started.lock().unwrap();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].started_at, START_TS, "from the first signal");
        assert_eq!(started[0].consent_ack_id, None);
        assert_eq!(started[0].app_bundle_id.as_deref(), Some(ZOOM));
    }
    assert_eq!(rig.gate.check(DeviceKind::Mic), Ok(()));
    assert_eq!(rig.gate.check(DeviceKind::System), Err(AudioDropReason::NoMeetingConsent));
    assert_eq!(*rig.capture.starts.lock().unwrap(), [Some(ZOOM.to_owned())]);
    assert_eq!(
        rig.events.try_recv().unwrap(),
        AudioEvent::MeetingStarted { meeting, notice_required: true, manual: false }
    );

    // The notice is acknowledged: the store is read again, system audio opens.
    *rig.store.ack.lock().unwrap() = Some(7);
    rig.controller.consent_changed();
    assert_eq!(rig.gate.check(DeviceKind::System), Ok(()));
    assert_eq!(*rig.store.consent.lock().unwrap(), [(meeting, 7)]);

    // The call ends: paused for the grace period (nothing kept), then ended
    // at the last signal; the devices are released.
    rig.run(1, &zoom_idle());
    assert_eq!(rig.controller.state().0, MeetingPhase::Ending);
    assert_eq!(rig.gate.check(DeviceKind::Mic), Err(AudioDropReason::NoMeeting));
    assert_eq!(rig.capture.stops.load(Ordering::SeqCst), 0, "devices stay open in the grace");
    rig.run(61, &zoom_idle());
    assert_eq!(rig.controller.state(), (MeetingPhase::Idle, None));
    assert_eq!(*rig.store.ended.lock().unwrap(), [(meeting, START_TS + 10_000)]);
    assert_eq!(rig.capture.stops.load(Ordering::SeqCst), 1);
    assert_eq!(rig.gate.check(DeviceKind::System), Err(AudioDropReason::NoMeeting));
    assert!(!rig.gate.policy().meeting_notice, "the next meeting asks again");
}

#[test]
fn with_the_notice_acknowledged_system_audio_is_kept_from_the_start() {
    let rig = rig(AudioMode::MeetingsOnly);
    *rig.store.ack.lock().unwrap() = Some(3);
    rig.run(10, &zoom_call());
    assert_eq!(rig.gate.check(DeviceKind::System), Ok(()));
    assert_eq!(rig.store.started.lock().unwrap()[0].consent_ack_id, Some(3));
}

#[test]
fn always_mode_never_opens_or_releases_devices_for_meetings() {
    let rig = rig(AudioMode::Always);
    rig.run(10, &zoom_call());
    rig.run(70, &zoom_idle());
    assert_eq!(rig.store.ended.lock().unwrap().len(), 1);
    assert!(rig.capture.starts.lock().unwrap().is_empty());
    assert_eq!(rig.capture.stops.load(Ordering::SeqCst), 0);
}

#[test]
fn manual_start_and_stop_are_audited_with_the_actor() {
    let rig = rig(AudioMode::MeetingsOnly);
    let actor = Some(TokenId::from(42));
    let meeting = rig.controller.manual_start(actor).expect("started");
    rig.run(120, &MeetingSignals::default());
    assert_eq!(
        rig.controller.state(),
        (MeetingPhase::Active, Some(meeting)),
        "signals cannot end it"
    );
    assert_eq!(rig.store.started.lock().unwrap()[0].reason, MeetingReason::Manual);
    assert_eq!(rig.controller.manual_stop(actor), Some(meeting));
    assert_eq!(rig.controller.manual_stop(None), None);
    assert_eq!(
        *rig.store.audits.lock().unwrap(),
        [
            (actor, "meeting.manual_start", Some(meeting), "ok"),
            (actor, "meeting.manual_stop", Some(meeting), "ok"),
            (None, "meeting.manual_stop", None, "no_meeting"),
        ]
    );
    assert_eq!(*rig.store.ended.lock().unwrap(), [(meeting, START_TS + 120_000)]);
}

#[test]
fn a_meeting_the_store_cannot_record_keeps_the_gate_closed() {
    let rig = rig(AudioMode::MeetingsOnly);
    rig.store.failing.store(true, Ordering::SeqCst);
    rig.run(10, &zoom_call());
    assert_eq!(rig.controller.state(), (MeetingPhase::Active, None));
    assert_eq!(rig.gate.check(DeviceKind::Mic), Err(AudioDropReason::NoMeeting));
    assert!(rig.capture.starts.lock().unwrap().is_empty());
    assert_eq!(rig.controller.stats().store_failed.load(Ordering::SeqCst), 1);
}

// ----------------------------------------------------------- end to end --

#[test]
#[allow(clippy::too_many_lines)] // One timeline, then its checks.
fn meetings_only_keeps_audio_only_inside_meetings_and_links_it() {
    let env = Env::new(GatePolicy::recording(AudioMode::MeetingsOnly));
    let store = Arc::new(env.store());
    let clock = Arc::new(TestClock::new(START_TS));
    let mic = MockAudioSource::device("meeting-mic", DeviceKind::Mic, RATE as u32, 1);
    let system = MockAudioSource::device("system", DeviceKind::System, RATE as u32, 1);
    let source = Arc::new(MockAudioSource::new(vec![mic.clone(), system.clone()]));
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source: source.clone(),
        vad,
        stt: Arc::new(CannedStt::new(&["unused"])),
        diarizer: None,
        gate: env.gate.clone(),
        store: store.clone(),
        clock: clock.clone(),
        config: PipelineConfig::default(),
    });
    let capture = Arc::new(FakeCapture::default());
    let controller = MeetingController::new(
        MeetingConfig {
            mode: AudioMode::MeetingsOnly,
            jurisdiction: "US-CA".to_owned(),
            timings: MeetingTimings::default(),
        },
        MeetingApps::builtin(),
        store.clone(),
        capture.clone(),
        env.gate.clone(),
        pipeline.clone(),
        clock.clone(),
    );
    pipeline.start_device(&mic).expect("mic");
    pipeline.start_device(&system).expect("system");
    let speech = script(&[(true, 4_000), (false, 1_000)]);
    // A call from 60 s to 180 s; the notice is acknowledged at 120 s.
    let ack_at = START_TS + 120_000;
    for tenth in 0..3_600_i64 {
        if tenth % 10 == 0 {
            let second = tenth / 10;
            if second == 120 {
                env.runtime
                    .block_on(env.db.writer().record_consent_ack(
                        ConsentKind::MeetingNotice,
                        "US-CA",
                        aftersight_config::MEETING_NOTICE_VERSION,
                        ack_at,
                    ))
                    .expect("ack");
                controller.consent_changed();
            }
            controller.observe(&if (60..180).contains(&second) {
                zoom_call()
            } else {
                zoom_idle()
            });
        }
        let offset = usize::try_from(tenth).unwrap() * RATE / 10 % speech.len();
        let block = &speech[offset..offset + RATE / 10];
        source.deliver(&mic.uid_hash, block, RATE / 100);
        source.deliver(&system.uid_hash, block, RATE / 100);
        clock.advance(100);
        pipeline.pump();
        pipeline.persist_ready();
    }
    pipeline.stop_device(&mic.uid_hash).expect("stop");
    pipeline.stop_device(&system.uid_hash).expect("stop");
    pipeline.persist_ready();

    let meetings = env.runtime.block_on(env.db.reader().meetings(0, i64::MAX)).expect("meetings");
    assert_eq!(meetings.len(), 1, "one meeting");
    let meeting = &meetings[0];
    assert_eq!(meeting.started_at, START_TS + 60_000);
    assert_eq!(meeting.ended_at, Some(START_TS + 180_000));
    assert_eq!(meeting.title.as_deref(), Some("Zoom Meeting"));
    assert!(meeting.consent_ack_id.is_some(), "recorded under the notice once acknowledged");

    // Every chunk lies inside the meeting and points at it (query by time).
    let (start, end) = (meeting.started_at, meeting.ended_at.expect("ended"));
    let id = meeting.id.as_raw();
    let rows: Vec<(String, i64, i64, Option<i64>)> = env
        .runtime
        .block_on(env.db.reader().read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT d.kind, c.start_ts, c.end_ts, c.meeting_id FROM audio_chunks c
                     JOIN audio_devices d ON d.id = c.device_id ORDER BY c.start_ts",
                )
                .map_err(|_| DbError::Operation)?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
                .map_err(|_| DbError::Operation)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
        }))
        .expect("chunks");
    let outside: Vec<_> =
        rows.iter().filter(|(_, from, to, _)| *from < start || *to > end).collect();
    assert!(outside.is_empty(), "chunks outside the meeting: {outside:?}");
    assert!(rows.iter().all(|row| row.3 == Some(id)), "every chunk links to the meeting");
    let mic_chunks = rows.iter().filter(|row| row.0 == "mic").count();
    let system_rows: Vec<_> = rows.iter().filter(|row| row.0 == "system").collect();
    assert!(mic_chunks >= 15, "mic kept from the start: {mic_chunks}");
    assert!(!system_rows.is_empty(), "system audio after the acknowledgement");
    assert!(
        system_rows.iter().all(|row| row.1 >= ack_at),
        "no system audio before the notice was acknowledged"
    );
    let dropped = env.metrics.snapshot();
    assert!(dropped.audio_dropped_no_meeting > 0 && dropped.audio_dropped_no_meeting_consent > 0);
    assert_eq!(capture.starts.lock().unwrap().len(), 1);
    assert_eq!(capture.stops.load(Ordering::SeqCst), 1);
    assert!(clock.now_ms() > end);
}

// ------------------------------------------------------------------ eval --

#[test]
fn the_meeting_eval_holds_95_percent_boundary_precision_and_recall() {
    let report = crate::meeting_eval::run(&crate::meeting_eval::scenarios_path());
    crate::meeting_eval::print(&report);
    assert_eq!(report.scenarios.len(), 20);
    let (precision, recall) = report.precision_recall();
    assert!(precision >= 0.95 && recall >= 0.95, "precision {precision}, recall {recall}");
}

/// Testing P1-11 item 5, on the real store: a manual start and stop through
/// the controller write chained audit rows with the actor and the meeting,
/// and the signals cannot end a manual meeting. (The CLI and API routes that
/// call these come in Prompts 13 and 26.)
#[test]
fn manual_overrides_land_in_the_chained_audit_log() {
    let env = Env::new(GatePolicy::recording(AudioMode::MeetingsOnly));
    let store = Arc::new(env.store());
    let writer = env.db.writer().clone();
    let token = env
        .runtime
        .block_on(writer.create_token("cli", "control", &[7; 32], START_TS))
        .expect("token");
    let clock = Arc::new(TestClock::new(START_TS));
    let pipeline = AudioPipeline::new(AudioParts {
        source: Arc::new(MockAudioSource::new(Vec::new())),
        vad: Arc::new(|| Box::new(EnergyVad::default())),
        stt: Arc::new(CannedStt::new(&["unused"])),
        diarizer: None,
        gate: env.gate.clone(),
        store: store.clone(),
        clock: clock.clone(),
        config: PipelineConfig::default(),
    });
    let capture = Arc::new(FakeCapture::default());
    let controller = MeetingController::new(
        MeetingConfig {
            mode: AudioMode::MeetingsOnly,
            jurisdiction: "US-CA".to_owned(),
            timings: MeetingTimings::default(),
        },
        MeetingApps::builtin(),
        store,
        capture.clone(),
        env.gate.clone(),
        pipeline,
        clock.clone(),
    );
    let meeting = controller.manual_start(Some(token)).expect("started");
    assert_eq!(env.gate.check(DeviceKind::Mic), Ok(()));
    for _ in 0..90 {
        controller.observe(&MeetingSignals::default());
        clock.advance(1_000);
    }
    assert_eq!(controller.state(), (MeetingPhase::Active, Some(meeting)));
    assert_eq!(controller.manual_stop(Some(token)), Some(meeting));
    assert_eq!(env.gate.check(DeviceKind::Mic), Err(AudioDropReason::NoMeeting));
    assert_eq!(capture.stops.load(Ordering::SeqCst), 1);

    let rows = env.runtime.block_on(env.db.reader().audit_log()).expect("audit");
    let target = meeting.as_raw().to_string();
    let ours: Vec<_> = rows
        .iter()
        .filter(|row| row.action.starts_with("meeting."))
        .map(|row| {
            (row.actor_token_id, row.action.as_str(), row.target.as_deref(), row.result.as_str())
        })
        .collect();
    assert_eq!(
        ours,
        [
            (Some(token), "meeting.manual_start", Some(target.as_str()), "ok"),
            (Some(token), "meeting.manual_stop", Some(target.as_str()), "ok"),
        ]
    );
    assert_eq!(
        env.runtime.block_on(writer.verify_audit_chain()).expect("verify"),
        None,
        "chain intact"
    );

    let row =
        env.runtime.block_on(env.db.reader().meetings(0, i64::MAX)).expect("meetings").remove(0);
    assert_eq!(row.reason, MeetingReason::Manual);
    assert_eq!((row.started_at, row.ended_at), (START_TS, Some(START_TS + 90_000)));
}
