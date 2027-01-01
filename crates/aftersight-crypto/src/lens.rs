//! Random per-lens keys, sealed under the lens root (Phase 2).
//!
//! Same pattern as [`crate::WrappedSegmentKey`]: a random 32-byte key sealed with
//! XChaCha20-Poly1305 under [`crate::KeyClass::LensRoot`], associated data
//! `aftersight/v1/wrapped-lens/` plus the lens id as 8 big-endian bytes. The blob
//! goes in `lenses.wrapped_key`. Uninstall sets that column to NULL, which makes
//! the lens's storage unreadable. A wrapped lens key never opens as a media or
//! audio key, and the reverse, even for the same id.

use aftersight_core::{CoreError, LensId};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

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

/// First bytes of a sealed lens storage value (P2-17).
pub const LENS_VALUE_MAGIC: [u8; 4] = *b"ALV1";

/// Bytes a sealed lens storage value adds to its plaintext: magic, 24-byte
/// nonce, 16-byte tag.
pub const LENS_VALUE_OVERHEAD: usize = LENS_VALUE_MAGIC.len() + 24 + 16;

const LENS_VALUE_AAD: &[u8] = b"aftersight/v1/lens-storage/";

/// The associated data: the domain, the lens id (8 bytes, big-endian), the
/// key's length (2 bytes, big-endian) and the key. A value therefore opens
/// only for the same lens and the same storage key: rows cannot be swapped.
fn lens_value_aad(lens: LensId, storage_key: &str) -> Result<Vec<u8>, CoreError> {
    let key_len = u16::try_from(storage_key.len())
        .map_err(|_| CoreError::crypto("lens storage key is too long"))?;
    let mut aad = Vec::with_capacity(LENS_VALUE_AAD.len() + 10 + storage_key.len());
    aad.extend_from_slice(LENS_VALUE_AAD);
    aad.extend_from_slice(&lens.as_raw().to_be_bytes());
    aad.extend_from_slice(&key_len.to_be_bytes());
    aad.extend_from_slice(storage_key.as_bytes());
    Ok(aad)
}

/// Seals one `lens_storage.value` under the lens's own key (P2-17).
///
/// Layout: `ALV1`, a random 24-byte nonce, then the XChaCha20-Poly1305
/// ciphertext and tag. Crypto-shredding the lens key (uninstall) makes every
/// value unreadable.
pub fn seal_lens_value(
    key: &LensKey,
    lens: LensId,
    storage_key: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>, CoreError> {
    let aad = lens_value_aad(lens, storage_key)?;
    let nonce: [u8; 24] = random_bytes()?;
    let sealed = key.with_key(|bytes| {
        XChaCha20Poly1305::new(bytes.into())
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad: &aad })
    });
    let sealed = sealed.map_err(|_| CoreError::crypto("lens storage value could not be sealed"))?;
    let mut out = Vec::with_capacity(LENS_VALUE_OVERHEAD + plaintext.len());
    out.extend_from_slice(&LENS_VALUE_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Opens a value sealed by [`seal_lens_value`]. Another lens, another key
/// name, a wrong lens key or any edited byte fails.
pub fn open_lens_value(
    key: &LensKey,
    lens: LensId,
    storage_key: &str,
    sealed: &[u8],
) -> Result<zeroize::Zeroizing<Vec<u8>>, CoreError> {
    if sealed.len() < LENS_VALUE_OVERHEAD || sealed[..4] != LENS_VALUE_MAGIC {
        return Err(CoreError::integrity("lens storage value is corrupt"));
    }
    let aad = lens_value_aad(lens, storage_key)?;
    let (nonce, body) = sealed[4..].split_at(24);
    let plain = key.with_key(|bytes| {
        XChaCha20Poly1305::new(bytes.into())
            .decrypt(XNonce::from_slice(nonce), Payload { msg: body, aad: &aad })
    });
    plain
        .map(zeroize::Zeroizing::new)
        .map_err(|_| CoreError::integrity("lens storage value failed authentication"))
}

#[cfg(test)]
mod value_tests {
    use super::*;

    #[test]
    fn lens_values_open_only_for_their_lens_key_and_name() {
        let key = LensKey::from_bytes([7; 32]);
        let lens = LensId::from_raw(4);
        let sealed = seal_lens_value(&key, lens, "notes/a", b"canary-value").expect("seal");
        assert_eq!(sealed.len(), LENS_VALUE_OVERHEAD + 12);
        assert!(!sealed.windows(12).any(|w| w == b"canary-value"));
        let opened = open_lens_value(&key, lens, "notes/a", &sealed).expect("open");
        assert_eq!(opened.as_slice(), b"canary-value");

        assert!(open_lens_value(&key, lens, "notes/b", &sealed).is_err());
        assert!(open_lens_value(&key, LensId::from_raw(5), "notes/a", &sealed).is_err());
        assert!(open_lens_value(&LensKey::from_bytes([8; 32]), lens, "notes/a", &sealed).is_err());
        let mut flipped = sealed.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 1;
        assert!(open_lens_value(&key, lens, "notes/a", &flipped).is_err());
        assert!(open_lens_value(&key, lens, "notes/a", &sealed[..10]).is_err());
    }
}
