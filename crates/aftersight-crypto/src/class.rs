//! HKDF key classes. The label is mixed into the info string.

use aftersight_core::SegmentId;

/// Which key HKDF should produce.
///
/// `MediaSegment` is a derived key bound to a segment id. Media files use a
/// random [`crate::SegmentKey`] wrapped under `MediaRoot` instead, so rotation
/// can re-wrap that key without rewriting frames.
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
        }
    }

    pub(crate) fn segment(self) -> Option<SegmentId> {
        match self {
            Self::MediaSegment(id) => Some(id),
            _ => None,
        }
    }
}
