//! What the host functions delegate to once the run checks, the capability
//! check and the size caps have passed (P2-17).
//!
//! The host (`host.rs`) owns the rules that do not need data: capabilities,
//! call counting, per-call and per-run bounds, the seen-set, sealing storage
//! values with the lens key, scrubbing and labelling suggestions, and the
//! egress request shape. An implementation of [`LensServices`] owns the data:
//! it reads within the lens's scope ([`LensCtx::caps`]), stores sealed
//! values, applies the daily suggestion limit and sends egress through the
//! broker. [`crate::DbLensServices`] is the daemon's.
//!
//! Every method defaults to `unavailable`, so a host wired with
//! [`NoServices`] can run a lens and refuse everything it asks for.
//! Implementations must treat every argument as untrusted input from the
//! lens.

use std::time::Instant;

use aftersight_core::LensId;

use crate::bindings::aftersight::lens::query::{EntityFilters, SearchFilters, TranscriptSegment};
use crate::bindings::aftersight::lens::types::{
    Entity, Episode, Error, Hit, Meeting, SourceRef, TimeRange,
};
use crate::capability::GrantedCaps;

/// Who is calling: the lens, its grants and its run's deadline.
#[derive(Clone, Copy, Debug)]
pub struct LensCtx<'a> {
    /// The lens.
    pub lens: LensId,
    /// Its manifest name (for labels and the preview).
    pub name: &'a str,
    /// What the user granted it. Reads must stay inside these.
    pub caps: &'a GrantedCaps,
    /// When the run's wall-clock limit passes. A service that waits (the
    /// egress preview, the local model) must give up by then.
    pub deadline: Instant,
}

/// A suggestion after the host scrubbed it, made it inert plain text and
/// added the "from <lens name>" label.
#[derive(Clone)]
pub struct PreparedSuggestion {
    /// Plain text.
    pub title: String,
    /// Plain text, ending with the label.
    pub body: String,
    /// Records it cites; every one was received by the lens.
    pub sources: Vec<SourceRef>,
}

impl std::fmt::Debug for PreparedSuggestion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedSuggestion")
            .field("sources", &self.sources.len())
            .finish_non_exhaustive()
    }
}

/// One egress request after the host's checks: `POST` with a text body, a
/// safe path, allowed headers only, to a host the lens holds.
#[derive(Clone, PartialEq, Eq)]
pub struct EgressCall {
    /// Exact hostname; the lens holds `egress:<host>`.
    pub host: String,
    /// Path, URL-safe characters only, no query string.
    pub path: String,
    /// `accept` and `content-type` only, names lowercase.
    pub headers: Vec<(String, String)>,
    /// The lens's text body. The service builds the outbound payload from it
    /// (re-scrubbed and pseudonymized) and sends only what was approved.
    pub body: String,
    /// `aftersight_scrub::outbound::class` bits of what the lens can read.
    pub data_classes: u32,
}

impl std::fmt::Debug for EgressCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressCall")
            .field("host", &self.host)
            .field("body_bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// What came back from an egress request.
#[derive(Clone, PartialEq, Eq)]
pub struct EgressReply {
    /// HTTP status.
    pub status: u16,
    /// The response's `content-type`, if any.
    pub content_type: Option<String>,
    /// The body, UTF-8 text.
    pub body: String,
}

impl std::fmt::Debug for EgressReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressReply")
            .field("status", &self.status)
            .field("body_bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// The local model's answer.
#[derive(Clone)]
pub struct LocalAnswer {
    /// Answer text.
    pub text: String,
    /// Records it drew on.
    pub sources: Vec<SourceRef>,
}

impl std::fmt::Debug for LocalAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalAnswer").field("sources", &self.sources.len()).finish_non_exhaustive()
    }
}

/// The data and actions behind the lens interfaces.
///
/// Every `Err` is the typed [`Error`] the lens receives as is. `limit` is
/// already clamped to [`crate::QUERY_ITEMS_MAX`]; the host cuts text and
/// drops out-of-scope items again, so an implementation that returns too
/// much is bounded anyway.
#[allow(clippy::missing_errors_doc)]
pub trait LensServices: Send + Sync {
    /// `query.search` over screen text (`read:screen`) and transcripts
    /// (`read:audio`), whichever `ctx.caps` holds.
    fn search(
        &self,
        _ctx: &LensCtx<'_>,
        _query: &str,
        _filters: &SearchFilters,
        _limit: usize,
    ) -> Result<Vec<Hit>, Error> {
        Err(Error::Unavailable)
    }

    /// `query.get-frame-text`. `Ok(None)` for a missing or out-of-scope frame.
    fn frame_text(&self, _ctx: &LensCtx<'_>, _frame: i64) -> Result<Option<String>, Error> {
        Err(Error::Unavailable)
    }

