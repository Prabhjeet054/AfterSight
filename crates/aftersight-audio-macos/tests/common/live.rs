//! Capturing from a real process tap for the `#[ignore]` tests. Starting a
//! tap shows the system-audio prompt the first time.

use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::{ring_for, AudioError, AudioSource, Resampler16k};
use aftersight_audio_macos::{
    plan, system_audio_device, MacSystemAudio, SystemPlatform, SystemScope, SystemSnapshot,
    TapPlan, Wake,
};

pub fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(2)
}

pub struct Capture {
    /// 16 kHz mono, first 2 s dropped (tap start, players starting).
    pub mono16: Vec<f32>,
    pub plan: TapPlan,
    /// The snapshot the plan was made from.
    pub snapshot: SystemSnapshot,
    /// Tap blocks with a non-zero sample, all zero.
    pub blocks: (u64, u64),
    pub overruns: u64,
}

/// Opens a global tap excluding `excluded` (and us), captures `seconds`.
pub fn capture(excluded: &[String], seconds: u64) -> Capture {
    let audio = MacSystemAudio::new(Arc::new(Wake::default())).unwrap();
    assert_eq!(audio.availability(), Ok(()), "process taps need macOS 14.2+");
    let device = system_audio_device();
    // The tap's rate is known only once a tap exists: a first open at the
    // output's nominal rate may fail with Format and record the real one.
    let (snapshot, plan, mut consumer) = (0..2)
        .find_map(|_| {
            let snapshot = audio.snapshot(deadline()).expect("snapshot");
            let plan = plan(&SystemScope::Global, excluded, &snapshot).expect("global plan");
            audio.set_plan(plan.clone());
            let rate =
                snapshot.tap_rate.unwrap_or(snapshot.output.expect("an output device").sample_rate);
            let (producer, consumer) = ring_for(rate, 1);
            match audio.start(&device, producer, deadline()) {
                Ok(()) => Some((snapshot, plan, consumer)),
                Err(AudioError::Format(_)) => None,
                Err(error) => panic!("tap did not start: {error:?}"),
            }
        })
        .expect("tap format settled");
    let capacity = consumer.capacity();
    let mut resampler = Resampler16k::new(consumer.sample_rate(), 1, capacity).unwrap();
    let (mut raw, mut mono16) = (Vec::with_capacity(capacity), Vec::new());
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(50));
        raw.clear();
        consumer.drain(&mut raw);
        resampler.process(&raw, &mut mono16).unwrap();
    }
    audio.stop(&device, deadline()).expect("stop");
    let blocks = audio.tap_callbacks();
    let overruns = consumer.overrun_samples();
    mono16.drain(..32_000.min(mono16.len()));
    assert!(
        blocks.0 > 0,
        "the tap delivered only silence ({} zero blocks): grant System Audio Recording to the app running \
         this test (System Settings > Privacy & Security > Screen & System Audio Recording), then rerun",
        blocks.1
    );
    Capture { mono16, plan, snapshot, blocks, overruns }
}

/// `afplay` playing `path` until dropped.
pub struct Afplay(Child);

pub fn afplay(path: &std::path::Path) -> Afplay {
    Afplay(Command::new("/usr/bin/afplay").arg(path).spawn().expect("afplay"))
}

impl Drop for Afplay {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn osascript(lines: &[&str]) -> String {
    let mut command = Command::new("/usr/bin/osascript");
    for line in lines {
        command.arg("-e").arg(line);
    }
    let out = command.output().expect("osascript");
    assert!(out.status.success(), "osascript: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Music playing `path` until dropped. The track is removed from the
/// library afterwards, and Music is quit if the test launched it. The first
/// run asks to let the terminal control Music. Every AppleScript call has a
/// 10 s timeout, so a dialog in Music cannot hang the test.
pub struct Music {
    track: String,
    launched: bool,
}

fn music_running() -> bool {
    Command::new("/usr/bin/pgrep")
        .args(["-x", "Music"])
        .output()
        .is_ok_and(|out| out.status.success())
}

pub fn music(path: &std::path::Path) -> Music {
    let launched = !music_running();
    let add = format!("set t to add (POSIX file \"{}\")", path.display());
    let track = osascript(&[
        "with timeout of 10 seconds",
        "tell application \"Music\"",
        &add,
        "play t",
        "return persistent ID of t",
        "end tell",
        "end timeout",
    ]);
    Music { track, launched }
}

impl Drop for Music {
    fn drop(&mut self) {
        let delete = format!(
            "delete (every track of library playlist 1 whose persistent ID is \"{}\")",
            self.track
        );
        let cleaned = std::panic::catch_unwind(|| {
            osascript(&[
                "with timeout of 10 seconds",
                "tell application \"Music\"",
                "stop",
                &delete,
                "end tell",
                "end timeout",
            ])
        });
        if cleaned.is_err() {
            eprintln!(
                "could not remove the test track from Music (persistent ID {}); delete \"tone-1k\" from the library by hand",
                self.track
            );
        }
        if self.launched {
            let _ = Command::new("/usr/bin/pkill").args(["-x", "Music"]).status();
        }
    }
}

/// A temp directory removed on drop.
pub struct TempDir(pub std::path::PathBuf);

pub fn temp_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("aftersight-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
