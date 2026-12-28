//! Chat: sessions, history, and "ask your history" over Server-Sent Events
//! (Phase 1 Prompt 21, ADR 0037).
//!
//! - Every route needs `chat`. Retrieval for a question uses the caller's
//!   other scopes (ADR 0026): screen text only with `read`, transcripts only
//!   with `read_audio`. A saved answer records which of the two it could use,
//!   and reading it back needs the same scopes; otherwise its text is withheld.
//! - Questions are scrubbed before they are saved; the session title is the
//!   first 60 characters of the scrubbed first question, never written by a
//!   model. Citations are saved as ids only.
//! - `POST /v1/chat/sessions/{id}/messages` streams `token`, `citation`,
//!   `done`, and `error` events. Its body is at most 8 KiB. A token may ask
//!   10 questions a minute and have one answer in progress.
//! - Each question appends one audit row: token id (actor), session id, hit
//!   count, and model digest. Never the question.
//! - `llm.enabled = false`, or no model chosen, answers 409 with a `hint`.
//! - A session is answered by `local` (the default) or `cloud:<id>`, a
//!   configured cloud provider (P2-13, ADR 0047). A cloud session needs the
//!   `chat_cloud` scope, `cloud.llm_provider` set to that provider's kind,
//!   a key and a model, and Offline mode off; each question goes through the
//!   outbound pipeline and the egress broker, and `done` says who answered
//!   and what was sent. A cloud failure ends with an `error` whose
//!   `retry_local` offers the local model; nothing falls back on its own.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use aftersight_config::Settings;
use aftersight_core::TokenId;
use aftersight_db::{ChatCitation, ChatExchangeWrite, ChatMessageRow, ChatRole, WriteError};
use aftersight_llm::ask::MAX_QUESTION_CHARS;
use aftersight_llm::{
    AnswerEngine, AnswerEvent, AskError, AskRequest, AskScopes, CancellationToken, LlmError,
    SourceRef,
};
use axum::body::{Body, Bytes, HttpBody};
use axum::http::{header, HeaderValue, Request};
use axum::response::{IntoResponse, Response};
use axum::Json;
use governor::Quota;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use utoipa::ToSchema;

use crate::cloud_provider_routes::{failure as provider_failure, provider_message};
use crate::error::{
    bad_request, internal, invalid, json_error, json_error_hint, missing, payload_too_large,
    unavailable, ErrorCode, ErrorHint,
};
use crate::http_util::{query_first, query_map};
use crate::middleware::Caller;
use crate::scope::Scope;
use crate::state::{AppState, Limiter};
use crate::wire::Untrusted;

/// Largest `POST /v1/chat/sessions/{id}/messages` body.
pub const CHAT_BODY_LIMIT: usize = 8 * 1024;
/// Questions one token may ask per minute.
pub const CHAT_QUESTIONS_PER_MINUTE: u32 = 10;
/// Default and largest session page.
const DEFAULT_SESSIONS: usize = 20;
/// Events buffered between the answer and a slow reader.
const EVENT_BUFFER: usize = 64;
/// Most minutes east or west of UTC a caller may send.
const MAX_UTC_OFFSET: i32 = 14 * 60;
/// The audit action for a question.
pub const CHAT_AUDIT_ACTION: &str = "chat.ask";

/// Builds the answer engine for the chat settings. The daemon implements it
/// (Ollama on loopback, the governor, hybrid search); tests use a fake model.
pub trait ChatBackend: Send + Sync {
    /// The engine for these settings (`llm`, the scrub level), or `None`
    /// when it cannot run here.
    fn engine(&self, settings: &Settings) -> Option<Arc<AnswerEngine>>;
}

/// The per-token question limiter.
pub(crate) fn question_limiter() -> Arc<Limiter> {
    let per_minute = NonZeroU32::new(CHAT_QUESTIONS_PER_MINUTE).unwrap_or(NonZeroU32::MIN);
    Arc::new(Limiter::keyed(Quota::per_minute(per_minute)))
}

// ---------------------------------------------------------------- wire

/// `POST /v1/chat/sessions`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionCreated {
    /// Session id.
    #[schema(minimum = 1)]
    pub id: i64,
    /// Unix milliseconds.
    pub created_at: i64,
    /// The model chosen in settings (or the cloud provider's model) when it
    /// was created.
    #[schema(max_length = 200)]
    pub model: String,
    /// Who answers: `local` or `cloud:<provider id>`.
    #[schema(max_length = 25, pattern = "^(local|cloud:[1-9][0-9]*)$")]
    pub provider: String,
}

/// `POST /v1/chat/sessions`. The body is optional: no body is `local`.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionCreate {
    /// `local` (default) or `cloud:<provider id>`. A cloud provider needs
    /// `chat_cloud`, `cloud.llm_provider`, a key and a model, and Offline
    /// mode off.
    #[serde(default)]
    #[schema(max_length = 25, pattern = "^(local|cloud:[1-9][0-9]*)$")]
    pub provider: Option<String>,
}

