//! Moving the index to a new embedding model.
//!
//! Vectors are tagged with the model that made them, and search uses one
//! model's vectors at a time (a query vector is only comparable with
//! vectors from the same model). When the configured model differs from the
//! store's search model, [`reembed`] embeds every chunk with the new model
//! under governor permits, recent chunks first, while search keeps using the
//! old vectors. When no chunk is missing a new vector, the store switches
//! search to the new model and deletes the old vectors in one step
//! ([`VectorStore::activate`]). Old vectors are never deleted before then.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_governor::MlPool;

use crate::embedder::{EmbedKind, Embedder};
use crate::{EmbedError, GovernedEmbedder};

/// Chunks fetched and stored per round: the `DbWriter` batch limit.
pub const REEMBED_BATCH: usize = 64;

/// How long to wait before asking again when the governor gave no permit.
const DEFERRED_RETRY: Duration = Duration::from_secs(1);

/// A chunk's id and scrubbed text. `Debug` leaves the text out.
#[derive(Clone, PartialEq, Eq)]
pub struct ChunkText {
    /// The chunk's row id.
    pub id: i64,
    /// Scrubbed text, as stored.
    pub text: String,
}

impl std::fmt::Debug for ChunkText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChunkText")
            .field("id", &self.id)
            .field("text_len", &self.text.len())
            .finish()
    }
}

/// Where vectors live. In the daemon this is `chunk_vec` inside the
/// `SQLCipher` database, written through the `DbWriter` (Prompt 16).
pub trait VectorStore: Send + Sync {
    /// The model whose vectors search uses now; `None` before the first.
    fn search_model(&self) -> impl Future<Output = Result<Option<String>, EmbedError>> + Send;

    /// Up to `limit` chunks with no vector from `model` that were not
    /// refused for it, most recent first.
    fn missing(
        &self,
        model: &str,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<ChunkText>, EmbedError>> + Send;

    /// Stores vectors from `model`. Vectors from other models stay.
    fn store(
        &self,
        model: &str,
        vectors: Vec<(i64, Vec<f32>)>,
    ) -> impl Future<Output = Result<(), EmbedError>> + Send;

    /// Records that `chunk` was refused by the embedder's scrubber check, so
    /// it is not offered again for `model` (its text stays keyword-searchable).
    fn refuse(
        &self,
        model: &str,
        chunk: i64,
    ) -> impl Future<Output = Result<(), EmbedError>> + Send;

    /// Makes `model` the search model and deletes every other model's
    /// vectors, in one transaction. Returns how many were deleted.
    fn activate(&self, model: &str) -> impl Future<Output = Result<u64, EmbedError>> + Send;
}

/// What a [`reembed`] run did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReembedReport {
    /// Chunks given a vector from the new model.
    pub embedded: u64,
    /// Rounds that got no permit and waited.
    pub deferred: u64,
    /// Rounds the governor cut short (permit revoked between batches).
    pub partial: u64,
    /// Chunks refused by the scrubber check.
    pub refused: u64,
    /// Old vectors deleted when the new model was activated.
    pub removed: u64,
    /// Whether search now uses the new model.
    pub activated: bool,
}

/// Brings `store` to `embedder`'s model: embeds every chunk missing a
/// vector from it on the governor's embedding pool, then activates it.
/// Returns early, not activated, when `stop` is set; a later run continues
/// where this one stopped (the vectors already stored are kept).
///
/// # Errors
///
/// Store and engine errors. A chunk refused by the scrubber check is
/// recorded with [`VectorStore::refuse`] and skipped, not an error.
pub async fn reembed<S: VectorStore>(
    store: &S,
    embedder: &Arc<GovernedEmbedder>,
    stop: &AtomicBool,
) -> Result<ReembedReport, EmbedError> {
    reembed_until(store, embedder, stop, None).await
}

/// [`reembed`], returning early, not activated, at `deadline`: the indexer
/// gives each round a budget so new content is chunked between rounds.
///
/// # Errors
///
/// As [`reembed`].
pub async fn reembed_until<S: VectorStore>(
    store: &S,
    embedder: &Arc<GovernedEmbedder>,
    stop: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<ReembedReport, EmbedError> {
    let model = embedder.model_id().to_owned();
    let mut report = ReembedReport::default();
    loop {
        if stop.load(Ordering::SeqCst) || deadline.is_some_and(|end| Instant::now() >= end) {
            return Ok(report);
        }
        let chunks = store.missing(&model, REEMBED_BATCH).await?;
        if chunks.is_empty() {
            if store.search_model().await?.as_deref() != Some(model.as_str()) {
                report.removed = store.activate(&model).await?;
            }
            report.activated = true;
            return Ok(report);
        }
        match embed_on_pool(embedder, &chunks).await? {
            Ok(vectors) if vectors.is_empty() => {
                report.deferred += 1;
                tokio::time::sleep(DEFERRED_RETRY).await;
            }
            Ok(vectors) => {
                if vectors.len() < chunks.len() {
                    report.partial += 1;
                }
                report.embedded += vectors.len() as u64;
                let rows = chunks.iter().map(|chunk| chunk.id).zip(vectors).collect();
                store.store(&model, rows).await?;
            }
            Err(EmbedError::Unscrubbed { index, .. }) => {
                let chunk = chunks.get(index).ok_or(EmbedError::Engine("refused index"))?;
                store.refuse(&model, chunk.id).await?;
                report.refused += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// One governed `embed_some` call on the embedding pool's thread. The outer
/// error is the pool being gone; the inner one is the call's.
async fn embed_on_pool(
    embedder: &Arc<GovernedEmbedder>,
    chunks: &[ChunkText],
) -> Result<Result<Vec<Vec<f32>>, EmbedError>, EmbedError> {
    let texts: Vec<String> = chunks.iter().map(|chunk| chunk.text.clone()).collect();
    let (reply, result) = tokio::sync::oneshot::channel();
    let job = Arc::clone(embedder);
    let wait = embedder.config().permit_wait;
    embedder
        .governor()
        .spawn_on(MlPool::Embed, move || {
            let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
            let _ = reply.send(job.embed_some(&refs, EmbedKind::Passage, Instant::now() + wait));
        })
        .map_err(|_| EmbedError::Stopped)?;
    result.await.map_err(|_| EmbedError::Stopped)
}
