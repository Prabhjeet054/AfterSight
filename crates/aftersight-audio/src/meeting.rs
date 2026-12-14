//! Meeting detection: which signals mean "a meeting", and the
//! [`MeetingStateMachine`] that turns them into meeting boundaries
//! (Prompt 11, ADR 0034).
//!
//! The state machine is pure: it is given a time and a [`MeetingSignals`]
//! snapshot and returns transitions. It never reads a clock or calls the OS,
//! so a scripted timeline (`evals/meetings`) or a test clock drives it the
//! same way the daemon's poller does.
//!
//! ```text
//! Idle ──context──► Candidate ──context for 5 s──► Active
//!  ▲                   │ (context gone)              │ (context gone)
//!  └───────────────────┘                             ▼
//!  └──────────── 60 s without context ─────────── Ending ──context back──► Active
//! ```
//!
//! "Context" is [`classify`]: the microphone in use by another process and a
//! meeting app, meeting site, or meeting window title that uses it. A gap
//! shorter than the grace period (a mic glitch, rejoining the same call)
//! stays one meeting; the meeting's end is when the context was last seen.
//! A manual start or stop always wins over the signals.

use aftersight_db::MeetingReason;

/// The meeting app list, compiled in (`data/meeting_apps.txt`).
const MEETING_APPS: &str = include_str!("../data/meeting_apps.txt");

/// Longest a window title or URL may be before it is ignored.
const MAX_SIGNAL_TEXT: usize = 4 * 1024;

/// A window of a running app. The title is captured text: never log it.
#[derive(Clone, Eq, PartialEq)]
pub struct WindowSignal {
    /// Owner's bundle id.
    pub bundle: String,
    /// Window title (raw; scrubbed before it is stored).
    pub title: String,
}

impl std::fmt::Debug for WindowSignal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("WindowSignal").field("bundle", &self.bundle).finish_non_exhaustive()
    }
}

/// The last scrubbed URL screen capture saw in a browser.
#[derive(Clone, Eq, PartialEq)]
pub struct BrowserUrl {
    /// The browser's bundle id.
    pub bundle: String,
    /// The scrubbed URL.
    pub url: String,
}

impl std::fmt::Debug for BrowserUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("BrowserUrl").field("bundle", &self.bundle).finish_non_exhaustive()
    }
}

/// One snapshot of the meeting signals, polled off the audio hot path.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MeetingSignals {
    /// Bundle id of the frontmost app.
    pub frontmost: Option<String>,
    /// Bundle ids of running apps.
    pub running: Vec<String>,
    /// The default input is running for a process other than this one.
    pub mic_in_use_by_others: bool,
    /// Bundle ids of the other processes using the microphone. Empty when
    /// the OS cannot say (then any running meeting app counts).
    pub mic_users: Vec<String>,
    /// Windows of meeting apps and browsers.
    pub windows: Vec<WindowSignal>,
    /// Last scrubbed URL per browser.
    pub browser_urls: Vec<BrowserUrl>,
}

/// What a meeting is attributed to.
#[derive(Clone, Eq, PartialEq)]
pub struct MeetingContext {
    /// The app (or browser) bundle id; `None` for a manual start without one.
    pub app: Option<String>,
    /// Why.
    pub reason: MeetingReason,
    /// A window title of that app (raw; scrubbed before it is stored).
    pub title: Option<String>,
}

impl std::fmt::Debug for MeetingContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MeetingContext")
            .field("app", &self.app)
            .field("reason", &self.reason)
            .field("title", &self.title.as_ref().map(|_| "<title>"))
            .finish()
    }
}

