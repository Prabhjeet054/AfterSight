//! Running a lens: admission (rate limit, one run per lens, governor
//! permit), execution on the lens pool under fuel, epoch and memory limits,
//! and accounting (`lens_runs`, quarantine).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_config::LensSettings;
use aftersight_core::{Clock, LensId};
use aftersight_db::{DbWriter, LensRunOutcome, LensRunTally, LensRunWrite, LENS_QUARANTINE_AFTER};
use aftersight_governor::{Cost, Governor, MlPool, WorkClass};
use wasmtime::component::Component;
use wasmtime::{Store, Trap, UpdateDeadline};

use crate::bindings::aftersight::lens::types::{LensEvent, Schedule};
use crate::bindings::LensPre;
use crate::cache::ComponentCache;
use crate::capability::{Capability, GrantedCaps};
use crate::engine::LensEngine;
use crate::error::LensError;
use crate::host::{CallTally, Grant, HostState, Stop};
use crate::limits::{LensLimits, MAX_WALL_TIMEOUT};
use crate::services::LensServices;

/// How long a run waits for a governor permit before it is refused.
pub const DEFAULT_PERMIT_WAIT: Duration = Duration::from_secs(60);

/// Window for `max_runs_per_hour`.
const RATE_WINDOW: Duration = Duration::from_secs(3_600);

/// Records runs. The daemon's is [`DbRunRecorder`].
pub trait RunRecorder: Send + Sync {
    /// Writes one `lens_runs` row and applies the quarantine rule.
    ///
    /// # Errors
    ///
    /// [`LensError::Record`].
    fn record(&self, run: LensRunWrite) -> Result<LensRunTally, LensError>;
}

/// Records through the database writer. Call [`LensRuntime::run`] from a
/// blocking thread (not from inside an async task): this blocks on the
/// writer.
#[derive(Clone)]
pub struct DbRunRecorder {
    writer: DbWriter,
    runtime: tokio::runtime::Handle,
}

impl DbRunRecorder {
    /// A recorder that writes through `writer` on `runtime`.
    #[must_use]
    pub const fn new(writer: DbWriter, runtime: tokio::runtime::Handle) -> Self {
        Self { writer, runtime }
    }
}

impl RunRecorder for DbRunRecorder {
    fn record(&self, run: LensRunWrite) -> Result<LensRunTally, LensError> {
        self.runtime.block_on(self.writer.record_lens_run(run)).map_err(|_| LensError::Record)
    }
}

/// Per-lens admission state.
#[derive(Debug, Default)]
struct Slot {
    busy: AtomicBool,
    quarantined: AtomicBool,
    failures: AtomicU32,
    recent: Mutex<VecDeque<Instant>>,
}

/// Releases the lens's one-run-at-a-time flag.
struct Busy(Arc<Slot>);

impl Busy {
    fn take(slot: &Arc<Slot>) -> Option<Self> {
        slot.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(slot)))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

/// A lens ready to run: its imports checked, its limits and grants fixed.
#[derive(Clone)]
pub struct LoadedLens {
    id: LensId,
    pre: LensPre<HostState>,
    caps: Arc<GrantedCaps>,
    limits: LensLimits,
    slot: Arc<Slot>,
    name: Arc<str>,
    key: Option<Arc<aftersight_crypto::LensKey>>,
}

impl std::fmt::Debug for LoadedLens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedLens").field("id", &self.id).finish_non_exhaustive()
    }
}

impl LoadedLens {
    /// The lens id.
    #[must_use]
    pub const fn id(&self) -> LensId {
        self.id
    }

    /// Its limits.
    #[must_use]
    pub const fn limits(&self) -> LensLimits {
        self.limits
    }

    /// Quarantined: no further run starts.
    #[must_use]
    pub fn is_quarantined(&self) -> bool {
        self.slot.quarantined.load(Ordering::Acquire)
    }

    /// The name suggestions are labelled with ("from <name>") and the egress
    /// preview shows. Defaults to `lens <id>`.
    #[must_use]
    pub fn with_name(mut self, name: &str) -> Self {
        self.name = Arc::from(name);
        self
    }

    /// The lens's own key: storage values are sealed with it. Without one,
    /// every storage call gets `unavailable`.
    #[must_use]
    pub fn with_storage_key(mut self, key: aftersight_crypto::LensKey) -> Self {
        self.key = Some(Arc::new(key));
        self
    }

    /// The label name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What the user granted it.
    #[must_use]
    pub fn caps(&self) -> &GrantedCaps {
        &self.caps
    }
}

