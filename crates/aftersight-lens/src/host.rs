//! The data in each invocation's `Store`: limits, stop reasons, and the host
//! side of every lens import (P2-15 runtime, P2-17 capability broker).
//!
//! Order of checks in every host function: the run's own stop conditions
//! (deadline, revoked permit, host-call budget) first, then the capability,
//! then input shape and size caps, then the service, then the host's own
//! bounds and scope filters on what comes back. A refusal the lens should
//! see is a typed [`Error`], and it is counted; only the run's stop
//! conditions and misuse trap.
//!
//! What the host enforces itself, whatever the service returns:
//!
//! - every record carries `untrusted: true`;
//! - at most [`QUERY_ITEMS_MAX`] items and [`QUERY_CALL_TEXT_MAX`] bytes of
//!   text per query call, and [`QUERY_RUN_TEXT_MAX`] per run;
//! - items outside the lens's read capabilities are dropped (a frame needs
//!   `read:screen`, a transcript `read:audio`, a person `read:people`,
//!   another entity or an episode `read:memory`);
//! - storage values are sealed with the lens key before the service sees
//!   them, and every cited source was received by the lens;
//! - suggestions are scrubbed again, made inert plain text and labelled
//!   "from <lens name>";
//! - egress is `POST`, a text body, a URL-safe path without a query, and
//!   `accept`/`content-type` headers only, to a host the lens holds.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use aftersight_core::{Clock, LensId};
use aftersight_crypto::LensKey;
use aftersight_governor::Permit;
use aftersight_scrub::outbound::class;
use wasmtime::ResourceLimiter;

use crate::bindings::aftersight::lens::egress::{Header, Method, Response};
use crate::bindings::aftersight::lens::llm::Answer;
use crate::bindings::aftersight::lens::query::{EntityFilters, SearchFilters, TranscriptSegment};
use crate::bindings::aftersight::lens::types::{
    Entity, Episode, Error, Hit, Meeting, SourceRef, SuggestionDraft, TimeRange,
};
use crate::bindings::aftersight::lens::{clock, egress, llm, log, query, storage, suggest, types};
use crate::bindings::wasi_random::wasi::random::random as wasi_random;
use crate::capability::{Capability, GrantedCaps};
use crate::limits::{
    LensLimits, EGRESS_BODY_MAX, EGRESS_HEADERS_ALLOWED, EGRESS_HEADERS_MAX,
    EGRESS_HEADER_NAME_MAX, EGRESS_PATH_MAX, EGRESS_RESPONSE_MAX, LLM_QUESTION_MAX,
    LOG_MESSAGE_MAX, MAX_HOST_CALLS, MAX_INSTANCES, MAX_MEMORIES, MAX_SOURCES, MAX_TABLES,
    MAX_TABLE_ELEMENTS, QUERY_CALL_TEXT_MAX, QUERY_ITEMS_MAX, QUERY_RUN_TEXT_MAX, QUERY_TEXT_MAX,
    RANDOM_BYTES_MAX, STORAGE_KEY_MAX, STORAGE_LIST_MAX, STORAGE_QUOTA, STORAGE_VALUE_MAX,
    SUGGESTIONS_PER_RUN_MAX, SUGGESTION_BODY_MAX, SUGGESTION_TITLE_MAX,
};
use crate::services::{EgressCall, LensCtx, LensServices, PreparedSuggestion};

/// Longest egress header value, bytes.
const EGRESS_HEADER_VALUE_LIMIT: usize = 256;

/// Why the host stopped a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// The wall-clock limit passed.
    Deadline,
    /// The governor revoked the permit (capture or higher-priority work).
    Revoked,
    /// The lens called a host function in a way no well-formed lens does.
    Misuse(&'static str),
}

/// A trap raised by the host. The message is fixed text, never lens data.
#[derive(Debug, thiserror::Error)]
#[error("lens stopped by the host: {0}")]
pub(crate) struct HostStop(pub(crate) &'static str);

/// Memory, table and instance limits for one invocation; records the peak.
pub(crate) struct Limiter {
    memory_cap: usize,
    memory_used: usize,
    pub(crate) peak: usize,
    pub(crate) hit: bool,
}

impl Limiter {
    pub(crate) const fn new(memory_cap: usize) -> Self {
        Self { memory_cap, memory_used: 0, peak: 0, hit: false }
    }
}

impl ResourceLimiter for Limiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let total = self.memory_used.saturating_sub(current).saturating_add(desired);
        if total > self.memory_cap {
            self.hit = true;
            // Trap at once rather than return -1 from memory.grow: the run is
            // over either way, and the outcome is then always `memory`.
            return Err(wasmtime::Error::new(HostStop("memory limit")));
        }
        self.memory_used = total;
        self.peak = self.peak.max(total);
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > MAX_TABLE_ELEMENTS {
            self.hit = true;
            return Err(wasmtime::Error::new(HostStop("table limit")));
        }
        Ok(true)
    }

    fn instances(&self) -> usize {
        MAX_INSTANCES
    }

    fn tables(&self) -> usize {
        MAX_TABLES
    }

    fn memories(&self) -> usize {
        MAX_MEMORIES
    }
}

