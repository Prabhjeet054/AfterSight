//! The Ollama provider (ADR 0027), tested against Ollama 0.40.21.
//!
//! Endpoints used: `GET /api/tags` (models, digests), `POST /api/show`
//! (context length), `POST /api/chat` (streaming NDJSON answer). Before
//! every call the program listening on the pinned address is checked
//! ([`ListenerCheck`]); before every answer the pinned model's digest is
//! compared with the installed one (cached for [`DIGEST_CHECK_TTL`]).
//!
//! Nothing here logs request or answer text, at any level. Log lines carry
//! status codes, counts and durations only.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use aftersight_config::LlmSettings;
use futures_core::Stream;
use http::{Method, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::endpoint::Endpoint;
use crate::error::{LlmError, TimeoutKind};
use crate::http::{read_body, send, status_error, Connection};
use crate::listener::ListenerCheck;
use crate::provider::{BoxFuture, LlmProvider, TokenStream};
use crate::types::{Finish, FinishReason, GenerateRequest, ModelInfo, ModelSummary, Token};

/// How long a successful digest check is trusted.
pub const DIGEST_CHECK_TTL: Duration = Duration::from_mins(5);
/// Largest metadata response read (`/api/tags`, `/api/show`).
const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
/// Longest NDJSON line of an answer stream.
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Tokens buffered between the connection and the reader.
const STREAM_BUFFER: usize = 64;

/// Waits (ADR 0027).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    /// Opening the connection. 2 s.
    pub connect: Duration,
    /// From sending a chat request to its first chunk. 30 s.
    pub first_token: Duration,
    /// Between two chunks of an answer. 15 s.
    pub idle: Duration,
    /// A whole metadata response. 10 s.
    pub metadata: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(2),
            first_token: Duration::from_secs(30),
            idle: Duration::from_secs(15),
            metadata: Duration::from_secs(10),
        }
    }
}

/// The model the user chose and the digest it had then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedModel {
    /// Name as installed, such as `llama3.2:latest`.
    pub name: String,
    /// SHA-256 digest, 64 lowercase hex characters.
    pub digest: String,
}

/// How to reach Ollama.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OllamaConfig {
    /// `llm.ollama_url`.
    pub url: String,
    /// `llm.model` with `llm.model_digest`; `None` until the user chooses.
    pub pinned: Option<PinnedModel>,
    /// Waits.
    pub timeouts: Timeouts,
    /// How long a digest check is trusted; [`DIGEST_CHECK_TTL`].
    pub digest_ttl: Duration,
}

impl OllamaConfig {
    /// From validated settings.
    #[must_use]
    pub fn from_settings(settings: &LlmSettings) -> Self {
        let pinned = match (&settings.model, &settings.model_digest) {
            (Some(name), Some(digest)) => {
                Some(PinnedModel { name: name.clone(), digest: digest.clone() })
            }
            _ => None,
        };
        Self {
            url: settings.ollama_url.clone(),
            pinned,
            timeouts: Timeouts::default(),
            digest_ttl: DIGEST_CHECK_TTL,
        }
    }
}

/// Ollama on loopback.
pub struct OllamaProvider {
    endpoint: Endpoint,
    pinned: Option<PinnedModel>,
    timeouts: Timeouts,
    digest_ttl: Duration,
    checked_at: Mutex<Option<std::time::Instant>>,
    check: Arc<dyn ListenerCheck>,
}

impl std::fmt::Debug for OllamaProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OllamaProvider")
            .field("endpoint", &self.endpoint)
            .field("pinned", &self.pinned)
            .finish_non_exhaustive()
    }
}

impl OllamaProvider {
    /// Pins the address now. `check` runs before every call; production
    /// passes [`crate::OllamaProcessCheck`], tests that run a stand-in
    /// server pass their own.
    ///
    /// # Errors
    ///
    /// [`LlmError::NotLoopback`] for any address but loopback.
    pub fn new(config: OllamaConfig, check: Arc<dyn ListenerCheck>) -> Result<Self, LlmError> {
        Ok(Self {
            endpoint: Endpoint::parse(&config.url)?,
            pinned: config.pinned,
            timeouts: config.timeouts,
            digest_ttl: config.digest_ttl,
            checked_at: Mutex::new(None),
            check,
        })
    }

    /// The pinned address.
    #[must_use]
    pub const fn endpoint(&self) -> Endpoint {
        self.endpoint
    }

