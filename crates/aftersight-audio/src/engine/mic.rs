//! Microphone supervisor: decides which input device runs, and when none may.
//!
//! Portable: the OS part is a [`MicPlatform`], so these rules are tested
//! with mocks on every platform. One tick, in order:
//!
//! 1. Audio disabled, or faulted until [`MicSupervisor::resume`]: the stream
//!    is stopped.
//! 2. Screen locked or capture paused: the stream is **stopped**, so the
//!    microphone is released and the macOS mic indicator turns off. Samples are
//!    not just discarded. This step reads no OS state, so it works even when
//!    Core Audio is wedged.
//! 3. Snapshot of permission, devices, and default input, from the control
//!    thread within 2 s. No answer: `Degraded(Wedged)`.
//! 4. Permission: only `Authorized` may start a stream, because opening an
//!    input while permission is undetermined makes macOS show the prompt, and
//!    the prompt belongs to the consent button. Never granted: `Stopped(NeedsConsent)`.
//!    Denied or restricted before any grant this run: `Faulted(PermissionDenied)`.
//!    Denied, restricted, or reset after a grant: stop and
//!    `Faulted(MicPlatform::lost_permission())`: `PermissionRevoked` on
//!    macOS, `PermissionDenied` on Windows.
//!    A start the OS refuses ([`AudioError::PermissionDenied`]; Windows
//!    returns `E_ACCESSDENIED` when "Let desktop apps access your
//!    microphone" is off) is `Faulted(PermissionDenied)` too.
//!    A revoked microphone keeps delivering silence, which counts as healthy
//!    audio, so permission is polled every tick.
//! 5. Device: the system default input, or a pinned device. None present:
//!    stop and `Degraded(NoDevice)`, for this device only.
//! 6. A different device (or a new format) than the one running: stop the
//!    old stream, start the new one (2 s each). The microphone stream restarts
//!    for a device change at most once per 10 s, whichever devices are
//!    involved (a burst of changes is one restart; the last state wins when the
//!    window ends). A failed start is retried on the same window. Starts after
//!    enable, unlock, unpause, or resume are not held back.
//!
//! Transitions are logged at info with the device's hash only, never its name
//! or UID.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{AudioDeviceId, AudioDeviceInfo, AudioError, AudioPipeline, AudioSystemState};
use aftersight_core::{Clock, HealthState};

/// At most one device-change restart of the stream in this window (ms).
pub const RESTART_GUARD_MS: i64 = 10_000;

/// Microphone permission, as the OS reports it without prompting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MicPermission {
    /// Never asked. Starting a stream now would show the prompt.
    NotDetermined,
    /// Blocked by policy (MDM, parental controls).
    Restricted,
    /// The user said no, or turned it off in System Settings.
    Denied,
    /// Granted.
    Authorized,
}

/// What the platform reports in one read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MicSnapshot {
    /// Microphone permission.
    pub permission: MicPermission,
    /// Input devices present now.
    pub devices: Vec<AudioDeviceInfo>,
    /// The system default input, when there is one.
    pub default_input: Option<AudioDeviceId>,
    /// Some process (this one included) has the default input running
    /// (`kAudioDevicePropertyDeviceIsRunningSomewhere`). `None` when unknown.
    pub default_input_running: Option<bool>,
}

/// The OS side of the supervisor.
pub trait MicPlatform: Send + Sync {
    /// Permission, devices, and default input. Never prompts. `None` when the
    /// OS did not answer by `deadline`.
    fn snapshot(&self, deadline: Instant) -> Option<MicSnapshot>;

    /// The fault when permission goes away after a grant this run. macOS:
    /// `PermissionRevoked` (the user withdrew a grant in System Settings).
    /// Windows overrides it with `PermissionDenied`: its privacy switch is
    /// the same setting whether it was off at start or turned off now, and
    /// its guidance (the `ms-settings:privacy-microphone` link) is the same.
    fn lost_permission(&self) -> MicReason {
        MicReason::PermissionRevoked
    }
}

/// Which input to capture.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MicTarget {
    /// Follow the system default input (when `AirPods` connect, switch to them).
    #[default]
    SystemDefault,
    /// One device only; when it is absent the microphone is `Degraded(NoDevice)`.
    Pinned(AudioDeviceId),
}

