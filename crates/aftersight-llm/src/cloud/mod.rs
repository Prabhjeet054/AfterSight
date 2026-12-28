//! Opt-in, redact-first cloud chat providers (Phase 2 Prompt 13, ADR 0047).
//!
//! # What a provider is
//!
//! A [`CloudLlm`] turns an approved [`OutboundPayload`] into one provider
//! request and reads its streamed answer. It has no access to the capture
//! database, the read pool, or captured text: its only input is the payload
//! the outbound pipeline built (Prompt 12), and its only way out is the
//! egress broker (Prompt 11), through [`CloudTransport`]. The source test in
//! `tests.rs` keeps the provider files free of database names.
//!
//! - [`AnthropicProvider`]: the Messages API, streamed.
//! - [`OpenAiProvider`]: the Responses API, streamed, with `store: false`.
//! - [`OpenAiCompatProvider`]: Chat Completions at a user-supplied `https`
//!   base URL (Azure OpenAI v1, self-hosted gateways).
//!
//! Every request has the versioned system prompt plus [`CLOUD_ADDENDUM`],
//! one user message, a model the user chose, an output limit, and
//! `stream: true`. Nothing else: no tools, functions, web search, files,
//! code execution, MCP servers, or stored conversations. The serialized-
//! request test refuses any such field.
//!
//! # Keys
//!
//! The API key is passed in as a [`CloudKey`] (zeroized on drop, never
//! printed). This crate does not read or store keys: the daemon reads them
//! from the secrets store.
//!
//! # Must never
//!
//! - Log a prompt, context, answer, key, URL path or header value.
//! - Fall back to another provider. Errors are returned as they are.

mod anthropic;
mod compat;
mod openai;
mod render;
mod sse;
mod transport;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use aftersight_egress::{CloudRequest, HeaderMap, Url};
use aftersight_scrub::outbound::{OutboundPayload, PayloadFormat};
use zeroize::Zeroizing;

pub use anthropic::{AnthropicProvider, ANTHROPIC_API_BASE, ANTHROPIC_VERSION};
pub use compat::{CompatAuth, OpenAiCompatProvider};
pub use openai::{OpenAiProvider, OPENAI_API_BASE};
pub use render::{block_id, user_text};
pub use sse::{SseDecoder, SseEvent, MAX_EVENT_BYTES};
pub(crate) use transport::read_all;
pub use transport::{CloudBody, CloudReply, CloudTransport};

use crate::ask::SYSTEM_PROMPT;
use crate::types::FinishReason;

/// Appended to the system prompt for a cloud request.
pub const CLOUD_ADDENDUM: &str = include_str!("../../prompts/ask_cloud_addendum_v1.txt");
/// Recorded with every cloud answer.
pub const CLOUD_PROMPT_VERSION: &str = "ask-v1+cloud-v1";
/// Output tokens asked for. Larger than the local answer budget: reasoning
/// models count their thinking against it. Used for the budget estimate.
pub const CLOUD_MAX_OUTPUT_TOKENS: u32 = 4_096;

/// The system text of every cloud request.
#[must_use]
pub fn cloud_system_prompt() -> String {
    let mut text = String::with_capacity(SYSTEM_PROMPT.len() + CLOUD_ADDENDUM.len() + 2);
    text.push_str(SYSTEM_PROMPT.trim_end());
    text.push_str("\n\n");
    text.push_str(CLOUD_ADDENDUM.trim_end());
    text.push('\n');
    text
}

/// Which API a provider speaks: `cloud_providers.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    /// Anthropic Messages API.
    Anthropic,
    /// OpenAI Responses API.
    OpenAi,
    /// OpenAI-compatible Chat Completions at the user's base URL.
    OpenAiCompat,
}

impl ProviderKind {
    /// `anthropic`, `openai` or `openai_compat`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenAiCompat => "openai_compat",
        }
    }

    /// From [`Self::label`].
    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "anthropic" => Some(Self::Anthropic),
            "openai" => Some(Self::OpenAi),
            "openai_compat" => Some(Self::OpenAiCompat),
            _ => None,
        }
    }

    /// Display name.
    #[must_use]
    pub const fn display(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::OpenAi => "OpenAI",
            Self::OpenAiCompat => "OpenAI-compatible endpoint",
        }
    }
}

/// An API key. Zeroized on drop; [`Debug`] prints nothing of it.
#[derive(Clone)]
pub struct CloudKey(Zeroizing<String>);

