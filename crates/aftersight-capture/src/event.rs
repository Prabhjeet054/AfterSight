//! Counts and the broadcast the supervisor and the API will consume.
//!
//! Every accepted trigger ends as persisted, skipped, dropped, or coalesced
//! into another trigger. Extra monitors on one trigger are `fanout`. The sum
//! is the check that nothing vanished.

use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Notify;

/// Why a frame was not stored, on purpose.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum SkipReason {
    /// Pixels and accessibility text matched the previous stored frame.
    Unchanged = 0,
    /// Capture is paused.
    Paused = 1,
    /// The screen is locked.
    Locked = 2,
    /// The machine is sleeping.
    Sleeping = 3,
    /// The app or the window title is excluded.
    Excluded = 4,
    /// A private or incognito window.
    PrivateWindow = 5,
    /// A secure field is focused. Pixels are not grabbed.
    SecureField = 6,
    /// This monitor was grabbed too recently.
    RateLimited = 7,
    /// Free disk is below the stop threshold.
    Disk = 8,
    /// The pipeline is faulted and will not grab.
    Faulted = 9,
    /// Capture is turned off, or no monitor is selected.
    Disabled = 10,
    /// Scrubbing found a private-key block or a seed phrase. The image is not stored.
    Secret = 11,
    /// `ScreenCaptureKit` or the window server reports content that must not be copied.
    Protected = 12,
    /// Monitor capture (Windows) found an excluded app's window on that
    /// monitor and did not grab it. Never captured and then masked.
    ExcludedVisible = 13,
}

/// Number of [`SkipReason`] discriminants.
pub const SKIP_COUNT: usize = 14;

/// Why a frame left the pipeline without a privacy decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum DropReason {
    /// A stage was still running at its deadline.
    StageTimeout = 0,
    /// The database writer queue was full.
    Backpressure = 1,
    /// A bounded stage queue dropped the oldest frame.
    ChannelFull = 2,
    /// The writer or a backend failed closed.
    Fault = 3,
    /// The frame could not be encoded or the writer rejected the row.
    Rejected = 4,
}

/// Number of [`DropReason`] discriminants.
pub const DROP_COUNT: usize = 5;

/// Which stage missed a deadline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StageId {
    /// Accessibility snapshot.
    Gate,
    /// Screen grab.
    Grab,
    /// Pixel hash.
    Diff,
    /// OCR worker.
    Ocr,
    /// Scrubber.
    Scrub,
    /// JPEG and encryption.
    Encode,
    /// Database writer.
    Persist,
}

/// Why the pipeline stopped grabbing until something calls resume.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultReason {
    /// Screen Recording permission was revoked.
    PermissionRevoked,
    /// The database writer faulted.
    DbFault,
    /// The disk is too full to continue.
    DiskFull,
    /// The media key is unavailable.
    KeyUnavailable,
}

/// Events for the supervisor and, later, the API websocket.
///
/// Payloads are ids, times, and reasons. Titles, URLs, and captured text are
/// not included.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PipelineEvent {
    /// A frame was accepted by the writer.
    FramePersisted {
        /// Monitor id.
        monitor_id: i64,
        /// Capture timestamp.
        ts: i64,
    },
    /// A frame was not stored, with the reason.
    FrameSkipped {
        /// Privacy, rate, or backpressure reason.
        reason: SkipReason,
    },
    /// A stage passed its deadline and the frame was dropped.
    StageTimeout {
        /// The stage that ran long.
        stage: StageId,
    },
    /// The frame was dropped because a queue or the writer refused it.
    Dropped {
        /// Why it was not stored.
        reason: DropReason,
    },
    /// Capture stopped until an explicit resume.
    Fault {
        /// Why grabbing stopped.
        reason: FaultReason,
    },
    /// A model install made progress. Ids and byte counts only.
    Model {
        /// The progress event from `aftersight-models`.
        event: aftersight_core::ModelEvent,
    },
}

/// A copy of the pipeline counters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PipelineStats {
    /// Triggers accepted by [`crate::Pipeline::push`].
    pub triggers: u64,
    /// Triggers folded into an earlier trigger in the same burst.
    pub coalesced_away: u64,
    /// Monitor grabs beyond the first monitor of a trigger.
    pub fanout: u64,
    /// Frames the writer accepted.
    pub persisted: u64,
    /// Intentional skips, indexed by [`SkipReason`] as `u8`.
    pub skipped: [u64; SKIP_COUNT],
    /// Losses, indexed by [`DropReason`] as `u8`.
    pub dropped: [u64; DROP_COUNT],
}

