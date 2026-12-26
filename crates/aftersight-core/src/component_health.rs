//! Phase 1 sections of `HealthReport` v2 (Phase 1 Prompt 23): audio, per
//! device, and the local LLM. States, reasons, counts and ages only: no
//! content, no transcript text, no device names or ids (names are only in the
//! admin-scoped settings route).

/// The `HealthReport` layout version. 2 adds the `audio` and `llm` sections
/// and the index lag; every version-1 field is unchanged.
pub const HEALTH_VERSION: u32 = 2;

/// The audio subsystem's state, kept apart from screen capture's.
///
/// `Disabled -> Starting -> Running -> (Paused | Muted | Degraded | Faulted)`.
/// `Faulted` holds until an explicit resume, as on screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioState {
    /// Off: in settings, or not allowed to start (see the reason).
    Disabled,
    /// Devices and models are coming up.
    Starting,
    /// Capturing on every device that should be.
    Running,
    /// The user paused capture, or the screen is locked. Devices are released.
    Paused,
    /// The user muted audio. Devices are released.
    Muted,
    /// Running with a problem (see the reason).
    Degraded,
    /// Stopped until an explicit resume.
    Faulted,
}

impl AudioState {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Muted => "muted",
            Self::Degraded => "degraded",
            Self::Faulted => "faulted",
        }
    }
}

/// Why audio, or one device, is not plainly running.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum AudioReason {
    /// `audio.enabled` is off.
    Off,
    /// The audio consent notice has not been acknowledged.
    NoConsent,
    /// Microphone permission is not granted (never prompted from here).
    NoPermission,
    /// Microphone permission was withdrawn while running.
    PermissionRevoked,
    /// The audio models (VAD, speech to text) are missing or do not verify.
    ModelsUnavailable,
    /// The last three crashes were inside the audio or ML stack: audio is
    /// off until the user resumes it. Screen capture runs.
    CrashLoopAudio,
    /// The audio stack could not start.
    StartFailed,
    /// No buffers from a started device.
    Stalled,
    /// The device to capture is not present.
    NoDevice,
    /// The OS did not answer a device call in time.
    Wedged,
    /// Free disk is below 5 GB: recording only during meetings.
    DiskLow,
    /// Free disk is below 2 GB.
    DiskFull,
    /// The oldest chunk waiting for transcription is older than the threshold.
    TranscriptionLag,
    /// Parakeet was chosen but Whisper runs (never a cloud engine).
    SttFallback,
    /// No audio server to record from: Linux without `PipeWire` (a
    /// PulseAudio-only system, or none). The guidance says what to install.
    NoAudioServer,
}

impl AudioReason {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::NoConsent => "no_consent",
            Self::NoPermission => "no_permission",
            Self::PermissionRevoked => "permission_revoked",
            Self::ModelsUnavailable => "models_unavailable",
            Self::CrashLoopAudio => "crash_loop_audio",
            Self::StartFailed => "start_failed",
            Self::Stalled => "stalled",
            Self::NoDevice => "no_device",
            Self::Wedged => "wedged",
            Self::DiskLow => "disk_low",
            Self::DiskFull => "disk_full",
            Self::TranscriptionLag => "transcription_lag",
            Self::SttFallback => "stt_fallback",
            Self::NoAudioServer => "no_audio_server",
        }
    }
}

/// Which kind of input a device is. The only device attribute in health.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum AudioDeviceKind {
    /// A microphone.
    Mic,
    /// System audio (a process tap).
    System,
}

impl AudioDeviceKind {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::System => "system",
        }
    }
}

/// One device, by kind. No name, no id.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioDeviceHealth {
    /// Microphone or system audio.
    pub kind: AudioDeviceKind,
    /// The device's state.
    pub state: AudioState,
    /// Why, when not running.
    pub reason: Option<AudioReason>,
    /// Milliseconds since this device's last stored chunk. `None` before the
    /// first (silence stores nothing, so an old age alone is not a fault).
    pub last_chunk_age_ms: Option<i64>,
    /// Milliseconds since this device's last buffer. Liveness: a started
    /// device that delivers nothing stalls.
    pub last_buffer_age_ms: Option<i64>,
}

/// The audio section.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioHealth {
    /// The subsystem's state.
    pub state: AudioState,
    /// Why, when not running.
    pub reasons: Vec<AudioReason>,
    /// The recording mode in effect (`always` or `meetings_only`): disk
    /// pressure can narrow it below the setting.
    pub mode: &'static str,
    /// Devices, by kind.
    pub devices: Vec<AudioDeviceHealth>,
    /// Chunks waiting for transcription.
    pub transcribe_backlog: u64,
    /// Age of the oldest chunk waiting for transcription, milliseconds.
    pub transcribe_lag_ms: Option<i64>,
}

