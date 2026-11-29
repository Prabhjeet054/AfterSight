//! macOS capture backend: `ScreenCaptureKit`, accessibility, Vision OCR, and `NSWorkspace`.
//!
//! # Purpose
//!
//! Check Screen Recording and Accessibility, and later implement the capture
//! traits. Permission prompts stay on the onboarding button. The poll and the
//! daemon startup only preflight.
//!
//! # Invariants
//!
//! - `request_screen_recording` is the only call that can show the Screen
//!   Recording prompt, and nothing in this crate calls it during startup.
//! - Accessibility trust is read with the prompt forced off.
//! - A permission change restarts the pipeline at most once every 30 seconds.
//! - Accessibility trust and opening System Settings return within 2 seconds.
//!   The Screen Recording request dialog is not timed: the user is answering
//!   it, and the poll never calls it.
//! - `unsafe` is paired with a `// SAFETY:` comment and a test.
//!
//! # Must never
//!
//! - Call `CGRequestScreenCaptureAccess` from the poll, from daemon startup, or
//!   from a test that is not `#[ignore]`.
//! - Read a password field, or capture an excluded app or a private window.
//! - Use `unsafe` without a `// SAFETY:` comment and a test.

#![deny(unsafe_op_in_unsafe_fn)]
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

mod monitor;
mod source;

#[cfg(target_os = "macos")]
mod mac;

pub use monitor::{PermissionEvent, PermissionMonitor, POLL_INTERVAL, RESTART_INTERVAL};
pub use source::{PermissionSnapshot, PermissionSource, ScriptPermissions};

#[cfg(target_os = "macos")]
pub use mac::{
    accessibility_trusted, open_accessibility_settings, preflight_screen_recording,
    request_screen_recording, MacPermissions, ACCESSIBILITY_SETTINGS_URL,
};