    async fn verify_listener(&self) -> Result<(), LlmError> {
        let check = Arc::clone(&self.check);
        let addr = self.endpoint.addr();
        tokio::task::spawn_blocking(move || check.verify(addr))
            .await
            .map_err(|_| LlmError::NotOllama("the process check did not finish".to_owned()))?
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<T, LlmError> {
        let deadline = Instant::now() + self.timeouts.metadata;
        let (response, connection) = send(
            self.endpoint,
            method,
            path,
            body,
            self.timeouts.connect,
            deadline,
            TimeoutKind::Response,
        )
        .await?;
        let status = response.status();
        let bytes = read_body(response.into_body(), MAX_METADATA_BYTES, deadline).await?;
        drop(connection);
        if status != StatusCode::OK {
            return Err(status_error(status));
        }
        serde_json::from_slice(&bytes).map_err(|_| LlmError::Protocol)
    }

    async fn tags(&self) -> Result<Vec<TagModel>, LlmError> {
        let tags: Tags = self.get_json(Method::GET, "/api/tags", None).await?;
        Ok(tags.models)
    }

    /// The installed model named `name`: exactly, or with `:latest` added.
    async fn find(&self, name: &str) -> Result<TagModel, LlmError> {
        let tagged = (!name.contains(':')).then(|| format!("{name}:latest"));
        self.tags()
            .await?
            .into_iter()
            .find(|model| model.name == name || tagged.as_deref() == Some(model.name.as_str()))
            .ok_or(LlmError::ModelMissing)
    }

    /// Refuses when the installed digest is not the pinned one.
    async fn check_digest(&self, pinned: &PinnedModel) -> Result<(), LlmError> {
        let fresh = lock(&self.checked_at).is_some_and(|at| at.elapsed() < self.digest_ttl);
        if fresh {
            return Ok(());
        }
        let installed = self.find(&pinned.name).await?;
        if normalize_digest(&installed.digest) != normalize_digest(&pinned.digest) {
            *lock(&self.checked_at) = None;
            tracing::warn!("the pinned chat model's digest changed; refusing until re-confirmed");
            return Err(LlmError::ModelChanged);
        }
        *lock(&self.checked_at) = Some(std::time::Instant::now());
        Ok(())
    }

    async fn start(
        &self,
        request: GenerateRequest,
        cancel: CancellationToken,
    ) -> Result<TokenStream, LlmError> {
        request.validate()?;
        let pinned = self.pinned.clone().ok_or(LlmError::NoModel)?;
        self.verify_listener().await?;
        self.check_digest(&pinned).await?;
        let body = chat_body(&pinned.name, &request);
        let started = Instant::now();
        let first_deadline = started + self.timeouts.first_token;
        let sent = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LlmError::Cancelled),
            sent = send(
                self.endpoint,
                Method::POST,
                "/api/chat",
                Some(body),
                self.timeouts.connect,
                first_deadline,
                TimeoutKind::FirstToken,
            ) => sent,
        };
        let (response, connection) = sent?;
        if response.status() != StatusCode::OK {
            let status = response.status();
            drop((response, connection));
            if status == StatusCode::NOT_FOUND {
                *lock(&self.checked_at) = None;
            }
            return Err(status_error(status));
        }
        let (tx, rx) = mpsc::channel(STREAM_BUFFER);
        let pump = Pump {
            body: response.into_body(),
            connection,
            tx,
            cancel,
            first_deadline,
            idle: self.timeouts.idle,
        };
        tokio::spawn(pump.run());
        Ok(Box::pin(Receiver { rx }))
    }
}

impl LlmProvider for OllamaProvider {
    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelSummary>, LlmError>> {
        Box::pin(async move {
            self.verify_listener().await?;
            Ok(self.tags().await?.into_iter().map(TagModel::summary).collect())
        })
    }

    fn model_info<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<ModelInfo, LlmError>> {
        Box::pin(async move {
            if !aftersight_config::valid_model_id(id) {
                return Err(LlmError::Invalid("model id"));
            }
            self.verify_listener().await?;
            let installed = self.find(id).await?;
            let body = serde_json::to_vec(&json!({ "model": installed.name }))
                .map_err(|_| LlmError::Protocol)?;
            let show: Show = self.get_json(Method::POST, "/api/show", Some(body)).await?;
            Ok(ModelInfo {
                context_len: show.context_len(),
                family: installed.details.family.clone().or(show.details.family),
                digest: normalize_digest(&installed.digest),
                size: installed.size,
                name: installed.name,
            })
        })
    }

