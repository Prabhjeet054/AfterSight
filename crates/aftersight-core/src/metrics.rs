//! In-process counters. Nothing here leaves the machine.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::latency::{LatencyHistogram, LatencyRecorder};

/// Slots for privacy-gate reasons. Index is the capture `SkipReason` discriminant.
pub const GATE_SKIP_SLOTS: usize = 16;

/// Why the audio gate dropped audio. Each reason has its own counter, in
/// milliseconds of audio (`audio_dropped_*` in [`MetricsSnapshot`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioDropReason {
    /// Audio is off, or its consent was not given.
    NoConsent,
    /// Capture is paused.
    Paused,
    /// The screen is locked.
    Locked,
    /// The user muted audio recording.
    Muted,
    /// An excluded state (for example, an excluded app is in front).
    Excluded,
    /// `meetings_only` mode and no meeting is in progress.
    NoMeeting,
    /// System audio in `mic_only` mode.
    MicOnly,
    /// System audio in a meeting whose consent notice is not acknowledged
    /// for the user's jurisdiction (other people's voices).
    NoMeetingConsent,
    /// Audio of a meeting the user chose not to record.
    MeetingDeclined,
    /// System audio while an excluded app is playing and the OS capture
    /// cannot leave it out (Windows process loopback excludes one process
    /// tree): the capture is paused, and the paused time is counted here.
    ExcludedAppActive,
}

impl AudioDropReason {
    /// Every reason, in counter order.
    pub const ALL: [Self; 10] = [
        Self::NoConsent,
        Self::Paused,
        Self::Locked,
        Self::Muted,
        Self::Excluded,
        Self::NoMeeting,
        Self::MicOnly,
        Self::NoMeetingConsent,
        Self::MeetingDeclined,
        Self::ExcludedAppActive,
    ];

    const fn slot(self) -> usize {
        match self {
            Self::NoConsent => 0,
            Self::Paused => 1,
            Self::Locked => 2,
            Self::Muted => 3,
            Self::Excluded => 4,
            Self::NoMeeting => 5,
            Self::MicOnly => 6,
            Self::NoMeetingConsent => 7,
            Self::MeetingDeclined => 8,
            Self::ExcludedAppActive => 9,
        }
    }
}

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
    frames_image_redacted: AtomicU64,
    frames_image_dropped_unmapped: AtomicU64,
    gate_skips: [AtomicU64; GATE_SKIP_SLOTS],
    audio_dropped_ms: [AtomicU64; 10],
    capture_latency: LatencyRecorder,
}

