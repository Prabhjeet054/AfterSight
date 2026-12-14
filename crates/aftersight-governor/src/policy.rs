//! The policy: a pure function of sampled inputs and its own hysteresis
//! state. No clock, no I/O; the tests drive it with plain values.

use std::time::{Duration, Instant};

use aftersight_config::GovernorSettings;
use aftersight_core::{GovernorReason, PowerKind, SttMode, SttModelChoice, ThermalLevel};

use crate::inputs::PowerSnapshot;

/// Highest shed level: all STT and diarization wait.
pub const MAX_SHED_LEVEL: u8 = 3;

/// Governor settings. [`GovernorConfig::from_settings`] takes the
/// user-facing ones; the rest are fixed budgets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GovernorConfig {
    /// On battery below this percentage, background ML pauses (0 never).
    pub pause_ml_on_battery_below: u8,
    /// Battery must reach `pause_ml_on_battery_below + this` to resume.
    pub battery_resume_margin: u8,
    /// Most cores held by ML permits at once.
    pub max_ml_cores: u32,
    /// React to thermal pressure.
    pub thermal_backoff: bool,
    /// After serious or critical, how long the state must stay fair or
    /// better before work resumes.
    pub thermal_resume_after: Duration,
    /// Screen capture latency budget (trigger accepted to frame persisted),
    /// p95 over [`Self::latency_window`].
    pub capture_p95_budget_ms: u32,
    /// Window for the capture p95.
    pub latency_window: Duration,
    /// A breach that lasts this long at one shed level sheds the next; a
    /// recovery that lasts this long lowers the level by one.
    pub shed_step_after: Duration,
    /// Shed background ML while this process uses more than this much CPU,
    /// in percent of one core. `None` derives it from `max_ml_cores`.
    pub cpu_shed_percent: Option<u32>,
    /// Power, thermal, and CPU are read this often.
    pub poll: Duration,
    /// Capture latency is read this often (cheap: atomics only).
    pub latency_poll: Duration,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self::from_settings(&GovernorSettings::default())
    }
}

impl GovernorConfig {
    /// From `[governor]` settings (already validated and tightened).
    #[must_use]
    pub fn from_settings(settings: &GovernorSettings) -> Self {
        Self {
            pause_ml_on_battery_below: u8::try_from(settings.pause_ml_on_battery_below.min(100))
                .unwrap_or(100),
            battery_resume_margin: 5,
            max_ml_cores: settings.max_ml_cores.max(1),
            thermal_backoff: settings.thermal_backoff,
            thermal_resume_after: Duration::from_secs(60),
            capture_p95_budget_ms: 2_500,
            latency_window: Duration::from_secs(10),
            shed_step_after: Duration::from_secs(10),
            cpu_shed_percent: None,
            poll: Duration::from_secs(10),
            latency_poll: Duration::from_secs(1),
        }
    }

    /// The CPU level above which background ML is shed: ML at its cap plus
    /// one core for capture and the rest of the daemon.
    #[must_use]
    pub fn cpu_limit_percent(&self) -> u32 {
        self.cpu_shed_percent.unwrap_or_else(|| (self.max_ml_cores + 1).saturating_mul(100))
    }
}

/// One set of readings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Inputs {
    /// Power.
    pub power: PowerSnapshot,
    /// Thermal state.
    pub thermal: ThermalLevel,
    /// This process's CPU since the previous reading, percent of one core.
    pub process_cpu_percent: Option<u32>,
    /// Capture p95 in the latency window; `None` without samples.
    pub capture_p95_ms: Option<u32>,
}

/// What may run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    /// Speech-to-text.
    pub stt: SttMode,
    /// Model for speech-to-text.
    pub stt_model: SttModelChoice,
    /// Diarization.
    pub diarize: bool,
    /// Embeddings.
    pub embed: bool,
    /// Transcription backfill.
    pub backfill: bool,
    /// Shed level from capture latency or CPU.
    pub shed_level: u8,
    /// Why anything is held back, sorted.
    pub reasons: Vec<GovernorReason>,
}

impl Default for Decision {
    fn default() -> Self {
        Self {
            stt: SttMode::Full,
            stt_model: SttModelChoice::Preferred,
            diarize: true,
            embed: true,
            backfill: true,
            shed_level: 0,
            reasons: Vec::new(),
        }
    }
}

/// Hysteresis memory.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    battery_low: bool,
    thermal_hot: bool,
    cool_since: Option<Instant>,
    latency_level: u8,
    /// Since when the current latency level has been breached, or has been
    /// recovered.
    breach_since: Option<Instant>,
    calm_since: Option<Instant>,
}