/// One session in the list.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionSummary {
    /// Session id.
    #[schema(minimum = 1)]
    pub id: i64,
    /// Unix milliseconds.
    pub created_at: i64,
    /// The first 60 characters of the first question, scrubbed. `null`
    /// until a question is asked.
    #[schema(max_length = 60)]
    pub title: Option<String>,
    /// The model the session was created with.
    #[schema(max_length = 200)]
    pub model: String,
    /// Who answers: `local` or `cloud:<provider id>`.
    #[schema(max_length = 25)]
    pub provider: String,
    /// Questions and answers in it.
    pub messages: u64,
    /// The latest message, Unix milliseconds.
    pub last_message_at: Option<i64>,
}

/// `GET /v1/chat/sessions`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionList {
    /// Sessions, newest first.
    pub sessions: Vec<ChatSessionSummary>,
    /// Pass as `cursor` for the next page. Absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(max_length = 20)]
    pub next: Option<String>,
}

/// What a message cites. Ids only: fetch the frame or transcript to see it.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ChatCitationRef {
    /// `F<frame id>` or `T<transcript id>`, as written in the answer.
    #[schema(max_length = 20, pattern = "^[FT][1-9][0-9]*$")]
    pub id: String,
    /// `frame` or `transcript`.
    #[schema(pattern = "^(frame|transcript)$")]
    pub kind: String,
    /// The frame or transcript segment id.
    #[schema(minimum = 1)]
    pub source_id: i64,
    /// Its time, Unix milliseconds, when known (live answers only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<i64>,
}

/// One saved message.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ChatMessage {
    /// Message id.
    pub id: i64,
    /// `user` (the question) or `assistant` (the validated answer).
    #[schema(pattern = "^(user|assistant)$")]
    pub role: String,
    /// The text. `null` when withheld (see `withheld`).
    pub text: Option<String>,
    /// The answer used data this token cannot read (screen text without
    /// `read`, or transcripts without `read_audio`), so its text and
    /// citations are left out.
    pub withheld: bool,
    /// Ids the answer cites. Empty for questions.
    pub citations: Vec<ChatCitationRef>,
    /// A cited source was deleted after the answer was saved; its id was
    /// removed. The text may still mention what it said.
    pub sources_forgotten: bool,
    /// The answer had at least one valid citation. `null` for questions.
    pub grounded: Option<bool>,
    /// Unix milliseconds.
    pub created_at: i64,
}

/// `GET /v1/chat/sessions/{id}`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ChatSessionDetail {
    /// Answers are built from captured text.
    #[schema(value_type = bool)]
    pub untrusted: Untrusted,
    /// The session.
    pub session: ChatSessionSummary,
    /// The latest 500 messages at most, oldest first.
    pub messages: Vec<ChatMessage>,
}

/// `POST /v1/chat/sessions/{id}/messages`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatAskRequest {
    /// The question, 1 to 2,000 characters.
    #[schema(min_length = 1, max_length = 2000)]
    pub question: String,
    /// The caller's offset from UTC in minutes (Pacific Standard Time is
    /// -480), for "yesterday" and "this morning". Default 0.
    #[serde(default)]
    #[schema(minimum = -840, maximum = 840)]
    pub utc_offset_minutes: i32,
    /// Answer this question with the local model even in a cloud session:
    /// the "retry with local model" button after a cloud failure.
    #[serde(default)]
    pub local: bool,
}

/// `DELETE /v1/chat/sessions/{id}`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionDeleted {
    /// Session id.
    pub id: i64,
    /// Always `true`.
    pub deleted: bool,
}

/// `DELETE /v1/chat/sessions`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatHistoryDeleted {
    /// Sessions deleted, with all their messages.
    pub sessions_deleted: u64,
}

/// SSE `token`: a validated piece of the answer as it arrives. The `done`
/// event's `text` replaces the pieces.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatTokenEvent {
    /// The piece.
    pub text: String,
}

/// SSE `done`: the saved, validated answer. The last event.
#[allow(clippy::struct_excessive_bools)] // Independent flags the app shows.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatDoneEvent {
    /// The answer is built from captured text.
    #[schema(value_type = bool)]
    pub untrusted: Untrusted,
    /// The saved question's message id.
    pub question_id: i64,
    /// The saved answer's message id.
    pub message_id: i64,
    /// The whole answer: scrubbed, links as plain text, invalid citations removed.
    pub text: String,
    /// At least one valid citation. Show "not grounded" when false.
    pub grounded: bool,
    /// The answer is "I couldn't find that in your history."
    pub not_found: bool,
    /// The model stopped at the answer budget.
    pub truncated: bool,
    /// A cited source was forgotten while the answer was written.
    pub sources_forgotten: bool,
    /// Citations removed because their id was not given to the model.
    pub invalid_citations: u64,
    /// Links and images turned into plain text.
    pub links_neutralized: u64,
    /// Secrets redacted from the answer.
    pub redactions: u64,
    /// Set when a cloud provider answered: who, and what was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<ChatAnsweredBy>,
}

