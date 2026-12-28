//! "Ask your history" (Prompt 20).
//!
//! ```text
//! question
//!   -> time phrases, parsed without a model        (timeparse)
//!   -> the named meeting's time, with read_audio    (history)
//!   -> hybrid search with the caller's scopes       (history, Prompt 17)
//!   -> rerank by score and recency
//!   -> untrusted blocks within the token budget     (context)
//!   -> the model, under the fixed system prompt     (prompt)
//!   -> citations checked, links made plain, scrubbed (validate)
//! ```
//!
//! [`AnswerEngine::ask`] streams [`AnswerEvent`]s: what was retrieved, the
//! answer in validated pieces as it arrives, then the whole answer,
//! validated again as one text. The pieces are for showing progress; the
//! final [`Answer`] replaces them and is the only form to store.
//!
//! Budgets: [`MAX_RETRIEVAL_ROUNDS`] (Phase 1 runs one), 8k context tokens
//! by default, at most [`MAX_ANSWER_TOKENS`], and [`TOTAL_TIMEOUT`] for the
//! whole answer. With nothing retrieved the model is not called: the answer
//! is the fixed "not found" line.
//!
//! Nothing here logs the question, the context or the answer; events carry
//! counts. [`Debug`] of every type prints lengths and ids only.

#[cfg(feature = "cloud-providers")]
mod cloud;
mod context;
mod history;
mod prompt;
pub mod testing;
mod timeparse;
mod validate;

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use aftersight_config::ScrubLevel;
use aftersight_core::Clock;
use aftersight_db::{HitSource, HybridHit, HybridQuery, SearchSources};
use futures_core::Stream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "cloud-providers")]
pub use cloud::CloudChat;
pub use context::{
    build_context, escape_text, estimate_tokens, invisible, normalize, BuiltContext, ContextHit,
    ContextLimits, SourceRef, PER_HIT_TOKENS,
};
pub use history::{DbHistory, HistorySource};
pub use prompt::{user_message, NOT_FOUND, PROMPT_VERSION, SYSTEM_PROMPT};
pub use timeparse::{
    format_local, parse_question, ParsedQuestion, TimeContext, TimeRange, DAY_MS,
    MAX_UTC_OFFSET_MINUTES,
};
pub use validate::{validate_answer, Validated};

use crate::error::LlmError;
use crate::provider::LlmProvider;
use crate::types::{FinishReason, GenerateRequest, Message, Token};

/// The prompt version of a cloud answer.
#[cfg(feature = "cloud-providers")]
const CLOUD_PROMPT: &str = crate::cloud::CLOUD_PROMPT_VERSION;
#[cfg(not(feature = "cloud-providers"))]
const CLOUD_PROMPT: &str = PROMPT_VERSION;

/// Retrieval rounds at most. Phase 1 runs one; later rounds page further.
pub const MAX_RETRIEVAL_ROUNDS: u8 = 3;
/// Answer tokens at most.
pub const MAX_ANSWER_TOKENS: u32 = 1_024;
/// Context tokens by default: system prompt, blocks, question and answer.
pub const DEFAULT_CONTEXT_TOKENS: usize = 8_192;
/// The whole answer, retrieval included.
pub const TOTAL_TIMEOUT: Duration = Duration::from_mins(1);
/// The longest question.
pub const MAX_QUESTION_CHARS: usize = 2_000;
/// The search text sent to the hybrid search (its sanitizer allows 512).
const MAX_SEARCH_CHARS: usize = 480;
/// Words of search text at most.
const MAX_SEARCH_WORDS: usize = 24;
/// Tokens kept free for message framing.
const FRAMING_TOKENS: usize = 64;
/// A piece of a streamed answer is shown at a line break, or at a space
/// once it is this long (outside brackets), or at [`PIECE_MAX`].
const PIECE_SOFT: usize = 512;
const PIECE_MAX: usize = 4_096;

