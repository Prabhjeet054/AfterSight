//! Health as observed progress. A live thread is not an input.

use crate::governor_health::GovernorHealth;
use crate::metrics::MetricsSnapshot;

/// How long ungated work may wait before a running capture is stale.
pub const STALL_AFTER_MS: i64 = 120_000;

/// Where the daemon is, as far as callers of `/health` need to know.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HealthState {
    /// Capture is not running.
    Stopped,
    /// The pipeline is coming up.
    Starting,
    /// Capture is running and frames can be persisted.
    Running,
    /// Grabbing is suspended.
    Paused,
    /// Capture continues with a reduced source or a stall.
    Degraded,
    /// Capture is stopped until an explicit resume.
    Faulted,
}

/// Why health is not a plain running capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HealthReason {
    /// Triggers are arriving and frames are not being persisted.
    Stalled,
    /// Free disk is low. Quality is reduced and idle captures are off.
    DiskLow,
    /// Free disk is below the stop threshold.
    DiskFull,
    /// The database writer faulted. The file was not deleted.
    DbFault,
    /// Three crashes landed inside the crash window.
    CrashLoop,
    /// Screen Recording is missing.
    PermissionRevoked,
    /// Accessibility is missing. OCR can still run.
    NoAx,
    /// The screen backend wedged.
    CaptureWedge,
    /// No OCR language pack is installed for the user's languages
    /// (Windows). Accessibility text still works; images get no OCR text.
    NoOcrLanguage,
    /// The media key could not be unwrapped.
    KeyUnavailable,
    /// Parakeet was chosen but its model is missing or unusable, so
    /// transcription runs on Whisper. Never on a cloud engine.
    SttFallback,
}

/// Skip reasons, in the capture crate's `SkipReason` discriminant order. The
/// daemon checks this list against the enum.
pub const PIPELINE_SKIP_REASONS: [&str; 14] = [
    "unchanged",
    "paused",
    "locked",
    "sleeping",
    "excluded",
    "private_window",
    "secure_field",
    "rate_limited",
    "disk",
    "faulted",
    "disabled",
    "secret",
    "protected",
    "excluded_visible",
];

/// Drop reasons, in the capture crate's `DropReason` discriminant order.
pub const PIPELINE_DROP_REASONS: [&str; 5] =
    ["stage_timeout", "backpressure", "channel_full", "fault", "rejected"];

/// Pipeline outcomes since the daemon started, summed across pipeline
/// restarts. After coalescing, every trigger and every extra monitor ends in
/// exactly one of persisted, skipped (with a reason), or dropped (with a
/// reason); [`PipelineTotals::unresolved`] is what has not ended yet.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PipelineTotals {
    /// Triggers accepted.
    pub triggers: u64,
    /// Triggers folded into an earlier one in the same burst.
    pub coalesced_away: u64,
    /// Monitor grabs beyond the first monitor of a trigger.
    pub fanout: u64,
    /// Frames the writer stored.
    pub persisted: u64,
    /// Skips, indexed like [`PIPELINE_SKIP_REASONS`].
    pub skipped: [u64; PIPELINE_SKIP_REASONS.len()],
    /// Drops, indexed like [`PIPELINE_DROP_REASONS`].
    pub dropped: [u64; PIPELINE_DROP_REASONS.len()],
    /// Pipeline restarts the supervisor made since the daemon started.
    pub restarts: u64,
}

impl PipelineTotals {
    /// Work that arrived and has no outcome yet: in flight, or lost without
    /// a reason. It is zero once the pipeline is idle.
    #[must_use]
    pub fn unresolved(&self) -> u64 {
        let arrived = self.triggers.saturating_add(self.fanout);
        let resolved = self
            .persisted
            .saturating_add(self.coalesced_away)
            .saturating_add(self.skipped.iter().sum())
            .saturating_add(self.dropped.iter().sum());
        arrived.saturating_sub(resolved)
    }
}

/// Screen Recording and Accessibility, as last sampled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Permissions {
    /// Screen Recording preflight passed.
    pub screen_recording: bool,
    /// Accessibility trust is on, with the prompt forced off.
    pub accessibility: bool,
}