/// Why the microphone is not plainly running.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MicReason {
    /// Audio capture is off in settings.
    Disabled,
    /// Permission was never granted; the consent flow asks.
    NeedsConsent,
    /// The user paused capture.
    Paused,
    /// The screen is locked.
    Locked,
    /// Permission was withdrawn. Stays until [`MicSupervisor::resume`].
    PermissionRevoked,
    /// The OS denies microphone access (never granted this run, or the
    /// device refused to open). Stays until [`MicSupervisor::resume`].
    PermissionDenied,
    /// The device to capture is not present.
    NoDevice,
    /// The device would not start; retried at most once per 10 s.
    StartFailed,
    /// A device change is waiting for the 10 s restart window.
    RestartDeferred,
    /// The OS did not answer within 2 s.
    Wedged,
}

/// Microphone health, separate from screen-capture health.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MicHealth {
    /// State, in the daemon's vocabulary.
    pub state: HealthState,
    /// Why, when not running.
    pub reason: Option<MicReason>,
    /// The device running, or the one missing.
    pub device: Option<AudioDeviceId>,
}

impl MicHealth {
    const fn new(
        state: HealthState,
        reason: Option<MicReason>,
        device: Option<AudioDeviceId>,
    ) -> Self {
        Self { state, reason, device }
    }
}

/// Timings.
#[derive(Clone, Copy, Debug)]
pub struct MicConfig {
    /// Restart window for the stream (ms).
    pub restart_guard_ms: i64,
    /// Longest wait between ticks when nothing wakes the supervisor.
    pub tick: Duration,
    /// Deadline for one OS read.
    pub os_timeout: Duration,
}

impl Default for MicConfig {
    fn default() -> Self {
        Self {
            restart_guard_ms: RESTART_GUARD_MS,
            tick: Duration::from_millis(250),
            os_timeout: Duration::from_secs(2),
        }
    }
}

/// Wakes the supervisor early: device listeners, pause, and lock call it.
#[derive(Debug, Default)]
pub struct Wake {
    pending: Mutex<bool>,
    signal: Condvar,
}

impl Wake {
    /// Asks for a tick now. Cheap; safe from any thread except the audio
    /// callback.
    pub fn notify(&self) {
        *lock(&self.pending) = true;
        self.signal.notify_all();
    }

    /// Asks for a tick without ever waiting on a lock: for OS callbacks
    /// that must not block (Windows `IMMNotificationClient`). When the lock
    /// is busy the supervisor is between ticks and its next timed tick (at
    /// most [`MicConfig::tick`] away) sees the change anyway. Returns whether
    /// the wake was posted.
    pub fn try_notify(&self) -> bool {
        let Ok(mut pending) = self.pending.try_lock() else {
            return false;
        };
        *pending = true;
        drop(pending);
        self.signal.notify_all();
        true
    }

    /// Waits for a wake or `timeout`, and clears it. True when woken (the
    /// supervisors' tick; also how the live tests see an OS callback land).
    pub fn wait(&self, timeout: Duration) -> bool {
        let pending = lock(&self.pending);
        let (mut pending, _) = self
            .signal
            .wait_timeout_while(pending, timeout, |pending| !*pending)
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut *pending, false)
    }
}

/// What the supervisor needs.
pub struct MicParts {
    /// The audio pipeline the stream feeds.
    pub pipeline: AudioPipeline,
    /// Permission and devices.
    pub platform: Arc<dyn MicPlatform>,
    /// Pause and lock.
    pub system: Arc<dyn AudioSystemState>,
    /// Wall clock for the restart window.
    pub clock: Arc<dyn Clock>,
    /// Shared with the platform's device listeners.
    pub wake: Arc<Wake>,
    /// Timings.
    pub config: MicConfig,
}

#[derive(Clone, Copy)]
struct Wanted {
    enabled: bool,
    target: MicTarget,
    resume: bool,
}

struct State {
    running: Option<AudioDeviceInfo>,
    /// The last device-change restart or failed start (ms).
    last_restart: Option<i64>,
    /// The last stream ended because its device went away or failed.
    after_loss: bool,
    ever_authorized: bool,
    faulted: Option<MicReason>,
    restarts: u64,
}

struct Inner {
    parts: MicParts,
    wanted: Mutex<Wanted>,
    state: Mutex<State>,
    health: Mutex<MicHealth>,
    stopping: AtomicBool,
}

/// The microphone supervisor. Clones share it.
#[derive(Clone)]
pub struct MicSupervisor {
    inner: Arc<Inner>,
}

