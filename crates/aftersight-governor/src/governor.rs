//! The governor: reads inputs off the hot path, applies the policy, and
//! hands out permits and pool threads.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aftersight_core::{GovernorHealth, LatencyHistogram, Metrics};
use tokio::sync::watch;

use crate::inputs::{lock, CpuSource, FixedInputs, PowerSource, ThermalSource, ThreadQos};
use crate::permit::{Admission, Cost, Permit, WorkClass};
use crate::policy::{power_kind, Decision, GovernorConfig, Inputs, Policy};
use crate::pool::{JobHandle, MlPool, Pools};
use crate::GovernorError;

/// The platform readers.
#[derive(Clone)]
pub struct GovernorSources {
    /// Power source and Low Power Mode.
    pub power: Arc<dyn PowerSource>,
    /// Thermal state.
    pub thermal: Arc<dyn ThermalSource>,
    /// Process CPU time.
    pub cpu: Arc<dyn CpuSource>,
    /// Thread `QoS`.
    pub qos: Arc<dyn ThreadQos>,
}

impl GovernorSources {
    /// All four from one [`FixedInputs`].
    #[must_use]
    pub fn fixed(inputs: &Arc<FixedInputs>) -> Self {
        Self {
            power: Arc::clone(inputs) as Arc<dyn PowerSource>,
            thermal: Arc::clone(inputs) as Arc<dyn ThermalSource>,
            cpu: Arc::clone(inputs) as Arc<dyn CpuSource>,
            qos: Arc::clone(inputs) as Arc<dyn ThreadQos>,
        }
    }
}

struct Readings {
    policy: Policy,
    inputs: Inputs,
    latency: VecDeque<(Instant, LatencyHistogram)>,
    cpu: Option<(Instant, Duration)>,
}

/// Owns the ML pools and decides when ML may run. See the crate docs.
pub struct Governor {
    config: GovernorConfig,
    sources: GovernorSources,
    metrics: Arc<Metrics>,
    admission: Arc<Admission>,
    pools: Pools,
    readings: Mutex<Readings>,
    state: watch::Sender<GovernorHealth>,
}

impl std::fmt::Debug for Governor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Governor").field("state", &self.state()).finish_non_exhaustive()
    }
}

impl Governor {
    /// A governor that has read nothing yet (everything allowed) until the
    /// first [`Governor::poll_now`] or [`Governor::start`].
    #[must_use]
    pub fn new(
        config: GovernorConfig,
        sources: GovernorSources,
        metrics: Arc<Metrics>,
    ) -> Arc<Self> {
        let admission = Arc::new(Admission::new(config.max_ml_cores, Decision::default()));
        let pools = Pools::new(Arc::clone(&sources.qos));
        let now = Instant::now();
        let mut latency = VecDeque::new();
        latency.push_back((now, metrics.capture_latency()));
        let initial = GovernorHealth {
            max_ml_cores: config.max_ml_cores,
            diarize: true,
            embed: true,
            backfill: true,
            ..GovernorHealth::default()
        };
        let (state, _) = watch::channel(initial);
        Arc::new(Self {
            config,
            sources,
            metrics,
            admission,
            pools,
            readings: Mutex::new(Readings {
                policy: Policy::new(),
                inputs: Inputs::default(),
                latency,
                cpu: None,
            }),
            state,
        })
    }

    /// A governor on mains power at nominal temperature that never sheds
    /// on its own: for a pipeline built without the daemon's governor.
    #[must_use]
    pub fn standalone() -> Arc<Self> {
        let inputs = Arc::new(FixedInputs::new());
        Self::new(
            GovernorConfig::default(),
            GovernorSources::fixed(&inputs),
            Arc::new(Metrics::new()),
        )
    }

    /// Its settings.
    #[must_use]
    pub const fn config(&self) -> &GovernorConfig {
        &self.config
    }

    /// Waits for a permit for `class` costing `cost` cores.
    pub async fn acquire(&self, class: WorkClass, cost: Cost) -> Permit {
        self.admission.acquire(class, cost).await
    }

    /// A permit now, or `None`.
    #[must_use]
    pub fn try_acquire(&self, class: WorkClass, cost: Cost) -> Option<Permit> {
        self.admission.try_acquire(class, cost)
    }

    /// Blocks until a permit is granted or `deadline` passes. For work on
    /// pool threads.
    #[must_use]
    pub fn acquire_until(&self, class: WorkClass, cost: Cost, deadline: Instant) -> Option<Permit> {
        self.admission.acquire_until(class, cost, deadline)
    }

    /// True when `class` may run now (a permit could be granted if cores
    /// were free).
    #[must_use]
    pub fn allows(&self, class: WorkClass) -> bool {
        lock(&self.admission.slots).allowed(class)
    }

