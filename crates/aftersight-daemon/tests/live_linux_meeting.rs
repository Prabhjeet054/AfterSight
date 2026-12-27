//! P2-10 testing item 7: a real Google Meet call in Firefox, on GNOME
//! Wayland (`#[ignore]`; run sheet: `docs/testing/linux-audio.md`).
//!
//! ```sh
//! AFTERSIGHT_STT_EVAL=target/stt-rtf-cpu/eval/examples/stt_eval \
//!   cargo test -p aftersight-daemon --test live_linux_meeting -- --ignored --nocapture
//! ```
//!
//! It lives in the daemon's tests because it joins two OS backends
//! (`aftersight-audio-linux` and `aftersight-capture-linux`), which only the
//! composition root may name together (`scripts/check_deps.py`).
//!
//! What the daemon does on Linux, with an in-memory store:
//! - meeting signals from PipeWire (Firefox's microphone stream on the
//!   default source) and the browser URL read over AT-SPI from the focused
//!   Firefox window, as screen capture feeds it in the daemon;
//! - the meeting state machine with the shipped timings;
//! - the microphone and the system audio of the meeting's app
//!   (`meetings_only`) through the real pipeline.
//!
//! When `JOIN NOW` prints, join a Meet call in Firefox with the microphone
//! on and talk; stay until `LEAVE NOW` (3 minutes after detection), then
//! leave. Detection must take at most 15 s and the end at most 90 s (both
//! include your reaction time). The call's audio is then written as 16 kHz
//! WAV clips and transcribed with `stt_eval` (`AFTERSIGHT_STT_EVAL`, model
//! `whisper-small` from `evals/stt/fetch_models.py`): some clip must have
//! text. Accessibility must be on (`toolkit-accessibility`), and Firefox's
//! tab with the call focused when the call starts.
#![cfg(target_os = "linux")]
#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::too_many_lines)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aftersight_audio::engine::mic::{MicConfig, MicParts, MicPlatform, MicSupervisor, Wake};
use aftersight_audio::engine::signals::{BrowserUrls, PlatformSignals};
use aftersight_audio::engine::system::{
    SplitSource, SystemConfig, SystemParts, SystemScope, SystemSupervisor,
};
use aftersight_audio::mock::{CannedStt, EnergyVad, MockAudioStore, MockSystemState};
use aftersight_audio::{
    AudioChunk16k, AudioGate, AudioParts, AudioPipeline, DeviceKind, MeetingApps,
    MeetingSignalSource, MeetingStateMachine, MeetingTimings, MeetingTransition, PipelineConfig,
    VadFactory, MEETING_POLL,
};
use aftersight_audio_linux::sys::PipeWireOs;
use aftersight_audio_linux::{LinuxMeetingPlatform, LinuxMicrophone, LinuxSystemAudio};
use aftersight_capture::TextSource;
use aftersight_capture_linux::adapters::LinuxText;
use aftersight_capture_linux::sys::atspi::{AtspiHub, AtspiReader};
use aftersight_core::SystemClock;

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

/// One 16 kHz mono 16-bit WAV.
fn write_wav(path: &Path, samples: &[f32]) {
    let data_len = (samples.len() * 2) as u32;
    let mut bytes = Vec::with_capacity(44 + samples.len() * 2);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&16_000_u32.to_le_bytes());
    bytes.extend_from_slice(&32_000_u32.to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::File::create(path).and_then(|mut file| file.write_all(&bytes)).expect("wav");
}

