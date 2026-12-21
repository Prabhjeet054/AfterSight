//! Linux audio backend: `PipeWire` microphone and per-node application audio
//! capture.
//!
//! # Purpose
//!
//! Implements the `aftersight-audio` source traits on Linux. Off Linux the
//! crate compiles to an empty library, so the workspace builds on every OS.
//!
//! Phase 2 scaffold (P2-01): no behaviour yet.
//!
//! # Invariants
//!
//! - Audio is off by default and starts only after consent.
//! - The `PipeWire` process callback is real-time: no allocation, no
//!   blocking lock, no syscall, no logging. It only copies into a lock-free
//!   SPSC ring buffer.
//! - Stream negotiation is wrapped in a timeout.
//! - Each `unsafe` block has a `// SAFETY:` comment and a test.
//!
//! # Must never
//!
//! - Capture audio while audio is off, paused, or the session is locked.
//! - Capture an excluded app's audio.
//! - Persist raw audio outside the encrypted media format, or send it off
//!   the device.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(target_os = "linux"), forbid(unsafe_code))]
