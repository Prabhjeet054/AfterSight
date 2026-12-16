//! Crash counting from an unclean shutdown marker. The database is not involved.
//!
//! Each crash is recorded with the class of the code it happened in
//! ([`CrashSite`]): the panic hook writes the class of the panicking thread
//! and source location before it exits, and the next start moves it into the
//! crash log with the time. A crash that left no class (a signal in native
//! code, a kill) is [`CrashSite::Unknown`]. Classes, never paths or text.
//!
//! Two rules read the log. When the last three crashes were all in the
//! audio or ML stack, the next start turns audio off and screen capture
//! runs: the narrower remedy comes first. That is recorded
//! (`supervisor.audio-off`), and crashes that go on with audio off fall back
//! to the Phase 0 rule: three in ten minutes keep capture stopped.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;

use aftersight_core::CoreError;
use aftersight_fs::atomic_write;

/// Crashes inside this window that stop the next start.
pub const CRASH_WINDOW_MS: i64 = 10 * 60 * 1000;
/// Unclean exits inside [`CRASH_WINDOW_MS`] that hold the next process in `Stopped`.
pub const CRASH_LIMIT: usize = 3;
/// Command the health report offers after a database fault. This process does not run it.
pub const DOCTOR_COMMAND: &str = "aftersight doctor";

/// The last [`AUDIO_CRASH_LIMIT`] crashes inside the audio or ML stack, all
/// inside this window, keep audio off at the next start.
pub const AUDIO_CRASH_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// Audio and ML crashes in a row that turn audio off.
pub const AUDIO_CRASH_LIMIT: usize = 3;

const MARKER: &str = "supervisor.running";
const CRASHES: &str = "supervisor.crashes";
const SITE: &str = "supervisor.crash-site";
/// Audio is off because of the audio rule. While it is there, the screen
/// rule no longer yields to it.
const AUDIO_OFF: &str = "supervisor.audio-off";

/// Where a crash happened, by class of code. Nothing more specific is kept.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CrashSite {
    /// The audio stack: capture, chunking, VAD, speech to text, diarization,
    /// meeting detection, the Core Audio control threads.
    Audio,
    /// The ML stack: the governor's pools, embeddings, the LLM client.
    Ml,
    /// Anything else (screen capture, storage, the API).
    Other,
    /// No class was recorded (not a Rust panic).
    Unknown,
}

impl CrashSite {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Ml => "ml",
            Self::Other => "other",
            Self::Unknown => "unknown",
        }
    }

    fn parse(text: &str) -> Self {
        match text.trim() {
            "audio" => Self::Audio,
            "ml" => Self::Ml,
            "other" => Self::Other,
            _ => Self::Unknown,
        }
    }

    /// Audio or ML.
    #[must_use]
    pub const fn is_audio_or_ml(self) -> bool {
        matches!(self, Self::Audio | Self::Ml)
    }

    /// The class of a panic from its thread name and source file.
    #[must_use]
    pub fn classify(thread: Option<&str>, file: Option<&str>) -> Self {
        // Thread names from the crates that spawn them: the audio pipeline,
        // the Core Audio control threads, the device supervisors, the meeting
        // poller, and the governor's speech-to-text and diarization pools.
        const AUDIO_THREADS: [&str; 7] = [
            "aftersight-audio",
            "aftersight-mic",
            "aftersight-system-audio",
            "aftersight-tap-ctl",
            "aftersight-meetings",
            "aftersight-ml-stt",
            "aftersight-ml-diarize",
        ];
        const ML_THREADS: [&str; 2] = ["aftersight-ml-", "aftersight-governor"];
        const AUDIO_CRATES: [&str; 3] = ["aftersight-audio", "whisper", "parakeet"];
        const ML_CRATES: [&str; 5] =
            ["aftersight-embed", "aftersight-llm", "aftersight-governor", "/ort-", "/ort/"];
        let thread = thread.unwrap_or("");
        let file = file.unwrap_or("");
        if AUDIO_THREADS.iter().any(|name| thread.starts_with(name))
            || AUDIO_CRATES.iter().any(|name| file.contains(name))
        {
            Self::Audio
        } else if ML_THREADS.iter().any(|name| thread.starts_with(name))
            || ML_CRATES.iter().any(|name| file.contains(name))
        {
            Self::Ml
        } else {
            Self::Other
        }
    }
}

/// Whether audio may start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioStartGate {
    /// Audio may start when its settings, consent and permission allow.
    Run,
    /// The last three crashes were in the audio or ML stack: audio stays off
    /// until the user resumes it.
    CrashLoop,
}

