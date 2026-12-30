//! Resource governor for heavy ML: decides when speech-to-text,
//! diarization, embeddings, backfill and lenses may run, so capture and the battery
//! always come first.
//!
//! # Purpose
//!
//! Own the ML thread pools (STT, diarization, embeddings, lenses: one thread each,
//! with a macOS `QoS` class) and hand out revocable [`Permit`]s. Inputs (power
//! source and charge, Low Power Mode, thermal state, this process's CPU, and
//! screen capture latency from [`aftersight_core::Metrics`]) are read on the
//! governor's own thread, never on a capture path.
//!
//! # Policy
//!
//! - On battery below `governor.pause_ml_on_battery_below` (resume at 5
//!   points above), and in Low Power Mode: embeddings and backfill pause;
//!   STT runs only in an active meeting.
//! - Thermal serious or critical (with `governor.thermal_backoff`):
//!   embeddings and backfill pause and STT uses the smallest installed
//!   model, until the state has been fair or better for 60 s.
//! - Screen capture p95 (10 s window, read every second) over 2.5 s sheds
//!   background ML (level 1) at once; a breach that lasts 10 s more sheds STT
//!   outside meetings (2), then all STT and diarization (3). Each 10 s at or
//!   under 80% of the budget lowers the level by one. Shed audio is never
//!   lost: its chunks wait as `transcribe_pending`.
//! - This process above `(max_ml_cores + 1) * 100`% CPU sheds background ML.
//! - At most `governor.max_ml_cores` cores are held by permits at once, and
//!   a waiting higher-priority class (LLM, STT, diarization, backfill,
//!   embeddings, lenses) goes first. Lenses run only when embeddings may. Work checks [`Permit::should_yield`] between
//!   batches.
//!
//! # Invariants
//!
//! - Decisions are pure functions of sampled inputs ([`Policy::decide`]).
//! - The state ([`aftersight_core::GovernorHealth`]) holds machine readings
//!   and decisions only.
//! - No `unsafe`: power and thermal come from `aftersight-platform`, CPU and
//!   `QoS` readers from the `-macos` crates; the daemon injects them.
//!
//! # Must never
//!
//! - Block or slow screen or audio capture.
//! - Run inference itself, or read captured content.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

mod governor;
mod inputs;
mod permit;
mod policy;
mod pool;

#[cfg(test)]
mod tests;

pub use aftersight_core::{
    GovernorHealth as GovernorState, GovernorReason, PowerKind, SttMode, SttModelChoice,
    ThermalLevel,
};
pub use governor::{Governor, GovernorSources, Poller};
pub use inputs::{
    thermal_level, CpuSource, FixedInputs, PowerSnapshot, PowerSource, QosClass, ThermalState,
    ThreadQos,
};
pub use permit::{Cost, Permit, WorkClass};
pub use policy::{Decision, GovernorConfig, Inputs, Policy, MAX_SHED_LEVEL};
pub use pool::{JobHandle, MlPool};

/// Governor failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GovernorError {
    /// A pool or poller thread could not be started, or has stopped.
    #[error("the ML pool is not running")]
    PoolStopped,
}