impl MeetingContext {
    /// A manual start with nothing detected.
    #[must_use]
    pub const fn manual() -> Self {
        Self { app: None, reason: MeetingReason::Manual, title: None }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct App {
    bundle: String,
    strict: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Browser {
    bundle: String,
    mic: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Host {
    domain: String,
    path: Option<String>,
}

/// The meeting app list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MeetingApps {
    apps: Vec<App>,
    browsers: Vec<Browser>,
    hosts: Vec<Host>,
    titles: Vec<String>,
}

/// A line of the meeting app list that does not parse.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BadMeetingApps {
    /// 1-based line number.
    pub line: usize,
}

impl MeetingApps {
    /// The compiled-in list. It is parsed by a unit test, so a bad line
    /// fails the tests; were it ever to fail here, nothing would be detected
    /// automatically (manual meetings still work).
    #[must_use]
    pub fn builtin() -> Self {
        // Cannot fail: `builtin_list_parses` parses this exact text.
        Self::parse(MEETING_APPS).unwrap_or_else(|_| Self::empty())
    }

    /// A list that detects nothing (manual meetings only).
    #[must_use]
    pub const fn empty() -> Self {
        Self { apps: Vec::new(), browsers: Vec::new(), hosts: Vec::new(), titles: Vec::new() }
    }

    /// Parses the list format of `data/meeting_apps.txt`.
    ///
    /// # Errors
    ///
    /// The first line that is not a known entry.
    pub fn parse(text: &str) -> Result<Self, BadMeetingApps> {
        let mut list = Self::empty();
        for (index, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = BadMeetingApps { line: index + 1 };
            let (kind, rest) = line.split_once(char::is_whitespace).ok_or(bad)?;
            let rest = rest.trim();
            let mut words = rest.split_whitespace();
            match kind {
                "app" => {
                    let bundle = words.next().filter(|id| valid_bundle(id)).ok_or(bad)?;
                    let strict = words.next() == Some("strict");
                    list.apps.push(App { bundle: bundle.to_owned(), strict });
                }
                "browser" => {
                    let bundle = words.next().filter(|id| valid_bundle(id)).ok_or(bad)?;
                    let mut mic = Vec::new();
                    for word in words {
                        let alias = word.strip_prefix("mic=").filter(|id| valid_bundle(id));
                        mic.push(alias.ok_or(bad)?.to_owned());
                    }
                    list.browsers.push(Browser { bundle: bundle.to_owned(), mic });
                }
                "host" => list.hosts.push(parse_host(rest).ok_or(bad)?),
                "title" if !rest.is_empty() => list.titles.push(rest.to_lowercase()),
                _ => return Err(bad),
            }
        }
        Ok(list)
    }

    /// Whether a window of `bundle` titled `title` can matter for
    /// detection: its app or browser is on the list, or the title names a
    /// meeting. Signal sources drop every other title where they read it.
    #[must_use]
    pub fn keeps_window(&self, bundle: &str, title: &str) -> bool {
        self.apps.iter().any(|app| bundle_family(bundle, &app.bundle))
            || self.browsers.iter().any(|browser| bundle_family(bundle, &browser.bundle))
            || self.title_matches(title)
    }

    /// Whether `bundle` is a listed browser.
    #[must_use]
    pub fn is_browser(&self, bundle: &str) -> bool {
        self.browsers.iter().any(|browser| bundle_family(bundle, &browser.bundle))
    }

    fn host_matches(&self, url: &str) -> bool {
        let Some((host, path)) = split_url(url) else {
            return false;
        };
        self.hosts.iter().any(|pattern| {
            let domain_ok = host == pattern.domain
                || host.strip_suffix(pattern.domain.as_str()).is_some_and(|sub| sub.ends_with('.'));
            domain_ok
                && pattern.path.as_deref().is_none_or(|prefix| {
                    path == prefix
                        || path
                            .strip_prefix(prefix)
                            .is_some_and(|rest| rest.starts_with(['/', '?', '#']))
                })
        })
    }

    fn title_matches(&self, title: &str) -> bool {
        if title.len() > MAX_SIGNAL_TEXT {
            return false;
        }
        let lower = title.to_lowercase();
        self.titles.iter().any(|pattern| lower.contains(pattern.as_str()))
    }
}

fn valid_bundle(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
}

fn parse_host(pattern: &str) -> Option<Host> {
    let pattern = pattern.strip_prefix("*.").unwrap_or(pattern).to_ascii_lowercase();
    let (domain, path) = match pattern.split_once('/') {
        Some((domain, path)) => (domain.to_owned(), Some(format!("/{path}"))),
        None => (pattern.clone(), None),
    };
    let ok = !domain.is_empty()
        && domain.contains('.')
        && domain.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte));
    ok.then_some(Host { domain, path })
}

