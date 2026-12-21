//! Key hierarchy, OS keychain access, and the ASM1 media file format.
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
//! - Screenshot and audio bytes are ASM1: XChaCha20-Poly1305 STREAM, a random
//!   19-byte nonce base, 64 KiB chunks, and associated data of the header (with
//!   its content-type byte in version 2) plus the frame or audio chunk id.
//!   Version 1 files (Phase 0 JPEG) still decrypt. Parsing a file never panics.
//!   A bad version or content type, an oversized chunk, or a short header fails closed.
//! - Phase 0 key classes derive byte-identical keys in every later version
//!   (golden test). Reserved classes (`SyncRoot`,
//!   `PolicyRoot`) derive nothing. Phase 1 classes are pinned the same way.
//! - Per-lens keys (Phase 2) are random keys wrapped under the lens root with
//!   their own associated data; deleting the wrapped key crypto-shreds the lens.
//! - Audio segment keys are wrapped under the audio root with their own
//!   associated data, so a screen key never opens as an audio key.
//!
//! # Must never
//!
//! - Log, display, or put key material in errors, environment variables, or arguments.
//! - Create a fresh master key when a stored key is unreadable or a rotation is unfinished.
//! - Disable encryption in any build, including a build that persists real data.

#![deny(unsafe_op_in_unsafe_fn)]
// Unsafe code is allowed only in the Keychain bindings and one zeroization test.
#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(all(not(debug_assertions), feature = "test-keystore"))]
compile_error!("the release daemon cannot be built with the in-memory test keystore");

mod asm1;
mod class;
mod error;
mod kcv;
mod kdf;
mod lens;
mod random;
mod secret;
mod store;
mod wrap;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod keychain;

pub use asm1::{
    decrypt_media_stream, decrypt_stream, encrypt_media_to_file, encrypt_to_file, parse_header,
    AsmHeader, AsmReader, ContentType, MediaKeyId, MediaObject, ASM1_CHUNK_SIZE, ASM1_HEADER_LEN,
    ASM1_HEADER_LEN_V1, ASM1_MAGIC, ASM1_MAX_CHUNK_SIZE, ASM1_VERSION, ASM1_VERSION_1,
    ASM1_VERSION_2,
};
pub use class::KeyClass;
pub use error::{CryptoError, ReservedClass};
pub use kcv::{key_check_value, verify_key_check, KeyCheckFailure, KeyCheckValue, KEY_CHECK_LABEL};
pub use kdf::derive_key;
pub use lens::{
    rewrap_lens_key, unwrap_lens_key, wrap_lens_key, WrappedLensKey, WRAPPED_LENS_KEY_LEN,
};
pub use secret::{DerivedKey, LensKey, MasterKey, SegmentKey};
pub use store::{KeyRotation, KeyStore};

#[cfg(any(test, feature = "test-keystore"))]
pub use store::InMemoryStore;
pub use wrap::{
    rewrap_audio_segment_key, rewrap_segment_key, unwrap_audio_segment_key, unwrap_segment_key,
    wrap_audio_segment_key, wrap_segment_key, WrappedSegmentKey, WRAPPED_SEGMENT_KEY_LEN,
};

#[cfg(target_os = "macos")]
pub use keychain::MacKeychainStore;

/// Keychain service name for the master key. The account is an internal detail.
pub const MASTER_KEY_SERVICE: &str = "com.aftersight.master";

#[cfg(test)]
#[allow(unsafe_code)]
mod tests;
