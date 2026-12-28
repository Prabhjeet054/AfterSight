//! Anthropic Messages API (checked 2026-12-28; ADR 0047 "As built (P2-13)").
//!
//! - `POST {base}/messages`, base `https://api.anthropic.com/v1`.
//! - Headers: `x-api-key`, `anthropic-version: 2026-10-21`,
//!   `content-type: application/json`.
//! - Body: `model`, `max_tokens`, `system`, one `user` message, `stream`.
//!   No `temperature`: the 2026-10-21 version refuses sampling parameters.
//! - Stream: named SSE events. Text arrives in `content_block_delta` with a
//!   `text_delta`; `message_delta` carries `stop_reason`; `message_stop`
//!   ends it; `error` reports a failure mid-stream. Other events (`ping`,
//!   thinking deltas, unknown future events) are ignored.
//! - Models: `GET {base}/models?limit=1000` -> `{"data":[{"id":...}]}`.

use std::sync::Arc;

use aftersight_egress::{CloudRequest, HeaderMap, Purpose, Url};
use aftersight_scrub::outbound::{json_string, OutboundPayload, PayloadFormat, RenderInput};

use super::{
    cloud_system_prompt, join, json_headers, parse_data_ids, secret_header, user_text, CloudError,
    CloudKey, CloudLlm, ProviderKind, SseEvent, StreamParser, StreamStep, CLOUD_MAX_OUTPUT_TOKENS,
};
use crate::types::FinishReason;

/// The public API base.
pub const ANTHROPIC_API_BASE: &str = "https://api.anthropic.com/v1";
/// The `anthropic-version` header value.
pub const ANTHROPIC_VERSION: &str = "2026-10-21";

/// The Anthropic Messages API.
pub struct AnthropicProvider {
    provider_id: i64,
    base: Url,
    model: String,
    key: CloudKey,
}

impl AnthropicProvider {
    /// A provider for `model` at `base`.
    #[must_use]
    pub fn new(provider_id: i64, base: Url, model: String, key: CloudKey) -> Self {
        Self { provider_id, base, model, key }
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = json_headers();
        if let Some(value) = secret_header(self.key.expose()) {
            headers.insert("x-api-key", value);
        }
        headers.insert(
            "anthropic-version",
            aftersight_egress::header::HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        headers
    }
}

/// The request body.
struct Format {
    model: String,
}

impl PayloadFormat for Format {
    fn name(&self) -> &'static str {
        "anthropic-messages"
    }

    fn render(&self, input: &RenderInput<'_>) -> Vec<u8> {
        let mut out = String::from("{\"model\":");
        json_string(&mut out, &self.model);
        out.push_str(",\"max_tokens\":");
        out.push_str(&CLOUD_MAX_OUTPUT_TOKENS.to_string());
        out.push_str(",\"system\":");
        json_string(&mut out, &cloud_system_prompt());
        out.push_str(",\"messages\":[{\"role\":\"user\",\"content\":");
        json_string(&mut out, &user_text(input));
        out.push_str("}],\"stream\":true}");
        out.into_bytes()
    }
}

impl CloudLlm for AnthropicProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    fn provider_id(&self) -> i64 {
        self.provider_id
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn format(&self) -> Arc<dyn PayloadFormat> {
        Arc::new(Format { model: self.model.clone() })
    }

    fn request(&self, payload: OutboundPayload, est_cost_micro_usd: u64) -> CloudRequest {
        CloudRequest {
            purpose: Purpose::CloudLlm { provider_id: self.provider_id },
            description: "Answer a chat question".to_owned(),
            provider: format!("Anthropic ({})", self.model),
            url: join(&self.base, "messages"),
            headers: self.headers(),
            payload,
            est_cost_micro_usd,
        }
    }

    fn parser(&self) -> Box<dyn StreamParser> {
        Box::new(Parser::default())
    }

    fn models_request(&self) -> (Url, HeaderMap) {
        let mut url = join(&self.base, "models");
        url.set_query(Some("limit=1000"));
        let mut headers = self.headers();
        headers.remove(aftersight_egress::header::CONTENT_TYPE);
        (url, headers)
    }

    fn parse_models(&self, body: &[u8]) -> Result<Vec<String>, CloudError> {
        parse_data_ids(body)
    }
}

#[derive(Default)]
pub(crate) struct Parser {
    stop: Option<FinishReason>,
    done: bool,
}

impl StreamParser for Parser {
    fn event(&mut self, event: &SseEvent) -> Vec<StreamStep> {
        if self.done {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
            self.done = true;
            return vec![StreamStep::Failed(CloudError::Protocol)];
        };
        let kind = value.get("type").and_then(|kind| kind.as_str()).unwrap_or(&event.event);
        match kind {
            "content_block_delta" => {
                let delta = value.get("delta");
                let is_text = delta.and_then(|d| d.get("type")).and_then(|t| t.as_str())
                    == Some("text_delta");
                match delta.and_then(|d| d.get("text")).and_then(|t| t.as_str()) {
                    Some(text) if is_text && !text.is_empty() => {
                        vec![StreamStep::Text(text.to_owned())]
                    }
                    _ => Vec::new(),
                }
            }
            "message_delta" => {
                let reason =
                    value.get("delta").and_then(|d| d.get("stop_reason")).and_then(|r| r.as_str());
                if let Some(reason) = reason {
                    self.stop = Some(match reason {
                        "end_turn" | "stop_sequence" => FinishReason::Stop,
                        "max_tokens" => FinishReason::Length,
                        _ => FinishReason::Other,
                    });
                }
                Vec::new()
            }
            "message_stop" => {
                self.done = true;
                vec![StreamStep::Done(self.stop.unwrap_or(FinishReason::Stop))]
            }
            "error" => {
                self.done = true;
                let error =
                    match value.get("error").and_then(|e| e.get("type")).and_then(|t| t.as_str()) {
                        Some("rate_limit_error") => CloudError::RateLimited,
                        Some("authentication_error" | "permission_error") => CloudError::Auth,
                        Some("invalid_request_error" | "not_found_error" | "request_too_large") => {
                            CloudError::Rejected
                        }
                        Some("timeout_error") => CloudError::Timeout,
                        _ => CloudError::Provider,
                    };
                vec![StreamStep::Failed(error)]
            }
            _ => Vec::new(),
        }
    }

    fn end(&mut self) -> StreamStep {
        if self.done {
            StreamStep::Done(self.stop.unwrap_or(FinishReason::Stop))
        } else {
            StreamStep::Failed(CloudError::Protocol)
        }
    }
}
