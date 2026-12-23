//! Secure paths, directory permissions, and atomic writes.
//!
//! # Purpose
//!
//! Resolve the data, config, log, media, and runtime directories, and write files
//! so a crash cannot leave a partial or world-readable result.
//!
//! # Invariants
//!
//! - Directories this crate creates are mode `0700`. Files it writes are mode `0600`.
//!   On Windows both carry a protected access list for the user and SYSTEM.
//! - A destination that is a symlink is refused. Writes use a same-directory temporary
//!   file, an `fsync`, a rename, and an `fsync` of the parent directory.
//!   [`AtomicWriter`] streams that sequence so a caller can commit without holding
//!   the whole file.
//! - The runtime directory is `<data_dir>/run`. The socket does not live in `/tmp`.
//! - `config_dir` is the data directory. Settings name excluded apps and must stay
//!   in the same tree as the database.
//!
//! # iCloud and backups
//!
//! iCloud Drive syncs `~/Documents` and `~/Desktop` by default. [`AppPaths`] refuses
//! a data directory inside either of those folders, including a path that only lands
//! there after `..` is resolved or after a symlink is followed. On macOS, `data_dir`
//! and `media_dir` receive the Time Machine exclusion attribute
//! [`TIME_MACHINE_EXCLUDE_XATTR`]. A full-disk backup can still copy the files;
//! later crates encrypt them.
//!
//! # Must never
//!
//! - Create a group- or world-readable file for captured data.
//! - Follow a symlink when replacing a destination.
//! - Put the data directory where iCloud Drive will sync it.

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

// Unsafe code is allowed only in `win_util.rs` (Win32 security descriptors,
// free space, drive type): aftersight-platform depends on this crate, so it
// cannot call the platform layer. Every other module forbids it.
#[forbid(unsafe_code)]
mod atomic;
#[forbid(unsafe_code)]
mod dir;
#[forbid(unsafe_code)]
mod disk;
#[forbid(unsafe_code)]
mod open;
#[cfg(unix)]
#[forbid(unsafe_code)]
#[path = "unix_util.rs"]
mod os;
#[cfg(windows)]
#[allow(unsafe_code)]
#[path = "win_util.rs"]
mod os;
#[forbid(unsafe_code)]
mod paths;

pub use atomic::{atomic_write, cleanup_stale_tmp, AtomicWriter};
pub use dir::{ensure_private_dir, is_owner_only};
pub use disk::{allocated_bytes, disk_free_bytes};
pub use open::secure_open_read;
#[cfg(target_os = "linux")]
pub use paths::network_mount;
pub use paths::{exclude_from_time_machine, AppPaths, API_SOCKET_NAME, TIME_MACHINE_EXCLUDE_XATTR};

#[cfg(all(test, unix))]
#[forbid(unsafe_code)]
mod tests;
#[cfg(all(test, windows))]
#[forbid(unsafe_code)]
mod win_tests;