impl CloudKey {
    /// Copies a key (trimmed) into a buffer wiped on drop. `None` when it
    /// is empty, too long, or not printable ASCII (it goes in a header). The
    /// caller wipes its own copy.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let trimmed = key.trim();
        let ok =
            (8..=512).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_graphic());
        ok.then(|| Self(Zeroizing::new(trimmed.to_owned())))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for CloudKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CloudKey(..)")
    }
}

/// Why a cloud answer failed. Each has a stable code; none carries text
/// from the provider (an error body can quote the request).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CloudError {
    /// Offline mode is on.
    #[error("Offline mode is on")]
    Offline,
    /// The monthly cloud budget would be passed, or no price is known.
    #[error("the monthly cloud budget would be passed")]
    Budget,
    /// The user cancelled the preview, or it expired.
    #[error("the request was not approved")]
    NotApproved,
    /// The provider said 429.
    #[error("the provider is rate limiting requests")]
    RateLimited,
    /// No answer in time.
    #[error("the provider did not answer in time")]
    Timeout,
    /// The provider refused the key (401, 403).
    #[error("the provider refused the API key")]
    Auth,
    /// The provider refused the request (400, 404, 422: often the model).
    #[error("the provider refused the request")]
    Rejected,
    /// The provider failed (5xx, overloaded, an error event).
    #[error("the provider failed to answer")]
    Provider,
    /// A response that could not be read.
    #[error("the provider sent a response that could not be read")]
    Protocol,
    /// The egress broker refused or could not send it (kill switch, host,
    /// address, ledger, network).
    #[error("the request was refused before it was sent")]
    Refused,
    /// No price is known for the provider and model, so the budget cannot
    /// be checked.
    #[error("no price is known for this model")]
    NoPrice,
    /// No provider, model or key is configured.
    #[error("cloud chat is not configured")]
    NotConfigured,
    /// Nothing could be sent: every item was refused by the outbound policy.
    #[error("nothing could be sent")]
    NothingToSend,
}

impl CloudError {
    /// Stable code for the API.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Offline => "cloud_offline",
            Self::Budget => "cloud_budget",
            Self::NotApproved => "cloud_not_approved",
            Self::RateLimited => "cloud_rate_limited",
            Self::Timeout => "cloud_timeout",
            Self::Auth => "cloud_auth",
            Self::Rejected => "cloud_rejected",
            Self::Provider => "cloud_provider_error",
            Self::Protocol => "cloud_protocol",
            Self::Refused => "cloud_refused",
            Self::NoPrice => "cloud_no_price",
            Self::NotConfigured => "cloud_not_configured",
            Self::NothingToSend => "cloud_nothing_to_send",
        }
    }

    /// From the broker's error.
    #[must_use]
    pub const fn from_egress(error: &aftersight_egress::EgressError) -> Self {
        use aftersight_egress::EgressError as E;
        match error {
            E::Offline => Self::Offline,
            E::Budget => Self::Budget,
            E::Preview => Self::NotApproved,
            E::Timeout => Self::Timeout,
            E::TooLarge => Self::Protocol,
            _ => Self::Refused,
        }
    }

    /// From a non-success HTTP status.
    #[must_use]
    pub const fn from_status(status: u16) -> Self {
        match status {
            401 | 403 => Self::Auth,
            429 => Self::RateLimited,
            408 | 504 => Self::Timeout,
            400..=499 => Self::Rejected,
            _ => Self::Provider,
        }
    }
}

/// One step decoded from a provider's stream.
#[derive(Clone, PartialEq, Eq)]
pub enum StreamStep {
    /// Answer text.
    Text(String),
    /// The answer is complete.
    Done(FinishReason),
    /// The provider reported an error in the stream.
    Failed(CloudError),
}

impl std::fmt::Debug for StreamStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(text) => write!(formatter, "Text({} bytes)", text.len()),
            Self::Done(reason) => formatter.debug_tuple("Done").field(reason).finish(),
            Self::Failed(error) => formatter.debug_tuple("Failed").field(error).finish(),
        }
    }
}

/// Reads one provider's event stream.
pub trait StreamParser: Send {
    /// The steps in one event, in order.
    fn event(&mut self, event: &SseEvent) -> Vec<StreamStep>;
    /// The stream ended. `Done` when the provider had finished, else a
    /// failure: an answer cut off is not shown as complete.
    fn end(&mut self) -> StreamStep;
}

