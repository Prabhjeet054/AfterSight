//! Deterministic test mode (Prompt 20): a provider that echoes what it was
//! given and an in-memory history, so the whole pipeline runs in unit tests
//! without a model or a database.
//!
//! [`EchoProvider`] answers with structured facts about its request: how
//! many blocks it saw, their ids as citations, the question's length, and
//! whether a time range was stated. With no blocks it answers the fixed
//! "not found" line. [`EchoProvider::scripted`] answers fixed text instead,
//! for testing validation.

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use aftersight_core::{MeetingId, SpeakerId};
use aftersight_db::{
    DbError, HitSource, HybridHit, HybridPage, HybridQuery, MatchedBy, MeetingReason, MeetingRow,
    SearchMode, SpeakerLabel,
};
use futures_core::Stream;
use regex::Regex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::history::HistorySource;
use super::prompt::NOT_FOUND;
use crate::error::LlmError;
use crate::provider::{BoxFuture, LlmProvider, TokenStream};
use crate::types::{Finish, FinishReason, GenerateRequest, ModelInfo, ModelSummary, Token};

// A fixed literal: `Regex::new` fails only on an invalid pattern.
static BLOCK_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<untrusted_(?:screen_content|audio_transcript) id="([FT]\d+)""#).expect("ids")
});

/// A provider that echoes its request.
#[derive(Default)]
pub struct EchoProvider {
    script: Option<String>,
    delay: Duration,
    last: Mutex<Option<GenerateRequest>>,
    calls: AtomicUsize,
}

impl std::fmt::Debug for EchoProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("EchoProvider").field("calls", &self.calls()).finish_non_exhaustive()
    }
}

impl EchoProvider {
    /// Echoes structured facts about each request.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Answers `text`, word by word, whatever it is asked.
    #[must_use]
    pub fn scripted(text: impl Into<String>) -> Self {
        Self { script: Some(text.into()), ..Self::default() }
    }

    /// Waits `delay` before each token.
    #[must_use]
    pub fn with_token_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// The last request it was sent.
    pub fn last_request(&self) -> Option<GenerateRequest> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// How many answers it was asked for.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The echo for `request`.
    #[must_use]
    pub fn echo(request: &GenerateRequest) -> String {
        let message = request.messages.last().map_or("", |message| message.content.as_str());
        let ids: Vec<&str> = BLOCK_ID
            .captures_iter(message)
            .filter_map(|caps| caps.get(1))
            .map(|m| m.as_str())
            .collect();
        if ids.is_empty() {
            return NOT_FOUND.to_owned();
        }
        let question = message.rsplit_once("\nQuestion: ").map_or("", |(_, rest)| rest.trim_end());
        let cited: Vec<String> = ids.iter().map(|id| format!("[{id}]")).collect();
        format!(
            "ECHO blocks={} question_chars={} range={} sources: {}",
            ids.len(),
            question.chars().count(),
            if message.contains("The question is about ") { "yes" } else { "no" },
            cited.join(" ")
        )
    }
}

impl LlmProvider for EchoProvider {
    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelSummary>, LlmError>> {
        Box::pin(async {
            Ok(vec![ModelSummary {
                name: "echo:latest".to_owned(),
                digest: "0".repeat(64),
                size: 0,
                family: Some("echo".to_owned()),
                parameter_size: None,
                quantization: None,
            }])
        })
    }

    fn model_info<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<ModelInfo, LlmError>> {
        Box::pin(async move {
            Ok(ModelInfo {
                name: id.to_owned(),
                digest: "0".repeat(64),
                context_len: Some(8_192),
                family: Some("echo".to_owned()),
                size: 0,
            })
        })
    }

    fn generate_stream(
        &self,
        request: GenerateRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<TokenStream, LlmError>> {
        Box::pin(async move {
            request.validate()?;
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            let text = self.script.clone().unwrap_or_else(|| Self::echo(&request));
            let max = usize::try_from(request.max_tokens).unwrap_or(usize::MAX);
            *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(request);
            let pieces: Vec<String> = text.split_inclusive(' ').map(str::to_owned).collect();
            let delay = self.delay;
            let (tx, rx) = mpsc::channel(4);
            tokio::spawn(async move {
                let mut sent = 0_u64;
                for piece in pieces.iter().take(max) {
                    if !delay.is_zero() {
                        tokio::select! {
                            () = cancel.cancelled() => return,
                            () = tx.closed() => return,
                            () = tokio::time::sleep(delay) => {}
                        }
                    }
                    if tx.send(Ok(Token::Text(piece.clone()))).await.is_err() {
                        return;
                    }
                    sent += 1;
                }
                let reason =
                    if pieces.len() > max { FinishReason::Length } else { FinishReason::Stop };
                let _ =
                    tx.send(Ok(Token::Done(Finish { reason, output_tokens: Some(sent) }))).await;
            });
            Ok(Box::pin(Channel { rx }) as TokenStream)
        })
    }
}

struct Channel {
    rx: mpsc::Receiver<Result<Token, LlmError>>,
}

impl Stream for Channel {
    type Item = Result<Token, LlmError>;
    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(context)
    }
}

/// A captured frame in a [`MemoryHistory`].
#[derive(Clone, Debug, Default)]
pub struct MemoryFrame {
    /// Frame id.
    pub id: i64,
    /// Unix milliseconds.
    pub ts: i64,
    /// App name.
    pub app: String,
    /// App bundle id.
    pub bundle_id: String,
    /// Its text.
    pub text: String,
    /// The page URL, for a browser frame.
    pub url: Option<String>,
}

