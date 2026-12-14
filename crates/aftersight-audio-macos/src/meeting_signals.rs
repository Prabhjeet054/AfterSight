//! Meeting signals for the meeting state machine (Prompt 11): who uses the
//! microphone, which apps run and which is in front, meeting window titles,
//! and the last meeting-site URL screen capture saw in each browser.
//!
//! Portable: the OS reads are behind [`MeetingPlatform`]. Every Core Audio
//! read goes through the existing control threads (their 2 s deadline);
//! window and app reads happen on the poller thread. Nothing here runs on
//! the audio callback. Titles and URLs are captured text: they are dropped
//! at the source unless they can matter for detection, and never logged.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use aftersight_audio::{
    BrowserUrl, MeetingApps, MeetingSignalSource, MeetingSignals, WindowSignal,
};

use crate::system::AudioProcess;

/// How long a browser URL from screen capture counts. A meeting tab need
/// not stay in front; the microphone decides whether the call goes on.
pub const BROWSER_URL_TTL: Duration = Duration::from_mins(10);
/// Deadline for the Core Audio reads of one poll.
const AUDIO_DEADLINE: Duration = Duration::from_secs(1);
/// Most windows kept from one poll.
const MAX_WINDOWS: usize = 64;

/// The audio side of one poll.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AudioUse {
    /// Audio client processes (macOS 14+ has a process object per client).
    pub processes: Vec<AudioProcess>,
    /// This process's pid.
    pub own_pid: i32,
    /// `kAudioDevicePropertyDeviceIsRunningSomewhere` on the default input.
    pub default_input_running: Option<bool>,
}

/// The app side of one poll.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AppUse {
    /// The owner of the frontmost on-screen window.
    pub frontmost: Option<String>,
    /// Running apps' bundle ids.
    pub running: Vec<String>,
    /// On-screen windows (owner bundle id, title), front to back.
    pub windows: Vec<WindowSignal>,
}

/// What the OS reports. The macOS adapter reads Core Audio through the
/// control threads and windows with `CGWindowListCopyWindowInfo`.
pub trait MeetingPlatform: Send {
    /// Processes using audio devices, and whether the default input runs.
    fn audio(&self, deadline: Instant) -> AudioUse;
    /// Apps and windows.
    fn apps(&self) -> AppUse;
}

/// Whether another process uses the microphone, and which bundles.
///
/// The per-process input state decides when the OS provides it: this
/// process's own capture never counts. Without process objects the device's
/// "running somewhere" flag is the only evidence. A default input that is
/// running nowhere wins over stale process state.
#[must_use]
pub fn mic_users(audio: &AudioUse) -> (bool, Vec<String>) {
    if audio.default_input_running == Some(false) {
        return (false, Vec::new());
    }
    let others: Vec<&AudioProcess> = audio
        .processes
        .iter()
        .filter(|process| process.running_input && process.pid != audio.own_pid)
        .collect();
    if audio.processes.is_empty() {
        return (audio.default_input_running == Some(true), Vec::new());
    }
    let mut bundles: Vec<String> =
        others.iter().filter_map(|process| process.bundle_id.clone()).collect();
    bundles.sort();
    bundles.dedup();
    (!others.is_empty(), bundles)
}

/// The last meeting-relevant URL per browser, fed by screen capture (the
/// frame's scrubbed URL). Clones share it.
#[derive(Clone, Default)]
pub struct BrowserUrls {
    seen: Arc<Mutex<HashMap<String, (String, Instant)>>>,
}

impl BrowserUrls {
    /// Notes the scrubbed `url` of a `bundle` window screen capture saw at
    /// `at`. Only browsers on the meeting list are kept.
    pub fn note(&self, apps: &MeetingApps, bundle: &str, url: &str, at: Instant) {
        if !apps.is_browser(bundle) || url.len() > 4 * 1024 {
            return;
        }
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.insert(bundle.to_owned(), (url.to_owned(), at));
    }

    fn fresh(&self, now: Instant) -> Vec<BrowserUrl> {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.retain(|_, (_, at)| now.saturating_duration_since(*at) < BROWSER_URL_TTL);
        let mut out: Vec<BrowserUrl> = seen
            .iter()
            .map(|(bundle, (url, _))| BrowserUrl { bundle: bundle.clone(), url: url.clone() })
            .collect();
        out.sort_by(|left, right| left.bundle.cmp(&right.bundle));
        out
    }
}

/// A [`MeetingSignalSource`] over a [`MeetingPlatform`].
pub struct PlatformSignals<P> {
    platform: P,
    apps: MeetingApps,
    urls: BrowserUrls,
}

