//! Websocket payloads. Reasons are static labels. Captured text is not a field:
//! no variant has a field that could hold a transcript, a title, a speaker
//! name, or an embedding. Audio and meeting events go only to callers that hold
//! `read_audio` (ADR 0026).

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
    /// An audio chunk was stored (encrypted). Ids and times only.
    AudioChunk {
        /// The chunk.
        chunk: i64,
        /// Start, Unix milliseconds.
        start_ts: i64,
        /// Length in milliseconds.
        duration_ms: u64,
    },
    /// A chunk's transcript was stored. A count, never the text.
    AudioTranscribed {
        /// The chunk.
        chunk: i64,
        /// Segments stored.
        segments: u32,
        /// It came from the backlog of pending chunks.
        backfill: bool,
    },
    /// An audio device started, stopped, stalled, or recovered.
    AudioDevice {
        /// `started`, `stopped`, `stalled`, or `recovered`.
        #[schema(max_length = 16)]
        change: &'static str,
    },
    /// The audio ring buffer overwrote unread samples.
    AudioOverrun {
        /// Samples lost since the previous one.
        samples: u64,
    },
    /// Audio recording was muted or unmuted.
    AudioMuted {
        /// Muted now.
        muted: bool,
    },
    /// A meeting changed state. No title or app.
    Meeting {
        /// The meeting.
        meeting: i64,
        /// `started`, `paused`, `resumed`, `ended`, `consented`, or `declined`.
        #[schema(max_length = 16)]
        state: &'static str,
        /// Started or ended by the user, for `started` and `ended`.
        #[serde(skip_serializing_if = "Option::is_none")]
        manual: Option<bool>,
        /// The consent banner is shown, for `started`.
        #[serde(skip_serializing_if = "Option::is_none")]
        notice_required: Option<bool>,
    },
    /// The ML governor's decision or machine state changed (not every
    /// sample). Machine state only, no content.
    Governor {
        /// The new state, as in `GET /v1/health`.
        governor: crate::wire::HealthGovernor,
    },
    /// A cloud request is waiting for the user, or stopped waiting. Read
    /// the preview from `GET /v1/previews/{id}`. The id only, never content.
    Preview {
        /// Preview id.
        id: u64,
        /// `requested` or `resolved`.
        #[schema(max_length = 16)]
        phase: &'static str,
    },
}

impl LiveEvent {
    /// An audio or meeting event: sent only to callers holding `read_audio`.
    #[must_use]
    pub const fn is_audio(&self) -> bool {
        matches!(
            self,
            Self::AudioChunk { .. }
                | Self::AudioTranscribed { .. }
                | Self::AudioDevice { .. }
                | Self::AudioOverrun { .. }
                | Self::AudioMuted { .. }
                | Self::Meeting { .. }
        )
    }
}
