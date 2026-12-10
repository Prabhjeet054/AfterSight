//! Master-key storage. Creation never overwrites a key that is already there.

use aftersight_core::CoreError;

#[cfg(any(test, feature = "test-keystore"))]
use std::sync::Mutex;

use crate::secret::MasterKey;

/// The previous master key and the pending replacement.
///
/// The store keeps the previous key installed and holds the new key as pending
/// until [`KeyStore::commit_rotation`]. Startup that sees a pending key fails
/// closed instead of choosing one and creating a database.
pub struct KeyRotation {
    previous: MasterKey,
    next: MasterKey,
}

impl KeyRotation {
    // Only the stores construct it: the Keychain store on macOS, the in-memory
    // store in tests.
    #[cfg(any(target_os = "macos", test, feature = "test-keystore"))]
    pub(crate) fn new(previous: MasterKey, next: MasterKey) -> Self {
        Self { previous, next }
    }

    /// The key that still protects existing data.
    pub fn previous(&self) -> &MasterKey {
        &self.previous
    }

    /// The key to install with `PRAGMA rekey` and segment re-wrap.
    pub fn next(&self) -> &MasterKey {
        &self.next
    }
}

/// Where the master key lives.
pub trait KeyStore {
    /// Returns the current master key, or creates one when the store is empty.
    ///
    /// An unfinished rotation is an error. A stored key that cannot be parsed
    /// is an error. This method does not replace either of those with a new key.
    fn load_or_create_master(&self) -> Result<MasterKey, CoreError>;

    /// Generates a new master key and stores it as pending.
    ///
    /// The current key stays installed. There is no current key, or a rotation
    /// is already pending: both are errors.
    fn rotate_master(&self) -> Result<KeyRotation, CoreError>;

    /// Makes the pending key current after the database rekey and the re-wrap.
    fn commit_rotation(&self) -> Result<(), CoreError>;

    /// Drops the pending key and leaves the current key in place.
    ///
    /// This is safe only when the database has not yet been re-keyed.
    fn abort_rotation(&self) -> Result<(), CoreError>;

    /// Deletes the current key and any pending key.
    fn destroy_master(&self) -> Result<(), CoreError>;
}

#[cfg(any(test, feature = "test-keystore"))]
struct MemorySlots {
    current: Option<MasterKey>,
    pending: Option<MasterKey>,
}

/// Process-local master key. Available in tests and with the `test-keystore` feature.
///
/// A release build that enables `test-keystore` does not compile.
#[cfg(any(test, feature = "test-keystore"))]
pub struct InMemoryStore {
    slots: Mutex<MemorySlots>,
}

#[cfg(any(test, feature = "test-keystore"))]
impl InMemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self { slots: Mutex::new(MemorySlots { current: None, pending: None }) }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, MemorySlots>, CoreError> {
        self.slots.lock().map_err(|_| CoreError::crypto("key store lock was poisoned"))
    }
}

#[cfg(any(test, feature = "test-keystore"))]
impl Default for InMemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, feature = "test-keystore"))]
impl KeyStore for InMemoryStore {
    fn load_or_create_master(&self) -> Result<MasterKey, CoreError> {
        let mut slots = self.lock()?;
        if slots.pending.is_some() {
            return Err(CoreError::crypto("key rotation is incomplete"));
        }
        if let Some(current) = &slots.current {
            return Ok(current.duplicate());
        }
        let created = MasterKey::generate()?;
        slots.current = Some(created.duplicate());
        Ok(created)
    }

    fn rotate_master(&self) -> Result<KeyRotation, CoreError> {
        let mut slots = self.lock()?;
        if slots.pending.is_some() {
            return Err(CoreError::crypto("key rotation is already pending"));
        }
        let Some(current) = &slots.current else {
            return Err(CoreError::crypto("master key is missing"));
        };
        let next = MasterKey::generate()?;
        let previous = current.duplicate();
        slots.pending = Some(next.duplicate());
        Ok(KeyRotation::new(previous, next))
    }

    fn commit_rotation(&self) -> Result<(), CoreError> {
        let mut slots = self.lock()?;
        let Some(pending) = slots.pending.take() else {
            return Err(CoreError::crypto("no key rotation is pending"));
        };
        slots.current = Some(pending);
        Ok(())
    }

    fn abort_rotation(&self) -> Result<(), CoreError> {
        let mut slots = self.lock()?;
        if slots.pending.take().is_none() {
            return Err(CoreError::crypto("no key rotation is pending"));
        }
        Ok(())
    }

    fn destroy_master(&self) -> Result<(), CoreError> {
        let mut slots = self.lock()?;
        slots.current = None;
        slots.pending = None;
        Ok(())
    }
}