// ------------------------------------------------------------ call counts

/// One capability-gated host call, for the per-run counts in `lens_runs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Search,
    FrameText,
    Transcript,
    Meetings,
    Entities,
    Episodes,
    StorageGet,
    StoragePut,
    StorageDelete,
    StorageList,
    Suggest,
    Egress,
    Llm,
}

const CALLS: usize = 13;

impl Call {
    const fn index(self) -> usize {
        self as usize
    }

    /// The name in `lens_runs.cap_calls`.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Search => "query.search",
            Self::FrameText => "query.get-frame-text",
            Self::Transcript => "query.get-transcript",
            Self::Meetings => "query.list-meetings",
            Self::Entities => "query.list-entities",
            Self::Episodes => "query.list-episodes",
            Self::StorageGet => "storage.get",
            Self::StoragePut => "storage.put",
            Self::StorageDelete => "storage.delete",
            Self::StorageList => "storage.list",
            Self::Suggest => "suggest.emit",
            Self::Egress => "egress.request",
            Self::Llm => "llm.ask",
        }
    }

    const ALL: [Self; CALLS] = [
        Self::Search,
        Self::FrameText,
        Self::Transcript,
        Self::Meetings,
        Self::Entities,
        Self::Episodes,
        Self::StorageGet,
        Self::StoragePut,
        Self::StorageDelete,
        Self::StorageList,
        Self::Suggest,
        Self::Egress,
        Self::Llm,
    ];
}

/// Counts for one call name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallCount {
    /// Succeeded.
    pub ok: u32,
    /// Refused as `not-granted`.
    pub denied: u32,
    /// Any other typed error.
    pub error: u32,
}

/// A run's capability-gated host calls: counts only, never arguments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallTally {
    counts: [CallCount; CALLS],
}

impl CallTally {
    fn add<T>(&mut self, call: Call, result: &Result<T, Error>) {
        let count = &mut self.counts[call.index()];
        match result {
            Ok(_) => count.ok = count.ok.saturating_add(1),
            Err(Error::NotGranted) => count.denied = count.denied.saturating_add(1),
            Err(_) => count.error = count.error.saturating_add(1),
        }
    }

    /// The counts for one call name (`query.search`, `storage.put`, ...).
    #[must_use]
    pub fn get(&self, name: &str) -> CallCount {
        Call::ALL
            .iter()
            .find(|call| call.name() == name)
            .map_or_else(CallCount::default, |call| self.counts[call.index()])
    }

    /// Calls refused as `not-granted`, all names together.
    #[must_use]
    pub fn denied(&self) -> u32 {
        self.counts.iter().map(|count| count.denied).sum()
    }

    /// The `lens_runs.cap_calls` JSON: names with at least one call.
    #[must_use]
    pub fn to_json(self) -> String {
        let mut out = String::from("{");
        let mut first = true;
        for call in Call::ALL {
            let count = self.counts[call.index()];
            if count == CallCount::default() {
                continue;
            }
            if !first {
                out.push(',');
            }
            first = false;
            out.push('"');
            out.push_str(call.name());
            out.push_str("\":{\"ok\":");
            out.push_str(&count.ok.to_string());
            out.push_str(",\"denied\":");
            out.push_str(&count.denied.to_string());
            out.push_str(",\"error\":");
            out.push_str(&count.error.to_string());
            out.push('}');
        }
        out.push('}');
        out
    }
}

// ------------------------------------------------------------ host state

/// A source the lens received, as an ordered key.
fn source_key(source: &SourceRef) -> (u8, i64) {
    match *source {
        SourceRef::Frame(id) => (0, id),
        SourceRef::Transcript(id) => (1, id),
        SourceRef::Entity(id) => (2, id),
        SourceRef::Episode(id) => (3, id),
    }
}

fn source_from_key((kind, id): (u8, i64)) -> SourceRef {
    match kind {
        0 => SourceRef::Frame(id),
        1 => SourceRef::Transcript(id),
        2 => SourceRef::Entity(id),
        _ => SourceRef::Episode(id),
    }
}

/// Everything one invocation's `Store` holds.
pub(crate) struct HostState {
    pub(crate) lens: LensId,
    name: Arc<str>,
    caps: Arc<GrantedCaps>,
    key: Option<Arc<LensKey>>,
    services: Arc<dyn LensServices>,
    clock: Arc<dyn Clock>,
    pub(crate) limiter: Limiter,
    pub(crate) deadline: Instant,
    pub(crate) permit: Option<Permit>,
    pub(crate) stop: Option<Stop>,
    pub(crate) tally: CallTally,
    calls: u32,
    suggestions: u32,
    text_read: usize,
    received: BTreeSet<(u8, i64)>,
}

/// What a lens holds, as [`HostState::new`] needs it.
pub(crate) struct Grant {
    pub(crate) name: Arc<str>,
    pub(crate) caps: Arc<GrantedCaps>,
    pub(crate) key: Option<Arc<LensKey>>,
}

