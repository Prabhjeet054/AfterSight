//! Progress, disk, and database decisions. Threads are not an input.

use aftersight_capture::{
    CaptureState, DegradeReason, FaultReason, PipelineStats, SkipReason, StopReason, Transition,
    DROP_COUNT, SKIP_COUNT,
};
use aftersight_core::{
    progress_is_stale, HealthObservation, HealthReason, HealthReport, HealthState, MetricsSnapshot,
    Permissions, PipelineTotals, STALL_AFTER_MS,
};

use crate::crash::DOCTOR_COMMAND;

/// First wait after a stall restart. The next wait doubles until [`RESTART_BACKOFF_MAX_MS`].
pub const RESTART_BACKOFF_START_MS: i64 = 30_000;
/// Cap on the stall-restart wait.
pub const RESTART_BACKOFF_MAX_MS: i64 = 300_000;
/// Free space below this enters [`DegradeReason::DiskLow`].
pub const DISK_LOW_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// Free space at or above this leaves disk-low. The gap avoids flapping around 5 GB.
pub const DISK_LOW_CLEAR_BYTES: u64 = 6 * 1024 * 1024 * 1024;
/// Free space below this stops capture.
pub const DISK_FULL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// JPEG quality while disk is low or full.
pub const DEGRADED_JPEG_QUALITY: u8 = 30;

const DB_FAULT_NOTICE: &str =
    "The database faulted. Run `aftersight doctor` to check integrity. The database was not deleted.";
const DISK_FULL_NOTICE: &str = "Free disk is below 2 GB. Capture stopped.";

/// What the running pipeline should do after one supervisor poll.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    /// Apply a degrade transition.
    Degrade(DegradeReason),
    /// Apply a fault transition. Capture stays stopped until an explicit resume.
    Fault(FaultReason),
    /// Return to running after a stall clears, or after disk-low recovers.
    Resume,
    /// Replace the pipeline once. The backoff gate decides when this repeats.
    RestartPipeline,
    /// Encoder quality for the next frame.
    SetJpegQuality(u8),
    /// Idle captures. Disk pressure turns them off.
    SetIdleCaptures(bool),
    /// Gate flag. Set when free space is below [`DISK_FULL_BYTES`].
    SetDiskBlocked(bool),
    /// A fixed sentence safe to show the user. It contains no captured text.
    NotifyUser(&'static str),
}

/// One sample. The clock is the caller's; tests pass [`aftersight_core::TestClock`].
/// The flags are independent observations, so each stays its own field.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    /// Unix milliseconds from the supervisor clock.
    pub now_ms: i64,
    /// Pipeline counters since that pipeline was created.
    pub stats: PipelineStats,
    /// Free bytes on the data volume. `None` leaves the disk band unchanged.
    pub disk_free_bytes: Option<u64>,
    /// The writer has published a fault.
    pub db_fault: bool,
    /// Screen Recording preflight.
    pub screen_recording: bool,
    /// Accessibility trust, prompt forced off. Windows UI Automation needs
    /// no grant: true.
    pub accessibility: bool,
    /// An OCR language is installed. Always true on macOS (Vision ships its
    /// languages); on Windows false until a language pack matching the
    /// user's languages is installed.
    pub ocr_language: bool,
    /// Process counters copied into the health report.
    pub metrics: MetricsSnapshot,
}

/// Quality, idle captures, and the disk gate the pipeline should be using.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Adjustments {
    /// JPEG quality, 30 through 95.
    pub jpeg_quality: u8,
    /// When false, idle ticks are not delivered.
    pub idle_captures: bool,
    /// When true, the gate skips before reading pixels.
    pub disk_blocked: bool,
    /// Capture state the supervisor believes is current.
    pub state: CaptureState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DiskBand {
    Ok,
    Low,
    Full,
}

#[derive(Clone, Copy, Debug)]
struct Delta {
    triggers: u64,
    fanout: u64,
    coalesced: u64,
    persisted: u64,
    unchanged: u64,
    gated: u64,
    dropped: u64,
}

/// Watches progress, disk, and the writer. It never treats a live thread as health.
///
/// Disk, database, stall, and permission latches overlap, so they stay separate fields.
#[allow(clippy::struct_excessive_bools)]
pub struct Supervisor {
    state: CaptureState,
    configured_jpeg: u8,
    published_jpeg: u8,
    published_idle: bool,
    published_blocked: bool,
    disk: DiskBand,
    disk_free: Option<u64>,
    db_fault: bool,
    notified_db: bool,
    notified_disk: bool,
    screen_recording: bool,
    accessibility: bool,
    ocr_language: bool,
    stalled: bool,
    outstanding: bool,
    waiting_since: Option<i64>,
    last_frame_persisted_at: Option<i64>,
    last_trigger_at: Option<i64>,
    backoff_ms: i64,
    next_restart_at: i64,
    baseline: PipelineStats,
    prev_triggers: u64,
    prev_persisted: u64,
    metrics: MetricsSnapshot,
    /// Outcomes summed across pipelines, for `/v1/health`.
    totals: PipelineTotals,
    /// The stats last added to `totals`.
    seen: PipelineStats,
}