/// `(host, path)` of an `http(s)` URL: host lowercased without user info or
/// port, path starting with `/`.
fn split_url(url: &str) -> Option<(String, &str)> {
    if url.len() > MAX_SIGNAL_TEXT {
        return None;
    }
    let lower_scheme = url.get(..8).map_or_else(String::new, str::to_ascii_lowercase);
    let rest = if lower_scheme.starts_with("https://") {
        &url[8..]
    } else if lower_scheme.starts_with("http://") {
        &url[7..]
    } else {
        return None;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = host.split_once(':').map_or(host, |(host, _)| host);
    if host.is_empty() {
        return None;
    }
    let path = if path.is_empty() { "/" } else { path };
    Some((host.to_ascii_lowercase(), path))
}

/// `bundle` is `id` or one of its helpers (`id.something`).
#[must_use]
pub fn bundle_family(bundle: &str, id: &str) -> bool {
    bundle == id || bundle.strip_prefix(id).is_some_and(|rest| rest.starts_with('.'))
}

/// The meeting the signals show, if any. The frontmost app's meeting wins
/// over others; otherwise the list order decides.
#[must_use]
pub fn classify(apps: &MeetingApps, signals: &MeetingSignals) -> Option<MeetingContext> {
    if !signals.mic_in_use_by_others {
        return None;
    }
    let mic_known = !signals.mic_users.is_empty();
    let uses_mic = |families: &[&str]| {
        signals.mic_users.iter().any(|user| families.iter().any(|id| bundle_family(user, id)))
    };
    // The running bundle in `id`'s family (the app itself before a helper).
    let present = |id: &str| {
        signals
            .running
            .iter()
            .chain(&signals.mic_users)
            .find(|bundle| bundle_family(bundle, id))
            .cloned()
    };
    let title_hit = |id: &str| title_hit(apps, signals, id);
    let any_title = |id: &str| any_title(apps, signals, id);
    let mut found: Vec<MeetingContext> = Vec::new();

    for app in &apps.apps {
        let Some(bundle) = present(&app.bundle) else {
            continue;
        };
        let mic = uses_mic(&[app.bundle.as_str()]);
        let titled = title_hit(&app.bundle).is_some();
        let qualifies = if app.strict { mic || titled } else { mic || !mic_known };
        if qualifies {
            found.push(MeetingContext {
                app: Some(bundle),
                reason: MeetingReason::App,
                title: any_title(&app.bundle).map(str::to_owned),
            });
        }
    }
    for browser in &apps.browsers {
        let Some(bundle) = present(&browser.bundle) else {
            continue;
        };
        let mut families = vec![browser.bundle.as_str()];
        families.extend(browser.mic.iter().map(String::as_str));
        if mic_known && !uses_mic(&families) {
            continue;
        }
        let on_site = signals.browser_urls.iter().any(|seen| {
            bundle_family(&seen.bundle, &browser.bundle) && apps.host_matches(&seen.url)
        });
        let titled = title_hit(&browser.bundle);
        if on_site || titled.is_some() {
            found.push(MeetingContext {
                app: Some(bundle),
                reason: if on_site { MeetingReason::Browser } else { MeetingReason::Title },
                title: titled.or_else(|| any_title(&browser.bundle)).map(str::to_owned),
            });
        }
    }
    for window in &signals.windows {
        let known = found.iter().any(|context| {
            context.app.as_deref().is_some_and(|app| bundle_family(&window.bundle, app))
        });
        if !known
            && apps.title_matches(&window.title)
            && (!mic_known || uses_mic(&[window.bundle.as_str()]))
        {
            found.push(MeetingContext {
                app: Some(window.bundle.clone()),
                reason: MeetingReason::Title,
                title: Some(window.title.clone()),
            });
        }
    }
    let front = signals.frontmost.as_deref();
    let in_front = found.iter().position(|context| {
        context.app.as_deref().zip(front).is_some_and(|(app, front)| bundle_family(front, app))
    });
    let pick = in_front.unwrap_or(0);
    (pick < found.len()).then(|| found.swap_remove(pick))
}

fn titles_of<'a, 'b>(
    signals: &'a MeetingSignals,
    id: &'b str,
) -> impl Iterator<Item = &'a str> + use<'a, 'b> {
    signals
        .windows
        .iter()
        .filter(move |window| bundle_family(&window.bundle, id))
        .map(|window| window.title.as_str())
}

