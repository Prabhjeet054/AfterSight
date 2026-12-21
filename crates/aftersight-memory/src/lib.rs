//! Structured memory: entities, mentions, episodes and the suggestion engine.
//!
//! # Purpose
//!
//! Builds derived, rebuildable structure on top of stored captures: the
//! people, organizations, projects, repositories, tickets, documents and
//! sites the user sees; where each is mentioned; coherent stretches of work
//! (episodes); and in-app suggestions. Episode summaries come through a
//! `Summarizer` trait defined here and implemented in `aftersight-llm`; the
//! daemon wires the two.
//!
//! Phase 2 scaffold (P2-01): no behaviour yet.
//!
//! # Invariants
//!
//! - Everything here is derived from source data, rebuildable, and deleted
//!   when its sources are forgotten or expire.
//! - Extraction is local only and runs in the background under the governor.
//! - Platform-neutral: no `cfg(target_os)` (`scripts/ci/no-cfg-os.sh`).
//! - No `unsafe`.
//!
//! # Must never
//!
//! - Depend on `aftersight-llm` (summaries go through `Summarizer`).
//! - Enrich an entity from the web or any external source.
//! - Let a suggestion act; suggestions are shown in-app only.
//! - Log entity names or other content.

#![forbid(unsafe_code)]