impl Supervisor {
    /// `jpeg_quality` is the configured quality restored when disk pressure clears.
    #[must_use]
    pub fn new(state: CaptureState, jpeg_quality: u8) -> Self {
        let jpeg = jpeg_quality.clamp(30, 95);
        Self {
            state,
            configured_jpeg: jpeg,
            published_jpeg: jpeg,
            published_idle: true,
            published_blocked: false,
            disk: DiskBand::Ok,
            disk_free: None,
            db_fault: false,
            notified_db: false,
            notified_disk: false,
            screen_recording: true,
            accessibility: true,
            ocr_language: true,
            stalled: false,
            outstanding: false,
            waiting_since: None,
            last_frame_persisted_at: None,
            last_trigger_at: None,
            backoff_ms: RESTART_BACKOFF_START_MS,
            next_restart_at: i64::MIN,
            baseline: zero_stats(),
            prev_triggers: 0,
            prev_persisted: 0,
            metrics: zero_metrics(),
            totals: PipelineTotals::default(),
            seen: zero_stats(),
        }
    }

    /// Capture state after the last poll.
    #[must_use]
    pub const fn state(&self) -> CaptureState {
        self.state
    }

    /// Pipeline knobs, including ones a restarted pipeline must copy.
    #[must_use]
    pub const fn adjustments(&self) -> Adjustments {
        Adjustments {
            jpeg_quality: self.published_jpeg,
            idle_captures: self.published_idle,
            disk_blocked: self.published_blocked,
            state: self.state,
        }
    }

    /// Applies one sample and returns the effects the pipeline should perform.
    #[must_use]
    pub fn poll(&mut self, sample: &Sample) -> Vec<Effect> {
        self.metrics = sample.metrics;
        self.accumulate(&sample.stats);
        self.disk_free = sample.disk_free_bytes;
        self.screen_recording = sample.screen_recording;
        self.accessibility = sample.accessibility;
        self.ocr_language = sample.ocr_language;
        let caught_up = self.observe(&sample.stats, sample.now_ms);
        if matches!(self.state, CaptureState::Stopped(_)) {
            if let Some(free) = sample.disk_free_bytes {
                self.disk = next_band(self.disk, free);
            }
            self.db_fault |= sample.db_fault;
            return Vec::new();
        }
        let mut effects = Vec::new();
        if sample.db_fault {
            self.note_db_fault(&mut effects);
        }
        if let Some(free) = sample.disk_free_bytes {
            self.note_disk(free, &mut effects);
        }
        if caught_up {
            self.resume_after_progress(&mut effects);
        }
        if !sample.screen_recording {
            self.note_screen(&mut effects);
        } else if !sample.accessibility {
            self.try_degrade(DegradeReason::NoAx, &mut effects);
        } else if !sample.ocr_language {
            self.try_degrade(DegradeReason::NoOcrLanguage, &mut effects);
        }
        self.note_stall(sample.now_ms, &mut effects);
        effects
    }

    /// Report for `/health`. Healthy is derived from progress, not from this task.
    #[must_use]
    pub fn health(&self, now_ms: i64) -> HealthReport {
        let arriving = self.arriving(now_ms);
        HealthReport::from_observation(HealthObservation {
            state: health_state(self.state),
            reasons: self.reasons(),
            last_frame_persisted_at: self.last_frame_persisted_at,
            last_trigger_at: self.last_trigger_at,
            progress_stale: progress_is_stale(
                now_ms,
                self.waiting_since,
                arriving,
                self.outstanding,
            ),
            metrics: self.metrics,
            disk_free_bytes: self.disk_free,
            db_ok: !self.db_fault,
            permissions: Permissions {
                screen_recording: self.screen_recording,
                accessibility: self.accessibility,
            },
            recovery: self.db_fault.then_some(DOCTOR_COMMAND),
        })
        .with_pipeline(self.totals)
    }

    /// Adds what changed since the last poll to the totals. A counter that
    /// went down means a new pipeline: its stats started again from zero, so
    /// all of them are new. Polls are one second apart, so a new pipeline
    /// cannot pass every old counter before it is seen.
    fn accumulate(&mut self, stats: &PipelineStats) {
        let restarted = !counters_at_least(stats, &self.seen);
        let base = if restarted { zero_stats() } else { self.seen };
        if restarted {
            self.totals.restarts = self.totals.restarts.saturating_add(1);
        }
        let totals = &mut self.totals;
        totals.triggers = totals.triggers.saturating_add(stats.triggers - base.triggers);
        totals.coalesced_away =
            totals.coalesced_away.saturating_add(stats.coalesced_away - base.coalesced_away);
        totals.fanout = totals.fanout.saturating_add(stats.fanout - base.fanout);
        totals.persisted = totals.persisted.saturating_add(stats.persisted - base.persisted);
        for (total, (now, before)) in
            totals.skipped.iter_mut().zip(stats.skipped.iter().zip(base.skipped.iter()))
        {
            *total = total.saturating_add(now - before);
        }
        for (total, (now, before)) in
            totals.dropped.iter_mut().zip(stats.dropped.iter().zip(base.dropped.iter()))
        {
            *total = total.saturating_add(now - before);
        }
        self.seen = *stats;
    }

