//! macOS capture backend: `ScreenCaptureKit`, accessibility, Vision OCR, and `NSWorkspace`.
//!
//! # Purpose
//!
//! Check Screen Recording and Accessibility, and grab frames with
//! `ScreenCaptureKit`. Permission prompts stay on the onboarding button. The
//! poll and the daemon startup only preflight. Grabs use `SCScreenshotManager`
//! on macOS 14 and newer.
//!
//! # Invariants
//!
//! - `request_screen_recording` and `prompt_accessibility` are the only calls
//!   that can show a permission prompt. Nothing in this crate calls them; the
//!   daemon calls them only from the onboarding route, never at startup.
//! - Accessibility trust is read with the prompt forced off.
//! - A permission change restarts the pipeline at most once every 30 seconds.
//! - Accessibility trust and opening System Settings return within 2 seconds.
//!   The Screen Recording request dialog is not timed: the user is answering
//!   it, and the poll never calls it.
//! - A screen grab runs on `aftersight-sck` and returns within 2 seconds.
//!   Three abandoned grabs in a row report `Degraded(CaptureWedge)`.
//! - Excluded bundle ids are removed by `SCContentFilter` before pixels are copied.
//! - Focus and title notifications wait 500 ms and become one window-focus trigger.
//! - Idle triggers fire only while the last input was under 60 seconds ago.
//! - Lock, machine sleep, and display sleep set the system flags and emit pause.
//!   No capture trigger is queued while any of those holds is set.
//! - Workspace notifications arrive on an operation queue and only set flags.
//!   The engine runs on `aftersight-triggers`. A full queue drops the oldest trigger.
//! - The accessibility walk runs on `aftersight-ax`, stops at depth 40, 5,000
//!   nodes, 100,000 characters, or 300 ms, and sets a 0.25 s messaging timeout.
//! - `AXValue` of an `AXSecureTextField`, or of that subrole, is never read.
//!   A focused secure field sets `contains_secure_field`.
//! - OCR uses `VNRecognizeTextRequest` on a local `CGImage`. Idle bursts use
//!   accurate recognition. Every other burst uses fast recognition. Language
//!   correction and automatic language detection stay on. The longest edge is
//!   capped at 2560 before Vision sees the pixels. A call that exceeds 3
//!   seconds returns while at most two Vision calls are still in flight.
//! - `unsafe` is paired with a `// SAFETY:` comment and a test.
//! - The governor's readers (power sources, Low Power Mode, thermal state,
//!   process CPU time, thread `QoS`) cannot prompt and read no content.
//! - `MacPortOwnerProbe` lists this user's processes listening on a port
//!   (libproc) and reports a team id only for running code whose signature
//!   is valid and chains to Apple's Developer ID (ADR 0027). It cannot
//!   prompt and reads no content.
//!
//! # Must never
//!
//! - Call `CGRequestScreenCaptureAccess` from the poll, from daemon startup, or
//!   from a test that is not `#[ignore]`.
//! - Read `AXValue` of a secure text field, or capture an excluded app or a
//!   private window.
//! - Install a `CGEventTap`, or read a window title, an accessibility value, or a
//!   keystroke from the trigger callback.
//! - Send a captured image, or the text recognized from it, off the machine.
//!   OCR has no URL and no network request.
//! - Use `unsafe` without a `// SAFETY:` comment and a test.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

mod monitor;
mod screen;
mod source;
// The walk and trigger logic is portable so its unit tests also run on Linux
// CI. Only the macOS adapters (`text_mac`, `trigger_mac`) call it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod text;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod trigger;

#[cfg(target_os = "macos")]
mod port_owner;

#[cfg(target_os = "macos")]
mod sck;

#[cfg(target_os = "macos")]
mod mac;

#[cfg(target_os = "macos")]
mod text_mac;

#[cfg(target_os = "macos")]
mod trigger_mac;

#[cfg(target_os = "macos")]
mod ocr_mac;

#[cfg(target_os = "macos")]
mod governor_mac;

#[cfg(target_os = "macos")]
mod jpeg_mac;

pub use monitor::{PermissionEvent, PermissionMonitor, POLL_INTERVAL, RESTART_INTERVAL};
pub use screen::{
    copy_packed_rgba, exclusion_ids, fit_longest_edge, select_monitors, AllowedMonitors,
    DisplayInfo, ScreenEngine, ScreenOptions, CAPTURE_TIMEOUT, WEDGE_LIMIT,
};
pub use source::{PermissionSnapshot, PermissionSource, ScriptPermissions};
pub use trigger::{
    Decision, Feed, SessionSignal, TriggerEngine, AWAY_AFTER, FOCUS_DEBOUNCE,
    TRIGGER_QUEUE_CAPACITY,
};

#[cfg(target_os = "macos")]
pub use port_owner::MacPortOwnerProbe;

#[cfg(target_os = "macos")]
pub use sck::MacScreenSource;

#[cfg(target_os = "macos")]
pub use text_mac::MacTextSource;

#[cfg(target_os = "macos")]
pub use trigger_mac::MacTriggerSource;

#[cfg(target_os = "macos")]
pub use governor_mac::{governor_sources, MacCpu, MacPower, MacQos, MacThermal};

#[cfg(target_os = "macos")]
pub use jpeg_mac::{decode_jpeg, DECODE_MAX_EDGE};

#[cfg(target_os = "macos")]
pub use ocr_mac::{deny_outbound_network, MacOcrEngine, OCR_MAX_EDGE};

#[cfg(target_os = "macos")]
pub use mac::{
    accessibility_trusted, open_accessibility_settings, preflight_screen_recording,
    prompt_accessibility, request_screen_recording, MacPermissions, ACCESSIBILITY_SETTINGS_URL,
};