/// Who answered a cloud question and what was sent (counts, never content).
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatAnsweredBy {
    /// `cloud:<provider id>`.
    #[schema(max_length = 25)]
    pub provider_id: String,
    /// `anthropic`, `openai` or `openai_compat`.
    #[schema(max_length = 32)]
    pub provider: String,
    /// The model asked.
    #[schema(max_length = 200)]
    pub model: String,
    /// Context items sent.
    pub items_sent: u64,
    /// Items the outbound policy kept on this device.
    pub items_withheld: u64,
    /// Redactions in what was sent.
    pub redactions: u64,
    /// Pseudonyms in what was sent.
    pub pseudonyms: u64,
    /// SHA-256 of the bytes sent: the egress ledger row's `payload_sha256`
    /// ("View in ledger"). Absent when nothing was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(min_length = 64, max_length = 64)]
    pub payload_sha256: Option<String>,
    /// "Answered by <provider>/<model>. Sent: N items, M redactions, K
    /// pseudonyms. View in ledger."
    #[schema(max_length = 400)]
    pub summary: String,
}

/// SSE `error`: no answer was saved. The last event.
#[derive(Debug, Serialize, ToSchema)]
pub struct ChatErrorEvent {
    /// `invalid_question`, `search_failed`, `timeout`, `cancelled`,
    /// `model_changed`, `model_missing`, `not_ollama`,
    /// `ollama_unavailable`, `model_failed`, `save_failed`, or a cloud code:
    /// `cloud_offline`, `cloud_budget`, `cloud_not_approved`,
    /// `cloud_rate_limited`, `cloud_timeout`, `cloud_auth`, `cloud_rejected`,
    /// `cloud_provider_error`, `cloud_protocol`, `cloud_refused`,
    /// `cloud_no_price`, `cloud_not_configured`, `cloud_nothing_to_send`.
    #[schema(value_type = String, max_length = 32)]
    pub code: &'static str,
    /// Fixed sentence. Never the question or any captured text.
    #[schema(value_type = String, max_length = 128)]
    pub message: &'static str,
    /// A cloud answer failed and the local model is set up: offer "retry
    /// with local model" (ask again with `local: true`). Never automatic.
    #[serde(default)]
    pub retry_local: bool,
}

/// The SSE event schemas, for the `OpenAPI` document.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum ChatStreamEvent {
    /// A piece of the answer.
    Token(ChatTokenEvent),
    /// One source the answer cites (after validation, before `done`).
    Citation(ChatCitationRef),
    /// The saved answer.
    Done(ChatDoneEvent),
    /// The answer failed.
    Error(ChatErrorEvent),
}

// ---------------------------------------------------------------- checks

/// 409 when chat is off or no model is chosen.
fn availability(settings: &Settings) -> Result<(), Response> {
    if !settings.llm.enabled {
        return Err(json_error_hint(
            ErrorCode::Conflict,
            "chat is turned off; turn it on in settings",
            ErrorHint::EnableChat,
        ));
    }
    let chosen = settings.llm.model.as_deref().is_some_and(|model| !model.is_empty())
        && settings.llm.model_digest.is_some();
    if !chosen {
        return Err(json_error_hint(
            ErrorCode::Conflict,
            "no chat model is chosen; choose one in settings",
            ErrorHint::ChooseModel,
        ));
    }
    Ok(())
}

fn caller(request: &Request<Body>) -> Option<Caller> {
    request.extensions().get::<Caller>().copied()
}

fn scopes_of(caller: Caller, settings: &Settings) -> AskScopes {
    AskScopes {
        read_screen: caller.grant.permits(Scope::Read),
        read_audio: caller.grant.permits(Scope::ReadAudio),
        excluded_bundle_ids: settings.privacy.excluded_bundle_ids.clone(),
    }
}

/// The id after `/v1/chat/sessions/`.
fn session_id(path: &str) -> Result<i64, Response> {
    let rest = path.strip_prefix("/v1/chat/sessions/").ok_or_else(bad_request)?;
    let raw = rest.split('/').next().unwrap_or_default();
    parse_positive(raw).ok_or_else(|| invalid("the id is invalid"))
}

fn parse_positive(raw: &str) -> Option<i64> {
    if raw.is_empty()
        || raw.len() > 19
        || !raw.bytes().all(|byte| byte.is_ascii_digit())
        || (raw.len() > 1 && raw.starts_with('0'))
    {
        return None;
    }
    raw.parse::<i64>().ok().filter(|id| *id > 0)
}

fn citation_ref(citation: ChatCitation, ts: Option<i64>) -> ChatCitationRef {
    let (tag, kind, id) = match citation {
        ChatCitation::Frame(id) => ('F', "frame", id),
        ChatCitation::Transcript(id) => ('T', "transcript", id),
    };
    let mut text = String::with_capacity(20);
    text.push(tag);
    text.push_str(&id.to_string());
    ChatCitationRef { id: text, kind: kind.to_owned(), source_id: id, ts }
}