impl MicSupervisor {
    /// A supervisor with audio disabled.
    #[must_use]
    pub fn new(parts: MicParts) -> Self {
        Self {
            inner: Arc::new(Inner {
                parts,
                wanted: Mutex::new(Wanted {
                    enabled: false,
                    target: MicTarget::SystemDefault,
                    resume: false,
                }),
                state: Mutex::new(State {
                    running: None,
                    last_restart: None,
                    after_loss: false,
                    ever_authorized: false,
                    faulted: None,
                    restarts: 0,
                }),
                health: Mutex::new(MicHealth::new(
                    HealthState::Stopped,
                    Some(MicReason::Disabled),
                    None,
                )),
                stopping: AtomicBool::new(false),
            }),
        }
    }

    /// Turns audio capture on or off (the daemon calls this once audio is
    /// enabled and consented). Takes effect at the next tick, which this wakes.
    pub fn set_enabled(&self, enabled: bool) {
        lock(&self.inner.wanted).enabled = enabled;
        self.inner.parts.wake.notify();
    }

    /// Chooses the input to capture.
    pub fn set_target(&self, target: MicTarget) {
        lock(&self.inner.wanted).target = target;
        self.inner.parts.wake.notify();
    }

    /// Clears a fault (the user re-granted permission and pressed resume).
    pub fn resume(&self) {
        lock(&self.inner.wanted).resume = true;
        self.inner.parts.wake.notify();
    }

    /// Current health. Never waits for the OS.
    #[must_use]
    pub fn health(&self) -> MicHealth {
        *lock(&self.inner.health)
    }

    /// Device-change restarts made so far.
    #[must_use]
    pub fn restarts(&self) -> u64 {
        lock(&self.inner.state).restarts
    }

    /// One pass of the rules in the module docs.
    pub fn tick(&self) {
        // The wish is read under the state lock: a tick that waited for
        // another one acts on the latest wish, never on one read before it
        // waited (a concurrent off-then-on would otherwise end off).
        let mut state = lock(&self.inner.state);
        let wanted = {
            let mut wanted = lock(&self.inner.wanted);
            let copy = *wanted;
            wanted.resume = false;
            copy
        };
        let health = self.decide(&mut state, wanted);
        let previous = std::mem::replace(&mut *lock(&self.inner.health), health);
        if previous != health {
            // The hash only: device names often hold a person's name.
            tracing::info!(
                state = ?health.state,
                reason = ?health.reason,
                device = ?health.device,
                restarts = state.restarts,
                "microphone"
            );
        }
    }

    fn decide(&self, state: &mut State, wanted: Wanted) -> MicHealth {
        let parts = &self.inner.parts;
        if wanted.resume {
            state.faulted = None;
        }
        if !wanted.enabled {
            self.release(state);
            return MicHealth::new(HealthState::Stopped, Some(MicReason::Disabled), None);
        }
        if let Some(reason) = state.faulted {
            self.release(state);
            return MicHealth::new(HealthState::Faulted, Some(reason), None);
        }
        // Privacy first, from our own flags only.
        if parts.system.is_screen_locked() {
            self.release(state);
            return MicHealth::new(HealthState::Paused, Some(MicReason::Locked), None);
        }
        if parts.system.is_paused() {
            self.release(state);
            return MicHealth::new(HealthState::Paused, Some(MicReason::Paused), None);
        }
        let Some(snapshot) = parts.platform.snapshot(Instant::now() + parts.config.os_timeout)
        else {
            let device = state.running.as_ref().map(|info| info.uid_hash);
            return MicHealth::new(HealthState::Degraded, Some(MicReason::Wedged), device);
        };
        match snapshot.permission {
            MicPermission::Authorized => state.ever_authorized = true,
            MicPermission::NotDetermined if !state.ever_authorized => {
                self.release(state);
                return MicHealth::new(HealthState::Stopped, Some(MicReason::NeedsConsent), None);
            }
            MicPermission::Denied | MicPermission::Restricted if !state.ever_authorized => {
                self.release(state);
                state.faulted = Some(MicReason::PermissionDenied);
                return MicHealth::new(
                    HealthState::Faulted,
                    Some(MicReason::PermissionDenied),
                    None,
                );
            }
            MicPermission::NotDetermined | MicPermission::Denied | MicPermission::Restricted => {
                self.release(state);
                let reason = parts.platform.lost_permission();
                state.faulted = Some(reason);
                return MicHealth::new(HealthState::Faulted, Some(reason), None);
            }
        }
        let find =
            |id: AudioDeviceId| snapshot.devices.iter().find(|info| info.uid_hash == id).cloned();
        let wanted_device = match wanted.target {
            MicTarget::SystemDefault => snapshot.default_input.and_then(find),
            MicTarget::Pinned(id) => find(id),
        };
        let Some(device) = wanted_device else {
            if self.release(state) {
                state.after_loss = true;
            }
            let missing = match wanted.target {
                MicTarget::Pinned(id) => Some(id),
                MicTarget::SystemDefault => None,
            };
            return MicHealth::new(HealthState::Degraded, Some(MicReason::NoDevice), missing);
        };
        if state.running.as_ref() == Some(&device) {
            return MicHealth::new(HealthState::Running, None, Some(device.uid_hash));
        }
        let change = state.running.is_some() || state.after_loss;
        let now = parts.clock.now_ms();
        if change {
            let recent = state
                .last_restart
                .is_some_and(|last| now.saturating_sub(last) < parts.config.restart_guard_ms);
            if recent {
                // Keep the old stream while its device is still there.
                let gone = state.running.as_ref().is_some_and(|old| {
                    !snapshot.devices.iter().any(|info| info.uid_hash == old.uid_hash)
                });
                if gone && self.release(state) {
                    state.after_loss = true;
                }
                return MicHealth::new(
                    HealthState::Degraded,
                    Some(MicReason::RestartDeferred),
                    Some(device.uid_hash),
                );
            }
        }
        self.start(state, device, change, now)
    }

