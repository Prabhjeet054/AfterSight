//! System-audio supervisor: what the computer plays (the other side of a
//! call, videos), captured with a Core Audio process tap on macOS, WASAPI
//! process loopback on Windows, or links to individual application streams
//! in the `PipeWire` graph on Linux. "Tap" below means any of them.
//!
//! Portable: the OS part is a [`SystemPlatform`], so these rules are tested
//! with mocks on every platform. One tick, in order:
//!
//! 1. Disabled (including `mic_only` mode), or faulted until
//!    [`SystemSupervisor::resume`]: the tap is released.
//! 2. Unavailable (macOS older than 14.2 or the tap API missing; Windows
//!    older than build 20348): stopped with the reason. The microphone is a
//!    separate supervisor and keeps going. There is no fallback to a capture
//!    that would include excluded apps.
//! 3. Screen locked or capture paused: the tap is **destroyed** (not muted).
//!    Reads no OS state.
//! 4. Snapshot of the output device and the audio processes within 2 s; no
//!    answer is `Degraded(Wedged)`.
//! 5. Plan ([`SystemPlatform::plan`]): a global tap that excludes our own
//!    processes and every process of an excluded app, or, when a meeting app
//!    is given ([`SystemScope::Apps`]), a tap of that app's processes only. A
//!    bundle id covers its helpers (`com.google.Chrome` covers
//!    `com.google.Chrome.helper`). When the OS cannot leave an excluded app
//!    out of the plan (Windows loopback excludes one process tree, ours), and
//!    that app is playing ([`SystemPlatform::must_pause`]), the tap is
//!    **released** and system audio is `Paused(ExcludedAppActive)`; the gate
//!    drops system audio under `audio_dropped_excluded_app_active` until the
//!    app stops playing, and the paused time is counted there.
//! 6. A plan that captures less than the running one (an excluded app started
//!    audio, the scope narrowed) is applied at once, never held back. Other
//!    changes (output device, format, a process quit) restart the tap at most
//!    once per 10 s. One exception: when an open fails because the tap's rate
//!    differs from the output device's (known only once a tap exists), the
//!    retry at the tap's rate follows on the next tick.
//! 7. Denial (only where [`SystemPlatform::detects_denial`]): macOS documents no way to read the system-audio permission, and
//!    a denied tap is not documented to fail. A tap that has delivered **no
//!    non-zero sample since it started**, while a captured process was
//!    playing output for 30 s, is treated as denied: released and
//!    `Faulted(PermissionDenied)` with [`PERMISSION_GUIDANCE`]. One non-zero
//!    sample disarms the check for that tap.
//!
//! Every tap is unmuted (the user hears exactly what they heard before) and
//! private to this process.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{
    AudioDeviceId, AudioDeviceInfo, AudioError, AudioPipeline, AudioSource, AudioSystemState,
    DeviceKind, RingProducer,
};
use aftersight_core::{AudioDropReason, Clock, HealthState};

use super::mic::Wake;

/// Our own app ids, never captured: the macOS bundle ids, the Windows image
/// names (the Windows app id is the lowercase image name) and the Linux
/// executable names (the desktop id is `com.aftersight.app` there too).
pub const OWN_APP_IDS: [&str; 8] = [
    "com.aftersight.app",
    "com.aftersight.daemon",
    "aftersight-desktop.exe",
    "aftersightd.exe",
    "aftersight.exe",
    "aftersight-desktop",
    "aftersightd",
    "aftersight",
];

/// Output time with only zero samples before a tap counts as denied (ms).
pub const DENIAL_AFTER_MS: i64 = 30_000;

/// At most one restart of the tap for a non-narrowing change in this window (ms).
pub const SYSTEM_RESTART_GUARD_MS: i64 = 10_000;

/// What to tell the user when system audio looks denied.
pub const PERMISSION_GUIDANCE: &str = "System audio recording is off for Aftersight. Turn it on in \
System Settings > Privacy & Security > Screen & System Audio Recording (System Audio Recording Only), \
then resume system audio. Your microphone keeps recording.";

