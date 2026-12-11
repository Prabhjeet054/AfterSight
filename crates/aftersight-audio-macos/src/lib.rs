//! macOS audio backend: microphone and system-audio capture behind the
//! `aftersight-audio` traits. Compiles to an empty library on other platforms.
//!
//! # Purpose
//!
//! Hold every macOS audio call (Core Audio, `ScreenCaptureKit` audio, and the
//! permission checks) so the rest of the workspace stays portable.
//!
//! # Invariants
//!
//! - Every unsafe block has a `SAFETY` comment (`undocumented_unsafe_blocks`).
//! - On non-macOS targets the crate is empty and forbids unsafe code.
//! - Capture starts only when the daemon says audio is enabled and consented.
//!
//! # Must never
//!
//! - Prompt for microphone permission on its own; the app asks, with context.
//! - Capture while audio is disabled, paused, or the screen is locked.
//! - Write raw audio to disk.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]
#![warn(clippy::pedantic)]

// The macOS adapters. Nothing is compiled on other targets, so the Linux CI
// job builds an empty library (the aftersight-capture-macos pattern).
#[cfg(target_os = "macos")]
mod mac;