    /// Stops the old stream and starts `device`.
    fn start(
        &self,
        state: &mut State,
        device: AudioDeviceInfo,
        change: bool,
        now: i64,
    ) -> MicHealth {
        self.release(state);
        if change {
            state.last_restart = Some(now);
        }
        let id = device.uid_hash;
        let started = self.inner.parts.pipeline.start_device(&device);
        if started == Err(AudioError::PermissionDenied) {
            state.faulted = Some(MicReason::PermissionDenied);
            return MicHealth::new(HealthState::Faulted, Some(MicReason::PermissionDenied), None);
        }
        if started.is_err() {
            state.last_restart = Some(now);
            state.after_loss = true;
            return MicHealth::new(HealthState::Degraded, Some(MicReason::StartFailed), Some(id));
        }
        if change {
            state.restarts += 1;
        }
        state.after_loss = false;
        state.running = Some(device);
        MicHealth::new(HealthState::Running, None, Some(id))
    }

    /// Stops the running stream, if any. Returns whether one was running.
    fn release(&self, state: &mut State) -> bool {
        let Some(old) = state.running.take() else {
            return false;
        };
        // The pipeline forgets the device even when the stop times out; the
        // control thread still closes it when it can.
        let _ = self.inner.parts.pipeline.stop_device(&old.uid_hash);
        true
    }

    /// Runs ticks on `aftersight-mic` until the worker is dropped, then
    /// releases the microphone.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the thread cannot be spawned.
    pub fn spawn(&self) -> Result<MicWorker, AudioError> {
        self.inner.stopping.store(false, Ordering::SeqCst);
        let supervisor = self.clone();
        let thread = std::thread::Builder::new()
            .name("aftersight-mic".to_owned())
            .spawn(move || {
                let inner = &supervisor.inner;
                while !inner.stopping.load(Ordering::SeqCst) {
                    supervisor.tick();
                    inner.parts.wake.wait(inner.parts.config.tick);
                }
                let mut state = lock(&inner.state);
                supervisor.release(&mut state);
            })
            .map_err(|_| AudioError::Device("could not start the microphone supervisor"))?;
        Ok(MicWorker { supervisor: self.clone(), thread: Some(thread) })
    }
}

/// The supervisor thread. Dropping it stops the thread and the stream.
pub struct MicWorker {
    supervisor: MicSupervisor,
    thread: Option<JoinHandle<()>>,
}

impl Drop for MicWorker {
    fn drop(&mut self) {
        self.supervisor.inner.stopping.store(true, Ordering::SeqCst);
        self.supervisor.inner.parts.wake.notify();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use crate::mock::{CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState};
    use crate::{AudioEvent, AudioParts, DeviceChange, DeviceKind, PipelineConfig, VadFactory};
    use aftersight_core::TestClock;

    use super::*;

    struct FakePlatform {
        snapshot: Mutex<Option<MicSnapshot>>,
        source: Arc<MockAudioSource>,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl MicPlatform for FakePlatform {
        fn snapshot(&self, _deadline: Instant) -> Option<MicSnapshot> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            lock(&self.snapshot).clone()
        }
    }

    struct Rig {
        mic: MicSupervisor,
        source: Arc<MockAudioSource>,
        platform: Arc<FakePlatform>,
        system: Arc<MockSystemState>,
        clock: Arc<TestClock>,
        events: tokio::sync::broadcast::Receiver<AudioEvent>,
    }

    fn built_in() -> AudioDeviceInfo {
        MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, 48_000, 1)
    }

