// Callers live in the macOS boot path, so Linux clippy sees this module unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
//! The semantic indexer in the daemon (Phase 1 Prompt 16, ADR 0024).
//!
//! When `search.semantic_enabled` is on and the embedding model is
//! installed and verifies, the model is loaded off the async runtime and the
//! indexer runs under the governor. Either way the index's counts are kept
//! current in the health report's `index` section, so the app can show
//! `indexed / total` and how many vectors the cap dropped.
//!
//! A model that is not installed is not fetched here: installing models is
//! the user's choice (S14). Settings changes apply at the next start. The
//! model comes from the store verified at start (the signed manifest and
//! the installed files' hashes); when the indexer does not run, the `index`
//! section says why ([`IndexReason`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aftersight_config::Settings;
use aftersight_core::{Clock, HealthReport, IndexHealth, IndexReason};
use aftersight_db::{DbReader, DbWriter};
use aftersight_embed::{
    default_model_id, DbVectorStore, EmbedConfig, GovernedEmbedder, Indexer, IndexerConfig,
    OnnxConfig,
};
use aftersight_governor::Governor;
use aftersight_models::{ModelError, ModelId, ModelStore};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

/// How often the health section is refreshed.
#[cfg(not(test))]
const HEALTH_EVERY: Duration = Duration::from_secs(10);
#[cfg(test)]
const HEALTH_EVERY: Duration = Duration::from_millis(100);
/// How long shutdown waits for the indexer's current step.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// Indexer lag (oldest work without a vector) above this is degraded.
pub(crate) const INDEX_LAG_MS: i64 = 60 * 60 * 1000;

/// The indexer and its health reporter.
pub(crate) struct IndexerRuntime {
    wake: Arc<Notify>,
    indexer: Arc<std::sync::Mutex<Option<Arc<Indexer>>>>,
    running: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    task: JoinHandle<()>,
    health_task: JoinHandle<()>,
}

/// What the indexer needs from boot.
pub(crate) struct IndexerDeps {
    /// The model store verified at start; `None` when the manifest did not
    /// verify (no model may load).
    pub models: Option<Arc<ModelStore>>,
    pub reader: DbReader,
    pub writer: DbWriter,
    pub clock: Arc<dyn Clock>,
    pub governor: Option<Arc<Governor>>,
    pub health: Option<watch::Sender<HealthReport>>,
    /// Chat's searcher: given the embedding model once it loads.
    pub searcher: Option<Arc<aftersight_embed::HybridSearcher>>,
}

impl IndexerRuntime {
    /// Starts the health reporter, and the indexer when it can run. Never
    /// fails: without the model, or without a governor, semantic search is
    /// off and keyword search is unaffected.
    pub(crate) fn start(settings: &Settings, deps: IndexerDeps) -> Self {
        let wake = Arc::new(Notify::new());
        let running = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let reason = Arc::new(Mutex::new(None));
        let flags = || Flags {
            running: Arc::clone(&running),
            paused: Arc::clone(&paused),
            reason: Arc::clone(&reason),
        };
        let slot = Arc::new(std::sync::Mutex::new(None::<Arc<Indexer>>));
        let cap = settings.search.max_vectors;
        let health_task = tokio::spawn(report_health(
            deps.reader.clone(),
            deps.health.clone(),
            flags(),
            Arc::clone(&deps.clock),
            cap,
        ));
        let task = match (settings.search.semantic_enabled, deps.governor.clone()) {
            (true, Some(governor)) => tokio::spawn(load_and_run(
                settings.clone(),
                deps,
                governor,
                Arc::clone(&wake),
                flags(),
                Arc::clone(&slot),
            )),
            (false, _) => {
                tracing::info!("semantic search is off; the index is not built");
                set_reason(&reason, IndexReason::Disabled);
                tokio::spawn(async {})
            }
            (true, None) => {
                tracing::warn!("no governor; the semantic index is not built");
                set_reason(&reason, IndexReason::NoGovernor);
                tokio::spawn(async {})
            }
        };
        Self { wake, indexer: slot, running, paused, task, health_task }
    }

    /// Pauses (or resumes) indexing: the daemon's disk supervisor sets it
    /// while free disk is below 5 GB.
    pub(crate) fn set_paused(&self, paused: bool) {
        if self.paused.swap(paused, Ordering::SeqCst) != paused {
            if paused {
                tracing::warn!("semantic indexing paused: free disk is low");
            } else {
                tracing::info!("semantic indexing resumed");
            }
            self.wake.notify_one();
        }
    }