impl Policy {
    /// A policy that sheds nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies a reading taken at `now`.
    pub fn decide(&mut self, config: &GovernorConfig, inputs: &Inputs, now: Instant) -> Decision {
        self.battery(config, inputs.power);
        self.thermal(config, inputs.thermal, now);
        self.latency(config, inputs.capture_p95_ms, now);

        let mut reasons = Vec::new();
        if self.battery_low {
            reasons.push(GovernorReason::BatteryLow);
        }
        if inputs.power.low_power_mode {
            reasons.push(GovernorReason::LowPowerMode);
        }
        if self.thermal_hot {
            reasons.push(GovernorReason::Thermal);
        }
        if self.latency_level > 0 {
            reasons.push(GovernorReason::CaptureLatency);
        }
        let cpu_over =
            inputs.process_cpu_percent.is_some_and(|percent| percent > config.cpu_limit_percent());
        if cpu_over {
            reasons.push(GovernorReason::ProcessCpu);
        }
        reasons.sort();

        let shed_level = self.latency_level.max(u8::from(cpu_over));
        let saving_power = self.battery_low || inputs.power.low_power_mode;
        let background = !(saving_power || self.thermal_hot || shed_level >= 1);
        let stt = if shed_level >= MAX_SHED_LEVEL {
            SttMode::Paused
        } else if shed_level >= 2 || saving_power {
            SttMode::MeetingsOnly
        } else {
            SttMode::Full
        };
        Decision {
            stt,
            stt_model: if self.thermal_hot {
                SttModelChoice::Smallest
            } else {
                SttModelChoice::Preferred
            },
            diarize: stt != SttMode::Paused,
            embed: background,
            backfill: background && stt != SttMode::Paused,
            shed_level,
            reasons,
        }
    }

    fn battery(&mut self, config: &GovernorConfig, power: PowerSnapshot) {
        let threshold = config.pause_ml_on_battery_below;
        let on_battery = power.on_battery == Some(true);
        match (on_battery, power.battery_percent) {
            (true, Some(percent)) => {
                if percent < threshold {
                    self.battery_low = true;
                } else if percent >= threshold.saturating_add(config.battery_resume_margin) {
                    self.battery_low = false;
                }
            }
            // On battery with no charge reading: keep the last decision.
            (true, None) => {}
            _ => self.battery_low = false,
        }
    }

    fn thermal(&mut self, config: &GovernorConfig, level: ThermalLevel, now: Instant) {
        if !config.thermal_backoff {
            self.thermal_hot = false;
            self.cool_since = None;
            return;
        }
        if level.is_hot() {
            self.thermal_hot = true;
            self.cool_since = None;
            return;
        }
        if !self.thermal_hot {
            return;
        }
        // Unknown is not proof of cooling.
        if level == ThermalLevel::Unknown {
            self.cool_since = None;
            return;
        }
        let since = *self.cool_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= config.thermal_resume_after {
            self.thermal_hot = false;
            self.cool_since = None;
        }
    }

    fn latency(&mut self, config: &GovernorConfig, p95: Option<u32>, now: Instant) {
        let budget = config.capture_p95_budget_ms;
        let breach = p95.is_some_and(|ms| ms > budget);
        // Recovered: no recent samples, or p95 at most 80% of the budget.
        let calm = p95.is_none_or(|ms| u64::from(ms) * 5 <= u64::from(budget) * 4);
        if breach {
            self.calm_since = None;
            if self.latency_level == 0 {
                self.latency_level = 1;
                self.breach_since = Some(now);
                return;
            }
            let since = *self.breach_since.get_or_insert(now);
            if self.latency_level < MAX_SHED_LEVEL
                && now.saturating_duration_since(since) >= config.shed_step_after
            {
                self.latency_level += 1;
                self.breach_since = Some(now);
            }
        } else {
            self.breach_since = None;
            if !calm || self.latency_level == 0 {
                self.calm_since = None;
                return;
            }
            let since = *self.calm_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= config.shed_step_after {
                self.latency_level -= 1;
                self.calm_since = (self.latency_level > 0).then_some(now);
            }
        }
    }
}

/// Power kind for the health report.
#[must_use]
pub fn power_kind(power: PowerSnapshot) -> PowerKind {
    match power.on_battery {
        Some(true) => PowerKind::Battery,
        Some(false) => PowerKind::Ac,
        None => PowerKind::Unknown,
    }
}
