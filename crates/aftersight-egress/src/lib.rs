//! The single outbound network path of the daemon.
//!
//! # Purpose
//!
//! Every byte that leaves the device goes through this crate: model
//! downloads, the update check, cloud providers and lens requests. Later
//! prompts add the broker (per-purpose host allowlist, TLS policy, timeouts,
//! size limits), Offline mode, the kill switch and the egress ledger.
//!
//! Phase 2 scaffold (P2-01): no behaviour yet.
//!
//! # Invariants
//!
//! - It is the only workspace crate allowed to depend on an HTTP client or to
//!   open an outbound socket (`scripts/ci/single-egress.sh`).
//! - Offline mode is on by default: with it on, nothing but a user-started
//!   model download or update check may leave the device.
//! - Every request, allowed or refused, is written to the egress ledger. The
//!   ledger records what left, when, where, how big and which data classes,
//!   never the content.
//! - Proxies come only from explicit settings, never from environment
//!   variables.
//! - No `unsafe`.
//!
//! # Must never
//!
//! - Send a request whose body was not built by the outbound pipeline or is
//!   not a no-user-content body (model download, update check).
//! - Reach a loopback, private or link-local address.
//! - Read `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY`.
//! - Log or store a payload.

#![forbid(unsafe_code)]
