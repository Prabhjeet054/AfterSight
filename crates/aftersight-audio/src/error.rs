//! Audio errors. Messages are fixed strings: never transcript text, device
//! names, or paths.

use std::fmt;

use aftersight_core::CoreError;

/// Why an audio operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioError {
    /// The device could not be listed, started, or stopped.
    Device(&'static str),
    /// The operation passed its deadline.
    Timeout,
    /// A model engine (VAD, STT, diarizer) failed.
    Engine(&'static str),
    /// Persisting or loading audio or a transcript failed.
    Store(&'static str),
    /// Audio data was malformed (a WAV file, a sample format).
    Format(&'static str),
    /// The pipeline or device is stopped.
    Stopped,
    /// The audio gate is closed (paused, locked, no meeting, ...). The audio
    /// was dropped and counted in `Metrics`.
    Gated,
    /// The OS refused the device: microphone access is off in the OS
    /// privacy settings (Windows returns `E_ACCESSDENIED` on activation).
    PermissionDenied,
}

impl AudioError {
    /// Stable code for logs and the API.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Device(_) => "AS-AUDIO-001",
            Self::Timeout => "AS-AUDIO-002",
            Self::Engine(_) => "AS-AUDIO-003",
            Self::Store(_) => "AS-AUDIO-004",
            Self::Format(_) => "AS-AUDIO-005",
            Self::Stopped => "AS-AUDIO-006",
            Self::Gated => "AS-AUDIO-007",
            Self::PermissionDenied => "AS-AUDIO-008",
        }
    }

    /// Human-readable message, free of captured content.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::Device(message)
            | Self::Engine(message)
            | Self::Store(message)
            | Self::Format(message) => message,
            Self::Timeout => "the audio operation passed its deadline",
            Self::Stopped => "the audio pipeline is stopped",
            Self::Gated => "audio is not being kept now",
            Self::PermissionDenied => "the operating system denied access to the microphone",
        }
    }
}

impl fmt::Display for AudioError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for AudioError {}

impl From<AudioError> for CoreError {
    fn from(err: AudioError) -> Self {
        match err {
            AudioError::Store(_) => CoreError::io(err.message()),
            AudioError::Format(_) => CoreError::integrity(err.message()),
            _ => CoreError::capture(err.message()),
        }
    }
}
