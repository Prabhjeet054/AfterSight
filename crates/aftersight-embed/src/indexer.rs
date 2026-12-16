//! The background indexer (Phase 1 Prompt 16, ADR 0024).
//!
//! Each round it:
//! 1. reads frames and transcripts the chunker has not seen, in id order,
//!    chunks them on the embedding pool's thread, and stores the chunks
//!    through the `DbWriter` (for up to [`IndexerConfig::chunk_budget`]);
//! 2. embeds chunks with no vector, most recent first, in batches of at most
//!    64 under governor permits, and stores the vectors through the
//!    `DbWriter`, which holds the index to the vector cap (for up to
//!    [`IndexerConfig::embed_budget`]);
//! 3. waits [`IndexerConfig::idle`] when nothing was left, or until woken.
//!
//! New content therefore waits at most one round plus the idle wait when
//! the governor allows embedding. A model change goes through the same loop:
//! chunks with no vector from the configured model are embedded into
//! `chunk_vec_next` while search keeps the old vectors, and the switch
//! happens when none is missing.
//!
//! The indexer logs counts only, never text or vectors.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::Clock;
use aftersight_db::{
    ChunkBatch, DbReader, DbWriter, FrameForIndex, NewChunk, TranscriptForIndex, DEFAULT_VECTOR_CAP,
};
use aftersight_governor::MlPool;
use tokio::sync::Notify;

use crate::chunker::{chunk_frame, chunk_transcripts};
use crate::reembed::{reembed_until, ChunkText, ReembedReport, VectorStore};
use crate::{EmbedError, GovernedEmbedder};

/// Smallest vector cap allowed.
pub const MIN_VECTOR_CAP: u64 = 1_000;
/// Frames or transcripts read per chunker step.
const SOURCE_BATCH: usize = 256;
/// A transcript turn whose last segment ended less than this long ago is
/// held for the next round: the speaker may still be talking.
const TURN_SETTLE_MS: i64 = 20_000;

/// How the indexer paces itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexerConfig {
    /// Most vectors kept; the oldest chunks lose theirs first.
    pub vector_cap: u64,
    /// Chunking time per round.
    pub chunk_budget: Duration,
    /// Embedding time per round.
    pub embed_budget: Duration,
    /// Wait between rounds when nothing is left.
    pub idle: Duration,
}

impl Default for IndexerConfig {
    fn default() -> Self {
        Self {
            vector_cap: DEFAULT_VECTOR_CAP,
            chunk_budget: Duration::from_secs(5),
            embed_budget: Duration::from_secs(10),
            idle: Duration::from_secs(5),
        }
    }
}

/// `chunk_vec` in the `SQLCipher` database, through the reader and writer.
#[derive(Clone)]
pub struct DbVectorStore {
    reader: DbReader,
    writer: DbWriter,
    clock: Arc<dyn Clock>,
    cap: u64,
    capped: Arc<AtomicU64>,
}

impl std::fmt::Debug for DbVectorStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("DbVectorStore").field("cap", &self.cap).finish_non_exhaustive()
    }
}

