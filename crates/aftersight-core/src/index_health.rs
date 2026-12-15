//! The semantic index's progress, for `HealthReport` (Phase 1 Prompt 16).
//! Counts and the model id only: no content, no vectors.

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
}