impl LensEngine {
    /// Prepares a compiled component: every import is checked here, so a
    /// component that imports anything the host does not link never runs.
    ///
    /// `quarantined` is the lens's stored state (`lenses.state`).
    ///
    /// # Errors
    ///
    /// [`LensError::UnknownImport`] or [`LensError::Invalid`].
    pub fn load(
        &self,
        id: LensId,
        component: &Component,
        caps: GrantedCaps,
        limits: LensLimits,
        quarantined: bool,
    ) -> Result<LoadedLens, LensError> {
        let pre = self.prepare(component)?;
        let slot = Arc::new(Slot::default());
        slot.quarantined.store(quarantined, Ordering::Release);
        let name = Arc::from(format!("lens {}", id.as_raw()));
        Ok(LoadedLens { id, pre, caps: Arc::new(caps), limits, slot, name, key: None })
    }

    /// [`Self::load`] from wasm bytes, through the encrypted cache when one
    /// is given.
    ///
    /// # Errors
    ///
    /// As [`Self::compile`] and [`Self::load`].
    pub fn load_wasm(
        &self,
        id: LensId,
        wasm: &[u8],
        key: &aftersight_crypto::LensKey,
        cache: Option<&ComponentCache>,
        caps: GrantedCaps,
        limits: LensLimits,
    ) -> Result<LoadedLens, LensError> {
        let component = match cache {
            Some(cache) => cache.load_or_compile(self, id, key, wasm)?.0,
            None => self.compile(wasm)?,
        };
        self.load(id, &component, caps, limits, false)
    }
}

/// What one run did. Never holds lens output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunReport {
    /// How it ended.
    pub outcome: LensRunOutcome,
    /// Short machine code.
    pub error_code: Option<&'static str>,
    /// Wall time inside the store.
    pub duration: Duration,
    /// Fuel consumed.
    pub fuel_used: u64,
    /// Peak linear memory, bytes.
    pub mem_peak: u64,
    /// A `lens_runs` row was written.
    pub recorded: bool,
    /// The lens is quarantined after this run.
    pub quarantined: bool,
    /// Its capability-gated host calls, as counts (also in `lens_runs`).
    pub calls: CallTally,
}

impl RunReport {
    fn refused(code: &'static str, quarantined: bool) -> Self {
        Self {
            outcome: LensRunOutcome::Refused,
            error_code: Some(code),
            duration: Duration::ZERO,
            fuel_used: 0,
            mem_peak: 0,
            recorded: false,
            quarantined,
            calls: CallTally::default(),
        }
    }
}

/// Measurements from the pool thread.
struct Measured {
    outcome: LensRunOutcome,
    error_code: Option<&'static str>,
    duration: Duration,
    fuel_used: u64,
    mem_peak: u64,
    calls: CallTally,
}

impl Measured {
    fn refused(code: &'static str, duration: Duration) -> Self {
        Self {
            outcome: LensRunOutcome::Refused,
            error_code: Some(code),
            duration,
            fuel_used: 0,
            mem_peak: 0,
            calls: CallTally::default(),
        }
    }
}

/// The `lens_runs.trigger` label.
#[must_use]
pub const fn trigger_label(event: &LensEvent) -> &'static str {
    match event {
        LensEvent::MeetingEnded(_) => "meeting_ended",
        LensEvent::EpisodeEnded(_) => "episode_ended",
        LensEvent::ScheduleTick(Schedule::Daily) => "schedule_daily",
        LensEvent::ScheduleTick(Schedule::Hourly) => "schedule_hourly",
        LensEvent::Manual(_) => "manual",
    }
}

/// Runs lenses.
pub struct LensRuntime {
    engine: LensEngine,
    governor: Arc<Governor>,
    recorder: Arc<dyn RunRecorder>,
    services: Arc<dyn LensServices>,
    clock: Arc<dyn Clock>,
    enabled: bool,
    permit_wait: Duration,
}

impl std::fmt::Debug for LensRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LensRuntime").field("enabled", &self.enabled).finish_non_exhaustive()
    }
}

impl LensRuntime {
    /// A runtime. `settings.enabled = false` refuses every run.
    #[must_use]
    pub fn new(
        engine: LensEngine,
        governor: Arc<Governor>,
        recorder: Arc<dyn RunRecorder>,
        services: Arc<dyn LensServices>,
        clock: Arc<dyn Clock>,
        settings: &LensSettings,
    ) -> Self {
        Self {
            engine,
            governor,
            recorder,
            services,
            clock,
            enabled: settings.enabled,
            permit_wait: DEFAULT_PERMIT_WAIT,
        }
    }

