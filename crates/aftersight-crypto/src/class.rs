//! HKDF key classes. The label is mixed into the info string.

use aftersight_core::{LensId, SegmentId};

use crate::error::ReservedClass;

/// Which key HKDF should produce.
///
/// `MediaSegment` and `AudioSegment` are derived keys bound to a segment id.
/// Stored media and audio use a random [`crate::SegmentKey`] wrapped under
/// `MediaRoot` or `AudioRoot` instead, so rotation can re-wrap that key without
/// rewriting files.
///
/// Labels of the Phase 0 and Phase 1 classes are frozen: changing one changes every derived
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
    /// Root that wraps per-lens storage keys (Phase 2).
    LensRoot,
    /// HKDF key bound to one lens id (Phase 2). Lens storage uses a random
    /// [`crate::LensKey`] wrapped under [`KeyClass::LensRoot`], so uninstall can
    /// crypto-shred it.
    Lens(LensId),
    /// HMAC key for stable outbound pseudonyms such as `[PERSON_7]` (Phase 2).
    Pseudonym,
    /// Reserved for Phase 3 enterprise policy. Deriving it returns [`crate::CryptoError::Reserved`].
    PolicyRoot,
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
            Self::LensRoot => "lens-root",
            Self::Lens(_) => "lens",
            Self::Pseudonym => "pseudonym",
            Self::PolicyRoot => "policy-root",
        }
    }

    /// The id bound into the info string, for classes that carry one.
    pub(crate) fn bound_id(self) -> Option<i64> {
        match self {
            Self::MediaSegment(id) | Self::AudioSegment(id) => Some(id.as_raw()),
            Self::Lens(id) => Some(id.as_raw()),
            _ => None,
        }
    }

    /// The reserved class, when this is one.
    pub(crate) fn reserved(self) -> Option<ReservedClass> {
        match self {
            Self::SyncRoot => Some(ReservedClass::SyncRoot),
            Self::PolicyRoot => Some(ReservedClass::PolicyRoot),
            _ => None,
        }
    }
}
