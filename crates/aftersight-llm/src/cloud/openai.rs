//! OpenAI Responses API (checked 2026-12-28; ADR 0047 "As built (P2-13)").
//! OpenAI recommends it over Chat Completions for text generation.
//!
//! - `POST {base}/responses`, base `https://api.openai.com/v1`.
//! - Headers: `Authorization: Bearer <key>`, `content-type: application/json`.
//! - Body: `model`, `instructions` (the system prompt), `input` (one user
//!   message with one `input_text` part), `max_output_tokens`, `stream`, and
//!   `store: false` so the response is not kept for later retrieval (the
//!   default is `true`). No `tools`, `tool_choice`, `include`,
//!   `previous_response_id` or `temperature`.
//! - Stream: SSE whose `data` is JSON with a `type`.
//!   `response.output_text.delta` carries `delta` text;
//!   `response.completed` ends it; `response.incomplete` ends it early
//!   (`incomplete_details.reason`, `max_output_tokens` is a length stop);
//!   `response.failed` and `error` are failures. A trailing `[DONE]` line,
//!   if a server sends one, is ignored; unknown events are ignored.
//! - Models: `GET {base}/models` -> `{"object":"list","data":[{"id":...}]}`.

use std::sync::Arc;

use aftersight_egress::{CloudRequest, HeaderMap, Purpose, Url};
use aftersight_scrub::outbound::{json_string, OutboundPayload, PayloadFormat, RenderInput};

use super::{
    cloud_system_prompt, join, json_headers, parse_data_ids, secret_header, user_text, CloudError,
    CloudKey, CloudLlm, ProviderKind, SseEvent, StreamParser, StreamStep, CLOUD_MAX_OUTPUT_TOKENS,
};
use crate::types::FinishReason;

/// The public API base.
pub const OPENAI_API_BASE: &str = "https://api.openai.com/v1";

/// The OpenAI Responses API.
pub struct OpenAiProvider {
    provider_id: i64,
    base: Url,
    model: String,
    key: CloudKey,
}

impl OpenAiProvider {
    /// A provider for `model` at `base`.
    #[must_use]
    pub fn new(provider_id: i64, base: Url, model: String, key: CloudKey) -> Self {
        Self { provider_id, base, model, key }
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = json_headers();
        let mut bearer = String::from("Bearer ");
        bearer.push_str(self.key.expose());
        if let Some(value) = secret_header(&bearer) {
            headers.insert(aftersight_egress::header::AUTHORIZATION, value);
        }
        zeroize::Zeroize::zeroize(&mut bearer);
        headers
    }
}

struct Format {
    model: String,
}

impl PayloadFormat for Format {
    fn name(&self) -> &'static str {
        "openai-responses"
    }

    fn render(&self, input: &RenderInput<'_>) -> Vec<u8> {
        let mut out = String::from("{\"model\":");
        json_string(&mut out, &self.model);
        out.push_str(",\"instructions\":");
        json_string(&mut out, &cloud_system_prompt());
        out.push_str(
            ",\"input\":[{\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":",
        );
        json_string(&mut out, &user_text(input));
        out.push_str("}]}],\"max_output_tokens\":");
        out.push_str(&CLOUD_MAX_OUTPUT_TOKENS.to_string());
        out.push_str(",\"stream\":true,\"store\":false}");
        out.into_bytes()
    }
}

impl CloudLlm for OpenAiProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAi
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
            provider: format!("OpenAI ({})", self.model),
            url: join(&self.base, "responses"),
            headers: self.headers(),
            payload,
            est_cost_micro_usd,
        }
    }

    fn parser(&self) -> Box<dyn StreamParser> {
        Box::new(Parser::default())
    }

    fn models_request(&self) -> (Url, HeaderMap) {
        let mut headers = self.headers();
        headers.remove(aftersight_egress::header::CONTENT_TYPE);
        (join(&self.base, "models"), headers)
    }

    fn parse_models(&self, body: &[u8]) -> Result<Vec<String>, CloudError> {
        parse_data_ids(body)
    }
}

#[derive(Default)]
pub(crate) struct Parser {
    done: Option<FinishReason>,
    failed: bool,
}

impl StreamParser for Parser {
    fn event(&mut self, event: &SseEvent) -> Vec<StreamStep> {
        if self.done.is_some() || self.failed || event.data.trim() == "[DONE]" {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
            self.failed = true;
            return vec![StreamStep::Failed(CloudError::Protocol)];
        };
        let kind = value.get("type").and_then(|kind| kind.as_str()).unwrap_or(&event.event);
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                match value.get("delta").and_then(|d| d.as_str()) {
                    Some(text) if !text.is_empty() => vec![StreamStep::Text(text.to_owned())],
                    _ => Vec::new(),
                }
            }
            "response.completed" => {
                self.done = Some(FinishReason::Stop);
                vec![StreamStep::Done(FinishReason::Stop)]
            }
            "response.incomplete" => {
                let reason = value
                    .get("response")
                    .and_then(|r| r.get("incomplete_details"))
                    .and_then(|d| d.get("reason"))
                    .and_then(|r| r.as_str());
                let finish = if reason == Some("max_output_tokens") {
                    FinishReason::Length
                } else {
                    FinishReason::Other
                };
                self.done = Some(finish);
                vec![StreamStep::Done(finish)]
            }
            "response.failed" | "error" => {
                self.failed = true;
                let code = value
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| value.get("error"))
                    .and_then(|e| e.get("code"))
                    .or_else(|| value.get("code"))
                    .and_then(|c| c.as_str());
                let error = match code {
                    Some("rate_limit_exceeded" | "insufficient_quota") => CloudError::RateLimited,
                    Some("invalid_api_key") => CloudError::Auth,
                    _ => CloudError::Provider,
                };
                vec![StreamStep::Failed(error)]
            }
            _ => Vec::new(),
        }
    }

    fn end(&mut self) -> StreamStep {
        match self.done {
            Some(reason) => StreamStep::Done(reason),
            None => StreamStep::Failed(CloudError::Protocol),
        }
    }
}
