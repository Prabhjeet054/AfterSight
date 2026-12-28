//! Cloud chat providers (P2-13, ADR 0047): the `/v1/cloud/providers` store
//! and the answer engine for chat sessions whose provider is `cloud:<id>`.
//! Compiled only with the `cloud-providers` feature: the local-only build
//! has none of it, and its API answers those routes 503.
//!
//! - A provider's row lives in `cloud_providers`; its API key lives in
//!   `secrets.db` under the row's `secret_ref` (`cloud.llm.<ms>.<n>`), never
//!   in settings, the environment, argv or a log.
//! - A key is stored only after the provider accepted it: the check is the
//!   model list, a `GET` with no user content, ledgered as `cloud_llm` with
//!   approval `system`.
//! - The chosen model must be one the provider lists. Nothing here picks a
//!   model: the suggestion comes from `data/cloud-providers.toml`.
//! - Each provider's endpoint is registered with the broker at start and
//!   when it is added; a private gateway is marked there and in the ledger.
//! - Speech-to-text providers (`stt_openai`, `stt_deepgram`, P2-14) live in
//!   the same table and the same secrets store (`cloud.stt.<ms>.<n>`). Their
//!   key check is their own model list, ledgered `cloud_stt` / `system`;
//!   their endpoint is registered for `cloud_stt` only. They never answer
//!   chat: a meeting uses one only once opted in (`crate::cloud_stt`).
//! - The engine is built per question, so settings, key and model changes
//!   apply to the next one. It reads history only through `DbHistory`; the
//!   provider sees the approved payload and nothing else.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use aftersight_api::{
    CatalogFuture, CloudKeyStored, CloudModelList, CloudProviderCreate, CloudProviderError,
    CloudProviderKindInfo, CloudProviderList, CloudProviderView, CloudProviders,
};
use aftersight_audio::cloud::{list_stt_models, SttKey, SttProviderKind};
use aftersight_config::{CloudCatalog, CloudLlmProvider, PriceTable, Settings};
use aftersight_core::Clock;
use aftersight_db::{CloudProviderRow, CloudProviderWrite, DbReader, DbWriter};
use aftersight_egress::{CloudKind, EgressBroker, Url};
use aftersight_embed::HybridSearcher;
use aftersight_llm::cloud::{
    list_models, provider_for, CloudKey, CloudLlm, CloudTransport, CompatAuth, ProviderKind,
    ANTHROPIC_API_BASE, OPENAI_API_BASE,
};
use aftersight_llm::{AnswerEngine, AskConfig, CloudChat, DbHistory};
use aftersight_scrub::outbound::{OutboundPolicy, PseudonymKey};
use aftersight_secrets::SecretStore;
use secrecy::{ExposeSecret, SecretString};
use zeroize::Zeroizing;

/// The model name a provider is built with before one is chosen: the key
/// check and the model list do not use it.
const NO_MODEL_YET: &str = "none";

/// What the store is built from.
pub(crate) struct ProviderDeps {
    pub(crate) reader: DbReader,
    pub(crate) writer: DbWriter,
    pub(crate) broker: Arc<EgressBroker>,
    pub(crate) secrets: Arc<SecretStore>,
    pub(crate) searcher: Arc<HybridSearcher>,
    pub(crate) clock: Arc<dyn Clock>,
    /// `KeyClass::Pseudonym`; each request derives its own key from it.
    pub(crate) pseudonym_key: aftersight_crypto::DerivedKey,
    /// Where the user's `prices.toml` may override the bundled prices.
    pub(crate) config_dir: PathBuf,
}

/// `/v1/cloud/providers` and cloud chat engines.
pub(crate) struct DaemonProviders {
    deps: ProviderDeps,
    catalog: CloudCatalog,
}

/// Makes each new provider's secret name unique within a millisecond.
static NEXT_SECRET: AtomicU64 = AtomicU64::new(0);

/// A new provider's key name in `secrets.db`: `cloud.llm.<ms>.<n>`, or
/// `cloud.stt.<ms>.<n>` for speech to text.
fn new_secret_name(stt: bool, now_ms: i64) -> String {
    let class = if stt { "stt" } else { "llm" };
    format!("cloud.{class}.{now_ms}.{}", NEXT_SECRET.fetch_add(1, Ordering::Relaxed))
}

