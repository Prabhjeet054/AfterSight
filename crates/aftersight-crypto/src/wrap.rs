//! Random per-segment media and audio keys, sealed under their root.
//!
//! Master rotation decrypts this blob with the old root and seals it again with
//! the new one. The segment key, and therefore the media or audio, stays the same.
//!
//! Screen media keys are sealed under the media root with the associated data
//! `aftersight/v1/wrapped-segment/<id>` (unchanged since Phase 0). Audio keys are
//! sealed under the audio root with `aftersight/v1/wrapped-audio-segment/<id>`,
//! so a wrapped screen key never opens as an audio key, even for the same id.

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

/// A segment key sealed with XChaCha20-Poly1305 under the media or audio root.
///
/// Layout: version `1`, 24-byte nonce, ciphertext and tag. The associated data
/// is `aftersight/v1/wrapped-segment/` plus the segment id as 8 big-endian bytes,
/// so the blob cannot be opened for a different segment.
pub struct WrappedSegmentKey {
    bytes: [u8; WRAPPED_SEGMENT_KEY_LEN],
}

impl WrappedSegmentKey {
    /// The bytes to store in `segments.wrapped_key` or `audio_segments.wrapped_key`.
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

/// Which root a wrapped key belongs to. It selects the associated data.
#[derive(Clone, Copy)]
pub(crate) enum Domain {
    Media,
    Audio,
    /// Per-lens storage keys under the lens root (Phase 2).
    Lens,
}

/// Creates a random segment key and seals it under `media_root`.
pub fn wrap_segment_key(
    media_root: &DerivedKey,
    segment: SegmentId,
) -> Result<(SegmentKey, WrappedSegmentKey), CoreError> {
    wrap_in(Domain::Media, media_root, segment)
}

/// Opens a wrapped segment key. A wrong media root or a tampered blob fails.
pub fn unwrap_segment_key(
    media_root: &DerivedKey,
    segment: SegmentId,
    wrapped: &WrappedSegmentKey,
) -> Result<SegmentKey, CoreError> {
    let plain = open(Domain::Media, media_root, segment.as_raw(), &wrapped.bytes)?;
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
    rewrap_in(Domain::Media, old_root, new_root, segment, wrapped)
}

/// Creates a random audio segment key and seals it under `audio_root`
/// ([`crate::KeyClass::AudioRoot`]).
pub fn wrap_audio_segment_key(
    audio_root: &DerivedKey,
    segment: SegmentId,
) -> Result<(SegmentKey, WrappedSegmentKey), CoreError> {
    wrap_in(Domain::Audio, audio_root, segment)
}

/// Opens a wrapped audio segment key. A wrong root, another segment id, a
/// wrapped screen media key, or a tampered blob fails.
pub fn unwrap_audio_segment_key(
    audio_root: &DerivedKey,
    segment: SegmentId,
    wrapped: &WrappedSegmentKey,
) -> Result<SegmentKey, CoreError> {
    let plain = open(Domain::Audio, audio_root, segment.as_raw(), &wrapped.bytes)?;
    Ok(SegmentKey::from_bytes(plain))
}

/// Seals the same audio segment key under `new_root`. `old_root` must open `wrapped`.
pub fn rewrap_audio_segment_key(
    old_root: &DerivedKey,
    new_root: &DerivedKey,
    segment: SegmentId,
    wrapped: &WrappedSegmentKey,
) -> Result<WrappedSegmentKey, CoreError> {
    rewrap_in(Domain::Audio, old_root, new_root, segment, wrapped)
}

fn wrap_in(
    domain: Domain,
    root: &DerivedKey,
    segment: SegmentId,
) -> Result<(SegmentKey, WrappedSegmentKey), CoreError> {
    let segment_key = SegmentKey::from_bytes(random_bytes()?);
    let bytes = segment_key.with_key(|plain| seal(domain, root, segment.as_raw(), plain))?;
    Ok((segment_key, WrappedSegmentKey { bytes }))
}

fn rewrap_in(
    domain: Domain,
    old_root: &DerivedKey,
    new_root: &DerivedKey,
    segment: SegmentId,
    wrapped: &WrappedSegmentKey,
) -> Result<WrappedSegmentKey, CoreError> {
    let plain = zeroize::Zeroizing::new(open(domain, old_root, segment.as_raw(), &wrapped.bytes)?);
    let bytes = seal(domain, new_root, segment.as_raw(), &plain)?;
    Ok(WrappedSegmentKey { bytes })
}

/// Seals a 32-byte key under `root` with the domain's associated data for `id`.
pub(crate) fn seal(
    domain: Domain,
    root: &DerivedKey,
    id: i64,
    plain: &[u8; 32],
) -> Result<[u8; WRAPPED_SEGMENT_KEY_LEN], CoreError> {
    let nonce: [u8; NONCE_LEN] = random_bytes()?;
    let aad = aad(domain, id);
    let ciphertext = encrypt(root, &nonce, &aad, plain)?;
    let mut bytes = [0u8; WRAPPED_SEGMENT_KEY_LEN];
    bytes[0] = VERSION;
    bytes[1..1 + NONCE_LEN].copy_from_slice(&nonce);
    bytes[1 + NONCE_LEN..].copy_from_slice(&ciphertext);
    Ok(bytes)
}

/// Opens a blob from [`seal`]. A wrong root, domain, id, or a tampered blob fails.
pub(crate) fn open(
    domain: Domain,
    media_root: &DerivedKey,
    id: i64,
    wrapped: &[u8; WRAPPED_SEGMENT_KEY_LEN],
) -> Result<[u8; 32], CoreError> {
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&wrapped[1..1 + NONCE_LEN]);
    let ciphertext = &wrapped[1 + NONCE_LEN..];
    let aad = aad(domain, id);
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

fn aad(domain: Domain, id: i64) -> Vec<u8> {
    let prefix: &[u8] = match domain {
        // Phase 0 bytes. Changing this makes every stored media key unreadable.
        Domain::Media => b"aftersight/v1/wrapped-segment/",
        Domain::Audio => b"aftersight/v1/wrapped-audio-segment/",
        Domain::Lens => b"aftersight/v1/wrapped-lens/",
    };
    let mut out = prefix.to_vec();
    out.extend_from_slice(&id.to_be_bytes());
    out
}