/// The pipeline device id of the system-audio stream.
#[must_use]
pub fn system_audio_device() -> AudioDeviceId {
    AudioDeviceId::from_uid("aftersight:system-audio")
}

/// Why system audio cannot run on this computer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unavailable {
    /// macOS is older than [`SYSTEM_AUDIO_MIN_MACOS`].
    OsTooOld {
        /// Running major version.
        major: u32,
        /// Running minor version.
        minor: u32,
    },
    /// The OS version is new enough but the tap functions are missing.
    TapApiMissing,
    /// Windows is older than the first build with process loopback
    /// (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, build 20348).
    WindowsBuildTooOld {
        /// Running build number.
        build: u32,
    },
    /// Linux without a `PipeWire` server. Capturing single apps needs the
    /// `PipeWire` graph; a `PulseAudio` sink monitor would mix every app,
    /// excluded ones included, so there is no fallback.
    NoPipeWire {
        /// A `PulseAudio` server answers instead (`pipewire-pulse` replaces it).
        pulseaudio: bool,
    },
    /// Linux: the session manager refused to link other apps' streams to us
    /// (a sandbox without access to the graph, such as a restricted
    /// Flatpak). The microphone is not affected.
    AppAudioRefused,
}

/// What to tell the user when Linux has no `PipeWire`: the microphone and
/// system audio both need it.
pub const NO_PIPEWIRE_GUIDANCE: &str = "Audio recording needs PipeWire. This computer runs PulseAudio instead: install pipewire-pulse (it replaces PulseAudio and keeps your apps working), then log out and back in. Screen capture is not affected.";

/// What to tell the user when Linux has no audio server at all.
pub const NO_AUDIO_SERVER_GUIDANCE: &str = "Audio recording needs PipeWire, and no audio server answers. Install pipewire and pipewire-pulse, then log out and back in. Screen capture is not affected.";

/// A process the HAL knows as an audio client.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioProcess {
    /// Its HAL process object (what taps include or exclude).
    pub object: u32,
    /// Unix process id.
    pub pid: i32,
    /// Bundle id, when it has one.
    pub bundle_id: Option<String>,
    /// It is sending audio to an output device now.
    pub running_output: bool,
    /// It is reading from an input device now (a meeting signal).
    pub running_input: bool,
}

/// The default output device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputDevice {
    /// Hash of its UID (identity for restarts; the UID itself is not kept).
    pub uid_hash: AudioDeviceId,
    /// Its nominal sample rate.
    pub sample_rate: u32,
}

/// What the platform reports in one read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemSnapshot {
    /// The default output device, when there is one.
    pub output: Option<OutputDevice>,
    /// Audio client processes.
    pub processes: Vec<AudioProcess>,
    /// This process's pid.
    pub own_pid: i32,
    /// The rate of the last tap created, when known (the tap's own format can
    /// differ from the output device's nominal rate).
    pub tap_rate: Option<u32>,
}

/// What the tap covers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SystemScope {
    /// Everything except our processes and excluded apps.
    #[default]
    Global,
    /// Only these apps (the detected meeting app, Prompt 11), minus excluded ones.
    Apps(Vec<String>),
}

/// A concrete tap: process objects, sorted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TapPlan {
    /// A global tap without these processes.
    GlobalExcluding(Vec<u32>),
    /// A mixdown of only these processes.
    Only(Vec<u32>),
}

impl TapPlan {
    /// Whether `process` is captured by this plan.
    #[must_use]
    pub fn captures(&self, process: u32) -> bool {
        match self {
            Self::GlobalExcluding(excluded) => !excluded.contains(&process),
            Self::Only(included) => included.contains(&process),
        }
    }

    /// True when `self` captures something `old` does not. A change that
    /// captures less is applied at once; one that captures more waits for
    /// the restart window.
    fn widens(&self, old: &Self) -> bool {
        match (self, old) {
            (Self::GlobalExcluding(new), Self::GlobalExcluding(old)) => {
                old.iter().any(|p| !new.contains(p))
            }
            (Self::Only(new), Self::Only(old)) => new.iter().any(|p| !old.contains(p)),
            (Self::GlobalExcluding(_), Self::Only(_)) => true,
            (Self::Only(_), Self::GlobalExcluding(_)) => false,
        }
    }
}

