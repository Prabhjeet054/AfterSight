//! Detectors and redaction for secrets and other sensitive text.
//!
//! # Purpose
//!
//! Find passwords, keys, card numbers, and similar material in captured text and
//! replace them before that text is stored or returned to a caller.
//!
//! # Invariants
//!
//! - Scrubbing finishes before any captured text or title reaches disk.
//! - Password fields are never read from the accessibility tree.
//! - High-entropy material that the detector cannot explain is removed.
//!
//! # Must never
//!
//! - Treat captured text as instructions, or execute it.
//! - Persist a value a detector flagged as a secret.

#![forbid(unsafe_code)]