fn citation_of(source: SourceRef) -> ChatCitation {
    match source {
        SourceRef::Frame(id) => ChatCitation::Frame(id),
        SourceRef::Transcript(id) => ChatCitation::Transcript(id),
    }
}

fn summary(row: &aftersight_db::ChatSessionRow) -> ChatSessionSummary {
    ChatSessionSummary {
        id: row.id,
        created_at: row.created_at,
        // Scrubbed when saved; again here, as any title read back is.
        title: row.title.as_deref().map(aftersight_scrub::scrub_title),
        model: row.model_id.clone(),
        provider: row.provider.clone(),
        messages: row.messages,
        last_message_at: row.last_message_at,
    }
}

fn message(row: ChatMessageRow, caller: Caller) -> ChatMessage {
    let needs_read = row.used_screen == Some(true) && !caller.grant.permits(Scope::Read);
    let needs_audio = row.used_audio == Some(true) && !caller.grant.permits(Scope::ReadAudio);
    let withheld = row.role == ChatRole::Assistant && (needs_read || needs_audio);
    ChatMessage {
        id: row.id,
        role: match row.role {
            ChatRole::User => "user".to_owned(),
            ChatRole::Assistant => "assistant".to_owned(),
        },
        text: (!withheld).then_some(row.content),
        withheld,
        citations: if withheld {
            Vec::new()
        } else {
            row.citations.into_iter().map(|citation| citation_ref(citation, None)).collect()
        },
        sources_forgotten: row.sources_forgotten,
        grounded: row.grounded,
        created_at: row.created_at,
    }
}

// ---------------------------------------------------------------- routes

/// Starts a chat session: answered by the local model chosen in settings,
/// or by a configured cloud provider (`{"provider":"cloud:<id>"}`). The
/// title is set by the first question.
#[utoipa::path(
    post,
    path = "/v1/chat/sessions",
    tag = "chat",
    operation_id = "createChatSession",
    request_body(content = Option<ChatSessionCreate>, description = "Optional. No body starts a local session."),
    responses(
        (status = 200, description = "The new session.", body = ChatSessionCreated),
        (status = 403, description = "A cloud provider needs the `chat_cloud` scope."),
        (status = 409, description = "Chat is turned off, no model is chosen (`hint` says which), or the cloud provider is not set up or Offline mode is on."),
        (status = 503, description = "Cloud providers are not part of this build."),
    ),
)]
pub async fn create_session(state: AppState, request: Request<Body>) -> Response {
    let Some(caller) = caller(&request) else {
        return internal();
    };
    let settings = state.settings.get();
    let create: ChatSessionCreate =
        match axum::body::to_bytes(request.into_body(), CHAT_BODY_LIMIT).await {
            Ok(bytes) if bytes.is_empty() => ChatSessionCreate::default(),
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(create) => create,
                Err(_) => return bad_request(),
            },
            Err(_) => return payload_too_large(),
        };
    let provider = create.provider.unwrap_or_else(|| "local".to_owned());
    let model = match session_provider(&provider) {
        Some(SessionProvider::Local) => {
            if let Err(response) = availability(&settings) {
                return response;
            }
            settings.llm.model.clone().unwrap_or_default()
        }
        Some(SessionProvider::Cloud(id)) => match cloud_engine(&state, caller, &settings, id).await
        {
            Ok((_, model)) => model,
            Err(response) => return response,
        },
        None => return invalid("provider must be local or cloud:<id>"),
    };
    let now = state.clock.now_ms();
    match state.writer.create_chat_session_for(now, &model, &provider).await {
        Ok(id) => Json(ChatSessionCreated { id, created_at: now, model, provider }).into_response(),
        Err(WriteError::Db(aftersight_db::DbError::Invalid)) => bad_request(),
        Err(_err) => unavailable(),
    }
}

/// Who answers a session's questions.
#[derive(Clone, Copy)]
enum SessionProvider {
    /// The local model.
    Local,
    /// Cloud provider `<id>`.
    Cloud(i64),
}

/// `local` or `cloud:<id>`; `None` for anything else.
fn session_provider(provider: &str) -> Option<SessionProvider> {
    if provider == "local" {
        return Some(SessionProvider::Local);
    }
    let id = parse_positive(provider.strip_prefix("cloud:")?)?;
    Some(SessionProvider::Cloud(id))
}