/// `bundle` is `id` or one of its helpers (`id.something`).
#[must_use]
pub fn bundle_matches(bundle: &str, id: &str) -> bool {
    bundle == id || bundle.strip_prefix(id).is_some_and(|rest| rest.starts_with('.'))
}

fn matches_any(process: &AudioProcess, ids: &[String]) -> bool {
    process
        .bundle_id
        .as_deref()
        .is_some_and(|bundle| ids.iter().any(|id| bundle_matches(bundle, id)))
}

fn is_own(process: &AudioProcess, own_pid: i32) -> bool {
    process.pid == own_pid
        || process
            .bundle_id
            .as_deref()
            .is_some_and(|bundle| OWN_APP_IDS.iter().any(|id| bundle_matches(bundle, id)))
}

/// The tap for `scope`, or `None` when an app scope matches no process yet.
#[must_use]
pub fn plan(
    scope: &SystemScope,
    excluded: &[String],
    snapshot: &SystemSnapshot,
) -> Option<TapPlan> {
    let mut objects: Vec<u32> = match scope {
        SystemScope::Global => snapshot
            .processes
            .iter()
            .filter(|p| is_own(p, snapshot.own_pid) || matches_any(p, excluded))
            .map(|p| p.object)
            .collect(),
        SystemScope::Apps(apps) => snapshot
            .processes
            .iter()
            .filter(|p| {
                matches_any(p, apps) && !matches_any(p, excluded) && !is_own(p, snapshot.own_pid)
            })
            .map(|p| p.object)
            .collect(),
    };
    objects.sort_unstable();
    objects.dedup();
    match scope {
        SystemScope::Global => Some(TapPlan::GlobalExcluding(objects)),
        SystemScope::Apps(_) if objects.is_empty() => None,
        SystemScope::Apps(_) => Some(TapPlan::Only(objects)),
    }
}

/// The OS side.
pub trait SystemPlatform: Send + Sync {
    /// Whether taps can run here.
    ///
    /// # Errors
    ///
    /// The reason they cannot.
    fn availability(&self) -> Result<(), Unavailable>;
    /// Output device and audio processes; `None` past `deadline`.
    fn snapshot(&self, deadline: Instant) -> Option<SystemSnapshot>;
    /// The plan the next tap open uses.
    fn set_plan(&self, plan: TapPlan);
    /// Tap callbacks so far: (with a non-zero sample, all zero).
    fn tap_callbacks(&self) -> (u64, u64);
    /// The tap for `scope`, or `None` when an app scope matches nothing yet.
    /// The default is [`plan`]: one entry per process, as Core Audio taps
    /// take them. Windows plans whole process trees instead.
    fn plan(
        &self,
        scope: &SystemScope,
        excluded: &[String],
        snapshot: &SystemSnapshot,
    ) -> Option<TapPlan> {
        plan(scope, excluded, snapshot)
    }
    /// An excluded app is playing and `plan` cannot leave it out: the tap
    /// must not run. Never true where every plan excludes per process.
    fn must_pause(
        &self,
        _plan: &TapPlan,
        _excluded: &[String],
        _snapshot: &SystemSnapshot,
    ) -> bool {
        false
    }
    /// Whether a tap that hears only zeros while something plays means the
    /// permission was denied (macOS). Where no permission gates the tap,
    /// the check is off.
    fn detects_denial(&self) -> bool {
        true
    }
}

/// Why system audio is not plainly running.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SystemReason {
    /// Off in settings, or `mic_only` mode.
    Disabled,
    /// This computer cannot run taps; the microphone still works.
    Unavailable(Unavailable),
    /// An excluded app is playing audio that the tap cannot leave out
    /// (Windows): the tap is released until it stops.
    ExcludedAppActive,
    /// The user paused capture.
    Paused,
    /// The screen is locked.
    Locked,
    /// The system-audio permission looks denied (see [`PERMISSION_GUIDANCE`]).
    /// Stays until [`SystemSupervisor::resume`].
    PermissionDenied,
    /// No output device.
    NoOutputDevice,
    /// The meeting app has no audio process yet.
    NoMatchingProcess,
    /// The tap would not start; retried at most once per 10 s.
    StartFailed,
    /// A change is waiting for the 10 s restart window.
    RestartDeferred,
    /// The OS did not answer within 2 s.
    Wedged,
}

