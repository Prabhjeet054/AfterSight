//! OpenAI-compatible Chat Completions at a user-supplied base URL: Azure
//! OpenAI's v1 API (`https://<resource>.openai.azure.com/openai/v1`, key in
//! `api-key`) and self-hosted gateways (key as `Authorization: Bearer`).
//! Checked 2026-12-28; ADR 0047 "As built (P2-13)".
//!
//! - `POST {base}/chat/completions`.
//! - Body: `model`, `messages` (one `system`, one `user`),
//!   `max_completion_tokens`, `stream`. No `tools`, `functions`,
//!   `tool_choice`, `temperature`, `n`, `logprobs` or `stream_options`.
//! - Stream: SSE `data:` lines of JSON chunks; text in
//!   `choices[0].delta.content`; `choices[0].finish_reason` (`stop`,
//!   `length`, `content_filter`, ...); the stream ends with `data: [DONE]`.
//!   A stream that ends after a `finish_reason` without `[DONE]` is accepted.
//!   `{"error":{...}}` in the stream is a failure.
//! - Models: `GET {base}/models` -> `{"data":[{"id":...}]}`.
//!
//! The base URL must be `https`. Its host must resolve to public addresses
//! unless the user marked the provider "private gateway"; the egress broker
//! enforces that and marks those requests in the ledger.

use std::sync::Arc;

use aftersight_egress::{CloudRequest, HeaderMap, Purpose, Url};
use aftersight_scrub::outbound::{json_string, OutboundPayload, PayloadFormat, RenderInput};

use super::{
    cloud_system_prompt, join, json_headers, parse_data_ids, secret_header, user_text, CloudError,
    CloudKey, CloudLlm, ProviderKind, SseEvent, StreamParser, StreamStep, CLOUD_MAX_OUTPUT_TOKENS,
};
use crate::types::FinishReason;

/// How the key is sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompatAuth {
    /// `Authorization: Bearer <key>`.
    #[default]
    Bearer,
    /// `api-key: <key>` (Azure OpenAI).
    ApiKey,
}

impl CompatAuth {
    /// `bearer` or `api_key`, as stored.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::ApiKey => "api_key",
        }
    }

    /// From [`Self::label`].
    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "bearer" => Some(Self::Bearer),
            "api_key" => Some(Self::ApiKey),
            _ => None,
        }
    }
}

/// Chat Completions at the user's base URL.
pub struct OpenAiCompatProvider {
    provider_id: i64,
    base: Url,
    model: String,
    key: CloudKey,
    auth: CompatAuth,
}

impl OpenAiCompatProvider {
    /// A provider for `model` at `base`.
    #[must_use]
    pub fn new(
        provider_id: i64,
        base: Url,
        model: String,
        key: CloudKey,
        auth: CompatAuth,
    ) -> Self {
        Self { provider_id, base, model, key, auth }
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = json_headers();
        match self.auth {
            CompatAuth::Bearer => {
                let mut bearer = String::from("Bearer ");
                bearer.push_str(self.key.expose());
                if let Some(value) = secret_header(&bearer) {
                    headers.insert(aftersight_egress::header::AUTHORIZATION, value);
                }
                zeroize::Zeroize::zeroize(&mut bearer);
            }
            CompatAuth::ApiKey => {
                if let Some(value) = secret_header(self.key.expose()) {
                    headers.insert("api-key", value);
                }
            }
        }
        headers
    }
}

struct Format {
    model: String,
}

impl PayloadFormat for Format {
    fn name(&self) -> &'static str {
        "openai-chat-completions"
    }

    fn render(&self, input: &RenderInput<'_>) -> Vec<u8> {
        let mut out = String::from("{\"model\":");
        json_string(&mut out, &self.model);
        out.push_str(",\"messages\":[{\"role\":\"system\",\"content\":");
        json_string(&mut out, &cloud_system_prompt());
        out.push_str("},{\"role\":\"user\",\"content\":");
        json_string(&mut out, &user_text(input));
        out.push_str("}],\"max_completion_tokens\":");
        out.push_str(&CLOUD_MAX_OUTPUT_TOKENS.to_string());
        out.push_str(",\"stream\":true}");
        out.into_bytes()
    }
}

impl CloudLlm for OpenAiCompatProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompat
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
        let host = self.base.host_str().unwrap_or("-").to_owned();
        CloudRequest {
            purpose: Purpose::CloudLlm { provider_id: self.provider_id },
            description: "Answer a chat question".to_owned(),
            provider: format!("{host} ({})", self.model),
            url: join(&self.base, "chat/completions"),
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
    finish: Option<FinishReason>,
    done: bool,
}

impl StreamParser for Parser {
    fn event(&mut self, event: &SseEvent) -> Vec<StreamStep> {
        if self.done {
            return Vec::new();
        }
        if event.data.trim() == "[DONE]" {
            self.done = true;
            return vec![StreamStep::Done(self.finish.unwrap_or(FinishReason::Stop))];
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
            self.done = true;
            return vec![StreamStep::Failed(CloudError::Protocol)];
        };
        if value.get("error").is_some() {
            self.done = true;
            return vec![StreamStep::Failed(CloudError::Provider)];
        }
        let mut steps = Vec::new();
        let choice = value.get("choices").and_then(|c| c.as_array()).and_then(|c| c.first());
        if let Some(choice) = choice {
            if let Some(text) =
                choice.get("delta").and_then(|d| d.get("content")).and_then(|t| t.as_str())
            {
                if !text.is_empty() {
                    steps.push(StreamStep::Text(text.to_owned()));
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(|r| r.as_str()) {
                self.finish = Some(match reason {
                    "stop" => FinishReason::Stop,
                    "length" => FinishReason::Length,
                    _ => FinishReason::Other,
                });
            }
        }
        steps
    }

    fn end(&mut self) -> StreamStep {
        match (self.done, self.finish) {
            (true, finish) | (false, finish @ Some(_)) => {
                StreamStep::Done(finish.unwrap_or(FinishReason::Stop))
            }
            (false, None) => StreamStep::Failed(CloudError::Protocol),
        }
    }
}
