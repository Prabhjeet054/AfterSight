//! Local text embeddings for semantic search over scrubbed text.
//!
//! # Purpose
//!
//! Turn scrubbed frame and transcript text into vectors with a local model
//! verified by `aftersight-models`, for semantic search next to FTS5.
//!
//! The engine is [`GovernedEmbedder`]: an [`InferenceEngine`] (ONNX Runtime
//! and the Hugging Face tokenizer for the bundled model, or a test engine)
//! reached only through governor permits of class `WorkClass::Embed`, a
//! batch at a time. [`reembed`] moves the index to a new model.
//!
//! # Invariants
//!
//! - Input is text that has already been scrubbed. Text that still contains
//!   a private-key block, a seed phrase, or an API key is refused before any
//!   inference, in every build ([`EmbedError::Unscrubbed`]).
//! - The model is local and hash-verified before use ([`VerifiedModelPath`]).
//! - Every inference holds a `WorkClass::Embed` permit and stops at the next
//!   batch boundary when the permit is revoked.
//! - Texts are cut by tokens (the model's maximum), never inside a UTF-8
//!   sequence.
//! - The same input gives bitwise-identical vectors on the same machine:
//!   fixed thread counts, deterministic compute, CPU execution by default.
//! - Vectors are tagged with the model id. A model change re-embeds
//!   everything, and the old vectors are deleted only once new ones exist
//!   for every chunk.
//!
//! # Must never
//!
//! - Call a remote embedding service, or touch the network at all.
//! - Embed unscrubbed text.
//! - Put a vector or an input text in a log, an error, or `Debug` output.
//! - Depend on capture or audio crates.
//!
//! [`VerifiedModelPath`]: aftersight_models::VerifiedModelPath

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

mod chunker;
mod embedder;
mod error;
mod governed;
mod guard;
mod hybrid;
mod indexer;
mod onnx;
mod reembed;
mod spec;

pub use chunker::{
    chunk_frame, chunk_transcripts, frame_header, similarity, windows, Tokens, CHUNK_OVERLAP,
    CHUNK_TOKENS, MAX_WINDOWS, NEAR_DUPLICATE, TURN_GAP_MS,
};
pub use embedder::{cosine, embed_query, word_spans, EmbedKind, Embedder, InferenceEngine};
pub use error::EmbedError;
pub use governed::{EmbedConfig, EmbedStats, GovernedEmbedder};
pub use guard::{check_scrubbed, HIGH_SEVERITY};
pub use hybrid::{HybridSearcher, Reranker, SearchConfig, QUERY_EMBED_BUDGET};
pub use indexer::{DbVectorStore, Indexer, IndexerConfig, RoundReport, MIN_VECTOR_CAP};
pub use onnx::{OnnxConfig, Provider};
pub use reembed::{reembed, reembed_until, ChunkText, ReembedReport, VectorStore};
pub use spec::{default_model_id, ModelSpec, Pooling, MODEL_SPECS};

#[cfg(test)]
mod hybrid_tests;
#[cfg(test)]
mod index_tests;
#[cfg(test)]
mod real_tests;
#[cfg(test)]
mod testing15;
#[cfg(test)]
mod testing16;
#[cfg(test)]
mod testing17;
#[cfg(test)]
mod tests;
