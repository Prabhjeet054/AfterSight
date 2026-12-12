//! macOS audio backend: microphone capture behind the `aftersight-audio`
//! traits. The supervisor and control-thread logic are portable (tested on
//! every platform); only the Core Audio adapters are macOS-only.
//!
//! # Purpose
//!
//! Hold every macOS microphone call (`AVCaptureDevice` permission, the Core
//! Audio HAL device list and listeners, and AUHAL input streams) so the rest
//! of the workspace stays portable. [`MicSupervisor`] decides which input
//! runs, and when none may.
//!
//! # Invariants
//!
//! - Every unsafe block has a `SAFETY` comment (`undocumented_unsafe_blocks`).
//! - On non-macOS targets only the portable modules compile, and unsafe code
//!   is forbidden.
//! - Every stream open, close, and device query runs on `aftersight-audio-ctl`
//!   and callers wait 2 s at most. A start that times out is never opened
//!   late; one that opens after its caller gave up is closed at once. A stop
//!   always runs.
//! - The AUHAL input callback renders into a buffer allocated at open and
//!   copies into the ring: no allocation, lock, log, or system call of ours.
//! - A stream starts only when audio is enabled, permission is `Authorized`,
//!   and the screen is neither locked nor paused. Lock and pause **stop** the
//!   stream so the microphone is released; they do not just discard samples.
//! - Revoked permission stops the stream: `Faulted(PermissionRevoked)` until
//!   resume. Screen capture is not touched.
//! - A missing device is `Degraded(NoDevice)` for that device only.
//! - The microphone stream restarts for a device change at most once per
//!   10 s; a burst of changes is one restart and the last state wins.
//! - Transitions are logged at info with the device hash only.
//! - Devices are known by a SHA-256 hash of the Core Audio UID (`uid_hash`).
//!
//! # Must never
//!
//! - Show the microphone prompt on its own: [`request_microphone_access`] is
//!   for the consent button only, and no stream opens while permission is
//!   undetermined (opening one would prompt).
//! - Store, log, or return a raw device UID, or log a device name.
//! - Capture while audio is disabled, paused, or the screen is locked.
//! - Write raw audio to disk.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]
#![warn(clippy::pedantic)]

// Used only by the macOS adapters; portable so its tests run everywhere.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[forbid(unsafe_code)]
mod control;
#[forbid(unsafe_code)]
mod supervisor;

// The macOS adapters. Nothing is compiled on other targets, so the Linux CI
// job builds the portable modules only (the aftersight-capture-macos pattern).
#[cfg(target_os = "macos")]
mod mac;

pub use control::ControlStats;
pub use supervisor::{
    MicConfig, MicHealth, MicParts, MicPermission, MicPlatform, MicReason, MicSnapshot,
    MicSupervisor, MicTarget, MicWorker, Wake, RESTART_GUARD_MS,
};

#[cfg(target_os = "macos")]
pub use mac::{
    device_is_running_somewhere, microphone_permission, request_microphone_access, MacMicrophone,
    StreamCounters,
};
