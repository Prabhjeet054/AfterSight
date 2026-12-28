//! The single outbound network path of the daemon.
//!
//! # Purpose
//!
//! Every byte that leaves the device goes through [`EgressBroker`]: model
//! downloads, the update check, cloud providers and lens requests. The broker
//! owns the per-purpose host allowlist, Offline mode, the TLS and proxy
//! policy, timeouts and size limits, rate limits and the hourly ceiling, the
//! kill switch, and the egress ledger. See `docs/adr/0046-single-egress-broker.md`.
//!
//! # Invariants
//!
//! - It is the only workspace crate allowed to depend on an HTTP client or to
//!   open an outbound socket (`scripts/ci/single-egress.sh`).
//! - Offline mode is on by default: with it on, nothing but a user-started
//!   model download or update check may leave the device.
//! - Every request, allowed or refused, is written to the egress ledger, one
//!   record per hop. The ledger records what left, when, where, how big and
//!   which data classes, and the SHA-256 of the bytes; never the content. A
//!   ledger failure stops all network activity.
//! - A request body is an [`OutboundBody`], which only this crate can fill:
//!   the model and update shims (no user content) and
//!   [`EgressBroker::send_payload`], which takes an
//!   `aftersight_scrub::outbound::OutboundPayload` (only the outbound
//!   pipeline builds one) and turns it into a body only after the preview or
//!   a standing grant approved it. An [`ApprovalToken`] is single-use and
//!   bound to the body's SHA-256.
//! - Cloud requests count against `cloud.monthly_budget_usd`; a budget of 0
//!   refuses them all (ADR 0047).
//! - Hosts are names on an allowlist; every answer is resolved and checked,
//!   and loopback, private and link-local addresses are refused for every
//!   purpose, redirect hops included.
//! - Proxies come only from `settings.egress.proxy`, never from environment
//!   variables.
//! - No `unsafe`.
//!
//! # Must never
//!
//! - Send a request whose body was not built by the outbound pipeline or is
//!   not a no-user-content body (model download, update check).
//! - Reach a loopback, private or link-local address.
//! - Read `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY`.
//! - Log or store a payload, a URL path or a header value.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

#[cfg(all(not(debug_assertions), feature = "test-network"))]
compile_error!("a release build cannot include the egress test network");

mod approval;
mod body;
mod broker;
mod budget;
mod error;
mod grant;
mod ledger;
mod limits;
mod policy;
mod preview;
mod purpose;
mod resolve;
mod shims;
#[cfg(feature = "test-network")]
pub mod testing;
mod transport;

pub use approval::{ApprovalKind, ApprovalToken, Initiator};
pub use body::{DataClasses, OutboundBody};
#[cfg(any(test, feature = "test-network"))]
pub use broker::TestNetwork;
pub use broker::{
    AdminAction, AdminAudit, CloudAudioRequest, CloudKind, CloudRequest, EgressBroker,
    EgressConfig, EgressRequest, EgressStatus, MemoryAudit, Response, DEFAULT_MAX_BYTES_PER_HOUR,
};
pub use budget::{month_of, MemorySpend, SpendStore, MICRO_USD_PER_USD};
pub use error::EgressError;
pub use grant::{GrantStore, GrantUse, MemoryGrant, MemoryGrants, MAX_GRANT_MS};
pub use ledger::{LedgerError, LedgerRecord, LedgerSink, MemoryLedger, Outcome};
pub use policy::{
    is_public, model_redirect_allowed, model_url_allowed, update_redirect_allowed,
    update_url_allowed, Endpoint, MAX_HOST_LEN, MODEL_HOSTS, MODEL_REDIRECT_HOSTS,
    MODEL_REDIRECT_HOST_SUFFIXES, UPDATE_HOSTS, UPDATE_REDIRECT_HOSTS,
};
pub use preview::{PreviewEvent, PreviewItem, PreviewRequest, MAX_PENDING_PREVIEWS, PREVIEW_TTL};
pub use purpose::{Limits, Purpose, PurposeClass, CONNECT_TIMEOUT, MAX_REDIRECTS};
pub use resolve::{BoxFuture, Resolver, SystemResolver};
pub use transport::{ProxyConfig, ProxyCredentials};

pub use bytes::Bytes;
pub use http::{header, HeaderMap, Method, StatusCode};
pub use url::Url;

#[cfg(test)]
mod audio_e2e;
#[cfg(test)]
mod e2e;
#[cfg(test)]
mod payload_e2e;
