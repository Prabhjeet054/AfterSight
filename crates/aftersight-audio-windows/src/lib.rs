//! Windows audio backend: WASAPI microphone capture, WASAPI process loopback
//! for system audio, `IMMNotificationClient` device changes, audio-session
//! meeting signals.
//!
//! # Purpose
//!
//! Implements the `aftersight-audio` traits on Windows: [`AudioSource`] for
//! the microphone and for system audio, the supervisors' platforms
//! ([`MicPlatform`], [`SystemPlatform`]) and the meeting signals
//! ([`MeetingPlatform`]). The supervisors themselves are the shared ones in
//! `aftersight_audio::engine`, so the rules are the macOS rules.
//!
//! Layout: [`model`] (plain data and the [`model::AudioOs`] trait),
//! [`rules`] (every decision, pure), [`adapters`] (the traits over an
//! `AudioOs`), all OS-neutral and tested on every platform; `win` holds the
//! Windows calls and builds on Windows only. Design and verified APIs: ADR
//! 0045.
//!
//! [`AudioSource`]: aftersight_audio::AudioSource
//! [`MicPlatform`]: aftersight_audio::engine::mic::MicPlatform
//! [`SystemPlatform`]: aftersight_audio::engine::system::SystemPlatform
//! [`MeetingPlatform`]: aftersight_audio::engine::signals::MeetingPlatform
//!
//! # Invariants
//!
//! - Audio is off by default and starts only after consent.
//! - The capture thread is real-time: after the stream starts it only waits
//!   on its buffer event, copies each WASAPI packet into the lock-free SPSC
//!   ring and counts it. No allocation, lock, log or call of ours besides
//!   the WASAPI buffer calls. It runs under MMCSS ("Audio").
//! - Every stream open, close and device query runs on a control thread with
//!   a 2 s deadline (`aftersight_audio::engine::control`).
//! - Devices are known by the SHA-256 of the endpoint id string; raw ids and
//!   names are never logged.
//! - Device changes (`IMMNotificationClient`: default device changed, added,
//!   removed, state changed) only wake the microphone supervisor, without
//!   blocking; the supervisor restarts the stream at most once per 10 s.
//! - Microphone privacy off ("Let desktop apps access your microphone"):
//!   the activation fails with `E_ACCESSDENIED`, the microphone is
//!   `Faulted(PermissionDenied)` and the user is sent to
//!   `ms-settings:privacy-microphone` ([`rules::MIC_PRIVACY_URI`]).
//! - System audio is process loopback only (Windows 10 build 20348 and
//!   later, [`rules::PROCESS_LOOPBACK_MIN_BUILD`]): `INCLUDE` the meeting
//!   app's tree in `meetings_only`, `EXCLUDE` our own tree in `always`.
//!   While an excluded app plays in a captured tree the loopback is released
//!   and the gate drops system audio (`audio_dropped_excluded_app_active`).
//!   Older builds: system audio `Unavailable`; never endpoint loopback.
//! - Lock, user switch and pause stop the streams and release the devices
//!   (the supervisors' rule), so the taskbar microphone indicator turns off.
//!
//! # Must never
//!
//! - Capture audio while audio is off, paused, or the session is locked.
//! - Capture an excluded app's audio, or fall back to a capture that could.
//! - Persist raw audio outside the encrypted media format, or send it off
//!   the device.
//! - Log a device name, an endpoint id or a window title.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::module_name_repetitions)]
// WASAPI names (IAudioClient, eCommunications) fill the docs.
#![allow(clippy::doc_markdown)]

#[forbid(unsafe_code)]
pub mod adapters;
#[forbid(unsafe_code)]
pub mod model;
#[forbid(unsafe_code)]
pub mod rules;

#[cfg(windows)]
pub mod win;

pub use adapters::{WindowsMeetingPlatform, WindowsMicrophone, WindowsSystemAudio};
pub use model::{AudioOs, MicPrivacy, StreamCounters};
pub use rules::{MIC_PERMISSION_GUIDANCE, MIC_PRIVACY_URI, PROCESS_LOOPBACK_MIN_BUILD};
