//! Websocket payloads. Reasons are static labels. Captured text is not a field.

use serde::Serialize;

/// A pipeline or health event safe to send on `/v1/events`.
#[derive(Clone, Debug, Serialize)]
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
        reason: &'static str,
    },
    /// A stage missed its deadline.
    Timeout {
        /// Static stage name.
        stage: &'static str,
    },
    /// A queue or the writer dropped a frame.
    Dropped {
        /// Static reason.
        reason: &'static str,
    },
    /// Capture stopped until an explicit recovery.
    Fault {
        /// Static reason.
        reason: &'static str,
    },
    /// Supervisor state. Reasons are the health enum names.
    State {
        /// `stopped`, `starting`, `running`, `paused`, `degraded`, or `faulted`.
        state: &'static str,
        /// The supervisor's healthy bit.
        healthy: bool,
        /// Static reason labels.
        reasons: Vec<&'static str>,
    },
}
