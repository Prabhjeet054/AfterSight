//! macOS audio backend: microphone and system-audio capture behind the
//! `aftersight-audio` traits. The supervisor and control-thread logic are portable (tested on
//! every platform); only the Core Audio adapters are macOS-only.
//!
//! # Purpose
//!
//! Hold every macOS microphone call (`AVCaptureDevice` permission, the Core
//! Audio HAL device list and listeners, and AUHAL input streams) so the rest
//! of the workspace stays portable, and every system-audio call (Core Audio
//! process taps, macOS 14.2+). [`MicSupervisor`] decides which input runs,
//! and when none may; [`SystemSupervisor`] does the same for the tap.
//!
//! # Invariants
//!
//! - The supervisors, control thread and meeting-signal rules are OS-neutral
//!   and live in `aftersight_audio::engine`; this crate adds the Core Audio
//!   side and re-exports them.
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
//! - System audio: every tap is unmuted and private, and excludes our own
//!   processes and every excluded bundle id (with its helpers). A change that
//!   captures less applies at once; other changes restart the tap at most
//!   once per 10 s. Lock and pause destroy the tap. Its calls run on
//!   `aftersight-tap-ctl` with the same deadlines as the microphone.
//! - The tap functions are resolved with `dlsym`, never linked, so binaries
//!   launch on macOS 14.0; below 14.2 system audio is `Unavailable` and the
//!   microphone is unaffected.
//! - Microphone and system audio are separate pipeline devices, never mixed.
//! - Meeting signals (Prompt 11) read Core Audio through the control
//!   threads, and apps and window titles on the meeting poller thread. A
//!   window title is kept only when it can matter for detection, and is
//!   never logged.
//!
//! # Must never
//!
//! - Show the microphone prompt on its own: [`request_microphone_access`] is
//!   for the consent button only, and no stream opens while permission is
//!   undetermined (opening one would prompt).
//! - Store, log, or return a raw device UID, or log a device name.
//! - Capture while audio is disabled, paused, or the screen is locked.
//! - Change what the user hears (no muting tap), or install a virtual audio
//!   driver.
//! - Write raw audio to disk.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]
#![warn(clippy::pedantic)]

// The macOS adapters. Nothing is compiled on other targets, so the Linux CI
// job builds the portable modules only (the aftersight-capture-macos pattern).
#[cfg(target_os = "macos")]
mod mac;

// The OS-neutral rules live in `aftersight_audio::engine` (shared with the
// Windows backend); re-exported here so callers keep their paths.
pub use aftersight_audio::engine::control::ControlStats;
pub use aftersight_audio::engine::mic::{
    MicConfig, MicHealth, MicParts, MicPermission, MicPlatform, MicReason, MicSnapshot,
    MicSupervisor, MicTarget, MicWorker, Wake, RESTART_GUARD_MS,
};
pub use aftersight_audio::engine::signals::{
    mic_users, AppUse, AudioUse, BrowserUrls, MeetingPlatform, PlatformSignals, BROWSER_URL_TTL,
};
/// Kept for callers of the macOS name: the shared list also holds the
/// Windows image names.
pub use aftersight_audio::engine::system::OWN_APP_IDS as OWN_BUNDLE_IDS;
pub use aftersight_audio::engine::system::{
    bundle_matches, plan, system_audio_device, AudioProcess, OutputDevice, SplitSource,
    SystemConfig, SystemHealth, SystemParts, SystemPlatform, SystemReason, SystemScope,
    SystemSnapshot, SystemSupervisor, SystemWorker, TapPlan, Unavailable, DENIAL_AFTER_MS,
    OWN_APP_IDS, PERMISSION_GUIDANCE, SYSTEM_RESTART_GUARD_MS,
};
pub use system_os::{availability, SYSTEM_AUDIO_MIN_MACOS};

#[forbid(unsafe_code)]
mod system_os;

#[cfg(target_os = "macos")]
pub use mac::{
    audio_object_counts, device_is_running_somewhere, microphone_permission,
    request_microphone_access, system_audio_availability, MacMeetingPlatform, MacMicrophone,
    MacSystemAudio, StreamCounters, TapCounters,
};