/// A cloud chat provider: request shape, endpoint, headers and stream
/// format. Its input is the approved payload; it never sees captured text.
pub trait CloudLlm: Send + Sync {
    /// Which API.
    fn kind(&self) -> ProviderKind;
    /// `cloud_providers.id`.
    fn provider_id(&self) -> i64;
    /// The chosen model id.
    fn model(&self) -> &str;
    /// The format the outbound pipeline renders this provider's request
    /// body with.
    fn format(&self) -> Arc<dyn PayloadFormat>;
    /// The request for an approved payload.
    fn request(&self, payload: OutboundPayload, est_cost_micro_usd: u64) -> CloudRequest;
    /// A parser for one answer's stream.
    fn parser(&self) -> Box<dyn StreamParser>;
    /// The model-list URL and headers (also the key check: a `GET` with no
    /// user content).
    fn models_request(&self) -> (Url, HeaderMap);
    /// Model ids from the model-list response.
    ///
    /// # Errors
    ///
    /// [`CloudError::Protocol`] when it does not parse.
    fn parse_models(&self, body: &[u8]) -> Result<Vec<String>, CloudError>;
}

/// The provider for a stored configuration.
///
/// # Errors
///
/// [`CloudError::NotConfigured`] for an unknown kind, an empty model, or a
/// base URL that is not `https`.
#[allow(clippy::too_many_arguments)]
pub fn provider_for(
    kind: ProviderKind,
    provider_id: i64,
    base_url: &str,
    model: &str,
    key: CloudKey,
    compat_auth: CompatAuth,
) -> Result<Arc<dyn CloudLlm>, CloudError> {
    let base = Url::parse(base_url).map_err(|_| CloudError::NotConfigured)?;
    if base.scheme() != "https" || base.host_str().is_none() || model.trim().is_empty() {
        return Err(CloudError::NotConfigured);
    }
    let model = model.trim().to_owned();
    Ok(match kind {
        ProviderKind::Anthropic => Arc::new(AnthropicProvider::new(provider_id, base, model, key)),
        ProviderKind::OpenAi => Arc::new(OpenAiProvider::new(provider_id, base, model, key)),
        ProviderKind::OpenAiCompat => {
            Arc::new(OpenAiCompatProvider::new(provider_id, base, model, key, compat_auth))
        }
    })
}

/// Largest model list read.
pub const MAX_MODELS_BYTES: usize = 4 << 20;

/// The provider's model list, which is also the key check: a `GET` with no
/// user content, ledgered as `cloud_llm` with approval `system`.
///
/// # Errors
///
/// [`CloudError::Auth`] for a refused key; otherwise as the status, the
/// broker or the body decide.
pub async fn list_models(
    provider: &dyn CloudLlm,
    transport: &dyn CloudTransport,
) -> Result<Vec<String>, CloudError> {
    let (url, headers) = provider.models_request();
    let mut reply = transport
        .account_get(provider.provider_id(), url, headers)
        .await
        .map_err(|error| CloudError::from_egress(&error))?;
    if !(200..300).contains(&reply.status) {
        return Err(CloudError::from_status(reply.status));
    }
    let body = transport::read_all(reply.body.as_mut(), MAX_MODELS_BYTES)
        .await
        .map_err(|error| CloudError::from_egress(&error))?;
    provider.parse_models(&body)
}

/// `base` with `path` appended (`https://h/v1` + `messages`).
pub(crate) fn join(base: &Url, path: &str) -> Url {
    let mut url = base.clone();
    let trimmed = url.path().trim_end_matches('/').to_owned();
    let mut joined = trimmed;
    joined.push('/');
    joined.push_str(path);
    url.set_path(&joined);
    url.set_query(None);
    url.set_fragment(None);
    url
}

/// A JSON header value, for the content type.
pub(crate) fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        aftersight_egress::header::CONTENT_TYPE,
        aftersight_egress::header::HeaderValue::from_static("application/json"),
    );
    headers
}

/// A sensitive header value: hidden from `Debug` by the HTTP crate.
pub(crate) fn secret_header(value: &str) -> Option<aftersight_egress::header::HeaderValue> {
    let mut value = aftersight_egress::header::HeaderValue::from_str(value).ok()?;
    value.set_sensitive(true);
    Some(value)
}

/// `{"data":[{"id":...}]}`: the model list shape both OpenAI and Anthropic
/// use.
pub(crate) fn parse_data_ids(body: &[u8]) -> Result<Vec<String>, CloudError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| CloudError::Protocol)?;
    let data = value.get("data").and_then(|data| data.as_array()).ok_or(CloudError::Protocol)?;
    let mut ids: Vec<String> = data
        .iter()
        .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
        .filter(|id| valid_model_id(id))
        .map(str::to_owned)
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// A model id: 1 to 200 printable ASCII characters.
fn valid_model_id(id: &str) -> bool {
    (1..=200).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_graphic())
}
