//! Random per-lens keys, sealed under the lens root (Phase 2).
//!
//! Same pattern as [`crate::WrappedSegmentKey`]: a random 32-byte key sealed with
//! XChaCha20-Poly1305 under [`crate::KeyClass::LensRoot`], associated data
//! `aftersight/v1/wrapped-lens/` plus the lens id as 8 big-endian bytes. The blob
//! goes in `lenses.wrapped_key`. Uninstall sets that column to NULL, which makes
//! the lens's storage unreadable. A wrapped lens key never opens as a media or
//! audio key, and the reverse, even for the same id.

use aftersight_core::{CoreError, LensId};

use crate::random::random_bytes;
use crate::secret::{DerivedKey, LensKey};
use crate::wrap::{open, seal, Domain, WRAPPED_SEGMENT_KEY_LEN};

/// Byte length of a [`WrappedLensKey`]: version, 24-byte nonce, ciphertext, tag.
pub const WRAPPED_LENS_KEY_LEN: usize = WRAPPED_SEGMENT_KEY_LEN;

/// A lens key sealed under the lens root.
pub struct WrappedLensKey {
    bytes: [u8; WRAPPED_LENS_KEY_LEN],
}

impl WrappedLensKey {
    /// The bytes to store in `lenses.wrapped_key`.
    pub fn as_bytes(&self) -> &[u8; WRAPPED_LENS_KEY_LEN] {
        &self.bytes
    }

    /// Parses a stored blob. The wrong length or version is corrupt input.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CoreError> {
        if bytes.len() != WRAPPED_LENS_KEY_LEN || bytes.first() != Some(&1) {
            return Err(CoreError::crypto("wrapped lens key is corrupt"));
        }
        let mut owned = [0u8; WRAPPED_LENS_KEY_LEN];
        owned.copy_from_slice(bytes);
        Ok(Self { bytes: owned })
    }
}

/// Creates a random lens key and seals it under `lens_root`.
pub fn wrap_lens_key(
    lens_root: &DerivedKey,
    lens: LensId,
) -> Result<(LensKey, WrappedLensKey), CoreError> {
    let key = LensKey::from_bytes(random_bytes()?);
    let bytes = key.with_key(|plain| seal(Domain::Lens, lens_root, lens.as_raw(), plain))?;
    Ok((key, WrappedLensKey { bytes }))
}

/// Opens a wrapped lens key. A wrong root, another lens id, a wrapped media or
/// audio key, or a tampered blob fails.
pub fn unwrap_lens_key(
    lens_root: &DerivedKey,
    lens: LensId,
    wrapped: &WrappedLensKey,
) -> Result<LensKey, CoreError> {
    let plain = open(Domain::Lens, lens_root, lens.as_raw(), &wrapped.bytes)?;
    Ok(LensKey::from_bytes(plain))
}

/// Seals the same lens key under `new_root` (master rotation).
pub fn rewrap_lens_key(
    old_root: &DerivedKey,
    new_root: &DerivedKey,
    lens: LensId,
    wrapped: &WrappedLensKey,
) -> Result<WrappedLensKey, CoreError> {
    let plain =
        zeroize::Zeroizing::new(open(Domain::Lens, old_root, lens.as_raw(), &wrapped.bytes)?);
    let bytes = seal(Domain::Lens, new_root, lens.as_raw(), &plain)?;
    Ok(WrappedLensKey { bytes })
}