/// The engine's limits and weights.
#[derive(Clone, Debug, PartialEq)]
pub struct AskConfig {
    /// Context window to plan for, in estimated tokens.
    pub max_context_tokens: usize,
    /// Answer tokens, 1 through [`MAX_ANSWER_TOKENS`].
    pub answer_tokens: u32,
    /// Blocks at most.
    pub max_hits: usize,
    /// Characters of one hit at most.
    pub per_hit_chars: usize,
    /// Estimated tokens of one hit's escaped text at most.
    pub per_hit_tokens: usize,
    /// Hits asked of each search round.
    pub search_limit: i64,
    /// Retrieval rounds, 1 through [`MAX_RETRIEVAL_ROUNDS`].
    pub rounds: u8,
    /// The whole answer.
    pub total_timeout: Duration,
    /// Model temperature.
    pub temperature: f32,
    /// The scrub level for the context and the answer.
    pub scrub_level: ScrubLevel,
    /// Weight of recency against search score, 0 through 1.
    pub recency_weight: f64,
    /// Age at which recency counts half.
    pub recency_half_life: Duration,
    /// How far back a named meeting is looked for without a time phrase.
    pub meeting_lookback: Duration,
}

impl Default for AskConfig {
    fn default() -> Self {
        Self {
            max_context_tokens: DEFAULT_CONTEXT_TOKENS,
            answer_tokens: MAX_ANSWER_TOKENS,
            max_hits: 12,
            per_hit_chars: 1_500,
            per_hit_tokens: PER_HIT_TOKENS,
            search_limit: 40,
            rounds: 1,
            total_timeout: TOTAL_TIMEOUT,
            temperature: 0.2,
            scrub_level: ScrubLevel::Strict,
            recency_weight: 0.3,
            recency_half_life: Duration::from_hours(24 * 7),
            meeting_lookback: Duration::from_hours(24 * 90),
        }
    }
}

impl AskConfig {
    /// Checks the limits.
    ///
    /// # Errors
    ///
    /// [`AskError::Invalid`] naming the first value out of range.
    pub fn validate(&self) -> Result<(), AskError> {
        let fail = |what| Err(AskError::Invalid(what));
        if !(1..=MAX_ANSWER_TOKENS).contains(&self.answer_tokens) {
            return fail("answer_tokens");
        }
        let floor = usize::try_from(self.answer_tokens).unwrap_or(usize::MAX) + 1_024;
        if !(floor..=131_072).contains(&self.max_context_tokens) {
            return fail("max_context_tokens");
        }
        if !(1..=MAX_RETRIEVAL_ROUNDS).contains(&self.rounds) {
            return fail("rounds");
        }
        if !(1..=50).contains(&self.max_hits) || !(100..=20_000).contains(&self.per_hit_chars) {
            return fail("max_hits or per_hit_chars");
        }
        if !(100..=PER_HIT_TOKENS).contains(&self.per_hit_tokens) {
            return fail("per_hit_tokens");
        }
        if !(1..=aftersight_db::HYBRID_PAGE_MAX).contains(&self.search_limit) {
            return fail("search_limit");
        }
        if self.total_timeout.is_zero() || self.total_timeout > TOTAL_TIMEOUT {
            return fail("total_timeout");
        }
        if !(0.0..=2.0).contains(&self.temperature)
            || !(0.0..=1.0).contains(&self.recency_weight)
            || self.recency_half_life.is_zero()
        {
            return fail("temperature or recency");
        }
        Ok(())
    }
}

/// What the caller may read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AskScopes {
    /// Screen text may be searched (the caller holds `read`, ADR 0026).
    /// Without it no frame is retrieved or cited.
    pub read_screen: bool,
    /// Transcripts and meetings may be searched (ADR 0026). Without it the
    /// answer uses screen text only and says nothing about meetings.
    pub read_audio: bool,
    /// Apps whose frames are left out.
    pub excluded_bundle_ids: Vec<String>,
}

/// One question. [`Debug`] leaves out the question.
#[derive(Clone)]
pub struct AskRequest {
    /// The user's question.
    pub question: String,
    /// What the caller may read.
    pub scopes: AskScopes,
    /// The user's UTC offset now, in minutes.
    pub utc_offset_minutes: i32,
}

impl std::fmt::Debug for AskRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AskRequest")
            .field("question_chars", &self.question.chars().count())
            .field("scopes", &self.scopes)
            .field("utc_offset_minutes", &self.utc_offset_minutes)
            .finish()
    }
}

