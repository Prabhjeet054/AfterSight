//! The data in each invocation's `Store`: limits, stop reasons, and the host
//! side of every lens import.
//!
//! Order of checks in every host function: the run's own stop conditions
//! (deadline, revoked permit, host-call budget) first, then the capability,
//! then size caps, then the service. A refusal the lens should see is a typed
//! [`Error`]; only the run's stop conditions and misuse trap.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use aftersight_core::{Clock, LensId};
use aftersight_governor::Permit;
use wasmtime::ResourceLimiter;

use crate::bindings::aftersight::lens::egress::{Header, Method, Response};
use crate::bindings::aftersight::lens::query::{EntityFilters, SearchFilters, TranscriptSegment};
use crate::bindings::aftersight::lens::types::{
    Entity, Episode, Error, Hit, SourceRef, SuggestionDraft, TimeRange,
};
use crate::bindings::aftersight::lens::{clock, egress, log, query, storage, suggest, types};
use crate::bindings::wasi_random::wasi::random::random as wasi_random;
use crate::capability::{Capability, GrantedCaps};
use crate::limits::{
    LensLimits, EGRESS_BODY_MAX, EGRESS_HEADERS_MAX, EGRESS_HEADER_NAME_MAX,
    EGRESS_HEADER_VALUE_MAX, EGRESS_PATH_MAX, EGRESS_RESPONSE_MAX, LIST_MAX, LOG_MESSAGE_MAX,
    MAX_HOST_CALLS, MAX_INSTANCES, MAX_MEMORIES, MAX_SOURCES, MAX_TABLES, MAX_TABLE_ELEMENTS,
    RANDOM_BYTES_MAX, SEARCH_HITS_MAX, STORAGE_KEY_MAX, STORAGE_LIST_MAX, STORAGE_QUOTA,
    STORAGE_VALUE_MAX, SUGGESTIONS_PER_RUN_MAX, SUGGESTION_BODY_MAX, SUGGESTION_TITLE_MAX,
};
use crate::services::{EgressCall, LensServices};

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

/// A source the lens received, as a hashable key.
fn source_key(source: &SourceRef) -> (u8, i64) {
    match *source {
        SourceRef::Frame(id) => (0, id),
        SourceRef::Transcript(id) => (1, id),
        SourceRef::Entity(id) => (2, id),
        SourceRef::Episode(id) => (3, id),
    }
}

/// Everything one invocation's `Store` holds.
pub(crate) struct HostState {
    pub(crate) lens: LensId,
    caps: Arc<GrantedCaps>,
    services: Arc<dyn LensServices>,
    clock: Arc<dyn Clock>,
    pub(crate) limiter: Limiter,
    pub(crate) deadline: Instant,
    pub(crate) permit: Option<Permit>,
    pub(crate) stop: Option<Stop>,
    calls: u32,
    suggestions: u32,
    received: HashSet<(u8, i64)>,
}

impl HostState {
    pub(crate) fn new(
        lens: LensId,
        caps: Arc<GrantedCaps>,
        services: Arc<dyn LensServices>,
        clock: Arc<dyn Clock>,
        limits: &LensLimits,
        permit: Option<Permit>,
    ) -> Self {
        Self {
            lens,
            caps,
            services,
            clock,
            limiter: Limiter::new(limits.memory_bytes),
            deadline: Instant::now() + limits.wall_timeout,
            permit,
            stop: None,
            calls: 0,
            suggestions: 0,
            received: HashSet::new(),
        }
    }

