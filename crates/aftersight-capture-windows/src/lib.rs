//! Windows capture backend: Windows.Graphics.Capture, UI Automation,
//! Windows.Media.Ocr, `WinEvent` hooks ([ADR 0044](../../../docs/adr/0044-windows-capture-api.md)).
//!
//! # Purpose
//!
//! Implements the `aftersight-capture` traits on Windows 10 (2004+) and 11.
//!
//! # Layout
//!
//! - Portable logic, on every OS, tested everywhere: [`model`] (the OS
//!   traits and plain types), [`exclusion`], [`uia_walk`], [`browsers`]
//!   (`data/browsers.json`), [`pixels`], [`text_logic`].
//! - `win` (Windows only): the OS calls. It depends on the `windows` crate
//!   and nothing else of ours, so the Windows CI leg compiles it today.
//! - `adapters` (feature `capture`): `ScreenSource`, `TextSource`,
//!   `OcrEngine` and `TriggerSource` over the [`model`] traits. Off Windows
//!   they run against a fake OS, including the capture conformance suite.
//!   On Windows the daemon turns the feature on once `aftersight-capture`
//!   builds there.
//!
//! # Invariants
//!
//! - Every OS call that can hang (capture start, UI Automation, OCR) runs on
//!   a worker thread with a timeout; three abandoned grabs in a row report
//!   `Degraded(CaptureWedge)`, as on macOS.
//! - Window mode (default) grabs only the foreground window by handle.
//!   Monitor mode skips (`ExcludedVisible`) whenever an excluded app's
//!   window is on that monitor, checked before and after the grab. Pixels
//!   are never captured and then masked.
//! - Our own windows set `WDA_EXCLUDEFROMCAPTURE`.
//! - Coordinates are physical pixels: the process is per-monitor DPI aware
//!   (v2) before any capture or UI Automation call.
//! - Each `unsafe` block has a `// SAFETY:` comment and a test.
//!
//! # Must never
//!
//! - Read the Value of a UI Automation element with `IsPassword` set.
//! - Capture an excluded app or a private browser window.
//! - Install a keyboard or mouse hook, register for raw input, or read
//!   keystrokes (ADR 0012). Idle comes from `GetLastInputInfo` only.
//! - Send a captured image, or text recognized from it, off the device.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc, clippy::module_name_repetitions)]
// UI Automation and WinRT names (IsPassword, ComboBox, InPrivate) fill the docs.
#![allow(clippy::doc_markdown)]

pub mod browsers;
pub mod exclusion;
pub mod model;
pub mod pixels;
pub mod text_logic;
pub mod uia_walk;

#[cfg(test)]
mod uia_walk_tests;

#[cfg(windows)]
pub mod win;

#[cfg(feature = "capture")]
pub mod adapters;
