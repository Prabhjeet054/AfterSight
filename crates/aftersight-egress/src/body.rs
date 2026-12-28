//! What a request may carry: [`OutboundBody`] and its [`DataClasses`].
//!
//! Captured content reaches a request only through an [`OutboundBody`], and
//! nothing outside this crate can build one that holds bytes. The ways in are:
//!
//! - [`OutboundBody::empty`]: no bytes at all. Public, because an empty body
//!   cannot carry anything.
//! - `OutboundBody::no_user_content`: crate-private. Used only by the model
//!   download and update shims (`crate::shims`), whose bytes are fixed
//!   protocol data, never user content.
//! - `OutboundBody::from_payload`: crate-private. An
//!   [`aftersight_scrub::outbound::OutboundPayload`] (which only the outbound
//!   pipeline can build) becomes a body only inside
//!   `crate::EgressBroker::send_payload`, after the preview or a grant.
//!
//! `tests/compile_fail.rs` proves the type cannot be built from a `String`,
//! bytes or a struct literal elsewhere.

use std::fmt;

use bytes::Bytes;
use sha2::{Digest, Sha256};

/// Kinds of data in a request, stored as a bitmask in
/// `egress_ledger.data_classes`. Bit positions are stable: never renumber.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct DataClasses(u32);

impl DataClasses {
    /// Nothing derived from the user: a model download or update check.
    pub const NONE: Self = Self(0);
    /// Scrubbed text read from the screen.
    pub const SCREEN_TEXT: Self = Self(1 << 0);
    /// Text transcribed from meeting audio.
    pub const AUDIO_TRANSCRIPT: Self = Self(1 << 1);
    /// Entity names (people, projects, places) from the memory layer.
    pub const ENTITY_NAMES: Self = Self(1 << 2);
    /// Earlier chat questions and answers.
    pub const CHAT_HISTORY: Self = Self(1 << 3);
    /// Meeting audio, for cloud speech to text opted into per meeting.
    pub const AUDIO: Self = Self(1 << 4);
    /// Data a lens produced or was given for its request.
    pub const LENS_DATA: Self = Self(1 << 5);

    const KNOWN: u32 = (1 << 6) - 1;

    /// The raw bitmask.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// From a stored bitmask. Unknown bits are refused.
    #[must_use]
    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !Self::KNOWN == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    /// Both sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// True when every class in `other` is in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// True for [`Self::NONE`].
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for DataClasses {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl fmt::Debug for DataClasses {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "DataClasses({:#08b})", self.0)
    }
}

/// The bytes of a request body. See the module docs for who can build one.
///
/// Not `Clone`: one body is one request.
pub struct OutboundBody {
    repr: Repr,
}

enum Repr {
    Empty,
    NoUserContent(Bytes),
    Pipeline(PipelinePayload),
}

/// A payload from the outbound pipeline, with the counts the ledger records.
pub(crate) struct PipelinePayload {
    pub(crate) bytes: Bytes,
    pub(crate) redactions: u32,
    pub(crate) pseudonyms: u32,
    /// Milliseconds of audio, for an audio payload (P2-14).
    pub(crate) audio_ms: Option<u64>,
}

impl OutboundBody {
    /// A body with no bytes.
    #[must_use]
    pub fn empty() -> Self {
        Self { repr: Repr::Empty }
    }

    /// Fixed protocol bytes with no user content. Only the shims use it.
    #[cfg_attr(not(test), allow(dead_code, reason = "update shims may send a body later"))]
    pub(crate) fn no_user_content(bytes: impl Into<Bytes>) -> Self {
        Self { repr: Repr::NoUserContent(bytes.into()) }
    }

    /// A payload the outbound pipeline built.
    pub(crate) fn from_pipeline(payload: PipelinePayload) -> Self {
        Self { repr: Repr::Pipeline(payload) }
    }

