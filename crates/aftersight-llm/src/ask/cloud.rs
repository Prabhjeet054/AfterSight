//! Cloud answers (Phase 2 Prompt 13, ADR 0047).
//!
//! Retrieval, the context budget and answer validation are the local
//! engine's. What changes is the model call:
//!
//! 1. Each selected hit becomes one outbound item: its stored text,
//!    normalized and scrubbed again at the current level, cut to the
//!    per-hit cap, under a short header (time, app, meeting, speaker). A
//!    frame carries its app id and page URL so `cloud.local_only_*` keep it
//!    on the device; a transcript needs `cloud.send_audio_transcripts` and
//!    `read_audio`. Refused items are counted, never sent.
//! 2. With nothing left to send, the answer is the "not found" line and no
//!    request is made.
//! 3. The outbound pipeline (Prompt 12) scrubs, pseudonymizes and renders
//!    the provider's request; the broker (Prompt 11) previews or uses a
//!    grant, checks the budget, ledgers and sends it.
//! 4. The streamed answer is cut into pieces that never split a bracket;
//!    each piece is re-hydrated (pseudonyms back to names, locally), its
//!    request-local citations (`[F1]`) mapped back to history ids, then
//!    validated like a local answer. The whole answer is validated again.
//!
//! Errors are returned as they are. There is no fallback to another
//! provider; the API offers "retry with the local model" instead.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};

use aftersight_config::PriceTable;
use aftersight_scrub::outbound::{
    ContextSource, ItemId, OutboundError, OutboundPayloadBuilder, OutboundPolicy, PseudonymKey,
    Rehydrator,
};
use regex::{Captures, Regex};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The most of a provider's error body, or of a stream's tail after its end
/// event, that is read (and dropped).
const ERROR_BODY_CAP: usize = 64 * 1024;
/// How long an error body or a stream's tail may take to arrive.
const ERROR_BODY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

use super::context::{normalize, ContextHit, SourceRef};
use super::timeparse::{format_local, TimeRange};
use super::{AnswerEngine, AnswerEvent, AskError, CloudUsage, Pieces};
use crate::cloud::{
    CloudError, CloudLlm, CloudTransport, SseDecoder, StreamStep, CLOUD_MAX_OUTPUT_TOKENS,
};
use crate::types::FinishReason;

/// Marks text cut to the per-hit cap.
const CUT_MARK: &str = " [...]";

/// What a cloud engine answers with. Built by the daemon per provider and
/// settings; holds the key only inside the provider.
pub struct CloudChat {
    provider: Arc<dyn CloudLlm>,
    transport: Arc<dyn CloudTransport>,
    policy: OutboundPolicy,
    key: PseudonymKey,
    people: Vec<String>,
    orgs: Vec<String>,
    prices: PriceTable,
}

impl std::fmt::Debug for CloudChat {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CloudChat")
            .field("provider", &self.provider.kind())
            .field("provider_id", &self.provider.provider_id())
            .finish_non_exhaustive()
    }
}

impl CloudChat {
    /// `provider` through `transport`, under `policy`. `key` is the root
    /// pseudonym key; each request derives its own from a random nonce.
    #[must_use]
    pub fn new(
        provider: Arc<dyn CloudLlm>,
        transport: Arc<dyn CloudTransport>,
        policy: OutboundPolicy,
        key: PseudonymKey,
        prices: PriceTable,
    ) -> Self {
        Self { provider, transport, policy, key, people: Vec::new(), orgs: Vec::new(), prices }
    }

    /// Names from the entity store, so they are pseudonymized even where the
    /// detector would miss them.
    #[must_use]
    pub fn known_names(mut self, people: Vec<String>, orgs: Vec<String>) -> Self {
        self.people = people;
        self.orgs = orgs;
        self
    }

    /// The provider.
    #[must_use]
    pub fn provider(&self) -> &Arc<dyn CloudLlm> {
        &self.provider
    }
}

/// One cloud generation's inputs from retrieval.
pub(super) struct CloudInput<'a> {
    pub question: &'a str,
    pub candidates: &'a [ContextHit],
    pub ids: &'a [SourceRef],
    pub bundles: &'a HashMap<SourceRef, String>,
    pub now: i64,
    pub offset: i32,
    pub range: Option<TimeRange>,
    /// The caller's `read_audio` scope: transcripts leave only when both
    /// it and `cloud.send_audio_transcripts` allow them.
    pub read_audio: bool,
}

/// What a cloud generation returns: the answer text with pseudonyms
/// restored and citations mapped to history ids, whether it hit the output
/// limit, and what was sent.
pub(super) struct CloudOutput {
    pub raw: String,
    pub truncated: bool,
    pub usage: CloudUsage,
    /// Nothing could be sent; the answer is the "not found" line.
    pub nothing_sent: bool,
}

fn cloud_error(error: CloudError) -> AskError {
    AskError::Cloud(error.code())
}

/// Request-local citation ids back to history ids.
struct CitationMap {
    items: HashMap<ItemId, SourceRef>,
}

