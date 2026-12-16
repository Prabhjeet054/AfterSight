//! The chat answer engine behind the API's chat routes (Phase 1 Prompt 21,
//! ADR 0027, ADR 0037).
//!
//! The engine is built from the chat settings when a question is asked, and
//! kept until they change: Ollama on loopback with the chosen model pinned
//! by digest, the signed-Ollama process check (macOS), the ML governor, and
//! hybrid search over the capture database (with the embedding model when
//! the indexer has loaded it). Without a governor there is no engine and the
//! ask route answers 503.

use std::sync::{Arc, Mutex};

use aftersight_api::ChatBackend;
use aftersight_capture_macos::MacPortOwnerProbe;
use aftersight_config::Settings;
use aftersight_core::Clock;
use aftersight_db::DbReader;
use aftersight_embed::HybridSearcher;
use aftersight_governor::Governor;
use aftersight_llm::{
    AnswerEngine, AskConfig, DbHistory, Governed, LlmProvider, OllamaConfig, OllamaProcessCheck,
    OllamaProvider, PinnedModel, Timeouts, DIGEST_CHECK_TTL,
};

/// What an engine was built from.
#[derive(Clone, PartialEq, Eq)]
struct Key {
    url: String,
    model: String,
    digest: String,
    context: u32,
    scrub: aftersight_config::ScrubLevel,
}

/// Builds and caches the engine.
pub(crate) struct DaemonChat {
    reader: DbReader,
    searcher: Arc<HybridSearcher>,
    governor: Option<Arc<Governor>>,
    clock: Arc<dyn Clock>,
    cached: Mutex<Option<(Key, Arc<AnswerEngine>)>>,
    /// Tests answer with a mock model instead of Ollama.
    #[cfg(test)]
    mock: Option<Arc<dyn LlmProvider>>,
}

impl DaemonChat {
    pub(crate) fn new(
        reader: DbReader,
        searcher: Arc<HybridSearcher>,
        governor: Option<Arc<Governor>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            reader,
            searcher,
            governor,
            clock,
            cached: Mutex::new(None),
            #[cfg(test)]
            mock: None,
        }
    }

    /// The daemon's backend, answering with `provider` instead of Ollama.
    #[cfg(test)]
    pub(crate) fn with_mock_provider(mut self, provider: Arc<dyn LlmProvider>) -> Self {
        self.mock = Some(provider);
        self
    }

    fn build(&self, key: &Key) -> Option<Arc<AnswerEngine>> {
        let governor = self.governor.clone()?;
        let provider = self.provider(key)?;
        let history = DbHistory::new(Arc::clone(&self.searcher), self.reader.clone());
        let config = AskConfig {
            max_context_tokens: usize::try_from(key.context).ok()?,
            scrub_level: key.scrub,
            ..AskConfig::default()
        };
        AnswerEngine::new(
            Arc::new(Governed::new(provider, governor)),
            Arc::new(history),
            Arc::clone(&self.clock),
            config,
        )
        .ok()
        .map(Arc::new)
    }

    // Outside tests `self` is not needed: only the mock lives on it.
    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn provider(&self, key: &Key) -> Option<Arc<dyn LlmProvider>> {
        #[cfg(test)]
        if let Some(mock) = &self.mock {
            return Some(Arc::clone(mock));
        }
        let check = Arc::new(OllamaProcessCheck::new(Arc::new(MacPortOwnerProbe)));
        let provider = OllamaProvider::new(
            OllamaConfig {
                url: key.url.clone(),
                pinned: Some(PinnedModel { name: key.model.clone(), digest: key.digest.clone() }),
                timeouts: Timeouts::default(),
                digest_ttl: DIGEST_CHECK_TTL,
            },
            check,
        )
        .ok()?;
        Some(Arc::new(provider))
    }
}

impl ChatBackend for DaemonChat {
    fn engine(&self, settings: &Settings) -> Option<Arc<AnswerEngine>> {
        let llm = &settings.llm;
        let key = Key {
            url: llm.ollama_url.clone(),
            model: llm.model.clone()?,
            digest: llm.model_digest.clone()?,
            context: llm.max_context_tokens,
            scrub: settings.privacy.scrub_level,
        };
        let mut cached = self.cached.lock().ok()?;
        if let Some((built, engine)) = cached.as_ref() {
            if *built == key {
                return Some(Arc::clone(engine));
            }
        }
        let engine = self.build(&key)?;
        *cached = Some((key, Arc::clone(&engine)));
        Some(engine)
    }
}
