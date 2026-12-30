//! Signed revocation lists (ADR 0051).
//!
//! A publisher's list is fetched only when the user checks for updates, and
//! only through the egress broker (the daemon's [`RevocationFetcher`]). It is
//! signed by the same key that signs the publisher's lenses:
//!
//! ```text
//! aftersight-revocation-v1 <128 hex: Ed25519 over SHA-256(domain | body)>\n
//! <body: TOML>
//! ```
//!
//! ```toml
//! publisher = "<key id>"
//! sequence = 7          # must grow: an older list is never applied again
//! [[revoked]]
//! id = "com.example.notes"
//! versions = ["1.0.0"]  # or ["*"] for every version
//! reason = "key_compromise"
//! ```

use ed25519_dalek::Signature;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::manifest::{key_id, reverse_dns};
use super::sign::{decode_hex, PublisherKey};
use super::PackageError;

/// Largest revocation list, bytes.
pub const REVOCATION_MAX_BYTES: usize = 256 * 1024;
/// Most entries in one list.
pub const REVOCATION_MAX_ENTRIES: usize = 1000;
const MAGIC: &str = "aftersight-revocation-v1 ";
const DOMAIN: &[u8] = b"aftersight-lens-revocation-v1\0";

/// Which versions an entry revokes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevokedVersions {
    /// Every version.
    All,
    /// These versions.
    Only(Vec<semver::Version>),
}

/// One revoked lens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revoked {
    /// The lens's package id.
    pub id: String,
    /// Which of its versions.
    pub versions: RevokedVersions,
    /// Short reason code (`key_compromise`, `malware`, ...).
    pub reason: String,
}

/// A verified revocation list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevocationList {
    /// The publisher key id it belongs to.
    pub publisher: String,
    /// Its sequence number.
    pub sequence: u64,
    /// The entries.
    pub revoked: Vec<Revoked>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawList {
    publisher: String,
    sequence: u64,
    #[serde(default)]
    revoked: Vec<RawRevoked>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRevoked {
    id: String,
    versions: Vec<String>,
    reason: String,
}

impl RevocationList {
    /// Verifies `bytes` with `key` and parses it.
    ///
    /// # Errors
    ///
    /// [`PackageError::TooLarge`], [`PackageError::Signature`] for a bad or
    /// foreign signature, [`PackageError::Revocation`] for a malformed body.
    pub fn verify(bytes: &[u8], key: &PublisherKey) -> Result<Self, PackageError> {
        if bytes.len() > REVOCATION_MAX_BYTES {
            return Err(PackageError::TooLarge);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| PackageError::Revocation)?;
        let (first, body) = text.split_once('\n').ok_or(PackageError::Revocation)?;
        let hex = first.strip_prefix(MAGIC).ok_or(PackageError::Revocation)?;
        let signature: [u8; 64] = decode_hex(hex).ok_or(PackageError::Signature)?;
        let digest = revocation_digest(body.as_bytes());
        key.verifying()
            .verify_strict(&digest, &Signature::from_bytes(&signature))
            .map_err(|_| PackageError::Signature)?;
        let raw: RawList = toml::from_str(body).map_err(|_| PackageError::Revocation)?;
        if !key_id(&raw.publisher) || raw.publisher != key.key_id() {
            return Err(PackageError::Signature);
        }
        if raw.revoked.len() > REVOCATION_MAX_ENTRIES || i64::try_from(raw.sequence).is_err() {
            return Err(PackageError::Revocation);
        }
        let revoked = raw.revoked.into_iter().map(entry).collect::<Result<Vec<_>, _>>()?;
        Ok(Self { publisher: raw.publisher, sequence: raw.sequence, revoked })
    }

    /// The reason a lens at `version` is revoked, if it is.
    #[must_use]
    pub fn reason_for(&self, id: &str, version: &semver::Version) -> Option<&str> {
        self.revoked
            .iter()
            .find(|entry| {
                entry.id == id
                    && match &entry.versions {
                        RevokedVersions::All => true,
                        RevokedVersions::Only(list) => list.contains(version),
                    }
            })
            .map(|entry| entry.reason.as_str())
    }
}

fn entry(raw: RawRevoked) -> Result<Revoked, PackageError> {
    let reason_ok = !raw.reason.is_empty()
        && raw.reason.len() <= 48
        && raw.reason.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !reverse_dns(&raw.id) || !reason_ok || raw.versions.is_empty() || raw.versions.len() > 64 {
        return Err(PackageError::Revocation);
    }
    let versions = if raw.versions == ["*"] {
        RevokedVersions::All
    } else {
        RevokedVersions::Only(
            raw.versions
                .iter()
                .map(|v| semver::Version::parse(v).map_err(|_| PackageError::Revocation))
                .collect::<Result<_, _>>()?,
        )
    };
    Ok(Revoked { id: raw.id, versions, reason: raw.reason })
}

/// What a revocation list's signature covers.
#[must_use]
pub fn revocation_digest(body: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    hasher.update(body);
    hasher.finalize().into()
}

/// Signs a revocation list body (publisher tooling and tests).
#[must_use]
pub fn sign_revocation_list(key: &ed25519_dalek::SigningKey, body: &str) -> Vec<u8> {
    use ed25519_dalek::Signer;
    let signature = key.sign(&revocation_digest(body.as_bytes()));
    let mut out = String::from(MAGIC);
    out.push_str(&super::sign::encode_hex(&signature.to_bytes()));
    out.push('\n');
    out.push_str(body);
    out.into_bytes()
}

/// Fetches a publisher's revocation list. The daemon implements it over the
/// egress broker (purpose `UpdateCheck`), and calls it only when the user
/// checks for updates; Offline mode refuses it there.
pub trait RevocationFetcher: Send + Sync {
    /// The bytes at `url` (an `https://` URL from `trusted_publishers`).
    ///
    /// # Errors
    ///
    /// Any failure: refused by the broker, network, too large.
    fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError>;
}

/// A fetch that did not return a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    /// The egress broker refused (Offline mode, allowlist).
    #[error("refused by the egress broker")]
    Refused,
    /// Network or server failure.
    #[error("revocation list unavailable")]
    Unavailable,
}
