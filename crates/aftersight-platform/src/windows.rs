//! The Windows implementations of the platform traits.
//!
//! The only module of this crate, with its siblings for the other operating
//! systems, where `unsafe` is allowed. Each block has a `// SAFETY:` comment
//! and a test. Empty in the Phase 2 scaffold (P2-01).

#![deny(unsafe_op_in_unsafe_fn)]