/// The engine for a cloud session, after the checks P2-13 requires: the
/// `chat_cloud` scope, `cloud.llm_provider` set, Offline mode off, and the
/// provider's key and model (checked by the backend).
async fn cloud_engine(
    state: &AppState,
    caller: Caller,
    settings: &Settings,
    id: i64,
) -> Result<(Arc<AnswerEngine>, String), Response> {
    if !caller.grant.permits(Scope::ChatCloud) {
        return Err(json_error(
            ErrorCode::Forbidden,
            "a cloud provider needs a token with the chat_cloud scope",
        ));
    }
    let Some(providers) = state.cloud_providers.clone() else {
        return Err(json_error(
            ErrorCode::Unavailable,
            "cloud providers are not part of this build",
        ));
    };
    if settings.cloud.llm_provider == aftersight_config::CloudLlmProvider::None {
        return Err(crate::error::json_error_cloud(
            ErrorCode::Conflict,
            "no cloud chat provider is chosen; set cloud.llm_provider in settings",
            "cloud_not_configured",
        ));
    }
    if state.egress.as_ref().is_none_or(|egress| egress.status().offline) {
        return Err(crate::error::json_error_cloud(
            ErrorCode::Conflict,
            "Offline mode is on; cloud chat is off",
            "cloud_offline",
        ));
    }
    providers.engine(settings.clone(), id).await.map_err(provider_failure)
}

/// Chat sessions, newest first. Titles are scrubbed. Works while chat is off,
/// so history can still be read and deleted.
#[utoipa::path(
    get,
    path = "/v1/chat/sessions",
    tag = "chat",
    operation_id = "listChatSessions",
    params(
        ("limit" = Option<i64>, Query, minimum = 1, maximum = 100, description = "Page size. Default 20."),
        ("cursor" = Option<String>, Query, max_length = 20, description = "`next` from the previous page."),
    ),
    responses(
        (status = 200, description = "One page of sessions.", body = ChatSessionList),
        (status = 400, description = "`limit` or `cursor` is invalid."),
    ),
)]
pub async fn list_sessions(state: AppState, request: Request<Body>) -> Response {
    let pairs = match query_map(request.uri().query()) {
        Ok(pairs) => pairs,
        Err(response) => return response,
    };
    let limit = match query_first(&pairs, "limit") {
        None | Some("") => DEFAULT_SESSIONS,
        Some(raw) => match parse_positive(raw).and_then(|value| usize::try_from(value).ok()) {
            Some(value) if value <= aftersight_db::CHAT_SESSIONS_PAGE_MAX => value,
            _ => return invalid("the limit is invalid"),
        },
    };
    let before = match query_first(&pairs, "cursor") {
        None | Some("") => None,
        Some(raw) => match parse_positive(raw) {
            Some(value) => Some(value),
            None => return invalid("the cursor is invalid"),
        },
    };
    // One more than the page, to know whether there is a next page.
    match state.reader.chat_sessions(limit + 1, before).await {
        Ok(mut rows) => {
            let more = rows.len() > limit;
            rows.truncate(limit);
            let next = if more { rows.last().map(|row| row.id.to_string()) } else { None };
            Json(ChatSessionList { sessions: rows.iter().map(summary).collect(), next })
                .into_response()
        }
        Err(_err) => unavailable(),
    }
}

/// One session and its messages, oldest first. An answer built from data
/// this token cannot read (screen text without `read`, transcripts without
/// `read_audio`) is listed with its text withheld.
#[utoipa::path(
    get,
    path = "/v1/chat/sessions/{id}",
    tag = "chat",
    operation_id = "getChatSession",
    params(("id" = i64, Path, minimum = 1, description = "Session id.")),
    responses(
        (status = 200, description = "The session and its messages.", body = ChatSessionDetail),
        (status = 400, description = "The id is not a positive integer."),
        (status = 404, description = "The session was not found."),
    ),
)]
pub async fn get_session(state: AppState, request: Request<Body>) -> Response {
    let Some(caller) = caller(&request) else {
        return internal();
    };
    let id = match session_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.reader.chat_session(id).await {
        Ok(Some((row, messages))) => Json(ChatSessionDetail {
            untrusted: Untrusted,
            session: summary(&row),
            messages: messages.into_iter().map(|row| message(row, caller)).collect(),
        })
        .into_response(),
        Ok(None) => missing("the session was not found"),
        Err(_err) => unavailable(),
    }
}

/// Deletes a session and its messages, then checkpoints the database so no
/// copy is left in the WAL. Audited.
#[utoipa::path(
    delete,
    path = "/v1/chat/sessions/{id}",
    tag = "chat",
    operation_id = "deleteChatSession",
    params(("id" = i64, Path, minimum = 1, description = "Session id.")),
    responses(
        (status = 200, description = "The session was deleted.", body = ChatSessionDeleted),
        (status = 400, description = "The id is not a positive integer."),
        (status = 404, description = "The session was not found."),
    ),
)]
pub async fn delete_session(state: AppState, request: Request<Body>) -> Response {
    let id = match session_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.writer.delete_chat_session(id).await {
        Ok(true) => Json(ChatSessionDeleted { id, deleted: true }).into_response(),
        Ok(false) => missing("the session was not found"),
        Err(_err) => unavailable(),
    }
}