    /// The exact bytes of an approved outbound payload.
    pub(crate) fn from_payload(payload: &aftersight_scrub::outbound::OutboundPayload) -> Self {
        Self::from_pipeline(PipelinePayload {
            bytes: Bytes::copy_from_slice(payload.bytes()),
            redactions: payload.redaction_count(),
            pseudonyms: payload.pseudonym_count(),
            audio_ms: None,
        })
    }

    /// The exact bytes of an audio payload the outbound pipeline built
    /// (P2-14). Nothing in audio can be redacted.
    pub(crate) fn from_audio(audio: &aftersight_scrub::outbound::OutboundAudio) -> Self {
        Self::from_pipeline(PipelinePayload {
            bytes: Bytes::copy_from_slice(audio.bytes()),
            redactions: 0,
            pseudonyms: 0,
            audio_ms: Some(audio.audio_ms()),
        })
    }

    /// Milliseconds of audio, for an audio payload; `None` otherwise.
    #[must_use]
    pub fn audio_ms(&self) -> Option<u64> {
        match &self.repr {
            Repr::Pipeline(payload) => payload.audio_ms,
            Repr::Empty | Repr::NoUserContent(_) => None,
        }
    }

    /// Body length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes().len()
    }

    /// True when there are no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// SHA-256 of the exact bytes that will be sent.
    #[must_use]
    pub fn sha256(&self) -> [u8; 32] {
        Sha256::digest(self.bytes()).into()
    }

    /// True when the bytes came from the outbound pipeline.
    #[must_use]
    pub fn is_pipeline(&self) -> bool {
        matches!(self.repr, Repr::Pipeline(_))
    }

    /// Redaction count from the outbound pipeline; zero otherwise.
    #[must_use]
    pub fn redaction_count(&self) -> u32 {
        match &self.repr {
            Repr::Pipeline(payload) => payload.redactions,
            Repr::Empty | Repr::NoUserContent(_) => 0,
        }
    }

    /// Pseudonym count from the outbound pipeline; zero otherwise.
    #[must_use]
    pub fn pseudonym_count(&self) -> u32 {
        match &self.repr {
            Repr::Pipeline(payload) => payload.pseudonyms,
            Repr::Empty | Repr::NoUserContent(_) => 0,
        }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        match &self.repr {
            Repr::Empty => &[],
            Repr::NoUserContent(bytes) => bytes,
            Repr::Pipeline(payload) => &payload.bytes,
        }
    }

    pub(crate) fn into_bytes(self) -> Bytes {
        match self.repr {
            Repr::Empty => Bytes::new(),
            Repr::NoUserContent(bytes) => bytes,
            Repr::Pipeline(payload) => payload.bytes,
        }
    }
}

/// Never the bytes: only the length.
impl fmt::Debug for OutboundBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("OutboundBody").field("len", &self.len()).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_class_bits_are_stable() {
        assert_eq!(DataClasses::SCREEN_TEXT.bits(), 1);
        assert_eq!(DataClasses::AUDIO_TRANSCRIPT.bits(), 2);
        assert_eq!(DataClasses::ENTITY_NAMES.bits(), 4);
        assert_eq!(DataClasses::CHAT_HISTORY.bits(), 8);
        assert_eq!(DataClasses::AUDIO.bits(), 16);
        assert_eq!(DataClasses::LENS_DATA.bits(), 32);
        assert_eq!(DataClasses::from_bits(64), None);
        let both = DataClasses::SCREEN_TEXT | DataClasses::CHAT_HISTORY;
        assert!(both.contains(DataClasses::CHAT_HISTORY));
        assert!(!both.contains(DataClasses::AUDIO));
    }

    #[test]
    fn debug_never_shows_the_bytes() {
        let body = OutboundBody::no_user_content(&b"secret-canary"[..]);
        let shown = format!("{body:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("13"), "{shown}");
    }

    #[test]
    fn the_hash_is_of_the_exact_bytes() {
        let body = OutboundBody::no_user_content(&b"abc"[..]);
        assert_eq!(body.sha256(), <[u8; 32]>::from(Sha256::digest(b"abc")));
        assert_eq!(OutboundBody::empty().sha256(), <[u8; 32]>::from(Sha256::digest(b"")));
    }
}
