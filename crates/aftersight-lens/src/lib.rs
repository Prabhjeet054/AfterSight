//! Lens (plugin) host: wasmtime components with WASI Preview 2, the WIT
//! interface, manifests, signing, the capability broker and per-lens
//! storage.
//!
//! # Purpose
//!
//! Runs signed WebAssembly lenses with no ambient authority. Everything a
//! lens can do is a host function gated by a capability it declared and the
//! user granted. Later prompts add the runtime, packages and host API.
//!
//! Phase 2 scaffold (P2-01): no behaviour yet.
//!
//! # Invariants
//!
//! - Fuel, memory, time and output limits are always on.
//! - A lens has no filesystem, sockets, environment, process spawning, or
//!   clock finer than one second. Its only network path is the egress broker.
//! - Data passed to and returned from a lens is untrusted.
//! - Platform-neutral: no `cfg(target_os)` (`scripts/ci/no-cfg-os.sh`).
//! - No `unsafe` of our own; wasmtime's is reviewed as a dependency.
//!
//! # Must never
//!
//! - Depend on `aftersight-capture`, `aftersight-audio`, `aftersight-platform`
//!   or any OS backend crate.
//! - Grant egress or `read_audio` to an unsigned (developer) lens.
//! - Grant any `act:*` capability.

#![forbid(unsafe_code)]