    /// For the API's rebuild route.
    pub(crate) fn waker(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    /// Stops the indexer at its next step and waits a little for it, so the
    /// database writer can drain and close.
    pub(crate) async fn stop(self) {
        let indexer = self.indexer.lock().ok().and_then(|slot| slot.clone());
        if let Some(indexer) = indexer {
            indexer.stop();
        }
        self.running.store(false, Ordering::SeqCst);
        self.health_task.abort();
        let mut task = self.task;
        if tokio::time::timeout(STOP_WAIT, &mut task).await.is_err() {
            task.abort();
        }
    }
}

struct Flags {
    running: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    reason: Arc<Mutex<Option<IndexReason>>>,
}

fn set_reason(slot: &Mutex<Option<IndexReason>>, reason: IndexReason) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason);
}

/// Why `open` refused the model.
const fn open_reason(err: &ModelError) -> IndexReason {
    match err {
        ModelError::NotInstalled | ModelError::NotInManifest => IndexReason::ModelMissing,
        ModelError::Integrity(_) => IndexReason::ModelCorrupt,
        ModelError::Signature | ModelError::Manifest(_) => IndexReason::ManifestUnverified,
        _ => IndexReason::LoadFailed,
    }
}

async fn load_and_run(
    settings: Settings,
    deps: IndexerDeps,
    governor: Arc<Governor>,
    wake: Arc<Notify>,
    flags: Flags,
    slot: Arc<std::sync::Mutex<Option<Arc<Indexer>>>>,
) {
    let configured = settings.search.embed_model.as_str();
    let model = if configured == "default" { default_model_id() } else { configured };
    let models = deps.models.clone();
    let model_id = model.to_owned();
    let threads = settings.governor.max_ml_cores;
    // Verifying the files and compiling the model takes seconds: off the runtime.
    let loaded = tokio::task::spawn_blocking(move || {
        let store = models.ok_or(IndexReason::ManifestUnverified)?;
        let id = ModelId::parse(&model_id).ok_or(IndexReason::ManifestUnverified)?;
        let path = store.open(&id).map_err(|err| open_reason(&err))?;
        GovernedEmbedder::onnx(
            &path,
            OnnxConfig::default().capped(threads),
            EmbedConfig::default(),
            governor,
        )
        .map_err(|_| IndexReason::LoadFailed)
    })
    .await;
    let embedder = match loaded {
        Ok(Ok(embedder)) => Arc::new(embedder),
        Ok(Err(why)) => {
            tracing::warn!(model, reason = why.as_str(), "semantic index off");
            set_reason(&flags.reason, why);
            return;
        }
        Err(_) => {
            set_reason(&flags.reason, IndexReason::LoadFailed);
            return;
        }
    };
    if let Some(searcher) = deps.searcher.as_ref() {
        searcher.set_embedder(Some(Arc::clone(&embedder)));
    }
    let store =
        DbVectorStore::new(deps.reader, deps.writer, deps.clock, settings.search.max_vectors);
    let config =
        IndexerConfig { vector_cap: settings.search.max_vectors, ..IndexerConfig::default() };
    let indexer =
        Arc::new(Indexer::new(store, embedder, config).with_wake(wake).with_pause(flags.paused));
    let running = flags.running;
    if let Ok(mut held) = slot.lock() {
        *held = Some(Arc::clone(&indexer));
    }
    running.store(true, Ordering::SeqCst);
    tracing::info!(model, cap = settings.search.max_vectors, "semantic indexer started");
    indexer.run().await;
    running.store(false, Ordering::SeqCst);
}

async fn report_health(
    reader: DbReader,
    health: Option<watch::Sender<HealthReport>>,
    flags: Flags,
    clock: Arc<dyn Clock>,
    cap: u64,
) {
    let Some(health) = health else {
        return;
    };
    let mut every = tokio::time::interval(HEALTH_EVERY);
    loop {
        every.tick().await;
        let Ok(progress) = reader.index_progress().await else {
            continue;
        };
        let running = flags.running.load(Ordering::SeqCst);
        let lag_ms = running
            .then(|| progress.oldest_waiting_ts.map(|ts| clock.now_ms().saturating_sub(ts).max(0)))
            .flatten();
        let section = IndexHealth {
            indexed: progress.indexed,
            total: progress.total,
            pending: progress.pending,
            capped: progress.capped,
            refused: progress.refused,
            sources_waiting: progress.sources_waiting,
            max_vectors: cap,
            model: progress.model_id,
            next_model: progress.next_model_id,
            next_indexed: progress.next_indexed,
            running,
            lag_ms,
            paused: flags.paused.load(Ordering::SeqCst),
            lagging: lag_ms.is_some_and(|lag| lag > INDEX_LAG_MS),
            reason: *flags.reason.lock().unwrap_or_else(PoisonError::into_inner),
        };
        health.send_modify(|report| report.index = Some(section));
    }
}
