//! Encrypted store for API credentials and other long-lived secrets.
//!
//! # Purpose
//!
//! Hold the credentials the app needs. Phase 0 stores the API token HMAC key
//! material reference here. Provider API keys land in the same store later.
//! The database is `secrets.db`, separate from the capture database.
//!
//! # Invariants
//!
//! - SQLCipher is always on. The key is [`KeyClass::Secrets`] derived from the
//!   master key, passed as raw hex to `PRAGMA key`, with no passphrase KDF.
//! - Each value is sealed with XChaCha20-Poly1305 before it is inserted. The
//!   associated data is the secret's name, so a blob moved to another row does
//!   not open.
//! - Plaintext exists only inside [`secrecy::SecretString`], and only for the
//!   call that uses it. [`SecretRef`] carries the name until that call.
//! - Names match `^[a-z0-9_.-]{1,64}$`.
//! - [`SecretStore::wipe`] deletes the database, the WAL, and the SHM file. It
//!   does not overwrite bytes. APFS does not promise that an overwrite replaces
//!   the old blocks. The derived key is not stored next to the file; a copy
//!   made before wipe can still be opened until the master key is destroyed.
//!
//! # Must never
//!
//! - Persist a credential in plaintext.
//! - Place a secret in a log line, an error string, a panic payload, or [`Debug`].
//! - Create a new database over a file that failed to open.
//! - Put a secret into an environment variable, a process argument, or a prompt.
//!   [`SecretRef::with_secret`] is the point of use.

#![forbid(unsafe_code)]

mod name;
mod reference;
mod seal;
mod store;

pub use name::validate_name;
pub use reference::SecretRef;
pub use store::{SecretStore, SECRETS_FILE_NAME};

#[cfg(test)]
mod tests;