/// A point-in-time copy of [`Metrics`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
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
    /// Frames stored with at least one region painted over (ADR 0028).
    pub frames_image_redacted: u64,
    /// Frames stored without their image because a redaction could not be
    /// placed on it (ADR 0028).
    pub frames_image_dropped_unmapped: u64,
    /// Privacy-gate skips, indexed by reason discriminant.
    pub gate_skips: [u64; GATE_SKIP_SLOTS],
    /// Audio dropped by the audio gate, in milliseconds: off or no consent.
    pub audio_dropped_no_consent: u64,
    /// Audio dropped while paused (ms).
    pub audio_dropped_paused: u64,
    /// Audio dropped while the screen was locked (ms).
    pub audio_dropped_locked: u64,
    /// Audio dropped while muted (ms).
    pub audio_dropped_muted: u64,
    /// Audio dropped in an excluded state (ms).
    pub audio_dropped_excluded: u64,
    /// Audio dropped in `meetings_only` mode outside a meeting (ms).
    pub audio_dropped_no_meeting: u64,
    /// System audio dropped in `mic_only` mode (ms).
    pub audio_dropped_mic_only: u64,
    /// System audio dropped in a meeting before its consent notice was
    /// acknowledged, in milliseconds.
    pub audio_dropped_no_meeting_consent: u64,
    /// Audio of a meeting the user chose not to record, in milliseconds.
    pub audio_dropped_meeting_declined: u64,
    /// System audio not captured while an excluded app was playing and the
    /// OS capture could not leave it out, in milliseconds.
    pub audio_dropped_excluded_app_active: u64,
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
            frames_image_redacted: AtomicU64::new(0),
            frames_image_dropped_unmapped: AtomicU64::new(0),
            gate_skips: [const { AtomicU64::new(0) }; GATE_SKIP_SLOTS],
            audio_dropped_ms: [const { AtomicU64::new(0) }; 10],
            capture_latency: LatencyRecorder::new(),
        }
    }

    /// Records `ms` milliseconds of audio dropped by the audio gate.
    pub fn record_audio_dropped(&self, reason: AudioDropReason, ms: u64) {
        self.audio_dropped_ms[reason.slot()].fetch_add(ms, Ordering::Relaxed);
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

    /// Records one frame whose image was stored with regions painted over.
    pub fn record_frame_image_redacted(&self) {
        self.frames_image_redacted.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one frame stored as text only because a redaction had no
    /// usable region on the image.
    pub fn record_frame_image_dropped_unmapped(&self) {
        self.frames_image_dropped_unmapped.fetch_add(1, Ordering::Relaxed);
    }

    /// Records the time from an accepted trigger to its frame being
    /// persisted, in milliseconds. The governor sheds background ML when the
    /// p95 of a recent window is over budget.
    pub fn record_capture_latency(&self, ms: u64) {
        self.capture_latency.record(ms);
    }

    /// Capture latencies since the process started. Diff two copies with
    /// [`LatencyHistogram::since`] for a window.
    pub fn capture_latency(&self) -> LatencyHistogram {
        self.capture_latency.copy()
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
            frames_image_redacted: self.frames_image_redacted.load(Ordering::Relaxed),
            frames_image_dropped_unmapped: self
                .frames_image_dropped_unmapped
                .load(Ordering::Relaxed),
            gate_skips: std::array::from_fn(|index| self.gate_skips[index].load(Ordering::Relaxed)),
            audio_dropped_no_consent: self.audio(AudioDropReason::NoConsent),
            audio_dropped_paused: self.audio(AudioDropReason::Paused),
            audio_dropped_locked: self.audio(AudioDropReason::Locked),
            audio_dropped_muted: self.audio(AudioDropReason::Muted),
            audio_dropped_excluded: self.audio(AudioDropReason::Excluded),
            audio_dropped_no_meeting: self.audio(AudioDropReason::NoMeeting),
            audio_dropped_mic_only: self.audio(AudioDropReason::MicOnly),
            audio_dropped_no_meeting_consent: self.audio(AudioDropReason::NoMeetingConsent),
            audio_dropped_meeting_declined: self.audio(AudioDropReason::MeetingDeclined),
            audio_dropped_excluded_app_active: self.audio(AudioDropReason::ExcludedAppActive),
        }
    }

    fn audio(&self, reason: AudioDropReason) -> u64 {
        self.audio_dropped_ms[reason.slot()].load(Ordering::Relaxed)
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
                ..MetricsSnapshot::default()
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
        metrics.record_frame_image_redacted();
        metrics.record_frame_image_dropped_unmapped();
        metrics.record_frame_image_dropped_unmapped();
        metrics.record_audio_dropped(AudioDropReason::NoMeeting, 120);
        metrics.record_audio_dropped(AudioDropReason::NoMeeting, 180);
        assert_eq!(
            metrics.snapshot(),
            MetricsSnapshot {
                frames_captured: 2,
                frames_skipped_same: 1,
                frames_dropped_backpressure: 1,
                ocr_runs: 1,
                scrub_hits: 1,
                db_write_errors: 1,
                frames_image_redacted: 1,
                frames_image_dropped_unmapped: 2,
                gate_skips: {
                    let mut skips = [0; GATE_SKIP_SLOTS];
                    skips[3] = 1;
                    skips
                },
                audio_dropped_no_meeting: 300,
                ..MetricsSnapshot::default()
            }
        );
    }
}
