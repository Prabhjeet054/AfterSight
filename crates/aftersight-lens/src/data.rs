//! The daemon's [`LensServices`]: lens-scoped reads over the capture
//! database, sealed storage rows, the seen-set, lens suggestions, egress
//! through the outbound pipeline and the broker, and the local model
//! (P2-17).
//!
//! Scope, on top of the host's capability checks:
//!
//! - Local-only apps and hosts (`cloud.local_only_bundle_ids`,
//!   `cloud.local_only_hosts`) are always left out; MCP-excluded apps
//!   (`mcp.excluded_bundle_ids`) too while `lenses.respect_mcp_exclusions`
//!   is on (the default). A frame from such an app is neither a search hit
//!   nor readable by id; a meeting held in one is neither listed nor
//!   readable.
//! - An entity is visible only through mentions outside those apps, pages and
//!   meetings; its dates and count come from the same mentions. An entity
//!   with no such mention is left out, and so is an episode whose project is.
//! - Transcripts and meetings need `audio.enabled`; entities known only from
//!   audio and episodes that overlap a meeting need `read:audio` too.
//! - Speakers are "Speaker N" (or "You") unless the lens holds
//!   `read:people`.
//! - Suggestions need `memory.suggestions_enabled` (off by default, ADR
//!   0054) and stop at `lenses.suggestions_per_day` per lens.
//!
//! Every method blocks on the database or the broker, so it must be called
//! from the lens pool thread, never from inside an async task.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use aftersight_config::Settings;
use aftersight_core::{Clock, LensId, MeetingId, TranscriptId};
use aftersight_db::{
    DbError, DbReader, DbWriter, LensEntityQuery, LensExclusions, LensStorageWrite,
    LensSuggestionWrite, SearchQuery, TranscriptQuery, TurnCursor, WriteError, AUDIO_PAGE_MAX,
    SEARCH_TIMEOUT,
};
use aftersight_egress::{header, CloudRequest, EgressBroker, EgressError, HeaderMap, Purpose, Url};
use aftersight_scrub::outbound::{
    ContextSource, OutboundError, OutboundPayloadBuilder, OutboundPolicy, PayloadFormat,
    PseudonymKey, RenderInput,
};

use crate::bindings::aftersight::lens::query::{EntityFilters, SearchFilters, TranscriptSegment};
use crate::bindings::aftersight::lens::types::{
    Entity, Episode, Error, Hit, Meeting, SourceRef, TimeRange,
};
use crate::capability::Capability;
use crate::limits::SUGGESTION_TTL_MS;
use crate::services::{
    source_code, sources_json, EgressCall, EgressReply, LensCtx, LensServices, LocalAnswer,
    PreparedSuggestion,
};

/// Rows fetched per search before the scope filter, so a page of excluded
/// apps does not leave the lens with nothing.
const OVERFETCH: i64 = 200;

/// The settings that scope what lenses see, copied out of [`Settings`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // independent settings, copied as they are
pub struct LensScope {
    /// `lenses.respect_mcp_exclusions`.
    pub respect_mcp_exclusions: bool,
    /// `mcp.excluded_bundle_ids`.
    pub mcp_excluded_bundle_ids: Vec<String>,
    /// `cloud.local_only_bundle_ids`: never shown to a lens.
    pub local_only_bundle_ids: Vec<String>,
    /// `cloud.local_only_hosts` (`*.example.com` covers subdomains).
    pub local_only_hosts: Vec<String>,
    /// `audio.enabled`.
    pub audio_enabled: bool,
    /// `memory.suggestions_enabled`.
    pub suggestions_enabled: bool,
    /// `lenses.suggestions_per_day`.
    pub suggestions_per_day: u32,
    /// `cloud.pseudonymize`, for egress bodies.
    pub pseudonymize: bool,
    /// `cloud.pseudonymize_orgs`.
    pub pseudonymize_orgs: bool,
    /// `cloud.block_list`.
    pub block_list: Vec<String>,
}

