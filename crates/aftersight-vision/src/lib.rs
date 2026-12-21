//! Local image embedding engine (CLIP/SigLIP-style) and the background image
//! indexer for visual search.
//!
//! # Purpose
//!
//! Turns already-redacted stored screenshots into image vectors, and text
//! queries into the same space, so the user can find "the slide with the
//! architecture diagram". Later prompts add the engine and the indexer.
//!
//! Phase 2 scaffold (P2-01): no behaviour yet.
//!
//! # Invariants
//!
//! - Only stored images whose redacted regions are already solid-filled are
//!   embedded.
//! - Models are loaded only after the signed manifest and SHA-256 checks.
//! - Indexing runs in the background under the governor; capture always
//!   wins.
//! - Platform-neutral: no `cfg(target_os)` (`scripts/ci/no-cfg-os.sh`).
//! - No `unsafe`.
//!
//! # Must never
//!
//! - Embed a live, unredacted frame.
//! - Persist vectors outside `SQLCipher`, or return them to any API, MCP,
//!   export or log.
//! - Touch the network.

#![forbid(unsafe_code)]
