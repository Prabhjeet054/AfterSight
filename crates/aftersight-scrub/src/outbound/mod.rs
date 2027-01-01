//! The outbound pipeline (ADR 0047, ADR 0048): the only way captured content
//! becomes bytes for a cloud provider or a lens's egress.
//!
//! [`OutboundPayloadBuilder`] takes stored text tagged with its source and
//! data class, refuses what may never leave, re-scrubs everything with the
//! outbound detector set, pseudonymizes, and renders an [`OutboundPayload`].
//! An `OutboundPayload` has no public constructor, so `aftersight-egress`
//! (which builds request bodies only from one) can trust that every byte
//! came through here.
//!
//! # Refused (each with a stable `AS-OUTBOUND-*` code)
//!
//! - text from an app in `cloud.local_only_bundle_ids` or a URL on a host in
//!   `cloud.local_only_hosts`;
//! - audio-derived text unless `cloud.send_audio_transcripts` is on **and**
//!   the caller holds `read_audio`;
//! - images and any other binary, including text that is mostly control
//!   characters or an inline `data:` URI;
//! - vectors of any kind (S16).
//!
//! # Must never
//!
//! - Send a value a detector flagged, a source id, or the reverse map.
//! - Log or format captured text (the types' `Debug` shows sizes only).

mod audio;
mod detect;
mod names;
mod pseudonym;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::apply::{detector_spans, merge, valid_span};
use crate::label::{Label, Span};
use crate::ScrubLevel;

pub use audio::{
    build_audio, AudioContainer, AudioSource, OutboundAudio, AUDIO_SAMPLE_RATE, MAX_AUDIO_BYTES,
    SPEECH_PAD_MS,
};
pub use pseudonym::{normalize, pseudonym_token, PseudonymKey, PseudonymKind, Rehydrator};

/// Largest payload the builder renders, in bytes. The broker's per-purpose
/// request caps are lower for most purposes.
pub const MAX_OUTBOUND_BYTES: usize = 32 * 1024 * 1024;

/// Data classes, as bits. The same values as `aftersight_egress::DataClasses`.
pub mod class {
    /// Screen text from frames.
    pub const SCREEN_TEXT: u32 = 1;
    /// Meeting transcripts, and anything derived from them.
    pub const AUDIO_TRANSCRIPT: u32 = 2;
    /// Names from the entity store.
    pub const ENTITY_NAMES: u32 = 4;
    /// Earlier chat turns and the question.
    pub const CHAT_HISTORY: u32 = 8;
    /// Recorded audio (cloud speech-to-text, P2-14). Cannot be redacted.
    pub const AUDIO: u32 = 16;
}

/// Why the builder refused. Codes are stable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutboundError {
    /// The text came from an app on the local-only list.
    LocalOnlyApp,
    /// The text came from a page on a local-only host.
    LocalOnlyHost,
    /// Audio-derived text without `send_audio_transcripts` and `read_audio`.
    AudioNotAllowed,
    /// An image. Screenshots never leave in Phase 2.
    Image,
    /// Binary data, or text that is not text.
    Binary,
    /// A vector (embedding) of any kind.
    Vector,
    /// Nothing left to send.
    Empty,
    /// The rendered payload is over [`MAX_OUTBOUND_BYTES`].
    TooLarge,
    /// The format produced bytes that are not UTF-8.
    NotText,
    /// No such context item.
    UnknownItem,
    /// Audio from outside a meeting. Only an opted-in meeting's speech is
    /// ever sent (P2-14).
    AudioOutsideMeeting,
}

