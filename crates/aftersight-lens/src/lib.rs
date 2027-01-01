//! Lens (plugin) host: wasmtime components, the `aftersight:lens@0.1.0` WIT
//! interface, capabilities, limits, the encrypted compiled-component cache,
//! and run accounting.
//!
//! # Purpose
//!
//! Runs WebAssembly lenses with no ambient authority. Everything a lens can
//! do is a host function gated by a capability it declared and the user
//! granted. P2-15 is the runtime and WIT; P2-16 adds packages and signing,
//! P2-17 the full capability broker behind [`LensServices`].
//!
//! - [`LensEngine`]: wasmtime 52 with Cranelift, the pooling allocator, fuel
//!   and epoch interruption (10 ms). Its linker holds the lens imports and
//!   `wasi:random/random` only.
//! - [`ComponentCache`]: compiled components, ASM1-encrypted with the lens
//!   key, keyed by wasm SHA-256 + wasmtime version + CPU features.
//! - [`LensRuntime`]: one run per lens at a time, `max_runs_per_hour`, a
//!   governor permit (`WorkClass::Lens`) on the lens pool, a fresh `Store`
//!   per run with a `ResourceLimiter`, and a `lens_runs` row per run; five
//!   consecutive failures quarantine the lens.
//! - The host functions (`host.rs`): every gated call checks the grants
//!   first, answers `not-granted` rather than trapping, and is counted in
//!   `lens_runs.cap_calls` (counts only). Returned records are marked
//!   untrusted and bounded (50 items, 16 KiB per call, 1 MiB per run).
//!   Storage values are sealed with the lens key. Storage sources and
//!   suggestion citations must be ids the lens received (the seen-set).
//! - [`DbLensServices`]: the data side over the capture database, scoped by
//!   [`LensScope`] (local-only and MCP-excluded content, audio on or off,
//!   speaker names only with `read:people`). Egress goes through the outbound
//!   pipeline and the broker as `Purpose::Lens`. `llm:local` goes through
//!   [`LocalLlm`], never a cloud provider. See ADR 0050 "As built (P2-17)".
//!
//! # Invariants
//!
//! - Fuel, memory, table, instance, time and output limits are always on.
//! - A lens has no filesystem, sockets, environment, arguments, process
//!   spawning, or clock finer than one second. A component that imports
//!   anything else fails before it runs. Its only network path is the egress
//!   interface, which delegates to the broker.
//! - Data passed to and returned from a lens is untrusted. Run records and
//!   logs hold fixed codes, never lens text.
//! - Platform-neutral: no `cfg(target_os)` (`scripts/ci/no-cfg-os.sh`).
//! - One `unsafe` call: `Component::deserialize` of an authenticated cache
//!   entry (`cache.rs`, ADR 0050 "As built"). wasmtime's own `unsafe` is
//!   reviewed as a dependency.
//!
//! # Must never
//!
//! - Depend on `aftersight-capture`, `aftersight-audio`, `aftersight-platform`
//!   or any OS backend crate.
//! - Grant egress or `read:audio` to an unsigned (developer) lens.
//! - Grant any `act:*` capability.
//! - Load a cache entry that did not authenticate under the lens key, or
//!   whose source hash differs from the wasm being loaded.

#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![warn(clippy::pedantic)]

mod bindings;
mod cache;
mod capability;
mod data;
mod engine;
mod error;
mod host;
mod limits;
mod manager;
pub mod package;
mod runtime;
mod services;

#[cfg(test)]
mod host_api_tests;
#[cfg(test)]
mod package_tests;
#[cfg(test)]
mod tests;

pub use cache::{wasm_sha256, CacheOutcome, ComponentCache};
pub use capability::{Capability, CapabilityError, GrantedCaps};
pub use data::{DbLensServices, LensScope, LlmScope, LocalLlm};
pub use engine::{LensEngine, ALLOWED_IMPORTS, MAX_COMPONENT_BYTES, WASMTIME_VERSION};
pub use error::LensError;
pub use host::{CallCount, CallTally};
pub use limits::*;
pub use manager::{
    ConsentItem, LensManager, LensPlan, ManagerConfig, PlanKind, RevocationCheck, FIRST_PARTY_NAME,
    RISK_EXFILTRATION, RISK_SANDBOX, RISK_UNSIGNED,
};
pub use package::revocation::{FetchError, RevocationFetcher, RevocationList};
pub use package::sign::PublisherKey;
pub use package::{PackageError, Signer, VerifiedPackage};
pub use runtime::{
    trigger_label, DbRunRecorder, LensRuntime, LoadedLens, RunRecorder, RunReport,
    DEFAULT_PERMIT_WAIT,
};
pub use services::{
    source_code, sources_json, EgressCall, EgressReply, LensCtx, LensServices, LocalAnswer,
    NoServices, PreparedSuggestion,
};

/// The WIT types, as Rust (`aftersight:lens@0.1.0`).
pub mod wit {
    pub use crate::bindings::aftersight::lens::egress::{Header, Method, Response};
    pub use crate::bindings::aftersight::lens::llm::Answer;
    pub use crate::bindings::aftersight::lens::log::Level;
    pub use crate::bindings::aftersight::lens::query::{
        EntityFilters, SearchFilters, TranscriptSegment,
    };
    pub use crate::bindings::aftersight::lens::types::{
        Entity, Episode, Error, Hit, LensEvent, ManualInvocation, Meeting, Schedule, SourceRef,
        SuggestionDraft, TimeRange,
    };
}