impl<P: MeetingPlatform> PlatformSignals<P> {
    /// Signals from `platform`, keeping only windows `apps` can use, with
    /// browser URLs from `urls`.
    #[must_use]
    pub const fn new(platform: P, apps: MeetingApps, urls: BrowserUrls) -> Self {
        Self { platform, apps, urls }
    }
}

impl<P: MeetingPlatform> MeetingSignalSource for PlatformSignals<P> {
    fn poll(&mut self) -> MeetingSignals {
        let now = Instant::now();
        let audio = self.platform.audio(now + AUDIO_DEADLINE);
        let (mic_in_use_by_others, mic_users) = mic_users(&audio);
        let apps = self.platform.apps();
        let mut running = apps.running;
        running.sort();
        running.dedup();
        let windows = apps
            .windows
            .into_iter()
            .filter(|window| self.apps.keeps_window(&window.bundle, &window.title))
            .take(MAX_WINDOWS)
            .collect();
        MeetingSignals {
            frontmost: apps.frontmost,
            running,
            mic_in_use_by_others,
            mic_users,
            windows,
            browser_urls: self.urls.fresh(now),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: i32, bundle: &str, input: bool) -> AudioProcess {
        AudioProcess {
            object: u32::try_from(pid).unwrap(),
            pid,
            bundle_id: Some(bundle.to_owned()),
            running_output: false,
            running_input: input,
        }
    }

    #[test]
    fn our_own_capture_never_counts_as_someone_else_on_the_mic() {
        let ours = AudioUse {
            processes: vec![
                process(10, "com.aftersight.daemon", true),
                process(20, "us.zoom.xos", false),
            ],
            own_pid: 10,
            default_input_running: Some(true),
        };
        assert_eq!(mic_users(&ours), (false, Vec::new()));
        let zoom = AudioUse {
            processes: vec![
                process(10, "com.aftersight.daemon", true),
                process(20, "us.zoom.xos", true),
                process(21, "us.zoom.xos", true),
            ],
            ..ours.clone()
        };
        assert_eq!(mic_users(&zoom), (true, vec!["us.zoom.xos".to_owned()]));
        // The device says nobody records: stale process state is ignored.
        let stale = AudioUse { default_input_running: Some(false), ..zoom };
        assert_eq!(mic_users(&stale), (false, Vec::new()));
        // No process objects: the device flag is the only evidence.
        let bare =
            AudioUse { processes: Vec::new(), own_pid: 10, default_input_running: Some(true) };
        assert_eq!(mic_users(&bare), (true, Vec::new()));
        assert_eq!(mic_users(&AudioUse::default()), (false, Vec::new()));
    }

    struct Fake {
        audio: AudioUse,
        apps: AppUse,
    }

    impl MeetingPlatform for Fake {
        fn audio(&self, _deadline: Instant) -> AudioUse {
            self.audio.clone()
        }
        fn apps(&self) -> AppUse {
            self.apps.clone()
        }
    }

    #[test]
    fn titles_of_unrelated_apps_are_dropped_and_old_urls_expire() {
        let apps = MeetingApps::builtin();
        let urls = BrowserUrls::default();
        let window = |bundle: &str, title: &str| WindowSignal {
            bundle: bundle.to_owned(),
            title: title.to_owned(),
        };
        let fake = Fake {
            audio: AudioUse {
                processes: vec![process(30, "com.apple.WebKit.GPU", true)],
                own_pid: 1,
                default_input_running: Some(true),
            },
            apps: AppUse {
                frontmost: Some("com.apple.Safari".to_owned()),
                running: vec!["com.apple.Safari".to_owned(), "com.apple.Notes".to_owned()],
                windows: vec![
                    window("com.apple.Notes", "Salary review notes"),
                    window("com.apple.Safari", "Meet - abc-defg-hij"),
                    window("com.example.Chat", "Meeting with Dana"),
                ],
            },
        };
        let now = Instant::now();
        urls.note(&apps, "com.apple.Safari", "https://meet.google.com/abc-defg-hij", now);
        urls.note(&apps, "com.apple.Notes", "https://meet.google.com/x", now);
        let mut source = PlatformSignals::new(fake, apps.clone(), urls.clone());
        let signals = source.poll();
        let titles: Vec<&str> = signals.windows.iter().map(|w| w.title.as_str()).collect();
        assert_eq!(titles, ["Meet - abc-defg-hij", "Meeting with Dana"]);
        assert_eq!(signals.browser_urls.len(), 1, "only browsers are noted");
        assert_eq!(signals.mic_users, ["com.apple.WebKit.GPU"]);
        let context = aftersight_audio::classify(&apps, &signals).expect("a Meet call");
        assert_eq!(context.app.as_deref(), Some("com.apple.Safari"));

        let later = now + BROWSER_URL_TTL + Duration::from_secs(1);
        assert_eq!(urls.fresh(later), []);
    }
}