    /// Runs `job` on `pool`'s thread, after the jobs already queued there.
    ///
    /// # Errors
    ///
    /// [`GovernorError::PoolStopped`] when the thread cannot be started.
    pub fn spawn_on(
        &self,
        pool: MlPool,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<JobHandle, GovernorError> {
        self.pools.spawn(pool, job)
    }

    /// Whether a meeting is in progress: with battery saving or shed level
    /// 2, STT runs only then.
    pub fn set_meeting_active(&self, active: bool) {
        let mut slots = lock(&self.admission.slots);
        if slots.meeting == active {
            return;
        }
        slots.meeting = active;
        drop(slots);
        self.admission.wake();
    }

    /// The current decision.
    #[must_use]
    pub fn decision(&self) -> Decision {
        lock(&self.admission.slots).decision.clone()
    }

    /// State for the health report, with the cores held right now.
    #[must_use]
    pub fn state(&self) -> GovernorHealth {
        let mut state = self.state.borrow().clone();
        state.cores_in_use = lock(&self.admission.slots).used;
        state
    }

    /// Changes of decision or machine state (not of every latency sample).
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<GovernorHealth> {
        self.state.subscribe()
    }

    /// Reads every input now and applies the policy.
    pub fn poll_now(&self) {
        self.poll(Instant::now(), true);
    }

    /// Reads capture latency only (the 1 s tick) and applies the policy.
    pub fn poll_latency(&self) {
        self.poll(Instant::now(), false);
    }

    /// Polls at `now` (tests use a synthetic clock).
    pub fn poll_at(&self, now: Instant, slow: bool) {
        self.poll(now, slow);
    }

    fn poll(&self, now: Instant, slow: bool) {
        let mut readings = lock(&self.readings);
        if slow {
            readings.inputs.power = self.sources.power.snapshot();
            readings.inputs.thermal = self.sources.thermal.state();
            let cpu = self.sources.cpu.cpu_time();
            readings.inputs.process_cpu_percent = match (readings.cpu, cpu) {
                (Some((then, before)), Some(after)) => {
                    let wall = now.saturating_duration_since(then).as_millis();
                    let used = after.saturating_sub(before).as_millis();
                    (wall > 0).then(|| u32::try_from(used * 100 / wall).unwrap_or(u32::MAX))
                }
                _ => None,
            };
            readings.cpu = cpu.map(|time| (now, time));
        }
        let current = self.metrics.capture_latency();
        readings.latency.push_back((now, current));
        let window = self.config.latency_window;
        // Keep one copy at or before the window start as the base.
        while readings.latency.len() > 2
            && readings
                .latency
                .get(1)
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= window)
        {
            readings.latency.pop_front();
        }
        let base =
            readings.latency.front().map_or_else(LatencyHistogram::default, |(_, copy)| *copy);
        readings.inputs.capture_p95_ms = current.since(&base).p95_ms();
        let inputs = readings.inputs;
        let decision = readings.policy.decide(&self.config, &inputs, now);
        drop(readings);
        self.apply(&inputs, decision);
    }

    fn apply(&self, inputs: &Inputs, decision: Decision) {
        let mut slots = lock(&self.admission.slots);
        let changed = slots.decision != decision;
        if changed {
            tracing::info!(
                stt = decision.stt.as_str(),
                stt_model = decision.stt_model.as_str(),
                embed = decision.embed,
                backfill = decision.backfill,
                shed_level = decision.shed_level,
                reasons = ?decision.reasons.iter().map(|reason| reason.as_str()).collect::<Vec<_>>(),
                "governor decision changed"
            );
            slots.decision = decision.clone();
        }
        let used = slots.used;
        drop(slots);
        if changed {
            self.admission.wake();
        }
        let health = GovernorHealth {
            power: power_kind(inputs.power),
            battery_percent: inputs.power.battery_percent,
            low_power_mode: inputs.power.low_power_mode,
            thermal: inputs.thermal,
            process_cpu_percent: inputs.process_cpu_percent,
            capture_p95_ms: inputs.capture_p95_ms,
            shed_level: decision.shed_level,
            stt: decision.stt,
            stt_model: decision.stt_model,
            diarize: decision.diarize,
            embed: decision.embed,
            backfill: decision.backfill,
            max_ml_cores: self.config.max_ml_cores,
            cores_in_use: used,
            reasons: decision.reasons,
        };
        // Subscribers hear of decisions and machine state, not of every
        // latency or CPU sample; `state()` always has the latest values.
        self.state.send_if_modified(|current| {
            let notify = !current.same_decision(&health);
            *current = health;
            notify
        });
    }

    /// Starts the poller thread: latency every `latency_poll`, everything
    /// every `poll`. It stops when the returned [`Poller`] is dropped.
    ///
    /// # Errors
    ///
    /// [`GovernorError::PoolStopped`] when the thread cannot be started.
    pub fn start(self: &Arc<Self>) -> Result<Poller, GovernorError> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let governor = Arc::clone(self);
        let signal = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("aftersight-governor".to_owned())
            .spawn(move || {
                let tick = governor.config.latency_poll.max(Duration::from_millis(10));
                let slow_every = governor.config.poll.max(tick);
                let mut last_slow: Option<Instant> = None;
                loop {
                    let now = Instant::now();
                    let slow = last_slow.is_none_or(|at| now.duration_since(at) >= slow_every);
                    if slow {
                        last_slow = Some(now);
                    }
                    governor.poll(now, slow);
                    let (flag, condvar) = &*signal;
                    let guard = lock(flag);
                    let (guard, _) = match condvar.wait_timeout_while(guard, tick, |stop| !*stop) {
                        Ok(result) => result,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if *guard {
                        break;
                    }
                }
            })
            .map_err(|_| GovernorError::PoolStopped)?;
        Ok(Poller { stop, thread: Some(thread) })
    }
}

/// The running poller. Dropping it stops and joins the thread.
pub struct Poller {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Poller {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Poller").finish_non_exhaustive()
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        let (flag, condvar) = &*self.stop;
        *lock(flag) = true;
        condvar.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
