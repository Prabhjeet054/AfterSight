//! Where the master key lives: the `KeyStore` trait and its error and state types.

use std::time::Instant;

use secrecy::SecretBox;

use crate::deadline::run_before;

/// The 32-byte master key as it leaves a keystore. Zeroized on drop.
pub type MasterSecret = SecretBox<[u8; 32]>;

/// The kind of store behind a [`KeyStore`], for `/v1/health` and `doctor`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyStoreKind {
    /// macOS login keychain (`WhenUnlockedThisDeviceOnly`, not synchronizable).
    Keychain,
    /// Windows: key wrapped by the TPM (Microsoft Platform Crypto Provider).
    Tpm,
    /// Windows: DPAPI, user scope.
    Dpapi,
    /// Linux: Secret Service over D-Bus.
    SecretService,
    /// Linux opt-in: a key derived from a passphrase (Argon2id).
    Passphrase,
    /// No keystore on this OS yet. Every call is refused.
    Unsupported,
    /// A test double (the `testing` feature). Never in a release daemon.
    Test,
}

impl KeyStoreKind {
    /// Stable lower-case name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Keychain => "keychain",
            Self::Tpm => "tpm",
            Self::Dpapi => "dpapi",
            Self::SecretService => "secret_service",
            Self::Passphrase => "passphrase",
            Self::Unsupported => "unsupported",
            Self::Test => "test",
        }
    }

    /// Where the key is kept, for people (the doctor report and settings UI).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Keychain => "the login keychain",
            Self::Tpm => "the TPM (wrapped by a non-exportable per-user key)",
            Self::Dpapi => "Windows DPAPI (no TPM was usable when the key was created)",
            Self::SecretService => "the Secret Service keyring",
            Self::Passphrase => "a key derived from your passphrase",
            Self::Unsupported => "no keystore",
            Self::Test => "a test keystore",
        }
    }
}

/// Whether the master key can be read now. Reading this never creates a key
/// and never shows a prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Availability {
    /// The key is stored and readable.
    Ready,
    /// The store exists but is locked or refused access (for example the login
    /// keychain is locked). Retry after the user unlocks it. Never a reason to
    /// create a new key.
    Locked,
    /// The store answered and holds no master key.
    Missing,
    /// A key is stored but cannot be unwrapped on this machine (Windows: the
    /// TPM was cleared or the data came from another PC). Never a reason to
    /// create a new key or to fall back to a weaker store.
    Unavailable {
        /// One line for the user. Contains no key material and no path.
        reason: String,
    },
    /// This OS or configuration has no usable store.
    Unsupported {
        /// One line for the user. Contains no key material and no path.
        reason: String,
    },
}