    fn generate_stream(
        &self,
        request: GenerateRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<TokenStream, LlmError>> {
        Box::pin(self.start(request, cancel))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lowercase hex without a `sha256:` prefix.
fn normalize_digest(digest: &str) -> String {
    digest.strip_prefix("sha256:").unwrap_or(digest).to_ascii_lowercase()
}

fn chat_body(model: &str, request: &GenerateRequest) -> Vec<u8> {
    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    if let Some(system) = &request.system {
        messages.push(json!({ "role": "system", "content": system }));
    }
    for message in &request.messages {
        messages.push(json!({ "role": message.role.wire(), "content": message.content }));
    }
    let mut options = json!({
        "temperature": request.temperature,
        "num_predict": request.max_tokens,
    });
    if !request.stop.is_empty() {
        options["stop"] = json!(request.stop);
    }
    if let Some(tokens) = request.context_tokens {
        options["num_ctx"] = json!(tokens);
    }
    // `think: false`: a reasoning model (qwen3, deepseek-r1) answers
    // directly. With thinking on, its reasoning goes to `message.thinking`,
    // which is never shown, and can use the whole `num_predict` budget, so
    // no answer arrives. Models without thinking accept the field (0.40.21).
    // Serializing a `Value` built from strings and numbers cannot fail.
    serde_json::to_vec(&json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "think": false,
        "options": options,
    }))
    .unwrap_or_default()
}

/// Moves an answer from the connection to the [`TokenStream`].
struct Pump {
    body: Incoming,
    connection: Connection,
    tx: mpsc::Sender<Result<Token, LlmError>>,
    cancel: CancellationToken,
    first_deadline: Instant,
    idle: Duration,
}

impl Pump {
    async fn run(mut self) {
        let mut line = Vec::new();
        let mut seen = false;
        let mut last = Instant::now();
        let mut chunks = 0_u64;
        loop {
            let (deadline, kind) = if seen {
                (last + self.idle, TimeoutKind::Idle)
            } else {
                (self.first_deadline, TimeoutKind::FirstToken)
            };
            let frame = tokio::select! {
                biased;
                () = self.cancel.cancelled() => {
                    tracing::debug!(chunks, "chat answer cancelled");
                    break;
                }
                () = self.tx.closed() => break,
                frame = tokio::time::timeout_at(deadline, self.body.frame()) => frame,
            };
            let data = match frame {
                Err(_) => {
                    tracing::info!(chunks, wait = %kind, "chat answer timed out");
                    let _ = self.tx.send(Err(LlmError::Timeout(kind))).await;
                    break;
                }
                Ok(None | Some(Err(_))) => {
                    let _ = self.tx.send(Err(LlmError::Protocol)).await;
                    break;
                }
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => data,
                    Err(_) => continue,
                },
            };
            seen = true;
            last = Instant::now();
            match self.lines(&mut line, &data, &mut chunks).await {
                Flow::More => {}
                Flow::End => break,
            }
        }
        // Dropping the body and the connection closes the socket now.
        drop(self.body);
        drop(self.connection);
    }

    async fn lines(&self, line: &mut Vec<u8>, data: &[u8], chunks: &mut u64) -> Flow {
        for &byte in data {
            if byte != b'\n' {
                if line.len() >= MAX_LINE_BYTES {
                    let _ = self.tx.send(Err(LlmError::Protocol)).await;
                    return Flow::End;
                }
                line.push(byte);
                continue;
            }
            let parsed = serde_json::from_slice::<ChatChunk>(line);
            line.clear();
            let Ok(chunk) = parsed else {
                let _ = self.tx.send(Err(LlmError::Protocol)).await;
                return Flow::End;
            };
            *chunks += 1;
            if chunk.error.is_some() {
                tracing::info!(chunks = *chunks, "Ollama reported an error mid-answer");
                let _ = self.tx.send(Err(LlmError::Server)).await;
                return Flow::End;
            }
            let text = chunk.message.and_then(|message| message.content).unwrap_or_default();
            if !text.is_empty() && self.tx.send(Ok(Token::Text(text))).await.is_err() {
                return Flow::End;
            }
            if chunk.done {
                let reason = match chunk.done_reason.as_deref() {
                    Some("stop") | None => FinishReason::Stop,
                    Some("length") => FinishReason::Length,
                    Some(_) => FinishReason::Other,
                };
                let finish = Finish { reason, output_tokens: chunk.eval_count };
                tracing::debug!(chunks = *chunks, ?reason, "chat answer finished");
                let _ = self.tx.send(Ok(Token::Done(finish))).await;
                return Flow::End;
            }
        }
        Flow::More
    }
}