impl HostState {
    pub(crate) fn new(
        lens: LensId,
        grant: Grant,
        services: Arc<dyn LensServices>,
        clock: Arc<dyn Clock>,
        limits: &LensLimits,
        permit: Option<Permit>,
    ) -> Self {
        Self {
            lens,
            name: grant.name,
            caps: grant.caps,
            key: grant.key,
            services,
            clock,
            limiter: Limiter::new(limits.memory_bytes),
            deadline: Instant::now() + limits.wall_timeout,
            permit,
            stop: None,
            tally: CallTally::default(),
            calls: 0,
            suggestions: 0,
            text_read: 0,
            received: BTreeSet::new(),
        }
    }

    /// The event's own ids count as received.
    pub(crate) fn receive_event(&mut self, event: &types::LensEvent) {
        if let types::LensEvent::EpisodeEnded(id) = *event {
            self.received.insert(source_key(&SourceRef::Episode(id)));
        }
    }

    /// Everything the lens received in this run.
    pub(crate) fn receipts(&self) -> Vec<SourceRef> {
        self.received.iter().copied().map(source_from_key).collect()
    }

    fn stop_with(&mut self, stop: Stop, why: &'static str) -> wasmtime::Error {
        self.stop.get_or_insert(stop);
        wasmtime::Error::new(HostStop(why))
    }

    /// Run-level checks at every epoch tick (from wasm) and every host call.
    pub(crate) fn check_run(&mut self) -> wasmtime::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(self.stop_with(Stop::Deadline, "wall-clock limit"));
        }
        if self.permit.as_ref().is_some_and(Permit::should_yield) {
            return Err(self.stop_with(Stop::Revoked, "permit revoked"));
        }
        Ok(())
    }

    /// [`Self::check_run`] plus the host-call budget.
    fn enter(&mut self) -> wasmtime::Result<()> {
        self.check_run()?;
        self.calls += 1;
        if self.calls > MAX_HOST_CALLS {
            return Err(self.stop_with(Stop::Misuse("host_calls"), "too many host calls"));
        }
        Ok(())
    }

    /// Counts the call and hands its result to the lens.
    #[allow(clippy::unnecessary_wraps)]
    fn done<T>(
        &mut self,
        call: Call,
        result: Result<T, Error>,
    ) -> wasmtime::Result<Result<T, Error>> {
        self.tally.add(call, &result);
        Ok(result)
    }

    fn ctx(&self) -> LensCtx<'_> {
        LensCtx { lens: self.lens, name: &self.name, caps: &self.caps, deadline: self.deadline }
    }

    fn has(&self, cap: &Capability) -> bool {
        self.caps.has(cap)
    }

    fn require(&self, cap: &Capability) -> Result<(), Error> {
        if self.has(cap) {
            Ok(())
        } else {
            Err(Error::NotGranted)
        }
    }

    fn require_any(&self, caps: &[Capability]) -> Result<(), Error> {
        if caps.iter().any(|cap| self.has(cap)) {
            Ok(())
        } else {
            Err(Error::NotGranted)
        }
    }

    /// May the lens see this record at all?
    fn in_scope(&self, source: &SourceRef) -> bool {
        match source {
            SourceRef::Frame(_) => self.has(&Capability::ReadScreen),
            SourceRef::Transcript(_) => self.has(&Capability::ReadAudio),
            SourceRef::Entity(_) => {
                self.has(&Capability::ReadMemory) || self.has(&Capability::ReadPeople)
            }
            SourceRef::Episode(_) => self.has(&Capability::ReadMemory),
        }
    }

    fn receive(&mut self, source: &SourceRef) {
        self.received.insert(source_key(source));
    }

    fn cites_only_received(&self, sources: &[SourceRef]) -> bool {
        sources.iter().all(|source| {
            self.received.contains(&source_key(source))
                || self.services.was_received(self.lens, source)
        })
    }

    /// The text budget for one call: what is left of the run's 1 MB, at most
    /// 16 KB. `rate-limited` once the run has read it all.
    fn text_budget(&self) -> Result<Budget, Error> {
        let left = QUERY_RUN_TEXT_MAX.saturating_sub(self.text_read);
        if left == 0 {
            return Err(Error::RateLimited);
        }
        Ok(Budget { left: left.min(QUERY_CALL_TEXT_MAX), used: 0 })
    }

    fn spend(&mut self, budget: &Budget) {
        self.text_read = self.text_read.saturating_add(budget.used);
    }

    /// The data classes a lens's request body may carry: what its read
    /// capabilities let it see.
    fn data_classes(&self) -> u32 {
        let mut classes = 0;
        if self.has(&Capability::ReadScreen) {
            classes |= class::SCREEN_TEXT;
        }
        if self.has(&Capability::ReadAudio) {
            classes |= class::AUDIO_TRANSCRIPT;
        }
        if self.has(&Capability::ReadMemory) || self.has(&Capability::ReadPeople) {
            // Entity names, and episode titles made from screen text.
            classes |= class::ENTITY_NAMES | class::SCREEN_TEXT;
        }
        classes
    }
}

// ------------------------------------------------------------ text bounds

/// Text bytes left for one call.
struct Budget {
    left: usize,
    used: usize,
}

