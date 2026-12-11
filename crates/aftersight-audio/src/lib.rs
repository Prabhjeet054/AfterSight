//! Platform-neutral audio pipeline and the traits an audio backend implements.
//!
//! # Purpose
//!
//! Turn audio buffers from a platform backend into scrubbed transcript
//! segments: voice-activity detection, segmentation, and local transcription.
//! Platform capture stays in `aftersight-audio-macos`.
//!
//! # Invariants
//!
//! - Audio capture is off by default and starts only after explicit consent.
//! - Transcripts pass through `aftersight-scrub` before anything is stored.
//! - Raw audio is not persisted; only scrubbed transcript text is.
//! - Unsafe code is confined to the `ffi` module. Every other module carries
//!   `#[forbid(unsafe_code)]`, and the crate root denies unsafe code.
//!
//! # Must never
//!
//! - Record while capture is paused, the screen is locked, or audio is disabled.
//! - Send audio or transcripts off the device.
//! - Store raw audio samples.

// Unsafe code is allowed only in `ffi`; every other module forbids it.
#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![warn(clippy::pedantic)]

#[allow(unsafe_code)]
mod ffi;

#[forbid(unsafe_code)]
mod segment;
