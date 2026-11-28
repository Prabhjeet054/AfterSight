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
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]

// ScreenCaptureKit, Accessibility, Vision, and NSWorkspace stay in this module.
// It is compiled only on macOS, so a non-macOS build of this crate is an empty library.
#[cfg(target_os = "macos")]
mod platform {}

/// Tests in this module must not request Screen Recording or Accessibility.
/// Tests that need those permissions are `#[ignore]` and are not run in CI.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn non_permission_smoke() {}
}