    fn observe(&mut self, stats: &PipelineStats, now_ms: i64) -> bool {
        if stats.triggers < self.prev_triggers || stats.persisted < self.prev_persisted {
            self.prev_triggers = stats.triggers;
            self.prev_persisted = stats.persisted;
            self.baseline = *stats;
            self.outstanding = self.stalled;
            return false;
        }
        if stats.triggers > self.prev_triggers {
            self.last_trigger_at = Some(now_ms);
        }
        self.prev_triggers = stats.triggers;
        if stats.persisted > self.prev_persisted {
            self.prev_persisted = stats.persisted;
            self.last_frame_persisted_at = Some(now_ms);
            self.baseline = *stats;
            self.stalled = false;
            self.outstanding = false;
            self.waiting_since = None;
            self.backoff_ms = RESTART_BACKOFF_START_MS;
            self.next_restart_at = i64::MIN;
            return true;
        }
        self.prev_persisted = stats.persisted;
        let delta = delta_from(stats, &self.baseline);
        let stuck = stuck(&delta);
        let arriving = self.arriving(now_ms);
        if stuck && arriving {
            if self.waiting_since.is_none() {
                self.waiting_since = Some(now_ms);
            }
            self.outstanding = true;
        } else if self.stalled {
            self.outstanding = true;
        } else {
            self.outstanding = false;
            self.waiting_since = None;
        }
        false
    }

    fn resume_after_progress(&mut self, effects: &mut Vec<Effect>) {
        if self.db_fault || self.disk == DiskBand::Full || !self.screen_recording {
            return;
        }
        if self.state != CaptureState::Degraded(DegradeReason::Stalled) {
            return;
        }
        if let Ok(next) = self.state.apply(Transition::Resume) {
            self.state = next;
            effects.push(Effect::Resume);
        }
        if self.disk == DiskBand::Low {
            self.try_degrade(DegradeReason::DiskLow, effects);
        }
    }

    fn note_db_fault(&mut self, effects: &mut Vec<Effect>) {
        let first = !self.db_fault;
        self.db_fault = true;
        if first {
            self.try_fault(FaultReason::DbFault, effects);
        }
        if !self.notified_db {
            self.notified_db = true;
            effects.push(Effect::NotifyUser(DB_FAULT_NOTICE));
        }
    }

    fn note_screen(&mut self, effects: &mut Vec<Effect>) {
        self.try_fault(FaultReason::PermissionRevoked, effects);
    }

    fn note_disk(&mut self, free: u64, effects: &mut Vec<Effect>) {
        let next = next_band(self.disk, free);
        if self.disk != DiskBand::Full && next == DiskBand::Full && !self.notified_disk {
            self.notified_disk = true;
            effects.push(Effect::NotifyUser(DISK_FULL_NOTICE));
            self.try_fault(FaultReason::DiskFull, effects);
        }
        if self.disk == DiskBand::Low && next == DiskBand::Ok {
            self.leave_disk_low(effects);
        } else if self.disk != DiskBand::Low && next == DiskBand::Low && !self.stalled {
            self.try_degrade(DegradeReason::DiskLow, effects);
        }
        self.disk = next;
        self.sync_plan(effects);
    }

    fn leave_disk_low(&mut self, effects: &mut Vec<Effect>) {
        if self.db_fault || !self.screen_recording {
            return;
        }
        if self.state != CaptureState::Degraded(DegradeReason::DiskLow) {
            return;
        }
        if let Ok(next) = self.state.apply(Transition::Resume) {
            self.state = next;
            effects.push(Effect::Resume);
        }
        if self.stalled {
            self.try_degrade(DegradeReason::Stalled, effects);
        }
    }

    fn note_stall(&mut self, now_ms: i64, effects: &mut Vec<Effect>) {
        if !self.live() || self.db_fault || self.disk == DiskBand::Full {
            return;
        }
        let stale =
            progress_is_stale(now_ms, self.waiting_since, self.arriving(now_ms), self.outstanding);
        if !stale {
            return;
        }
        if !self.stalled {
            self.stalled = true;
            self.try_degrade(DegradeReason::Stalled, effects);
        }
        if now_ms < self.next_restart_at {
            return;
        }
        effects.push(Effect::RestartPipeline);
        self.next_restart_at = now_ms.saturating_add(self.backoff_ms);
        self.backoff_ms = self.backoff_ms.saturating_mul(2).min(RESTART_BACKOFF_MAX_MS);
    }

    fn live(&self) -> bool {
        matches!(
            self.state,
            CaptureState::Running | CaptureState::Starting | CaptureState::Degraded(_)
        )
    }

    fn arriving(&self, now_ms: i64) -> bool {
        self.last_trigger_at.is_some_and(|ts| now_ms.saturating_sub(ts) <= STALL_AFTER_MS)
    }

    fn try_degrade(&mut self, reason: DegradeReason, effects: &mut Vec<Effect>) {
        if let Ok(next) = self.state.apply(Transition::Degrade(reason)) {
            self.state = next;
            effects.push(Effect::Degrade(reason));
        }
    }

    fn try_fault(&mut self, reason: FaultReason, effects: &mut Vec<Effect>) {
        if let Ok(next) = self.state.apply(Transition::Fault(reason)) {
            self.state = next;
            effects.push(Effect::Fault(reason));
        }
    }