impl OutboundError {
    /// Stable code: `AS-OUTBOUND-001` to `AS-OUTBOUND-011`.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::LocalOnlyApp => "AS-OUTBOUND-001",
            Self::LocalOnlyHost => "AS-OUTBOUND-002",
            Self::AudioNotAllowed => "AS-OUTBOUND-003",
            Self::Image => "AS-OUTBOUND-004",
            Self::Binary => "AS-OUTBOUND-005",
            Self::Vector => "AS-OUTBOUND-006",
            Self::Empty => "AS-OUTBOUND-007",
            Self::TooLarge => "AS-OUTBOUND-008",
            Self::NotText => "AS-OUTBOUND-009",
            Self::UnknownItem => "AS-OUTBOUND-010",
            Self::AudioOutsideMeeting => "AS-OUTBOUND-011",
        }
    }

    /// A fixed sentence.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::LocalOnlyApp => "content from a local-only app is never sent",
            Self::LocalOnlyHost => "content from a local-only website is never sent",
            Self::AudioNotAllowed => "meeting transcripts are not allowed in cloud requests",
            Self::Image => "images are never sent",
            Self::Binary => "binary data is never sent",
            Self::Vector => "vectors are never sent",
            Self::Empty => "there is nothing to send",
            Self::TooLarge => "the request is too large",
            Self::NotText => "the request is not text",
            Self::UnknownItem => "no such context item",
            Self::AudioOutsideMeeting => "audio from outside a meeting is never sent",
        }
    }
}

impl fmt::Display for OutboundError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.message(), self.code())
    }
}

impl std::error::Error for OutboundError {}

/// Who wrote an earlier chat turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatRole {
    /// The user.
    User,
    /// The model.
    Assistant,
}

/// One input. Text variants carry stored, already-scrubbed DB text; the
/// builder scrubs it again. The binary variants exist so a caller cannot
/// smuggle them in as text: they are always refused.
pub enum ContextSource {
    /// A frame's `frame_text`, with the app and URL it was captured from.
    Frame {
        /// `frames.id`.
        frame_id: i64,
        /// The app's bundle id, when known.
        bundle_id: Option<String>,
        /// The page URL, when the frame was a browser.
        url: Option<String>,
        /// Stored frame text.
        text: String,
    },
    /// A meeting transcript segment. Audio-derived.
    Transcript {
        /// `transcripts.id`.
        segment_id: i64,
        /// Stored transcript text.
        text: String,
    },
    /// A name from the entity store.
    Entity {
        /// `entities.id`.
        entity_id: i64,
        /// The display name.
        name: String,
        /// The entity was learned from a transcript.
        audio_derived: bool,
    },
    /// An earlier chat turn.
    ChatTurn {
        /// `chat_turns.id`.
        turn_id: i64,
        /// Who wrote it.
        role: ChatRole,
        /// Stored turn text.
        text: String,
        /// It quoted or cited a transcript.
        audio_derived: bool,
    },
    /// Text a lens wrote from what the host handed it: the body of its
    /// egress request (P2-17). `data_classes` is what the lens was able to
    /// read (screen, transcripts, entity names); only those bits are kept.
    LensText {
        /// `lenses.id`.
        lens_id: i64,
        /// The lens's text.
        text: String,
        /// Data-class bits of what the lens received.
        data_classes: u32,
    },
    /// An image. Always refused.
    Image {
        /// Encoded bytes.
        bytes: Vec<u8>,
    },
    /// Any other binary. Always refused.
    Binary {
        /// The bytes.
        bytes: Vec<u8>,
    },
    /// A vector. Always refused.
    Vector {
        /// The values.
        values: Vec<f32>,
    },
}

impl fmt::Debug for ContextSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, len) = match self {
            Self::Frame { text, .. } => ("frame", text.len()),
            Self::Transcript { text, .. } => ("transcript", text.len()),
            Self::Entity { name, .. } => ("entity", name.len()),
            Self::ChatTurn { text, .. } => ("chat_turn", text.len()),
            Self::LensText { text, .. } => ("lens_text", text.len()),
            Self::Image { bytes } => ("image", bytes.len()),
            Self::Binary { bytes } => ("binary", bytes.len()),
            Self::Vector { values } => ("vector", values.len()),
        };
        write!(formatter, "ContextSource::{kind}({len})")
    }
}

