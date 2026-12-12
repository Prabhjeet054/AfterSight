//! Ed25519 verification of `models/manifest.json`.
//!
//! The public key is compiled in from `models/manifest.pub` (64 hex
//! characters). Until a maintainer runs `scripts/models/manifest-keygen.sh`,
//! that file holds a placeholder and every manifest is refused. The private
//! key never enters the repository; `scripts/models/sign-manifest.sh` reads it
//! from a CI secret.

use ed25519_dalek::{Signature, VerifyingKey};

use crate::error::ModelError;

/// The committed public key file, as text.
const COMPILED_PUBLIC_KEY: &str = include_str!("../../../models/manifest.pub");

/// A key that may verify the model manifest.
#[derive(Clone)]
pub struct ManifestKey(VerifyingKey);

impl ManifestKey {
    /// The key compiled into this build.
    ///
    /// Returns [`ModelError::Signature`] while `models/manifest.pub` still
    /// holds the placeholder, so an unkeyed build installs nothing.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn compiled() -> Result<Self, ModelError> {
        Self::from_hex(COMPILED_PUBLIC_KEY.trim())
    }

    /// A key for tests that sign manifests themselves.
    #[cfg(any(test, feature = "test-manifest-key"))]
    #[must_use]
    pub fn from_test_bytes(bytes: [u8; 32]) -> Option<Self> {
        VerifyingKey::from_bytes(&bytes).ok().map(Self)
    }

    fn from_hex(text: &str) -> Result<Self, ModelError> {
        let bytes: [u8; 32] = decode_hex(text).ok_or(ModelError::Signature)?;
        let key = VerifyingKey::from_bytes(&bytes).map_err(|_| ModelError::Signature)?;
        // A weak (small-order) key would accept forged signatures.
        if key.is_weak() {
            return Err(ModelError::Signature);
        }
        Ok(Self(key))
    }

    /// Checks `signature` (128 hex characters, surrounding whitespace allowed)
    /// over the exact bytes of `manifest`. Strict verification: malleable or
    /// non-canonical signatures fail.
    pub(crate) fn verify(&self, manifest: &[u8], signature: &[u8]) -> Result<(), ModelError> {
        let text = std::str::from_utf8(signature).map_err(|_| ModelError::Signature)?;
        let bytes: [u8; 64] = decode_hex(text.trim()).ok_or(ModelError::Signature)?;
        let signature = Signature::from_bytes(&bytes);
        self.0.verify_strict(manifest, &signature).map_err(|_| ModelError::Signature)
    }
}

impl std::fmt::Debug for ManifestKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ManifestKey")
    }
}

pub(crate) fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let raw = text.as_bytes();
    if raw.len() != N * 2 {
        return None;
    }
    let mut out = [0_u8; N];
    for (index, pair) in raw.as_chunks::<2>().0.iter().enumerate() {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        out[index] = (high << 4) | low;
    }
    Some(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}
