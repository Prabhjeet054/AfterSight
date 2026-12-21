//! OS-neutral platform traits and their per-OS implementations.
//!
//! # Purpose
//!
//! One home for the operating-system services every other crate needs but
//! must not name directly: the keystore that holds the master key, owner-only
//! file permissions, the local IPC transport (Unix socket or named pipe),
//! session state (lock, logout, fast user switch), the power source, and the
//! identity of a peer process. Later prompts define the traits here
//! (`KeyStore`, `SecurePerms`, `IpcTransport`, `SessionState`, `PowerSource`,
//! `ProcessIdentity`) and a conformance suite under `tests/` that every OS
//! backend passes.
//!
//! Phase 2 scaffold (P2-01): no traits and no behaviour yet.
//!
//! # Invariants
//!
//! - OS code lives only in the `macos`, `windows` and `linux` modules, each
//!   compiled only on its own OS. The crate root and every other module are
//!   portable and contain no `unsafe`.
//! - `unsafe` is denied at the root and allowed only on those three modules,
//!   which deny `unsafe_op_in_unsafe_fn`; each block carries a `// SAFETY:`
//!   comment and a test.
//! - Every OS call that can hang is wrapped in a timeout.
//! - A locked or missing keystore is reported as "key unavailable", never
//!   replaced by a weaker store.
//!
//! # Must never
//!
//! - Fall back to a plaintext key file, or to any store weaker than the one
//!   the user configured.
//! - Open a network connection.
//! - Read or log captured content.
//! - Depend on any other Aftersight crate above `aftersight-fs`.

#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos;

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows;

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux;