    fn airpods() -> AudioDeviceInfo {
        MockAudioSource::device("AA-BB-CC-DD-EE-FF:input", DeviceKind::Mic, 24_000, 1)
    }

    fn usb() -> AudioDeviceInfo {
        MockAudioSource::device("AppleUSBAudioEngine:Mic:1", DeviceKind::Mic, 44_100, 2)
    }

    impl Rig {
        fn new() -> Self {
            let source = Arc::new(MockAudioSource::new(Vec::new()));
            let system = Arc::new(MockSystemState::default());
            let clock = Arc::new(TestClock::new(1_700_000_000_000));
            let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
            let pipeline = AudioPipeline::new(AudioParts {
                source: source.clone(),
                vad,
                stt: Arc::new(CannedStt::new(&["x"])),
                diarizer: None,
                gate: crate::AudioGate::always(system.clone()),
                store: Arc::new(MockAudioStore::default()),
                clock: clock.clone(),
                config: PipelineConfig::default(),
            });
            let events = pipeline.subscribe();
            let platform = Arc::new(FakePlatform {
                snapshot: Mutex::new(None),
                source: source.clone(),
                reads: std::sync::atomic::AtomicUsize::new(0),
            });
            let mic = MicSupervisor::new(MicParts {
                pipeline,
                platform: platform.clone(),
                system: system.clone(),
                clock: clock.clone(),
                wake: Arc::new(Wake::default()),
                config: MicConfig::default(),
            });
            let rig = Self { mic, source, platform, system, clock, events };
            rig.devices(MicPermission::Authorized, &[built_in()], Some(&built_in()));
            rig
        }

        fn devices(
            &self,
            permission: MicPermission,
            devices: &[AudioDeviceInfo],
            default: Option<&AudioDeviceInfo>,
        ) {
            self.platform.source.set_devices(devices.to_vec());
            *lock(&self.platform.snapshot) = Some(MicSnapshot {
                permission,
                devices: devices.to_vec(),
                default_input: default.map(|info| info.uid_hash),
                default_input_running: None,
            });
        }

        fn permission(&self, permission: MicPermission) {
            if let Some(snapshot) = lock(&self.platform.snapshot).as_mut() {
                snapshot.permission = permission;
            }
        }

        fn at(&self, seconds: i64) {
            self.at_ms(seconds * 1_000);
        }

        fn at_ms(&self, ms: i64) {
            let target = 1_700_000_000_000 + ms;
            self.clock.advance(target - self.clock.now_ms());
            self.mic.tick();
        }

        /// Ticks at `ms` and returns the devices started by that tick.
        fn starts_at_ms(&mut self, ms: i64) -> Vec<AudioDeviceId> {
            self.at_ms(ms);
            self.changes()
                .into_iter()
                .filter(|(_, change)| *change == DeviceChange::Started)
                .map(|(device, _)| device)
                .collect()
        }

        fn state(&self) -> (HealthState, Option<MicReason>) {
            let health = self.mic.health();
            (health.state, health.reason)
        }

        fn started(&self) -> Vec<AudioDeviceId> {
            [built_in(), airpods(), usb()]
                .iter()
                .map(|info| info.uid_hash)
                .filter(|id| self.source.is_started(id))
                .collect()
        }

        fn changes(&mut self) -> Vec<(AudioDeviceId, DeviceChange)> {
            std::iter::from_fn(|| self.events.try_recv().ok())
                .filter_map(|event| match event {
                    AudioEvent::DeviceChanged { device, change } => Some((device, change)),
                    _ => None,
                })
                .collect()
        }
    }

    #[test]
    fn nothing_starts_until_audio_is_enabled() {
        let rig = Rig::new();
        rig.at(0);
        assert_eq!(rig.state(), (HealthState::Stopped, Some(MicReason::Disabled)));
        assert_eq!(rig.started().len(), 0);
        assert_eq!(
            rig.platform.reads.load(Ordering::SeqCst),
            0,
            "disabled audio reads no OS state"
        );
    }

    #[test]
    fn undetermined_permission_never_opens_the_microphone() {
        // Opening an input now would make macOS show the prompt.
        let rig = Rig::new();
        rig.permission(MicPermission::NotDetermined);
        rig.mic.set_enabled(true);
        for second in 0..30 {
            rig.at(second);
        }
        assert_eq!(rig.state(), (HealthState::Stopped, Some(MicReason::NeedsConsent)));
        assert_eq!(rig.started().len(), 0);
        // The consent button grants it: capture starts.
        rig.permission(MicPermission::Authorized);
        rig.at(31);
        assert_eq!(rig.state(), (HealthState::Running, None));
        assert_eq!(rig.started(), [built_in().uid_hash]);
    }