    /// `query.get-transcript`: segments after `after`, in time order.
    fn transcript(
        &self,
        _ctx: &LensCtx<'_>,
        _meeting: i64,
        _after: Option<i64>,
        _limit: usize,
    ) -> Result<Vec<TranscriptSegment>, Error> {
        Err(Error::Unavailable)
    }

    /// `query.list-meetings`, newest first.
    fn meetings(
        &self,
        _ctx: &LensCtx<'_>,
        _range: &TimeRange,
        _limit: usize,
    ) -> Result<Vec<Meeting>, Error> {
        Err(Error::Unavailable)
    }

    /// `query.list-entities`: non-person kinds with `read:memory`, people
    /// with `read:people`.
    fn entities(
        &self,
        _ctx: &LensCtx<'_>,
        _filters: &EntityFilters,
        _limit: usize,
    ) -> Result<Vec<Entity>, Error> {
        Err(Error::Unavailable)
    }

    /// `query.list-episodes`, newest first.
    fn episodes(
        &self,
        _ctx: &LensCtx<'_>,
        _range: &TimeRange,
        _limit: usize,
    ) -> Result<Vec<Episode>, Error> {
        Err(Error::Unavailable)
    }

    /// The sealed value stored under `key`.
    fn storage_get(&self, _ctx: &LensCtx<'_>, _key: &str) -> Result<Option<Vec<u8>>, Error> {
        Err(Error::Unavailable)
    }

    /// Bytes used by the lens's storage: every key plus every sealed value.
    fn storage_usage(&self, _ctx: &LensCtx<'_>) -> Result<u64, Error> {
        Err(Error::Unavailable)
    }

    /// Bytes `key` and its sealed value use now, if the key exists.
    fn storage_entry_len(&self, _ctx: &LensCtx<'_>, _key: &str) -> Result<Option<u64>, Error> {
        Err(Error::Unavailable)
    }

    /// Stores a value already sealed with the lens key, after the value cap,
    /// quota and received-source checks.
    fn storage_put(
        &self,
        _ctx: &LensCtx<'_>,
        _key: &str,
        _sealed: &[u8],
        _sources: &[SourceRef],
    ) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    /// `storage.delete`.
    fn storage_delete(&self, _ctx: &LensCtx<'_>, _key: &str) -> Result<bool, Error> {
        Err(Error::Unavailable)
    }

    /// `storage.list`, sorted, at most `limit`.
    fn storage_list(
        &self,
        _ctx: &LensCtx<'_>,
        _prefix: &str,
        _limit: usize,
    ) -> Result<Vec<String>, Error> {
        Err(Error::Unavailable)
    }

    /// Stores a prepared suggestion, or `rate-limited` past the lens's daily
    /// limit.
    fn emit_suggestion(
        &self,
        _ctx: &LensCtx<'_>,
        _suggestion: &PreparedSuggestion,
    ) -> Result<i64, Error> {
        Err(Error::Unavailable)
    }

    /// Sends one egress request through the outbound pipeline and the broker.
    fn egress(&self, _ctx: &LensCtx<'_>, _call: &EgressCall) -> Result<EgressReply, Error> {
        Err(Error::Unavailable)
    }

    /// Asks the local model within the lens's scope (`llm:local`).
    fn llm_ask(
        &self,
        _ctx: &LensCtx<'_>,
        _question: &str,
        _range: Option<&TimeRange>,
    ) -> Result<LocalAnswer, Error> {
        Err(Error::Unavailable)
    }

    /// The lens received `source` in an earlier run. This run's receipts
    /// are tracked by the host itself.
    fn was_received(&self, _lens: LensId, _source: &SourceRef) -> bool {
        false
    }

    /// Adds this run's receipts to the lens's seen-set. Called once at the
    /// end of every run that started, whatever its outcome.
    fn record_received(&self, _lens: LensId, _sources: &[SourceRef]) {}
}

/// Refuses everything with `unavailable`.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoServices;

impl LensServices for NoServices {}

/// The one-letter code a source is stored under (`lens_received.kind`,
/// `lens_storage.source_refs`, `suggestions.citations`): `F` frame, `T`
/// transcript segment, `N` entity, `E` episode.
#[must_use]
pub const fn source_code(source: &SourceRef) -> (&'static str, i64) {
    match *source {
        SourceRef::Frame(id) => ("F", id),
        SourceRef::Transcript(id) => ("T", id),
        SourceRef::Entity(id) => ("N", id),
        SourceRef::Episode(id) => ("E", id),
    }
}

/// `["F12","T3"]`, the stored form of a list of sources.
#[must_use]
pub fn sources_json(sources: &[SourceRef]) -> String {
    let mut out = String::from("[");
    for (index, source) in sources.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let (kind, id) = source_code(source);
        out.push('"');
        out.push_str(kind);
        out.push_str(&id.to_string());
        out.push('"');
    }
    out.push(']');
    out
}
