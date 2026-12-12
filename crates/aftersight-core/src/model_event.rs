//! Model install progress, shared by the model store and the pipeline bus.
//!
//! Ids and byte counts only: never a URL, a path, or file content.

use std::fmt;

/// Longest model id.
pub const MAX_MODEL_TAG_LEN: usize = 64;

/// A copyable model id for events.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModelTag {
    bytes: [u8; MAX_MODEL_TAG_LEN],
    len: u8,
}

impl ModelTag {
    /// A tag for `id`: 1 to 64 of `a-z 0-9 . -`. `None` otherwise.
    #[must_use]
    pub fn new(id: &str) -> Option<Self> {
        let raw = id.as_bytes();
        if raw.is_empty()
            || raw.len() > MAX_MODEL_TAG_LEN
            || !raw
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        {
            return None;
        }
        let mut bytes = [0_u8; MAX_MODEL_TAG_LEN];
        bytes[..raw.len()].copy_from_slice(raw);
        Some(Self { bytes, len: u8::try_from(raw.len()).ok()? })
    }

    /// The id text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        // Built only from checked ASCII.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }
}

impl fmt::Debug for ModelTag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("ModelTag").field(&self.as_str()).finish()
    }
}

/// One step of a model install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPhase {
    /// The download started or resumed.
    Started,
    /// More bytes arrived.
    Downloading,
    /// The full file is being hashed.
    Verifying,
    /// The model is installed and verified.
    Installed,
    /// The caller cancelled. Partial data is kept for a resume.
    Cancelled,
    /// The install failed. The error goes to the caller.
    Failed,
}

impl ModelPhase {
    /// Lowercase name for the API.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Installed => "installed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

/// A model install progress event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelEvent {
    /// Which model.
    pub model: ModelTag,
    /// What happened.
    pub phase: ModelPhase,
    /// Bytes on disk so far, across the model's files.
    pub done_bytes: u64,
    /// Total bytes the model needs.
    pub total_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_accept_model_ids_only() {
        assert_eq!(ModelTag::new("whisper-small.en").unwrap().as_str(), "whisper-small.en");
        for bad in ["", "Whisper", "a/b", "https://x", &"a".repeat(65)] {
            assert!(ModelTag::new(bad).is_none(), "{bad}");
        }
    }
}
