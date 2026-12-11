//! Local model files: the manifest of allowed models, their pinned SHA-256
//! hashes, and where verified copies live on disk.
//!
//! # Purpose
//!
//! Give every Phase 1 model consumer (audio transcription, embeddings, the
//! local LLM) one place that says which model files exist, which exact bytes
//! are allowed, and whether a file on disk matches. Nothing here runs a model.
//!
//! # Invariants
//!
//! - A model is usable only if its file hash matches the pinned manifest entry.
//! - Model files live under the data folder created by `aftersight-fs`, mode
//!   `0700`, and are never written through a symlink.
//! - Verification is offline: it compares bytes on disk with a committed hash.
//!
//! # Must never
//!
//! - Download a model, or reach the network for any reason.
//! - Load a model whose hash is unknown or does not match.
//! - Read captured frames, audio, or text.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