    #[test]
    fn the_default_input_runs_and_a_new_default_replaces_it() {
        let mut rig = Rig::new();
        rig.mic.set_enabled(true);
        rig.at(0);
        assert_eq!(rig.started(), [built_in().uid_hash]);
        // AirPods connect and become the default.
        rig.devices(MicPermission::Authorized, &[built_in(), airpods()], Some(&airpods()));
        rig.at(1);
        assert_eq!(rig.started(), [airpods().uid_hash]);
        assert_eq!(rig.mic.health().device, Some(airpods().uid_hash));
        assert_eq!(
            rig.changes(),
            [
                (built_in().uid_hash, DeviceChange::Started),
                (built_in().uid_hash, DeviceChange::Stopped),
                (airpods().uid_hash, DeviceChange::Started),
            ]
        );
        assert_eq!(rig.mic.restarts(), 1);
    }

    #[test]
    fn twenty_device_changes_in_two_seconds_make_at_most_one_restart() {
        let mut rig = Rig::new();
        rig.mic.set_enabled(true);
        rig.at(0);
        let _ = rig.changes();
        let all = [built_in(), airpods(), usb()];
        // AirPods and a USB mic fight over the default: 20 changes, 100 ms apart.
        let mut restarts_in_burst = 0;
        for event in 1..=20 {
            let default = match event % 3 {
                0 => built_in(),
                1 => airpods(),
                _ => usb(),
            };
            rig.devices(MicPermission::Authorized, &all, Some(&default));
            restarts_in_burst += rig.starts_at_ms(60_000 + event * 100).len();
        }
        assert_eq!(restarts_in_burst, 1, "one restart for the whole burst");
        assert_eq!(rig.state(), (HealthState::Degraded, Some(MicReason::RestartDeferred)));
        assert_eq!(rig.started().len(), 1, "a stream keeps running through the burst");
        // The window ends: the last default (event 20 -> USB) runs, once.
        let mut later = Vec::new();
        for ms in (62_100..=72_000).step_by(100) {
            later.extend(rig.starts_at_ms(ms));
        }
        assert_eq!(later, [usb().uid_hash]);
        assert_eq!(rig.started(), [usb().uid_hash]);
        assert_eq!(rig.state(), (HealthState::Running, None));
        assert_eq!(rig.mic.restarts(), 2);
    }

    #[test]
    fn flapping_for_a_minute_restarts_the_stream_at_most_once_per_ten_seconds() {
        let mut rig = Rig::new();
        rig.mic.set_enabled(true);
        let both = [built_in(), airpods()];
        rig.at(0);
        let _ = rig.changes();
        let mut starts: Vec<i64> = Vec::new();
        for second in 1..=60 {
            let default = if second % 2 == 1 { airpods() } else { built_in() };
            rig.devices(MicPermission::Authorized, &both, Some(&default));
            if !rig.starts_at_ms(second * 1_000).is_empty() {
                starts.push(second);
            }
        }
        assert!(starts.windows(2).all(|pair| pair[1] - pair[0] >= 10), "restarts at {starts:?}");
        assert!((5..=7).contains(&starts.len()), "restarts at {starts:?}");
    }

    #[test]
    fn plugging_in_a_device_that_is_not_the_default_changes_nothing() {
        let mut rig = Rig::new();
        rig.mic.set_enabled(true);
        rig.at(0);
        let _ = rig.changes();
        rig.devices(MicPermission::Authorized, &[built_in(), usb()], Some(&built_in()));
        rig.at(1);
        rig.devices(MicPermission::Authorized, &[built_in()], Some(&built_in()));
        rig.at(2);
        assert_eq!(rig.changes(), [], "no restart for a device nobody captures");
        assert_eq!(rig.started(), [built_in().uid_hash]);
    }

    #[test]
    fn unplugging_the_default_device_moves_to_the_new_default() {
        let mut rig = Rig::new();
        rig.devices(MicPermission::Authorized, &[built_in(), usb()], Some(&usb()));
        rig.mic.set_enabled(true);
        rig.at(0);
        assert_eq!(rig.started(), [usb().uid_hash]);
        let _ = rig.changes();
        // Unplugged: macOS makes the built-in mic the default.
        rig.devices(MicPermission::Authorized, &[built_in()], Some(&built_in()));
        rig.at(30);
        assert_eq!(rig.started(), [built_in().uid_hash]);
        assert_eq!(
            rig.changes(),
            [(usb().uid_hash, DeviceChange::Stopped), (built_in().uid_hash, DeviceChange::Started)]
        );
    }

