//! User pause. The daemon wraps its system-state source with [`PauseGate`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// How long a pause may last when the caller sets a duration. One week.
pub const MAX_PAUSE_MINUTES: u32 = 10_080;

/// Pause state returned by the control routes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PauseStatus {
    /// Capture is held.
    pub paused: bool,
    /// Unix milliseconds when a timed hold ends. `None` means until resume.
    pub until_ms: Option<i64>,
}

/// Pause and resume. The pipeline reads the same flag before it grabs.
pub trait CaptureControl: Send + Sync {
    /// Holds capture. `minutes` is `1..=`[`MAX_PAUSE_MINUTES`] when set.
    fn pause(&self, minutes: Option<u32>, now_ms: i64);
    /// Clears a user hold. A locked screen stays locked.
    fn resume(&self);
    /// The hold, clearing it when a timed pause has elapsed.
    fn status(&self, now_ms: i64) -> PauseStatus;
}

struct Hold {
    paused: bool,
    until_ms: Option<i64>,
}

/// In-memory user pause shared by the API and the capture gate.
pub struct PauseGate {
    hold: Mutex<Hold>,
    resumes: AtomicU64,
}

impl PauseGate {
    /// Not paused.
    #[must_use]
    pub fn new() -> Self {
        Self {
            hold: Mutex::new(Hold { paused: false, until_ms: None }),
            resumes: AtomicU64::new(0),
        }
    }

    /// True while a user pause is in force at `now_ms`.
    #[must_use]
    pub fn is_held(&self, now_ms: i64) -> bool {
        self.status(now_ms).paused
    }

    /// How many times the user pressed resume. The daemon's audio
    /// supervisor clears an audio fault only when this changes: a fault
    /// needs an explicit action, never time alone.
    #[must_use]
    pub fn resumes(&self) -> u64 {
        self.resumes.load(Ordering::SeqCst)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Hold> {
        self.hold.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for PauseGate {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureControl for PauseGate {
    fn pause(&self, minutes: Option<u32>, now_ms: i64) {
        let mut hold = self.lock();
        hold.until_ms =
            minutes.map(|minutes| now_ms.saturating_add(i64::from(minutes).saturating_mul(60_000)));
        hold.paused = true;
    }

    fn resume(&self) {
        let mut hold = self.lock();
        hold.paused = false;
        hold.until_ms = None;
        self.resumes.fetch_add(1, Ordering::SeqCst);
    }

    fn status(&self, now_ms: i64) -> PauseStatus {
        let mut hold = self.lock();
        if hold.paused {
            if let Some(until) = hold.until_ms {
                if now_ms >= until {
                    hold.paused = false;
                    hold.until_ms = None;
                }
            }
        }
        PauseStatus { paused: hold.paused, until_ms: hold.until_ms }
    }
}

#[cfg(test)]
mod tests {
    use super::{CaptureControl, PauseGate};

    #[test]
    fn a_timed_hold_ends_and_an_open_hold_does_not() {
        let gate = PauseGate::new();
        gate.pause(Some(5), 1_000);
        assert!(gate.is_held(1_000));
        assert!(!gate.is_held(1_000 + 5 * 60_000));
        gate.pause(None, 2_000);
        assert!(gate.is_held(i64::MAX));
        gate.resume();
        assert!(!gate.is_held(2_000));
    }
}