    /// How long a run waits for a governor permit.
    #[must_use]
    pub const fn with_permit_wait(mut self, wait: Duration) -> Self {
        self.permit_wait = wait;
        self
    }

    /// Runs `lens` for `event` and blocks until it ends.
    ///
    /// Refused without a `lens_runs` row: lenses disabled, lens quarantined.
    /// Refused with a row (outcome `refused`, not a failure): over
    /// `max_runs_per_hour` (`rate_limited`), already running (`busy`), no
    /// governor permit in time (`governor`), pool stopped (`pool`). Every run
    /// that starts is recorded with its fuel, peak memory, duration and
    /// outcome; [`LENS_QUARANTINE_AFTER`] consecutive failures quarantine it.
    #[must_use = "the report says whether the run was refused"]
    pub fn run(&self, lens: &LoadedLens, event: LensEvent) -> RunReport {
        let started_at = self.clock.now_ms();
        let trigger = trigger_label(&event);
        if !self.enabled {
            return RunReport::refused("disabled", lens.is_quarantined());
        }
        if lens.is_quarantined() {
            return RunReport::refused("quarantined", true);
        }
        // The scheduler picks who to run; the grant is checked here as well.
        let needs = match event {
            LensEvent::ScheduleTick(Schedule::Daily) => Some(Capability::ScheduleDaily),
            LensEvent::ScheduleTick(Schedule::Hourly) => Some(Capability::ScheduleHourly),
            _ => None,
        };
        if needs.is_some_and(|cap| !lens.caps.has(&cap)) {
            return self.refuse(lens, trigger, started_at, "not_granted");
        }
        if !Self::within_rate(lens) {
            return self.refuse(lens, trigger, started_at, "rate_limited");
        }
        let Some(busy) = Busy::take(&lens.slot) else {
            return self.refuse(lens, trigger, started_at, "busy");
        };
        let deadline = Instant::now() + self.permit_wait;
        let Some(permit) = self.governor.acquire_until(WorkClass::Lens, Cost::ONE, deadline) else {
            return self.refuse(lens, trigger, started_at, "governor");
        };
        lock(&lens.slot.recent).push_back(Instant::now());

        let (tx, rx) = mpsc::channel();
        let job = {
            let engine = self.engine.clone();
            let pre = lens.pre.clone();
            let limits = lens.limits;
            let grant = Grant {
                name: Arc::clone(&lens.name),
                caps: Arc::clone(&lens.caps),
                key: lens.key.clone(),
            };
            let services = Arc::clone(&self.services);
            let state = HostState::new(
                lens.id,
                grant,
                Arc::clone(&services),
                Arc::clone(&self.clock),
                &limits,
                Some(permit),
            );
            let id = lens.id;
            move || {
                let _busy = busy;
                let (measured, receipts) = execute(&engine, &pre, state, &limits, &event);
                // Whatever the outcome, the lens saw these records.
                if !receipts.is_empty() {
                    services.record_received(id, &receipts);
                }
                let _ = tx.send(measured);
            }
        };
        if self.governor.spawn_on(MlPool::Lens, job).is_err() {
            return self.refuse(lens, trigger, started_at, "pool");
        }
        // The run's own deadline stops the wasm; this bounds a host service
        // that never returns, plus time queued behind another lens.
        let patience = lens.limits.wall_timeout + MAX_WALL_TIMEOUT * 2;
        let measured = rx
            .recv_timeout(patience)
            .unwrap_or_else(|_| Measured::refused("host_stalled", patience));
        self.account(lens, trigger, started_at, &measured)
    }

    fn within_rate(lens: &LoadedLens) -> bool {
        let now = Instant::now();
        let mut recent = lock(&lens.slot.recent);
        while recent.front().is_some_and(|at| now.duration_since(*at) >= RATE_WINDOW) {
            recent.pop_front();
        }
        recent.len() < usize::try_from(lens.limits.max_runs_per_hour).unwrap_or(usize::MAX)
    }

    fn refuse(
        &self,
        lens: &LoadedLens,
        trigger: &str,
        started_at: i64,
        code: &'static str,
    ) -> RunReport {
        self.account(lens, trigger, started_at, &Measured::refused(code, Duration::ZERO))
    }