/// The kind of a context item, as the provider sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    /// Screen text.
    Screen,
    /// A transcript segment.
    Transcript,
    /// An entity name.
    Entity,
    /// An earlier user turn.
    UserTurn,
    /// An earlier model turn.
    AssistantTurn,
    /// Text a lens wrote (its egress request body).
    Lens,
}

impl ItemKind {
    /// Lowercase label: `screen`, `transcript`, `entity`, `user`, `assistant`,
    /// `lens`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::Transcript => "transcript",
            Self::Entity => "entity",
            Self::UserTurn => "user",
            Self::AssistantTurn => "assistant",
            Self::Lens => "lens",
        }
    }
}

/// A context item's number within the request, from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemId(pub u32);

/// One item after scrubbing and pseudonymization: exactly what is sent for it.
#[derive(Clone, PartialEq, Eq)]
pub struct RenderedItem {
    /// Number within the request.
    pub id: ItemId,
    /// What it is.
    pub kind: ItemKind,
    /// The text as sent.
    pub text: String,
    source_id: i64,
    classes: u32,
    redactions: u32,
    tokens: BTreeSet<String>,
}

impl RenderedItem {
    /// The DB row it came from (`frames.id`, ...). Local only: never rendered.
    #[must_use]
    pub const fn source_id(&self) -> i64 {
        self.source_id
    }

    /// Data-class bits.
    #[must_use]
    pub const fn data_classes(&self) -> u32 {
        self.classes
    }

    /// Spans redacted in this item.
    #[must_use]
    pub const fn redaction_count(&self) -> u32 {
        self.redactions
    }

    /// Distinct pseudonym tokens in this item.
    #[must_use]
    pub fn pseudonym_count(&self) -> usize {
        self.tokens.len()
    }
}

impl fmt::Debug for RenderedItem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RenderedItem")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("bytes", &self.text.len())
            .finish_non_exhaustive()
    }
}

/// What a format renders: the items and the question, already scrubbed and
/// pseudonymized. Source ids are not part of it.
pub struct RenderInput<'a> {
    /// Context items, in order.
    pub items: &'a [RenderedItem],
    /// The user's question, when there is one.
    pub question: Option<&'a str>,
}

/// Turns the scrubbed items into the exact request bytes. Providers
/// implement it (P2-13); it may add only fixed text of its own (a system
/// prompt, field names), never other data.
pub trait PayloadFormat: Send + Sync {
    /// Short name, for the preview.
    fn name(&self) -> &'static str;
    /// The request body. Must be UTF-8.
    fn render(&self, input: &RenderInput<'_>) -> Vec<u8>;
}

/// A neutral JSON body:
/// `{"context":[{"item":1,"kind":"screen","text":"..."}],"question":"..."}`.
#[derive(Clone, Copy, Debug, Default)]
pub struct JsonFormat;

impl PayloadFormat for JsonFormat {
    fn name(&self) -> &'static str {
        "json"
    }

    fn render(&self, input: &RenderInput<'_>) -> Vec<u8> {
        let mut out = String::from("{\"context\":[");
        for (index, item) in input.items.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str("{\"item\":");
            out.push_str(&item.id.0.to_string());
            out.push_str(",\"kind\":\"");
            out.push_str(item.kind.label());
            out.push_str("\",\"text\":");
            json_string(&mut out, &item.text);
            out.push('}');
        }
        out.push(']');
        if let Some(question) = input.question {
            out.push_str(",\"question\":");
            json_string(&mut out, question);
        }
        out.push('}');
        out.into_bytes()
    }
}

