//! Linux capture backend: xdg-desktop-portal `ScreenCast` with `PipeWire` on
//! Wayland, X11 (x11rb) as the fallback, AT-SPI2 text, Tesseract OCR and
//! logind / `ScreenSaver` session state.
//!
//! # Purpose
//!
//! Implements the `aftersight-capture` traits on Linux. Off Linux the crate
//! compiles to an empty library, so the workspace builds on every OS.
//!
//! Phase 2 scaffold (P2-01): no behaviour yet.
//!
//! # Invariants
//!
//! - Every D-Bus portal call, `PipeWire` stream negotiation and AT-SPI query
//!   is wrapped in a timeout.
//! - A portal stream cannot exclude a window, so whenever an excluded window
//!   is visible or focused the frame is skipped; it is never captured and
//!   then masked.
//! - Each `unsafe` block has a `// SAFETY:` comment and a test.
//!
//! # Must never
//!
//! - Read the text of an AT-SPI element with the `PASSWORD_TEXT` role.
//! - Capture an excluded app or a private browser window.
//! - Read keystrokes or input events.
//! - Send a captured image, or text recognized from it, off the device.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "linux"), forbid(unsafe_code))]
