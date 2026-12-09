//! In-process counters. Nothing here leaves the machine.

use std::sync::atomic::{AtomicU64, Ordering};

/// Slots for privacy-gate reasons. Index is the capture `SkipReason` discriminant.
pub const GATE_SKIP_SLOTS: usize = 16;

/// Atomic counters for the capture pipeline.
///
/// Increments use relaxed ordering. These counters never synchronize other state.
#[derive(Debug)]
pub struct Metrics {
    frames_captured: AtomicU64,
    frames_skipped_same: AtomicU64,
    frames_dropped_backpressure: AtomicU64,
    ocr_runs: AtomicU64,
    scrub_hits: AtomicU64,
    db_write_errors: AtomicU64,
    gate_skips: [AtomicU64; GATE_SKIP_SLOTS],
}

/// A point-in-time copy of [`Metrics`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MetricsSnapshot {
    /// Frames accepted for processing.
    pub frames_captured: u64,
    /// Frames dropped because the screen had not changed.
    pub frames_skipped_same: u64,
    /// Frames dropped because a processing channel was full.
    pub frames_dropped_backpressure: u64,
    /// OCR invocations.
    pub ocr_runs: u64,
    /// Scrubber hits before persistence.
    pub scrub_hits: u64,
    /// Failed database writes.
    pub db_write_errors: u64,
    /// Privacy-gate skips, indexed by reason discriminant.
    pub gate_skips: [u64; GATE_SKIP_SLOTS],
}

impl Metrics {
    /// Creates a zeroed counter set.
    pub const fn new() -> Self {
        Self {
            frames_captured: AtomicU64::new(0),
            frames_skipped_same: AtomicU64::new(0),
            frames_dropped_backpressure: AtomicU64::new(0),
            ocr_runs: AtomicU64::new(0),
            scrub_hits: AtomicU64::new(0),
            db_write_errors: AtomicU64::new(0),
            gate_skips: [const { AtomicU64::new(0) }; GATE_SKIP_SLOTS],
        }
    }

    /// Records one privacy-gate skip. `reason` is the capture skip discriminant.
    pub fn record_gate_skip(&self, reason: u8) {
        let Some(slot) = self.gate_skips.get(usize::from(reason)) else {
            return;
        };
        slot.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one accepted frame.
    pub fn record_frame_captured(&self) {
        self.frames_captured.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one frame skipped because it matched the previous frame.
    pub fn record_frame_skipped_same(&self) {
        self.frames_skipped_same.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one frame dropped because a bounded channel was full.
    pub fn record_frame_dropped_backpressure(&self) {
        self.frames_dropped_backpressure.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one OCR run.
    pub fn record_ocr_run(&self) {
        self.ocr_runs.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one scrubber hit.
    pub fn record_scrub_hit(&self) {
        self.scrub_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one failed database write.
    pub fn record_db_write_error(&self) {
        self.db_write_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Copies every counter.
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            frames_captured: self.frames_captured.load(Ordering::Relaxed),
            frames_skipped_same: self.frames_skipped_same.load(Ordering::Relaxed),
            frames_dropped_backpressure: self.frames_dropped_backpressure.load(Ordering::Relaxed),
            ocr_runs: self.ocr_runs.load(Ordering::Relaxed),
            scrub_hits: self.scrub_hits.load(Ordering::Relaxed),
            db_write_errors: self.db_write_errors.load(Ordering::Relaxed),
            gate_skips: std::array::from_fn(|index| self.gate_skips[index].load(Ordering::Relaxed)),
        }
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_reads_each_counter() {
        let metrics = Metrics::new();
        assert_eq!(
            metrics.snapshot(),
            MetricsSnapshot {
                frames_captured: 0,
                frames_skipped_same: 0,
                frames_dropped_backpressure: 0,
                ocr_runs: 0,
                scrub_hits: 0,
                db_write_errors: 0,
                gate_skips: [0; GATE_SKIP_SLOTS],
            }
        );
        metrics.record_gate_skip(3);
        metrics.record_frame_captured();
        metrics.record_frame_captured();
        metrics.record_frame_skipped_same();
        metrics.record_frame_dropped_backpressure();
        metrics.record_ocr_run();
        metrics.record_scrub_hit();
        metrics.record_db_write_error();
        assert_eq!(
            metrics.snapshot(),
            MetricsSnapshot {
                frames_captured: 2,
                frames_skipped_same: 1,
                frames_dropped_backpressure: 1,
                ocr_runs: 1,
                scrub_hits: 1,
                db_write_errors: 1,
                gate_skips: {
                    let mut skips = [0; GATE_SKIP_SLOTS];
                    skips[3] = 1;
                    skips
                },
            }
        );
    }
}