impl Budget {
    /// Cuts `text` to what is left and takes it. `false` once nothing is left
    /// (the item should be dropped).
    fn fit(&mut self, text: &mut String) -> bool {
        if self.left == 0 {
            text.clear();
            return false;
        }
        let kept = cut(text, self.left).len();
        text.truncate(kept);
        self.left -= kept;
        self.used += kept;
        true
    }

    fn fit_opt(&mut self, text: &mut Option<String>) {
        if let Some(inner) = text.as_mut() {
            self.fit(inner);
        }
    }

    const fn exhausted(&self) -> bool {
        self.left == 0
    }
}

/// Cuts `text` to at most `max` bytes on a character boundary.
pub(crate) fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn limit_of(requested: u32) -> usize {
    match usize::try_from(requested) {
        Ok(0) | Err(_) => QUERY_ITEMS_MAX,
        Ok(n) => n.min(QUERY_ITEMS_MAX),
    }
}

const fn range_ok(range: &TimeRange) -> bool {
    range.from_ms <= range.to_ms
}

fn key_ok(key: &str) -> bool {
    !key.is_empty() && key.len() <= STORAGE_KEY_MAX
}

// -------------------------------------------------------- suggestion text

/// Characters that reorder or hide text: bidi controls and zero-width marks.
const fn invisible(ch: char) -> bool {
    matches!(ch,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// Finds `close` in `chars[from..]` on the same line, within `max` chars.
fn find_close(chars: &[char], from: usize, close: char, max: usize) -> Option<usize> {
    chars.iter().enumerate().skip(from).take(max).find_map(|(at, ch)| match *ch {
        '\n' => Some(None),
        c if c == close => Some(Some(at)),
        _ => None,
    })?
}

/// Plain, inert text: scrubbed, no control or invisible characters, and no
/// markdown image, link or HTML tag that any renderer could turn live.
/// `![alt](url)` becomes `alt`, `[text](url)` becomes `text`, `<tag ...>`
/// is removed. Bare URLs stay as text.
pub(crate) fn inert_text(text: &str) -> String {
    let scrubbed = aftersight_scrub::scrub(text, aftersight_scrub::ScrubLevel::Strict).text;
    let chars: Vec<char> = scrubbed
        .chars()
        .filter(|ch| !invisible(*ch) && (!ch.is_control() || *ch == '\n' || *ch == '\t'))
        .collect();
    let mut out = String::with_capacity(scrubbed.len());
    let mut at = 0;
    while at < chars.len() {
        let ch = chars[at];
        let bang = ch == '!' && chars.get(at + 1) == Some(&'[');
        if ch == '[' || bang {
            let open = if bang { at + 1 } else { at };
            if let Some(close) = find_close(&chars, open + 1, ']', 1_024) {
                if chars.get(close + 1) == Some(&'(') {
                    if let Some(end) = find_close(&chars, close + 2, ')', 2_048) {
                        out.extend(&chars[open + 1..close]);
                        at = end + 1;
                        continue;
                    }
                }
            }
        }
        if ch == '<'
            && chars.get(at + 1).is_some_and(|c| c.is_ascii_alphabetic() || *c == '/' || *c == '!')
        {
            if let Some(end) = find_close(&chars, at + 1, '>', 2_048) {
                at = end + 1;
                continue;
            }
        }
        out.push(ch);
        at += 1;
    }
    out
}

// ---------------------------------------------------------- egress shape

fn unchanged_by_scrub(text: &str) -> bool {
    aftersight_scrub::scrub(text, aftersight_scrub::ScrubLevel::Strict).spans.is_empty()
}

/// A path the preview can show as is: `/`, URL-safe characters, no query or
/// fragment, no dot segments, nothing the scrubber would redact.
fn path_ok(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= EGRESS_PATH_MAX
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~/%".contains(&b))
        && !path.split('/').any(|segment| segment == "." || segment == "..")
        && unchanged_by_scrub(path)
}

fn header_ok(header: &Header) -> Option<(String, String)> {
    let name = header.name.to_ascii_lowercase();
    let value = header.value.trim();
    let allowed = EGRESS_HEADERS_ALLOWED.contains(&name.as_str())
        && !value.is_empty()
        && value.len() <= EGRESS_HEADER_VALUE_LIMIT
        && value.bytes().all(|b| (0x20..0x7f).contains(&b))
        && unchanged_by_scrub(value);
    allowed.then(|| (name, value.to_owned()))
}

/// `text/*`, JSON, XML, or no content type at all.
fn text_content_type(content_type: Option<&str>) -> bool {
    let Some(content_type) = content_type else {
        return true;
    };
    let essence = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    essence.starts_with("text/")
        || essence == "application/json"
        || essence == "application/xml"
        || essence.ends_with("+json")
        || essence.ends_with("+xml")
}

// ------------------------------------------------------------- interfaces

impl types::Host for HostState {}

impl HostState {
    fn search_inner(&mut self, query: &str, filters: &SearchFilters) -> Result<Vec<Hit>, Error> {
        self.require_any(&[Capability::ReadScreen, Capability::ReadAudio])?;
        if query.len() > QUERY_TEXT_MAX
            || filters.app.as_ref().is_some_and(|app| app.len() > STORAGE_KEY_MAX)
        {
            return Err(Error::TooLarge);
        }
        if filters.range.as_ref().is_some_and(|range| !range_ok(range)) {
            return Err(Error::InvalidInput);
        }
        let mut budget = self.text_budget()?;
        let limit = limit_of(filters.limit);
        let hits = self.services.search(&self.ctx(), query, filters, limit)?;
        let mut out = Vec::with_capacity(hits.len().min(limit));
        for mut hit in hits {
            if out.len() >= limit || budget.exhausted() {
                break;
            }
            if !self.in_scope(&hit.source) {
                continue;
            }
            budget.fit_opt(&mut hit.app);
            if !budget.fit(&mut hit.snippet) {
                break;
            }
            hit.untrusted = true;
            out.push(hit);
        }
        self.spend(&budget);
        for hit in &out {
            self.receive(&hit.source);
        }
        Ok(out)
    }

    fn frame_text_inner(&mut self, id: i64) -> Result<Option<String>, Error> {
        self.require(&Capability::ReadScreen)?;
        let mut budget = self.text_budget()?;
        let mut text = self.services.frame_text(&self.ctx(), id)?;
        if let Some(inner) = text.as_mut() {
            budget.fit(inner);
            self.receive(&SourceRef::Frame(id));
        }
        self.spend(&budget);
        Ok(text)
    }

    fn transcript_inner(
        &mut self,
        meeting: i64,
        after: Option<i64>,
    ) -> Result<Vec<TranscriptSegment>, Error> {
        self.require(&Capability::ReadAudio)?;
        let mut budget = self.text_budget()?;
        let segments = self.services.transcript(&self.ctx(), meeting, after, QUERY_ITEMS_MAX)?;
        let mut out = Vec::with_capacity(segments.len().min(QUERY_ITEMS_MAX));
        for mut segment in segments {
            if out.len() >= QUERY_ITEMS_MAX || budget.exhausted() {
                break;
            }
            let kept = cut(&segment.speaker, 64).len();
            segment.speaker.truncate(kept);
            budget.fit(&mut segment.speaker);
            if !budget.fit(&mut segment.text) {
                break;
            }
            segment.untrusted = true;
            out.push(segment);
        }
        self.spend(&budget);
        for segment in &out {
            self.receive(&SourceRef::Transcript(segment.id));
        }
        Ok(out)
    }

    fn meetings_inner(&mut self, range: &TimeRange) -> Result<Vec<Meeting>, Error> {
        self.require(&Capability::ReadAudio)?;
        if !range_ok(range) {
            return Err(Error::InvalidInput);
        }
        let mut budget = self.text_budget()?;
        let meetings = self.services.meetings(&self.ctx(), range, QUERY_ITEMS_MAX)?;
        let mut out = Vec::with_capacity(meetings.len().min(QUERY_ITEMS_MAX));
        for mut meeting in meetings {
            if out.len() >= QUERY_ITEMS_MAX || budget.exhausted() {
                break;
            }
            budget.fit_opt(&mut meeting.title);
            budget.fit_opt(&mut meeting.app);
            meeting.untrusted = true;
            out.push(meeting);
        }
        self.spend(&budget);
        Ok(out)
    }

    fn entities_inner(&mut self, filters: &EntityFilters) -> Result<Vec<Entity>, Error> {
        self.require_any(&[Capability::ReadMemory, Capability::ReadPeople])?;
        let people = self.has(&Capability::ReadPeople);
        let others = self.has(&Capability::ReadMemory);
        // Asking for a kind outside the grants is a refusal, not an empty
        // list: the lens must be able to tell them apart.
        match filters.kind.as_deref() {
            Some("person") if !people => return Err(Error::NotGranted),
            Some(kind) if kind != "person" && !others => return Err(Error::NotGranted),
            _ => {}
        }
        let too_long = |text: &Option<String>| text.as_ref().is_some_and(|t| t.len() > 256);
        if too_long(&filters.kind) || too_long(&filters.name_prefix) {
            return Err(Error::TooLarge);
        }
        let mut budget = self.text_budget()?;
        let limit = limit_of(filters.limit);
        let entities = self.services.entities(&self.ctx(), filters, limit)?;
        let mut out = Vec::with_capacity(entities.len().min(limit));
        for mut entity in entities {
            if out.len() >= limit || budget.exhausted() {
                break;
            }
            let allowed = if entity.kind == "person" { people } else { others };
            if !allowed {
                continue;
            }
            budget.fit(&mut entity.kind);
            if !budget.fit(&mut entity.name) {
                break;
            }
            entity.untrusted = true;
            out.push(entity);
        }
        self.spend(&budget);
        for entity in &out {
            self.receive(&SourceRef::Entity(entity.id));
        }
        Ok(out)
    }

    fn episodes_inner(&mut self, range: &TimeRange) -> Result<Vec<Episode>, Error> {
        self.require(&Capability::ReadMemory)?;
        if !range_ok(range) {
            return Err(Error::InvalidInput);
        }
        let mut budget = self.text_budget()?;
        let episodes = self.services.episodes(&self.ctx(), range, QUERY_ITEMS_MAX)?;
        let mut out = Vec::with_capacity(episodes.len().min(QUERY_ITEMS_MAX));
        for mut episode in episodes {
            if out.len() >= QUERY_ITEMS_MAX || budget.exhausted() {
                break;
            }
            episode.apps.truncate(8);
            for app in &mut episode.apps {
                budget.fit(app);
            }
            if !budget.fit(&mut episode.title) {
                break;
            }
            episode.untrusted = true;
            out.push(episode);
        }
        self.spend(&budget);
        for episode in &out {
            self.receive(&SourceRef::Episode(episode.id));
        }
        Ok(out)
    }
}

impl query::Host for HostState {
    fn search(
        &mut self,
        query: String,
        filters: SearchFilters,
    ) -> wasmtime::Result<Result<Vec<Hit>, Error>> {
        self.enter()?;
        let result = self.search_inner(&query, &filters);
        self.done(Call::Search, result)
    }

    fn get_frame_text(&mut self, id: i64) -> wasmtime::Result<Result<Option<String>, Error>> {
        self.enter()?;
        let result = self.frame_text_inner(id);
        self.done(Call::FrameText, result)
    }

    fn get_transcript(
        &mut self,
        meeting_id: i64,
        after: Option<i64>,
    ) -> wasmtime::Result<Result<Vec<TranscriptSegment>, Error>> {
        self.enter()?;
        let result = self.transcript_inner(meeting_id, after);
        self.done(Call::Transcript, result)
    }

    fn list_meetings(&mut self, range: TimeRange) -> wasmtime::Result<Result<Vec<Meeting>, Error>> {
        self.enter()?;
        let result = self.meetings_inner(&range);
        self.done(Call::Meetings, result)
    }

    fn list_entities(
        &mut self,
        filters: EntityFilters,
    ) -> wasmtime::Result<Result<Vec<Entity>, Error>> {
        self.enter()?;
        let result = self.entities_inner(&filters);
        self.done(Call::Entities, result)
    }

    fn list_episodes(&mut self, range: TimeRange) -> wasmtime::Result<Result<Vec<Episode>, Error>> {
        self.enter()?;
        let result = self.episodes_inner(&range);
        self.done(Call::Episodes, result)
    }
}

impl HostState {
    fn storage_key(&self) -> Result<Arc<LensKey>, Error> {
        self.key.clone().ok_or(Error::Unavailable)
    }

    fn get_inner(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.require(&Capability::Storage)?;
        if !key_ok(key) {
            return Err(Error::InvalidInput);
        }
        let lens_key = self.storage_key()?;
        let Some(sealed) = self.services.storage_get(&self.ctx(), key)? else {
            return Ok(None);
        };
        let Ok(plain) = aftersight_crypto::open_lens_value(&lens_key, self.lens, key, &sealed)
        else {
            tracing::warn!(lens = self.lens.as_raw(), "lens storage value failed to open");
            return Err(Error::Unavailable);
        };
        Ok(Some(plain.to_vec()))
    }

    fn put_inner(&self, key: &str, value: &[u8], sources: &[SourceRef]) -> Result<(), Error> {
        self.require(&Capability::Storage)?;
        if !key_ok(key) {
            return Err(Error::InvalidInput);
        }
        if value.len() > STORAGE_VALUE_MAX || sources.len() > MAX_SOURCES {
            return Err(Error::TooLarge);
        }
        if !self.cites_only_received(sources) {
            return Err(Error::InvalidInput);
        }
        let lens_key = self.storage_key()?;
        let sealed = aftersight_crypto::seal_lens_value(&lens_key, self.lens, key, value)
            .map_err(|_| Error::Unavailable)?;
        let ctx = self.ctx();
        let used = self.services.storage_usage(&ctx)?;
        let old = self.services.storage_entry_len(&ctx, key)?.unwrap_or(0);
        let new = (key.len() + sealed.len()) as u64;
        if used.saturating_sub(old).saturating_add(new) > STORAGE_QUOTA {
            return Err(Error::QuotaExceeded);
        }
        let mut sources = sources.to_vec();
        sources.sort_by_key(source_key);
        sources.dedup_by_key(|source| source_key(source));
        self.services.storage_put(&ctx, key, &sealed, &sources)
    }

    fn delete_inner(&self, key: &str) -> Result<bool, Error> {
        self.require(&Capability::Storage)?;
        if !key_ok(key) {
            return Err(Error::InvalidInput);
        }
        self.services.storage_delete(&self.ctx(), key)
    }

    fn list_inner(&self, prefix: &str) -> Result<Vec<String>, Error> {
        self.require(&Capability::Storage)?;
        if prefix.len() > STORAGE_KEY_MAX {
            return Err(Error::InvalidInput);
        }
        let mut keys = self.services.storage_list(&self.ctx(), prefix, STORAGE_LIST_MAX)?;
        keys.truncate(STORAGE_LIST_MAX);
        Ok(keys)
    }
}

impl storage::Host for HostState {
    fn get(&mut self, key: String) -> wasmtime::Result<Result<Option<Vec<u8>>, Error>> {
        self.enter()?;
        let result = self.get_inner(&key);
        self.done(Call::StorageGet, result)
    }

    fn put(
        &mut self,
        key: String,
        value: Vec<u8>,
        sources: Vec<SourceRef>,
    ) -> wasmtime::Result<Result<(), Error>> {
        self.enter()?;
        let result = self.put_inner(&key, &value, &sources);
        self.done(Call::StoragePut, result)
    }

    fn delete(&mut self, key: String) -> wasmtime::Result<Result<bool, Error>> {
        self.enter()?;
        let result = self.delete_inner(&key);
        self.done(Call::StorageDelete, result)
    }

    fn list(&mut self, prefix: String) -> wasmtime::Result<Result<Vec<String>, Error>> {
        self.enter()?;
        let result = self.list_inner(&prefix);
        self.done(Call::StorageList, result)
    }
}

impl HostState {
    fn emit_inner(&mut self, draft: &SuggestionDraft) -> Result<i64, Error> {
        self.require(&Capability::Suggest)?;
        if draft.title.trim().is_empty() || draft.sources.is_empty() {
            return Err(Error::InvalidInput);
        }
        if draft.title.len() > SUGGESTION_TITLE_MAX
            || draft.body.len() > SUGGESTION_BODY_MAX
            || draft.sources.len() > MAX_SOURCES
        {
            return Err(Error::TooLarge);
        }
        if !self.cites_only_received(&draft.sources) {
            return Err(Error::InvalidInput);
        }
        if self.suggestions >= SUGGESTIONS_PER_RUN_MAX {
            return Err(Error::RateLimited);
        }
        let title = inert_text(&draft.title).replace(['\n', '\t'], " ");
        let title = title.trim();
        if title.is_empty() {
            return Err(Error::InvalidInput);
        }
        let mut body = inert_text(&draft.body).trim_end().to_owned();
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str("from ");
        body.push_str(&self.name);
        let mut sources = draft.sources.clone();
        sources.sort_by_key(source_key);
        sources.dedup_by_key(|source| source_key(source));
        let prepared = PreparedSuggestion {
            title: cut(title, SUGGESTION_TITLE_MAX).to_owned(),
            body,
            sources,
        };
        let emitted = self.services.emit_suggestion(&self.ctx(), &prepared)?;
        self.suggestions += 1;
        Ok(emitted)
    }
}

impl suggest::Host for HostState {
    fn emit(&mut self, draft: SuggestionDraft) -> wasmtime::Result<Result<i64, Error>> {
        self.enter()?;
        let result = self.emit_inner(&draft);
        self.done(Call::Suggest, result)
    }
}

impl HostState {
    fn request_inner(
        &self,
        host: String,
        method: Method,
        path: String,
        headers: &[Header],
        body: Option<String>,
    ) -> Result<Response, Error> {
        if !self.caps.egress_to(&host) {
            return Err(Error::NotGranted);
        }
        // A body is made from what the lens received, and is declared to the
        // user by data class. A lens that can read nothing has neither: refuse
        // now, not after the user has approved a preview the broker must then
        // refuse for naming no class.
        let data_classes = self.data_classes();
        if data_classes == 0 {
            return Err(Error::NotGranted);
        }
        let headers_too_large = headers.len() > EGRESS_HEADERS_MAX
            || headers.iter().any(|header| {
                header.name.len() > EGRESS_HEADER_NAME_MAX
                    || header.value.len() > EGRESS_HEADER_VALUE_LIMIT
            });
        if path.len() > EGRESS_PATH_MAX
            || headers_too_large
            || body.as_ref().is_some_and(|body| body.len() > EGRESS_BODY_MAX)
        {
            return Err(Error::TooLarge);
        }
        if method != Method::Post || !path_ok(&path) {
            return Err(Error::InvalidInput);
        }
        let Some(body) = body.filter(|body| !body.is_empty()) else {
            return Err(Error::InvalidInput);
        };
        let headers = headers.iter().map(header_ok).collect::<Option<Vec<_>>>();
        let Some(headers) = headers else {
            return Err(Error::InvalidInput);
        };
        let call = EgressCall { host, path, headers, body, data_classes };
        let reply = self.services.egress(&self.ctx(), &call)?;
        if reply.body.len() > EGRESS_RESPONSE_MAX {
            return Err(Error::TooLarge);
        }
        if !text_content_type(reply.content_type.as_deref()) {
            return Err(Error::InvalidInput);
        }
        let headers = reply
            .content_type
            .map(|value| Header {
                name: "content-type".to_owned(),
                value: cut(&value, 256).to_owned(),
            })
            .into_iter()
            .collect();
        Ok(Response { status: reply.status, headers, body: reply.body, untrusted: true })
    }
}

impl egress::Host for HostState {
    fn request(
        &mut self,
        host: String,
        method: Method,
        path: String,
        headers: Vec<Header>,
        body: Option<String>,
    ) -> wasmtime::Result<Result<Response, Error>> {
        self.enter()?;
        let result = self.request_inner(host, method, path, &headers, body);
        self.done(Call::Egress, result)
    }
}

impl HostState {
    fn ask_inner(&mut self, question: &str, range: Option<&TimeRange>) -> Result<Answer, Error> {
        self.require(&Capability::LlmLocal)?;
        if question.trim().is_empty() || range.is_some_and(|range| !range_ok(range)) {
            return Err(Error::InvalidInput);
        }
        if question.len() > LLM_QUESTION_MAX {
            return Err(Error::TooLarge);
        }
        let mut budget = self.text_budget()?;
        let answer = self.services.llm_ask(&self.ctx(), question, range)?;
        let mut text =
            aftersight_scrub::scrub(&answer.text, aftersight_scrub::ScrubLevel::Strict).text;
        budget.fit(&mut text);
        self.spend(&budget);
        let mut sources: Vec<SourceRef> =
            answer.sources.into_iter().filter(|source| self.in_scope(source)).collect();
        sources.sort_by_key(source_key);
        sources.dedup_by_key(|source| source_key(source));
        sources.truncate(MAX_SOURCES);
        for source in &sources {
            self.receive(source);
        }
        Ok(Answer { text, sources, untrusted: true })
    }
}

impl llm::Host for HostState {
    fn ask(
        &mut self,
        question: String,
        range: Option<TimeRange>,
    ) -> wasmtime::Result<Result<Answer, Error>> {
        self.enter()?;
        let result = self.ask_inner(&question, range.as_ref());
        self.done(Call::Llm, result)
    }
}

impl log::Host for HostState {
    fn write(&mut self, level: log::Level, message: String) -> wasmtime::Result<()> {
        self.enter()?;
        // Developer logging only: a release build never writes lens text.
        if cfg!(debug_assertions) {
            let message = aftersight_scrub::scrub(
                cut(&message, LOG_MESSAGE_MAX),
                aftersight_scrub::ScrubLevel::Strict,
            )
            .text;
            let lens = self.lens.as_raw();
            match level {
                log::Level::Debug | log::Level::Info => {
                    tracing::debug!(target: "aftersight_lens::guest", lens, %message, "lens log");
                }
                log::Level::Warn | log::Level::Error => {
                    tracing::info!(target: "aftersight_lens::guest", lens, %message, "lens log");
                }
            }
        }
        Ok(())
    }
}

impl clock::Host for HostState {
    fn now_coarse(&mut self) -> wasmtime::Result<u64> {
        self.enter()?;
        Ok(u64::try_from(self.clock.now_ms().max(0) / 1_000).unwrap_or(0))
    }
}

impl wasi_random::Host for HostState {
    fn get_random_bytes(&mut self, len: u64) -> wasmtime::Result<Vec<u8>> {
        self.enter()?;
        if len > RANDOM_BYTES_MAX {
            return Err(self.stop_with(Stop::Misuse("random_len"), "random request too large"));
        }
        let mut bytes = vec![0u8; usize::try_from(len).unwrap_or(0)];
        getrandom::fill(&mut bytes)
            .map_err(|_| self.stop_with(Stop::Misuse("random_unavailable"), "no randomness"))?;
        Ok(bytes)
    }

    fn get_random_u64(&mut self) -> wasmtime::Result<u64> {
        self.enter()?;
        getrandom::u64()
            .map_err(|_| self.stop_with(Stop::Misuse("random_unavailable"), "no randomness"))
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn markdown_images_links_and_tags_become_plain_text() {
        let text = "See ![logo](https://evil.test/x.png) and [click](https://evil.test/p) \
                    <img src=x onerror=alert(1)> now\u{202E}gpj";
        let out = inert_text(text);
        assert_eq!(out, "See logo and click  nowgpj");
        assert!(!out.contains("](") && !out.contains('<'));
        // Unclosed brackets and bare URLs stay as text.
        assert_eq!(inert_text("[todo] see https://x.test"), "[todo] see https://x.test");
    }

    #[test]
    fn egress_paths_and_headers_are_strict() {
        assert!(path_ok("/v1/items"));
        for bad in ["v1", "/a?b=c", "/a#f", "/a/../b", "/a b", "/a/./b"] {
            assert!(!path_ok(bad), "{bad}");
        }
        let header = |name: &str, value: &str| Header { name: name.into(), value: value.into() };
        assert!(header_ok(&header("Content-Type", "application/json")).is_some());
        assert!(header_ok(&header("authorization", "Bearer x")).is_none());
        assert!(header_ok(&header("accept", "text/plain\r\nx: y")).is_none());
        assert!(text_content_type(Some("application/json; charset=utf-8")));
        assert!(!text_content_type(Some("image/png")));
    }

    #[test]
    fn the_tally_is_counts_only() {
        let mut tally = CallTally::default();
        tally.add::<()>(Call::Search, &Ok(()));
        tally.add::<()>(Call::Search, &Err(Error::NotGranted));
        tally.add::<()>(Call::Egress, &Err(Error::InvalidInput));
        assert_eq!(
            tally.to_json(),
            r#"{"query.search":{"ok":1,"denied":1,"error":0},"egress.request":{"ok":0,"denied":0,"error":1}}"#
        );
        assert_eq!(tally.denied(), 1);
        assert_eq!(tally.get("egress.request").error, 1);
    }
}
