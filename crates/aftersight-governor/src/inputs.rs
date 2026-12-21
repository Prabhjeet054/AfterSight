//! What the governor reads, behind traits so the policy runs anywhere. Power
//! and thermal readings are `aftersight_platform::PowerSource` (moved there
//! in P2-04); CPU time and thread `QoS` stay here, with their macOS
//! implementations in `aftersight-capture-macos`. The daemon injects them.

use std::time::Duration;

use aftersight_core::ThermalLevel;

pub use aftersight_platform::{PowerSnapshot, PowerSource, ThermalState};

/// The platform thermal state as the governor's [`ThermalLevel`].
#[must_use]
pub const fn thermal_level(state: ThermalState) -> ThermalLevel {
    match state {
        ThermalState::Nominal => ThermalLevel::Nominal,
        ThermalState::Fair => ThermalLevel::Fair,
        ThermalState::Serious => ThermalLevel::Serious,
        ThermalState::Critical => ThermalLevel::Critical,
        ThermalState::Unknown => ThermalLevel::Unknown,
    }
}

const fn thermal_state(level: ThermalLevel) -> ThermalState {
    match level {
        ThermalLevel::Nominal => ThermalState::Nominal,
        ThermalLevel::Fair => ThermalState::Fair,
        ThermalLevel::Serious => ThermalState::Serious,
        ThermalLevel::Critical => ThermalState::Critical,
        ThermalLevel::Unknown => ThermalState::Unknown,
    }
}

/// CPU time used by this process so far (user plus system).
pub trait CpuSource: Send + Sync {
    /// `None` when it cannot be read.
    fn cpu_time(&self) -> Option<Duration>;
}

/// Quality-of-service classes for ML threads (macOS `qos_class_t`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QosClass {
    /// Long-running work the user may wait on (STT, diarization).
    Utility,
    /// Work the user does not see (embeddings).
    Background,
}

/// Sets the calling thread's `QoS`. Called once at the start of each pool
/// thread.
pub trait ThreadQos: Send + Sync {
    /// Applies `qos` to the current thread. Best effort.
    fn set_current(&self, qos: QosClass);
}

/// Fixed readings, for tests and for platforms without the sources.
#[derive(Debug, Default)]
pub struct FixedInputs {
    power: std::sync::Mutex<PowerSnapshot>,
    thermal: std::sync::Mutex<ThermalLevel>,
    cpu: std::sync::Mutex<Option<Duration>>,
    qos: std::sync::Mutex<Vec<(String, QosClass)>>,
}

impl FixedInputs {
    /// Mains power, nominal temperature, no CPU reading.
    #[must_use]
    pub fn new() -> Self {
        Self {
            power: std::sync::Mutex::new(PowerSnapshot::ac()),
            thermal: std::sync::Mutex::new(ThermalLevel::Nominal),
            cpu: std::sync::Mutex::new(None),
            qos: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Sets the power reading.
    pub fn set_power(&self, power: PowerSnapshot) {
        *lock(&self.power) = power;
    }

    /// Sets the thermal reading.
    pub fn set_thermal(&self, level: ThermalLevel) {
        *lock(&self.thermal) = level;
    }

    /// Sets the process CPU time.
    pub fn set_cpu_time(&self, time: Option<Duration>) {
        *lock(&self.cpu) = time;
    }

    /// `(thread name, class)` for every `set_current` call.
    #[must_use]
    pub fn qos_calls(&self) -> Vec<(String, QosClass)> {
        lock(&self.qos).clone()
    }
}

impl PowerSource for FixedInputs {
    fn on_battery(&self) -> Option<bool> {
        lock(&self.power).on_battery
    }

    fn battery_pct(&self) -> Option<u8> {
        lock(&self.power).battery_percent
    }

    fn low_power_mode(&self) -> bool {
        lock(&self.power).low_power_mode
    }

    fn thermal(&self) -> ThermalState {
        thermal_state(*lock(&self.thermal))
    }

    fn snapshot(&self) -> PowerSnapshot {
        *lock(&self.power)
    }
}

impl CpuSource for FixedInputs {
    fn cpu_time(&self) -> Option<Duration> {
        *lock(&self.cpu)
    }
}

impl ThreadQos for FixedInputs {
    fn set_current(&self, qos: QosClass) {
        let name = std::thread::current().name().unwrap_or("").to_owned();
        lock(&self.qos).push((name, qos));
    }
}

pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
