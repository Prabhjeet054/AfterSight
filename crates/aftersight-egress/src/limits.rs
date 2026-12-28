//! Backstops: a request rate per purpose and a global bytes-per-hour ceiling.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::purpose::Purpose;

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_hours(1);

/// Requests per purpose in a sliding minute.
#[derive(Default)]
pub(crate) struct RateLimiter {
    windows: Mutex<HashMap<Purpose, VecDeque<Instant>>>,
}

impl RateLimiter {
    /// Takes one slot for `purpose`, or `false` when the minute is full.
    pub(crate) fn try_take(&self, purpose: Purpose, now: Instant) -> bool {
        let limit = purpose.limits().requests_per_minute as usize;
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        let window = windows.entry(purpose).or_default();
        while window.front().is_some_and(|at| now.duration_since(*at) >= MINUTE) {
            window.pop_front();
        }
        if window.len() >= limit {
            return false;
        }
        window.push_back(now);
        true
    }
}

/// Bytes sent by every purpose together in a sliding hour.
pub(crate) struct ByteCeiling {
    limit: u64,
    window: Mutex<VecDeque<(Instant, u64)>>,
}

impl ByteCeiling {
    pub(crate) fn new(limit: u64) -> Self {
        Self { limit, window: Mutex::new(VecDeque::new()) }
    }

    /// Reserves `bytes`, or `false` when they would pass the ceiling.
    pub(crate) fn try_reserve(&self, bytes: u64, now: Instant) -> bool {
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        while window.front().is_some_and(|(at, _)| now.duration_since(*at) >= HOUR) {
            window.pop_front();
        }
        let used: u64 = window.iter().map(|(_, sent)| *sent).sum();
        if used.saturating_add(bytes) > self.limit {
            return false;
        }
        if bytes > 0 {
            window.push_back((now, bytes));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rate_is_per_purpose_and_slides() {
        let limiter = RateLimiter::default();
        let start = Instant::now();
        let lens = Purpose::Lens { lens_id: 1 };
        for _ in 0..30 {
            assert!(limiter.try_take(lens, start));
        }
        assert!(!limiter.try_take(lens, start));
        assert!(limiter.try_take(Purpose::Lens { lens_id: 2 }, start), "another lens");
        assert!(limiter.try_take(lens, start + MINUTE), "a minute later");
    }

    #[test]
    fn the_ceiling_counts_bytes_sent_in_the_hour() {
        let ceiling = ByteCeiling::new(1000);
        let start = Instant::now();
        assert!(ceiling.try_reserve(600, start));
        assert!(!ceiling.try_reserve(401, start));
        assert!(ceiling.try_reserve(400, start));
        assert!(ceiling.try_reserve(0, start), "an empty body always fits");
        assert!(!ceiling.try_reserve(1, start));
        assert!(ceiling.try_reserve(1000, start + HOUR));
    }
}
