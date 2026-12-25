//! Shared types for Aftersight: errors, identifiers, time, and tracing with redaction.
//!
//! # Purpose
//!
//! Other crates use this one for identifiers, the error taxonomy, the clock, and the
//! redacting tracing layer. It does not know about capture, storage, or the network.
//!
//! # Invariants
//!
//! - Identifiers are opaque newtypes.
//! - Timestamps are UTC milliseconds, and time-dependent logic takes a clock.
//! - Health is progress: a report is healthy only when the state is running, the
//!   database is ok, and ungated work has not been waiting past the stall window.
//!   A live thread is not an input.
//! - `Display` of errors and info-level logs exclude secrets, titles, URLs, and captured text.
//! - `Sensitive` values format as `[REDACTED]` and do not implement `Serialize`.
//! - Release builds compile out `trace!` and `debug!` events.
//!
//! # Must never
//!
//! - Log, format, or embed key material, tokens, or captured content.
//! - Depend on a platform capture backend, the database, or the network.

#![forbid(unsafe_code)]

mod component_health;
mod error;
mod governor_health;
mod health;
mod id;
mod index_health;
mod latency;
mod metrics;
mod model_event;
mod port_owner;
mod redact;
mod sensitive;
mod text;
mod time;
mod tracing_setup;

pub use component_health::{
    AudioDeviceHealth, AudioDeviceKind, AudioHealth, AudioReason, AudioState, LlmHealth, LlmReason,
    LlmState, PlatformHealth, PlatformNotice, HEALTH_VERSION,
};
pub use error::{CoreError, ErrorKind};
pub use governor_health::{
    GovernorHealth, GovernorReason, PowerKind, SttMode, SttModelChoice, ThermalLevel,
};
pub use health::{
    progress_is_stale, HealthObservation, HealthReason, HealthReport, HealthState, Permissions,
    PipelineTotals, PIPELINE_DROP_REASONS, PIPELINE_SKIP_REASONS, STALL_AFTER_MS,
};
pub use id::{
    AppId, AudioChunkId, FrameId, IdParseError, LensId, MeetingId, SegmentId, SessionId, SpeakerId,
    TokenId, TranscriptId, TurnId,
};
pub use index_health::{IndexHealth, IndexReason};
pub use latency::{LatencyHistogram, LATENCY_BOUNDS_MS};
pub use metrics::{AudioDropReason, Metrics, MetricsSnapshot, GATE_SKIP_SLOTS};
pub use model_event::{ModelEvent, ModelPhase, ModelTag, MAX_MODEL_TAG_LEN};
pub use port_owner::{CodeSigner, PortOwnerProbe, ProbeError, ProcessIdentity};
pub use redact::{Redactor, StubRedactor, REDACTED_FIELDS};
pub use sensitive::{Sensitive, REDACTED};
pub use text::{bidi_control, invisible};
pub use time::{format_utc_date, format_utc_timestamp, Clock, SystemClock, TestClock};
pub use tracing_setup::{init_tracing, render_redacted_json_line, TracingConfig};
