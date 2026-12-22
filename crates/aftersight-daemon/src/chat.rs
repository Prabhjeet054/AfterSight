//! The chat answer engine behind the API's chat routes (Phase 1 Prompt 21,
//! ADR 0027, ADR 0037).
//!
//! The engine is built from the chat settings when a question is asked, and
//! kept until they change: Ollama on loopback with the chosen model pinned
//! by digest, the signed-Ollama process check (macOS), the ML governor, and
//! hybrid search over the capture database (with the embedding model when
//! the indexer has loaded it). Without a governor there is no engine and the
//! ask route answers 503.
//!
//! [`DaemonChat::health`] is the health report's `llm` section: with
//! `llm.enabled` on and a model pinned it asks Ollama (loopback only) for the
//! pinned model and compares the digest. Nothing else is sent.

use std::sync::{Arc, Mutex};

use aftersight_api::ChatBackend;
use aftersight_config::Settings;
use aftersight_core::{Clock, LlmHealth, LlmReason, LlmState};
use aftersight_db::DbReader;
use aftersight_embed::HybridSearcher;
use aftersight_governor::Governor;
use aftersight_llm::{
    AnswerEngine, AskConfig, DbHistory, Governed, LlmError, LlmProvider, OllamaConfig,
    OllamaProcessCheck, OllamaProvider, PinnedModel, Timeouts, DIGEST_CHECK_TTL,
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
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // macOS-only test modules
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
        let check =
            Arc::new(OllamaProcessCheck::new(Arc::new(aftersight_llm::PlatformProbe::system())));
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

impl DaemonChat {
    /// The `llm` section: disabled, unconfigured, or whether the pinned
    /// model is served now. Contacts the provider only when enabled and
    /// pinned.
    pub(crate) async fn health(&self, settings: &Settings) -> LlmHealth {
        let llm = &settings.llm;
        let unavailable = |reason| LlmHealth {
            state: LlmState::Unavailable,
            model: llm.model.clone(),
            reason: Some(reason),
        };
        if !llm.enabled {
            return LlmHealth { state: LlmState::Disabled, model: llm.model.clone(), reason: None };
        }
        if self.governor.is_none() {
            return unavailable(LlmReason::NoGovernor);
        }
        let (Some(model), Some(digest)) = (llm.model.clone(), llm.model_digest.clone()) else {
            return LlmHealth {
                state: LlmState::Unconfigured,
                model: llm.model.clone(),
                reason: None,
            };
        };
        let key = Key {
            url: llm.ollama_url.clone(),
            model: model.clone(),
            digest: digest.clone(),
            context: llm.max_context_tokens,
            scrub: settings.privacy.scrub_level,
        };
        let Some(provider) = self.provider(&key) else {
            return unavailable(LlmReason::ProviderError);
        };
        // Nothing listening is "down", not "something else holds the port".
        #[cfg(test)]
        let probe = self.mock.is_none();
        #[cfg(not(test))]
        let probe = true;
        if probe && !listening(&llm.ollama_url).await {
            return unavailable(LlmReason::ProviderDown);
        }
        match provider.model_info(&model).await {
            Ok(info) if same_digest(&info.digest, &digest) => {
                LlmHealth { state: LlmState::Ready, model: Some(model), reason: None }
            }
            Ok(_) => unavailable(LlmReason::ModelChanged),
            Err(err) => unavailable(llm_reason(&err)),
        }
    }
}

/// Something accepts a connection on the configured loopback address. A URL
/// that is not loopback is refused by the provider, never connected to.
async fn listening(url: &str) -> bool {
    let Ok(endpoint) = aftersight_llm::Endpoint::parse(url) else {
        return true;
    };
    aftersight_llm::reachable(&endpoint, std::time::Duration::from_secs(2)).await
}

fn same_digest(left: &str, right: &str) -> bool {
    let plain =
        |digest: &str| digest.strip_prefix("sha256:").unwrap_or(digest).to_ascii_lowercase();
    plain(left) == plain(right)
}

const fn llm_reason(err: &LlmError) -> LlmReason {
    match err {
        LlmError::Connect(_) | LlmError::Timeout(_) => LlmReason::ProviderDown,
        LlmError::NotOllama(_) => LlmReason::NotOllama,
        LlmError::NoModel | LlmError::ModelMissing => LlmReason::ModelMissing,
        LlmError::ModelChanged => LlmReason::ModelChanged,
        _ => LlmReason::ProviderError,
    }
}

impl DaemonChat {
    /// A provider that can list models. Tests use the mock. The pinned model
    /// is not required: listing does not generate.
    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn listing_provider(&self, settings: &Settings) -> Option<Arc<dyn LlmProvider>> {
        #[cfg(test)]
        if let Some(mock) = &self.mock {
            return Some(Arc::clone(mock));
        }
        let check =
            Arc::new(OllamaProcessCheck::new(Arc::new(aftersight_llm::PlatformProbe::system())));
        OllamaProvider::new(
            OllamaConfig {
                url: settings.llm.ollama_url.clone(),
                pinned: None,
                timeouts: Timeouts::default(),
                digest_ttl: DIGEST_CHECK_TTL,
            },
            check,
        )
        .ok()
        .map(|provider| Arc::new(provider) as Arc<dyn LlmProvider>)
    }
}

impl aftersight_api::LlmCatalog for DaemonChat {
    fn list(
        &self,
        settings: &Settings,
    ) -> aftersight_api::CatalogFuture<'_, Result<Vec<aftersight_api::LlmCard>, ()>> {
        let provider = self.listing_provider(settings);
        Box::pin(async move {
            let provider = provider.ok_or(())?;
            let models = provider.list_models().await.map_err(|_| ())?;
            Ok(models
                .into_iter()
                .map(|model| aftersight_api::LlmCard {
                    name: model.name,
                    digest: model.digest,
                    size: model.size,
                    family: model.family,
                    parameter_size: model.parameter_size,
                    quantization: model.quantization,
                })
                .collect())
        })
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