impl AudioHealth {
    /// Running with nothing to report. Degraded, lagging or faulted audio is
    /// never healthy.
    #[must_use]
    pub fn healthy(&self) -> bool {
        self.state == AudioState::Running && self.reasons.is_empty()
    }
}

/// The local LLM's state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LlmState {
    /// `llm.enabled` is off: no provider exists.
    Disabled,
    /// On, but no model is chosen and pinned yet.
    Unconfigured,
    /// On with a pinned model that Ollama serves with the pinned digest.
    Ready,
    /// On, but questions cannot be answered now; [`LlmHealth::reason`] says why.
    Unavailable,
}

/// Why the LLM is [`LlmState::Unavailable`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LlmReason {
    /// The governor did not start, so no ML work may run.
    NoGovernor,
    /// Nothing answers on the configured loopback port, or it timed out.
    ProviderDown,
    /// Something other than Ollama holds the port.
    NotOllama,
    /// Ollama runs but does not have the pinned model.
    ModelMissing,
    /// The model's digest no longer matches the pinned one.
    ModelChanged,
    /// Any other provider error.
    ProviderError,
}

impl LlmReason {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoGovernor => "no_governor",
            Self::ProviderDown => "provider_down",
            Self::NotOllama => "not_ollama",
            Self::ModelMissing => "model_missing",
            Self::ModelChanged => "model_changed",
            Self::ProviderError => "provider_error",
        }
    }
}

impl LlmState {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Unconfigured => "unconfigured",
            Self::Ready => "ready",
            Self::Unavailable => "unavailable",
        }
    }
}

/// The LLM section.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LlmHealth {
    /// State.
    pub state: LlmState,
    /// The pinned model's name (`llm.model`), when one is chosen.
    pub model: Option<String>,
    /// Why it is unavailable.
    pub reason: Option<LlmReason>,
}

/// Something about the platform the user should know once. Fixed set;
/// the app words each one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformNotice {
    /// X11: any client can read any other client's windows, so the OS
    /// gives no isolation between apps (a residual risk, ADR 0045).
    X11NoIsolation,
    /// Wayland where only apps with accessibility support are seen (GNOME):
    /// a non-focused window of another app cannot be seen, so captures
    /// are skipped while an excluded app runs unseen.
    WaylandLimitedVisibility,
    /// The portal returned no restore token (xdg-desktop-portal-wlr): it
    /// asks again on every start.
    PortalAsksEachStart,
    /// No graphical session in the daemon's environment.
    NoGraphicalSession,
    /// `capture_backend = "x11"` in a Wayland session: refused.
    X11OnWayland,
}

impl PlatformNotice {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X11NoIsolation => "x11_no_isolation",
            Self::WaylandLimitedVisibility => "wayland_limited_visibility",
            Self::PortalAsksEachStart => "portal_asks_each_start",
            Self::NoGraphicalSession => "no_graphical_session",
            Self::X11OnWayland => "x11_on_wayland",
        }
    }
}

/// The platform section: which capture path runs, and notices. No content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlatformHealth {
    /// `macos`, `windows` or `linux`.
    pub os: &'static str,
    /// The capture backend (`sck`, `wgc`, `portal`, `x11`); `None` when
    /// none can run (a notice says why).
    pub capture_backend: Option<&'static str>,
    /// Notices, at most one of each. Facts that hold while this backend
    /// runs; the app lists them on the status screen.
    pub notices: Vec<PlatformNotice>,
    /// This start is the first on this backend (or the first after the
    /// OS, its version or the key store changed): a new `platform_info`
    /// row was recorded. The app shows the notices once, prominently.
    pub new_backend: bool,
}

#[cfg(test)]
mod tests {
    use super::{AudioHealth, AudioReason, AudioState};

    #[test]
    fn only_plain_running_audio_is_healthy() {
        let mut audio = AudioHealth {
            state: AudioState::Running,
            reasons: Vec::new(),
            mode: "always",
            devices: Vec::new(),
            transcribe_backlog: 0,
            transcribe_lag_ms: None,
        };
        assert!(audio.healthy());
        audio.reasons.push(AudioReason::TranscriptionLag);
        assert!(!audio.healthy(), "lag is never healthy");
        audio.reasons.clear();
        audio.state = AudioState::Degraded;
        assert!(!audio.healthy());
    }
}
