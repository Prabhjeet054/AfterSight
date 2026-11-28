//! Platform-neutral capture pipeline and the traits a backend implements.
//!
//! # Purpose
//!
//! Decide when a frame is worth keeping, move it through scrubbing and storage, and
//! define the traits macOS (and later other systems) implement. Platform calls stay
//! out of this crate.
//!
//! # Invariants
//!
//! - The capture callback never blocks on OCR, the database, disk, or the network.
//! - A full processing queue drops the oldest pending work and counts the drop.
//! - The frame-compare loop does not allocate.
//!
//! # Must never
//!
//! - Call ScreenCaptureKit, the accessibility API, or Vision from this crate.
//! - Resume capture silently after a permission, disk, key, or database failure.

#![forbid(unsafe_code)]
