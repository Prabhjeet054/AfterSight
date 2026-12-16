//! The semantic indexer in the daemon (Phase 1 Prompt 16, ADR 0024).
//!
//! When `search.semantic_enabled` is on and the embedding model is
//! installed and verifies, the model is loaded off the async runtime and the
//! indexer runs under the governor. Either way the index's counts are kept
//! current in the health report's `index` section, so the app can show
//! `indexed / total` and how many vectors the cap dropped.
//!
//! A model that is not installed is not fetched here: installing models is
//! the user's choice (S14). Settings changes apply at the next start.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aftersight_config::Settings;
use aftersight_core::{Clock, HealthReport, IndexHealth};
use aftersight_db::{DbReader, DbWriter};
use aftersight_embed::{
    default_model_id, DbVectorStore, EmbedConfig, GovernedEmbedder, Indexer, IndexerConfig,
    OnnxConfig,
};
use aftersight_governor::Governor;
use aftersight_models::{Manifest, ModelId, ModelStore};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

/// How often the health section is refreshed.
const HEALTH_EVERY: Duration = Duration::from_secs(10);
/// How long shutdown waits for the indexer's current step.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// The indexer and its health reporter.
pub(crate) struct IndexerRuntime {
    wake: Arc<Notify>,
    indexer: Arc<std::sync::Mutex<Option<Arc<Indexer>>>>,
    running: Arc<AtomicBool>,
    task: JoinHandle<()>,
    health_task: JoinHandle<()>,
}

/// What the indexer needs from boot.
pub(crate) struct IndexerDeps {
    pub data_dir: PathBuf,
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
        let slot = Arc::new(std::sync::Mutex::new(None::<Arc<Indexer>>));
        let cap = settings.search.max_vectors;
        let health_task = tokio::spawn(report_health(
            deps.reader.clone(),
            deps.health.clone(),
            Arc::clone(&running),
            cap,
        ));
        let task = match (settings.search.semantic_enabled, deps.governor.clone()) {
            (true, Some(governor)) => tokio::spawn(load_and_run(
                settings.clone(),
                deps,
                governor,
                Arc::clone(&wake),
                Arc::clone(&running),
                Arc::clone(&slot),
            )),
            (false, _) => {
                tracing::info!("semantic search is off; the index is not built");
                tokio::spawn(async {})
            }
            (true, None) => {
                tracing::warn!("no governor; the semantic index is not built");
                tokio::spawn(async {})
            }
        };
        Self { wake, indexer: slot, running, task, health_task }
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

async fn load_and_run(
    settings: Settings,
    deps: IndexerDeps,
    governor: Arc<Governor>,
    wake: Arc<Notify>,
    running: Arc<AtomicBool>,
    slot: Arc<std::sync::Mutex<Option<Arc<Indexer>>>>,
) {
    let configured = settings.search.embed_model.as_str();
    let model = if configured == "default" { default_model_id() } else { configured };
    let data_dir = deps.data_dir.clone();
    let clock = Arc::clone(&deps.clock);
    let model_id = model.to_owned();
    let threads = settings.governor.max_ml_cores;
    // Verifying the files and compiling the model takes seconds: off the runtime.
    let loaded = tokio::task::spawn_blocking(move || {
        let manifest = Manifest::bundled().map_err(|_| "the model manifest does not verify")?;
        let store = ModelStore::new(&data_dir, manifest, clock)
            .map_err(|_| "the model store cannot open")?;
        let id = ModelId::parse(&model_id).ok_or("the embedding model id is invalid")?;
        let path = store.open(&id).map_err(|_| "the embedding model is not installed")?;
        GovernedEmbedder::onnx(
            &path,
            OnnxConfig::default().capped(threads),
            EmbedConfig::default(),
            governor,
        )
        .map_err(|_| "the embedding model cannot load")
    })
    .await;
    let embedder = match loaded {
        Ok(Ok(embedder)) => Arc::new(embedder),
        Ok(Err(why)) => {
            tracing::info!(model, reason = why, "semantic index off");
            return;
        }
        Err(_) => return,
    };
    if let Some(searcher) = deps.searcher.as_ref() {
        searcher.set_embedder(Some(Arc::clone(&embedder)));
    }
    let store =
        DbVectorStore::new(deps.reader, deps.writer, deps.clock, settings.search.max_vectors);
    let config =
        IndexerConfig { vector_cap: settings.search.max_vectors, ..IndexerConfig::default() };
    let indexer = Arc::new(Indexer::new(store, embedder, config).with_wake(wake));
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
    running: Arc<AtomicBool>,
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
            running: running.load(Ordering::SeqCst),
        };
        health.send_modify(|report| report.index = Some(section));
    }
}
