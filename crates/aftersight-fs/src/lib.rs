//! Secure paths, directory permissions, and atomic writes for data on disk.
//!
//! # Purpose
//!
//! Resolve the application data, config, log, media, and runtime directories, and
//! write files so a crash cannot leave a partial or world-readable result.
//!
//! # Invariants
//!
//! - Data directories are mode `0700` and files are mode `0600`.
//! - Writes land via a same-directory temp file, fsync, rename, and a parent fsync.
//! - The destination is not replaced when it is a symlink.
//!
//! # Must never
//!
//! - Create a group- or world-readable file under the data directory.
//! - Write captured content outside the resolved application paths.

#![forbid(unsafe_code)]