/// Transcribes `chunks` with `stt_eval`; the clips' texts.
fn transcribe(chunks: &[AudioChunk16k]) -> Vec<String> {
    let eval = std::env::var_os("AFTERSIGHT_STT_EVAL").map(PathBuf::from).expect(
        "set AFTERSIGHT_STT_EVAL to a built stt_eval (scripts/bench/linux-stt-rtf.sh builds it)",
    );
    let dir = std::env::temp_dir().join(format!("aftersight-meet-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("clip dir");
    let mut clips = Vec::new();
    for (n, chunk) in chunks.iter().enumerate() {
        // stt_eval takes clips of at most 30 s, like pipeline chunks.
        for (part, piece) in chunk.samples.chunks(16_000 * 30).enumerate() {
            let path = dir.join(format!("chunk-{n:03}-{part}.wav"));
            write_wav(&path, piece);
            clips.push(path);
        }
    }
    assert!(!clips.is_empty(), "no audio was kept during the call");
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new(&eval)
        .current_dir(&repo)
        .args(["--model", "whisper-small"])
        .args(&clips)
        .output()
        .expect("run stt_eval");
    assert!(
        output.status.success(),
        "stt_eval failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("stt_eval json");
    let _ = std::fs::remove_dir_all(&dir);
    report["clips"]
        .as_object()
        .map(|clips| {
            clips.values().filter_map(|clip| clip["hyp"].as_str().map(str::to_owned)).collect()
        })
        .unwrap_or_default()
}

/// Item 7.
#[test]
#[ignore = "live: a real Google Meet call in Firefox"]
fn t7_a_real_meet_call_is_detected_within_15_s_transcribed_and_ends_within_90_s() {
    let os = PipeWireOs::start().expect("PipeWire");
    let apps = MeetingApps::builtin();
    let urls = BrowserUrls::default();
    let mut source = PlatformSignals::new(
        LinuxMeetingPlatform::new(Arc::clone(&os)),
        apps.clone(),
        urls.clone(),
    );
    let mut machine = MeetingStateMachine::new(apps.clone(), MeetingTimings::default());
    let (hub, _events) = AtspiHub::start();
    let text = LinuxText::start(move || AtspiReader::new(hub, false));

    // The pipeline: microphone always on; system audio for the meeting's
    // app once detected (meetings_only), as the daemon runs it.
    let microphone = Arc::new(LinuxMicrophone::new(Arc::clone(&os)).expect("mic"));
    let capture = Arc::new(LinuxSystemAudio::new(Arc::clone(&os)).expect("system"));
    let state = Arc::new(MockSystemState::default());
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let store = Arc::new(MockAudioStore::default());
    let pipeline = AudioPipeline::new(AudioParts {
        source: Arc::new(SplitSource { mic: microphone.clone(), system: capture.clone() }),
        vad,
        stt: Arc::new(CannedStt::new(&["live"])),
        diarizer: None,
        gate: AudioGate::always(state.clone()),
        store: Arc::clone(&store) as Arc<dyn aftersight_audio::AudioStore>,
        clock: Arc::new(SystemClock),
        config: PipelineConfig::default(),
    });
    let (mic_wake, system_wake) = (Arc::new(Wake::default()), Arc::new(Wake::default()));
    os.set_wakes(Some(Arc::clone(&mic_wake)), Some(Arc::clone(&system_wake)));
    let mic = MicSupervisor::new(MicParts {
        pipeline: pipeline.clone(),
        platform: microphone as Arc<dyn MicPlatform>,
        system: state.clone(),
        clock: Arc::new(SystemClock),
        wake: mic_wake,
        config: MicConfig::default(),
    });
    let system = SystemSupervisor::new(SystemParts {
        pipeline: pipeline.clone(),
        platform: capture,
        system: state,
        clock: Arc::new(SystemClock),
        wake: system_wake,
        config: SystemConfig::default(),
    });
    mic.set_enabled(true);

    // One loop step: signals and URL every poll, audio in between.
    let mut last_url_read = Instant::now() - Duration::from_secs(10);
    let mut step = |source: &mut PlatformSignals<_>, machine: &mut MeetingStateMachine| {
        if last_url_read.elapsed() >= Duration::from_secs(2) {
            last_url_read = Instant::now();
            if let Ok(read) = text.focused_text(Instant::now() + Duration::from_secs(1)) {
                if let Some(url) = read.url.as_deref() {
                    urls.note(&apps, &read.bundle_id, url, Instant::now());
                }
            }
        }
        let transitions = machine.observe(now_ms(), &source.poll());
        let until = Instant::now() + MEETING_POLL;
        while Instant::now() < until {
            mic.tick();
            system.tick();
            pipeline.pump();
            pipeline.persist_ready();
            std::thread::sleep(Duration::from_millis(125));
        }
        transitions
    };

    say("JOIN NOW: join the Google Meet call in Firefox, microphone on, and talk.");
    let join = Instant::now();
    let mut detected = None;
    let mut meeting_app = None;
    while join.elapsed() < Duration::from_secs(300) && detected.is_none() {
        for transition in step(&mut source, &mut machine) {
            if let MeetingTransition::Started { context, .. } = transition {
                detected = Some(join.elapsed());
                println!(
                    "detected after {:?}: {:?} {:?}",
                    join.elapsed(),
                    context.app,
                    context.reason
                );
                meeting_app.clone_from(&context.app);
            }
        }
    }
    let detected = detected.expect("the call was not detected within 5 minutes");
    if let Some(app) = &meeting_app {
        system.set_scope(SystemScope::Apps(vec![app.clone()]));
    }
    system.set_enabled(true);

    let (mut pauses, mut last_cut) = (0, Instant::now());
    let in_call = Instant::now();
    while in_call.elapsed() < Duration::from_secs(180) {
        for transition in step(&mut source, &mut machine) {
            match transition {
                MeetingTransition::Paused { .. } => pauses += 1,
                MeetingTransition::Ended { .. } => panic!("the meeting ended during the call"),
                _ => {}
            }
        }
        if last_cut.elapsed() >= Duration::from_secs(10) {
            pipeline.cut();
            pipeline.persist_ready();
            last_cut = Instant::now();
        }
    }
    pipeline.cut();
    pipeline.persist_ready();
    let call_chunks: Vec<AudioChunk16k> =
        store.chunks().into_iter().map(|(_, chunk)| chunk).collect();

    say("LEAVE NOW: leave the call (closing the tab is fine).");
    let leave = Instant::now();
    let mut ended = None;
    while leave.elapsed() < Duration::from_secs(300) && ended.is_none() {
        for transition in step(&mut source, &mut machine) {
            if matches!(transition, MeetingTransition::Ended { .. }) {
                ended = Some(leave.elapsed());
            }
        }
    }
    system.set_enabled(false);
    mic.set_enabled(false);
    mic.tick();
    system.tick();
    let ended = ended.expect("the meeting did not end within 5 minutes of leaving");

    let seconds = |kind| {
        call_chunks
            .iter()
            .filter(|chunk| chunk.kind == kind)
            .map(|c| c.samples.len())
            .sum::<usize>() as f64
            / 16_000.0
    };
    let (mic_s, system_s) = (seconds(DeviceKind::Mic), seconds(DeviceKind::System));
    let texts = transcribe(&call_chunks);
    let words: usize = texts.iter().map(|text| text.split_whitespace().count()).sum();
    result(
        "t7",
        &[
            ("detected_after_s", format!("{:.1}", detected.as_secs_f64())),
            ("meeting_app", meeting_app.clone().unwrap_or_default()),
            ("paused_during_call", pauses.to_string()),
            ("ended_after_s", format!("{:.1}", ended.as_secs_f64())),
            ("mic_audio_s", format!("{mic_s:.1}")),
            ("system_audio_s", format!("{system_s:.1}")),
            ("clips", texts.len().to_string()),
            ("transcript_words", words.to_string()),
        ],
    );
    assert!(detected <= Duration::from_secs(15), "detection took {detected:?}");
    assert!(words > 0, "the call's audio has no transcript");
    assert!(ended <= Duration::from_secs(90), "the end took {ended:?}");
}