    fn sync_plan(&mut self, effects: &mut Vec<Effect>) {
        let jpeg = match self.disk {
            DiskBand::Ok => self.configured_jpeg,
            DiskBand::Low | DiskBand::Full => DEGRADED_JPEG_QUALITY,
        };
        if self.published_jpeg != jpeg {
            self.published_jpeg = jpeg;
            effects.push(Effect::SetJpegQuality(jpeg));
        }
        let idle = self.disk == DiskBand::Ok;
        if self.published_idle != idle {
            self.published_idle = idle;
            effects.push(Effect::SetIdleCaptures(idle));
        }
        let blocked = self.disk == DiskBand::Full;
        if self.published_blocked != blocked {
            self.published_blocked = blocked;
            effects.push(Effect::SetDiskBlocked(blocked));
        }
    }

    fn reasons(&self) -> Vec<HealthReason> {
        let mut reasons = Vec::new();
        if self.stalled {
            push_reason(&mut reasons, HealthReason::Stalled);
        }
        match self.state {
            CaptureState::Degraded(DegradeReason::NoAx) => {
                push_reason(&mut reasons, HealthReason::NoAx);
            }
            CaptureState::Degraded(DegradeReason::DiskLow) => {
                push_reason(&mut reasons, HealthReason::DiskLow);
            }
            CaptureState::Degraded(DegradeReason::CaptureWedge) => {
                push_reason(&mut reasons, HealthReason::CaptureWedge);
            }
            CaptureState::Degraded(DegradeReason::NoOcrLanguage) => {
                push_reason(&mut reasons, HealthReason::NoOcrLanguage);
            }
            CaptureState::Faulted(FaultReason::DiskFull) => {
                push_reason(&mut reasons, HealthReason::DiskFull);
            }
            CaptureState::Faulted(FaultReason::DbFault) => {
                push_reason(&mut reasons, HealthReason::DbFault);
            }
            CaptureState::Faulted(FaultReason::PermissionRevoked) => {
                push_reason(&mut reasons, HealthReason::PermissionRevoked);
            }
            CaptureState::Faulted(FaultReason::KeyUnavailable) => {
                push_reason(&mut reasons, HealthReason::KeyUnavailable);
            }
            CaptureState::Stopped(StopReason::CrashLoop) => {
                push_reason(&mut reasons, HealthReason::CrashLoop);
            }
            _ => {}
        }
        if self.disk == DiskBand::Low {
            push_reason(&mut reasons, HealthReason::DiskLow);
        }
        if self.disk == DiskBand::Full {
            push_reason(&mut reasons, HealthReason::DiskFull);
        }
        if self.db_fault {
            push_reason(&mut reasons, HealthReason::DbFault);
        }
        if !self.screen_recording {
            push_reason(&mut reasons, HealthReason::PermissionRevoked);
        }
        if !self.accessibility {
            push_reason(&mut reasons, HealthReason::NoAx);
        }
        if !self.ocr_language {
            push_reason(&mut reasons, HealthReason::NoOcrLanguage);
        }
        reasons
    }
}

fn push_reason(reasons: &mut Vec<HealthReason>, reason: HealthReason) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn next_band(current: DiskBand, free: u64) -> DiskBand {
    if current == DiskBand::Full {
        return DiskBand::Full;
    }
    if free < DISK_FULL_BYTES {
        return DiskBand::Full;
    }
    if current == DiskBand::Ok && free < DISK_LOW_BYTES {
        DiskBand::Low
    } else if current == DiskBand::Low && free >= DISK_LOW_CLEAR_BYTES {
        DiskBand::Ok
    } else {
        current
    }
}

fn health_state(state: CaptureState) -> HealthState {
    match state {
        CaptureState::Stopped(_) => HealthState::Stopped,
        CaptureState::Starting => HealthState::Starting,
        CaptureState::Running => HealthState::Running,
        CaptureState::Paused => HealthState::Paused,
        CaptureState::Degraded(_) => HealthState::Degraded,
        CaptureState::Faulted(_) => HealthState::Faulted,
    }
}

fn zero_stats() -> PipelineStats {
    PipelineStats {
        triggers: 0,
        coalesced_away: 0,
        fanout: 0,
        persisted: 0,
        skipped: [0; SKIP_COUNT],
        dropped: [0; DROP_COUNT],
    }
}

/// Every counter in `now` is at least the one in `before`.
fn counters_at_least(now: &PipelineStats, before: &PipelineStats) -> bool {
    now.triggers >= before.triggers
        && now.coalesced_away >= before.coalesced_away
        && now.fanout >= before.fanout
        && now.persisted >= before.persisted
        && now.skipped.iter().zip(before.skipped.iter()).all(|(a, b)| a >= b)
        && now.dropped.iter().zip(before.dropped.iter()).all(|(a, b)| a >= b)
}

fn zero_metrics() -> MetricsSnapshot {
    aftersight_core::Metrics::new().snapshot()
}

