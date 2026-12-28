//! Where the engine reads history: the hybrid search of Prompt 17, meeting
//! titles, and a frame's full text. A trait, so the pipeline runs in tests
//! without a database.

use std::sync::Arc;

use aftersight_core::FrameId;
use aftersight_db::{DbError, DbReader, HybridPage, HybridQuery, MeetingRow, SearchMode};
use aftersight_embed::HybridSearcher;

use crate::provider::BoxFuture;

/// The stored history the engine searches. Implementations never log the
/// query or the text they return.
pub trait HistorySource: Send + Sync {
    /// A hybrid search (keyword and semantic, fused).
    fn search(&self, query: HybridQuery) -> BoxFuture<'_, Result<HybridPage, DbError>>;

    /// Meetings that overlap `[from, to)`.
    fn meetings(&self, from: i64, to: i64) -> BoxFuture<'_, Result<Vec<MeetingRow>, DbError>>;

    /// A frame's stored (scrubbed) text, `None` when it is gone.
    fn frame_text(&self, id: i64) -> BoxFuture<'_, Result<Option<String>, DbError>>;

    /// A frame's page URL, when it has one. Read only for a cloud answer, so
    /// `cloud.local_only_hosts` can keep the frame on the device.
    fn frame_url(&self, id: i64) -> BoxFuture<'_, Result<Option<String>, DbError>>;
}

/// The capture database through the hybrid searcher.
pub struct DbHistory {
    searcher: Arc<HybridSearcher>,
    reader: DbReader,
}

impl std::fmt::Debug for DbHistory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("DbHistory").finish_non_exhaustive()
    }
}

impl DbHistory {
    /// Searches with `searcher` and reads details with `reader`.
    #[must_use]
    pub fn new(searcher: Arc<HybridSearcher>, reader: DbReader) -> Self {
        Self { searcher, reader }
    }
}

impl HistorySource for DbHistory {
    /// Without a usable query vector the searcher falls back to the Phase 0
    /// keyword search, which needs every term: a question ("what was the
    /// invoice total") rarely has them all. The engine then searches again
    /// as hybrid at `alpha` 0, which needs no vector and keeps the any-term
    /// keyword list hybrid search ranks for natural-language questions. The
    /// page stays marked degraded.
    fn search(&self, query: HybridQuery) -> BoxFuture<'_, Result<HybridPage, DbError>> {
        Box::pin(async move {
            let page = self.searcher.search(query.clone()).await?;
            if page.degraded.is_none() {
                return Ok(page);
            }
            let keyword_any = HybridQuery { mode: Some(SearchMode::Hybrid), alpha: 0.0, ..query };
            let mut page_any = self.reader.hybrid_search(keyword_any, None).await?;
            page_any.degraded = page.degraded;
            Ok(page_any)
        })
    }

    fn meetings(&self, from: i64, to: i64) -> BoxFuture<'_, Result<Vec<MeetingRow>, DbError>> {
        Box::pin(self.reader.meetings(from, to))
    }

    fn frame_text(&self, id: i64) -> BoxFuture<'_, Result<Option<String>, DbError>> {
        Box::pin(async move {
            Ok(self.reader.frame_detail(FrameId::from_raw(id)).await?.map(|frame| frame.text))
        })
    }

    fn frame_url(&self, id: i64) -> BoxFuture<'_, Result<Option<String>, DbError>> {
        Box::pin(async move {
            Ok(self.reader.frame_detail(FrameId::from_raw(id)).await?.and_then(|frame| frame.url))
        })
    }
}
