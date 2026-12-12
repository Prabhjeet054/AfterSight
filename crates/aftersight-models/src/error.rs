//! Model failures. Messages are static and never contain a URL, path, or byte.

use std::fmt;

use aftersight_core::CoreError;

/// Why a manifest, download, install, or load was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelError {
    /// The manifest signature is missing, malformed, or does not verify, or
    /// this build has no manifest public key.
    Signature,
    /// The manifest is signed but its contents break a rule.
    Manifest(&'static str),
    /// A file's size, hash, or format does not match the manifest.
    Integrity(&'static str),
    /// The licence is not on the allowlist.
    Licence,
    /// A network failure, a refused redirect, or an unexpected response.
    Network(&'static str),
    /// Not enough free disk space for the model plus the 2 GB margin.
    DiskSpace,
    /// The id is not in the signed manifest.
    NotInManifest,
    /// The model is in the manifest but not installed.
    NotInstalled,
    /// The caller cancelled the download. Partial data is kept for a resume.
    Cancelled,
    /// The request is not allowed, such as a consent install of a non-VAD model.
    NotAllowed(&'static str),
    /// A filesystem failure.
    Io(&'static str),
}

impl ModelError {
    /// Stable code for logs and the API.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Signature => "AS-MODEL-001",
            Self::Manifest(_) => "AS-MODEL-002",
            Self::Integrity(_) => "AS-MODEL-003",
            Self::Licence => "AS-MODEL-004",
            Self::Network(_) => "AS-MODEL-005",
            Self::DiskSpace => "AS-MODEL-006",
            Self::NotInManifest => "AS-MODEL-007",
            Self::NotInstalled => "AS-MODEL-008",
            Self::Cancelled => "AS-MODEL-009",
            Self::NotAllowed(_) => "AS-MODEL-010",
            Self::Io(_) => "AS-MODEL-011",
        }
    }

    /// User-safe sentence.
    #[must_use]
    pub fn message(&self) -> &'static str {
        match self {
            Self::Signature => "the model manifest signature did not verify",
            Self::Licence => "the model licence is not on the allowlist",
            Self::DiskSpace => "not enough free disk space for this model",
            Self::NotInManifest => "the model is not in the signed manifest",
            Self::NotInstalled => "the model is not installed",
            Self::Cancelled => "the download was cancelled",
            Self::Manifest(message)
            | Self::Integrity(message)
            | Self::Network(message)
            | Self::NotAllowed(message)
            | Self::Io(message) => message,
        }
    }

    pub(crate) fn io(err: &std::io::Error) -> Self {
        match err.kind() {
            std::io::ErrorKind::NotFound => Self::Io("a model file or folder is missing"),
            std::io::ErrorKind::PermissionDenied => {
                Self::Io("permission denied in the models folder")
            }
            std::io::ErrorKind::StorageFull => Self::DiskSpace,
            _ => Self::Io("a models folder operation failed"),
        }
    }

    pub(crate) fn core(err: &CoreError) -> Self {
        match err.kind() {
            aftersight_core::ErrorKind::Permission => {
                Self::Io("permission denied in the models folder")
            }
            _ => Self::Io("a models folder operation failed"),
        }
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for ModelError {}

impl From<ModelError> for CoreError {
    fn from(err: ModelError) -> Self {
        let message = err.message();
        match err {
            ModelError::Signature | ModelError::Integrity(_) => CoreError::integrity(message),
            ModelError::Io(_) | ModelError::DiskSpace | ModelError::Network(_) => {
                CoreError::io(message)
            }
            _ => CoreError::config(message),
        }
    }
}