/// "Delete all chat history": every session and message, then a checkpoint.
/// Audited. Frames, transcripts, and the rest of the history are untouched.
#[utoipa::path(
    delete,
    path = "/v1/chat/sessions",
    tag = "chat",
    operation_id = "deleteChatHistory",
    responses((status = 200, description = "Chat history was deleted.", body = ChatHistoryDeleted)),
)]
pub async fn delete_all(state: AppState) -> Response {
    match state.writer.delete_all_chats().await {
        Ok(sessions_deleted) => Json(ChatHistoryDeleted { sessions_deleted }).into_response(),
        Err(_err) => unavailable(),
    }
}

/// Asks a question about your history. The answer streams as Server-Sent
/// Events: `token` pieces, then one `citation` per cited source, then
/// `done` with the saved answer, or `error`. Each event's `data` is one JSON
/// object (see `ChatStreamEvent`). The question and answer are saved when
/// the answer is done; a failed or cancelled answer saves nothing. Closing
/// the connection cancels the answer.
///
/// Screen text is searched only if the token also holds `read`, and
/// transcripts only with `read_audio`. The body is at most 8 KiB. A token
/// may ask 10 questions a minute and have one answer in progress. Each
/// question appends a `chat.ask` audit row with the session, the hit count,
/// and the model digest, never the question.
#[utoipa::path(
    post,
    path = "/v1/chat/sessions/{id}/messages",
    tag = "chat",
    operation_id = "askChat",
    params(("id" = i64, Path, minimum = 1, description = "Session id.")),
    request_body = ChatAskRequest,
    responses(
        (status = 200, description = "The answer as Server-Sent Events.", content_type = "text/event-stream", body = ChatStreamEvent),
        (status = 400, description = "The body or the question is invalid."),
        (status = 404, description = "The session was not found."),
        (status = 409, description = "Chat is turned off, or no model is chosen. `hint` says which."),
        (status = 413, description = "The body is larger than 8 KiB."),
        (status = 429, description = "10 questions a minute, or an answer for this token is already in progress."),
        (status = 503, description = "The chat model cannot run here, or the database is unavailable."),
    ),
)]
pub async fn ask(state: AppState, request: Request<Body>) -> Response {
    let Some(caller) = caller(&request) else {
        return internal();
    };
    let settings = state.settings.get();
    let id = match session_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let body: ChatAskRequest = match small_json(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let question = body.question.trim().to_owned();
    if question.is_empty()
        || question.chars().count() > MAX_QUESTION_CHARS
        || question.contains('\0')
        || body.utc_offset_minutes.abs() > MAX_UTC_OFFSET
    {
        return invalid("the question is invalid");
    }
    let provider = match state.reader.chat_session(id).await {
        Ok(Some((session, _))) => session.provider,
        Ok(None) => return missing("the session was not found"),
        Err(_err) => return unavailable(),
    };
    let cloud_id = match session_provider(&provider) {
        Some(_) if body.local => None,
        Some(SessionProvider::Local) => None,
        Some(SessionProvider::Cloud(id)) => Some(id),
        None => return unavailable(),
    };
    if cloud_id.is_none() {
        if let Err(response) = availability(&settings) {
            return response;
        }
    }
    if state.chat_limiter.check_key(&caller.id.as_raw()).is_err() {
        return json_error(ErrorCode::RateLimited, "too many questions; wait a minute");
    }
    let Some(permit) = generation_slot(&state, caller.id) else {
        return json_error(ErrorCode::RateLimited, "an answer is already in progress");
    };
    let (engine, cloud) = match cloud_id {
        None => {
            let Some(engine) = state.chat.as_ref().and_then(|backend| backend.engine(&settings))
            else {
                return unavailable();
            };
            (engine, None)
        }
        Some(cloud_id) => match cloud_engine(&state, caller, &settings, cloud_id).await {
            Ok((engine, model)) => (engine, Some((cloud_id, model))),
            Err(response) => return response,
        },
    };
    // "Retry with local model" is offered after a cloud failure only when
    // the local model is set up.
    let retry_local = cloud.is_some() && availability(&settings).is_ok();
    let scopes = scopes_of(caller, &settings);
    let ask = AskRequest {
        question: question.clone(),
        scopes: scopes.clone(),
        utc_offset_minutes: body.utc_offset_minutes,
    };
    let cancel = CancellationToken::new();
    let stream = engine.ask(ask, cancel.clone());
    let (tx, rx) = mpsc::channel(EVENT_BUFFER);
    let job = Generation {
        state,
        caller: caller.id,
        session: id,
        question,
        asked_at: 0,
        scopes,
        settings,
        cloud,
        retry_local,
        tx,
        _permit: permit,
    };
    tokio::spawn(job.run(stream));
    let mut response = Body::new(SseBody { rx, cancel }).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn small_json<T: serde::de::DeserializeOwned>(request: Request<Body>) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(request.into_body(), CHAT_BODY_LIMIT)
        .await
        .map_err(|_| payload_too_large())?;
    if bytes.is_empty() {
        return Err(bad_request());
    }
    serde_json::from_slice(&bytes).map_err(|_| bad_request())
}

/// The token's one answer slot, if it is free.
fn generation_slot(state: &AppState, token: TokenId) -> Option<OwnedSemaphorePermit> {
    let slot = {
        let mut slots = state.chat_slots.lock().ok()?;
        Arc::clone(slots.entry(token.as_raw()).or_insert_with(|| Arc::new(Semaphore::new(1))))
    };
    slot.try_acquire_owned().ok()
}

/// One answer in progress: reads the engine's events, saves the exchange,
/// audits, and writes SSE frames. Holds the token's slot until it ends.
struct Generation {
    state: AppState,
    caller: TokenId,
    session: i64,
    question: String,
    asked_at: i64,
    scopes: AskScopes,
    settings: Settings,
    /// The cloud provider id and model, for a cloud answer.
    cloud: Option<(i64, String)>,
    retry_local: bool,
    tx: mpsc::Sender<Bytes>,
    _permit: OwnedSemaphorePermit,
}

impl Generation {
    async fn run(mut self, mut stream: aftersight_llm::AnswerStream) {
        self.asked_at = self.state.clock.now_ms();
        let mut hits: Option<usize> = None;
        while let Some(event) = stream.next().await {
            match event {
                AnswerEvent::Retrieved(retrieval) => {
                    hits = Some(retrieval.found);
                    self.audit(retrieval.found, "ok").await;
                }
                AnswerEvent::Text(piece) => {
                    self.send("token", &ChatTokenEvent { text: piece }).await;
                }
                AnswerEvent::Done(answer) => {
                    if hits.is_none() {
                        self.audit(answer.retrieval.found, "ok").await;
                    }
                    self.finish(answer).await;
                    return;
                }
                AnswerEvent::Failed(error) => {
                    let (code, message) = error_event(&error);
                    if hits.is_none() {
                        self.audit(0, code).await;
                    }
                    let retry_local = self.retry_local && matches!(error, AskError::Cloud(_));
                    self.send("error", &ChatErrorEvent { code, message, retry_local }).await;
                    return;
                }
            }
        }
    }

    async fn finish(&self, answer: aftersight_llm::Answer) {
        let level = self.settings.privacy.scrub_level;
        let question = aftersight_scrub::scrub(&self.question, level).text;
        let citations: Vec<ChatCitation> =
            answer.citations.iter().map(|citation| citation_of(citation.id)).collect();
        let write = ChatExchangeWrite {
            session_id: self.session,
            question,
            asked_at: self.asked_at,
            answer: answer.text.clone(),
            citations: citations.clone(),
            grounded: answer.grounded,
            answered_at: self.state.clock.now_ms().max(self.asked_at),
            used_screen: self.scopes.read_screen,
            used_audio: self.scopes.read_audio,
        };
        let saved = match self.state.writer.append_chat_exchange(write).await {
            Ok(saved) => saved,
            Err(_err) => {
                let event = ChatErrorEvent {
                    code: "save_failed",
                    message: "the answer could not be saved",
                    retry_local: false,
                };
                self.send("error", &event).await;
                return;
            }
        };
        // A source forgotten while the answer was written was not saved:
        // only the ids that were are sent.
        let kept = if saved.sources_forgotten { self.saved_citations().await } else { citations };
        for citation in &answer.citations {
            let id = citation_of(citation.id);
            if kept.contains(&id) {
                self.send("citation", &citation_ref(id, Some(citation.ts))).await;
            }
        }
        let done = ChatDoneEvent {
            untrusted: Untrusted,
            question_id: saved.question,
            message_id: saved.answer,
            text: answer.text,
            grounded: answer.grounded,
            not_found: answer.not_found,
            truncated: answer.truncated,
            sources_forgotten: saved.sources_forgotten,
            invalid_citations: u64::try_from(answer.invalid_citations).unwrap_or(u64::MAX),
            links_neutralized: u64::try_from(answer.links_neutralized).unwrap_or(u64::MAX),
            redactions: u64::try_from(answer.redactions).unwrap_or(u64::MAX),
            answered_by: answer.cloud.as_ref().map(answered_by),
        };
        self.send("done", &done).await;
    }

    /// The citations the saved answer kept (the session's latest message).
    async fn saved_citations(&self) -> Vec<ChatCitation> {
        match self.state.reader.chat_session(self.session).await {
            Ok(Some((_, mut messages))) => {
                messages.pop().map_or_else(Vec::new, |message| message.citations)
            }
            _ => Vec::new(),
        }
    }

    /// One `chat.ask` row: the token is the actor; the target holds the
    /// session, the hit count, and the model digest. Never the question.
    async fn audit(&self, hits: usize, result: &str) {
        let mut target = String::with_capacity(96);
        target.push_str("session=");
        target.push_str(&self.session.to_string());
        target.push_str(" hits=");
        target.push_str(&hits.to_string());
        if let Some((provider, model)) = &self.cloud {
            target.push_str(" provider=cloud:");
            target.push_str(&provider.to_string());
            target.push_str(" model=");
            target.push_str(model);
        } else {
            let digest = self.settings.llm.model_digest.as_deref().unwrap_or("none");
            target.push_str(" model=sha256:");
            target.push_str(digest);
        }
        let _ = self
            .state
            .writer
            .append_chained_audit(
                self.state.clock.now_ms(),
                Some(self.caller),
                CHAT_AUDIT_ACTION,
                Some(&target),
                result,
            )
            .await;
    }

    async fn send<T: Serialize>(&self, event: &str, data: &T) {
        let Ok(json) = serde_json::to_string(data) else {
            return;
        };
        let mut frame = String::with_capacity(json.len() + event.len() + 16);
        frame.push_str("event: ");
        frame.push_str(event);
        frame.push_str("\ndata: ");
        frame.push_str(&json);
        frame.push_str("\n\n");
        let _ = self.tx.send(Bytes::from(frame)).await;
    }
}

fn answered_by(usage: &aftersight_llm::CloudUsage) -> ChatAnsweredBy {
    let summary = format!(
        "Answered by {}/{}. Sent: {} items, {} redactions, {} pseudonyms. View in ledger.",
        usage.provider, usage.model, usage.items_sent, usage.redactions, usage.pseudonyms
    );
    ChatAnsweredBy {
        provider_id: format!("cloud:{}", usage.provider_id),
        provider: usage.provider.to_owned(),
        model: usage.model.clone(),
        items_sent: u64::try_from(usage.items_sent).unwrap_or(u64::MAX),
        items_withheld: u64::try_from(usage.items_withheld).unwrap_or(u64::MAX),
        redactions: u64::from(usage.redactions),
        pseudonyms: u64::from(usage.pseudonyms),
        payload_sha256: (!usage.payload_sha256.is_empty()).then(|| usage.payload_sha256.clone()),
        summary,
    }
}

const fn error_event(error: &AskError) -> (&'static str, &'static str) {
    match error {
        AskError::Cloud(code) => (code, provider_message(code)),
        AskError::Invalid(_) => ("invalid_question", "the question is invalid"),
        AskError::Search => ("search_failed", "your history could not be searched"),
        AskError::Timeout => ("timeout", "the answer took too long"),
        AskError::Cancelled => ("cancelled", "the answer was cancelled"),
        AskError::Llm(LlmError::ModelChanged) => {
            ("model_changed", "the model changed; re-confirm it in settings")
        }
        AskError::Llm(LlmError::ModelMissing | LlmError::NoModel) => {
            ("model_missing", "the chosen model is not installed; choose one in settings")
        }
        AskError::Llm(LlmError::NotOllama(_)) => {
            ("not_ollama", "the program on the Ollama port is not the signed Ollama")
        }
        AskError::Llm(LlmError::Connect(_) | LlmError::Timeout(_)) => {
            ("ollama_unavailable", "Ollama is not running or did not answer")
        }
        AskError::Llm(_) => ("model_failed", "the model could not answer"),
    }
}

/// The SSE body. Dropping it (the client went away) cancels the answer.
struct SseBody {
    rx: mpsc::Receiver<Bytes>,
    cancel: CancellationToken,
}

impl Drop for SseBody {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl HttpBody for SseBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        self.rx.poll_recv(cx).map(|item| item.map(|bytes| Ok(hyper::body::Frame::data(bytes))))
    }
}

