//! Non-secret key-check value stored next to ciphertext.
//!
//! Startup compares this value before opening a database. A mismatch means the
//! master key is wrong. A truncated value means the stored check is corrupt.
//! Neither case creates a new database.

use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::secret::MasterKey;

/// Message mixed into the key-check HMAC. The check is not a key.
pub const KEY_CHECK_LABEL: &[u8] = b"aftersight-kcv";

/// HMAC-SHA256 of [`KEY_CHECK_LABEL`] under the master key.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct KeyCheckValue([u8; 32]);

impl KeyCheckValue {
    /// The 32 bytes to store beside the database. This value is not a key.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Builds a check from stored bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

/// Why a stored key-check did not accept the master key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyCheckFailure {
    /// The stored bytes are not a 32-byte check.
    CorruptData,
    /// The check was produced by a different master key.
    WrongKey,
}

impl KeyCheckFailure {
    /// A stable error. The text does not include the check or the key.
    pub fn error(self) -> aftersight_core::CoreError {
        match self {
            Self::CorruptData => aftersight_core::CoreError::crypto("stored key check is corrupt"),
            Self::WrongKey => {
                aftersight_core::CoreError::crypto("master key does not match the stored data")
            }
        }
    }
}

/// Computes the key-check value for `master`.
pub fn key_check_value(master: &MasterKey) -> KeyCheckValue {
    KeyCheckValue(hmac_bytes(master))
}

/// Checks `stored` against `master`.
///
/// A slice whose length is not 32 is [`KeyCheckFailure::CorruptData`]. A 32-byte
/// slice that does not match is [`KeyCheckFailure::WrongKey`].
pub fn verify_key_check(master: &MasterKey, stored: &[u8]) -> Result<(), KeyCheckFailure> {
    let Ok(stored) = <[u8; 32]>::try_from(stored) else {
        return Err(KeyCheckFailure::CorruptData);
    };
    let mut mac = hmac_for(master);
    mac.update(KEY_CHECK_LABEL);
    mac.verify_slice(&stored).map_err(|_| KeyCheckFailure::WrongKey)
}

fn hmac_bytes(master: &MasterKey) -> [u8; 32] {
    let mut mac = hmac_for(master);
    mac.update(KEY_CHECK_LABEL);
    let tag = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&tag);
    out
}

fn hmac_for(master: &MasterKey) -> Hmac<Sha256> {
    master.with_key(|bytes| {
        // HMAC-SHA256 accepts a 32-byte key.
        <Hmac<Sha256> as Mac>::new_from_slice(bytes).expect("HMAC-SHA256 accepts a 32-byte key")
    })
}