impl DbVectorStore {
    /// The store over `reader` and `writer`, holding at most `cap` vectors
    /// (at least [`MIN_VECTOR_CAP`]).
    #[must_use]
    pub fn new(reader: DbReader, writer: DbWriter, clock: Arc<dyn Clock>, cap: u64) -> Self {
        Self {
            reader,
            writer,
            clock,
            cap: cap.max(MIN_VECTOR_CAP),
            capped: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Vectors this store dropped to stay under the cap.
    #[must_use]
    pub fn capped(&self) -> u64 {
        self.capped.load(Ordering::Relaxed)
    }
}

fn store_error(_: impl std::fmt::Debug) -> EmbedError {
    EmbedError::Store("the capture database refused the index write")
}

impl VectorStore for DbVectorStore {
    async fn search_model(&self) -> Result<Option<String>, EmbedError> {
        Ok(self.reader.index_state().await.map_err(store_error)?.model_id)
    }

    async fn missing(&self, model: &str, limit: usize) -> Result<Vec<ChunkText>, EmbedError> {
        Ok(self
            .reader
            .pending_chunks(model, limit)
            .await
            .map_err(store_error)?
            .into_iter()
            .map(|chunk| ChunkText { id: chunk.id, text: chunk.text })
            .collect())
    }

    async fn store(&self, model: &str, vectors: Vec<(i64, Vec<f32>)>) -> Result<(), EmbedError> {
        let outcome = self
            .writer
            .index_vectors(model, vectors, self.clock.now_ms(), self.cap)
            .await
            .map_err(store_error)?;
        if outcome.capped > 0 {
            self.capped.fetch_add(outcome.capped, Ordering::Relaxed);
            tracing::info!(
                dropped = outcome.capped,
                cap = self.cap,
                "index cap: oldest vectors dropped"
            );
        }
        Ok(())
    }

    async fn refuse(&self, _model: &str, chunk: i64) -> Result<(), EmbedError> {
        self.writer.index_refuse(chunk).await.map_err(store_error)
    }

    async fn activate(&self, model: &str) -> Result<u64, EmbedError> {
        self.writer.index_activate(model).await.map_err(store_error)
    }
}

/// What one round did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoundReport {
    /// Frames and transcripts read by the chunker.
    pub sources: u64,
    /// Chunks stored.
    pub chunks: u64,
    /// Frames that joined an earlier frame's chunks.
    pub merged: u64,
    /// The embedding step.
    pub embed: ReembedReport,
    /// Whether work was left when a budget ran out.
    pub more: bool,
}

/// The background indexer. [`Indexer::wake`] starts the next round now
/// (after a reindex); [`Indexer::stop`] ends [`Indexer::run`].
pub struct Indexer {
    store: DbVectorStore,
    embedder: Arc<GovernedEmbedder>,
    config: IndexerConfig,
    stop: AtomicBool,
    paused: Arc<AtomicBool>,
    wake: Arc<Notify>,
}

impl std::fmt::Debug for Indexer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Indexer")
            .field("config", &self.config)
            .field("embedder", &self.embedder)
            .finish_non_exhaustive()
    }
}

impl Indexer {
    #[must_use]
    pub fn new(
        store: DbVectorStore,
        embedder: Arc<GovernedEmbedder>,
        config: IndexerConfig,
    ) -> Self {
        Self {
            store,
            embedder,
            config,
            stop: AtomicBool::new(false),
            paused: Arc::new(AtomicBool::new(false)),
            wake: Arc::new(Notify::new()),
        }
    }

    /// The same indexer woken by `wake` (shared with the API's rebuild route,
    /// which exists before the model has loaded).
    #[must_use]
    pub fn with_wake(mut self, wake: Arc<Notify>) -> Self {
        self.wake = wake;
        self
    }

    /// The same indexer paused while `paused` is set (the daemon sets it
    /// under disk pressure). Nothing is chunked or embedded while paused; the
    /// round in progress finishes.
    #[must_use]
    pub fn with_pause(mut self, paused: Arc<AtomicBool>) -> Self {
        self.paused = paused;
        self
    }

    /// Starts the next round now.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Ends [`Indexer::run`] at the next step.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// The store, for its counters.
    #[must_use]
    pub const fn store(&self) -> &DbVectorStore {
        &self.store
    }

    /// Rounds until [`Indexer::stop`]. A failed round is logged (no
    /// content) and retried after the idle wait.
    pub async fn run(&self) {
        while !self.stop.load(Ordering::SeqCst) {
            if self.paused.load(Ordering::SeqCst) {
                let _ = tokio::time::timeout(self.config.idle, self.wake.notified()).await;
                continue;
            }
            let more = match self.round().await {
                Ok(report) => {
                    if report.chunks + report.embed.embedded > 0 {
                        tracing::debug!(
                            chunks = report.chunks,
                            merged = report.merged,
                            embedded = report.embed.embedded,
                            deferred = report.embed.deferred,
                            refused = report.embed.refused,
                            "index round"
                        );
                    }
                    report.more && report.embed.deferred == 0
                }
                Err(EmbedError::Stopped) => return,
                Err(error) => {
                    tracing::warn!(%error, "index round failed");
                    false
                }
            };
            if !more {
                let _ = tokio::time::timeout(self.config.idle, self.wake.notified()).await;
            }
        }
    }