/// Appends `value` as a JSON string.
pub fn json_string(out: &mut String, value: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The builder's rules, from `cloud.*` settings and the caller's scopes.
#[derive(Clone, Debug, Default)]
pub struct OutboundPolicy {
    /// `cloud.local_only_bundle_ids`.
    pub local_only_bundle_ids: Vec<String>,
    /// `cloud.local_only_hosts`; `*.example.com` covers the domain and its
    /// subdomains.
    pub local_only_hosts: Vec<String>,
    /// `cloud.send_audio_transcripts`.
    pub send_audio_transcripts: bool,
    /// The caller's token holds `read_audio`.
    pub caller_read_audio: bool,
    /// `cloud.pseudonymize`.
    pub pseudonymize: bool,
    /// `cloud.pseudonymize_orgs`.
    pub pseudonymize_orgs: bool,
    /// `cloud.block_list`.
    pub block_list: Vec<String>,
}

impl OutboundPolicy {
    /// From settings and whether the caller holds `read_audio`.
    #[must_use]
    pub fn from_settings(
        cloud: &aftersight_config::CloudSettings,
        caller_read_audio: bool,
    ) -> Self {
        Self {
            local_only_bundle_ids: cloud.local_only_bundle_ids.clone(),
            local_only_hosts: cloud.local_only_hosts.clone(),
            send_audio_transcripts: cloud.send_audio_transcripts,
            caller_read_audio,
            pseudonymize: cloud.pseudonymize,
            pseudonymize_orgs: cloud.pseudonymize_orgs,
            block_list: cloud.block_list.clone(),
        }
    }

    fn audio_allowed(&self) -> bool {
        self.send_audio_transcripts && self.caller_read_audio
    }

    fn local_only_app(&self, bundle_id: &str) -> bool {
        let bundle_id = bundle_id.trim();
        self.local_only_bundle_ids.iter().any(|id| id.trim().eq_ignore_ascii_case(bundle_id))
    }

    fn local_only_url(&self, url: &str) -> bool {
        let Some(host) = url_host(url) else {
            // A URL whose host cannot be read is not trusted to be elsewhere.
            return !url.trim().is_empty() && !self.local_only_hosts.is_empty();
        };
        self.local_only_hosts.iter().any(|pattern| host_matches(pattern, &host))
    }
}

/// The lowercase host of `url`, without userinfo, port or a trailing dot.
fn url_host(url: &str) -> Option<String> {
    let rest = url.trim().split_once("://").map_or(url.trim(), |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next()?.trim_start_matches('[')
    } else {
        host_port.split(':').next()?
    };
    let host = host.trim_end_matches('.').to_lowercase();
    (!host.is_empty()).then_some(host)
}

fn host_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim().trim_end_matches('.').to_lowercase();
    match pattern.strip_prefix("*.") {
        Some(domain) => host == domain || host.ends_with(&format!(".{domain}")),
        None => host == pattern,
    }
}

struct Pending {
    id: ItemId,
    kind: ItemKind,
    source_id: i64,
    classes: u32,
    spoken: bool,
    text: String,
}

/// Builds one request's payload. See the module docs for what it refuses.
pub struct OutboundPayloadBuilder {
    policy: OutboundPolicy,
    key: PseudonymKey,
    known_people: Vec<String>,
    known_orgs: Vec<String>,
    items: Vec<Pending>,
    question: Option<String>,
}

impl fmt::Debug for OutboundPayloadBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OutboundPayloadBuilder")
            .field("items", &self.items.len())
            .finish_non_exhaustive()
    }
}

impl OutboundPayloadBuilder {
    /// A builder for one request under `policy`. Pseudonyms use `key` (the
    /// install's `KeyClass::Pseudonym` key) with `request_nonce`, which must
    /// be fresh and random for every request so tokens cannot be linked
    /// across requests.
    #[must_use]
    pub fn new(policy: OutboundPolicy, key: &PseudonymKey, request_nonce: [u8; 16]) -> Self {
        let key = key.for_request(&request_nonce);
        Self {
            policy,
            key,
            known_people: Vec::new(),
            known_orgs: Vec::new(),
            items: Vec::new(),
            question: None,
        }
    }

    /// People and organizations from the entity store. Their names, and the
    /// parts of multi-word names, are pseudonymized wherever they appear.
    #[must_use]
    pub fn known_names(mut self, people: Vec<String>, orgs: Vec<String>) -> Self {
        self.known_people = people;
        self.known_orgs = orgs;
        self
    }

