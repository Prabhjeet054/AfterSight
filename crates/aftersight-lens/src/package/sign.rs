//! Publisher keys and package signatures (ADR 0051).
//!
//! A signed package's `signature` entry is 80 bytes: the publisher key id
//! (16 bytes) and an Ed25519 signature (64 bytes). The signature covers the
//! SHA-256 of a canonical encoding of every other entry, sorted by name:
//!
//! ```text
//! "aftersight-lens-package-v1\0"
//! for each entry: u8 name length | name | u64 BE length | SHA-256(content)
//! ```
//!
//! so changing, adding or removing any byte of any entry, the manifest
//! included, breaks it. Verification is strict (no malleable or small-order
//! signatures) and weak keys are refused.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

use super::tar::Entry;
use super::PackageError;

/// The first-party publisher key, compiled in from `lenses/first-party.pub`
/// (64 hex characters). It holds `unset` until a maintainer generates the
/// key; until then no package verifies as first-party.
const FIRST_PARTY_KEY: &str = include_str!("../../../../lenses/first-party.pub");

/// Name of the signature entry.
pub const SIGNATURE_ENTRY: &str = "signature";
/// Length of the signature entry.
pub const SIGNATURE_LEN: usize = KEY_ID_LEN + 64;
/// Bytes of a key id.
pub const KEY_ID_LEN: usize = 16;

const DOMAIN: &[u8] = b"aftersight-lens-package-v1\0";

/// An Ed25519 publisher key that may sign lenses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublisherKey(VerifyingKey);

impl PublisherKey {
    /// The compiled-in first-party key, or `None` while it is unset.
    #[must_use]
    pub fn first_party() -> Option<Self> {
        Self::from_hex(FIRST_PARTY_KEY.trim()).ok()
    }

    /// Parses 64 hex characters, as a user pastes them in Settings.
    ///
    /// # Errors
    ///
    /// [`PackageError::BadKey`] for anything else, or a weak key.
    pub fn from_hex(text: &str) -> Result<Self, PackageError> {
        let bytes: [u8; 32] = decode_hex(text.trim()).ok_or(PackageError::BadKey)?;
        Self::from_bytes(&bytes)
    }

    /// From the 32 stored bytes.
    ///
    /// # Errors
    ///
    /// [`PackageError::BadKey`] for an invalid or weak key.
    pub fn from_bytes(bytes: &[u8; 32]) -> Result<Self, PackageError> {
        let key = VerifyingKey::from_bytes(bytes).map_err(|_| PackageError::BadKey)?;
        if key.is_weak() {
            return Err(PackageError::BadKey);
        }
        Ok(Self(key))
    }

    pub(crate) fn verifying(&self) -> &VerifyingKey {
        &self.0
    }

    /// The 32 public key bytes.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    /// The key id: the first 16 bytes of SHA-256 of the key.
    #[must_use]
    pub fn key_id_bytes(&self) -> [u8; KEY_ID_LEN] {
        let digest = Sha256::digest(self.0.as_bytes());
        let mut id = [0u8; KEY_ID_LEN];
        id.copy_from_slice(&digest[..KEY_ID_LEN]);
        id
    }

    /// The key id as 32 lowercase hex characters (`manifest.toml`'s
    /// `publisher`, `trusted_publishers.key_id`).
    #[must_use]
    pub fn key_id(&self) -> String {
        encode_hex(&self.key_id_bytes())
    }

    /// The fingerprint shown before the user trusts a key: the key id in
    /// eight groups of four uppercase hex digits.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.key_id())
    }

    /// Checks a package's signature entry against its other entries.
    pub(crate) fn verify(&self, entries: &[Entry], signature: &[u8]) -> Result<(), PackageError> {
        if signature.len() != SIGNATURE_LEN || signature[..KEY_ID_LEN] != self.key_id_bytes() {
            return Err(PackageError::Signature);
        }
        let mut bytes = [0u8; 64];
        bytes.copy_from_slice(&signature[KEY_ID_LEN..]);
        self.0
            .verify_strict(&package_digest(entries), &Signature::from_bytes(&bytes))
            .map_err(|_| PackageError::Signature)
    }
}

/// Formats a 32-character key id as `ABCD EF01 ...`.
#[must_use]
pub fn fingerprint(key_id: &str) -> String {
    key_id
        .to_ascii_uppercase()
        .as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The key id a signature entry names, if it is well formed.
pub(crate) fn signature_key_id(signature: &[u8]) -> Option<String> {
    (signature.len() == SIGNATURE_LEN).then(|| encode_hex(&signature[..KEY_ID_LEN]))
}

/// The digest a package signature covers. `entries` must not include the
/// signature entry; they are taken in name order.
#[must_use]
pub fn package_digest(entries: &[Entry]) -> [u8; 32] {
    let mut sorted: Vec<&Entry> = entries.iter().filter(|e| e.name != SIGNATURE_ENTRY).collect();
    sorted.sort_by_key(|entry| entry.name);
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    for entry in sorted {
        let name = entry.name.as_bytes();
        hasher.update([u8::try_from(name.len()).unwrap_or(u8::MAX)]);
        hasher.update(name);
        hasher.update((entry.data.len() as u64).to_be_bytes());
        hasher.update(Sha256::digest(&entry.data));
    }
    hasher.finalize().into()
}

/// The signature entry for `entries`, made with `key` (for `lens sign`,
/// P2-18, and tests). The caller handles the private key; it is never read
/// from argv or the environment here.
#[must_use]
pub fn sign_entries(key: &SigningKey, entries: &[Entry]) -> Vec<u8> {
    let public = PublisherKey(key.verifying_key());
    let mut out = public.key_id_bytes().to_vec();
    out.extend_from_slice(&key.sign(&package_digest(entries)).to_bytes());
    out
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

pub(crate) fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = text.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; N];
    for (i, pair) in bytes.chunks(2).enumerate() {
        out[i] = nibble(pair[0])? << 4 | nibble(pair[1])?;
    }
    Some(out)
}