/// Records the class of the crash in progress, for the next start. Called
/// by the panic hook just before it exits. Best effort.
pub fn note_crash_site(runtime_dir: &Path, site: CrashSite) {
    let _ = atomic_write(&runtime_dir.join(SITE), site.as_str().as_bytes());
}

/// Whether the crash log says audio must stay off.
///
/// # Errors
///
/// [`CoreError::io`] when the log cannot be read, or is a symlink.
pub fn audio_start_gate(runtime_dir: &Path, now_ms: i64) -> Result<AudioStartGate, CoreError> {
    let crashes = read_crashes(&runtime_dir.join(CRASHES))?;
    let off = runtime_dir.join(AUDIO_OFF);
    if audio_loop(&crashes, now_ms) {
        // From now on, more crashes are not audio's: the screen rule applies.
        atomic_write(&off, b"1")?;
        Ok(AudioStartGate::CrashLoop)
    } else {
        remove_if_present(&off)?;
        Ok(AudioStartGate::Run)
    }
}

/// The last [`AUDIO_CRASH_LIMIT`] crashes were in the audio or ML stack,
/// inside [`AUDIO_CRASH_WINDOW_MS`].
fn audio_loop(crashes: &[(i64, CrashSite)], now_ms: i64) -> bool {
    let last: Vec<&(i64, CrashSite)> = crashes.iter().rev().take(AUDIO_CRASH_LIMIT).collect();
    last.len() == AUDIO_CRASH_LIMIT
        && last.iter().all(|(ts, site)| {
            site.is_audio_or_ml() && now_ms.saturating_sub(*ts) <= AUDIO_CRASH_WINDOW_MS
        })
}

/// Forgets the audio and ML crashes, after the user resumed audio. Other
/// crashes stay counted.
///
/// # Errors
///
/// [`CoreError::io`] when the log cannot be read or written.
pub fn forget_audio_crashes(runtime_dir: &Path) -> Result<(), CoreError> {
    let path = runtime_dir.join(CRASHES);
    let mut crashes = read_crashes(&path)?;
    crashes.retain(|(_, site)| !site.is_audio_or_ml());
    write_crashes(&path, &crashes)?;
    remove_if_present(&runtime_dir.join(AUDIO_OFF))
}

/// Whether capture may start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartGate {
    /// Fewer than [`CRASH_LIMIT`] unclean exits in the window.
    Run,
    /// [`CRASH_LIMIT`] unclean exits in the window. Stay stopped.
    CrashLoop,
}

/// Records this process and reports whether the last exits were a crash loop.
///
/// A marker left by the previous process is one crash. A graceful shutdown
/// removes the marker and is not counted. Three crashes in ten minutes return
/// [`StartGate::CrashLoop`], unless the last three were all in the audio or
/// ML stack and audio has not been turned off for them yet: then this start
/// runs, and [`audio_start_gate`] keeps audio off. This function does not
/// delete a database.
///
/// # Errors
///
/// [`CoreError::io`] when the runtime directory cannot be read or written, or
/// when the marker is a symlink.
pub fn note_start(runtime_dir: &Path, now_ms: i64) -> Result<StartGate, CoreError> {
    let marker = runtime_dir.join(MARKER);
    let crashes = runtime_dir.join(CRASHES);
    let mut stamps = read_crashes(&crashes)?;
    let site = take_site(&runtime_dir.join(SITE))?;
    if marker_exists(&marker)? {
        stamps.push((now_ms, site.unwrap_or(CrashSite::Unknown)));
    }
    // Kept for the audio rule's longer window; the loop rule counts its own.
    stamps.retain(|(ts, _)| now_ms.saturating_sub(*ts) <= AUDIO_CRASH_WINDOW_MS);
    write_crashes(&crashes, &stamps)?;
    atomic_write(&marker, b"1")?;
    let recent =
        stamps.iter().filter(|(ts, _)| now_ms.saturating_sub(*ts) <= CRASH_WINDOW_MS).count();
    let audio_first = audio_loop(&stamps, now_ms) && !marker_exists(&runtime_dir.join(AUDIO_OFF))?;
    if recent >= CRASH_LIMIT && !audio_first {
        Ok(StartGate::CrashLoop)
    } else {
        Ok(StartGate::Run)
    }
}

/// Removes the running marker. The crash history stays, so a later loop is still visible.
///
/// # Errors
///
/// [`CoreError::io`] when the marker cannot be removed, or when it is a symlink.
pub fn note_clean_shutdown(runtime_dir: &Path) -> Result<(), CoreError> {
    let marker = runtime_dir.join(MARKER);
    match std::fs::symlink_metadata(&marker) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(CoreError::io("runtime marker is a symlink"))
        }
        Ok(_) => std::fs::remove_file(&marker).map_err(|err| CoreError::from_io(&err)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CoreError::from_io(&err)),
    }
}

