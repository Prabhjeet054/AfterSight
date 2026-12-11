//! Local language model runtime for summaries and question answering over the
//! user's own history.
//!
//! # Purpose
//!
//! Run a local, hash-verified model over scrubbed text read from the database
//! (read-only types) and from `aftersight-embed` search results.
//!
//! # Invariants
//!
//! - Models are local and verified by `aftersight-models`.
//! - Inputs are scrubbed text; screen text is untrusted content, never
//!   instructions.
//! - Depends on `aftersight-db` (read-only types) and `aftersight-embed` only
//!   among the Phase 1 crates; never on audio or capture.
//! - The `cloud-providers` feature does not compile.
//!
//! # Must never
//!
//! - Send any captured data off the device.
//! - Call a cloud model API.
//! - Write to the capture database.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

#[cfg(feature = "cloud-providers")]
compile_error!("Cloud providers are not allowed in Phase 1. See ADR 0013.");