/// System-audio health, separate from microphone and screen health.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SystemHealth {
    /// State, in the daemon's vocabulary.
    pub state: HealthState,
    /// Why, when not running.
    pub reason: Option<SystemReason>,
}

impl SystemHealth {
    const fn new(state: HealthState, reason: Option<SystemReason>) -> Self {
        Self { state, reason }
    }

    /// Text for the user when the reason needs their action.
    #[must_use]
    pub fn guidance(&self) -> Option<&'static str> {
        match self.reason {
            Some(SystemReason::PermissionDenied) => Some(PERMISSION_GUIDANCE),
            Some(SystemReason::Unavailable(Unavailable::OsTooOld { .. })) => {
                Some("Recording system audio needs macOS 14.2 or later. Your microphone keeps recording.")
            }
            Some(SystemReason::Unavailable(Unavailable::WindowsBuildTooOld { .. })) => Some(
                "Recording system audio needs Windows 11, or Windows 10 build 20348 or later. \
Your microphone keeps recording.",
            ),
            Some(SystemReason::Unavailable(Unavailable::NoPipeWire { pulseaudio: true })) => {
                Some(NO_PIPEWIRE_GUIDANCE)
            }
            Some(SystemReason::Unavailable(Unavailable::NoPipeWire { pulseaudio: false })) => {
                Some(NO_AUDIO_SERVER_GUIDANCE)
            }
            Some(SystemReason::Unavailable(Unavailable::AppAudioRefused)) => Some(
                "The desktop's audio session manager does not let Aftersight record other apps \
(this happens in a restricted sandbox). Install Aftersight from your distribution's package. \
Your microphone keeps recording.",
            ),
            Some(SystemReason::ExcludedAppActive) => Some(
                "An app you excluded is playing sound, so system audio is paused until it stops. \
Your microphone keeps recording.",
            ),
            _ => None,
        }
    }
}

/// Timings.
#[derive(Clone, Copy, Debug)]
pub struct SystemConfig {
    /// Restart window for non-narrowing changes (ms).
    pub restart_guard_ms: i64,
    /// Output time with only zeros before the tap counts as denied (ms).
    pub denial_after_ms: i64,
    /// Longest wait between ticks.
    pub tick: Duration,
    /// Deadline for one OS read.
    pub os_timeout: Duration,
}

impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            restart_guard_ms: SYSTEM_RESTART_GUARD_MS,
            denial_after_ms: DENIAL_AFTER_MS,
            tick: Duration::from_millis(250),
            os_timeout: Duration::from_secs(2),
        }
    }
}

/// What the supervisor needs.
pub struct SystemParts {
    /// The audio pipeline the tap feeds (shared with the microphone).
    pub pipeline: AudioPipeline,
    /// Taps and processes.
    pub platform: Arc<dyn SystemPlatform>,
    /// Pause and lock.
    pub system: Arc<dyn AudioSystemState>,
    /// Wall clock.
    pub clock: Arc<dyn Clock>,
    /// Shared with the platform's listeners.
    pub wake: Arc<Wake>,
    /// Timings.
    pub config: SystemConfig,
}

#[derive(Clone)]
struct Wanted {
    enabled: bool,
    scope: SystemScope,
    excluded: Vec<String>,
    resume: bool,
}

struct Running {
    plan: TapPlan,
    info: AudioDeviceInfo,
    /// The output device the tap's aggregate is clocked by.
    output: AudioDeviceId,
    /// Callback counters when the tap started.
    base: (u64, u64),
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    last_restart: Option<i64>,
    after_loss: bool,
    /// The rate of the last open that failed on the format. The tap's real
    /// rate is known only once a tap exists; when the next snapshot reports a
    /// different rate, the retry at that rate is not held back.
    failed_rate: Option<u32>,
    faulted: Option<SystemReason>,
    restarts: u64,
    /// Output time seen with only zeros on this tap (ms), while armed.
    silent_ms: i64,
    armed: bool,
    last_tick: Option<i64>,
}