/// Whether a meeting named in the question was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeetingMatch {
    /// None was named, or the caller cannot read audio.
    NotAsked,
    /// Found: the search is limited to its time.
    Found,
    /// Named but not found: the search is not limited by it.
    NotFound,
}

/// What retrieval found. Counts only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Retrieval {
    /// The time searched.
    pub range: Option<TimeRange>,
    /// The meeting named in the question.
    pub meeting: MeetingMatch,
    /// Hits the search returned, after scopes.
    pub found: usize,
    /// Hits given to the model.
    pub used: usize,
    /// Hits left out for the budget.
    pub dropped: usize,
    /// The search ran keyword-only.
    pub degraded: bool,
    /// Rounds run.
    pub rounds: u8,
    /// Estimated tokens of the blocks.
    pub context_tokens: usize,
}

/// A source the answer cites.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Citation {
    /// `F123` or `T456`.
    pub id: SourceRef,
    /// Its time, Unix milliseconds.
    pub ts: i64,
}

/// What a cloud answer sent (P2-13): shown as "Answered by
/// <provider>/<model>. Sent: N items, M redactions, K pseudonyms." The hash
/// finds the request in the egress ledger. Counts and ids only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudUsage {
    /// `cloud_providers.id`.
    pub provider_id: i64,
    /// `anthropic`, `openai` or `openai_compat`.
    pub provider: &'static str,
    /// The model asked.
    pub model: String,
    /// Context items sent.
    pub items_sent: usize,
    /// Items kept on the device by the outbound policy.
    pub items_withheld: usize,
    /// Redactions in what was sent.
    pub redactions: u32,
    /// Pseudonyms in what was sent.
    pub pseudonyms: u32,
    /// Bytes sent.
    pub bytes_sent: usize,
    /// Lowercase hex SHA-256 of the bytes sent (the ledger's
    /// `payload_sha256`); empty when nothing was sent.
    pub payload_sha256: String,
}

/// The validated answer. [`Debug`] leaves out the text.
#[derive(Clone, PartialEq, Eq)]
pub struct Answer {
    /// The answer, scrubbed, with links as plain text.
    pub text: String,
    /// Valid citations, in order of first use.
    pub citations: Vec<Citation>,
    /// At least one valid citation; without one, show "not grounded".
    pub grounded: bool,
    /// The answer is the "not found" line.
    pub not_found: bool,
    /// Citations removed because their id was not given to the model.
    pub invalid_citations: usize,
    /// Links and images made plain text.
    pub links_neutralized: usize,
    /// Redactions in the answer.
    pub redactions: usize,
    /// The model stopped at the answer budget.
    pub truncated: bool,
    /// The system prompt version.
    pub prompt_version: &'static str,
    /// What was retrieved.
    pub retrieval: Retrieval,
    /// Set when a cloud provider answered.
    pub cloud: Option<CloudUsage>,
}

impl std::fmt::Debug for Answer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Answer")
            .field("len", &self.text.len())
            .field("citations", &self.citations)
            .field("grounded", &self.grounded)
            .field("not_found", &self.not_found)
            .field("invalid_citations", &self.invalid_citations)
            .field("links_neutralized", &self.links_neutralized)
            .field("redactions", &self.redactions)
            .field("truncated", &self.truncated)
            .field("prompt_version", &self.prompt_version)
            .field("retrieval", &self.retrieval)
            .field("cloud", &self.cloud)
            .finish()
    }
}