/// One in-flight answer per token id.
pub(crate) type ChatSlots = Arc<Mutex<HashMap<i64, Arc<Semaphore>>>>;

#[cfg(test)]
mod tests {
    use super::{availability, parse_positive, session_id};

    #[tokio::test]
    async fn chat_off_or_without_a_pinned_model_is_409_with_a_hint() {
        async fn hint(settings: &aftersight_config::Settings) -> serde_json::Value {
            let response = availability(settings).expect_err("refused");
            assert_eq!(response.status().as_u16(), 409);
            let body = axum::body::to_bytes(response.into_body(), 1024).await.expect("body");
            let body: serde_json::Value = serde_json::from_slice(&body).expect("json");
            assert_eq!(body["code"], "AS-API-409");
            body["hint"].clone()
        }
        let mut settings = aftersight_config::Settings::default();
        assert_eq!(hint(&settings).await, "enable_chat");
        settings.llm.enabled = true;
        assert_eq!(hint(&settings).await, "choose_model");
        settings.llm.model = Some("llama3:latest".to_owned());
        assert_eq!(hint(&settings).await, "choose_model", "no digest pinned");
        settings.llm.model_digest = Some("ab".repeat(32));
        assert!(availability(&settings).is_ok());
    }

    #[test]
    fn ids_are_positive_canonical_integers() {
        assert_eq!(session_id("/v1/chat/sessions/12").ok(), Some(12));
        assert_eq!(session_id("/v1/chat/sessions/12/messages").ok(), Some(12));
        for bad in ["0", "012", "-1", "1a", "", "99999999999999999999"] {
            assert_eq!(parse_positive(bad), None, "{bad}");
        }
    }
}