    fn account(
        &self,
        lens: &LoadedLens,
        trigger: &str,
        started_at: i64,
        m: &Measured,
    ) -> RunReport {
        // A local streak too, so a lens is quarantined even if the database
        // write fails.
        let local = if m.outcome.is_failure() {
            lens.slot.failures.fetch_add(1, Ordering::AcqRel) + 1
        } else if m.outcome == LensRunOutcome::Ok {
            lens.slot.failures.store(0, Ordering::Release);
            0
        } else {
            lens.slot.failures.load(Ordering::Acquire)
        };
        let write = LensRunWrite {
            lens_id: lens.id.as_raw(),
            trigger: trigger.to_owned(),
            started_at,
            duration_ms: u64::try_from(m.duration.as_millis()).unwrap_or(u64::MAX),
            fuel_used: m.fuel_used,
            mem_peak: m.mem_peak,
            outcome: m.outcome,
            error_code: m.error_code.map(str::to_owned),
            cap_calls: m.calls.to_json(),
        };
        let tally = self.recorder.record(write);
        let quarantine = tally.as_ref().is_ok_and(|tally| tally.quarantined_now)
            || (m.outcome.is_failure() && local >= LENS_QUARANTINE_AFTER);
        if quarantine && !lens.slot.quarantined.swap(true, Ordering::AcqRel) {
            tracing::warn!(lens = lens.id.as_raw(), "lens quarantined after repeated failures");
        }
        if tally.is_err() {
            tracing::warn!(lens = lens.id.as_raw(), "lens run could not be recorded");
        }
        RunReport {
            outcome: m.outcome,
            error_code: m.error_code,
            duration: m.duration,
            fuel_used: m.fuel_used,
            mem_peak: m.mem_peak,
            recorded: tally.is_ok(),
            quarantined: lens.is_quarantined(),
            calls: m.calls,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One invocation in a fresh store, on the lens pool thread. Returns the
/// measurements and the records the lens received.
fn execute(
    engine: &LensEngine,
    pre: &LensPre<HostState>,
    mut state: HostState,
    limits: &LensLimits,
    event: &LensEvent,
) -> (Measured, Vec<crate::wit::SourceRef>) {
    let _ticking = engine.tick();
    state.receive_event(event);
    let mut store = Store::new(engine.engine(), state);
    store.limiter(|state| &mut state.limiter);
    let started = Instant::now();
    if store.set_fuel(limits.fuel).is_err() {
        let measured = Measured {
            outcome: LensRunOutcome::Trap,
            error_code: Some("fuel_setup"),
            duration: started.elapsed(),
            fuel_used: 0,
            mem_peak: 0,
            calls: CallTally::default(),
        };
        return (measured, Vec::new());
    }
    // Every tick (10 ms) checks the wall-clock deadline and the permit.
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|mut hook| {
        hook.data_mut().check_run()?;
        Ok(UpdateDeadline::Continue(1))
    });
    let result =
        pre.instantiate(&mut store).and_then(|instance| instance.call_handle(&mut store, event));
    let duration = started.elapsed();
    let fuel_used = limits.fuel.saturating_sub(store.get_fuel().unwrap_or(0));
    let data = store.data();
    let (outcome, error_code) = classify(&result, data);
    let measured = Measured {
        outcome,
        error_code,
        duration,
        fuel_used,
        mem_peak: data.limiter.peak as u64,
        calls: data.tally,
    };
    (measured, data.receipts())
}

fn classify(
    result: &wasmtime::Result<Result<(), String>>,
    state: &HostState,
) -> (LensRunOutcome, Option<&'static str>) {
    let err = match result {
        Ok(Ok(())) => return (LensRunOutcome::Ok, None),
        // The lens's own error: counted as a completed run, its text dropped.
        Ok(Err(_)) => return (LensRunOutcome::Ok, Some("lens_error")),
        Err(err) => err,
    };
    match state.stop {
        Some(Stop::Deadline) => return (LensRunOutcome::Timeout, Some("wall_clock")),
        Some(Stop::Revoked) => return (LensRunOutcome::Refused, Some("revoked")),
        Some(Stop::Misuse(code)) => return (LensRunOutcome::Trap, Some(code)),
        None => {}
    }
    if state.limiter.hit {
        return (LensRunOutcome::Memory, Some("memory_limit"));
    }
    match err.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => (LensRunOutcome::Fuel, Some("fuel")),
        Some(Trap::Interrupt) => (LensRunOutcome::Timeout, Some("wall_clock")),
        Some(Trap::StackOverflow) => (LensRunOutcome::Trap, Some("stack_overflow")),
        Some(Trap::UnreachableCodeReached) => (LensRunOutcome::Trap, Some("unreachable")),
        Some(Trap::MemoryOutOfBounds) => (LensRunOutcome::Trap, Some("memory_out_of_bounds")),
        Some(_) => (LensRunOutcome::Trap, Some("trap")),
        None => (LensRunOutcome::Trap, Some("host_error")),
    }
}
