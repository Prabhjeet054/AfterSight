//! The master key from a platform keystore.
//!
//! The stores themselves (macOS Keychain, and in Phase 2 the TPM, DPAPI,
//! Secret Service and passphrase stores) live in `aftersight-platform` behind
//! its `KeyStore` trait (P2-04). This module turns what they return into a
//! [`MasterKey`], and their errors into [`CoreError`]s. Creation never
//! overwrites a key that is already there.

use std::time::Instant;

use aftersight_core::CoreError;
use aftersight_platform::{ExposeSecret, KeyStore, KeyStoreError, MasterSecret};

use crate::secret::MasterKey;

/// The previous master key and the pending replacement.
///
/// The store keeps the previous key installed and holds the new key as pending
/// until `commit_rotation`. Startup that sees a pending key fails closed
/// instead of choosing one and creating a database.
pub struct KeyRotation {
    previous: MasterKey,
    next: MasterKey,
}

impl KeyRotation {
    /// The key that still protects existing data.
    pub fn previous(&self) -> &MasterKey {
        &self.previous
    }

    /// The key to install with `PRAGMA rekey` and segment re-wrap.
    pub fn next(&self) -> &MasterKey {
        &self.next
    }
}

impl MasterKey {
    /// Copies the key a keystore returned. The keystore's copy is zeroized
    /// when the caller drops it.
    #[must_use]
    pub fn from_secret(secret: &MasterSecret) -> Self {
        Self::from_bytes(*secret.expose_secret())
    }
}

/// A keystore error as a [`CoreError`]. The messages are the Phase 0 ones
/// where Phase 0 had the case.
pub fn keystore_error(err: &KeyStoreError) -> CoreError {
    CoreError::crypto(match err {
        KeyStoreError::Locked => "the keystore is locked or refused access",
        KeyStoreError::Missing => "master key is missing",
        KeyStoreError::RotationPending => "key rotation is incomplete",
        KeyStoreError::NoRotation => "no key rotation is pending",
        KeyStoreError::Corrupt => "stored master key is unusable",
        KeyStoreError::TimedOut => "the keystore did not answer in time",
        KeyStoreError::Unavailable(_) => {
            "the master key is stored but cannot be unwrapped on this machine; no new key was created"
        }
        KeyStoreError::Unsupported(_) => "there is no keystore on this platform",
        KeyStoreError::Backend(message) => message,
    })
}

/// The current master key. Never creates one: use this when data already
/// exists, where a new key would orphan it.
///
/// # Errors
///
/// "master key is missing", a locked store, an unfinished rotation, or a
/// store failure.
pub fn load_master(store: &dyn KeyStore, deadline: Instant) -> Result<MasterKey, CoreError> {
    store
        .load_master(deadline)
        .map(|secret| MasterKey::from_secret(&secret))
        .map_err(|err| keystore_error(&err))
}

/// The current master key, or a new one stored now when the store is empty.
///
/// # Errors
///
/// A locked store, an unfinished rotation, an unusable item, or a store
/// failure. None of these creates a key.
pub fn load_or_create_master(
    store: &dyn KeyStore,
    deadline: Instant,
) -> Result<MasterKey, CoreError> {
    store
        .load_or_create_master(deadline)
        .map(|secret| MasterKey::from_secret(&secret))
        .map_err(|err| keystore_error(&err))
}

/// Generates a new key and stores it as pending; the current key stays.
///
/// # Errors
///
/// No current key, a rotation already pending, or a store failure.
pub fn begin_rotation(store: &dyn KeyStore, deadline: Instant) -> Result<KeyRotation, CoreError> {
    let keys = store.begin_rotation(deadline).map_err(|err| keystore_error(&err))?;
    Ok(KeyRotation {
        previous: MasterKey::from_secret(&keys.previous),
        next: MasterKey::from_secret(&keys.next),
    })
}