    /// The event's own ids count as received.
    pub(crate) fn receive_event(&mut self, event: &types::LensEvent) {
        if let types::LensEvent::EpisodeEnded(id) = *event {
            self.received.insert(source_key(&SourceRef::Episode(id)));
        }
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

    fn require(&self, cap: &Capability) -> Result<(), Error> {
        if self.caps.has(cap) {
            Ok(())
        } else {
            Err(Error::NotGranted)
        }
    }

    fn require_any(&self, caps: &[Capability]) -> Result<(), Error> {
        if caps.iter().any(|cap| self.caps.has(cap)) {
            Ok(())
        } else {
            Err(Error::NotGranted)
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
}

fn truncated<T>(mut items: Vec<T>, max: usize) -> Vec<T> {
    items.truncate(max);
    items
}

fn key_ok(key: &str) -> bool {
    !key.is_empty() && key.len() <= STORAGE_KEY_MAX
}

impl types::Host for HostState {}

impl query::Host for HostState {
    fn search(
        &mut self,
        query: String,
        filters: SearchFilters,
    ) -> wasmtime::Result<Result<Vec<Hit>, Error>> {
        self.enter()?;
        if let Err(err) = self.require_any(&[
            Capability::ReadScreen,
            Capability::ReadAudio,
            Capability::ReadMemory,
        ]) {
            return Ok(Err(err));
        }
        if query.len() > 1_024 {
            return Ok(Err(Error::TooLarge));
        }
        let hits = match self.services.search(self.lens, &query, &filters) {
            Ok(hits) => truncated(hits, SEARCH_HITS_MAX),
            Err(err) => return Ok(Err(err)),
        };
        for hit in &hits {
            self.receive(&hit.source);
        }
        Ok(Ok(hits))
    }

    fn get_frame_text(&mut self, id: i64) -> wasmtime::Result<Result<Option<String>, Error>> {
        self.enter()?;
        if let Err(err) = self.require(&Capability::ReadScreen) {
            return Ok(Err(err));
        }
        let text = self.services.frame_text(self.lens, id);
        if matches!(text, Ok(Some(_))) {
            self.receive(&SourceRef::Frame(id));
        }
        Ok(text)
    }

    fn get_transcript(
        &mut self,
        meeting_id: i64,
    ) -> wasmtime::Result<Result<Vec<TranscriptSegment>, Error>> {
        self.enter()?;
        if let Err(err) = self.require(&Capability::ReadAudio) {
            return Ok(Err(err));
        }
        let segments = match self.services.transcript(self.lens, meeting_id) {
            Ok(segments) => truncated(segments, LIST_MAX),
            Err(err) => return Ok(Err(err)),
        };
        for segment in &segments {
            self.receive(&SourceRef::Transcript(segment.id));
        }
        Ok(Ok(segments))
    }

    fn list_entities(
        &mut self,
        filters: EntityFilters,
    ) -> wasmtime::Result<Result<Vec<Entity>, Error>> {
        self.enter()?;
        if let Err(err) = self.require(&Capability::ReadMemory) {
            return Ok(Err(err));
        }
        let entities = match self.services.entities(self.lens, &filters) {
            Ok(entities) => truncated(entities, LIST_MAX),
            Err(err) => return Ok(Err(err)),
        };
        for entity in &entities {
            self.receive(&SourceRef::Entity(entity.id));
        }
        Ok(Ok(entities))
    }

    fn list_episodes(&mut self, range: TimeRange) -> wasmtime::Result<Result<Vec<Episode>, Error>> {
        self.enter()?;
        if let Err(err) = self.require(&Capability::ReadMemory) {
            return Ok(Err(err));
        }
        let episodes = match self.services.episodes(self.lens, &range) {
            Ok(episodes) => truncated(episodes, LIST_MAX),
            Err(err) => return Ok(Err(err)),
        };
        for episode in &episodes {
            self.receive(&SourceRef::Episode(episode.id));
        }
        Ok(Ok(episodes))
    }
}

impl storage::Host for HostState {
    fn get(&mut self, key: String) -> wasmtime::Result<Result<Option<Vec<u8>>, Error>> {
        self.enter()?;
        if let Err(err) = self.require(&Capability::Storage) {
            return Ok(Err(err));
        }
        if !key_ok(&key) {
            return Ok(Err(Error::InvalidInput));
        }
        Ok(self.services.storage_get(self.lens, &key))
    }

    fn put(
        &mut self,
        key: String,
        value: Vec<u8>,
        sources: Vec<SourceRef>,
    ) -> wasmtime::Result<Result<(), Error>> {
        self.enter()?;
        if let Err(err) = self.require(&Capability::Storage) {
            return Ok(Err(err));
        }
        if !key_ok(&key) {
            return Ok(Err(Error::InvalidInput));
        }
        if value.len() > STORAGE_VALUE_MAX || sources.len() > MAX_SOURCES {
            return Ok(Err(Error::TooLarge));
        }
        if !self.cites_only_received(&sources) {
            return Ok(Err(Error::InvalidInput));
        }
        let used = match self.services.storage_usage(self.lens) {
            Ok(used) => used,
            Err(err) => return Ok(Err(err)),
        };
        let old = match self.services.storage_entry_len(self.lens, &key) {
            Ok(old) => old.unwrap_or(0),
            Err(err) => return Ok(Err(err)),
        };
        let new = (key.len() + value.len()) as u64;
        if used.saturating_sub(old).saturating_add(new) > STORAGE_QUOTA {
            return Ok(Err(Error::QuotaExceeded));
        }
        Ok(self.services.storage_put(self.lens, &key, &value, &sources))
    }

    fn delete(&mut self, key: String) -> wasmtime::Result<Result<bool, Error>> {
        self.enter()?;
        if let Err(err) = self.require(&Capability::Storage) {
            return Ok(Err(err));
        }
        if !key_ok(&key) {
            return Ok(Err(Error::InvalidInput));
        }
        Ok(self.services.storage_delete(self.lens, &key))
    }

    fn list(&mut self, prefix: String) -> wasmtime::Result<Result<Vec<String>, Error>> {
        self.enter()?;
        if let Err(err) = self.require(&Capability::Storage) {
            return Ok(Err(err));
        }
        if prefix.len() > STORAGE_KEY_MAX {
            return Ok(Err(Error::InvalidInput));
        }
        Ok(self
            .services
            .storage_list(self.lens, &prefix)
            .map(|keys| truncated(keys, STORAGE_LIST_MAX)))
    }
}

impl suggest::Host for HostState {
    fn emit(&mut self, draft: SuggestionDraft) -> wasmtime::Result<Result<i64, Error>> {
        self.enter()?;
        if let Err(err) = self.require(&Capability::Suggest) {
            return Ok(Err(err));
        }
        if draft.title.trim().is_empty() || draft.sources.is_empty() {
            return Ok(Err(Error::InvalidInput));
        }
        if draft.title.len() > SUGGESTION_TITLE_MAX
            || draft.body.len() > SUGGESTION_BODY_MAX
            || draft.sources.len() > MAX_SOURCES
        {
            return Ok(Err(Error::TooLarge));
        }
        if !self.cites_only_received(&draft.sources) {
            return Ok(Err(Error::InvalidInput));
        }
        if self.suggestions >= SUGGESTIONS_PER_RUN_MAX {
            return Ok(Err(Error::RateLimited));
        }
        let emitted = self.services.emit_suggestion(self.lens, &draft);
        if emitted.is_ok() {
            self.suggestions += 1;
        }
        Ok(emitted)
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
        if !self.caps.egress_to(&host) {
            return Ok(Err(Error::NotGranted));
        }
        if !path.starts_with('/') {
            return Ok(Err(Error::InvalidInput));
        }
        let headers_too_large = headers.len() > EGRESS_HEADERS_MAX
            || headers.iter().any(|header| {
                header.name.len() > EGRESS_HEADER_NAME_MAX
                    || header.value.len() > EGRESS_HEADER_VALUE_MAX
            });
        if path.len() > EGRESS_PATH_MAX
            || headers_too_large
            || body.as_ref().is_some_and(|body| body.len() > EGRESS_BODY_MAX)
        {
            return Ok(Err(Error::TooLarge));
        }
        let call = EgressCall { host, method, path, headers, body };
        let response = match self.services.egress(self.lens, &call) {
            Ok(response) => response,
            Err(err) => return Ok(Err(err)),
        };
        if response.body.len() > EGRESS_RESPONSE_MAX {
            return Ok(Err(Error::TooLarge));
        }
        Ok(Ok(response))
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
