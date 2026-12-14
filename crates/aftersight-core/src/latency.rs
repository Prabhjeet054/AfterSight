//! A fixed-bucket latency histogram for capture stages. Recording is one
//! relaxed atomic add; readers diff two copies to get a window.

use std::sync::atomic::{AtomicU64, Ordering};

/// Upper bounds of the buckets, in milliseconds. The last bucket is
/// everything above the previous bound.
pub const LATENCY_BOUNDS_MS: [u32; 16] = [
    50,
    100,
    250,
    500,
    750,
    1_000,
    1_500,
    2_000,
    2_500,
    3_000,
    4_000,
    5_000,
    7_500,
    10_000,
    30_000,
    u32::MAX,
];

/// Counts per bucket of [`LATENCY_BOUNDS_MS`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LatencyHistogram {
    /// Samples in each bucket since the process started.
    pub buckets: [u64; LATENCY_BOUNDS_MS.len()],
}

impl LatencyHistogram {
    /// Samples recorded.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.buckets.iter().sum()
    }

    /// The samples recorded after `earlier` was copied.
    #[must_use]
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            buckets: std::array::from_fn(|index| {
                self.buckets[index].saturating_sub(earlier.buckets[index])
            }),
        }
    }

    /// The upper bound of the bucket holding the 95th percentile, in
    /// milliseconds; `None` without samples. It overstates by at most one
    /// bucket, which errs toward shedding.
    #[must_use]
    pub fn p95_ms(&self) -> Option<u32> {
        let count = self.count();
        if count == 0 {
            return None;
        }
        // ceil(0.95 * count), at least 1.
        let rank = (count * 95).div_ceil(100).max(1);
        let mut seen = 0;
        for (index, bucket) in self.buckets.iter().enumerate() {
            seen += bucket;
            if seen >= rank {
                return Some(LATENCY_BOUNDS_MS[index]);
            }
        }
        Some(u32::MAX)
    }
}

/// The recording side.
#[derive(Debug)]
pub(crate) struct LatencyRecorder {
    buckets: [AtomicU64; LATENCY_BOUNDS_MS.len()],
}

impl LatencyRecorder {
    pub(crate) const fn new() -> Self {
        Self { buckets: [const { AtomicU64::new(0) }; LATENCY_BOUNDS_MS.len()] }
    }

    pub(crate) fn record(&self, ms: u64) {
        let index = LATENCY_BOUNDS_MS
            .iter()
            .position(|bound| ms <= u64::from(*bound))
            .unwrap_or(LATENCY_BOUNDS_MS.len() - 1);
        self.buckets[index].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn copy(&self) -> LatencyHistogram {
        LatencyHistogram {
            buckets: std::array::from_fn(|index| self.buckets[index].load(Ordering::Relaxed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p95_is_the_bucket_bound_of_the_95th_sample() {
        let recorder = LatencyRecorder::new();
        assert_eq!(recorder.copy().p95_ms(), None);
        for _ in 0..95 {
            recorder.record(40);
        }
        let first = recorder.copy();
        assert_eq!(first.p95_ms(), Some(50));
        for _ in 0..10 {
            recorder.record(2_100);
        }
        let all = recorder.copy();
        assert_eq!(all.count(), 105);
        assert_eq!(all.p95_ms(), Some(2_500));
        let window = all.since(&first);
        assert_eq!(window.count(), 10);
        assert_eq!(window.p95_ms(), Some(2_500));
        recorder.record(u64::MAX);
        assert_eq!(recorder.copy().since(&all).p95_ms(), Some(u32::MAX));
    }
}