impl LensScope {
    /// From the daemon's settings.
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            respect_mcp_exclusions: settings.lenses.respect_mcp_exclusions,
            mcp_excluded_bundle_ids: settings.mcp.excluded_bundle_ids.clone(),
            local_only_bundle_ids: settings.cloud.local_only_bundle_ids.clone(),
            local_only_hosts: settings.cloud.local_only_hosts.clone(),
            audio_enabled: settings.audio.enabled,
            suggestions_enabled: settings.memory.suggestions_enabled,
            suggestions_per_day: settings.lenses.suggestions_per_day,
            pseudonymize: settings.cloud.pseudonymize,
            pseudonymize_orgs: settings.cloud.pseudonymize_orgs,
            block_list: settings.cloud.block_list.clone(),
        }
    }

    /// A bundle id a lens must not see.
    #[must_use]
    pub fn app_excluded(&self, bundle_id: &str) -> bool {
        let bundle_id = bundle_id.trim();
        let listed =
            |ids: &[String]| ids.iter().any(|id| id.trim().eq_ignore_ascii_case(bundle_id));
        listed(&self.local_only_bundle_ids)
            || (self.respect_mcp_exclusions && listed(&self.mcp_excluded_bundle_ids))
    }

    /// A page URL a lens must not see (a local-only host).
    #[must_use]
    pub fn url_excluded(&self, url: &str) -> bool {
        if self.local_only_hosts.is_empty() {
            return false;
        }
        let Some(host) = url_host(url) else {
            // A URL whose host cannot be read is not trusted to be elsewhere.
            return !url.trim().is_empty();
        };
        self.local_only_hosts.iter().any(|pattern| host_matches(pattern, &host))
    }

    /// The same rules for the database's own joins.
    fn exclusions(&self) -> LensExclusions {
        let (apps, urls) = (self.clone(), self.clone());
        LensExclusions {
            app: Arc::new(move |bundle| apps.app_excluded(bundle)),
            url: Arc::new(move |url| urls.url_excluded(url)),
        }
    }

    fn meeting_excluded(&self, bundle_id: Option<&str>) -> bool {
        bundle_id.is_some_and(|id| self.app_excluded(id))
    }
}

fn url_host(url: &str) -> Option<String> {
    let rest = url.trim().split_once("://").map_or(url.trim(), |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next()?.trim_start_matches('[')
    } else {
        host_port.split(':').next()?
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn host_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    match pattern.strip_prefix("*.") {
        Some(domain) => host == domain || host.ends_with(&format!(".{domain}")),
        None => host == pattern,
    }
}

/// What `llm.ask` may retrieve for one lens.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // one flag per read capability
pub struct LlmScope {
    /// Screen text (`read:screen`).
    pub screen: bool,
    /// Transcripts (`read:audio`, with audio enabled).
    pub audio: bool,
    /// Real speaker names and person entities (`read:people`).
    pub people: bool,
    /// Non-person entities and episodes (`read:memory`).
    pub memory: bool,
    /// Retrieval window, Unix milliseconds, `[from, to)`.
    pub range: Option<(i64, i64)>,
    /// Apps to leave out (local-only, and MCP-excluded when respected).
    pub excluded_bundle_ids: Vec<String>,
    /// Hosts to leave out (local-only).
    pub excluded_hosts: Vec<String>,
}

/// The local retrieval-augmented engine over Ollama on loopback (ADR 0027).
/// The daemon implements it over `aftersight_llm::AnswerEngine` with the
/// local provider only: never a cloud provider in Phase 2.
pub trait LocalLlm: Send + Sync {
    /// Answers `question` from what `scope` allows, by `deadline`.
    ///
    /// # Errors
    ///
    /// `unavailable` (no model, Ollama down), `deadline`, `invalid-input`.
    fn ask(
        &self,
        question: &str,
        scope: &LlmScope,
        deadline: Instant,
    ) -> Result<LocalAnswer, Error>;
}

/// A lens egress body as sent: the one lens item's text, nothing added.
#[derive(Clone, Copy, Debug, Default)]
struct LensBodyFormat;

impl PayloadFormat for LensBodyFormat {
    fn name(&self) -> &'static str {
        "lens-text"
    }

    fn render(&self, input: &RenderInput<'_>) -> Vec<u8> {
        let mut out = String::new();
        for item in input.items {
            out.push_str(&item.text);
        }
        out.into_bytes()
    }
}

struct EgressLink {
    broker: Arc<EgressBroker>,
    key: PseudonymKey,
}