    /// Adds one context item, or refuses it.
    ///
    /// # Errors
    ///
    /// See [`OutboundError`]: local-only app or host, audio without
    /// permission, image, binary, vector.
    pub fn add(&mut self, source: ContextSource) -> Result<ItemId, OutboundError> {
        let (kind, source_id, classes, spoken, text) = match source {
            ContextSource::Image { .. } => return Err(OutboundError::Image),
            ContextSource::Binary { .. } => return Err(OutboundError::Binary),
            ContextSource::Vector { .. } => return Err(OutboundError::Vector),
            ContextSource::Frame { frame_id, bundle_id, url, text } => {
                if bundle_id.as_deref().is_some_and(|id| self.policy.local_only_app(id)) {
                    return Err(OutboundError::LocalOnlyApp);
                }
                if url.as_deref().is_some_and(|url| self.policy.local_only_url(url)) {
                    return Err(OutboundError::LocalOnlyHost);
                }
                (ItemKind::Screen, frame_id, class::SCREEN_TEXT, false, text)
            }
            ContextSource::Transcript { segment_id, text } => {
                if !self.policy.audio_allowed() {
                    return Err(OutboundError::AudioNotAllowed);
                }
                (ItemKind::Transcript, segment_id, class::AUDIO_TRANSCRIPT, true, text)
            }
            ContextSource::Entity { entity_id, name, audio_derived } => {
                if audio_derived && !self.policy.audio_allowed() {
                    return Err(OutboundError::AudioNotAllowed);
                }
                let audio = if audio_derived { class::AUDIO_TRANSCRIPT } else { 0 };
                (ItemKind::Entity, entity_id, class::ENTITY_NAMES | audio, false, name)
            }
            ContextSource::ChatTurn { turn_id, role, text, audio_derived } => {
                if audio_derived && !self.policy.audio_allowed() {
                    return Err(OutboundError::AudioNotAllowed);
                }
                let kind = match role {
                    ChatRole::User => ItemKind::UserTurn,
                    ChatRole::Assistant => ItemKind::AssistantTurn,
                };
                let audio = if audio_derived { class::AUDIO_TRANSCRIPT } else { 0 };
                (kind, turn_id, class::CHAT_HISTORY | audio, audio_derived, text)
            }
            ContextSource::LensText { lens_id, text, data_classes } => {
                let classes = data_classes
                    & (class::SCREEN_TEXT | class::AUDIO_TRANSCRIPT | class::ENTITY_NAMES);
                let audio = classes & class::AUDIO_TRANSCRIPT != 0;
                if audio && !self.policy.audio_allowed() {
                    return Err(OutboundError::AudioNotAllowed);
                }
                (ItemKind::Lens, lens_id, classes, audio, text)
            }
        };
        check_text(&text)?;
        let id = ItemId(u32::try_from(self.items.len() + 1).map_err(|_| OutboundError::TooLarge)?);
        self.items.push(Pending { id, kind, source_id, classes, spoken, text });
        Ok(id)
    }

    /// The user's question for this request. Scrubbed and pseudonymized like
    /// the items; counted as chat history.
    ///
    /// # Errors
    ///
    /// [`OutboundError::Binary`] when it is not text.
    pub fn question(&mut self, text: &str) -> Result<(), OutboundError> {
        check_text(text)?;
        self.question = Some(text.to_owned());
        Ok(())
    }