/// Why there is no answer.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AskError {
    /// A value out of range.
    #[error("invalid {0}")]
    Invalid(&'static str),
    /// The history could not be searched.
    #[error("the history could not be searched")]
    Search,
    /// The model failed.
    #[error(transparent)]
    Llm(#[from] LlmError),
    /// Past the total timeout.
    #[error("the answer took too long")]
    Timeout,
    /// The caller cancelled.
    #[error("cancelled")]
    Cancelled,
    /// A cloud provider failed or the request was refused; the stable code
    /// (`cloud_budget`, `cloud_rate_limited`, ...). Never retried with
    /// another provider.
    #[error("the cloud answer failed: {0}")]
    Cloud(&'static str),
}

/// One step of an answer. [`Debug`] leaves out text.
#[derive(Clone, PartialEq, Eq)]
pub enum AnswerEvent {
    /// What was retrieved, before the model starts.
    Retrieved(Retrieval),
    /// A validated piece of the answer, as it arrives.
    Text(String),
    /// The whole answer, validated as one text. The last event.
    Done(Answer),
    /// No answer. The last event.
    Failed(AskError),
}

impl std::fmt::Debug for AnswerEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retrieved(retrieval) => {
                formatter.debug_tuple("Retrieved").field(retrieval).finish()
            }
            Self::Text(text) => write!(formatter, "Text({} bytes)", text.len()),
            Self::Done(answer) => formatter.debug_tuple("Done").field(answer).finish(),
            Self::Failed(error) => formatter.debug_tuple("Failed").field(error).finish(),
        }
    }
}

/// The events of one answer. Dropping it stops the answer.
pub struct AnswerStream {
    rx: mpsc::Receiver<AnswerEvent>,
}

impl Stream for AnswerStream {
    type Item = AnswerEvent;
    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(context)
    }
}

impl AnswerStream {
    /// The next event, or `None` after the last.
    pub async fn next(&mut self) -> Option<AnswerEvent> {
        self.rx.recv().await
    }

    /// Every event, to the end.
    pub async fn collect(mut self) -> Vec<AnswerEvent> {
        let mut events = Vec::new();
        while let Some(event) = self.rx.recv().await {
            events.push(event);
        }
        events
    }
}

/// Who generates the answer.
enum Generator {
    /// The local model.
    Local(Arc<dyn LlmProvider>),
    /// A cloud provider, through the outbound pipeline and the broker.
    #[cfg(feature = "cloud-providers")]
    Cloud(Arc<CloudChat>),
}

/// Answers questions from the history.
pub struct AnswerEngine {
    generator: Generator,
    history: Arc<dyn HistorySource>,
    clock: Arc<dyn Clock>,
    config: AskConfig,
}

impl std::fmt::Debug for AnswerEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AnswerEngine").field("config", &self.config).finish_non_exhaustive()
    }
}