    #[test]
    fn the_guard_holds_the_stream_for_ten_seconds_after_a_change() {
        let rig = Rig::new();
        rig.mic.set_enabled(true);
        let both = [built_in(), airpods()];
        rig.at(0); // first start: not a change, opens no window
        rig.devices(MicPermission::Authorized, &both, Some(&airpods()));
        rig.at(1); // change: AirPods start, window until 11
        assert_eq!(rig.started(), [airpods().uid_hash]);
        rig.devices(MicPermission::Authorized, &both, Some(&built_in()));
        rig.at(2);
        assert_eq!(rig.state(), (HealthState::Degraded, Some(MicReason::RestartDeferred)));
        assert_eq!(rig.started(), [airpods().uid_hash], "the old stream keeps running meanwhile");
        rig.at(10);
        assert_eq!(rig.started(), [airpods().uid_hash]);
        rig.at(11);
        assert_eq!(rig.started(), [built_in().uid_hash]);
        assert_eq!(rig.state(), (HealthState::Running, None));
    }

    #[test]
    fn an_unplugged_pinned_device_is_degraded_not_a_crash() {
        let rig = Rig::new();
        rig.devices(MicPermission::Authorized, &[built_in(), usb()], Some(&built_in()));
        rig.mic.set_target(MicTarget::Pinned(usb().uid_hash));
        rig.mic.set_enabled(true);
        rig.at(0);
        assert_eq!(rig.started(), [usb().uid_hash]);
        // Unplugged.
        rig.devices(MicPermission::Authorized, &[built_in()], Some(&built_in()));
        rig.at(20);
        assert_eq!(rig.state(), (HealthState::Degraded, Some(MicReason::NoDevice)));
        assert_eq!(rig.mic.health().device, Some(usb().uid_hash));
        assert!(
            rig.started().is_empty(),
            "the pinned device is released and nothing else is opened"
        );
        // Plugged back in.
        rig.devices(MicPermission::Authorized, &[built_in(), usb()], Some(&built_in()));
        rig.at(40);
        assert_eq!(rig.started(), [usb().uid_hash]);
        assert_eq!(rig.state(), (HealthState::Running, None));
    }

    #[test]
    fn no_input_device_at_all_is_degraded() {
        let rig = Rig::new();
        rig.devices(MicPermission::Authorized, &[], None);
        rig.mic.set_enabled(true);
        rig.at(0);
        assert_eq!(rig.state(), (HealthState::Degraded, Some(MicReason::NoDevice)));
    }

    #[test]
    fn locking_or_pausing_stops_the_stream_and_releases_the_microphone() {
        let mut rig = Rig::new();
        rig.mic.set_enabled(true);
        rig.at(0);
        assert_eq!(rig.started(), [built_in().uid_hash]);
        let _ = rig.changes();

        rig.system.set_locked(true);
        rig.at(1);
        assert_eq!(rig.started().len(), 0, "locked: the stream is stopped, not just muted");
        assert_eq!(rig.state(), (HealthState::Paused, Some(MicReason::Locked)));
        assert_eq!(rig.changes(), [(built_in().uid_hash, DeviceChange::Stopped)]);
        rig.system.set_locked(false);
        rig.at(2); // unlock restarts at once: not a device change
        assert_eq!(rig.started(), [built_in().uid_hash]);

        rig.system.set_paused(true);
        rig.at(3);
        assert_eq!(rig.started().len(), 0);
        assert_eq!(rig.state(), (HealthState::Paused, Some(MicReason::Paused)));
        rig.system.set_paused(false);
        rig.at(4);
        assert_eq!(rig.started(), [built_in().uid_hash]);
    }

    #[test]
    fn locking_stops_the_stream_even_when_the_os_is_wedged() {
        let rig = Rig::new();
        rig.mic.set_enabled(true);
        rig.at(0);
        *lock(&rig.platform.snapshot) = None; // Core Audio stops answering
        rig.at(1);
        assert_eq!(rig.state(), (HealthState::Degraded, Some(MicReason::Wedged)));
        assert_eq!(
            rig.started(),
            [built_in().uid_hash],
            "a wedge alone does not drop a working stream"
        );
        rig.system.set_locked(true);
        rig.at(2);
        assert_eq!(rig.started().len(), 0);
    }