/// Inputs [`HealthReport::from_observation`] uses. `healthy` is not one of them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthObservation {
    /// Mapped capture state.
    pub state: HealthState,
    /// Reasons already known to the supervisor.
    pub reasons: Vec<HealthReason>,
    /// Unix milliseconds of the last persisted frame.
    pub last_frame_persisted_at: Option<i64>,
    /// Unix milliseconds of the last accepted trigger.
    pub last_trigger_at: Option<i64>,
    /// Ungated work has been outstanding for at least [`STALL_AFTER_MS`].
    pub progress_stale: bool,
    /// Process counters.
    pub metrics: MetricsSnapshot,
    /// Free bytes on the data volume, when the stat succeeded.
    pub disk_free_bytes: Option<u64>,
    /// The writer has not reported a fault.
    pub db_ok: bool,
    /// Latest permission sample.
    pub permissions: Permissions,
    /// Recovery command when the database is faulted. `aftersight doctor`.
    pub recovery: Option<&'static str>,
}

/// Snapshot consumed by `GET /v1/health`.
///
/// [`HealthReport::healthy`] is computed by [`HealthReport::from_observation`].
/// There is no field for a thread being alive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthReport {
    /// Daemon state.
    pub state: HealthState,
    /// Why the state is degraded, faulted, or stopped.
    pub reasons: Vec<HealthReason>,
    /// Unix milliseconds of the last persisted frame.
    pub last_frame_persisted_at: Option<i64>,
    /// Unix milliseconds of the last accepted trigger.
    pub last_trigger_at: Option<i64>,
    /// Process counters.
    pub metrics: MetricsSnapshot,
    /// Free bytes on the data volume.
    pub disk_free_bytes: Option<u64>,
    /// The writer has not reported a fault.
    pub db_ok: bool,
    /// Latest permission sample.
    pub permissions: Permissions,
    /// Set when the database is faulted. The database file is left in place.
    pub recovery: Option<&'static str>,
    /// Pipeline outcomes since start. Zero until the supervisor adds them.
    pub pipeline: PipelineTotals,
    /// The ML governor, once it runs (Phase 1). No content.
    pub governor: Option<GovernorHealth>,
    /// The semantic index, once the daemon reports it (Phase 1). Counts only.
    pub index: Option<crate::IndexHealth>,
    /// Audio capture, once the daemon reports it (Phase 1). No names.
    pub audio: Option<crate::AudioHealth>,
    /// The local LLM, once the daemon reports it (Phase 1).
    pub llm: Option<crate::LlmHealth>,
    /// The platform: OS, capture backend, notices (Phase 2).
    pub platform: Option<crate::PlatformHealth>,
    healthy: bool,
}

impl HealthReport {
    /// Builds a report. `healthy` is true only for a running capture whose
    /// database is ok and whose ungated work is inside the stall window.
    #[must_use]
    pub fn from_observation(observation: HealthObservation) -> Self {
        let healthy = observation.state == HealthState::Running
            && observation.db_ok
            && !observation.progress_stale;
        Self {
            state: observation.state,
            reasons: observation.reasons,
            last_frame_persisted_at: observation.last_frame_persisted_at,
            last_trigger_at: observation.last_trigger_at,
            metrics: observation.metrics,
            disk_free_bytes: observation.disk_free_bytes,
            db_ok: observation.db_ok,
            permissions: observation.permissions,
            recovery: observation.recovery,
            pipeline: PipelineTotals::default(),
            governor: None,
            index: None,
            audio: None,
            llm: None,
            platform: None,
            healthy,
        }
    }

    /// The same report with the supervisor's pipeline totals.
    #[must_use]
    pub const fn with_pipeline(mut self, pipeline: PipelineTotals) -> Self {
        self.pipeline = pipeline;
        self
    }

    /// The same report with the governor's state.
    #[must_use]
    pub fn with_governor(mut self, governor: Option<GovernorHealth>) -> Self {
        self.governor = governor;
        self
    }

    /// Every Phase 1 section is healthy: audio (when reported and not
    /// disabled) is plainly running, and the index (when reported) is neither
    /// lagging nor paused. Screen health is [`HealthReport::healthy`],
    /// unchanged from version 1.
    #[must_use]
    pub fn components_healthy(&self) -> bool {
        let audio = self.audio.as_ref().is_none_or(|audio| {
            let switched_off = audio.state == crate::AudioState::Disabled
                && audio.reasons.iter().all(|reason| *reason == crate::AudioReason::Off);
            switched_off || audio.healthy()
        });
        let index = self.index.as_ref().is_none_or(|index| {
            !index.lagging
                && !index.paused
                && index.reason.is_none_or(|reason| reason == crate::IndexReason::Disabled)
        });
        let llm = self.llm.as_ref().is_none_or(|llm| llm.state != crate::LlmState::Unavailable);
        audio && index && llm
    }