    /// Scrubs, pseudonymizes and renders. Returns the payload and the
    /// request's reverse map, which must stay local and be dropped after the
    /// answer is shown.
    ///
    /// # Errors
    ///
    /// [`OutboundError::Empty`], [`OutboundError::TooLarge`],
    /// [`OutboundError::NotText`].
    pub fn build(
        self,
        format: Arc<dyn PayloadFormat>,
    ) -> Result<(OutboundPayload, Rehydrator), OutboundError> {
        if self.items.is_empty() && self.question.is_none() {
            return Err(OutboundError::Empty);
        }
        let mut processor =
            Processor::new(&self.policy, &self.key, &self.known_people, &self.known_orgs);
        // Full names first, so a first name alone later maps to the same token.
        processor.learn(
            self.items.iter().map(|item| item.text.as_str()).chain(self.question.as_deref()),
        );
        let mut rendered = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let processed = processor.process(&item.text, item.spoken);
            rendered.push(RenderedItem {
                id: item.id,
                kind: item.kind,
                text: processed.text,
                source_id: item.source_id,
                classes: item.classes,
                redactions: processed.redactions,
                tokens: processed.tokens,
            });
        }
        let question = self.question.as_deref().map(|text| processor.process(text, false));
        let rehydrator = processor.finish();
        let payload = OutboundPayload::render(
            Arc::new(rendered),
            question.map(|q| Arc::new((q.text, q.redactions, q.tokens))),
            format,
            &[],
        )?;
        Ok((payload, rehydrator))
    }
}

fn check_text(text: &str) -> Result<(), OutboundError> {
    let trimmed = text.trim_start();
    // Bytes, not a str slice: byte 5 may sit inside a character.
    if trimmed.len() > 5 && trimmed.as_bytes()[..5].eq_ignore_ascii_case(b"data:") {
        let head: String = trimmed.chars().take(32).collect::<String>().to_lowercase();
        return Err(if head.starts_with("data:image/") {
            OutboundError::Image
        } else {
            OutboundError::Binary
        });
    }
    let total = text.chars().count();
    let control = text
        .chars()
        .filter(|c| (c.is_control() && !matches!(c, '\n' | '\r' | '\t')) || *c == '\u{fffd}')
        .count();
    if text.contains('\0') || (total > 0 && control * 10 > total) {
        return Err(OutboundError::Binary);
    }
    Ok(())
}

struct Processed {
    text: String,
    redactions: u32,
    tokens: BTreeSet<String>,
}

struct Processor<'a> {
    block: detect::BlockList,
    pseudonymize: bool,
    orgs: bool,
    people: names::KnownNames,
    known_orgs: names::KnownNames,
    tokens: pseudonym::Pseudonyms<'a>,
}

impl<'a> Processor<'a> {
    fn new(
        policy: &OutboundPolicy,
        key: &'a PseudonymKey,
        people: &[String],
        orgs: &[String],
    ) -> Self {
        Self {
            block: detect::BlockList::new(&policy.block_list),
            pseudonymize: policy.pseudonymize,
            orgs: policy.pseudonymize_orgs,
            people: names::KnownNames::new(people),
            known_orgs: names::KnownNames::new(orgs),
            tokens: pseudonym::Pseudonyms::new(key),
        }
    }