// A fixed literal: `Regex::new` fails only on an invalid pattern.
static CITATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[\s*([FTC]\d{1,18}(?:\s*[,;]\s*[FTC]\d{1,18})*)\s*\]").expect("citation")
});
static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([FTC])(\d{1,18})").expect("id"));

impl CitationMap {
    /// `text` with every `[F1]`, `[T2]` or `[F1, T2]` mapped to the history
    /// ids those items came from. An id that names no item of the right
    /// kind becomes `F0`, which validation removes and counts as invalid.
    fn map(&self, text: &str) -> String {
        CITATION
            .replace_all(text, |caps: &Captures<'_>| {
                let inner = ID.replace_all(&caps[1], |id: &Captures<'_>| {
                    let item = id[2].parse::<u32>().ok().map(ItemId);
                    let found = item.and_then(|item| self.items.get(&item)).copied();
                    match (&id[1], found) {
                        ("F", Some(source @ SourceRef::Frame(_)))
                        | ("T", Some(source @ SourceRef::Transcript(_))) => source.to_string(),
                        _ => "F0".to_owned(),
                    }
                });
                format!("[{inner}]")
            })
            .into_owned()
    }
}

fn nonce() -> Result<[u8; 16], AskError> {
    use rand::TryRngCore as _;
    let mut bytes = [0_u8; 16];
    rand::rngs::OsRng.try_fill_bytes(&mut bytes).map_err(|_| cloud_error(CloudError::Refused))?;
    Ok(bytes)
}

/// The item text for one hit: a header, then the body.
fn item_text(hit: &ContextHit, engine: &AnswerEngine, offset: i32) -> String {
    let level = engine.config.scrub_level;
    let attribute = |value: &str| {
        aftersight_scrub::scrub(&normalize(value), level).text.replace(['\n', '\r'], " ")
    };
    let mut out = String::new();
    let _ = write!(out, "Time: {}", format_local(hit.ts, offset));
    for (name, value) in [("App", &hit.app), ("Meeting", &hit.meeting), ("Speaker", &hit.speaker)] {
        if let Some(value) = value {
            let _ = write!(out, "\n{name}: {}", attribute(value));
        }
    }
    out.push_str("\n\n");
    let normalized = normalize(&hit.text);
    let scrubbed = match hit.source {
        SourceRef::Frame(_) => aftersight_scrub::scrub(&normalized, level),
        SourceRef::Transcript(_) => aftersight_scrub::scrub_spoken(&normalized, level),
    };
    let cap = engine.config.per_hit_chars;
    if scrubbed.text.chars().count() > cap {
        out.extend(scrubbed.text.chars().take(cap));
        out.push_str(CUT_MARK);
    } else {
        out.push_str(&scrubbed.text);
    }
    out
}

