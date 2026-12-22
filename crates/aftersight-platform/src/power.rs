//! Power source, charge, low-power mode and thermal state: the `PowerSource`
//! trait the ML governor reads (moved here from `aftersight-governor` in P2-04).

/// Thermal pressure, as the OS reports it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ThermalState {
    /// No pressure.
    Nominal,
    /// Slightly elevated.
    Fair,
    /// The OS is throttling.
    Serious,
    /// The OS is throttling hard.
    Critical,
    /// Not reported on this OS or machine.
    #[default]
    Unknown,
}

/// One reading of the power source.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PowerSnapshot {
    /// True on battery, false on mains, `None` when not known.
    pub on_battery: Option<bool>,
    /// Charge, 0 to 100, when there is a battery.
    pub battery_percent: Option<u8>,
    /// Low Power Mode (macOS) or battery saver (Windows).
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

/// A sleep transition, from the OS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PowerEvent {
    /// The machine is about to sleep.
    Suspending,
    /// The machine woke up.
    Resumed,
}

/// A stream of [`PowerEvent`]s. Ends when the OS registration ends.
pub type PowerEvents = std::pin::Pin<Box<dyn futures_core::Stream<Item = PowerEvent> + Send>>;

/// Power and thermal readings. Calls must not block for long: the governor
/// polls them on its own thread, never on a capture path.
pub trait PowerSource: Send + Sync {
    /// True on battery, false on mains, `None` when not known.
    fn on_battery(&self) -> Option<bool>;

    /// Charge, 0 to 100, when there is a battery.
    fn battery_pct(&self) -> Option<u8>;

    /// Low Power Mode or battery saver.
    fn low_power_mode(&self) -> bool;

    /// Thermal pressure.
    fn thermal(&self) -> ThermalState;

    /// Sleep and wake transitions. The default is an empty stream (this OS
    /// reports sleep elsewhere, such as the capture trigger source).
    fn events(&self) -> PowerEvents {
        crate::session::channel_stream(tokio::sync::mpsc::unbounded_channel().1)
    }

    /// The three power readings at once. Implementations that read the OS
    /// once for all three override it.
    fn snapshot(&self) -> PowerSnapshot {
        PowerSnapshot {
            on_battery: self.on_battery(),
            battery_percent: self.battery_pct(),
            low_power_mode: self.low_power_mode(),
        }
    }
}