/// A speech-to-text provider row's kind.
fn stt_kind(row: &CloudProviderRow) -> Option<SttProviderKind> {
    SttProviderKind::parse(&row.provider.kind)
}

fn stt_error(error: aftersight_audio::cloud::CloudSttError) -> CloudProviderError {
    CloudProviderError::Provider(error.cloud_code())
}

fn kind_of(row: &CloudProviderRow) -> Result<ProviderKind, CloudProviderError> {
    ProviderKind::parse(&row.provider.kind).ok_or(CloudProviderError::Unavailable)
}

/// The settings value that turns a provider kind on for chat.
fn setting_for(kind: ProviderKind) -> CloudLlmProvider {
    match kind {
        ProviderKind::Anthropic => CloudLlmProvider::Anthropic,
        ProviderKind::OpenAi => CloudLlmProvider::Openai,
        ProviderKind::OpenAiCompat => CloudLlmProvider::OpenaiCompat,
    }
}

/// A user-supplied base URL: `https`, a DNS name (not an IP address), no
/// user name, password, query or fragment. Returned without a trailing `/`.
fn compat_base(raw: &str) -> Result<String, CloudProviderError> {
    let url = Url::parse(raw.trim())
        .map_err(|_| CloudProviderError::Invalid("the base URL is not a URL"))?;
    if url.scheme() != "https" {
        return Err(CloudProviderError::Invalid("the base URL must be https"));
    }
    if url.domain().is_none() {
        return Err(CloudProviderError::Invalid(
            "the base URL must name a host, not an IP address",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CloudProviderError::Invalid("the base URL must not carry credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(CloudProviderError::Invalid("the base URL must not have a query or fragment"));
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn provider_error(error: aftersight_llm::cloud::CloudError) -> CloudProviderError {
    CloudProviderError::Provider(error.code())
}

impl DaemonProviders {
    pub(crate) fn new(deps: ProviderDeps) -> Self {
        Self { deps, catalog: CloudCatalog::bundled() }
    }

    /// Registers every stored provider's endpoint with the broker. A row
    /// the broker refuses stays unusable; the reason is a code, not the URL.
    pub(crate) async fn load(&self) {
        let Ok(rows) = self.deps.reader.cloud_providers().await else {
            tracing::warn!("cloud providers could not be read; none registered");
            return;
        };
        for row in rows {
            if let Err(err) = self.register(&row) {
                tracing::warn!(code = err.code(), "a cloud provider could not be registered");
            }
        }
    }

    fn register(&self, row: &CloudProviderRow) -> Result<(), aftersight_egress::EgressError> {
        let url = Url::parse(&row.provider.base_url)
            .map_err(|_| aftersight_egress::EgressError::Config("bad_url"))?;
        let kind = if stt_kind(row).is_some() { CloudKind::Stt } else { CloudKind::Llm };
        self.deps.broker.set_cloud_gateway(kind, row.id, &url, row.provider.private_gateway)
    }

    async fn row(&self, id: i64) -> Result<CloudProviderRow, CloudProviderError> {
        self.deps
            .reader
            .cloud_providers()
            .await
            .map_err(|_| CloudProviderError::Unavailable)?
            .into_iter()
            .find(|row| row.id == id)
            .ok_or(CloudProviderError::Missing)
    }

    fn key(&self, row: &CloudProviderRow) -> Result<Option<CloudKey>, CloudProviderError> {
        let stored = self
            .deps
            .secrets
            .get(&row.provider.secret_ref)
            .map_err(|_| CloudProviderError::Unavailable)?;
        Ok(stored.and_then(|secret| CloudKey::new(secret.expose_secret())))
    }

    fn has_key(&self, row: &CloudProviderRow) -> bool {
        if stt_kind(row).is_some() {
            return matches!(self.stt_key(row), Ok(Some(_)));
        }
        matches!(self.key(row), Ok(Some(_)))
    }

    fn view(&self, row: &CloudProviderRow) -> CloudProviderView {
        CloudProviderView {
            id: row.id,
            kind: row.provider.kind.clone(),
            base_url: row.provider.base_url.clone(),
            model: row.provider.model.clone(),
            has_key: self.has_key(row),
            enabled: row.provider.enabled,
            private_gateway: row.provider.private_gateway,
            auth_header: row.provider.auth_header.clone(),
            created_at: row.provider.created_at,
        }
    }

    /// The provider for `row` with `key`, built with its model or, before
    /// one is chosen, a placeholder the model list does not use.
    fn build(
        row: &CloudProviderRow,
        key: CloudKey,
    ) -> Result<Arc<dyn CloudLlm>, CloudProviderError> {
        let auth = CompatAuth::parse(&row.provider.auth_header).unwrap_or(CompatAuth::Bearer);
        provider_for(
            kind_of(row)?,
            row.id,
            &row.provider.base_url,
            row.provider.model.as_deref().unwrap_or(NO_MODEL_YET),
            key,
            auth,
        )
        .map_err(|_| CloudProviderError::NotConfigured)
    }

    fn transport(&self) -> Arc<dyn CloudTransport> {
        Arc::clone(&self.deps.broker) as Arc<dyn CloudTransport>
    }

    /// A speech-to-text provider's key, from the secrets store.
    fn stt_key(&self, row: &CloudProviderRow) -> Result<Option<SttKey>, CloudProviderError> {
        let stored = self
            .deps
            .secrets
            .get(&row.provider.secret_ref)
            .map_err(|_| CloudProviderError::Unavailable)?;
        Ok(stored.and_then(|secret| SttKey::new(secret.expose_secret())))
    }

    /// A speech-to-text provider's model list with `key`.
    async fn stt_models(
        &self,
        row: &CloudProviderRow,
        kind: SttProviderKind,
        key: &SttKey,
    ) -> Result<Vec<String>, CloudProviderError> {
        list_stt_models(&self.deps.broker, kind, row.id, &row.provider.base_url, key)
            .await
            .map_err(stt_error)
    }

    /// The provider's model list with the stored key.
    async fn listed(&self, row: &CloudProviderRow) -> Result<Vec<String>, CloudProviderError> {
        if let Some(kind) = stt_kind(row) {
            let key = self.stt_key(row)?.ok_or(CloudProviderError::NotConfigured)?;
            return self.stt_models(row, kind, &key).await;
        }
        let key = self.key(row)?.ok_or(CloudProviderError::NotConfigured)?;
        let provider = Self::build(row, key)?;
        list_models(&*provider, &*self.transport()).await.map_err(provider_error)
    }

    fn prices(&self) -> Result<PriceTable, CloudProviderError> {
        PriceTable::load(&self.deps.config_dir)
            .map_err(|_| CloudProviderError::Invalid("prices.toml could not be read"))
    }

    /// Adds a speech-to-text provider: its public base, no gateway, no
    /// custom auth header.
    async fn create_stt(
        &self,
        kind: SttProviderKind,
        request: &CloudProviderCreate,
    ) -> Result<CloudProviderView, CloudProviderError> {
        if request.base_url.is_some() || request.private_gateway || request.auth_header.is_some() {
            return Err(CloudProviderError::Invalid(
                "only openai_compat takes a base URL, gateway mark or auth header",
            ));
        }
        let base_url = kind.api_base().to_owned();
        let url = Url::parse(&base_url)
            .map_err(|_| CloudProviderError::Invalid("the base URL is not a URL"))?;
        let now = self.deps.clock.now_ms();
        let id = self
            .deps
            .writer
            .insert_cloud_provider(CloudProviderWrite {
                kind: kind.label().to_owned(),
                base_url,
                model: None,
                secret_ref: new_secret_name(true, now),
                enabled: false,
                created_at: now,
                private_gateway: false,
                auth_header: CompatAuth::Bearer.label().to_owned(),
            })
            .await
            .map_err(|_| CloudProviderError::Unavailable)?;
        if self.deps.broker.set_cloud_gateway(CloudKind::Stt, id, &url, false).is_err() {
            let _ = self.deps.writer.delete_cloud_provider(id).await;
            return Err(CloudProviderError::Invalid("the egress broker refused that endpoint"));
        }
        let row = self.row(id).await?;
        Ok(self.view(&row))
    }

    /// Names the user gave speakers: replaced with pseudonyms wherever
    /// they appear in an outbound payload.
    async fn known_people(&self) -> Vec<String> {
        let Ok(speakers) = self.deps.reader.speakers().await else {
            return Vec::new();
        };
        let mut names: Vec<String> = speakers
            .into_iter()
            .filter_map(|speaker| speaker.label)
            .map(|label| label.trim().to_owned())
            .filter(|label| !label.is_empty())
            .collect();
        names.sort();
        names.dedup();
        names
    }
}

impl CloudProviders for DaemonProviders {
    fn list(&self) -> CatalogFuture<'_, Result<CloudProviderList, CloudProviderError>> {
        Box::pin(async move {
            let rows = self
                .deps
                .reader
                .cloud_providers()
                .await
                .map_err(|_| CloudProviderError::Unavailable)?;
            Ok(CloudProviderList {
                providers: rows.iter().map(|row| self.view(row)).collect(),
                kinds: self
                    .catalog
                    .providers()
                    .iter()
                    .map(|info| CloudProviderKindInfo {
                        kind: info.kind.clone(),
                        name: info.name.clone(),
                        suggested_model: info.suggested_model.clone(),
                        policy_urls: info.policy_urls.clone(),
                    })
                    .collect(),
            })
        })
    }

    fn create(
        &self,
        request: CloudProviderCreate,
    ) -> CatalogFuture<'_, Result<CloudProviderView, CloudProviderError>> {
        Box::pin(async move {
            if let Some(stt) = SttProviderKind::parse(&request.kind) {
                return self.create_stt(stt, &request).await;
            }
            let kind = ProviderKind::parse(&request.kind)
                .ok_or(CloudProviderError::Invalid("unknown provider kind"))?;
            let (base_url, private_gateway, auth_header) = match kind {
                ProviderKind::Anthropic | ProviderKind::OpenAi => {
                    if request.base_url.is_some()
                        || request.private_gateway
                        || request.auth_header.is_some()
                    {
                        return Err(CloudProviderError::Invalid(
                            "only openai_compat takes a base URL, gateway mark or auth header",
                        ));
                    }
                    let base = if kind == ProviderKind::Anthropic {
                        ANTHROPIC_API_BASE
                    } else {
                        OPENAI_API_BASE
                    };
                    (base.to_owned(), false, CompatAuth::Bearer.label().to_owned())
                }
                ProviderKind::OpenAiCompat => {
                    let raw = request
                        .base_url
                        .as_deref()
                        .ok_or(CloudProviderError::Invalid("openai_compat needs a base URL"))?;
                    let auth = match request.auth_header.as_deref() {
                        None => CompatAuth::Bearer,
                        Some(label) => CompatAuth::parse(label).ok_or(
                            CloudProviderError::Invalid("auth_header is bearer or api_key"),
                        )?,
                    };
                    (compat_base(raw)?, request.private_gateway, auth.label().to_owned())
                }
            };
            // The broker must accept the endpoint before a row exists.
            let url = Url::parse(&base_url)
                .map_err(|_| CloudProviderError::Invalid("the base URL is not a URL"))?;
            let now = self.deps.clock.now_ms();
            let id = self
                .deps
                .writer
                .insert_cloud_provider(CloudProviderWrite {
                    kind: kind.label().to_owned(),
                    base_url,
                    model: None,
                    // Names the key's entry; the key is stored by set_key.
                    secret_ref: new_secret_name(false, now),
                    enabled: false,
                    created_at: now,
                    private_gateway,
                    auth_header,
                })
                .await
                .map_err(|_| CloudProviderError::Unavailable)?;
            if self
                .deps
                .broker
                .set_cloud_gateway(CloudKind::Llm, id, &url, private_gateway)
                .is_err()
            {
                let _ = self.deps.writer.delete_cloud_provider(id).await;
                return Err(CloudProviderError::Invalid("the egress broker refused that endpoint"));
            }
            let row = self.row(id).await?;
            Ok(self.view(&row))
        })
    }

    fn delete(&self, id: i64) -> CatalogFuture<'_, Result<bool, CloudProviderError>> {
        Box::pin(async move {
            let row = match self.row(id).await {
                Ok(row) => row,
                Err(CloudProviderError::Missing) => return Ok(false),
                Err(err) => return Err(err),
            };
            self.deps
                .secrets
                .delete(&row.provider.secret_ref)
                .map_err(|_| CloudProviderError::Unavailable)?;
            self.deps.broker.remove_cloud_provider(id);
            // Grants go with the row (`ON DELETE CASCADE`).
            self.deps
                .writer
                .delete_cloud_provider(id)
                .await
                .map_err(|_| CloudProviderError::Unavailable)
        })
    }

    fn set_key(
        &self,
        id: i64,
        key: Zeroizing<String>,
    ) -> CatalogFuture<'_, Result<CloudKeyStored, CloudProviderError>> {
        Box::pin(async move {
            let row = self.row(id).await?;
            let models = if let Some(kind) = stt_kind(&row) {
                let checked = SttKey::new(&key).ok_or(CloudProviderError::Invalid(
                    "the key is not 8 to 512 printable characters",
                ))?;
                self.stt_models(&row, kind, &checked).await?
            } else {
                let checked = CloudKey::new(&key).ok_or(CloudProviderError::Invalid(
                    "the key is not 8 to 512 printable characters",
                ))?;
                let provider = Self::build(&row, checked)?;
                list_models(&*provider, &*self.transport()).await.map_err(provider_error)?
            };
            let trimmed = SecretString::from(key.trim().to_owned());
            self.deps
                .secrets
                .put(&row.provider.secret_ref, trimmed)
                .map_err(|_| CloudProviderError::Unavailable)?;
            if row.provider.model.is_some() && !row.provider.enabled {
                self.deps
                    .writer
                    .set_cloud_provider_enabled(id, true)
                    .await
                    .map_err(|_| CloudProviderError::Unavailable)?;
            }
            let row = self.row(id).await?;
            Ok(CloudKeyStored {
                provider: self.view(&row),
                models: u64::try_from(models.len()).unwrap_or(u64::MAX),
            })
        })
    }

    fn models(&self, id: i64) -> CatalogFuture<'_, Result<CloudModelList, CloudProviderError>> {
        Box::pin(async move {
            let row = self.row(id).await?;
            let models = self.listed(&row).await?;
            let table = self.prices()?;
            let stt = stt_kind(&row).is_some();
            let priced = models
                .iter()
                .filter(|model| {
                    if stt {
                        table.stt_price(&row.provider.kind, model).is_some()
                    } else {
                        table.price(&row.provider.kind, model).is_some()
                    }
                })
                .cloned()
                .collect();
            let suggested = self
                .catalog
                .get(&row.provider.kind)
                .and_then(|info| info.suggested_model.clone())
                .filter(|model| models.contains(model));
            Ok(CloudModelList { models, suggested, priced })
        })
    }

    fn set_model(
        &self,
        id: i64,
        model: String,
    ) -> CatalogFuture<'_, Result<CloudProviderView, CloudProviderError>> {
        Box::pin(async move {
            if !aftersight_db::valid_model(&model) {
                return Err(CloudProviderError::Invalid("the model id is not valid"));
            }
            let row = self.row(id).await?;
            if !self.listed(&row).await?.contains(&model) {
                return Err(CloudProviderError::Invalid("the provider does not list that model"));
            }
            self.deps
                .writer
                .set_cloud_provider_model(id, Some(model))
                .await
                .map_err(|_| CloudProviderError::Unavailable)?;
            if !row.provider.enabled && self.has_key(&row) {
                self.deps
                    .writer
                    .set_cloud_provider_enabled(id, true)
                    .await
                    .map_err(|_| CloudProviderError::Unavailable)?;
            }
            let row = self.row(id).await?;
            Ok(self.view(&row))
        })
    }

    fn engine(
        &self,
        settings: Settings,
        id: i64,
    ) -> CatalogFuture<'_, Result<(Arc<AnswerEngine>, String), CloudProviderError>> {
        Box::pin(async move {
            let row = self.row(id).await?;
            if stt_kind(&row).is_some() {
                // Speech to text never answers chat.
                return Err(CloudProviderError::NotConfigured);
            }
            let kind = kind_of(&row)?;
            if settings.cloud.llm_provider != setting_for(kind) || !row.provider.enabled {
                return Err(CloudProviderError::NotConfigured);
            }
            let model = row.provider.model.clone().ok_or(CloudProviderError::NotConfigured)?;
            let key = self.key(&row)?.ok_or(CloudProviderError::NotConfigured)?;
            let provider = Self::build(&row, key)?;
            // The caller's read_audio is applied per question by the engine.
            let policy = OutboundPolicy::from_settings(&settings.cloud, false);
            let pseudonyms = PseudonymKey::new(self.deps.pseudonym_key.with_key(|bytes| *bytes));
            let chat =
                CloudChat::new(provider, self.transport(), policy, pseudonyms, self.prices()?)
                    .known_names(self.known_people().await, Vec::new());
            let history = DbHistory::new(Arc::clone(&self.deps.searcher), self.deps.reader.clone());
            let config =
                AskConfig { scrub_level: settings.privacy.scrub_level, ..AskConfig::default() };
            let engine = AnswerEngine::cloud(
                Arc::new(chat),
                Arc::new(history),
                Arc::clone(&self.deps.clock),
                config,
            )
            .map_err(|_| CloudProviderError::Unavailable)?;
            Ok((Arc::new(engine), model))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compat_base_urls_are_https_dns_names_without_extras() {
        assert_eq!(
            compat_base("https://gateway.example/openai/v1/").as_deref().ok(),
            Some("https://gateway.example/openai/v1")
        );
        for bad in [
            "http://gateway.example/v1",
            "https://10.0.0.5/v1",
            "https://[::1]/v1",
            "https://user:pass@gateway.example/v1",
            "https://gateway.example/v1?api-version=1",
            "https://gateway.example/v1#x",
            "not a url",
        ] {
            assert!(compat_base(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn each_kind_maps_to_its_setting_and_secret_names_are_unique() {
        assert_eq!(setting_for(ProviderKind::Anthropic), CloudLlmProvider::Anthropic);
        assert_eq!(setting_for(ProviderKind::OpenAi), CloudLlmProvider::Openai);
        assert_eq!(setting_for(ProviderKind::OpenAiCompat), CloudLlmProvider::OpenaiCompat);
        let (a, b) = (new_secret_name(false, i64::MAX), new_secret_name(false, i64::MAX));
        assert_ne!(a, b);
        assert!(aftersight_secrets::validate_name(&a).is_ok(), "{a}");
        let stt = new_secret_name(true, i64::MAX);
        assert!(stt.starts_with("cloud.stt.") && stt != a && stt != b);
        assert!(aftersight_secrets::validate_name(&stt).is_ok(), "{stt}");
    }

    const BASE: &str = "https://api.provider.test/v1";
    // Not shaped like any provider's real keys.
    const KEY: &str = "test-key-0000000000";

    fn open(
        dir: &std::path::Path,
        master: &aftersight_crypto::MasterKey,
    ) -> aftersight_db::CaptureDb {
        use aftersight_crypto::{derive_key, KeyClass};
        let key = |class| derive_key(master, class, b"").expect("key class");
        aftersight_db::CaptureDb::open(
            dir,
            &key(KeyClass::Db),
            aftersight_db::WriterSecrets {
                media_root: key(KeyClass::MediaRoot),
                audio_root: key(KeyClass::AudioRoot),
                audit_key: key(KeyClass::Audit),
            },
            Arc::new(aftersight_db::NopMediaCleanup),
            "0.3.0-cloud-chat",
            &aftersight_core::SystemClock,
            Arc::new(aftersight_core::Metrics::new()),
            1,
        )
        .expect("open")
    }

    async fn seed_frame(db: &aftersight_db::CaptureDb) -> i64 {
        use aftersight_core::Clock as _;
        let writer = db.writer();
        let now = aftersight_core::SystemClock.now_ms();
        let app = writer.upsert_app("com.example.notes", "Notes").await.expect("app");
        let ts = now - 60_000;
        let segment = writer.segment_for(ts).await.expect("segment");
        let id = writer
            .try_insert_frame(aftersight_db::FrameWrite {
                id: None,
                ts,
                segment_id: segment,
                monitor_id: 1,
                app_id: app,
                window_title: Some("Plans".to_owned()),
                url: None,
                media_path: None,
                phash: None,
                text_source: aftersight_db::TextSource::Ax,
                redaction_count: 0,
                text: "orbit plan launch moved to friday".to_owned(),
            })
            .expect("queue")
            .await
            .expect("reply");
        id.expect("frame").as_raw()
    }

    /// P2-13 end to end against the real database, secret store and broker
    /// (with a local HTTPS host as the gateway): a user-supplied endpoint is
    /// added, the key is checked with the model list and stored only in
    /// `secrets.db`, the model must be one the provider lists, the engine
    /// answers through the approved payload with citations mapped back, the
    /// ledger has the checks as `system` and the answer as the grant, and
    /// deleting the provider takes its key with it.
    // One scenario end to end; splitting it would rebuild the rig per step.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn a_compat_provider_is_checked_chosen_answered_ledgered_and_deleted() {
        use aftersight_api::{CloudApprovals as _, GrantCreateRequest, SettingsHandle};
        use aftersight_config::{CloudApproval, CloudLlmProvider};
        use aftersight_crypto::{derive_key, KeyClass, MasterKey};
        use aftersight_egress::EgressConfig;
        use aftersight_llm::{AnswerEvent, AskRequest, AskScopes, CancellationToken};
        use aftersight_models_testkit::{FileRoute, Route, TestHost};

        use crate::egress::{DbAudit, DbLedger};

        let dir = tempfile::tempdir().expect("dir");
        let master = MasterKey::generate().expect("rng");
        std::fs::create_dir_all(dir.path().join("db")).expect("db dir");
        let db = open(&dir.path().join("db"), &master);
        let frame = seed_frame(&db).await;
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::write(
            config_dir.join("prices.toml"),
            "schema_version = 1\n[[price]]\nprovider = \"openai_compat\"\nmodel = \"model-a\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 2.0\n",
        )
        .expect("prices");
        let secrets = Arc::new(
            SecretStore::open(
                &dir.path().join("secrets.db"),
                &master,
                Arc::new(aftersight_core::SystemClock),
            )
            .expect("secrets"),
        );

        let host = TestHost::start().await;
        host.route(
            &format!("{BASE}/models"),
            Route::File(FileRoute::new(
                br#"{"object":"list","data":[{"id":"model-a"},{"id":"model-b"}]}"#.to_vec(),
            )),
        );
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"The launch moved to Friday \"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"[F1].\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        host.route(
            &format!("{BASE}/chat/completions"),
            Route::File(FileRoute::new(stream.as_bytes().to_vec())),
        );
        let broker = host.broker_with(
            EgressConfig { offline: false, ..EgressConfig::default() },
            Arc::new(DbLedger(db.writer().clone())),
            Arc::new(DbAudit {
                writer: db.writer().clone(),
                clock: Arc::new(aftersight_core::SystemClock),
            }),
        );
        let mut settings = Settings::default();
        settings.cloud.monthly_budget_usd = 5;
        settings.cloud.approval = CloudApproval::Grant;
        let (events, _live) = tokio::sync::broadcast::channel(16);
        let _tasks = crate::cloud::attach(
            &broker,
            db.writer(),
            db.reader(),
            SettingsHandle::memory(settings.clone()),
            events,
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let searcher = Arc::new(HybridSearcher::new(
            db.reader().clone(),
            None,
            aftersight_embed::SearchConfig::default(),
        ));
        let providers = DaemonProviders::new(ProviderDeps {
            reader: db.reader().clone(),
            writer: db.writer().clone(),
            broker: Arc::clone(&broker),
            secrets: Arc::clone(&secrets),
            searcher,
            clock: Arc::new(aftersight_core::SystemClock),
            pseudonym_key: derive_key(&master, KeyClass::Pseudonym, b"").expect("key class"),
            config_dir,
        });

        // Only openai_compat takes a URL; it must be https and a DNS name.
        let create = |kind: &str, base_url: Option<&str>| CloudProviderCreate {
            kind: kind.to_owned(),
            base_url: base_url.map(str::to_owned),
            private_gateway: false,
            auth_header: None,
        };
        assert!(providers.create(create("anthropic", Some(BASE))).await.is_err());
        assert!(providers
            .create(create("openai_compat", Some("http://api.provider.test/v1")))
            .await
            .is_err());
        let view = providers.create(create("openai_compat", Some(BASE))).await.expect("create");
        let id = view.id;
        assert!(!view.has_key && !view.enabled);
        assert_eq!(view.base_url, BASE);

        // A malformed key never leaves; a good one is checked, then stored.
        assert!(matches!(
            providers.set_key(id, Zeroizing::new("short".to_owned())).await,
            Err(CloudProviderError::Invalid(_))
        ));
        assert!(host.seen().is_empty(), "nothing was sent for a malformed key");
        let stored = providers.set_key(id, Zeroizing::new(KEY.to_owned())).await.expect("key");
        assert_eq!(stored.models, 2);
        assert!(stored.provider.has_key && !stored.provider.enabled, "no model chosen yet");
        let secret_ref = &db.reader().cloud_providers().await.expect("rows")[0].provider.secret_ref;
        assert_eq!(
            secrets
                .get(secret_ref)
                .expect("get")
                .map(|key| key.expose_secret().to_owned())
                .as_deref(),
            Some(KEY)
        );

        let models = providers.models(id).await.expect("models");
        assert_eq!(models.models, vec!["model-a", "model-b"]);
        assert_eq!(models.priced, vec!["model-a"]);
        assert_eq!(models.suggested, None, "no default model for a gateway");
        assert!(matches!(
            providers.set_model(id, "model-z".to_owned()).await,
            Err(CloudProviderError::Invalid(_))
        ));
        let chosen = providers.set_model(id, "model-a".to_owned()).await.expect("model");
        assert!(chosen.enabled);

        // Chat must name this kind in cloud.llm_provider.
        assert!(matches!(
            providers.engine(settings.clone(), id).await,
            Err(CloudProviderError::NotConfigured)
        ));
        settings.cloud.llm_provider = CloudLlmProvider::OpenaiCompat;
        let (engine, model) = providers.engine(settings.clone(), id).await.expect("engine");
        assert_eq!(model, "model-a");
        assert!(engine.is_cloud());

        let cloud = crate::cloud::BrokerCloud {
            broker: Arc::clone(&broker),
            writer: db.writer().clone(),
            reader: db.reader().clone(),
            clock: Arc::new(aftersight_core::SystemClock),
        };
        let grant = cloud
            .create_grant(GrantCreateRequest {
                purpose: "cloud_llm".to_owned(),
                provider_id: Some(id),
                data_classes: 15,
                max_requests: 1,
                max_bytes: 1 << 20,
                expires_in_ms: 86_400_000,
            })
            .await
            .expect("grant");
        let events = engine
            .ask(
                AskRequest {
                    question: "when does the orbit launch ship".to_owned(),
                    scopes: AskScopes {
                        read_screen: true,
                        read_audio: false,
                        excluded_bundle_ids: vec![],
                    },
                    utc_offset_minutes: 0,
                },
                CancellationToken::new(),
            )
            .collect()
            .await;
        let Some(AnswerEvent::Done(answer)) = events.last() else {
            panic!("no answer: {events:?}");
        };
        assert!(answer.text.contains("Friday"), "{}", answer.text);
        assert_eq!(
            answer.citations.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![aftersight_llm::SourceRef::Frame(frame)]
        );
        let usage = answer.cloud.as_ref().expect("cloud usage");
        assert_eq!((usage.provider_id, usage.model.as_str(), usage.items_sent), (id, "model-a", 1));

        // The ledger: four checks with no body as `system` (the key, the
        // list, and both model choices, the refused one included), then the answer
        // under the grant; the gateway is public, so not marked private.
        // The answer's row is written when its body is finished, which can
        // land just after the answer event under load.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let rows = loop {
            let rows =
                db.reader().egress_ledger(i64::MIN, i64::MAX, None, 100).await.expect("ledger");
            if rows.len() >= 5 || std::time::Instant::now() > deadline {
                break rows;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        let summary: Vec<(String, Option<String>, u64, bool)> = rows
            .iter()
            .map(|row| {
                (
                    row.row.purpose.clone(),
                    row.row.approval.clone(),
                    row.row.bytes_out,
                    row.row.private_gateway,
                )
            })
            .collect();
        let system = ("cloud_llm".to_owned(), Some("system".to_owned()), 0, false);
        assert_eq!(
            &summary[..4],
            &[system.clone(), system.clone(), system.clone(), system][..],
            "{summary:?}"
        );
        assert_eq!(summary[4].1, Some(format!("grant:{}", grant.id)));
        assert!(summary[4].2 > 0);
        assert_eq!(rows.len(), 5);
        assert!(!format!("{rows:?}").contains(KEY), "the key is never in the ledger");
        let paths: Vec<String> = host.seen().iter().map(|seen| seen.path.clone()).collect();
        assert_eq!(
            paths,
            ["/v1/models", "/v1/models", "/v1/models", "/v1/models", "/v1/chat/completions"]
        );
        let secrets_file = std::fs::read(dir.path().join("secrets.db")).expect("secrets file");
        assert!(
            !secrets_file.windows(KEY.len()).any(|window| window == KEY.as_bytes()),
            "sealed at rest"
        );

        // Deleting the provider removes its key and its grants.
        assert!(providers.delete(id).await.expect("delete"));
        assert_eq!(secrets.get(secret_ref).expect("get").map(|_| ()), None);
        assert_eq!(cloud.grants().await.expect("grants").len(), 0);
        assert!(!providers.delete(id).await.expect("again"));
    }
}
