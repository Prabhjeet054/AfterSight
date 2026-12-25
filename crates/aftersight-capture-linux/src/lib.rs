//! Linux capture backend: xdg-desktop-portal `ScreenCast` with `PipeWire` on
//! Wayland, X11 (x11rb) as the fallback, AT-SPI2 text, Tesseract OCR
//! ([ADR 0045](../../../docs/adr/0045-linux-capture-wayland-x11.md)).
//!
//! # Purpose
//!
//! Implements the `aftersight-capture` traits on Linux.
//!
//! # Layout
//!
//! - Portable logic, on every OS, tested everywhere: [`model`] (the OS
//!   traits and plain types), [`backend`] (which backend runs),
//!   [`exclusion`], [`atspi_walk`], [`browsers`] (`data/browsers.json`),
//!   [`pixels`], [`text_logic`].
//! - `sys` (Linux only): the OS calls. Portal + `PipeWire` (`sys::portal`,
//!   `sys::pw`), X11 (`sys::x11`), AT-SPI (`sys::atspi`), the Wayland
//!   foreign-toplevel list (`sys::toplevel`), the idle counter
//!   (`sys::idle`), process identities (`sys::procs`) and Tesseract
//!   (`sys::tesseract`).
//! - `adapters` (feature `capture`): `ScreenSource`, `TextSource`,
//!   `OcrEngine` and `TriggerSource` over the [`model`] traits. Off Linux
//!   they run against a fake OS, including the capture conformance suite.
//!
//! # Invariants
//!
//! - Every D-Bus portal call, `PipeWire` stream negotiation and AT-SPI query
//!   is wrapped in a timeout; screen grabs run on the shared screen engine
//!   (thread per call, 2 s), and three abandoned grabs in a row report
//!   `Degraded(CaptureWedge)`.
//! - A portal stream cannot exclude a window, so whenever an excluded
//!   window is focused or known to be visible the frame is skipped; it is
//!   never captured and then masked. X11 window mode grabs only the focused
//!   window by id.
//! - The `PipeWire` stream stays paused between grabs: it is activated for
//!   one frame per trigger.
//! - The portal's restore token lives in `aftersight-secrets` (through
//!   [`model::TokenStore`]), never in settings.
//! - Each `unsafe` block has a `// SAFETY:` comment and a test.
//!
//! # Must never
//!
//! - Read the text of an AT-SPI element with the `PASSWORD_TEXT` role.
//! - Capture an excluded app or a private browser window.
//! - Read keystrokes or input events: no `/dev/input`, evdev, uinput,
//!   XInput, `XRecord` or AT-SPI keyboard listeners, and never the `input`
//!   group (ADR 0012). Idle time comes from the display server's counter.
//! - Send a captured image, or text recognized from it, off the device.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "linux"), forbid(unsafe_code))]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc, clippy::module_name_repetitions)]
// AT-SPI, PipeWire and X11 names (PasswordText, XComposite) fill the docs.
#![allow(clippy::doc_markdown)]

pub mod atspi_walk;
pub mod backend;
pub mod browsers;
pub mod exclusion;
pub mod jpeg;
pub mod model;
pub mod pixels;
pub mod text_logic;

#[cfg(target_os = "linux")]
pub mod sys;

#[cfg(feature = "capture")]
pub mod adapters;
