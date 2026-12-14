//! What the ML governor decided and why, for `HealthReport` and the
//! websocket. Machine state and decisions only: no content, no file names, no
//! model output.

/// Where power comes from.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PowerKind {
    /// Mains power.
    Ac,
    /// The internal battery.
    Battery,
    /// Not known (no reading yet, or no power-source information).
    #[default]
    Unknown,
}

/// macOS thermal state (`ProcessInfo.thermalState`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub enum ThermalLevel {
    /// Not known.
    #[default]
    Unknown,
    /// Normal.
    Nominal,
    /// Slightly elevated.
    Fair,
    /// High: performance is reduced by the system.
    Serious,
    /// Very high.
    Critical,
}

/// When speech-to-text may run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SttMode {
    /// Live chunks are transcribed.
    #[default]
    Full,
    /// Only chunks of an active meeting; the rest wait as pending.
    MeetingsOnly,
    /// No transcription; chunks wait as pending.
    Paused,
}

/// Which speech-to-text model runs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SttModelChoice {
    /// The model in settings.
    #[default]
    Preferred,
    /// The smallest installed model (thermal pressure).
    Smallest,
}

/// Why the governor holds work back.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum GovernorReason {
    /// On battery below `governor.pause_ml_on_battery_below`.
    BatteryLow,
    /// macOS Low Power Mode is on.
    LowPowerMode,
    /// Thermal state serious or critical.
    Thermal,
    /// Screen capture latency p95 over budget.
    CaptureLatency,
    /// This process is using more CPU than the ML cap allows.
    ProcessCpu,
}

impl PowerKind {
    /// Stable name for the API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ac => "ac",
            Self::Battery => "battery",
            Self::Unknown => "unknown",
        }
    }
}

impl ThermalLevel {
    /// Stable name for the API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Nominal => "nominal",
            Self::Fair => "fair",
            Self::Serious => "serious",
            Self::Critical => "critical",
        }
    }

    /// Serious or critical.
    #[must_use]
    pub const fn is_hot(self) -> bool {
        matches!(self, Self::Serious | Self::Critical)
    }
}

impl SttMode {
    /// Stable name for the API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::MeetingsOnly => "meetings_only",
            Self::Paused => "paused",
        }
    }
}

impl SttModelChoice {
    /// Stable name for the API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preferred => "preferred",
            Self::Smallest => "smallest",
        }
    }
}

impl GovernorReason {
    /// Stable name for the API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BatteryLow => "battery_low",
            Self::LowPowerMode => "low_power_mode",
            Self::Thermal => "thermal",
            Self::CaptureLatency => "capture_latency",
            Self::ProcessCpu => "process_cpu",
        }
    }
}

/// The governor's state: inputs it saw and what it allows.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GovernorHealth {
    /// Power source.
    pub power: PowerKind,
    /// Battery charge, 0 to 100, when there is a battery.
    pub battery_percent: Option<u8>,
    /// macOS Low Power Mode.
    pub low_power_mode: bool,
    /// Thermal state.
    pub thermal: ThermalLevel,
    /// This process's CPU over the last poll, percent of one core.
    pub process_cpu_percent: Option<u32>,
    /// Screen capture latency p95 over the recent window, in milliseconds.
    pub capture_p95_ms: Option<u32>,
    /// 0 sheds nothing; 1 background ML; 2 also STT outside meetings; 3 all
    /// STT and diarization.
    pub shed_level: u8,
    /// Speech-to-text.
    pub stt: SttMode,
    /// Speech-to-text model.
    pub stt_model: SttModelChoice,
    /// Diarization may run.
    pub diarize: bool,
    /// Embedding may run.
    pub embed: bool,
    /// Transcription backfill may run.
    pub backfill: bool,
    /// Most ML work at once.
    pub max_ml_cores: u32,
    /// Cores held by permits now.
    pub cores_in_use: u32,
    /// Why work is held back, sorted.
    pub reasons: Vec<GovernorReason>,
}

impl GovernorHealth {
    /// True when `other` has the same decisions and machine state, ignoring
    /// values sampled every poll (CPU, capture p95, cores in use). Changes
    /// that matter are announced; samples are only read.
    #[must_use]
    pub fn same_decision(&self, other: &Self) -> bool {
        self.power == other.power
            && self.battery_percent == other.battery_percent
            && self.low_power_mode == other.low_power_mode
            && self.thermal == other.thermal
            && self.shed_level == other.shed_level
            && self.stt == other.stt
            && self.stt_model == other.stt_model
            && self.diarize == other.diarize
            && self.embed == other.embed
            && self.backfill == other.backfill
            && self.max_ml_cores == other.max_ml_cores
            && self.reasons == other.reasons
    }
}