impl PipelineStats {
    /// Sum of skip reasons.
    #[must_use]
    pub fn skipped_total(&self) -> u64 {
        self.skipped.iter().sum()
    }

    /// Sum of drop reasons.
    #[must_use]
    pub fn dropped_total(&self) -> u64 {
        self.dropped.iter().sum()
    }

    /// True when every trigger and every extra monitor has one outcome.
    #[must_use]
    pub fn balanced(&self) -> bool {
        self.persisted
            .saturating_add(self.skipped_total())
            .saturating_add(self.dropped_total())
            .saturating_add(self.coalesced_away)
            == self.triggers.saturating_add(self.fanout)
    }

    /// Skip count for one reason.
    #[must_use]
    pub fn skipped(&self, reason: SkipReason) -> u64 {
        self.skipped[usize::from(reason as u8)]
    }

    /// Drop count for one reason.
    #[must_use]
    pub fn dropped(&self, reason: DropReason) -> u64 {
        self.dropped[usize::from(reason as u8)]
    }
}

pub(crate) struct Stats {
    triggers: AtomicU64,
    coalesced_away: AtomicU64,
    fanout: AtomicU64,
    persisted: AtomicU64,
    skipped: [AtomicU64; SKIP_COUNT],
    dropped: [AtomicU64; DROP_COUNT],
    in_flight: AtomicU64,
    progress: Notify,
}

impl Stats {
    pub(crate) fn new() -> Self {
        Self {
            triggers: AtomicU64::new(0),
            coalesced_away: AtomicU64::new(0),
            fanout: AtomicU64::new(0),
            persisted: AtomicU64::new(0),
            skipped: std::array::from_fn(|_| AtomicU64::new(0)),
            dropped: std::array::from_fn(|_| AtomicU64::new(0)),
            in_flight: AtomicU64::new(0),
            progress: Notify::new(),
        }
    }

    pub(crate) fn snapshot(&self) -> PipelineStats {
        PipelineStats {
            triggers: self.triggers.load(Ordering::Relaxed),
            coalesced_away: self.coalesced_away.load(Ordering::Relaxed),
            fanout: self.fanout.load(Ordering::Relaxed),
            persisted: self.persisted.load(Ordering::Relaxed),
            skipped: std::array::from_fn(|index| self.skipped[index].load(Ordering::Relaxed)),
            dropped: std::array::from_fn(|index| self.dropped[index].load(Ordering::Relaxed)),
        }
    }

    pub(crate) fn in_flight(&self) -> u64 {
        self.in_flight.load(Ordering::Relaxed)
    }

    pub(crate) fn progress(&self) -> &Notify {
        &self.progress
    }

    fn poke(&self) {
        self.progress.notify_waiters();
    }

    pub(crate) fn push_trigger(&self) {
        self.triggers.fetch_add(1, Ordering::Relaxed);
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        self.poke();
    }

    pub(crate) fn coalesced(&self, extra: u64) {
        if extra == 0 {
            return;
        }
        self.coalesced_away.fetch_add(extra, Ordering::Relaxed);
        self.in_flight.fetch_sub(extra, Ordering::Relaxed);
        self.poke();
    }

    pub(crate) fn fanout(&self, extra: u64) {
        if extra == 0 {
            return;
        }
        self.fanout.fetch_add(extra, Ordering::Relaxed);
        self.in_flight.fetch_add(extra, Ordering::Relaxed);
        self.poke();
    }

    pub(crate) fn persisted(&self) {
        self.persisted.fetch_add(1, Ordering::Relaxed);
        self.finish();
    }

    pub(crate) fn skip(&self, reason: SkipReason) {
        self.skipped[usize::from(reason as u8)].fetch_add(1, Ordering::Relaxed);
        self.finish();
    }

    pub(crate) fn drop_reason(&self, reason: DropReason) {
        self.dropped[usize::from(reason as u8)].fetch_add(1, Ordering::Relaxed);
        self.finish();
    }

    fn finish(&self) {
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        self.poke();
    }
}