    #[test]
    fn revoked_permission_faults_the_microphone_until_resume() {
        let rig = Rig::new();
        rig.mic.set_enabled(true);
        rig.at(0);
        rig.permission(MicPermission::Denied);
        rig.at(1);
        assert_eq!(rig.state(), (HealthState::Faulted, Some(MicReason::PermissionRevoked)));
        assert_eq!(rig.started().len(), 0);
        // Granted again: still faulted until the user resumes.
        rig.permission(MicPermission::Authorized);
        rig.at(2);
        assert_eq!(rig.state(), (HealthState::Faulted, Some(MicReason::PermissionRevoked)));
        assert_eq!(rig.started().len(), 0);
        rig.mic.resume();
        rig.at(3);
        assert_eq!(rig.state(), (HealthState::Running, None));
    }

    #[test]
    fn try_notify_wakes_a_waiter_without_blocking() {
        let wake = Arc::new(Wake::default());
        let waiter = Arc::clone(&wake);
        let started = Instant::now();
        let thread = std::thread::spawn(move || waiter.wait(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(50));
        while !wake.try_notify() {}
        assert!(thread.join().unwrap(), "the waiter timed out instead of waking");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn permission_denied_before_any_grant_faults_as_denied() {
        let rig = Rig::new();
        rig.permission(MicPermission::Denied);
        rig.mic.set_enabled(true);
        rig.at(0);
        assert_eq!(rig.state(), (HealthState::Faulted, Some(MicReason::PermissionDenied)));
        assert_eq!(rig.started().len(), 0);
        rig.permission(MicPermission::Authorized);
        rig.at(1);
        assert_eq!(rig.state(), (HealthState::Faulted, Some(MicReason::PermissionDenied)));
        rig.mic.resume();
        rig.at(2);
        assert_eq!(rig.state(), (HealthState::Running, None));
    }

    #[test]
    fn a_start_the_os_refuses_faults_as_denied_and_is_not_retried() {
        // Windows: "Let desktop apps access your microphone" off makes the
        // activation fail with E_ACCESSDENIED although no permission API
        // said so.
        let rig = Rig::new();
        rig.mic.set_enabled(true);
        rig.source.deny_next_start();
        rig.at(0);
        assert_eq!(rig.state(), (HealthState::Faulted, Some(MicReason::PermissionDenied)));
        for second in 1..30 {
            rig.at(second);
        }
        assert_eq!(rig.state(), (HealthState::Faulted, Some(MicReason::PermissionDenied)));
        assert_eq!(rig.started().len(), 0, "a denied device is not retried until resume");
        rig.mic.resume();
        rig.at(31);
        assert_eq!(rig.state(), (HealthState::Running, None));
    }

    #[test]
    fn a_reset_permission_after_a_grant_is_a_revocation() {
        let rig = Rig::new();
        rig.mic.set_enabled(true);
        rig.at(0);
        rig.permission(MicPermission::NotDetermined); // tccutil reset
        rig.at(1);
        assert_eq!(rig.state(), (HealthState::Faulted, Some(MicReason::PermissionRevoked)));
        assert_eq!(rig.started().len(), 0);
    }

    #[test]
    fn a_device_that_will_not_start_is_retried_once_per_window() {
        let rig = Rig::new();
        rig.mic.set_enabled(true);
        rig.source.fail_next_start();
        rig.at(0);
        assert_eq!(rig.state(), (HealthState::Degraded, Some(MicReason::StartFailed)));
        rig.at(5);
        assert_eq!(rig.state(), (HealthState::Degraded, Some(MicReason::RestartDeferred)));
        rig.at(10);
        assert_eq!(rig.state(), (HealthState::Running, None));
    }

    #[test]
    fn the_worker_follows_wakes_and_releases_the_microphone_on_drop() {
        let rig = Rig::new();
        let worker = rig.mic.spawn().unwrap();
        rig.mic.set_enabled(true);
        let wait = |what: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(5);
            while !what() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(what());
        };
        wait(&|| rig.started() == [built_in().uid_hash]);
        rig.system.set_locked(true);
        rig.mic.inner.parts.wake.notify();
        wait(&|| rig.started().is_empty());
        rig.system.set_locked(false);
        rig.mic.inner.parts.wake.notify();
        wait(&|| rig.started() == [built_in().uid_hash]);
        drop(worker);
        assert_eq!(rig.started().len(), 0, "dropping the worker releases the microphone");
    }
}
