//! Websocket payloads. Reasons are static labels. Captured text is not a field.

use serde::Serialize;

/// A pipeline or health event safe to send on `/v1/events`.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LiveEvent {
    /// A frame was stored. The payload is an id and a time.
    Persisted {
        /// Monitor id.
        monitor_id: i64,
        /// Capture time, Unix milliseconds.
        ts: i64,
    },
    /// A frame was not stored.
    Skipped {
        /// Static reason.
        #[schema(max_length = 64)]
        reason: &'static str,
    },
    /// A stage missed its deadline.
    Timeout {
        /// Static stage name.
        #[schema(max_length = 64)]
        stage: &'static str,
    },
    /// A queue or the writer dropped a frame.
    Dropped {
        /// Static reason.
        #[schema(max_length = 64)]
        reason: &'static str,
    },
    /// Capture stopped until an explicit recovery.
    Fault {
        /// Static reason.
        #[schema(max_length = 64)]
        reason: &'static str,
    },
    /// Supervisor state. Reasons are the health enum names.
    State {
        /// `stopped`, `starting`, `running`, `paused`, `degraded`, or `faulted`.
        #[schema(value_type = crate::wire::HealthStateName)]
        state: &'static str,
        /// The supervisor's healthy bit.
        healthy: bool,
        /// Static reason labels.
        #[schema(value_type = Vec<crate::wire::HealthReasonName>)]
        reasons: Vec<&'static str>,
    },
    /// A model install made progress. No URL, path, or content.
    Model {
        /// Model id from the signed manifest.
        #[schema(max_length = 64, pattern = "^[a-z0-9][a-z0-9.-]{0,63}$")]
        model: String,
        /// `started`, `downloading`, `verifying`, `installed`, `cancelled`, or `failed`.
        #[schema(max_length = 16)]
        phase: &'static str,
        /// Bytes on disk so far.
        done_bytes: u64,
        /// Total bytes the model needs.
        total_bytes: u64,
    },
}