    /// Assigns tokens to the multi-word names found anywhere in the request,
    /// and links their first names to them.
    fn learn<'t>(&mut self, texts: impl Iterator<Item = &'t str>) {
        if !self.pseudonymize {
            return;
        }
        for text in texts {
            for found in names::find_people(text) {
                let parts: Vec<&str> = found.canonical.split_whitespace().collect();
                if parts.len() > 1 {
                    let token = self.tokens.token(PseudonymKind::Person, &found.canonical);
                    for part in [parts[0], parts[parts.len() - 1]] {
                        if part.chars().count() >= 3 {
                            self.tokens.alias(PseudonymKind::Person, part, &token);
                        }
                    }
                }
            }
        }
    }

    fn finish(self) -> Rehydrator {
        self.tokens.into_rehydrator()
    }

    fn spans(&self, text: &str, spoken: bool) -> Vec<Span> {
        let protected = protected_ranges(text);
        let mut spans = detector_spans(text, ScrubLevel::Strict, spoken);
        spans.extend(detect::outbound_spans(text));
        spans.extend(detect::sin_spans(text));
        spans.extend(detect::dni_spans(text));
        spans.extend(detect::iban_spans(text));
        spans.extend(detect::phone_spans(text));
        spans.extend(self.block.spans(text));
        spans.retain(|span| valid_span(text, span) && !overlaps(&protected, span.start, span.end));
        merge(spans)
    }

    fn process(&mut self, text: &str, spoken: bool) -> Processed {
        let mut redactions = 0_u32;
        let mut current = text.to_owned();
        // Detectors, repeated while a replacement exposes a new match.
        for _ in 0..8 {
            let spans = self.spans(&current, spoken);
            if spans.is_empty() {
                break;
            }
            let mut out = String::with_capacity(current.len());
            let mut cursor = 0;
            for span in &spans {
                out.push_str(&current[cursor..span.start]);
                let value = &current[span.start..span.end];
                match (self.pseudonymize, span.label) {
                    (true, Label::Email) => {
                        out.push_str(&self.tokens.token(PseudonymKind::Email, value))
                    }
                    (true, Label::Phone) => {
                        out.push_str(&self.tokens.token(PseudonymKind::Phone, value))
                    }
                    _ => {
                        out.push_str("[REDACTED:");
                        out.push_str(span.label.token());
                        out.push(']');
                        redactions += 1;
                    }
                }
                cursor = span.end;
            }
            out.push_str(&current[cursor..]);
            current = out;
        }
        if self.pseudonymize {
            current = self.replace_names(&current);
        }
        // A last pass: nothing a detector flags may remain.
        let spans = self.spans(&current, spoken);
        if !spans.is_empty() {
            redactions += u32::try_from(spans.len()).unwrap_or(u32::MAX);
            current = crate::apply::replace_spans(&current, &spans);
        }
        let tokens =
            pseudonym::token_regex().find_iter(&current).map(|m| m.as_str().to_owned()).collect();
        Processed { text: current, redactions, tokens }
    }

    fn replace_names(&mut self, text: &str) -> String {
        let protected = protected_ranges(text);
        let mut found: Vec<(names::Found, PseudonymKind)> = Vec::new();
        found.extend(self.people.find(text).into_iter().map(|f| (f, PseudonymKind::Person)));
        if self.orgs {
            found.extend(self.known_orgs.find(text).into_iter().map(|f| (f, PseudonymKind::Org)));
            found.extend(names::find_orgs(text).into_iter().map(|f| (f, PseudonymKind::Org)));
        }
        found.extend(names::find_people(text).into_iter().map(|f| (f, PseudonymKind::Person)));
        found.retain(|(f, _)| f.start < f.end && !overlaps(&protected, f.start, f.end));
        // Earliest first; at the same start the longest; known names were
        // pushed first, so they win a tie.
        found.sort_by(|(a, _), (b, _)| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        for (name, kind) in found {
            if name.start < cursor {
                continue;
            }
            out.push_str(&text[cursor..name.start]);
            out.push_str(&self.tokens.token(kind, &name.canonical));
            cursor = name.end;
        }
        out.push_str(&text[cursor..]);
        out
    }
}

/// Byte ranges of `[REDACTED:...]` markers and pseudonym tokens.
fn protected_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> =
        pseudonym::token_regex().find_iter(text).map(|m| (m.start(), m.end())).collect();
    let mut from = 0;
    while let Some(open) = text[from..].find("[REDACTED:") {
        let start = from + open;
        match text[start..].find(']') {
            Some(close) => {
                ranges.push((start, start + close + 1));
                from = start + close + 1;
            }
            None => break,
        }
    }
    ranges
}

fn overlaps(ranges: &[(usize, usize)], start: usize, end: usize) -> bool {
    ranges.iter().any(|(a, b)| start < *b && *a < end)
}

type Question = Arc<(String, u32, BTreeSet<String>)>;

/// The exact bytes for one request, and what is in them. Only
/// [`OutboundPayloadBuilder`] makes one. Cloning is cheap; the bytes are
/// what the preview shows and what the broker sends.
#[derive(Clone)]
pub struct OutboundPayload {
    bytes: Arc<Vec<u8>>,
    items: Arc<Vec<RenderedItem>>,
    removed: Vec<ItemId>,
    question: Option<Question>,
    format: Arc<dyn PayloadFormat>,
}

