//! Polls permissions and limits pipeline restarts.
//!
//! The poll calls [`PermissionSource::snapshot`]. It never requests Screen
//! Recording. A change is broadcast immediately. A restart is allowed at most
//! once per [`RESTART_INTERVAL`].

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aftersight_capture::{permission_effect, CaptureState, PermissionEffect};
use aftersight_core::CoreError;
use tokio::sync::broadcast;

use crate::source::{PermissionSnapshot, PermissionSource};

/// How often the monitor samples grants when no activation arrives.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Minimum gap between pipeline restarts caused by permission changes.
pub const RESTART_INTERVAL: Duration = Duration::from_secs(30);

/// One observed change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PermissionEvent {
    /// Sample before this poll.
    pub previous: PermissionSnapshot,
    /// Sample from this poll.
    pub current: PermissionSnapshot,
    /// How the capture state should move.
    pub effect: PermissionEffect,
    /// The supervisor should restart the pipeline.
    ///
    /// At most one event in a [`RESTART_INTERVAL`] window has this set.
    ///
    /// A restore that arrives inside the window is sampled again once the
    /// window opens, while Accessibility is still granted.
    pub restart: bool,
}

struct RestartGuard {
    gap: Duration,
    last: Option<Instant>,
}

impl RestartGuard {
    fn allow(&mut self, now: Instant) -> bool {
        if !self.ready(now) {
            return false;
        }
        self.last = Some(now);
        true
    }

    fn ready(&self, now: Instant) -> bool {
        self.last.is_none_or(|previous| now.saturating_duration_since(previous) >= self.gap)
    }
}

struct Wake {
    /// `true` asks the poll thread to exit. The flag is only read and written
    /// while `mutex` is held, so a stop cannot be missed between the check and
    /// the wait.
    mutex: Mutex<bool>,
    cv: Condvar,
}

/// Samples grants on a thread, on [`Self::note_activation`], and at
/// [`POLL_INTERVAL`].
pub struct PermissionMonitor {
    source: Arc<dyn PermissionSource>,
    state: Arc<dyn Fn() -> CaptureState + Send + Sync>,
    interval: Duration,
    last: Mutex<PermissionSnapshot>,
    guard: Mutex<RestartGuard>,
    /// An Accessibility restore arrived while a restart was still cooling down.
    deferred: Mutex<bool>,
    events: broadcast::Sender<PermissionEvent>,
    wake: Wake,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PermissionMonitor {
    /// A monitor with the production intervals.
    ///
    /// `state` is read on each sample. The source is only asked for a
    /// snapshot. This does not request Screen Recording.
    #[must_use]
    pub fn new(
        source: Arc<dyn PermissionSource>,
        state: Arc<dyn Fn() -> CaptureState + Send + Sync>,
    ) -> Arc<Self> {
        Self::with_timing(source, state, POLL_INTERVAL, RESTART_INTERVAL)
    }

    /// `poll_every` and `restart_gap` override the production intervals.
    #[must_use]
    pub fn with_timing(
        source: Arc<dyn PermissionSource>,
        state: Arc<dyn Fn() -> CaptureState + Send + Sync>,
        poll_every: Duration,
        restart_gap: Duration,
    ) -> Arc<Self> {
        let last = source.snapshot();
        let (events, _) = broadcast::channel(32);
        Arc::new(Self {
            source,
            state,
            interval: poll_every,
            last: Mutex::new(last),
            guard: Mutex::new(RestartGuard { gap: restart_gap, last: None }),
            deferred: Mutex::new(false),
            events,
            wake: Wake { mutex: Mutex::new(false), cv: Condvar::new() },
            thread: Mutex::new(None),
        })
    }

    /// Subscribes to changes. A slow receiver lags instead of stalling the poll.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<PermissionEvent> {
        self.events.subscribe()
    }

    /// Starts the poll thread.
    ///
    /// # Errors
    ///
    /// The operating system refused the thread.
    pub fn spawn(self: &Arc<Self>) -> Result<(), CoreError> {
        let monitor = Arc::clone(self);
        let handle = std::thread::Builder::new()
            .name("aftersight-permissions".to_owned())
            .spawn(move || monitor.run())
            .map_err(|_| CoreError::io("the permission monitor thread did not start"))?;
        *lock(&self.thread) = Some(handle);
        Ok(())
    }

    /// Samples immediately. The desktop app calls this when it becomes active.
    ///
    /// The poll thread also wakes so the next interval starts from this sample.
    pub fn note_activation(&self) {
        let _ = self.observe(Instant::now());
        self.wake.cv.notify_one();
    }

