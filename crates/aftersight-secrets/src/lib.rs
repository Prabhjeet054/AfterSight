//! Encrypted store for API credentials and other long-lived secrets.
//!
//! # Purpose
//!
//! Hold credentials encrypted under a key derived from the master key. Plaintext
//! exists only inside `zeroize` and `secrecy` wrappers, and only in memory.
//!
//! # Invariants
//!
//! - A credential is encrypted before it is written.
//! - Token verifiers are stored as hashes and compared in constant time.
//! - Dropping a secret zeroes its bytes.
//!
//! # Must never
//!
//! - Persist a credential in plaintext.
//! - Place a secret in a log line, an error string, or a panic payload.

#![forbid(unsafe_code)]
