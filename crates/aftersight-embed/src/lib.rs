//! Local text embeddings for semantic search over scrubbed text.
//!
//! # Purpose
//!
//! Turn scrubbed frame and transcript text into vectors with a local model
//! verified by `aftersight-models`, for semantic search next to FTS5.
//!
//! # Invariants
//!
//! - Input is text that has already been scrubbed.
//! - The model is local and hash-verified before use.
//! - Embedding work is bounded and yields to the governor.
//!
//! # Must never
//!
//! - Call a remote embedding service.
//! - Embed unscrubbed text.
//! - Depend on capture or audio crates.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
