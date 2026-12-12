//! Per-device health. Silence is not failure: a device delivering all-zero
//! buffers is `Healthy`. A started device that delivers no buffers at all
//! for [`STALL_AFTER_MS`] is `Stalled`.

/// No buffers for this long while started means `Stalled`.
pub const STALL_AFTER_MS: i64 = 10_000;

/// A device's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    /// Not started.
    Stopped,
    /// Started and delivering buffers (silent ones count).
    Healthy,
    /// Started, and no buffer for [`STALL_AFTER_MS`].
    Stalled,
}

/// Health for one device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceHealth {
    /// Current state.
    pub state: DeviceState,
    /// When the device was started, Unix milliseconds.
    pub started_at: Option<i64>,
    /// When the pipeline last saw a new buffer, Unix milliseconds.
    pub last_buffer_at: Option<i64>,
    /// When a chunk from this device was last stored, Unix milliseconds.
    pub last_chunk_persisted_at: Option<i64>,
    /// Native samples overwritten before they were read, in total.
    pub overruns: u64,
}

impl Default for DeviceHealth {
    fn default() -> Self {
        Self {
            state: DeviceState::Stopped,
            started_at: None,
            last_buffer_at: None,
            last_chunk_persisted_at: None,
            overruns: 0,
        }
    }
}

/// A state change worth an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transition {
    Stalled,
    Recovered,
}

pub(crate) struct HealthTracker {
    pub(crate) health: DeviceHealth,
    seen_callbacks: u64,
}

impl HealthTracker {
    pub(crate) fn started(now: i64) -> Self {
        Self {
            health: DeviceHealth {
                state: DeviceState::Healthy,
                started_at: Some(now),
                ..DeviceHealth::default()
            },
            seen_callbacks: 0,
        }
    }

    /// Updates from the ring's callback count at `now`.
    pub(crate) fn observe(&mut self, callbacks: u64, now: i64) -> Option<Transition> {
        if callbacks != self.seen_callbacks {
            self.seen_callbacks = callbacks;
            self.health.last_buffer_at = Some(now);
            if self.health.state == DeviceState::Stalled {
                self.health.state = DeviceState::Healthy;
                return Some(Transition::Recovered);
            }
            return None;
        }
        let since = self.health.last_buffer_at.or(self.health.started_at)?;
        if self.health.state == DeviceState::Healthy && now - since >= STALL_AFTER_MS {
            self.health.state = DeviceState::Stalled;
            return Some(Transition::Stalled);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_keep_a_device_healthy_and_their_absence_stalls_it() {
        let mut tracker = HealthTracker::started(0);
        assert_eq!(tracker.observe(1, 1_000), None);
        assert_eq!(tracker.observe(1, 10_999), None);
        assert_eq!(tracker.observe(1, 11_000), Some(Transition::Stalled));
        assert_eq!(tracker.observe(1, 30_000), None, "one event per stall");
        assert_eq!(tracker.observe(2, 30_010), Some(Transition::Recovered));
        assert_eq!(tracker.health.state, DeviceState::Healthy);
    }

    #[test]
    fn a_device_that_never_delivers_stalls_from_its_start() {
        let mut tracker = HealthTracker::started(5_000);
        assert_eq!(tracker.observe(0, 14_999), None);
        assert_eq!(tracker.observe(0, 15_000), Some(Transition::Stalled));
    }
}
