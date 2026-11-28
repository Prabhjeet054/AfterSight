//! Shared types for Aftersight: errors, identifiers, time, and tracing with redaction.
//!
//! # Purpose
//!
//! Other crates use this one for identifiers, the error taxonomy, the clock, and the
//! redacting tracing layer. It does not know about capture, storage, or the network.
//!
//! # Invariants
//!
//! - Identifiers are opaque newtypes.
//! - Timestamps are UTC milliseconds, and time-dependent logic takes a clock.
//! - `Display` of errors and info-level logs exclude secrets, titles, URLs, and captured text.
//!
//! # Must never
//!
//! - Log, format, or embed key material, tokens, or captured content.
//! - Depend on a platform capture backend, the database, or the network.

#![forbid(unsafe_code)]