    /// True when capture is running, the database is ok, and progress is fresh.
    ///
    /// A running state with stale ungated work is not healthy.
    #[must_use]
    pub const fn healthy(&self) -> bool {
        self.healthy
    }
}

/// True when ungated work has been waiting at least [`STALL_AFTER_MS`] while
/// triggers are still arriving.
#[must_use]
pub const fn progress_is_stale(
    now_ms: i64,
    waiting_since: Option<i64>,
    triggers_arriving: bool,
    ungated_outstanding: bool,
) -> bool {
    let Some(since) = waiting_since else {
        return false;
    };
    ungated_outstanding && triggers_arriving && now_ms.saturating_sub(since) >= STALL_AFTER_MS
}

#[cfg(test)]
mod tests {
    use super::{
        progress_is_stale, HealthObservation, HealthReason, HealthReport, HealthState, Permissions,
        STALL_AFTER_MS,
    };
    use crate::metrics::Metrics;

    fn observation(stale: bool, state: HealthState) -> HealthObservation {
        HealthObservation {
            state,
            reasons: Vec::new(),
            last_frame_persisted_at: Some(0),
            last_trigger_at: Some(STALL_AFTER_MS),
            progress_stale: stale,
            metrics: Metrics::new().snapshot(),
            disk_free_bytes: Some(1),
            db_ok: true,
            permissions: Permissions { screen_recording: true, accessibility: true },
            recovery: None,
        }
    }

    #[test]
    fn a_running_report_with_stale_progress_is_not_healthy() {
        let report = HealthReport::from_observation(observation(true, HealthState::Running));
        assert!(!report.healthy());
        assert!(progress_is_stale(STALL_AFTER_MS, Some(0), true, true));
        assert!(!progress_is_stale(STALL_AFTER_MS - 1, Some(0), true, true));
        assert!(!progress_is_stale(STALL_AFTER_MS, Some(0), false, true));
        assert!(!progress_is_stale(STALL_AFTER_MS, Some(0), true, false));
    }

    #[test]
    fn running_and_healthy_is_refused_when_the_last_persist_is_125_seconds_old() {
        let mut observation = observation(true, HealthState::Running);
        observation.last_frame_persisted_at = Some(0);
        observation.last_trigger_at = Some(125_000);
        let report = HealthReport::from_observation(observation);
        assert_eq!(report.last_frame_persisted_at, Some(0));
        let age = 125_000 - report.last_frame_persisted_at.unwrap_or(125_000);
        assert!(age >= STALL_AFTER_MS);
        assert_eq!(report.state, HealthState::Running);
        assert!(!report.healthy());
        assert!(!(report.state == HealthState::Running && report.healthy()));
    }

    #[test]
    fn fresh_running_progress_is_healthy_and_a_fault_is_not() {
        let fresh = HealthReport::from_observation(observation(false, HealthState::Running));
        assert!(fresh.healthy());
        let mut faulted = observation(false, HealthState::Faulted);
        faulted.db_ok = false;
        faulted.reasons.push(HealthReason::DbFault);
        faulted.recovery = Some("aftersight doctor");
        let report = HealthReport::from_observation(faulted);
        assert!(!report.healthy());
        assert_eq!(report.recovery, Some("aftersight doctor"));
    }

    #[test]
    fn unresolved_is_arrivals_without_an_outcome() {
        let mut totals = super::PipelineTotals { triggers: 10, fanout: 2, ..Default::default() };
        assert_eq!(totals.unresolved(), 12);
        totals.persisted = 6;
        totals.coalesced_away = 2;
        totals.skipped[0] = 2;
        totals.dropped[1] = 1;
        assert_eq!(totals.unresolved(), 1);
        totals.dropped[0] = 1;
        assert_eq!(totals.unresolved(), 0);
        // More outcomes than arrivals (a counter read mid-update) is not negative.
        totals.persisted += 5;
        assert_eq!(totals.unresolved(), 0);
    }

    #[test]
    fn reports_start_with_zero_pipeline_totals_until_the_supervisor_adds_them() {
        let report = HealthReport::from_observation(observation(false, HealthState::Running));
        assert_eq!(report.pipeline, super::PipelineTotals::default());
        let totals = super::PipelineTotals { triggers: 3, persisted: 3, ..Default::default() };
        assert_eq!(report.with_pipeline(totals).pipeline, totals);
    }
}