fn remove_if_present(path: &Path) -> Result<(), CoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(CoreError::io("runtime marker is a symlink"))
        }
        Ok(_) => std::fs::remove_file(path).map_err(|err| CoreError::from_io(&err)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CoreError::from_io(&err)),
    }
}

fn marker_exists(path: &Path) -> Result<bool, CoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(CoreError::io("runtime marker is a symlink"))
        }
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CoreError::from_io(&err)),
    }
}

/// Reads and removes the crash-site note. `None` when there is none.
fn take_site(path: &Path) -> Result<Option<CrashSite>, CoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(CoreError::io("runtime crash site is a symlink"));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CoreError::from_io(&err)),
    }
    let mut text = String::new();
    File::open(path)
        .and_then(|file| file.take(16).read_to_string(&mut text))
        .map_err(|err| CoreError::from_io(&err))?;
    std::fs::remove_file(path).map_err(|err| CoreError::from_io(&err))?;
    Ok(Some(CrashSite::parse(&text)))
}

/// `ts [class]` per line; a line from before classes is `Unknown`.
fn read_crashes(path: &Path) -> Result<Vec<(i64, CrashSite)>, CoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(CoreError::io("runtime crash log is a symlink"));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(CoreError::from_io(&err)),
    }
    let mut file = File::open(path).map_err(|err| CoreError::from_io(&err))?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|err| CoreError::from_io(&err))?;
    let mut stamps = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        if let Some(Ok(stamp)) = fields.next().map(str::parse::<i64>) {
            stamps.push((stamp, fields.next().map_or(CrashSite::Unknown, CrashSite::parse)));
        }
    }
    Ok(stamps)
}