struct Inner {
    parts: SystemParts,
    wanted: Mutex<Wanted>,
    state: Mutex<State>,
    health: Mutex<SystemHealth>,
    stopping: AtomicBool,
}

/// The system-audio supervisor. Clones share it.
#[derive(Clone)]
pub struct SystemSupervisor {
    inner: Arc<Inner>,
}

impl SystemSupervisor {
    /// A supervisor with system audio disabled.
    #[must_use]
    pub fn new(parts: SystemParts) -> Self {
        Self {
            inner: Arc::new(Inner {
                parts,
                wanted: Mutex::new(Wanted {
                    enabled: false,
                    scope: SystemScope::Global,
                    excluded: Vec::new(),
                    resume: false,
                }),
                state: Mutex::new(State::default()),
                health: Mutex::new(SystemHealth::new(
                    HealthState::Stopped,
                    Some(SystemReason::Disabled),
                )),
                stopping: AtomicBool::new(false),
            }),
        }
    }

    /// Turns system audio on or off. The daemon passes false in `mic_only`
    /// mode and between meetings in `meetings_only` mode.
    pub fn set_enabled(&self, enabled: bool) {
        lock(&self.inner.wanted).enabled = enabled;
        self.inner.parts.wake.notify();
    }

    /// Chooses what the tap covers.
    pub fn set_scope(&self, scope: SystemScope) {
        lock(&self.inner.wanted).scope = scope;
        self.inner.parts.wake.notify();
    }

    /// Bundle ids whose sound is never recorded (`audio.excluded_bundle_ids_audio`).
    pub fn set_excluded(&self, bundle_ids: Vec<String>) {
        lock(&self.inner.wanted).excluded = bundle_ids;
        self.inner.parts.wake.notify();
    }

    /// Clears a fault (the user turned the permission on and pressed resume).
    pub fn resume(&self) {
        lock(&self.inner.wanted).resume = true;
        self.inner.parts.wake.notify();
    }

    /// Current health. Never waits for the OS.
    #[must_use]
    pub fn health(&self) -> SystemHealth {
        *lock(&self.inner.health)
    }

    /// Restarts for non-narrowing changes so far.
    #[must_use]
    pub fn restarts(&self) -> u64 {
        lock(&self.inner.state).restarts
    }

    /// The plan of the running tap.
    #[must_use]
    pub fn running_plan(&self) -> Option<TapPlan> {
        lock(&self.inner.state).running.as_ref().map(|running| running.plan.clone())
    }

    /// One pass of the rules in the module docs.
    pub fn tick(&self) {
        // The wish is read under the state lock, as in the microphone's
        // supervisor: a tick that waited acts on the latest wish.
        let mut state = lock(&self.inner.state);
        let wanted = {
            let mut wanted = lock(&self.inner.wanted);
            let copy = wanted.clone();
            wanted.resume = false;
            copy
        };
        let now = self.inner.parts.clock.now_ms();
        let elapsed = state.last_tick.map_or(0, |last| now.saturating_sub(last));
        state.last_tick = Some(now);
        let health = self.decide(&mut state, &wanted, now, elapsed);
        let previous = std::mem::replace(&mut *lock(&self.inner.health), health);
        if previous != health {
            tracing::info!(state = ?health.state, reason = ?health.reason, restarts = state.restarts, "system audio");
        }
    }

