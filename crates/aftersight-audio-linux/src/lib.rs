//! Linux audio backend: a `PipeWire` capture stream for the microphone,
//! per-app system audio from links to individual application streams, and
//! meeting signals from the `PipeWire` graph.
//!
//! # Purpose
//!
//! Implements the `aftersight-audio` traits on Linux: [`AudioSource`] for
//! the microphone and for system audio, the supervisors' platforms
//! ([`MicPlatform`], [`SystemPlatform`]) and the meeting signals
//! ([`MeetingPlatform`]). The supervisors are the shared ones in
//! `aftersight_audio::engine`, so the rules are the macOS and Windows rules.
//!
//! Layout: [`model`] (plain data and the [`model::AudioOs`] trait),
//! [`rules`] (every decision, pure), [`mix`] (the real-time downmix),
//! [`adapters`] (the traits over an `AudioOs`), all OS-neutral and tested on
//! every platform; `sys` holds the `PipeWire` calls and builds on Linux
//! only. Design and verified APIs: ADR 0045, "As built (P2-10)".
//!
//! `PipeWire` is the supported path (with `pipewire-pulse` for `PulseAudio`
//! apps). A `PulseAudio`-only system has no per-app graph: audio is
//! unavailable there, with guidance ([`rules::server_guidance`]).
//!
//! [`AudioSource`]: aftersight_audio::AudioSource
//! [`MicPlatform`]: aftersight_audio::engine::mic::MicPlatform
//! [`SystemPlatform`]: aftersight_audio::engine::system::SystemPlatform
//! [`MeetingPlatform`]: aftersight_audio::engine::signals::MeetingPlatform
//!
//! # Invariants
//!
//! - Audio is off by default and starts only after consent.
//! - The `PipeWire` process callbacks run on the data thread
//!   (`PW_STREAM_FLAG_RT_PROCESS`): they only dequeue the buffer, copy (or
//!   downmix, [`mix`]) into the lock-free SPSC ring and count with relaxed
//!   atomics. No allocation, lock, log or call of ours that can block.
//! - Every stream open, close and graph query runs on a control thread with
//!   a 2 s deadline (`aftersight_audio::engine::control`); the `PipeWire`
//!   objects live on one thread (`aftersight-pipewire`) and every request
//!   to it carries a deadline.
//! - Sources are known by the SHA-256 of `node.name` plus `device.serial`;
//!   raw names, descriptions and app ids are never logged.
//! - A change of the default source (`default.audio.source` in the
//!   `default` metadata) or of the sources only wakes the microphone
//!   supervisor, without blocking; it restarts the stream at most once per
//!   10 s.
//! - System audio never captures a sink monitor (which mixes every app).
//!   It links app playback streams (`Stream/Output/Audio`) to our own
//!   capture node: only the meeting app's in `meetings_only`; every one but
//!   ours and excluded apps' in `always`. New and removed streams are
//!   linked and unlinked from registry events, without a restart.
//! - Lock, user switch and pause destroy the streams (the supervisors'
//!   rule): the nodes leave the graph and the desktop's microphone
//!   indicator turns off.
//! - Each `unsafe` block has a `// SAFETY:` comment and a test.
//!
//! # Must never
//!
//! - Capture audio while audio is off, paused, or the session is locked.
//! - Capture an excluded app's audio, or fall back to a capture that could
//!   (a sink monitor, `PulseAudio` loopback).
//! - Persist raw audio outside the encrypted media format, or send it off
//!   the device.
//! - Log a device name, a node name, an app id or a window title.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "linux"), forbid(unsafe_code))]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::module_name_repetitions)]
// PipeWire names (PipeWire, PulseAudio, node properties) fill the docs.
#![allow(clippy::doc_markdown)]

#[forbid(unsafe_code)]
pub mod adapters;
#[forbid(unsafe_code)]
pub mod mix;
#[forbid(unsafe_code)]
pub mod model;
#[forbid(unsafe_code)]
pub mod rules;

#[cfg(target_os = "linux")]
pub mod sys;

pub use adapters::{LinuxMeetingPlatform, LinuxMicrophone, LinuxSystemAudio};
pub use model::{AudioOs, LinkPolicy, Server, StreamCounters};
pub use rules::{server_guidance, FLATPAK_GUIDANCE};