fn delta_from(current: &PipelineStats, baseline: &PipelineStats) -> Delta {
    Delta {
        triggers: current.triggers.saturating_sub(baseline.triggers),
        fanout: current.fanout.saturating_sub(baseline.fanout),
        coalesced: current.coalesced_away.saturating_sub(baseline.coalesced_away),
        persisted: current.persisted.saturating_sub(baseline.persisted),
        unchanged: skip_delta(current, baseline, SkipReason::Unchanged),
        gated: gated_skips(current).saturating_sub(gated_skips(baseline)),
        dropped: current.dropped_total().saturating_sub(baseline.dropped_total()),
    }
}

fn skip_delta(current: &PipelineStats, baseline: &PipelineStats, reason: SkipReason) -> u64 {
    current.skipped(reason).saturating_sub(baseline.skipped(reason))
}

fn gated_skips(stats: &PipelineStats) -> u64 {
    stats.skipped_total().saturating_sub(stats.skipped(SkipReason::Unchanged))
}

fn stuck(delta: &Delta) -> bool {
    let arrived = delta.triggers.saturating_add(delta.fanout);
    let resolved = delta
        .coalesced
        .saturating_add(delta.gated)
        .saturating_add(delta.unchanged)
        .saturating_add(delta.dropped)
        .saturating_add(delta.persisted);
    let unresolved = arrived.saturating_sub(resolved);
    let dropping = delta.dropped > 0
        && delta.persisted == 0
        && delta.unchanged == 0
        && arrived > delta.coalesced.saturating_add(delta.gated);
    unresolved > 0 || dropping
}

/// A pipeline with one in-flight trigger and no persist.
#[cfg(test)]
pub(crate) fn inflight(triggers: u64) -> PipelineStats {
    let mut stats = zero_stats();
    stats.triggers = triggers;
    stats
}

