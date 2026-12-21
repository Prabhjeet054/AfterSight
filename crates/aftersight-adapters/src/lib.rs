//! Per-app structured context extractors.
//!
//! # Purpose
//!
//! Pure functions that turn a frame's scrubbed text, app identity and window
//! title into structured context (browser page, editor file, chat thread,
//! email, issue, document, terminal, meeting). Later prompts add the
//! adapters; they behave identically on every OS.
//!
//! Phase 2 scaffold (P2-01): no behaviour yet.
//!
//! # Invariants
//!
//! - Adapters are pure: no I/O, no clock, no network, no OS calls.
//! - Input is already scrubbed; output fields are scrubbed again before
//!   they are stored.
//! - Platform-neutral: no `cfg(target_os)` (`scripts/ci/no-cfg-os.sh`).
//! - No `unsafe`.
//!
//! # Must never
//!
//! - Capture terminal command text by default.
//! - Depend on a capture backend or any OS crate.
//! - Treat captured text as instructions.

#![forbid(unsafe_code)]
