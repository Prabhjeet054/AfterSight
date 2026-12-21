//! Windows capture backend: Windows.Graphics.Capture, UI Automation,
//! Windows.Media.Ocr, `WinEvent` hooks and WTS session state.
//!
//! # Purpose
//!
//! Implements the `aftersight-capture` traits on Windows 10 (2004+) and 11.
//! Off Windows the crate compiles to an empty library, so the workspace
//! builds on every OS.
//!
//! Phase 2 scaffold (P2-01): no behaviour yet.
//!
//! # Invariants
//!
//! - Every OS call that can hang (capture session start, UI Automation
//!   queries, OCR) is wrapped in a timeout.
//! - When an excluded window is visible during monitor capture, the frame is
//!   skipped; it is never captured and then masked.
//! - Our own windows set `WDA_EXCLUDEFROMCAPTURE`.
//! - Each `unsafe` block has a `// SAFETY:` comment and a test.
//!
//! # Must never
//!
//! - Read the value of a UI Automation element with `IsPassword` set.
//! - Capture an excluded app or a private browser window.
//! - Install a keyboard or mouse hook, or read keystrokes.
//! - Send a captured image, or text recognized from it, off the device.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]