/// [`LensServices`] over the database, the egress broker and the local
/// model.
pub struct DbLensServices {
    reader: DbReader,
    writer: DbWriter,
    runtime: tokio::runtime::Handle,
    clock: Arc<dyn Clock>,
    scope: RwLock<LensScope>,
    egress: Option<EgressLink>,
    llm: Option<Arc<dyn LocalLlm>>,
}

impl std::fmt::Debug for DbLensServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbLensServices")
            .field("egress", &self.egress.is_some())
            .field("llm", &self.llm.is_some())
            .finish_non_exhaustive()
    }
}

fn db(err: DbError) -> Error {
    match err {
        DbError::Invalid => Error::InvalidInput,
        DbError::Timeout => Error::Deadline,
        _ => Error::Unavailable,
    }
}

/// A refused row (such as one citing a record forgotten while the lens was
/// running) is the lens's input; anything else is not.
const fn write_error(err: WriteError) -> Error {
    match err {
        WriteError::Db(DbError::Constraint | DbError::Invalid) => Error::InvalidInput,
        _ => Error::Unavailable,
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn to_incl(range: &TimeRange) -> (i64, i64) {
    (range.from_ms, range.to_ms.saturating_sub(1))
}

impl DbLensServices {
    /// Services over `reader` and `writer`, blocking on `runtime`. Egress and
    /// the local model are off until [`Self::with_egress`] and
    /// [`Self::with_llm`].
    #[must_use]
    pub fn new(
        reader: DbReader,
        writer: DbWriter,
        runtime: tokio::runtime::Handle,
        clock: Arc<dyn Clock>,
        scope: LensScope,
    ) -> Self {
        Self { reader, writer, runtime, clock, scope: RwLock::new(scope), egress: None, llm: None }
    }

    /// Lens egress through `broker`, pseudonymizing with `key` (the
    /// install's `KeyClass::Pseudonym` key). The daemon also allows each
    /// lens its granted hosts with `EgressBroker::set_lens_hosts`.
    #[must_use]
    pub fn with_egress(mut self, broker: Arc<EgressBroker>, key: PseudonymKey) -> Self {
        self.egress = Some(EgressLink { broker, key });
        self
    }

    /// `llm:local` through `llm`.
    #[must_use]
    pub fn with_llm(mut self, llm: Arc<dyn LocalLlm>) -> Self {
        self.llm = Some(llm);
        self
    }

    /// Replaces the scope after a settings change.
    pub fn set_scope(&self, scope: LensScope) {
        *self.scope.write().unwrap_or_else(PoisonError::into_inner) = scope;
    }

    fn scope(&self) -> LensScope {
        self.scope.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn block<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    fn search_screen(
        &self,
        ctx: &LensCtx<'_>,
        scope: &LensScope,
        query: &str,
        filters: &SearchFilters,
    ) -> Result<Vec<(f64, Hit)>, Error> {
        let mut request = SearchQuery::new(query);
        if let Some(range) = &filters.range {
            let (from, to) = to_incl(range);
            request.from = Some(from);
            request.to = Some(to);
        }
        request.app.clone_from(&filters.app);
        request.limit = OVERFETCH;
        request.timeout = Some(remaining(ctx.deadline).min(SEARCH_TIMEOUT));
        let page = self.block(self.reader.search(request)).map_err(db)?;
        let ids: Vec<i64> = page.hits.iter().map(|hit| hit.frame_id.as_raw()).collect();
        let meta: HashMap<i64, _> = self
            .block(self.reader.lens_frame_meta(ids))
            .map_err(db)?
            .into_iter()
            .map(|meta| (meta.id, meta))
            .collect();
        let mut out = Vec::with_capacity(page.hits.len());
        for hit in page.hits {
            let id = hit.frame_id.as_raw();
            let Some(meta) = meta.get(&id) else { continue };
            if scope.app_excluded(&meta.bundle_id)
                || meta.url.as_deref().is_some_and(|url| scope.url_excluded(url))
            {
                continue;
            }
            #[allow(clippy::cast_possible_truncation)]
            let relevance = (-hit.rank) as f32;
            out.push((
                hit.rank,
                Hit {
                    source: SourceRef::Frame(id),
                    ts_ms: hit.ts,
                    app: Some(hit.app),
                    snippet: hit.snippet,
                    score: relevance,
                    untrusted: true,
                },
            ));
        }
        Ok(out)
    }

    fn search_audio(
        &self,
        ctx: &LensCtx<'_>,
        scope: &LensScope,
        query: &str,
        filters: &SearchFilters,
    ) -> Result<Vec<(f64, Hit)>, Error> {
        let mut request = TranscriptQuery::new(query);
        if let Some(range) = &filters.range {
            let (from, to) = to_incl(range);
            request.from = Some(from);
            request.to = Some(to);
        }
        request.limit = OVERFETCH.min(AUDIO_PAGE_MAX);
        request.timeout = Some(remaining(ctx.deadline).min(SEARCH_TIMEOUT));
        let page = self.block(self.reader.transcripts(request)).map_err(db)?;
        let ids: Vec<i64> = page.hits.iter().map(|hit| hit.id.as_raw()).collect();
        let meetings: HashMap<i64, (Option<String>, bool)> = self
            .block(self.reader.lens_segment_meetings(ids, scope.exclusions()))
            .map_err(db)?
            .into_iter()
            .map(|row| (row.segment_id, (row.app_bundle_id, row.hidden)))
            .collect();
        let mut out = Vec::with_capacity(page.hits.len());
        for hit in page.hits {
            let id = hit.id.as_raw();
            // A segment deleted since the search is gone from the map too.
            let Some((app, false)) = meetings.get(&id).cloned() else { continue };
            if filters.app.as_deref().is_some_and(|wanted| app.as_deref() != Some(wanted)) {
                continue;
            }
            #[allow(clippy::cast_possible_truncation)]
            let relevance = (-hit.rank) as f32;
            out.push((
                hit.rank,
                Hit {
                    source: SourceRef::Transcript(id),
                    ts_ms: hit.start_ts,
                    app,
                    snippet: hit.snippet,
                    score: relevance,
                    untrusted: true,
                },
            ));
        }
        Ok(out)
    }

    fn egress_error(err: &EgressError, deadline: Instant) -> Error {
        match err {
            EgressError::Preview | EgressError::Timeout if Instant::now() >= deadline => {
                Error::Deadline
            }
            EgressError::TooLarge => Error::TooLarge,
            EgressError::RateLimited | EgressError::Ceiling => Error::RateLimited,
            EgressError::HostNotAllowed => Error::NotGranted,
            _ => Error::Unavailable,
        }
    }
}

impl LensServices for DbLensServices {
    fn search(
        &self,
        ctx: &LensCtx<'_>,
        query: &str,
        filters: &SearchFilters,
        limit: usize,
    ) -> Result<Vec<Hit>, Error> {
        let scope = self.scope();
        let mut hits = Vec::new();
        if ctx.caps.has(&Capability::ReadScreen) {
            hits.extend(self.search_screen(ctx, &scope, query, filters)?);
        }
        if ctx.caps.has(&Capability::ReadAudio) && scope.audio_enabled {
            hits.extend(self.search_audio(ctx, &scope, query, filters)?);
        }
        if query.trim().is_empty() {
            hits.sort_by_key(|hit| std::cmp::Reverse(hit.1.ts_ms));
        } else {
            hits.sort_by(|a, b| a.0.total_cmp(&b.0));
        }
        Ok(hits.into_iter().take(limit).map(|(_, hit)| hit).collect())
    }

    fn frame_text(&self, _ctx: &LensCtx<'_>, frame: i64) -> Result<Option<String>, Error> {
        let scope = self.scope();
        let meta = self.block(self.reader.lens_frame_meta(vec![frame])).map_err(db)?;
        let Some(meta) = meta.into_iter().next() else {
            return Ok(None);
        };
        if scope.app_excluded(&meta.bundle_id)
            || meta.url.as_deref().is_some_and(|url| scope.url_excluded(url))
        {
            return Ok(None);
        }
        self.block(self.reader.lens_frame_text(frame)).map_err(db)
    }

    fn transcript(
        &self,
        ctx: &LensCtx<'_>,
        meeting: i64,
        after: Option<i64>,
        limit: usize,
    ) -> Result<Vec<TranscriptSegment>, Error> {
        let scope = self.scope();
        if !scope.audio_enabled {
            return Err(Error::Unavailable);
        }
        let cursor = match after {
            None => None,
            Some(after) => {
                let rows = self
                    .block(self.reader.lens_segment_meetings(vec![after], scope.exclusions()))
                    .map_err(db)?;
                let row = rows
                    .into_iter()
                    .next()
                    .filter(|row| row.meeting_id == Some(meeting))
                    .ok_or(Error::InvalidInput)?;
                Some(TurnCursor { ts: row.start_ts, id: TranscriptId::from_raw(after) })
            }
        };
        let fetch = i64::try_from(limit).unwrap_or(50);
        let detail = self
            .block(self.reader.meeting_detail(MeetingId::from_raw(meeting), fetch, cursor))
            .map_err(db)?
            .ok_or(Error::InvalidInput)?;
        // Out of scope looks the same as unknown: no existence leak.
        if scope.meeting_excluded(detail.meeting.app_bundle_id.as_deref()) {
            return Err(Error::InvalidInput);
        }
        let names = ctx.caps.has(&Capability::ReadPeople);
        Ok(detail
            .turns
            .into_iter()
            .map(|turn| TranscriptSegment {
                id: turn.id.as_raw(),
                start_ms: turn.start_ts,
                end_ms: turn.end_ts,
                speaker: turn
                    .speaker
                    .map_or_else(|| "Unknown speaker".to_owned(), |label| label.mcp_label(names)),
                text: turn.text,
                untrusted: true,
            })
            .collect())
    }

    fn meetings(
        &self,
        _ctx: &LensCtx<'_>,
        range: &TimeRange,
        limit: usize,
    ) -> Result<Vec<Meeting>, Error> {
        let scope = self.scope();
        if !scope.audio_enabled {
            return Err(Error::Unavailable);
        }
        let (from, to) = to_incl(range);
        let page = self
            .block(self.reader.meetings_page(
                Some(from),
                Some(to),
                OVERFETCH.min(AUDIO_PAGE_MAX),
                None,
            ))
            .map_err(db)?;
        Ok(page
            .meetings
            .into_iter()
            .map(|summary| summary.meeting)
            .filter(|meeting| !scope.meeting_excluded(meeting.app_bundle_id.as_deref()))
            .take(limit)
            .map(|meeting| Meeting {
                id: meeting.id.as_raw(),
                start_ms: meeting.started_at,
                end_ms: meeting.ended_at,
                title: meeting.title,
                app: meeting.app_bundle_id,
                untrusted: true,
            })
            .collect())
    }

    fn entities(
        &self,
        ctx: &LensCtx<'_>,
        filters: &EntityFilters,
        limit: usize,
    ) -> Result<Vec<Entity>, Error> {
        let scope = self.scope();
        let query = LensEntityQuery {
            non_person: ctx.caps.has(&Capability::ReadMemory),
            people: ctx.caps.has(&Capability::ReadPeople),
            audio: ctx.caps.has(&Capability::ReadAudio) && scope.audio_enabled,
            kind: filters.kind.clone(),
            name_prefix: filters.name_prefix.clone(),
            limit: u32::try_from(limit).unwrap_or(50),
        };
        let rows = self.block(self.reader.lens_entities(query, scope.exclusions())).map_err(db)?;
        Ok(rows
            .into_iter()
            .map(|row| Entity {
                id: row.id,
                kind: row.kind,
                name: row.name,
                first_seen_ms: row.first_seen,
                last_seen_ms: row.last_seen,
                mentions: u32::try_from(row.mentions).unwrap_or(u32::MAX),
                untrusted: true,
            })
            .collect())
    }

    fn episodes(
        &self,
        ctx: &LensCtx<'_>,
        range: &TimeRange,
        limit: usize,
    ) -> Result<Vec<Episode>, Error> {
        let scope = self.scope();
        let meetings = ctx.caps.has(&Capability::ReadAudio) && scope.audio_enabled;
        let rows = self
            .block(self.reader.lens_episodes(
                range.from_ms,
                range.to_ms,
                meetings,
                scope.exclusions(),
                u32::try_from(limit).unwrap_or(50),
            ))
            .map_err(db)?;
        Ok(rows
            .into_iter()
            .map(|row| Episode {
                id: row.id,
                start_ms: row.started_at,
                end_ms: row.ended_at,
                title: row.title,
                apps: row.app.map(|(_, name)| name).into_iter().collect(),
                untrusted: true,
            })
            .collect())
    }

    fn storage_get(&self, ctx: &LensCtx<'_>, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.block(self.reader.lens_storage_get(ctx.lens.as_raw(), key.to_owned())).map_err(db)
    }

    fn storage_usage(&self, ctx: &LensCtx<'_>) -> Result<u64, Error> {
        self.block(self.reader.lens_storage_usage(ctx.lens.as_raw())).map_err(db)
    }

    fn storage_entry_len(&self, ctx: &LensCtx<'_>, key: &str) -> Result<Option<u64>, Error> {
        self.block(self.reader.lens_storage_entry_len(ctx.lens.as_raw(), key.to_owned()))
            .map_err(db)
    }

    fn storage_put(
        &self,
        ctx: &LensCtx<'_>,
        key: &str,
        sealed: &[u8],
        sources: &[SourceRef],
    ) -> Result<(), Error> {
        let write = LensStorageWrite {
            lens_id: ctx.lens.as_raw(),
            key: key.to_owned(),
            sealed: sealed.to_vec(),
            source_refs_json: sources_json(sources),
            updated_at: self.clock.now_ms(),
        };
        self.block(self.writer.put_lens_storage(write)).map_err(write_error)
    }

    fn storage_delete(&self, ctx: &LensCtx<'_>, key: &str) -> Result<bool, Error> {
        self.block(self.writer.delete_lens_storage(ctx.lens.as_raw(), key.to_owned()))
            .map_err(|_| Error::Unavailable)
    }

    fn storage_list(
        &self,
        ctx: &LensCtx<'_>,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<String>, Error> {
        self.block(self.reader.lens_storage_list(ctx.lens.as_raw(), prefix.to_owned(), limit))
            .map_err(db)
    }

    fn emit_suggestion(
        &self,
        ctx: &LensCtx<'_>,
        suggestion: &PreparedSuggestion,
    ) -> Result<i64, Error> {
        let scope = self.scope();
        if !scope.suggestions_enabled {
            return Err(Error::Unavailable);
        }
        let now = self.clock.now_ms();
        let write = LensSuggestionWrite {
            lens_id: ctx.lens.as_raw(),
            title: suggestion.title.clone(),
            body: suggestion.body.clone(),
            citations_json: sources_json(&suggestion.sources),
            created_at: now,
            expires_at: now.saturating_add(SUGGESTION_TTL_MS),
            per_day: scope.suggestions_per_day.max(1),
        };
        match self.block(self.writer.add_lens_suggestion(write)) {
            Ok(Some(id)) => Ok(id),
            Ok(None) => Err(Error::RateLimited),
            Err(err) => Err(write_error(err)),
        }
    }

    fn egress(&self, ctx: &LensCtx<'_>, call: &EgressCall) -> Result<EgressReply, Error> {
        let Some(link) = &self.egress else {
            return Err(Error::Unavailable);
        };
        let scope = self.scope();
        let policy = OutboundPolicy {
            local_only_bundle_ids: scope.local_only_bundle_ids.clone(),
            local_only_hosts: scope.local_only_hosts.clone(),
            // The user granted this lens both its read:* capabilities and the
            // host; audio-derived text may go only if it holds read:audio.
            send_audio_transcripts: true,
            caller_read_audio: ctx.caps.has(&Capability::ReadAudio),
            pseudonymize: scope.pseudonymize,
            pseudonymize_orgs: scope.pseudonymize_orgs,
            block_list: scope.block_list.clone(),
        };
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| Error::Unavailable)?;
        let mut builder = OutboundPayloadBuilder::new(policy, &link.key, nonce);
        builder
            .add(ContextSource::LensText {
                lens_id: ctx.lens.as_raw(),
                text: call.body.clone(),
                data_classes: call.data_classes,
            })
            .map_err(|err| match err {
                OutboundError::TooLarge => Error::TooLarge,
                _ => Error::InvalidInput,
            })?;
        let (payload, _rehydrator) =
            builder.build(Arc::new(LensBodyFormat)).map_err(|err| match err {
                OutboundError::TooLarge => Error::TooLarge,
                _ => Error::InvalidInput,
            })?;
        let target = format!("https://{}{}", call.host, call.path);
        let url = Url::parse(&target).map_err(|_| Error::InvalidInput)?;
        let mut headers = HeaderMap::new();
        for (name, value) in &call.headers {
            let name =
                header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| Error::InvalidInput)?;
            let value = header::HeaderValue::from_str(value).map_err(|_| Error::InvalidInput)?;
            headers.insert(name, value);
        }
        let request = CloudRequest {
            purpose: Purpose::Lens { lens_id: ctx.lens.as_raw() },
            description: format!("Lens \u{201c}{}\u{201d} sends POST {target}", ctx.name),
            provider: call.host.clone(),
            url,
            headers,
            payload,
            est_cost_micro_usd: 0,
        };
        let wait = remaining(ctx.deadline);
        if wait.is_zero() {
            return Err(Error::Deadline);
        }
        let broker = Arc::clone(&link.broker);
        let deadline = ctx.deadline;
        let result = self.block(async move {
            let response = broker.send_payload_within(request, wait).await?;
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = response.bytes().await?;
            Ok::<_, EgressError>((status, content_type, body))
        });
        let (status, content_type, body) =
            result.map_err(|err| Self::egress_error(&err, deadline))?;
        let body = String::from_utf8(body).map_err(|_| Error::InvalidInput)?;
        Ok(EgressReply { status, content_type, body })
    }

    fn llm_ask(
        &self,
        ctx: &LensCtx<'_>,
        question: &str,
        range: Option<&TimeRange>,
    ) -> Result<LocalAnswer, Error> {
        let Some(llm) = &self.llm else {
            return Err(Error::Unavailable);
        };
        let scope = self.scope();
        let mut excluded = scope.local_only_bundle_ids.clone();
        if scope.respect_mcp_exclusions {
            excluded.extend(scope.mcp_excluded_bundle_ids.iter().cloned());
        }
        let llm_scope = LlmScope {
            screen: ctx.caps.has(&Capability::ReadScreen),
            audio: ctx.caps.has(&Capability::ReadAudio) && scope.audio_enabled,
            people: ctx.caps.has(&Capability::ReadPeople),
            memory: ctx.caps.has(&Capability::ReadMemory),
            range: range.map(|range| (range.from_ms, range.to_ms)),
            excluded_bundle_ids: excluded,
            excluded_hosts: scope.local_only_hosts.clone(),
        };
        if !llm_scope.screen && !llm_scope.audio && !llm_scope.memory && !llm_scope.people {
            // Nothing to retrieve from: no read capability.
            return Err(Error::NotGranted);
        }
        llm.ask(question, &llm_scope, ctx.deadline)
    }

    fn was_received(&self, lens: LensId, source: &SourceRef) -> bool {
        let (kind, id) = source_code(source);
        self.block(self.reader.lens_was_received(lens.as_raw(), kind, id)).unwrap_or(false)
    }

    fn record_received(&self, lens: LensId, sources: &[SourceRef]) {
        let rows: Vec<(String, i64)> = sources
            .iter()
            .map(|source| {
                let (kind, id) = source_code(source);
                (kind.to_owned(), id)
            })
            .collect();
        let at = self.clock.now_ms();
        if self.block(self.writer.record_lens_received(lens.as_raw(), rows, at)).is_err() {
            tracing::warn!(lens = lens.as_raw(), "lens receipts could not be recorded");
        }
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn local_only_and_mcp_exclusions_scope_apps_and_hosts() {
        let mut scope = LensScope {
            respect_mcp_exclusions: true,
            mcp_excluded_bundle_ids: vec!["com.mcp.hidden".into()],
            local_only_bundle_ids: vec!["com.local.only".into()],
            local_only_hosts: vec!["*.intranet.test".into()],
            ..LensScope::default()
        };
        assert!(scope.app_excluded("com.local.only"));
        assert!(scope.app_excluded("COM.MCP.HIDDEN"));
        assert!(!scope.app_excluded("com.other"));
        assert!(scope.url_excluded("https://wiki.intranet.test/page"));
        assert!(scope.url_excluded("https://intranet.test"));
        assert!(!scope.url_excluded("https://example.test/"));
        scope.respect_mcp_exclusions = false;
        assert!(!scope.app_excluded("com.mcp.hidden"));
        assert!(scope.app_excluded("com.local.only"), "local-only is never optional");
    }
}
