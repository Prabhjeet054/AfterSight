//! `aftersightd`, the supervisor that wires capture, storage, and the local API.
//!
//! # Purpose
//!
//! Start the pipeline, watch its progress, and stop it when a safety check fails.
//! Health is the time of the last frame that was persisted, not a live thread.
//!
//! # Invariants
//!
//! - Permission loss, a full disk, a missing key, or a database fault stops capture.
//! - Capture stays stopped until recovery is explicit.
//! - Captured data stays on this device.
//!
//! # Must never
//!
//! - Resume a failed pipeline on its own.
//! - Send frames, captured text, or keys to another machine.
//! - Weaken encryption, scrubbing, or authentication in order to keep running.

#![forbid(unsafe_code)]

#[cfg(all(not(debug_assertions), feature = "test-keystore"))]
compile_error!("the release daemon cannot be built with the in-memory test keystore");

fn main() {
    // Links the key hierarchy into this binary. The service name is not secret.
    let _service = aftersight_crypto::MASTER_KEY_SERVICE;
}
