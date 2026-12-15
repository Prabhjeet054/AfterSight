//! The query side of hybrid search (Prompt 17): embeds the query with the
//! search model under a governor permit and a deadline, then runs
//! [`DbReader::hybrid_search`].
//!
//! Search never fails because the embedder cannot help. With no model
//! installed, the governor withholding permits (battery, heat, capture
//! load), a query the scrubber check refuses, a model other than the one the
//! vectors came from, or the semantic budget spent, the search runs
//! keyword-only and the page says `degraded: semantic_unavailable`.
//!
//! The total deadline is the query's timeout (2 s by default). Embedding
//! gets at most half of it, and at most [`QUERY_EMBED_BUDGET`]; when the
//! governor has paused embedding it is skipped at once. A query waits for a
//! permit behind at most the indexer's current batch.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use aftersight_db::{
    DbError, DbReader, HybridHit, HybridPage, HybridQuery, QueryVector, SearchMode, SEARCH_TIMEOUT,
};
use aftersight_governor::WorkClass;

use crate::{EmbedError, EmbedKind, Embedder, GovernedEmbedder};

/// The most a search spends embedding its query, permit wait included.
pub const QUERY_EMBED_BUDGET: Duration = Duration::from_secs(1);

/// `search.semantic_enabled` and `search.hybrid_alpha`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SearchConfig {
    /// Use vectors at all. Off: every search is keyword-only.
    pub semantic_enabled: bool,
    /// Weight of the semantic list in hybrid mode, 0.0 to 1.0.
    pub alpha: f64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self { semantic_enabled: true, alpha: 0.5 }
    }
}

/// A second-stage ranker (a cross-encoder, say) over one page of hits.
///
/// Phase 1 ships none: the candidates (multilingual-e5-small cross-encoders
/// and `bge-reranker` variants) cost tens of milliseconds per hit on CPU, so
/// reranking a 20-hit page would take most of the 300 ms p95 budget, and a
/// reranker needs its own verified model. The slot exists so one can be
/// added behind a setting without changing the search path.
///
/// It reorders hits within the page it is given; the cursor still follows
/// the fused order, so paging stays free of duplicates and gaps.
pub trait Reranker: Send + Sync {
    /// The manifest id of the model.
    fn model_id(&self) -> &str;

    /// Reorders `hits` for `query`, best first. It must neither add nor drop
    /// a hit, nor put a hit's text in a log or an error.
    ///
    /// # Errors
    ///
    /// Any [`EmbedError`]; the page is then kept in fused order.
    fn rerank(&self, query: &str, hits: &mut [HybridHit]) -> Result<(), EmbedError>;
}

/// Hybrid search over a capture database, with the embedder when there is
/// one. The embedder and settings can be swapped at any time (model
/// installed or removed, settings changed).
pub struct HybridSearcher {
    reader: DbReader,
    embedder: RwLock<Option<Arc<GovernedEmbedder>>>,
    config: RwLock<SearchConfig>,
    reranker: Option<Arc<dyn Reranker>>,
}

impl std::fmt::Debug for HybridSearcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HybridSearcher")
            .field("config", &self.config())
            .field("embedder", &self.embedder().is_some())
            .field("reranker", &self.reranker.as_ref().map(|reranker| reranker.model_id()))
            .finish_non_exhaustive()
    }
}

impl HybridSearcher {
    /// Searches `reader`, embedding queries with `embedder` when present.
    #[must_use]
    pub fn new(
        reader: DbReader,
        embedder: Option<Arc<GovernedEmbedder>>,
        config: SearchConfig,
    ) -> Self {
        Self {
            reader,
            embedder: RwLock::new(embedder),
            config: RwLock::new(config),
            reranker: None,
        }
    }

    /// Adds a second-stage ranker.
    #[must_use]
    pub fn with_reranker(mut self, reranker: Arc<dyn Reranker>) -> Self {
        self.reranker = Some(reranker);
        self
    }

    /// Replaces the embedder: `None` when the model is removed.
    pub fn set_embedder(&self, embedder: Option<Arc<GovernedEmbedder>>) {
        *self.embedder.write().unwrap_or_else(PoisonError::into_inner) = embedder;
    }

    /// Replaces the settings.
    pub fn set_config(&self, config: SearchConfig) {
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = config;
    }

    /// The settings in use.
    #[must_use]
    pub fn config(&self) -> SearchConfig {
        *self.config.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn embedder(&self) -> Option<Arc<GovernedEmbedder>> {
        self.embedder.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Runs `query`. Its mode defaults to hybrid when semantic search is on
    /// and keyword otherwise; its `alpha` is the configured one.
    ///
    /// # Errors
    ///
    /// [`DbError::Invalid`] for a query out of range or refused by the
    /// sanitizer (checked before anything is embedded), [`DbError::Timeout`]
    /// past the deadline, and database errors. Never an embedding error.
    pub async fn search(&self, mut query: HybridQuery) -> Result<HybridPage, DbError> {
        let started = Instant::now();
        let config = self.config();
        query.alpha = config.alpha;
        query.validate()?;
        let mode = query.mode.unwrap_or(if config.semantic_enabled {
            SearchMode::Hybrid
        } else {
            SearchMode::Keyword
        });
        query.mode = Some(mode);
        let timeout = query.timeout.unwrap_or(SEARCH_TIMEOUT);
        let weighted = mode == SearchMode::Semantic || query.alpha > 0.0;
        let vector = match (mode, config.semantic_enabled && weighted, query.embed_text()) {
            (SearchMode::Semantic | SearchMode::Hybrid, true, Some(text)) => {
                self.query_vector(text, (timeout / 2).min(QUERY_EMBED_BUDGET)).await
            }
            _ => None,
        };
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(DbError::Timeout);
        }
        query.timeout = Some(remaining);
        let text = self.reranker.as_ref().map(|_| query.q.clone());
        let mut page = self.reader.hybrid_search(query, vector).await?;
        if let (Some(reranker), Some(text)) = (&self.reranker, text) {
            // The page in fused order is a fine answer: a reranker failure
            // is not the caller's.
            let mut hits = std::mem::take(&mut page.hits);
            let count = hits.len();
            if reranker.rerank(&text, &mut hits).is_err() || hits.len() != count {
                hits.sort_by(|a, b| {
                    b.score
                        .total_cmp(&a.score)
                        .then(b.ts.cmp(&a.ts))
                        .then(a.source.cmp(&b.source))
                        .then(b.id.cmp(&a.id))
                });
            }
            page.hits = hits;
        }
        Ok(page)
    }

    /// The query's vector, or `None` when it cannot be had within `budget`.
    async fn query_vector(&self, text: &str, budget: Duration) -> Option<QueryVector> {
        let embedder = self.embedder()?;
        // Uninstalled (its sessions may still be loaded), or paused for
        // battery, heat or capture load: no permit is coming, so do not wait
        // for one.
        if !embedder.installed() || !embedder.governor().allows(WorkClass::Embed) {
            return None;
        }
        let model = embedder.model_id().to_owned();
        let text = text.to_owned();
        let deadline = Instant::now() + budget;
        let task = tokio::task::spawn_blocking(move || {
            embedder.embed_some(&[text.as_str()], EmbedKind::Query, deadline)
        });
        // A little past the permit deadline for the inference itself.
        match tokio::time::timeout(budget + budget / 2, task).await {
            Ok(Ok(Ok(mut vectors))) if vectors.len() == 1 => {
                vectors.pop().map(|vector| QueryVector { model, vector })
            }
            _ => None,
        }
    }
}