fn write_crashes(path: &Path, stamps: &[(i64, CrashSite)]) -> Result<(), CoreError> {
    let mut body = String::new();
    for (stamp, site) in stamps {
        body.push_str(&stamp.to_string());
        body.push(' ');
        body.push_str(site.as_str());
        body.push('\n');
    }
    atomic_write(path, body.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use aftersight_core::{Clock, TestClock};
    use aftersight_fs::atomic_write;

    use super::{
        audio_start_gate, forget_audio_crashes, note_clean_shutdown, note_crash_site, note_start,
        AudioStartGate, CrashSite, StartGate, AUDIO_CRASH_WINDOW_MS, CRASH_WINDOW_MS,
    };

    /// One crash: a start (marker written), the site the panic hook left, then
    /// no clean shutdown.
    fn crash_at(dir: &std::path::Path, now: i64, site: Option<CrashSite>) {
        note_start(dir, now).expect("start");
        if let Some(site) = site {
            note_crash_site(dir, site);
        }
    }

    #[test]
    fn three_audio_crashes_in_a_row_keep_audio_off_until_forgotten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hour = 60 * 60 * 1000;
        let mut now = 10 * AUDIO_CRASH_WINDOW_MS;
        for site in [CrashSite::Audio, CrashSite::Ml, CrashSite::Audio] {
            crash_at(dir.path(), now, Some(site));
            now += hour;
        }
        // The fourth start counts the third crash; an hour apart is no screen loop.
        assert_eq!(note_start(dir.path(), now).expect("start"), StartGate::Run);
        assert_eq!(audio_start_gate(dir.path(), now).expect("gate"), AudioStartGate::CrashLoop);
        let log = fs::read_to_string(dir.path().join("supervisor.crashes")).expect("log");
        assert!(log.lines().all(|line| line.ends_with(" audio") || line.ends_with(" ml")), "{log}");

        forget_audio_crashes(dir.path()).expect("forget");
        assert_eq!(audio_start_gate(dir.path(), now).expect("gate"), AudioStartGate::Run);
    }

    #[test]
    fn a_crash_elsewhere_or_without_a_site_breaks_the_audio_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hour = 60 * 60 * 1000;
        let mut now = 10 * AUDIO_CRASH_WINDOW_MS;
        for site in [Some(CrashSite::Audio), Some(CrashSite::Audio), None] {
            crash_at(dir.path(), now, site);
            now += hour;
        }
        note_start(dir.path(), now).expect("start");
        assert_eq!(
            audio_start_gate(dir.path(), now).expect("gate"),
            AudioStartGate::Run,
            "a native crash (no site) is unknown, not audio"
        );
        for _ in 0..3 {
            note_crash_site(dir.path(), CrashSite::Audio);
            now += hour;
            note_start(dir.path(), now).expect("start");
        }
        assert_eq!(audio_start_gate(dir.path(), now).expect("gate"), AudioStartGate::CrashLoop);
        assert_eq!(
            audio_start_gate(dir.path(), now + AUDIO_CRASH_WINDOW_MS).expect("gate"),
            AudioStartGate::Run,
            "a day later the oldest has aged out"
        );
    }

    #[test]
    fn crash_sites_are_classified_by_thread_and_file() {
        for thread in ["aftersight-audio-capture", "aftersight-mic", "aftersight-ml-stt"] {
            assert_eq!(CrashSite::classify(Some(thread), None), CrashSite::Audio, "{thread}");
        }
        assert_eq!(CrashSite::classify(Some("aftersight-ml-embed"), None), CrashSite::Ml);
        assert_eq!(
            CrashSite::classify(
                Some("tokio-runtime-worker"),
                Some("crates/aftersight-audio/src/x.rs")
            ),
            CrashSite::Audio
        );
        assert_eq!(
            CrashSite::classify(None, Some("crates/aftersight-embed/src/onnx.rs")),
            CrashSite::Ml
        );
        assert_eq!(
            CrashSite::classify(Some("main"), Some("crates/aftersight-capture/src/pipeline.rs")),
            CrashSite::Other
        );
        assert_eq!(CrashSite::parse("garbage"), CrashSite::Unknown);
    }

    #[test]
    fn an_old_crash_log_without_classes_still_counts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = 50 * CRASH_WINDOW_MS;
        atomic_write(
            &dir.path().join("supervisor.crashes"),
            format!("{}\n{}\n", now - 2, now - 1).as_bytes(),
        )
        .expect("old log");
        fs::write(dir.path().join("supervisor.running"), b"1").expect("marker");
        assert_eq!(note_start(dir.path(), now).expect("start"), StartGate::CrashLoop);
        assert_eq!(audio_start_gate(dir.path(), now).expect("gate"), AudioStartGate::Run);
    }

    #[test]
    fn three_fast_audio_crashes_turn_audio_off_once_and_then_the_screen_rule_applies() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut now = 50 * AUDIO_CRASH_WINDOW_MS;
        for _ in 0..3 {
            crash_at(dir.path(), now, Some(CrashSite::Audio));
            now += 1_000;
        }
        // Three crashes in ten minutes, all audio: screen runs, audio is off.
        assert_eq!(note_start(dir.path(), now).expect("start"), StartGate::Run);
        assert_eq!(audio_start_gate(dir.path(), now).expect("gate"), AudioStartGate::CrashLoop);
        // The same start, asked again, still keeps audio off.
        assert_eq!(audio_start_gate(dir.path(), now).expect("gate"), AudioStartGate::CrashLoop);
        // With audio off it crashes again (the indexer, say): no second pass.
        note_crash_site(dir.path(), CrashSite::Ml);
        now += 1_000;
        assert_eq!(note_start(dir.path(), now).expect("start"), StartGate::CrashLoop);
        // The user's resume forgets audio and ML crashes and the record.
        forget_audio_crashes(dir.path()).expect("forget");
        assert!(!dir.path().join(super::AUDIO_OFF).exists());
        assert_eq!(audio_start_gate(dir.path(), now).expect("gate"), AudioStartGate::Run);
    }

    #[test]
    fn mixed_fast_crashes_still_stop_capture() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut now = 50 * AUDIO_CRASH_WINDOW_MS;
        for site in [CrashSite::Audio, CrashSite::Other, CrashSite::Audio] {
            crash_at(dir.path(), now, Some(site));
            now += 1_000;
        }
        assert_eq!(note_start(dir.path(), now).expect("start"), StartGate::CrashLoop);
        assert_eq!(audio_start_gate(dir.path(), now).expect("gate"), AudioStartGate::Run);
    }

    #[test]
    fn three_unclean_exits_stop_the_fourth_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = TestClock::new(1_000_000);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("start"), StartGate::Run);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("second"), StartGate::Run);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("third"), StartGate::Run);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("fourth"), StartGate::CrashLoop);
    }

    #[test]
    fn a_clean_shutdown_is_not_a_crash_and_old_stamps_expire() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = TestClock::new(5_000_000);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("start"), StartGate::Run);
        note_clean_shutdown(dir.path()).expect("clean");
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("again"), StartGate::Run);

        let old = clock.now_ms() - CRASH_WINDOW_MS - 1;
        atomic_write(&dir.path().join("supervisor.crashes"), format!("{old}\n").as_bytes())
            .expect("stamps");
        fs::write(dir.path().join("supervisor.running"), b"1").expect("marker");
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("aged"), StartGate::Run);
    }
}