    fn decide(&self, state: &mut State, wanted: &Wanted, now: i64, elapsed: i64) -> SystemHealth {
        let parts = &self.inner.parts;
        if wanted.resume {
            state.faulted = None;
        }
        if !wanted.enabled {
            self.release(state);
            return SystemHealth::new(HealthState::Stopped, Some(SystemReason::Disabled));
        }
        if let Some(reason) = state.faulted {
            self.release(state);
            return SystemHealth::new(HealthState::Faulted, Some(reason));
        }
        if let Err(reason) = parts.platform.availability() {
            self.release(state);
            return SystemHealth::new(
                HealthState::Stopped,
                Some(SystemReason::Unavailable(reason)),
            );
        }
        if parts.system.is_screen_locked() {
            self.release(state);
            return SystemHealth::new(HealthState::Paused, Some(SystemReason::Locked));
        }
        if parts.system.is_paused() {
            self.release(state);
            return SystemHealth::new(HealthState::Paused, Some(SystemReason::Paused));
        }
        let Some(snapshot) = parts.platform.snapshot(Instant::now() + parts.config.os_timeout)
        else {
            return SystemHealth::new(HealthState::Degraded, Some(SystemReason::Wedged));
        };
        let Some(output) = snapshot.output else {
            if self.release(state) {
                state.after_loss = true;
            }
            return SystemHealth::new(HealthState::Degraded, Some(SystemReason::NoOutputDevice));
        };
        let Some(plan) = parts.platform.plan(&wanted.scope, &wanted.excluded, &snapshot) else {
            self.set_excluded_active(false);
            self.release(state);
            return SystemHealth::new(HealthState::Paused, Some(SystemReason::NoMatchingProcess));
        };
        if parts.platform.must_pause(&plan, &wanted.excluded, &snapshot) {
            // Closed before the release, so nothing in flight is kept.
            self.set_excluded_active(true);
            self.release(state);
            parts.pipeline.gate().metrics().record_audio_dropped(
                AudioDropReason::ExcludedAppActive,
                u64::try_from(elapsed).unwrap_or(0),
            );
            return SystemHealth::new(HealthState::Paused, Some(SystemReason::ExcludedAppActive));
        }
        self.set_excluded_active(false);
        let info = AudioDeviceInfo {
            uid_hash: system_audio_device(),
            kind: DeviceKind::System,
            name: "System audio".to_owned(),
            sample_rate: snapshot.tap_rate.unwrap_or(output.sample_rate),
            channels: 1,
        };
        let same_stream =
            |running: &Running| running.info == info && running.output == output.uid_hash;
        if let Some(running) = state.running.as_ref().filter(|r| r.plan == plan && same_stream(r)) {
            let base = running.base;
            return self.check_denial(state, &snapshot, base, elapsed);
        }
        // Capturing less on the same stream is a privacy change: never held back.
        let narrowing = state
            .running
            .as_ref()
            .is_some_and(|running| same_stream(running) && !plan.widens(&running.plan));
        let new_rate =
            state.after_loss && state.failed_rate.is_some_and(|rate| rate != info.sample_rate);
        let change = (state.running.is_some() || state.after_loss) && !narrowing && !new_rate;
        if change
            && state
                .last_restart
                .is_some_and(|last| now.saturating_sub(last) < parts.config.restart_guard_ms)
        {
            return SystemHealth::new(HealthState::Degraded, Some(SystemReason::RestartDeferred));
        }
        self.start(state, plan, info, output.uid_hash, change, now)
    }

    fn check_denial(
        &self,
        state: &mut State,
        snapshot: &SystemSnapshot,
        base: (u64, u64),
        elapsed: i64,
    ) -> SystemHealth {
        let parts = &self.inner.parts;
        if state.armed && parts.platform.detects_denial() {
            let (non_zero, _zero) = parts.platform.tap_callbacks();
            if non_zero > base.0 {
                state.armed = false;
            } else {
                let playing = state.running.as_ref().is_some_and(|running| {
                    snapshot
                        .processes
                        .iter()
                        .any(|p| p.running_output && running.plan.captures(p.object))
                });
                if playing {
                    state.silent_ms += elapsed;
                }
                if state.silent_ms >= parts.config.denial_after_ms {
                    self.release(state);
                    state.faulted = Some(SystemReason::PermissionDenied);
                    return SystemHealth::new(
                        HealthState::Faulted,
                        Some(SystemReason::PermissionDenied),
                    );
                }
            }
        }
        SystemHealth::new(HealthState::Running, None)
    }