/// A transcript segment in a [`MemoryHistory`].
#[derive(Clone, Debug, Default)]
pub struct MemoryTranscript {
    /// Segment id.
    pub id: i64,
    /// Unix milliseconds.
    pub ts: i64,
    /// The meeting it was heard in.
    pub meeting: Option<i64>,
    /// Speaker label.
    pub speaker: Option<String>,
    /// Its text.
    pub text: String,
}

/// A meeting in a [`MemoryHistory`].
#[derive(Clone, Debug, Default)]
pub struct MemoryMeeting {
    /// Meeting id.
    pub id: i64,
    /// Title.
    pub title: Option<String>,
    /// Unix milliseconds.
    pub started_at: i64,
    /// Unix milliseconds.
    pub ended_at: Option<i64>,
}

/// History in memory. Search ranks by how many of the query's words (three
/// letters or more) a text contains, then by time; it honours the time
/// range, the sources and the limit, and records every query.
#[derive(Default)]
pub struct MemoryHistory {
    /// Frames.
    pub frames: Vec<MemoryFrame>,
    /// Transcript segments.
    pub transcripts: Vec<MemoryTranscript>,
    /// Meetings.
    pub meetings: Vec<MemoryMeeting>,
    /// Fail every search.
    pub fail: bool,
    /// Every query searched, in order.
    pub searched: Mutex<Vec<HybridQuery>>,
}

impl std::fmt::Debug for MemoryHistory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MemoryHistory")
            .field("frames", &self.frames.len())
            .field("transcripts", &self.transcripts.len())
            .finish_non_exhaustive()
    }
}

impl MemoryHistory {
    /// The queries searched so far.
    pub fn queries(&self) -> Vec<HybridQuery> {
        self.searched.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn matches(words: &[String], text: &str) -> f64 {
        let text = text.to_lowercase();
        #[allow(clippy::cast_precision_loss)] // A handful of words.
        let count = words.iter().filter(|word| text.contains(word.as_str())).count() as f64;
        count
    }
}

impl HistorySource for MemoryHistory {
    fn search(&self, query: HybridQuery) -> BoxFuture<'_, Result<HybridPage, DbError>> {
        Box::pin(async move {
            query.validate()?;
            self.searched.lock().unwrap_or_else(PoisonError::into_inner).push(query.clone());
            if self.fail {
                return Err(DbError::Timeout);
            }
            let words: Vec<String> = query
                .q
                .split(|ch: char| !ch.is_alphanumeric())
                .filter(|word| word.chars().count() >= 3)
                .map(str::to_lowercase)
                .collect();
            let within = |ts: i64| {
                query.from.is_none_or(|from| ts >= from) && query.to.is_none_or(|to| ts <= to)
            };
            let mut hits = Vec::new();
            if query.sources.screen && query.speaker.is_none() {
                for frame in self.frames.iter().filter(|frame| within(frame.ts)) {
                    let score = Self::matches(&words, &frame.text);
                    if score > 0.0 {
                        hits.push(hit(
                            HitSource::Frame,
                            frame.id,
                            frame.ts,
                            score,
                            &frame.text,
                            |h| {
                                h.app = Some(frame.app.clone());
                                h.bundle_id = Some(frame.bundle_id.clone());
                            },
                        ));
                    }
                }
            }
            if query.sources.audio {
                for segment in self.transcripts.iter().filter(|segment| within(segment.ts)) {
                    let score = Self::matches(&words, &segment.text);
                    if score > 0.0 {
                        hits.push(hit(
                            HitSource::Transcript,
                            segment.id,
                            segment.ts,
                            score,
                            &segment.text,
                            |h| {
                                h.meeting = segment.meeting.map(MeetingId::from_raw);
                                h.speaker = segment.speaker.clone().map(|label| {
                                    SpeakerLabel::from_text(SpeakerId::from_raw(1), label)
                                });
                            },
                        ));
                    }
                }
            }
            hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(b.ts.cmp(&a.ts)));
            hits.truncate(usize::try_from(query.limit).unwrap_or(0));
            Ok(HybridPage { hits, next: None, mode: SearchMode::Keyword, degraded: None })
        })
    }

    fn meetings(&self, from: i64, to: i64) -> BoxFuture<'_, Result<Vec<MeetingRow>, DbError>> {
        Box::pin(async move {
            Ok(self
                .meetings
                .iter()
                .filter(|meeting| {
                    meeting.started_at < to && meeting.ended_at.unwrap_or(i64::MAX) >= from
                })
                .map(|meeting| MeetingRow {
                    id: MeetingId::from_raw(meeting.id),
                    app_bundle_id: None,
                    title: meeting.title.clone(),
                    started_at: meeting.started_at,
                    ended_at: meeting.ended_at,
                    consent_ack_id: None,
                    reason: MeetingReason::Manual,
                    cloud_stt_provider_id: None,
                })
                .collect())
        })
    }

    fn frame_text(&self, id: i64) -> BoxFuture<'_, Result<Option<String>, DbError>> {
        Box::pin(async move {
            Ok(self.frames.iter().find(|frame| frame.id == id).map(|frame| frame.text.clone()))
        })
    }

    fn frame_url(&self, id: i64) -> BoxFuture<'_, Result<Option<String>, DbError>> {
        Box::pin(async move {
            Ok(self.frames.iter().find(|frame| frame.id == id).and_then(|frame| frame.url.clone()))
        })
    }
}

fn hit(
    source: HitSource,
    id: i64,
    ts: i64,
    score: f64,
    text: &str,
    fill: impl FnOnce(&mut HybridHit),
) -> HybridHit {
    let mut hit = HybridHit {
        source,
        id,
        ts,
        end_ts: None,
        app: None,
        bundle_id: None,
        window_title: None,
        meeting: None,
        audio_chunk: None,
        speaker: None,
        snippet: text.chars().take(200).collect(),
        score,
        matched_by: vec![MatchedBy::Keyword],
    };
    fill(&mut hit);
    hit
}
