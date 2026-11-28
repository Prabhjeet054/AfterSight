//! Key hierarchy and OS keychain access.
//!
//! # Purpose
//!
//! Own the master key, the keys derived from it, and the wrapped per-segment
//! media keys. Encryption at rest is always on. This crate may use `unsafe`
//! only with a `// SAFETY:` comment and a test; `unsafe_op_in_unsafe_fn` is denied.
//!
//! # Invariants
//!
//! - The master key is 32 bytes from the operating-system RNG.
//! - Production storage is the macOS Keychain item `com.aftersight.master`,
//!   accessible only while this device is unlocked, and not iCloud-synchronizable.
//! - Callers outside this crate see key bytes only inside [`MasterKey::with_key`]
//!   (and the same method on derived and segment keys). Key types cannot be
//!   formatted or encoded.
//! - Derived keys use HKDF-SHA256. A wrapped segment key is a random key sealed
//!   under the media root, so master rotation re-wraps it and does not rewrite media.
//! - The in-memory store exists for tests. A release build that enables the
//!   `test-keystore` feature does not compile, so `aftersightd` cannot ship with it.
//!
//! # Must never
//!
//! - Log, display, or put key material in errors, environment variables, or arguments.
//! - Create a fresh master key when a stored key is unreadable or a rotation is unfinished.
//! - Disable encryption in any build, including a build that persists real data.

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(all(not(debug_assertions), feature = "test-keystore"))]
compile_error!("the release daemon cannot be built with the in-memory test keystore");

mod class;
mod kcv;
mod kdf;
mod random;
mod secret;
mod store;
mod wrap;

#[cfg(target_os = "macos")]
mod keychain;

pub use class::KeyClass;
pub use kcv::{key_check_value, verify_key_check, KeyCheckFailure, KeyCheckValue, KEY_CHECK_LABEL};
pub use kdf::derive_key;
pub use secret::{DerivedKey, MasterKey, SegmentKey};
pub use store::{KeyRotation, KeyStore};

#[cfg(any(test, feature = "test-keystore"))]
pub use store::InMemoryStore;
pub use wrap::{
    rewrap_segment_key, unwrap_segment_key, wrap_segment_key, WrappedSegmentKey,
    WRAPPED_SEGMENT_KEY_LEN,
};

#[cfg(target_os = "macos")]
pub use keychain::MacKeychainStore;

/// Keychain service name for the master key. The account is an internal detail.
pub const MASTER_KEY_SERVICE: &str = "com.aftersight.master";

#[cfg(test)]
mod tests;