    /// One round: chunk new content, then embed, each within its budget.
    ///
    /// # Errors
    ///
    /// Store and engine errors; [`EmbedError::Stopped`] when stopped.
    pub async fn round(&self) -> Result<RoundReport, EmbedError> {
        let mut report = RoundReport::default();
        let chunk_end = Instant::now() + self.config.chunk_budget;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Err(EmbedError::Stopped);
            }
            let step = self.chunk_step().await?;
            report.sources += step.0;
            report.chunks += step.1;
            report.merged += step.2;
            if step.0 == 0 {
                break;
            }
            if Instant::now() >= chunk_end {
                report.more = true;
                break;
            }
        }
        let embed_end = Instant::now() + self.config.embed_budget;
        report.embed =
            reembed_until(&self.store, &self.embedder, &self.stop, Some(embed_end)).await?;
        if !report.embed.activated {
            report.more = true;
        }
        Ok(report)
    }

    /// Chunks one batch of unread frames and one of unread transcripts.
    /// Returns (sources read, chunks stored, frames merged).
    async fn chunk_step(&self) -> Result<(u64, u64, u64), EmbedError> {
        let reader = &self.store.reader;
        let state = reader.index_state().await.map_err(store_error)?;
        let frames =
            reader.frames_for_index(state.frames_done, SOURCE_BATCH).await.map_err(store_error)?;
        let mut previous = HashMap::new();
        if let Some(first) = frames.first() {
            let mut seen = std::collections::HashSet::new();
            for frame in &frames {
                if seen.insert((frame.app_id, frame.monitor_id)) {
                    let before = reader
                        .previous_frame(frame.app_id, frame.monitor_id, first.id)
                        .await
                        .map_err(store_error)?;
                    if let Some(found) = before {
                        previous.insert((frame.app_id, frame.monitor_id), found);
                    }
                }
            }
        }
        let transcripts = reader
            .transcripts_for_index(state.transcripts_done, SOURCE_BATCH)
            .await
            .map_err(store_error)?;
        let read = (frames.len() + transcripts.len()) as u64;
        if read == 0 {
            return Ok((0, 0, 0));
        }
        let hold =
            (transcripts.len() < SOURCE_BATCH).then(|| self.store.clock.now_ms() - TURN_SETTLE_MS);
        let frames_done = frames.last().map(|frame| frame.id);
        let (chunks, transcripts_done) =
            self.chunk_on_pool(frames, previous, transcripts, hold).await?;
        let batch = ChunkBatch { chunks, frames_done, transcripts_done };
        let outcome = self.store.writer.index_chunks(batch).await.map_err(store_error)?;
        // A held turn reads nothing new until it settles: not progress.
        let progressed = if frames_done.is_some() || transcripts_done > Some(state.transcripts_done)
        {
            read
        } else {
            0
        };
        Ok((progressed, outcome.stored, outcome.merged))
    }

    async fn chunk_on_pool(
        &self,
        frames: Vec<FrameForIndex>,
        mut previous: HashMap<(i64, i64), (i64, String)>,
        transcripts: Vec<TranscriptForIndex>,
        hold: Option<i64>,
    ) -> Result<(Vec<NewChunk>, Option<i64>), EmbedError> {
        let embedder = Arc::clone(&self.embedder);
        let (reply, result) = tokio::sync::oneshot::channel();
        self.embedder
            .governor()
            .spawn_on(MlPool::Embed, move || {
                let mut run = || -> Result<(Vec<NewChunk>, Option<i64>), EmbedError> {
                    let mut chunks = Vec::new();
                    for frame in &frames {
                        let key = (frame.app_id, frame.monitor_id);
                        let before = previous.get(&key).map(|(id, text)| (*id, text.as_str()));
                        chunks.extend(chunk_frame(embedder.as_ref(), frame, before)?);
                        previous.insert(key, (frame.id, frame.text.clone()));
                    }
                    let (more, done) = chunk_transcripts(embedder.as_ref(), &transcripts, hold)?;
                    chunks.extend(more);
                    Ok((chunks, done))
                };
                let _ = reply.send(run());
            })
            .map_err(|_| EmbedError::Stopped)?;
        result.await.map_err(|_| EmbedError::Stopped)?
    }
}