impl OutboundPayload {
    fn render(
        items: Arc<Vec<RenderedItem>>,
        question: Option<Question>,
        format: Arc<dyn PayloadFormat>,
        removed: &[ItemId],
    ) -> Result<Self, OutboundError> {
        let kept: Vec<RenderedItem> =
            items.iter().filter(|item| !removed.contains(&item.id)).cloned().collect();
        if kept.is_empty() && question.is_none() {
            return Err(OutboundError::Empty);
        }
        let bytes = format.render(&RenderInput {
            items: &kept,
            question: question.as_ref().map(|q| q.0.as_str()),
        });
        if bytes.len() > MAX_OUTBOUND_BYTES {
            return Err(OutboundError::TooLarge);
        }
        if std::str::from_utf8(&bytes).is_err() {
            return Err(OutboundError::NotText);
        }
        Ok(Self { bytes: Arc::new(bytes), items, removed: removed.to_vec(), question, format })
    }

    /// The same request without `removed` items (the preview's "remove").
    /// Ids already removed may be listed again.
    ///
    /// # Errors
    ///
    /// [`OutboundError::UnknownItem`] for an id not in the request;
    /// [`OutboundError::Empty`] when nothing would be left.
    pub fn without(&self, removed: &[ItemId]) -> Result<Self, OutboundError> {
        if removed.iter().any(|id| !self.items.iter().any(|item| item.id == *id)) {
            return Err(OutboundError::UnknownItem);
        }
        let mut all = self.removed.clone();
        all.extend_from_slice(removed);
        all.sort_unstable();
        all.dedup();
        Self::render(Arc::clone(&self.items), self.question.clone(), Arc::clone(&self.format), &all)
    }

    /// The bytes to send.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The bytes as text: exactly what the preview shows.
    #[must_use]
    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.bytes).unwrap_or_default()
    }

    /// Length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Never true: an empty payload is refused.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// SHA-256 of [`Self::bytes`].
    #[must_use]
    pub fn sha256(&self) -> [u8; 32] {
        Sha256::digest(self.bytes.as_slice()).into()
    }

    /// The items still in the request.
    pub fn items(&self) -> impl Iterator<Item = &RenderedItem> {
        self.items.iter().filter(|item| !self.removed.contains(&item.id))
    }

    /// Data-class bits of what is still in the request.
    #[must_use]
    pub fn data_classes(&self) -> u32 {
        let question = if self.question.is_some() { class::CHAT_HISTORY } else { 0 };
        self.items().fold(question, |bits, item| bits | item.classes)
    }

    /// Spans redacted in what is still in the request.
    #[must_use]
    pub fn redaction_count(&self) -> u32 {
        let question = self.question.as_ref().map_or(0, |q| q.1);
        self.items().fold(question, |sum, item| sum.saturating_add(item.redactions))
    }

    /// Distinct pseudonym tokens in what is still in the request.
    #[must_use]
    pub fn pseudonym_count(&self) -> u32 {
        let mut all: BTreeSet<&str> =
            self.items().flat_map(|item| item.tokens.iter().map(String::as_str)).collect();
        if let Some(question) = &self.question {
            all.extend(question.2.iter().map(String::as_str));
        }
        u32::try_from(all.len()).unwrap_or(u32::MAX)
    }

    /// The format that rendered it.
    #[must_use]
    pub fn format_name(&self) -> &'static str {
        self.format.name()
    }
}

impl fmt::Debug for OutboundPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OutboundPayload")
            .field("bytes", &self.bytes.len())
            .field("items", &self.items().count())
            .finish_non_exhaustive()
    }
}

/// Builds the compiled outbound patterns and the name list now.
pub fn warm_up() {
    detect::warm_up();
    names::warm_up();
}

#[cfg(test)]
mod tests;