/// A window title of `id` that names a meeting.
fn title_hit<'a>(apps: &MeetingApps, signals: &'a MeetingSignals, id: &str) -> Option<&'a str> {
    titles_of(signals, id).find(|title| apps.title_matches(title))
}

/// A meeting window title of `id`, else its first non-empty one.
fn any_title<'a>(apps: &MeetingApps, signals: &'a MeetingSignals, id: &str) -> Option<&'a str> {
    title_hit(apps, signals, id)
        .or_else(|| titles_of(signals, id).find(|title| !title.trim().is_empty()))
}

/// How long signals must hold, and how long a gap may last.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MeetingTimings {
    /// Context must hold this long before a meeting starts (Candidate).
    pub confirm_ms: i64,
    /// A gap this long ends the meeting (Ending). Shorter gaps do not.
    pub grace_ms: i64,
}

impl Default for MeetingTimings {
    fn default() -> Self {
        Self { confirm_ms: 5_000, grace_ms: 60_000 }
    }
}

/// The state, as the UI shows it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MeetingPhase {
    /// No meeting.
    Idle,
    /// Signals look like a meeting; waiting for them to hold.
    Candidate,
    /// In a meeting.
    Active,
    /// The signals stopped; the meeting ends unless they come back within
    /// the grace period.
    Ending,
}