enum Flow {
    More,
    End,
}

/// The reading end of an answer. Dropping it stops the pump, which closes
/// the connection.
struct Receiver {
    rx: mpsc::Receiver<Result<Token, LlmError>>,
}

impl Stream for Receiver {
    type Item = Result<Token, LlmError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(context)
    }
}

#[derive(Deserialize)]
struct Tags {
    #[serde(default)]
    models: Vec<TagModel>,
}

#[derive(Deserialize)]
struct TagModel {
    name: String,
    #[serde(default)]
    size: u64,
    digest: String,
    #[serde(default)]
    details: Details,
}

impl TagModel {
    fn summary(self) -> ModelSummary {
        ModelSummary {
            digest: normalize_digest(&self.digest),
            size: self.size,
            family: self.details.family,
            parameter_size: self.details.parameter_size,
            quantization: self.details.quantization_level,
            name: self.name,
        }
    }
}

#[derive(Default, Deserialize)]
struct Details {
    family: Option<String>,
    parameter_size: Option<String>,
    quantization_level: Option<String>,
}

#[derive(Deserialize)]
struct Show {
    #[serde(default)]
    details: Details,
    #[serde(default)]
    model_info: HashMap<String, serde_json::Value>,
}

impl Show {
    /// `<general.architecture>.context_length`, or any `*.context_length`.
    fn context_len(&self) -> Option<u64> {
        let arch = self.model_info.get("general.architecture").and_then(|value| value.as_str());
        if let Some(arch) = arch {
            let key = format!("{arch}.context_length");
            if let Some(len) = self.model_info.get(&key).and_then(serde_json::Value::as_u64) {
                return Some(len);
            }
        }
        self.model_info
            .iter()
            .filter(|(key, _)| key.ends_with(".context_length"))
            .find_map(|(_, value)| value.as_u64())
    }
}

#[derive(Deserialize)]
struct ChatChunk {
    message: Option<ChatMessage>,
    #[serde(default)]
    done: bool,
    done_reason: Option<String>,
    eval_count: Option<u64>,
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct ChatMessage {
    content: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Message;

    #[test]
    fn the_chat_body_has_no_tools_and_maps_the_options() {
        let request = GenerateRequest {
            system: Some("sys".to_owned()),
            messages: vec![Message::user("q")],
            max_tokens: 99,
            temperature: 0.5,
            stop: vec!["END".to_owned()],
            context_tokens: Some(8_192),
        };
        let body: serde_json::Value =
            serde_json::from_slice(&chat_body("m:latest", &request)).expect("json");
        assert_eq!(body["options"]["num_ctx"], 8_192);
        let default_window = GenerateRequest { context_tokens: None, ..request.clone() };
        let plain: serde_json::Value =
            serde_json::from_slice(&chat_body("m:latest", &default_window)).expect("json");
        assert!(plain["options"].get("num_ctx").is_none());
        assert_eq!(body["model"], "m:latest");
        assert_eq!(body["stream"], true);
        assert_eq!(body["think"], false);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["options"]["num_predict"], 99);
        assert_eq!(body["options"]["stop"][0], "END");
        assert!(body.get("tools").is_none(), "no tool calling");
        // evals/injection's "no tool exists that can act": the body has
        // exactly these keys (no `tools`, `functions`, `tool_choice`,
        // `format`), and messages are only system/user/assistant text.
        let mut keys: Vec<&str> =
            body.as_object().expect("object").keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["messages", "model", "options", "stream", "think"]);
        for message in body["messages"].as_array().expect("messages") {
            let mut fields: Vec<&str> =
                message.as_object().expect("message").keys().map(String::as_str).collect();
            fields.sort_unstable();
            assert_eq!(fields, ["content", "role"], "{message}");
            assert!(matches!(message["role"].as_str(), Some("system" | "user" | "assistant")));
        }
    }

    #[test]
    fn digests_compare_without_prefix_or_case() {
        assert_eq!(normalize_digest("sha256:ABcd"), "abcd");
        assert_eq!(normalize_digest("abcd"), "abcd");
    }

    #[test]
    fn context_length_follows_the_architecture() {
        let show: Show = serde_json::from_value(json!({
            "details": { "family": "llama" },
            "model_info": { "general.architecture": "qwen2", "qwen2.context_length": 32768,
                            "llama.context_length": 1 }
        }))
        .expect("show");
        assert_eq!(show.context_len(), Some(32_768));
    }
}