impl AnswerEngine {
    /// Builds, sends and reads one cloud answer.
    #[allow(clippy::too_many_lines)] // One request, start to end.
    pub(super) async fn generate_cloud(
        &self,
        chat: &CloudChat,
        input: CloudInput<'_>,
        cancel: CancellationToken,
        tx: &mpsc::Sender<AnswerEvent>,
    ) -> Result<CloudOutput, AskError> {
        let provider = &chat.provider;
        let mut policy = chat.policy.clone();
        policy.caller_read_audio = input.read_audio;
        let mut builder = OutboundPayloadBuilder::new(policy, &chat.key, nonce()?)
            .known_names(chat.people.clone(), chat.orgs.clone());
        let mut items = HashMap::new();
        let mut withheld = 0_usize;
        for id in input.ids {
            let Some(hit) = input.candidates.iter().find(|hit| hit.source == *id) else {
                continue;
            };
            let text = item_text(hit, self, input.offset);
            let source = match *id {
                SourceRef::Frame(frame_id) => {
                    // An unreadable URL keeps the frame local: the host rule
                    // cannot be checked.
                    let Ok(url) = self.history.frame_url(frame_id).await else {
                        withheld += 1;
                        continue;
                    };
                    ContextSource::Frame {
                        frame_id,
                        bundle_id: input.bundles.get(id).cloned(),
                        url,
                        text,
                    }
                }
                SourceRef::Transcript(segment_id) => ContextSource::Transcript { segment_id, text },
            };
            match builder.add(source) {
                Ok(item) => {
                    items.insert(item, *id);
                }
                Err(_) => withheld += 1,
            }
        }
        let mut usage = CloudUsage {
            provider_id: provider.provider_id(),
            provider: provider.kind().label(),
            model: provider.model().to_owned(),
            items_sent: items.len(),
            items_withheld: withheld,
            redactions: 0,
            pseudonyms: 0,
            bytes_sent: 0,
            payload_sha256: String::new(),
        };
        if items.is_empty() {
            return Ok(CloudOutput {
                raw: super::NOT_FOUND.to_owned(),
                truncated: false,
                usage,
                nothing_sent: true,
            });
        }
        let mut question =
            format!("Current local time: {}.\n", format_local(input.now, input.offset));
        if let Some(range) = input.range {
            let _ = writeln!(
                question,
                "The question is about {} to {}.",
                format_local(range.from, input.offset),
                format_local(range.to, input.offset)
            );
        }
        question.push_str("\nQuestion: ");
        question.push_str(input.question);
        builder.question(&question).map_err(|_| cloud_error(CloudError::NothingToSend))?;
        let (payload, rehydrator) = builder.build(provider.format()).map_err(|error| {
            cloud_error(match error {
                OutboundError::Empty => CloudError::NothingToSend,
                _ => CloudError::Refused,
            })
        })?;
        let shown: HashSet<ItemId> = payload.items().map(|item| item.id).collect();
        usage.items_sent = shown.len();
        usage.redactions = payload.redaction_count();
        usage.pseudonyms = payload.pseudonym_count();
        usage.bytes_sent = payload.len();
        usage.payload_sha256 = hex(&payload.sha256());
        let cost = chat
            .prices
            .estimate_micro_usd(
                provider.kind().label(),
                provider.model(),
                payload.len() as u64,
                u64::from(CLOUD_MAX_OUTPUT_TOKENS),
            )
            .ok_or(cloud_error(CloudError::NoPrice))?;
        let citations = CitationMap { items };
        let request = provider.request(payload, cost);
        let reply = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(AskError::Cancelled),
            reply = chat.transport.send(request) => reply,
        }
        .map_err(|error| cloud_error(CloudError::from_egress(&error)))?;
        let mut body = reply.body;
        if !(200..300).contains(&reply.status) {
            // Read the (small) error body to its end, so the ledger records
            // the provider's status rather than a cancelled read. Its text
            // is never kept or shown.
            let _ = tokio::time::timeout(
                ERROR_BODY_WAIT,
                crate::cloud::read_all(body.as_mut(), ERROR_BODY_CAP),
            )
            .await;
            return Err(cloud_error(CloudError::from_status(reply.status)));
        }
        let mut decoder = SseDecoder::default();
        let mut parser = provider.parser();
        let mut raw = String::new();
        let mut pieces = Pieces::default();
        let mut finish = None;
        'read: while finish.is_none() {
            let chunk = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(AskError::Cancelled),
                chunk = body.chunk() => chunk,
            }
            .map_err(|error| cloud_error(CloudError::from_egress(&error)))?;
            let mut steps = Vec::new();
            if let Some(bytes) = chunk {
                for event in decoder.push(&bytes).map_err(cloud_error)? {
                    steps.extend(parser.event(&event));
                }
            } else {
                if let Some(event) = decoder.finish().map_err(cloud_error)? {
                    steps.extend(parser.event(&event));
                }
                if !steps
                    .iter()
                    .any(|step| matches!(step, StreamStep::Done(_) | StreamStep::Failed(_)))
                {
                    steps.push(parser.end());
                }
            }
            for step in steps {
                match step {
                    StreamStep::Text(text) => {
                        raw.push_str(&text);
                        for piece in pieces.push(&text) {
                            self.show_cloud(tx, &piece, &rehydrator, &citations, input.ids).await;
                        }
                    }
                    StreamStep::Done(reason) => {
                        finish = Some(reason);
                        break 'read;
                    }
                    StreamStep::Failed(error) => return Err(cloud_error(error)),
                }
            }
        }
        // The provider has said it is done; read the stream's tail (its end
        // marker, the connection's end) so the ledger records `ok`, not a
        // cancelled read. A tail that does not end soon is dropped.
        let _ = tokio::time::timeout(
            ERROR_BODY_WAIT,
            crate::cloud::read_all(body.as_mut(), ERROR_BODY_CAP),
        )
        .await;
        drop(body);
        if let Some(piece) = pieces.finish() {
            self.show_cloud(tx, &piece, &rehydrator, &citations, input.ids).await;
        }
        Ok(CloudOutput {
            raw: citations.map(&rehydrator.rehydrate(&raw)),
            truncated: finish == Some(FinishReason::Length),
            usage,
            nothing_sent: false,
        })
    }

    async fn show_cloud(
        &self,
        tx: &mpsc::Sender<AnswerEvent>,
        piece: &str,
        rehydrator: &Rehydrator,
        citations: &CitationMap,
        ids: &[SourceRef],
    ) {
        let provided: HashSet<SourceRef> = ids.iter().copied().collect();
        let mapped = citations.map(&rehydrator.rehydrate(piece));
        self.show(tx, &mapped, &provided).await;
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citations_map_to_history_ids_and_unknown_ones_are_invalidated() {
        let map = CitationMap {
            items: HashMap::from([
                (ItemId(1), SourceRef::Frame(4_021)),
                (ItemId(2), SourceRef::Transcript(77)),
            ]),
        };
        assert_eq!(
            map.map("Shipped Friday [F1]. Agreed in the call [T2]. Both [F1, T2]."),
            "Shipped Friday [F4021]. Agreed in the call [T77]. Both [F4021, T77]."
        );
        // Wrong kind, unknown item, a history-looking id, a context id.
        assert_eq!(map.map("[T1] [F3] [F4021] [C2]"), "[F0] [F0] [F0] [F0]");
        // Not citations: left alone.
        assert_eq!(map.map("[PERSON_12] and [REDACTED:EMAIL]"), "[PERSON_12] and [REDACTED:EMAIL]");
    }
}