/// A keystore failure. Messages contain no key material.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeyStoreError {
    /// The store is locked or refused access. No key was created.
    Locked,
    /// The store holds no master key (from a call that never creates one).
    Missing,
    /// An unfinished rotation: a pending key is stored next to the current one.
    RotationPending,
    /// `commit_rotation` or `abort_rotation` with no rotation pending.
    NoRotation,
    /// The stored item is not a 32-byte key.
    Corrupt,
    /// The OS call did not return before the deadline. A background call may
    /// still finish; it never replaces an existing key.
    TimedOut,
    /// A key is stored but cannot be unwrapped on this machine (the TPM key
    /// that wrapped it is gone). No key was created; nothing fell back.
    Unavailable(&'static str),
    /// This OS or configuration has no usable store.
    Unsupported(String),
    /// The OS store failed for another reason.
    Backend(&'static str),
}

impl std::fmt::Display for KeyStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locked => f.write_str("the keystore is locked or refused access"),
            Self::Missing => f.write_str("master key is missing"),
            Self::RotationPending => f.write_str("key rotation is incomplete"),
            Self::NoRotation => f.write_str("no key rotation is pending"),
            Self::Corrupt => f.write_str("stored master key is unusable"),
            Self::TimedOut => f.write_str("the keystore did not answer in time"),
            Self::Unavailable(why) => write!(f, "the master key cannot be unwrapped: {why}"),
            Self::Unsupported(reason) => write!(f, "no keystore: {reason}"),
            Self::Backend(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for KeyStoreError {}

/// The two keys of a rotation: the current one, which still protects the data,
/// and the pending one, stored but not yet current.
pub struct RotationKeys {
    /// The key that still protects existing data.
    pub previous: MasterSecret,
    /// The new key, stored as pending.
    pub next: MasterSecret,
}

/// Where the master key lives.
///
/// Every implementation must pass `tests/conformance.rs`. In particular:
///
/// - A locked store returns [`KeyStoreError::Locked`] and never creates a key.
/// - [`load_master`](Self::load_master) never creates a key.
/// - [`load_or_create_master`](Self::load_or_create_master) creates one only
///   when the store answered "no item" (never on lock, timeout or error), and
///   never while a rotation is pending.
/// - The key survives a process restart.
/// - There is no fallback to a weaker store.
pub trait KeyStore: Send + Sync {
    /// The kind of store.
    fn kind(&self) -> KeyStoreKind;

    /// Whether the key can be read now. Never creates a key, never prompts.
    fn is_available(&self) -> Availability;

    /// Returns the current master key. Never creates one.
    ///
    /// # Errors
    ///
    /// [`KeyStoreError::Missing`] when there is no key; `Locked`,
    /// `RotationPending`, `Corrupt`, `TimedOut` or a backend failure.
    fn load_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError>;

    /// Returns the current master key, or creates and stores one when the
    /// store holds none.
    ///
    /// A daemon with an existing data directory must call
    /// [`load_master`](Self::load_master) instead: a new key there would leave
    /// every byte of that data unreadable.
    ///
    /// # Errors
    ///
    /// As [`load_master`](Self::load_master), except `Missing`.
    fn load_or_create_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError>;

    /// Deletes the current key and any pending key. Deleting nothing is success.
    ///
    /// # Errors
    ///
    /// The store could not be changed.
    fn delete_master(&self) -> Result<(), KeyStoreError>;

    /// Generates a new key and stores it as pending; the current key stays.
    ///
    /// # Errors
    ///
    /// `Missing` without a current key, `RotationPending` when one is already
    /// pending, or a store failure. The default refuses: rotation is optional.
    fn begin_rotation(&self, deadline: Instant) -> Result<RotationKeys, KeyStoreError> {
        let _ = deadline;
        Err(KeyStoreError::Unsupported("this keystore cannot rotate the master key".to_owned()))
    }

    /// Makes the pending key current, after the database rekey and re-wrap.
    ///
    /// # Errors
    ///
    /// `NoRotation`, or a store failure.
    fn commit_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        let _ = deadline;
        Err(KeyStoreError::NoRotation)
    }

    /// Drops the pending key and keeps the current one. Safe only before the
    /// database was re-keyed.
    ///
    /// # Errors
    ///
    /// `NoRotation`, or a store failure.
    fn abort_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        let _ = deadline;
        Err(KeyStoreError::NoRotation)
    }
}

/// 32 bytes from the operating-system RNG. A failure never falls back to a
/// weaker source.
///
/// # Errors
///
/// The OS RNG failed.
pub fn generate_master() -> Result<MasterSecret, KeyStoreError> {
    use rand::rngs::OsRng;
    use rand::TryRngCore;
    let mut bytes = Box::new([0_u8; 32]);
    OsRng
        .try_fill_bytes(bytes.as_mut())
        .map_err(|_| KeyStoreError::Backend("the operating system random source failed"))?;
    Ok(SecretBox::new(bytes))
}

/// Runs a blocking keystore call on its own thread and waits until `deadline`.
///
/// # Errors
///
/// [`KeyStoreError::TimedOut`] when the call has not returned by `deadline`.
pub fn keystore_call<T: Send + 'static>(
    deadline: Instant,
    call: impl FnOnce() -> Result<T, KeyStoreError> + Send + 'static,
) -> Result<T, KeyStoreError> {
    run_before(deadline, call).unwrap_or(Err(KeyStoreError::TimedOut))
}
