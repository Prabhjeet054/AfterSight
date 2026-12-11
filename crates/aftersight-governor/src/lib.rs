//! Resource governor for background work: CPU, memory, battery, and thermal
//! budgets that decide when OCR, transcription, embedding, and model work may run.
//!
//! # Purpose
//!
//! Give every background job one admission check so Phase 1 work stays inside
//! the Phase 0 performance budget and backs off on battery or heat.
//!
//! # Invariants
//!
//! - Decisions are pure functions of sampled state, testable without a machine.
//! - Capture of screen frames is never delayed by deferred background work.
//!
//! # Must never
//!
//! - Start work itself; it only grants or defers.
//! - Read captured content.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
