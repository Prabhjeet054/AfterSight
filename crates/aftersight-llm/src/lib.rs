//! Local language model runtime for summaries and question answering over the
//! user's own history.
//!
//! # Purpose
//!
//! Talk to a local chat model (Ollama on loopback, ADR 0027) through the
//! [`LlmProvider`] trait: list models, describe one, stream an answer.
//!
//! # Invariants
//!
//! - Loopback only: the Ollama address is `127.0.0.1`, `[::1]` or literal
//!   `localhost`, pinned once without DNS. No proxy, no redirect.
//! - The model is pinned by digest; a changed digest is refused.
//! - The program on the Ollama port must be Ollama's signed binary
//!   ([`OllamaProcessCheck`]); this raises the bar, it is not a boundary.
//! - The trait has no tool calling: the model cannot act.
//! - Chat holds a governor permit ([`Governed`]) so background ML yields.
//! - Prompts, retrieved context and answers are never logged, at any level.
//! - Depends on `aftersight-db` (read-only types) and `aftersight-embed` only
//!   among the Phase 1 data crates; never on audio or capture.
//! - The `cloud` module exists only with the `cloud-providers` feature (on by
//!   default): Anthropic, OpenAI and OpenAI-compatible chat providers (Phase
//!   2 Prompt 13). Their only input is an approved `OutboundPayload` and
//!   their only way out is the egress broker; they never see the database or
//!   captured text. A `local-only` build (`--no-default-features --features
//!   local-only`) has no cloud provider code; enabling both features is a
//!   compile error.
//! - No `unsafe`: the process lookup behind [`OllamaProcessCheck`] is the
//!   injected `aftersight_core::PortOwnerProbe` ([`PlatformProbe`] over
//!   `aftersight_platform::ProcessIdentity`).
//!
//! # Must never
//!
//! - Send captured data off the device except as an approved outbound
//!   payload through the egress broker, for a cloud provider the user set up.
//! - Fall back from one model or provider to another on its own.
//! - Write to the capture database.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

#[cfg(all(feature = "local-only", feature = "cloud-providers"))]
compile_error!("local-only and cloud-providers are mutually exclusive");

/// Opt-in, redact-first cloud providers (Phase 2, Prompt 13). Absent from
/// `local-only` builds.
#[cfg(feature = "cloud-providers")]
pub mod cloud;

pub mod ask;
mod endpoint;
mod error;
mod governed;
mod http;
mod listener;
mod ollama;
mod provider;
mod types;

#[cfg(feature = "cloud-providers")]
pub use ask::CloudChat;
pub use ask::{
    Answer, AnswerEngine, AnswerEvent, AnswerStream, AskConfig, AskError, AskRequest, AskScopes,
    Citation, CloudUsage, DbHistory, HistorySource, MeetingMatch, Retrieval, SourceRef,
};
pub use endpoint::Endpoint;
pub use error::{LlmError, TimeoutKind};
pub use governed::Governed;
pub use http::reachable;
pub use listener::{
    ListenerCheck, NoProbe, OllamaProcessCheck, PlatformProbe, LINUX_INSTALL_SCRIPT_PATH,
    LINUX_PACKAGE_PATH, LINUX_SERVICE_ACCOUNT, OLLAMA_SIGNING_ID, OLLAMA_TEAM_ID,
};
pub use ollama::{OllamaConfig, OllamaProvider, PinnedModel, Timeouts, DIGEST_CHECK_TTL};
pub use provider::{BoxFuture, LlmProvider, TokenStream};
pub use tokio_util::sync::CancellationToken;
pub use types::{
    Finish, FinishReason, GenerateRequest, Message, ModelInfo, ModelSummary, Role, Token,
    MAX_CONTEXT_TOKENS, MAX_MESSAGES, MAX_OUTPUT_TOKENS, MAX_REQUEST_BYTES, MAX_STOPS,
    MAX_STOP_BYTES,
};