/// What the owner of the state machine must do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MeetingTransition {
    /// A meeting began at `started_at` (when its context was first seen;
    /// `now` for a manual start).
    Started {
        /// Unix milliseconds.
        started_at: i64,
        /// What it is attributed to.
        context: MeetingContext,
        /// The user started it.
        manual: bool,
    },
    /// The signals stopped (Ending): stop keeping audio, keep the meeting open.
    Paused {
        /// Unix milliseconds.
        at: i64,
    },
    /// The signals came back within the grace period: same meeting.
    Resumed {
        /// Unix milliseconds.
        at: i64,
    },
    /// The meeting ended at `ended_at` (when its context was last seen, or
    /// the manual stop).
    Ended {
        /// Unix milliseconds.
        ended_at: i64,
        /// The user stopped it.
        manual: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum State {
    /// `suppressed` after a manual stop: the call that was stopped is not
    /// detected again until its signals are gone for the grace period.
    Idle {
        suppressed: bool,
        quiet_since: Option<i64>,
    },
    Candidate {
        since: i64,
        context: MeetingContext,
    },
    Active {
        context: MeetingContext,
        manual: bool,
    },
    Ending {
        since: i64,
        context: MeetingContext,
    },
}

/// The meeting state machine. Pure: time and signals come in, transitions
/// come out.
#[derive(Clone, Debug)]
pub struct MeetingStateMachine {
    apps: MeetingApps,
    timings: MeetingTimings,
    state: State,
}

impl MeetingStateMachine {
    /// Idle, detecting with `apps`.
    #[must_use]
    pub const fn new(apps: MeetingApps, timings: MeetingTimings) -> Self {
        Self { apps, timings, state: State::Idle { suppressed: false, quiet_since: None } }
    }

    /// The current phase.
    #[must_use]
    pub const fn phase(&self) -> MeetingPhase {
        match self.state {
            State::Idle { .. } => MeetingPhase::Idle,
            State::Candidate { .. } => MeetingPhase::Candidate,
            State::Active { .. } => MeetingPhase::Active,
            State::Ending { .. } => MeetingPhase::Ending,
        }
    }

    /// The meeting was started by the user and ignores the signals.
    #[must_use]
    pub const fn is_manual(&self) -> bool {
        matches!(self.state, State::Active { manual: true, .. })
    }

    /// Feeds one snapshot taken at `now` (Unix milliseconds).
    pub fn observe(&mut self, now: i64, signals: &MeetingSignals) -> Vec<MeetingTransition> {
        let seen = classify(&self.apps, signals);
        let grace = self.timings.grace_ms;
        let mut out = Vec::new();
        let state = std::mem::replace(
            &mut self.state,
            State::Idle { suppressed: false, quiet_since: None },
        );
        self.state = match (state, seen) {
            (State::Idle { suppressed: true, quiet_since }, None) => {
                let quiet = quiet_since.unwrap_or(now);
                State::Idle { suppressed: now - quiet < grace, quiet_since: Some(quiet) }
            }
            (State::Idle { suppressed: true, .. }, Some(_)) => {
                State::Idle { suppressed: true, quiet_since: None }
            }
            (State::Idle { .. } | State::Candidate { .. }, None) => {
                State::Idle { suppressed: false, quiet_since: None }
            }
            (State::Idle { .. }, Some(context)) => self.candidate(now, now, context, &mut out),
            (State::Candidate { since, context: first }, Some(context)) => {
                self.candidate(since, now, keep_title(first, context), &mut out)
            }
            (State::Active { context, manual: true }, seen) => {
                State::Active { context: fill_title(context, seen), manual: true }
            }
            (State::Active { context, manual: false }, Some(seen)) => {
                State::Active { context: fill_title(context, Some(seen)), manual: false }
            }
            (State::Active { context, manual: false }, None) => {
                out.push(MeetingTransition::Paused { at: now });
                State::Ending { since: now, context }
            }
            (State::Ending { since, context }, None) => {
                if now - since >= grace {
                    out.push(MeetingTransition::Ended { ended_at: since, manual: false });
                    State::Idle { suppressed: false, quiet_since: None }
                } else {
                    State::Ending { since, context }
                }
            }
            (State::Ending { since, context }, Some(seen)) => {
                if same_app(&context, &seen) {
                    out.push(MeetingTransition::Resumed { at: now });
                    State::Active { context, manual: false }
                } else {
                    // Another app's meeting: the first one ended when its
                    // signals stopped, and the new one starts from scratch.
                    out.push(MeetingTransition::Ended { ended_at: since, manual: false });
                    self.candidate(now, now, seen, &mut out)
                }
            }
        };
        out
    }

    fn candidate(
        &self,
        since: i64,
        now: i64,
        context: MeetingContext,
        out: &mut Vec<MeetingTransition>,
    ) -> State {
        if now - since >= self.timings.confirm_ms {
            out.push(MeetingTransition::Started {
                started_at: since,
                context: context.clone(),
                manual: false,
            });
            State::Active { context, manual: false }
        } else {
            State::Candidate { since, context }
        }
    }

    /// The user starts a meeting (UI or CLI). A meeting already in progress
    /// becomes manual: the signals no longer end it.
    pub fn manual_start(
        &mut self,
        now: i64,
        context: Option<MeetingContext>,
    ) -> Vec<MeetingTransition> {
        let state = std::mem::replace(
            &mut self.state,
            State::Idle { suppressed: false, quiet_since: None },
        );
        let (state, out) = match state {
            State::Active { context, .. } => (State::Active { context, manual: true }, Vec::new()),
            State::Ending { context, .. } => (
                State::Active { context, manual: true },
                vec![MeetingTransition::Resumed { at: now }],
            ),
            State::Idle { .. } | State::Candidate { .. } => {
                let context = context.unwrap_or_else(MeetingContext::manual);
                let context = MeetingContext { reason: MeetingReason::Manual, ..context };
                (
                    State::Active { context: context.clone(), manual: true },
                    vec![MeetingTransition::Started { started_at: now, context, manual: true }],
                )
            }
        };
        self.state = state;
        out
    }

    /// The user stops the meeting. The call it stopped is not detected again
    /// until its signals have been gone for the grace period.
    pub fn manual_stop(&mut self, now: i64) -> Vec<MeetingTransition> {
        let state =
            std::mem::replace(&mut self.state, State::Idle { suppressed: true, quiet_since: None });
        match state {
            State::Active { .. } => vec![MeetingTransition::Ended { ended_at: now, manual: true }],
            State::Ending { since, .. } => {
                vec![MeetingTransition::Ended { ended_at: since, manual: true }]
            }
            State::Idle { .. } | State::Candidate { .. } => Vec::new(),
        }
    }
}

fn same_app(left: &MeetingContext, right: &MeetingContext) -> bool {
    left.app == right.app
}

/// The first context of a candidate, with a title once one is seen.
fn keep_title(first: MeetingContext, latest: MeetingContext) -> MeetingContext {
    if same_app(&first, &latest) {
        fill_title(first, Some(latest))
    } else {
        latest
    }
}

fn fill_title(mut context: MeetingContext, seen: Option<MeetingContext>) -> MeetingContext {
    if context.title.is_none() {
        if let Some(seen) = seen.filter(|seen| same_app(&context, seen)) {
            context.title = seen.title;
        }
    }
    context
}
