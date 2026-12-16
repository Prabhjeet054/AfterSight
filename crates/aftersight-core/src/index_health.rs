//! The semantic index's progress, for `HealthReport` (Phase 1 Prompt 16).
//! Counts and the model id only: no content, no vectors.

/// Why the semantic indexer is not running.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexReason {
    /// `search.semantic_enabled` is off.
    Disabled,
    /// The governor did not start.
    NoGovernor,
    /// The model manifest does not verify, so no model may load (S14).
    ManifestUnverified,
    /// The embedding model is not installed.
    ModelMissing,
    /// The installed model's files do not match the manifest's hashes.
    ModelCorrupt,
    /// The model verified but could not be loaded.
    LoadFailed,
}

impl IndexReason {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NoGovernor => "no_governor",
            Self::ManifestUnverified => "manifest_unverified",
            Self::ModelMissing => "model_missing",
            Self::ModelCorrupt => "model_corrupt",
            Self::LoadFailed => "load_failed",
        }
    }
}

/// How far the semantic index is.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IndexHealth {
    /// Chunks with a vector search uses.
    pub indexed: u64,
    /// Chunks.
    pub total: u64,
    /// Chunks waiting for a vector.
    pub pending: u64,
    /// Chunks whose vector the cap dropped (their text stays keyword-searchable).
    pub capped: u64,
    /// Chunks the embedder refused (an unredacted secret).
    pub refused: u64,
    /// Frames and transcripts not chunked yet.
    pub sources_waiting: u64,
    /// The vector cap.
    pub max_vectors: u64,
    /// The model of the vectors search uses.
    pub model: Option<String>,
    /// A model being built beside it, and how many chunks it has done.
    pub next_model: Option<String>,
    /// Chunks with a vector from `next_model`.
    pub next_indexed: u64,
    /// Whether the indexer runs (semantic search on and the model installed).
    pub running: bool,
    /// Age of the oldest chunk waiting for a vector, milliseconds.
    pub lag_ms: Option<i64>,
    /// The indexer is paused: free disk is below 5 GB.
    pub paused: bool,
    /// `lag_ms` is above the threshold: degraded, never healthy.
    pub lagging: bool,
    /// Why the indexer does not run, when it does not.
    pub reason: Option<IndexReason>,
}
