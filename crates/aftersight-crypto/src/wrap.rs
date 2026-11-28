//! Random per-segment media keys, sealed under the media root.
//!
//! Master rotation decrypts this blob with the old media root and seals it again
//! with the new one. The segment key, and therefore the media, stays the same.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use zeroize::Zeroize;

use aftersight_core::{CoreError, SegmentId};

use crate::random::random_bytes;
use crate::secret::{DerivedKey, SegmentKey};

const VERSION: u8 = 1;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;

/// Byte length of a [`WrappedSegmentKey`].
pub const WRAPPED_SEGMENT_KEY_LEN: usize = 1 + NONCE_LEN + 32 + TAG_LEN;

/// A segment key sealed with XChaCha20-Poly1305 under the media root.
///
/// Layout: version `1`, 24-byte nonce, ciphertext and tag. The associated data
/// is `aftersight/v1/wrapped-segment/` plus the segment id as 8 big-endian bytes,
/// so the blob cannot be opened for a different segment.
pub struct WrappedSegmentKey {
    bytes: [u8; WRAPPED_SEGMENT_KEY_LEN],
}

impl WrappedSegmentKey {
    /// The bytes to store in `segments.wrapped_key`.
    pub fn as_bytes(&self) -> &[u8; WRAPPED_SEGMENT_KEY_LEN] {
        &self.bytes
    }

    /// Parses a stored blob. The wrong length or version is corrupt input.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CoreError> {
        if bytes.len() != WRAPPED_SEGMENT_KEY_LEN || bytes.first() != Some(&VERSION) {
            return Err(CoreError::crypto("wrapped segment key is corrupt"));
        }
        let mut owned = [0u8; WRAPPED_SEGMENT_KEY_LEN];
        owned.copy_from_slice(bytes);
        Ok(Self { bytes: owned })
    }
}

/// Creates a random segment key and seals it under `media_root`.
pub fn wrap_segment_key(
    media_root: &DerivedKey,
    segment: SegmentId,
) -> Result<(SegmentKey, WrappedSegmentKey), CoreError> {
    let segment_key = SegmentKey::from_bytes(random_bytes()?);
    let wrapped = seal(media_root, segment, &segment_key)?;
    Ok((segment_key, wrapped))
}

/// Opens a wrapped segment key. A wrong media root or a tampered blob fails.
pub fn unwrap_segment_key(
    media_root: &DerivedKey,
    segment: SegmentId,
    wrapped: &WrappedSegmentKey,
) -> Result<SegmentKey, CoreError> {
    let plain = open(media_root, segment, wrapped)?;
    Ok(SegmentKey::from_bytes(plain))
}

/// Seals the same segment key under `new_root`.
///
/// `old_root` must open `wrapped`. The returned blob uses a fresh nonce.
pub fn rewrap_segment_key(
    old_root: &DerivedKey,
    new_root: &DerivedKey,
    segment: SegmentId,
    wrapped: &WrappedSegmentKey,
) -> Result<WrappedSegmentKey, CoreError> {
    let segment_key = unwrap_segment_key(old_root, segment, wrapped)?;
    seal(new_root, segment, &segment_key)
}

fn seal(
    media_root: &DerivedKey,
    segment: SegmentId,
    segment_key: &SegmentKey,
) -> Result<WrappedSegmentKey, CoreError> {
    let nonce: [u8; NONCE_LEN] = random_bytes()?;
    let aad = aad(segment);
    let ciphertext = segment_key.with_key(|plain| encrypt(media_root, &nonce, &aad, plain))?;
    let mut bytes = [0u8; WRAPPED_SEGMENT_KEY_LEN];
    bytes[0] = VERSION;
    bytes[1..1 + NONCE_LEN].copy_from_slice(&nonce);
    bytes[1 + NONCE_LEN..].copy_from_slice(&ciphertext);
    Ok(WrappedSegmentKey { bytes })
}

fn open(
    media_root: &DerivedKey,
    segment: SegmentId,
    wrapped: &WrappedSegmentKey,
) -> Result<[u8; 32], CoreError> {
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&wrapped.bytes[1..1 + NONCE_LEN]);
    let ciphertext = &wrapped.bytes[1 + NONCE_LEN..];
    let aad = aad(segment);
    let mut plain = encrypt_or_open(media_root, &nonce, &aad, ciphertext, false)?;
    if plain.len() != 32 {
        plain.zeroize();
        return Err(CoreError::integrity("wrapped segment key could not be opened"));
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&plain);
    plain.zeroize();
    Ok(key)
}

fn encrypt(
    media_root: &DerivedKey,
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plain: &[u8],
) -> Result<Vec<u8>, CoreError> {
    encrypt_or_open(media_root, nonce, aad, plain, true)
}

fn encrypt_or_open(
    media_root: &DerivedKey,
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    input: &[u8],
    sealing: bool,
) -> Result<Vec<u8>, CoreError> {
    let mut cipher_key = media_root.with_key(|bytes| *bytes);
    let cipher = XChaCha20Poly1305::new_from_slice(&cipher_key)
        .map_err(|_| CoreError::crypto("media root key was rejected"))?;
    cipher_key.zeroize();
    let nonce = XNonce::from(*nonce);
    let payload = Payload { msg: input, aad };
    let result =
        if sealing { cipher.encrypt(&nonce, payload) } else { cipher.decrypt(&nonce, payload) };
    result.map_err(|_| {
        if sealing {
            CoreError::crypto("segment key could not be wrapped")
        } else {
            CoreError::integrity("wrapped segment key could not be opened")
        }
    })
}

fn aad(segment: SegmentId) -> Vec<u8> {
    let mut out = b"aftersight/v1/wrapped-segment/".to_vec();
    out.extend_from_slice(&segment.as_raw().to_be_bytes());
    out
}