impl AnswerEngine {
    /// An engine over `history`, answering with `provider` (wrap it in
    /// [`crate::Governed`] so background ML yields while it runs).
    ///
    /// # Errors
    ///
    /// [`AskError::Invalid`] for a config out of range.
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        history: Arc<dyn HistorySource>,
        clock: Arc<dyn Clock>,
        config: AskConfig,
    ) -> Result<Self, AskError> {
        config.validate()?;
        Ok(Self { generator: Generator::Local(provider), history, clock, config })
    }

    /// An engine that answers with a cloud provider (P2-13). Retrieval and
    /// validation are the same as the local engine's.
    ///
    /// # Errors
    ///
    /// [`AskError::Invalid`] for a config out of range.
    #[cfg(feature = "cloud-providers")]
    pub fn cloud(
        chat: Arc<CloudChat>,
        history: Arc<dyn HistorySource>,
        clock: Arc<dyn Clock>,
        config: AskConfig,
    ) -> Result<Self, AskError> {
        config.validate()?;
        Ok(Self { generator: Generator::Cloud(chat), history, clock, config })
    }

    /// True when a cloud provider answers.
    #[must_use]
    pub const fn is_cloud(&self) -> bool {
        match self.generator {
            Generator::Local(_) => false,
            #[cfg(feature = "cloud-providers")]
            Generator::Cloud(_) => true,
        }
    }

    /// The limits in use.
    #[must_use]
    pub const fn config(&self) -> &AskConfig {
        &self.config
    }

    /// Answers `request`. Cancelling `cancel`, dropping the stream, or the
    /// total timeout stops retrieval and closes the model's stream.
    #[must_use]
    pub fn ask(self: &Arc<Self>, request: AskRequest, cancel: CancellationToken) -> AnswerStream {
        let (tx, rx) = mpsc::channel(32);
        let engine = Arc::clone(self);
        tokio::spawn(async move { engine.drive(request, cancel, tx).await });
        AnswerStream { rx }
    }

    async fn drive(
        &self,
        request: AskRequest,
        cancel: CancellationToken,
        tx: mpsc::Sender<AnswerEvent>,
    ) {
        let inner = cancel.child_token();
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(AskError::Cancelled),
            () = tx.closed() => Err(AskError::Cancelled),
            () = tokio::time::sleep(self.config.total_timeout) => Err(AskError::Timeout),
            outcome = self.run(&request, inner.clone(), &tx) => outcome,
        };
        inner.cancel();
        let last = match outcome {
            Ok(answer) => {
                tracing::debug!(
                    used = answer.retrieval.used,
                    citations = answer.citations.len(),
                    grounded = answer.grounded,
                    invalid_citations = answer.invalid_citations,
                    links_neutralized = answer.links_neutralized,
                    "answer done"
                );
                AnswerEvent::Done(answer)
            }
            Err(error) => {
                tracing::debug!(error = %error, "answer failed");
                AnswerEvent::Failed(error)
            }
        };
        let _ = tx.send(last).await;
    }

    // One question, start to end: retrieval, then the local or cloud model.
    #[allow(clippy::too_many_lines)]
    async fn run(
        &self,
        request: &AskRequest,
        cancel: CancellationToken,
        tx: &mpsc::Sender<AnswerEvent>,
    ) -> Result<Answer, AskError> {
        let question = request.question.trim();
        if question.is_empty()
            || question.chars().count() > MAX_QUESTION_CHARS
            || question.contains('\0')
        {
            return Err(AskError::Invalid("question"));
        }
        if request.utc_offset_minutes.abs() > MAX_UTC_OFFSET_MINUTES {
            return Err(AskError::Invalid("utc_offset_minutes"));
        }
        let now = self.clock.now_ms();
        let offset = request.utc_offset_minutes;
        let parsed =
            parse_question(question, TimeContext { now_ms: now, utc_offset_minutes: offset });
        let mut range = parsed.range;
        let mut meeting = MeetingMatch::NotAsked;
        if let (Some(name), true) = (&parsed.meeting, request.scopes.read_audio) {
            let lookback =
                i64::try_from(self.config.meeting_lookback.as_millis()).unwrap_or(i64::MAX);
            let window =
                range.unwrap_or(TimeRange { from: now.saturating_sub(lookback), to: now + 1 });
            match self.find_meeting(name, window, now).await? {
                Some(found) => {
                    range = Some(found);
                    meeting = MeetingMatch::Found;
                }
                None => meeting = MeetingMatch::NotFound,
            }
        }

        let (hits, degraded, rounds) =
            self.retrieve(&parsed, question, range, &request.scopes).await?;
        let found = hits.len();
        // App ids, for the cloud outbound policy (`cloud.local_only_bundle_ids`).
        let bundles: HashMap<SourceRef, String> = hits
            .iter()
            .filter(|hit| hit.source == HitSource::Frame)
            .filter_map(|hit| Some((SourceRef::Frame(hit.id), hit.bundle_id.clone()?)))
            .collect();
        let candidates = self.context_hits(hits, &request.scopes).await?;
        let times: HashMap<SourceRef, i64> =
            candidates.iter().map(|hit| (hit.source, hit.ts)).collect();
        let fixed = estimate_tokens(SYSTEM_PROMPT)
            + estimate_tokens(&user_message(
                question,
                &BuiltContext::default(),
                now,
                offset,
                range,
            ))
            + FRAMING_TOKENS;
        let answer_tokens = usize::try_from(self.config.answer_tokens).unwrap_or(usize::MAX);
        let budget = self.config.max_context_tokens.saturating_sub(answer_tokens + fixed);
        let context = build_context(
            &candidates,
            ContextLimits {
                budget_tokens: budget,
                max_hits: self.config.max_hits,
                per_hit_chars: self.config.per_hit_chars,
                per_hit_tokens: self.config.per_hit_tokens,
                scrub_level: self.config.scrub_level,
                utc_offset_minutes: offset,
            },
        );
        let retrieval = Retrieval {
            range,
            meeting,
            found,
            used: context.ids.len(),
            dropped: context.dropped,
            degraded,
            rounds,
            context_tokens: context.tokens,
        };
        tracing::debug!(
            found,
            used = retrieval.used,
            dropped = retrieval.dropped,
            rounds,
            degraded,
            context_tokens = context.tokens,
            "answer retrieval"
        );
        let _ = tx.send(AnswerEvent::Retrieved(retrieval.clone())).await;

        let provided: HashSet<SourceRef> = context.ids.iter().copied().collect();
        if provided.is_empty() {
            let _ = tx.send(AnswerEvent::Text(NOT_FOUND.to_owned())).await;
            return Ok(self.answer(NOT_FOUND, &provided, &times, false, retrieval, None));
        }
        let model = match &self.generator {
            Generator::Local(local) => Arc::clone(local),
            #[cfg(feature = "cloud-providers")]
            Generator::Cloud(chat) => {
                let input = cloud::CloudInput {
                    question,
                    candidates: &candidates,
                    ids: &context.ids,
                    bundles: &bundles,
                    now,
                    offset,
                    range,
                    read_audio: request.scopes.read_audio,
                };
                let output = self.generate_cloud(chat, input, cancel, tx).await?;
                if output.nothing_sent {
                    let _ = tx.send(AnswerEvent::Text(NOT_FOUND.to_owned())).await;
                }
                let provided = if output.nothing_sent { HashSet::new() } else { provided };
                return Ok(self.answer(
                    &output.raw,
                    &provided,
                    &times,
                    output.truncated,
                    retrieval,
                    Some(output.usage),
                ));
            }
        };
        #[cfg(not(feature = "cloud-providers"))]
        let _ = &bundles;
        let message = user_message(question, &context, now, offset, range);
        let (raw, truncated) = self.generate(&model, message, &provided, cancel, tx).await?;
        Ok(self.answer(&raw, &provided, &times, truncated, retrieval, None))
    }

    /// The model's answer to `message`, shown in validated pieces as it
    /// arrives; the raw text and whether it hit the answer budget.
    async fn generate(
        &self,
        model: &Arc<dyn LlmProvider>,
        message: String,
        provided: &HashSet<SourceRef>,
        cancel: CancellationToken,
        tx: &mpsc::Sender<AnswerEvent>,
    ) -> Result<(String, bool), AskError> {
        let generate = GenerateRequest {
            system: Some(SYSTEM_PROMPT.to_owned()),
            messages: vec![Message::user(message)],
            max_tokens: self.config.answer_tokens,
            temperature: self.config.temperature,
            stop: Vec::new(),
            // The budget the context was planned for: without it Ollama
            // runs its default window and cuts the prompt from the front.
            context_tokens: u32::try_from(self.config.max_context_tokens).ok(),
        };
        let mut stream = model.generate_stream(generate, cancel).await?;
        let mut raw = String::new();
        let mut pieces = Pieces::default();
        let mut truncated = false;
        while let Some(item) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            match item? {
                Token::Text(text) => {
                    raw.push_str(&text);
                    for piece in pieces.push(&text) {
                        self.show(tx, &piece, provided).await;
                    }
                }
                Token::Done(finish) => {
                    truncated = finish.reason == FinishReason::Length;
                    break;
                }
            }
        }
        drop(stream);
        if let Some(piece) = pieces.finish() {
            self.show(tx, &piece, provided).await;
        }
        Ok((raw, truncated))
    }

    async fn show(
        &self,
        tx: &mpsc::Sender<AnswerEvent>,
        piece: &str,
        provided: &HashSet<SourceRef>,
    ) {
        let validated = validate_answer(piece, provided, self.config.scrub_level);
        if !validated.text.trim().is_empty() {
            let _ = tx.send(AnswerEvent::Text(validated.text)).await;
        }
    }

    fn answer(
        &self,
        raw: &str,
        provided: &HashSet<SourceRef>,
        times: &HashMap<SourceRef, i64>,
        truncated: bool,
        retrieval: Retrieval,
        cloud: Option<CloudUsage>,
    ) -> Answer {
        let validated = validate_answer(raw, provided, self.config.scrub_level);
        let grounded = validated.grounded();
        let not_found = validated.not_found();
        Answer {
            citations: validated
                .citations
                .iter()
                .map(|id| Citation { id: *id, ts: times.get(id).copied().unwrap_or_default() })
                .collect(),
            text: validated.text,
            grounded,
            not_found,
            invalid_citations: validated.invalid_citations,
            links_neutralized: validated.links_neutralized,
            redactions: validated.redactions,
            truncated,
            prompt_version: if cloud.is_some() { CLOUD_PROMPT } else { PROMPT_VERSION },
            retrieval,
            cloud,
        }
    }

    /// The most recent meeting in `window` whose title has every word of
    /// `name`, as a time range (to now while it is in progress).
    async fn find_meeting(
        &self,
        name: &str,
        window: TimeRange,
        now: i64,
    ) -> Result<Option<TimeRange>, AskError> {
        let words: Vec<String> = name.split_whitespace().map(str::to_lowercase).collect();
        let meetings =
            self.history.meetings(window.from, window.to).await.map_err(|_| AskError::Search)?;
        Ok(meetings
            .into_iter()
            .filter(|meeting| {
                meeting.title.as_ref().is_some_and(|title| {
                    let title = title.to_lowercase();
                    words.iter().all(|word| title.contains(word.as_str()))
                })
            })
            .max_by_key(|meeting| meeting.started_at)
            .map(|meeting| TimeRange {
                from: meeting.started_at,
                to: meeting.ended_at.unwrap_or(now).max(meeting.started_at) + 1,
            }))
    }

    /// Searches, reranks, and leaves out excluded apps.
    async fn retrieve(
        &self,
        parsed: &ParsedQuestion,
        question: &str,
        range: Option<TimeRange>,
        scopes: &AskScopes,
    ) -> Result<(Vec<HybridHit>, bool, u8), AskError> {
        let text = if parsed.search_text.chars().any(char::is_alphanumeric) {
            parsed.search_text.as_str()
        } else {
            question
        };
        let mut query = HybridQuery::new(search_text(text));
        query.from = range.map(|range| range.from);
        query.to = range.map(|range| range.to - 1);
        query.sources = SearchSources::ALL;
        query.limit = self.config.search_limit;
        let mut query = query.for_caller(scopes.read_audio);
        query.sources.screen = scopes.read_screen;
        let mut hits: Vec<HybridHit> = Vec::new();
        if !query.sources.screen && !query.sources.audio {
            // Nothing this caller may read: no search, so no blocks and no
            // model call.
            return Ok((hits, false, 0));
        }
        let mut seen = HashSet::new();
        let mut degraded = false;
        let mut rounds = 0;
        let wanted = self.config.max_hits * 2;
        while rounds < self.config.rounds {
            rounds += 1;
            let page = self.history.search(query.clone()).await.map_err(|_| AskError::Search)?;
            degraded |= page.degraded.is_some();
            for hit in page.hits {
                let allowed = match hit.source {
                    HitSource::Frame => scopes.read_screen,
                    HitSource::Transcript => scopes.read_audio,
                };
                if !allowed {
                    continue;
                }
                let excluded = hit.source == HitSource::Frame
                    && hit.bundle_id.as_ref().is_some_and(|bundle| {
                        scopes.excluded_bundle_ids.iter().any(|excluded| excluded == bundle)
                    });
                if !excluded && seen.insert((hit.source, hit.id)) {
                    hits.push(hit);
                }
            }
            match page.next {
                Some(next) if hits.len() < wanted => query.cursor = Some(next),
                _ => break,
            }
        }
        let weight = if range.is_some() {
            // Within a stated time, recency matters less.
            self.config.recency_weight / 2.0
        } else {
            self.config.recency_weight
        };
        rerank(&mut hits, self.clock.now_ms(), weight, self.config.recency_half_life);
        Ok((hits, degraded, rounds))
    }

    /// The text and labels for the best hits. A frame gets its full stored
    /// text (cut later); a transcript keeps its segment text.
    async fn context_hits(
        &self,
        hits: Vec<HybridHit>,
        scopes: &AskScopes,
    ) -> Result<Vec<ContextHit>, AskError> {
        let hits: Vec<HybridHit> = hits.into_iter().take(self.config.max_hits * 2).collect();
        let mut titles: HashMap<i64, String> = HashMap::new();
        let transcript_times: Vec<i64> = hits
            .iter()
            .filter(|hit| hit.source == HitSource::Transcript && hit.meeting.is_some())
            .map(|hit| hit.ts)
            .collect();
        if let (true, Some(first), Some(last)) =
            (scopes.read_audio, transcript_times.iter().min(), transcript_times.iter().max())
        {
            let meetings = self
                .history
                .meetings(first.saturating_sub(DAY_MS), last.saturating_add(DAY_MS))
                .await
                .map_err(|_| AskError::Search)?;
            for meeting in meetings {
                if let Some(title) = meeting.title {
                    titles.insert(meeting.id.as_raw(), title);
                }
            }
        }
        let mut out = Vec::with_capacity(hits.len());
        for hit in hits {
            let (source, text) = match hit.source {
                HitSource::Frame => {
                    let text =
                        self.history.frame_text(hit.id).await.map_err(|_| AskError::Search)?;
                    // Gone since the search (deleted, or past retention).
                    let Some(text) = text else { continue };
                    (SourceRef::Frame(hit.id), text)
                }
                HitSource::Transcript => (SourceRef::Transcript(hit.id), hit.snippet),
            };
            out.push(ContextHit {
                source,
                ts: hit.ts,
                app: hit.app,
                meeting: hit.meeting.and_then(|id| titles.get(&id.as_raw()).cloned()),
                speaker: hit.speaker.map(|speaker| speaker.label),
                text,
            });
        }
        Ok(out)
    }
}