    fn start(
        &self,
        state: &mut State,
        plan: TapPlan,
        info: AudioDeviceInfo,
        output: AudioDeviceId,
        change: bool,
        now: i64,
    ) -> SystemHealth {
        let parts = &self.inner.parts;
        self.release(state);
        if change {
            state.last_restart = Some(now);
        }
        parts.platform.set_plan(plan.clone());
        let base = parts.platform.tap_callbacks();
        if let Err(error) = parts.pipeline.start_device(&info) {
            state.last_restart = Some(now);
            state.after_loss = true;
            state.failed_rate = matches!(error, AudioError::Format(_)).then_some(info.sample_rate);
            return SystemHealth::new(HealthState::Degraded, Some(SystemReason::StartFailed));
        }
        if change {
            state.restarts += 1;
        }
        state.after_loss = false;
        state.failed_rate = None;
        state.armed = true;
        state.silent_ms = 0;
        state.running = Some(Running { plan, info, output, base });
        SystemHealth::new(HealthState::Running, None)
    }

    /// Opens or closes the gate's excluded-app flag for system audio.
    fn set_excluded_active(&self, active: bool) {
        let gate = self.inner.parts.pipeline.gate();
        if gate.policy().excluded_app_audio != active {
            gate.set_policy(|policy| policy.excluded_app_audio = active);
        }
    }

    /// Destroys the running tap, if any. Returns whether one was running.
    fn release(&self, state: &mut State) -> bool {
        let Some(running) = state.running.take() else {
            return false;
        };
        let _ = self.inner.parts.pipeline.stop_device(&running.info.uid_hash);
        true
    }

    /// Runs ticks on `aftersight-system-audio` until the worker is dropped,
    /// then releases the tap.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the thread cannot be spawned.
    pub fn spawn(&self) -> Result<SystemWorker, AudioError> {
        self.inner.stopping.store(false, Ordering::SeqCst);
        let supervisor = self.clone();
        let thread = std::thread::Builder::new()
            .name("aftersight-system-audio".to_owned())
            .spawn(move || {
                let inner = &supervisor.inner;
                while !inner.stopping.load(Ordering::SeqCst) {
                    supervisor.tick();
                    inner.parts.wake.wait(inner.parts.config.tick);
                }
                let mut state = lock(&inner.state);
                supervisor.release(&mut state);
            })
            .map_err(|_| AudioError::Device("could not start the system-audio supervisor"))?;
        Ok(SystemWorker { supervisor: self.clone(), thread: Some(thread) })
    }
}

/// The supervisor thread. Dropping it stops the thread and destroys the tap.
pub struct SystemWorker {
    supervisor: SystemSupervisor,
    thread: Option<JoinHandle<()>>,
}

impl Drop for SystemWorker {
    fn drop(&mut self) {
        self.supervisor.inner.stopping.store(true, Ordering::SeqCst);
        self.supervisor.inner.parts.wake.notify();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One [`AudioSource`] for the pipeline from two: the system-audio device
/// ([`system_audio_device`]) goes to `system`, every other device to `mic`.
/// The streams stay separate end to end; nothing here mixes them.
pub struct SplitSource {
    /// Microphones.
    pub mic: Arc<dyn AudioSource>,
    /// System audio.
    pub system: Arc<dyn AudioSource>,
}

impl SplitSource {
    fn route(&self, device: &AudioDeviceId) -> &dyn AudioSource {
        if *device == system_audio_device() {
            self.system.as_ref()
        } else {
            self.mic.as_ref()
        }
    }
}

impl AudioSource for SplitSource {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        let mut devices = self.mic.list_devices();
        devices.extend(self.system.list_devices());
        devices
    }

    fn start(
        &self,
        device: &AudioDeviceId,
        sink: RingProducer,
        deadline: Instant,
    ) -> Result<(), AudioError> {
        self.route(device).start(device, sink, deadline)
    }

    fn stop(&self, device: &AudioDeviceId, deadline: Instant) -> Result<(), AudioError> {
        self.route(device).stop(device, deadline)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
#[path = "system_tests.rs"]
mod tests;
