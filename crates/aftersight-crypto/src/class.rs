//! HKDF key classes. The label is mixed into the info string.

use aftersight_core::SegmentId;

use crate::error::ReservedClass;

/// Which key HKDF should produce.
///
/// `MediaSegment` and `AudioSegment` are derived keys bound to a segment id.
/// Stored media and audio use a random [`crate::SegmentKey`] wrapped under
/// `MediaRoot` or `AudioRoot` instead, so rotation can re-wrap that key without
/// rewriting files.
///
/// Labels of the Phase 0 classes are frozen: changing one changes every derived
/// key and makes existing data unreadable. A golden test pins them.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum KeyClass {
    /// SQLCipher key for the capture database.
    Db,
    /// Root that wraps per-segment media keys.
    MediaRoot,
    /// HKDF key bound to one segment id. Media encryption uses a wrapped random key.
    MediaSegment(SegmentId),
    /// SQLCipher key for the credential database.
    Secrets,
    /// HMAC key for API token hashes.
    TokenHmac,
    /// HMAC key for the audit chain.
    Audit,
    /// Root that wraps per-segment audio keys (Phase 1).
    AudioRoot,
    /// HKDF key bound to one audio segment id (Phase 1). Audio encryption uses a
    /// random key wrapped under [`KeyClass::AudioRoot`].
    AudioSegment(SegmentId),
    /// Reserved for Phase 3 sync. Deriving it returns [`crate::CryptoError::Reserved`].
    SyncRoot,
    /// Reserved for the Phase 2 lens runtime. Deriving it returns [`crate::CryptoError::Reserved`].
    Lens,
}

impl KeyClass {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Db => "db",
            Self::MediaRoot => "media-root",
            Self::MediaSegment(_) => "media-segment",
            Self::Secrets => "secrets",
            Self::TokenHmac => "token-hmac",
            Self::Audit => "audit",
            Self::AudioRoot => "audio-root",
            Self::AudioSegment(_) => "audio-segment",
            Self::SyncRoot => "sync-root",
            Self::Lens => "lens",
        }
    }

    pub(crate) fn segment(self) -> Option<SegmentId> {
        match self {
            Self::MediaSegment(id) | Self::AudioSegment(id) => Some(id),
            _ => None,
        }
    }

    /// The reserved class, when this is one.
    pub(crate) fn reserved(self) -> Option<ReservedClass> {
        match self {
            Self::SyncRoot => Some(ReservedClass::SyncRoot),
            Self::Lens => Some(ReservedClass::Lens),
            _ => None,
        }
    }
}