/// `text` as search text: plain words and light punctuation, at most
/// [`MAX_SEARCH_WORDS`] words and [`MAX_SEARCH_CHARS`] characters.
fn search_text(text: &str) -> String {
    let cleaned: String =
        text.chars()
            .map(|ch| {
                if ch.is_alphanumeric() || matches!(ch, '\'' | '-' | '.' | '@') {
                    ch
                } else {
                    ' '
                }
            })
            .collect();
    let mut out = String::new();
    for word in cleaned.split_whitespace().take(MAX_SEARCH_WORDS) {
        if out.chars().count() + word.chars().count() + 1 > MAX_SEARCH_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Best first by `(1 - w) * score / best + w * 0.5^(age / half_life)`.
fn rerank(hits: &mut [HybridHit], now: i64, weight: f64, half_life: Duration) {
    let best = hits.iter().map(|hit| hit.score).fold(0.0_f64, f64::max);
    let best = if best > 0.0 { best } else { 1.0 };
    #[allow(clippy::cast_precision_loss)] // Ages and half-lives in ms fit an f64 closely enough.
    let key = |hit: &HybridHit| {
        let age = (now - hit.ts).max(0) as f64;
        let half = half_life.as_millis() as f64;
        (1.0 - weight) * hit.score / best + weight * 0.5_f64.powf(age / half)
    };
    hits.sort_by(|a, b| {
        key(b)
            .total_cmp(&key(a))
            .then(b.ts.cmp(&a.ts))
            .then(a.source.cmp(&b.source))
            .then(a.id.cmp(&b.id))
    });
}

/// Cuts a streamed answer into pieces at line breaks, or at a space once a
/// piece is long, never inside brackets or parentheses (a citation or a
/// link), and always at [`PIECE_MAX`].
#[derive(Default)]
struct Pieces {
    buffer: String,
    depth: u32,
}

impl Pieces {
    fn push(&mut self, text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for ch in text.chars() {
            self.buffer.push(ch);
            match ch {
                '[' | '(' => self.depth += 1,
                ']' | ')' => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
            let at_rest =
                self.depth == 0 && (ch == '\n' || (ch == ' ' && self.buffer.len() >= PIECE_SOFT));
            if at_rest || self.buffer.len() >= PIECE_MAX {
                out.push(std::mem::take(&mut self.buffer));
                self.depth = 0;
            }
        }
        out
    }

    fn finish(&mut self) -> Option<String> {
        Some(std::mem::take(&mut self.buffer)).filter(|rest| !rest.is_empty())
    }
}

#[cfg(all(test, feature = "cloud-providers"))]
mod cloud_tests;
#[cfg(test)]
mod tests;
