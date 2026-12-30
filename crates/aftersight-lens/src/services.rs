//! What the host functions delegate to once the size caps and coarse
//! capability checks have passed.
//!
//! The daemon implements [`LensServices`] over the database, the memory
//! layer, the suggestion store and the egress broker (P2-17). Every method
//! defaults to `unavailable`, so a host wired with [`NoServices`] can run a
//! lens and refuse everything it asks for.
//!
//! Implementations must treat every argument as untrusted input from the
//! lens, and bound and scrub what they return.

use aftersight_core::LensId;

use crate::bindings::aftersight::lens::egress::{Header, Method, Response};
use crate::bindings::aftersight::lens::query::{EntityFilters, SearchFilters, TranscriptSegment};
use crate::bindings::aftersight::lens::types::{
    Entity, Episode, Error, Hit, SourceRef, SuggestionDraft, TimeRange,
};

/// One egress request, after the host's size checks.
#[derive(Clone, Debug)]
pub struct EgressCall {
    /// Exact hostname; the lens holds `egress:<host>`.
    pub host: String,
    /// Method.
    pub method: Method,
    /// Path and query.
    pub path: String,
    /// Request headers.
    pub headers: Vec<Header>,
    /// Text body.
    pub body: Option<String>,
}

/// The data and actions behind the lens interfaces.
///
/// Every `Err` is the typed [`Error`] the lens receives as is.
#[allow(clippy::missing_errors_doc)]
pub trait LensServices: Send + Sync {
    /// `query.search`.
    fn search(
        &self,
        _lens: LensId,
        _query: &str,
        _filters: &SearchFilters,
    ) -> Result<Vec<Hit>, Error> {
        Err(Error::Unavailable)
    }

    /// `query.get-frame-text`.
    fn frame_text(&self, _lens: LensId, _frame: i64) -> Result<Option<String>, Error> {
        Err(Error::Unavailable)
    }

    /// `query.get-transcript`.
    fn transcript(&self, _lens: LensId, _meeting: i64) -> Result<Vec<TranscriptSegment>, Error> {
        Err(Error::Unavailable)
    }

    /// `query.list-entities`.
    fn entities(&self, _lens: LensId, _filters: &EntityFilters) -> Result<Vec<Entity>, Error> {
        Err(Error::Unavailable)
    }

    /// `query.list-episodes`.
    fn episodes(&self, _lens: LensId, _range: &TimeRange) -> Result<Vec<Episode>, Error> {
        Err(Error::Unavailable)
    }

    /// `storage.get`.
    fn storage_get(&self, _lens: LensId, _key: &str) -> Result<Option<Vec<u8>>, Error> {
        Err(Error::Unavailable)
    }

    /// Bytes used by the lens's storage: every key plus every value.
    fn storage_usage(&self, _lens: LensId) -> Result<u64, Error> {
        Err(Error::Unavailable)
    }

    /// Bytes `key` and its value use now, if the key exists.
    fn storage_entry_len(&self, _lens: LensId, _key: &str) -> Result<Option<u64>, Error> {
        Err(Error::Unavailable)
    }

    /// `storage.put`, after the value cap and quota checks.
    fn storage_put(
        &self,
        _lens: LensId,
        _key: &str,
        _value: &[u8],
        _sources: &[SourceRef],
    ) -> Result<(), Error> {
        Err(Error::Unavailable)
    }

    /// `storage.delete`.
    fn storage_delete(&self, _lens: LensId, _key: &str) -> Result<bool, Error> {
        Err(Error::Unavailable)
    }

    /// `storage.list`, sorted.
    fn storage_list(&self, _lens: LensId, _prefix: &str) -> Result<Vec<String>, Error> {
        Err(Error::Unavailable)
    }

    /// `suggest.emit`, after the size checks.
    fn emit_suggestion(&self, _lens: LensId, _draft: &SuggestionDraft) -> Result<i64, Error> {
        Err(Error::Unavailable)
    }

    /// `egress.request`, after the size checks and the host check.
    fn egress(&self, _lens: LensId, _call: &EgressCall) -> Result<Response, Error> {
        Err(Error::Unavailable)
    }

    /// The lens received `source` in an earlier run (storage and suggestions
    /// may cite only received records). This run's receipts are tracked by
    /// the host itself.
    fn was_received(&self, _lens: LensId, _source: &SourceRef) -> bool {
        false
    }
}

/// Refuses everything with `unavailable`.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoServices;

impl LensServices for NoServices {}
