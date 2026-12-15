//! The embedder everyone uses: inference only under governor permits.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_governor::{Cost, Governor, WorkClass};
use aftersight_models::VerifiedModelPath;

use crate::embedder::{EmbedKind, Embedder, InferenceEngine};
use crate::guard::check_scrubbed;
use crate::onnx::{OnnxConfig, OnnxEngine};
use crate::EmbedError;

/// Batching and waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmbedConfig {
    /// Texts per inference batch (1 to 256).
    pub batch_size: usize,
    /// How long [`Embedder::embed`] waits for each permit before
    /// [`EmbedError::Busy`].
    pub permit_wait: Duration,
}

impl EmbedConfig {
    /// The default batch size.
    pub const DEFAULT_BATCH: usize = 32;
    /// The largest batch size accepted.
    pub const MAX_BATCH: usize = 256;
}

impl Default for EmbedConfig {
    fn default() -> Self {
        Self { batch_size: Self::DEFAULT_BATCH, permit_wait: Duration::from_secs(5) }
    }
}

/// Counts since load. No content.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EmbedStats {
    /// Inference batches run.
    pub batches: u64,
    /// Texts embedded.
    pub texts: u64,
    /// Calls that stopped at a batch boundary because the permit was revoked.
    pub yields: u64,
    /// Calls refused by the scrubber check.
    pub refused: u64,
    /// Calls that got no permit before their deadline.
    pub busy: u64,
}

#[derive(Default)]
struct Counters {
    batches: AtomicU64,
    texts: AtomicU64,
    yields: AtomicU64,
    refused: AtomicU64,
    busy: AtomicU64,
}

/// An [`InferenceEngine`] behind the governor: every batch runs under a
/// `WorkClass::Embed` permit, and a revoked permit stops the call at the
/// next batch boundary. Texts are checked for unredacted high-severity
/// secrets before anything runs.
pub struct GovernedEmbedder {
    engine: Arc<dyn InferenceEngine>,
    governor: Arc<Governor>,
    config: EmbedConfig,
    counters: Counters,
}

impl std::fmt::Debug for GovernedEmbedder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GovernedEmbedder")
            .field("model", &self.engine.model_id())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl GovernedEmbedder {
    /// `engine` behind `governor`. The batch size is clamped to 1 to
    /// [`EmbedConfig::MAX_BATCH`].
    #[must_use]
    pub fn new(
        engine: Arc<dyn InferenceEngine>,
        governor: Arc<Governor>,
        mut config: EmbedConfig,
    ) -> Self {
        config.batch_size = config.batch_size.clamp(1, EmbedConfig::MAX_BATCH);
        Self { engine, governor, config, counters: Counters::default() }
    }

    /// The ONNX model at `model` (a `text_embed` model listed in
    /// [`crate::MODEL_SPECS`]).
    ///
    /// # Errors
    ///
    /// [`EmbedError::Model`] for an unknown or malformed model,
    /// [`EmbedError::Engine`] when ONNX Runtime cannot open it.
    pub fn onnx(
        model: &VerifiedModelPath,
        onnx: OnnxConfig,
        config: EmbedConfig,
        governor: Arc<Governor>,
    ) -> Result<Self, EmbedError> {
        let engine = OnnxEngine::load(model, onnx)?;
        Ok(Self::new(Arc::new(engine), governor, config))
    }

    /// Embeds a prefix of `texts`, a batch at a time, under one permit.
    ///
    /// Returns fewer vectors than texts when the permit is revoked (battery,
    /// heat, capture latency, or higher-priority work waiting); the caller
    /// continues later with the rest. Returns none when no permit was
    /// granted before `deadline`.
    ///
    /// # Errors
    ///
    /// [`EmbedError::Unscrubbed`] (checked before anything runs) and engine
    /// errors.
    pub fn embed_some(
        &self,
        texts: &[&str],
        kind: EmbedKind,
        deadline: Instant,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.check(texts)?;
        self.run(texts, kind, deadline)
    }

    /// Tokens the model sees for `text` (for chunking to the model's
    /// window). Needs no permit: tokenizing is cheap and runs no model.
    ///
    /// # Errors
    ///
    /// [`EmbedError::Engine`] when the text cannot be tokenized.
    pub fn token_count(&self, text: &str, kind: EmbedKind) -> Result<usize, EmbedError> {
        self.engine.token_count(text, kind)
    }

    /// Byte ranges of `text`'s tokens, uncut, for the chunker. No permit.
    ///
    /// # Errors
    ///
    /// [`EmbedError::Engine`] when the text cannot be tokenized.
    pub fn token_spans(&self, text: &str) -> Result<Vec<std::ops::Range<usize>>, EmbedError> {
        self.engine.token_spans(text)
    }

    /// Counts since load.
    #[must_use]
    pub fn stats(&self) -> EmbedStats {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        EmbedStats {
            batches: read(&self.counters.batches),
            texts: read(&self.counters.texts),
            yields: read(&self.counters.yields),
            refused: read(&self.counters.refused),
            busy: read(&self.counters.busy),
        }
    }

    /// Batching and waiting.
    #[must_use]
    pub const fn config(&self) -> EmbedConfig {
        self.config
    }

    /// Whether the model's files are still installed: false once the user
    /// uninstalled it, though its sessions are still loaded.
    #[must_use]
    pub fn installed(&self) -> bool {
        self.engine.installed()
    }

    /// The governor the permits come from.
    #[must_use]
    pub fn governor(&self) -> &Arc<Governor> {
        &self.governor
    }

    fn check(&self, texts: &[&str]) -> Result<(), EmbedError> {
        check_scrubbed(texts).inspect_err(|_| {
            self.counters.refused.fetch_add(1, Ordering::Relaxed);
        })
    }

    fn run(
        &self,
        texts: &[&str],
        kind: EmbedKind,
        deadline: Instant,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let cost = Cost::cores(self.engine.cores());
        let Some(permit) = self.governor.acquire_until(WorkClass::Embed, cost, deadline) else {
            self.counters.busy.fetch_add(1, Ordering::Relaxed);
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(self.config.batch_size) {
            let vectors = self.engine.infer(batch, kind)?;
            let dim = self.engine.dim();
            if vectors.len() != batch.len() || vectors.iter().any(|vector| vector.len() != dim) {
                return Err(EmbedError::Engine("the engine returned the wrong number of vectors"));
            }
            out.extend(vectors);
            self.counters.batches.fetch_add(1, Ordering::Relaxed);
            self.counters.texts.fetch_add(batch.len() as u64, Ordering::Relaxed);
            if out.len() < texts.len() && permit.should_yield() {
                self.counters.yields.fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
        Ok(out)
    }
}

impl Embedder for GovernedEmbedder {
    /// Every text, yielding between batches when told to and asking again.
    /// [`EmbedError::Busy`] when a permit does not come within
    /// [`EmbedConfig::permit_wait`].
    fn embed(&self, texts: &[&str], kind: EmbedKind) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.check(texts)?;
        let mut out = Vec::with_capacity(texts.len());
        while out.len() < texts.len() {
            let more =
                self.run(&texts[out.len()..], kind, Instant::now() + self.config.permit_wait)?;
            if more.is_empty() {
                return Err(EmbedError::Busy);
            }
            out.extend(more);
        }
        Ok(out)
    }

    fn dim(&self) -> usize {
        self.engine.dim()
    }

    fn model_id(&self) -> &str {
        self.engine.model_id()
    }
}
