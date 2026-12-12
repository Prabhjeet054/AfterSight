//! Model ids, versions, and file names. Each is a single safe path component.

use std::fmt;

use aftersight_core::ModelTag;
use serde::{Deserialize, Deserializer, Serialize};

/// Longest model id.
pub const MAX_MODEL_ID_LEN: usize = 64;

/// A model id from the manifest, such as `whisper-small`.
///
/// 1 to 64 characters from `a-z 0-9 . -`, starting with a letter or digit,
/// with no `..`. It is used as a folder name, so it can never escape the
/// models folder.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelId {
    text: String,
    tag: ModelTag,
}

impl ModelId {
    /// Parses an id, or returns `None` when it breaks the rules above.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let shaped = valid_component(value, MAX_MODEL_ID_LEN, |b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-')
        });
        let tag = ModelTag::new(value).filter(|_| shaped)?;
        Some(Self { text: value.to_owned(), tag })
    }

    /// The id text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The id as a copyable tag for progress events.
    #[must_use]
    pub fn tag(&self) -> ModelTag {
        self.tag
    }
}

impl PartialOrd for ModelId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ModelId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.text.cmp(&other.text)
    }
}

impl fmt::Display for ModelId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

impl Serialize for ModelId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for ModelId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom("invalid model id"))
    }
}

/// True for a version string: 1 to 64 of `A-Z a-z 0-9 . _ -`, no `..`.
pub(crate) fn valid_version(value: &str) -> bool {
    valid_component(value, 64, |b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// True for a file name: 1 to 128 of `A-Z a-z 0-9 . _ -`, no `..`.
pub(crate) fn valid_file_name(value: &str) -> bool {
    valid_component(value, 128, |b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_component(value: &str, max: usize, allowed: impl Fn(u8) -> bool) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= max
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().all(|&b| allowed(b))
        && !value.contains("..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_single_safe_components() {
        for good in ["silero-vad", "whisper-small.en", "e5-small", "a"] {
            assert!(ModelId::parse(good).is_some(), "{good}");
        }
        let long = "a".repeat(65);
        for bad in ["", ".", "..", "-x", ".hidden", "a/b", "a..b", "Whisper", "a b", "a\\b", &long]
        {
            assert!(ModelId::parse(bad).is_none(), "{bad}");
        }
        assert!(valid_file_name("ggml-small.bin"));
        assert!(!valid_file_name("../x.onnx"));
        assert!(!valid_file_name("x/y.onnx"));
        assert!(valid_version("5359861c739e"));
        assert!(!valid_version("1..2"));
    }

    #[test]
    fn a_tag_round_trips_the_id() {
        let id = ModelId::parse("whisper-large-v3-turbo-q5").unwrap();
        assert_eq!(id.tag().as_str(), id.as_str());
    }
}
