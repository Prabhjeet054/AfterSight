//! What the governor reads, behind traits so the policy runs anywhere. The
//! macOS implementations live in `aftersight-capture-macos` (all `unsafe`
//! stays in the `-macos` crates); the daemon injects them.

use std::time::Duration;

use aftersight_core::ThermalLevel;

/// Power source and charge.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PowerSnapshot {
    /// True on battery, false on mains, `None` when not known.
    pub on_battery: Option<bool>,
    /// Charge, 0 to 100, when there is a battery.
    pub battery_percent: Option<u8>,
    /// macOS Low Power Mode.
    pub low_power_mode: bool,
}

impl PowerSnapshot {
    /// On mains power.
    #[must_use]
    pub const fn ac() -> Self {
        Self { on_battery: Some(false), battery_percent: None, low_power_mode: false }
    }

    /// On battery at `percent`.
    #[must_use]
    pub const fn battery(percent: u8) -> Self {
        Self { on_battery: Some(true), battery_percent: Some(percent), low_power_mode: false }
    }
}

/// Power source (`IOKit` power sources, `ProcessInfo.isLowPowerModeEnabled`).
pub trait PowerSource: Send + Sync {
    /// A reading. Must not block for long: it runs on the governor's poller.
    fn snapshot(&self) -> PowerSnapshot;
}

/// Thermal state (`ProcessInfo.thermalState`).
pub trait ThermalSource: Send + Sync {
    /// A reading.
    fn state(&self) -> ThermalLevel;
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
    fn snapshot(&self) -> PowerSnapshot {
        *lock(&self.power)
    }
}

impl ThermalSource for FixedInputs {
    fn state(&self) -> ThermalLevel {
        *lock(&self.thermal)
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
