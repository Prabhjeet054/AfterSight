//! macOS capture backend: ScreenCaptureKit, accessibility, Vision OCR, and NSWorkspace.
//!
//! # Purpose
//!
//! Implement the capture traits with macOS APIs. Text comes from the accessibility
//! tree first and from Vision OCR only as a fallback. This crate may use `unsafe`
//! only with a `// SAFETY:` comment and a test; `unsafe_op_in_unsafe_fn` is denied.
//!
//! # Invariants
//!
//! - Every OS call that can hang runs under a timeout.
//! - Excluded applications and private or incognito windows are never captured.
//! - Password fields are not read.
//!
//! # Must never
//!
//! - Block the capture callback on OCR or any other processing.
//! - Read a password field, or capture an excluded app or a private window.
//! - Use `unsafe` without a `// SAFETY:` comment and a test.

#![deny(unsafe_op_in_unsafe_fn)]
