//! Errors specific to the key hierarchy.

use std::fmt;

use aftersight_core::CoreError;

/// A key class that exists for a later phase and must not produce a key yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReservedClass {
    /// Phase 3 end-to-end encrypted sync.
    SyncRoot,
    /// Phase 2 plugin ("lens") sandbox.
    Lens,
}

/// Errors from key derivation that callers must handle.
///
/// The type carries no key material, so `Debug` is safe to derive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CryptoError {
    /// The class is reserved for a later phase. No key was derived.
    Reserved(ReservedClass),
}

impl CryptoError {
    /// A user-safe message. It names no key bytes.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        match self {
            Self::Reserved(_) => "key class is reserved for a later phase",
        }
    }
}

impl fmt::Display for CryptoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for CryptoError {}

impl From<CryptoError> for CoreError {
    fn from(err: CryptoError) -> Self {
        CoreError::crypto(err.message())
    }
}