#[cfg(test)]
pub(crate) fn sample_at(now_ms: i64, stats: PipelineStats) -> Sample {
    Sample {
        now_ms,
        stats,
        disk_free_bytes: Some(DISK_LOW_CLEAR_BYTES),
        db_fault: false,
        screen_recording: true,
        accessibility: true,
        ocr_language: true,
        metrics: zero_metrics(),
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
fn skip(mut stats: PipelineStats, reason: SkipReason, count: u64) -> PipelineStats {
    stats.skipped[reason as u8 as usize] = count;
    stats
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
fn drop_frames(mut stats: PipelineStats, count: u64) -> PipelineStats {
    stats.dropped[aftersight_capture::DropReason::StageTimeout as u8 as usize] = count;
    stats
}

#[cfg(test)]
mod tests {
    use aftersight_core::{Clock, TestClock};

    use super::{
        drop_frames, inflight, sample_at, skip, Supervisor, DEGRADED_JPEG_QUALITY, DISK_FULL_BYTES,
        DISK_LOW_BYTES, DISK_LOW_CLEAR_BYTES, RESTART_BACKOFF_MAX_MS, RESTART_BACKOFF_START_MS,
    };
    use aftersight_capture::{CaptureState, DegradeReason, FaultReason, SkipReason, StopReason};
    use aftersight_core::{HealthReason, HealthState, STALL_AFTER_MS};

    use crate::crash::DOCTOR_COMMAND;

    use super::Effect;

    fn running() -> Supervisor {
        Supervisor::new(CaptureState::Running, 70)
    }

    #[test]
    fn pipeline_totals_survive_a_pipeline_restart() {
        // Effects are covered by the stall tests; this one checks the totals.
        let clock = TestClock::new(1_000);
        let mut supervisor = running();
        let mut first = inflight(10);
        first.persisted = 6;
        first = skip(first, SkipReason::Unchanged, 3);
        first.dropped[aftersight_capture::DropReason::Backpressure as usize] = 1;
        let _effects = supervisor.poll(&sample_at(clock.now_ms(), first));
        let totals = supervisor.health(clock.now_ms()).pipeline;
        assert_eq!((totals.triggers, totals.persisted, totals.restarts), (10, 6, 0));
        assert_eq!(totals.unresolved(), 0);

        // The same pipeline moves on: only the change is added.
        let mut more = first;
        more.triggers = 12;
        more.persisted = 8;
        let _effects = supervisor.poll(&sample_at(clock.now_ms() + 1_000, more));
        let totals = supervisor.health(clock.now_ms()).pipeline;
        assert_eq!((totals.triggers, totals.persisted), (12, 8));

        // A restarted pipeline counts from zero again; nothing is lost or doubled.
        let mut fresh = inflight(3);
        fresh.persisted = 2;
        fresh = skip(fresh, SkipReason::Paused, 1);
        let _effects = supervisor.poll(&sample_at(clock.now_ms() + 2_000, fresh));
        let totals = supervisor.health(clock.now_ms()).pipeline;
        assert_eq!((totals.triggers, totals.persisted, totals.restarts), (15, 10, 1));
        assert_eq!(totals.skipped[SkipReason::Unchanged as usize], 3);
        assert_eq!(totals.skipped[SkipReason::Paused as usize], 1);
        assert_eq!(totals.dropped[aftersight_capture::DropReason::Backpressure as usize], 1);
        assert_eq!(totals.unresolved(), 0);
    }

    #[test]
    fn reason_names_follow_the_capture_enums() {
        use aftersight_capture::{DropReason, DROP_COUNT, SKIP_COUNT};
        use aftersight_core::{PIPELINE_DROP_REASONS, PIPELINE_SKIP_REASONS};
        assert_eq!(PIPELINE_SKIP_REASONS.len(), SKIP_COUNT);
        assert_eq!(PIPELINE_DROP_REASONS.len(), DROP_COUNT);
        for (reason, name) in [
            (SkipReason::Unchanged, "unchanged"),
            (SkipReason::Paused, "paused"),
            (SkipReason::Locked, "locked"),
            (SkipReason::Sleeping, "sleeping"),
            (SkipReason::Excluded, "excluded"),
            (SkipReason::PrivateWindow, "private_window"),
            (SkipReason::SecureField, "secure_field"),
            (SkipReason::RateLimited, "rate_limited"),
            (SkipReason::Disk, "disk"),
            (SkipReason::Faulted, "faulted"),
            (SkipReason::Disabled, "disabled"),
            (SkipReason::Secret, "secret"),
            (SkipReason::Protected, "protected"),
            (SkipReason::ExcludedVisible, "excluded_visible"),
        ] {
            assert_eq!(PIPELINE_SKIP_REASONS[reason as usize], name);
        }
        for (reason, name) in [
            (DropReason::StageTimeout, "stage_timeout"),
            (DropReason::Backpressure, "backpressure"),
            (DropReason::ChannelFull, "channel_full"),
            (DropReason::Fault, "fault"),
            (DropReason::Rejected, "rejected"),
        ] {
            assert_eq!(PIPELINE_DROP_REASONS[reason as usize], name);
        }
    }

    fn restarts(effects: &[Effect]) -> usize {
        effects.iter().filter(|effect| matches!(effect, Effect::RestartPipeline)).count()
    }

    #[test]
    fn a_stall_degrades_once_and_restarts_on_backoff() {
        let clock = TestClock::new(0);
        let mut supervisor = running();
        let first = supervisor.poll(&sample_at(clock.now_ms(), inflight(1)));
        assert_eq!(restarts(&first), 0);
        assert_eq!(supervisor.state(), CaptureState::Running);

        clock.advance(STALL_AFTER_MS - 1);
        let early = supervisor.poll(&sample_at(clock.now_ms(), inflight(2)));
        assert_eq!(restarts(&early), 0);
        assert!(supervisor.health(clock.now_ms()).healthy());

        clock.advance(1);
        let stalled = supervisor.poll(&sample_at(clock.now_ms(), inflight(3)));
        assert!(stalled.contains(&Effect::Degrade(DegradeReason::Stalled)));
        assert_eq!(restarts(&stalled), 1);
        assert_eq!(supervisor.state(), CaptureState::Degraded(DegradeReason::Stalled));
        let report = supervisor.health(clock.now_ms());
        assert_eq!(report.state, HealthState::Degraded);
        assert!(report.reasons.contains(&HealthReason::Stalled));
        assert!(!report.healthy());

        clock.advance(1_000);
        let held = supervisor.poll(&sample_at(clock.now_ms(), inflight(4)));
        assert_eq!(restarts(&held), 0);

        clock.advance(RESTART_BACKOFF_START_MS - 1_000);
        let again = supervisor.poll(&sample_at(clock.now_ms(), inflight(5)));
        assert_eq!(restarts(&again), 1);
        assert!(!again.contains(&Effect::Degrade(DegradeReason::Stalled)));

        clock.advance(RESTART_BACKOFF_START_MS);
        let too_soon = supervisor.poll(&sample_at(clock.now_ms(), inflight(6)));
        assert_eq!(restarts(&too_soon), 0);
        clock.advance(RESTART_BACKOFF_START_MS);
        let third = supervisor.poll(&sample_at(clock.now_ms(), inflight(7)));
        assert_eq!(restarts(&third), 1);
    }

    #[test]
    fn a_persist_resets_backoff_and_resumes() {
        let clock = TestClock::new(0);
        let mut supervisor = running();
        let _ = supervisor.poll(&sample_at(0, inflight(1)));
        clock.advance(STALL_AFTER_MS);
        let _ = supervisor.poll(&sample_at(clock.now_ms(), inflight(2)));
        assert_eq!(supervisor.state(), CaptureState::Degraded(DegradeReason::Stalled));

        let mut stored = inflight(2);
        stored.persisted = 1;
        clock.advance(1_000);
        let effects = supervisor.poll(&sample_at(clock.now_ms(), stored));
        assert!(effects.contains(&Effect::Resume));
        assert_eq!(restarts(&effects), 0);
        assert_eq!(supervisor.state(), CaptureState::Running);
        assert!(supervisor.health(clock.now_ms()).healthy());

        clock.advance(1_000);
        let mut again = stored;
        again.triggers = 3;
        let _ = supervisor.poll(&sample_at(clock.now_ms(), again));
        clock.advance(STALL_AFTER_MS);
        let mut still = again;
        still.triggers = 4;
        let restarted = supervisor.poll(&sample_at(clock.now_ms(), still));
        assert_eq!(restarts(&restarted), 1);
    }

    #[test]
    fn gated_and_unchanged_frames_do_not_stall() {
        let mut supervisor = running();
        let mut persisted = inflight(1);
        persisted.persisted = 1;
        let _ = supervisor.poll(&sample_at(0, persisted));

        let mut gated = persisted;
        gated.triggers = 6;
        gated = skip(gated, SkipReason::Paused, 5);
        let effects = supervisor.poll(&sample_at(STALL_AFTER_MS * 2, gated));
        assert_eq!(restarts(&effects), 0);
        assert_eq!(supervisor.state(), CaptureState::Running);
        assert!(supervisor.health(STALL_AFTER_MS * 2).healthy());

        let mut unchanged = gated;
        unchanged.triggers = 10;
        unchanged = skip(unchanged, SkipReason::Unchanged, 4);
        let quiet = supervisor.poll(&sample_at(STALL_AFTER_MS * 3, unchanged));
        assert_eq!(restarts(&quiet), 0);
        assert!(supervisor.health(STALL_AFTER_MS * 3).healthy());
    }

    #[test]
    fn dropped_frames_with_no_persist_stall() {
        let mut supervisor = running();
        let mut baseline = inflight(1);
        baseline.persisted = 1;
        let _ = supervisor.poll(&sample_at(0, baseline));
        let mut dropped = baseline;
        dropped.triggers = 3;
        dropped = drop_frames(dropped, 2);
        let _ = supervisor.poll(&sample_at(1_000, dropped));
        let effects = supervisor.poll(&sample_at(1_000 + STALL_AFTER_MS, dropped));
        assert!(effects.contains(&Effect::Degrade(DegradeReason::Stalled)));
        assert_eq!(restarts(&effects), 1);
    }

    #[test]
    fn disk_pressure_has_hysteresis_and_does_not_auto_resume_when_full() {
        let mut supervisor = running();
        let mut sample = sample_at(0, inflight(0));
        sample.disk_free_bytes = Some(DISK_LOW_BYTES);
        assert_eq!(supervisor.poll(&sample), Vec::new());

        sample.disk_free_bytes = Some(DISK_LOW_BYTES - 1);
        let low = supervisor.poll(&sample);
        assert!(low.contains(&Effect::Degrade(DegradeReason::DiskLow)));
        assert!(low.contains(&Effect::SetJpegQuality(DEGRADED_JPEG_QUALITY)));
        assert!(low.contains(&Effect::SetIdleCaptures(false)));
        assert!(!low.contains(&Effect::SetDiskBlocked(true)));

        sample.disk_free_bytes = Some(DISK_LOW_BYTES + 1);
        assert_eq!(supervisor.poll(&sample), Vec::new());
        assert_eq!(supervisor.state(), CaptureState::Degraded(DegradeReason::DiskLow));

        sample.disk_free_bytes = Some(DISK_LOW_CLEAR_BYTES);
        let recovered = supervisor.poll(&sample);
        assert!(recovered.contains(&Effect::Resume));
        assert!(recovered.contains(&Effect::SetJpegQuality(70)));
        assert!(recovered.contains(&Effect::SetIdleCaptures(true)));
        assert_eq!(supervisor.state(), CaptureState::Running);

        sample.disk_free_bytes = Some(DISK_FULL_BYTES - 1);
        let full = supervisor.poll(&sample);
        assert!(full.contains(&Effect::Fault(FaultReason::DiskFull)));
        assert!(full.contains(&Effect::SetDiskBlocked(true)));
        assert!(full.contains(&Effect::NotifyUser(super::DISK_FULL_NOTICE)));
        assert_eq!(supervisor.state(), CaptureState::Faulted(FaultReason::DiskFull));

        sample.disk_free_bytes = Some(DISK_LOW_CLEAR_BYTES + DISK_LOW_BYTES);
        let stayed = supervisor.poll(&sample);
        assert!(!stayed.contains(&Effect::Resume));
        assert_eq!(supervisor.state(), CaptureState::Faulted(FaultReason::DiskFull));
        assert!(!supervisor.health(0).healthy());
    }

    #[test]
    fn a_database_fault_offers_doctor_and_does_not_clear_itself() {
        let mut supervisor = running();
        let mut sample = sample_at(0, inflight(0));
        sample.db_fault = true;
        let effects = supervisor.poll(&sample);
        assert!(effects.contains(&Effect::Fault(FaultReason::DbFault)));
        assert!(effects.contains(&Effect::NotifyUser(super::DB_FAULT_NOTICE)));
        let report = supervisor.health(0);
        assert!(!report.db_ok);
        assert_eq!(report.recovery, Some(DOCTOR_COMMAND));
        assert!(report.reasons.contains(&HealthReason::DbFault));
        assert!(!report.healthy());
        let again = supervisor.poll(&sample);
        assert!(!again.contains(&Effect::Fault(FaultReason::DbFault)));
        assert_eq!(supervisor.state(), CaptureState::Faulted(FaultReason::DbFault));
    }

    #[test]
    fn crash_loop_stays_stopped_and_screen_loss_faults() {
        let supervisor = Supervisor::new(CaptureState::Stopped(StopReason::CrashLoop), 70);
        let report = supervisor.health(0);
        assert_eq!(report.state, HealthState::Stopped);
        assert!(report.reasons.contains(&HealthReason::CrashLoop));
        assert!(!report.healthy());

        let mut supervisor = running();
        let mut sample = sample_at(0, inflight(1));
        sample.screen_recording = false;
        let effects = supervisor.poll(&sample);
        assert!(effects.contains(&Effect::Fault(FaultReason::PermissionRevoked)));
        assert!(!supervisor.health(0).healthy());
    }

    #[test]
    fn a_missing_ocr_language_degrades_and_is_named_in_health() {
        let mut supervisor = running();
        let mut sample = sample_at(0, inflight(1));
        sample.ocr_language = false;
        let effects = supervisor.poll(&sample);
        assert!(effects.contains(&Effect::Degrade(DegradeReason::NoOcrLanguage)));
        assert_eq!(supervisor.state(), CaptureState::Degraded(DegradeReason::NoOcrLanguage));
        assert!(supervisor.health(0).reasons.contains(&HealthReason::NoOcrLanguage));

        // Accessibility is named first when both are missing.
        let mut supervisor = running();
        sample.accessibility = false;
        let effects = supervisor.poll(&sample);
        assert!(effects.contains(&Effect::Degrade(DegradeReason::NoAx)));
    }

    #[test]
    fn backoff_doubles_until_five_minutes() {
        let clock = TestClock::new(0);
        let mut supervisor = running();
        let mut triggers = 1;
        let _ = supervisor.poll(&sample_at(clock.now_ms(), inflight(triggers)));
        let mut gaps = Vec::new();
        let mut previous = None;
        for _ in 0..1_200 {
            clock.advance(1_000);
            triggers += 1;
            let effects = supervisor.poll(&sample_at(clock.now_ms(), inflight(triggers)));
            if restarts(&effects) == 1 {
                if let Some(then) = previous {
                    gaps.push(clock.now_ms() - then);
                }
                previous = Some(clock.now_ms());
                if gaps.len() == 6 {
                    break;
                }
            }
        }
        assert_eq!(
            gaps,
            vec![
                RESTART_BACKOFF_START_MS,
                RESTART_BACKOFF_START_MS * 2,
                RESTART_BACKOFF_START_MS * 4,
                RESTART_BACKOFF_START_MS * 8,
                RESTART_BACKOFF_MAX_MS,
                RESTART_BACKOFF_MAX_MS,
            ]
        );
    }

    #[test]
    fn a_stale_persist_is_degraded_within_125_seconds_and_not_healthy() {
        let mut supervisor = running();
        let mut stored = inflight(1);
        stored.persisted = 1;
        let _ = supervisor.poll(&sample_at(0, stored));
        let mut waiting = stored;
        waiting.triggers = 2;
        let _ = supervisor.poll(&sample_at(0, waiting));

        let mut early_stats = waiting;
        early_stats.triggers = 3;
        let early = supervisor.poll(&sample_at(STALL_AFTER_MS - 1, early_stats));
        assert_eq!(restarts(&early), 0);
        assert!(supervisor.health(STALL_AFTER_MS - 1).healthy());

        let mut stuck = waiting;
        stuck.triggers = 4;
        let stalled = supervisor.poll(&sample_at(125_000, stuck));
        assert!(stalled.contains(&Effect::Degrade(DegradeReason::Stalled)));
        assert_eq!(restarts(&stalled), 1);
        let report = supervisor.health(125_000);
        assert_eq!(report.last_frame_persisted_at, Some(0));
        assert!(
            125_000_i64.saturating_sub(report.last_frame_persisted_at.unwrap_or(0))
                >= STALL_AFTER_MS
        );
        assert_ne!(report.state, HealthState::Running);
        assert!(!report.healthy());
    }

    #[test]
    fn hovering_around_five_gigabytes_does_not_flap() {
        let mut supervisor = running();
        let mut sample = sample_at(0, inflight(0));
        let hover = [
            DISK_LOW_BYTES,
            DISK_LOW_BYTES - 1,
            DISK_LOW_BYTES,
            DISK_LOW_BYTES + 1,
            DISK_LOW_BYTES - 4_096,
            DISK_LOW_BYTES + 8_192,
            DISK_LOW_CLEAR_BYTES - 1,
            DISK_LOW_BYTES + 1,
            DISK_LOW_CLEAR_BYTES,
        ];
        let mut entered = 0_u32;
        let mut left = 0_u32;
        let mut previous = CaptureState::Running;
        let mut states = Vec::new();
        for free in hover {
            sample.disk_free_bytes = Some(free);
            let _ = supervisor.poll(&sample);
            let state = supervisor.state();
            if previous == CaptureState::Running
                && state == CaptureState::Degraded(DegradeReason::DiskLow)
            {
                entered += 1;
            }
            if previous == CaptureState::Degraded(DegradeReason::DiskLow)
                && state == CaptureState::Running
            {
                left += 1;
            }
            previous = state;
            states.push(state);
        }
        assert_eq!(entered, 1);
        assert_eq!(left, 1);
        assert_eq!(states[0], CaptureState::Running);
        assert!(states[1..=7]
            .iter()
            .all(|state| *state == CaptureState::Degraded(DegradeReason::DiskLow)));
        assert_eq!(states[8], CaptureState::Running);
        assert_eq!(supervisor.adjustments().jpeg_quality, 70);
    }
}