    /// Samples `now` against the current source and capture state.
    #[must_use]
    pub fn observe(&self, now: Instant) -> Option<PermissionEvent> {
        let current = self.source.snapshot();
        let changed = *lock(&self.last) != current;
        if !changed && !self.deferred_ready(now) {
            return None;
        }
        let previous = {
            let mut last = lock(&self.last);
            let previous = *last;
            *last = current;
            previous
        };
        let effect =
            permission_effect((self.state)(), current.screen_recording, current.accessibility);
        let restart = if effect.wants_restart() {
            let allowed = lock(&self.guard).allow(now);
            *lock(&self.deferred) = !allowed;
            allowed
        } else {
            *lock(&self.deferred) = false;
            false
        };
        if !changed && !restart {
            return None;
        }
        let event = PermissionEvent { previous, current, effect, restart };
        let _ = self.events.send(event);
        Some(event)
    }

    fn deferred_ready(&self, now: Instant) -> bool {
        *lock(&self.deferred) && lock(&self.guard).ready(now)
    }

    fn run(self: &Arc<Self>) {
        let mut stop = lock(&self.wake.mutex);
        while !*stop {
            let (guard, _timed_out) = self
                .wake
                .cv
                .wait_timeout(stop, self.interval)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stop = guard;
            if *stop {
                break;
            }
            drop(stop);
            let _ = self.observe(Instant::now());
            stop = lock(&self.wake.mutex);
        }
    }
}

impl Drop for PermissionMonitor {
    fn drop(&mut self) {
        *lock(&self.wake.mutex) = true;
        self.wake.cv.notify_one();
        if let Some(handle) = lock(&self.thread).take() {
            let _ = handle.join();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use aftersight_capture::{CaptureState, DegradeReason, PermissionEffect};

    use super::{PermissionMonitor, RESTART_INTERVAL};
    use crate::source::{PermissionSnapshot, ScriptPermissions};

    fn snap(screen_recording: bool, accessibility: bool) -> PermissionSnapshot {
        PermissionSnapshot { screen_recording, accessibility }
    }

    #[test]
    fn twenty_changes_in_two_seconds_restart_once() {
        let source = Arc::new(ScriptPermissions::new(snap(true, false)));
        let monitor = PermissionMonitor::with_timing(
            source.clone(),
            Arc::new(|| CaptureState::Degraded(DegradeReason::NoAx)),
            Duration::from_secs(3_600),
            RESTART_INTERVAL,
        );
        let started = Instant::now();
        let mut events = 0_u32;
        let mut restarts = 0_u32;
        for index in 0..20 {
            source.set(snap(true, index % 2 == 0));
            let Some(event) = monitor.observe(started + Duration::from_millis(index * 100)) else {
                continue;
            };
            events += 1;
            if event.restart {
                restarts += 1;
                assert_eq!(event.effect, PermissionEffect::AccessibilityRestored);
            }
        }
        assert_eq!(events, 20);
        assert_eq!(restarts, 1);
    }

    #[test]
    fn screen_recording_loss_does_not_restart() {
        let source = Arc::new(ScriptPermissions::new(snap(true, true)));
        let monitor = PermissionMonitor::new(source.clone(), Arc::new(|| CaptureState::Running));
        source.set(snap(false, true));
        let event = monitor.observe(Instant::now()).expect("change");
        assert_eq!(event.effect, PermissionEffect::FaultScreenRecording);
        assert!(!event.restart);
    }

    #[test]
    fn activation_samples_without_waiting_for_the_poll() {
        let source = Arc::new(ScriptPermissions::new(snap(true, true)));
        let monitor = PermissionMonitor::with_timing(
            source.clone(),
            Arc::new(|| CaptureState::Running),
            Duration::from_secs(3_600),
            RESTART_INTERVAL,
        );
        monitor.spawn().expect("thread");
        let mut events = monitor.subscribe();
        source.set(snap(true, false));
        monitor.note_activation();
        let event = events.try_recv().expect("activation sample");
        assert_eq!(event.effect, PermissionEffect::DegradeAccessibility);
        assert!(!event.restart);
    }

    #[test]
    fn deferred_restore_restarts_when_the_window_opens() {
        let source = Arc::new(ScriptPermissions::new(snap(true, false)));
        let gap = Duration::from_secs(30);
        let monitor = PermissionMonitor::with_timing(
            source.clone(),
            Arc::new(|| CaptureState::Degraded(DegradeReason::NoAx)),
            Duration::from_secs(3_600),
            gap,
        );
        let started = Instant::now();
        source.set(snap(true, true));
        assert!(monitor.observe(started).expect("first restore").restart);
        source.set(snap(true, false));
        let _ = monitor.observe(started + Duration::from_secs(1));
        source.set(snap(true, true));
        let denied = monitor.observe(started + Duration::from_secs(2)).expect("second restore");
        assert!(!denied.restart);
        assert!(monitor.observe(started + Duration::from_secs(29)).is_none());
        let later = monitor.observe(started + gap).expect("window open");
        assert!(later.restart);
        assert_eq!(later.effect, PermissionEffect::AccessibilityRestored);
    }
}
