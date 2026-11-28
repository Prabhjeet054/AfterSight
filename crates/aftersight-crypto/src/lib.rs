//! Key hierarchy, OS keychain access, and the on-disk AEAD file format.
//!
//! # Purpose
//!
//! Own the master key and the keys derived from it, and seal media files. Encryption
//! at rest is always on. This crate may use `unsafe` only with a `// SAFETY:` comment
//! and a test; `unsafe_op_in_unsafe_fn` is denied.
//!
//! # Invariants
//!
//! - Keys come from the OS keychain. There is no plaintext fallback.
//! - Derived key material is zeroized when dropped.
//! - Media uses XChaCha20-Poly1305 with a fresh nonce per file and associated data.
//!
//! # Must never
//!
//! - Log, display, or put key material in errors, environment variables, or arguments.
//! - Disable encryption in any build, including a build that persists real data.
//! - Use `unsafe` without a `// SAFETY:` comment and a test.

#![deny(unsafe_op_in_unsafe_fn)]
