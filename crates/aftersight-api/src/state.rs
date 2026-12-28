//! Shared server state. The token key stays in memory.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use aftersight_config::Settings;
use aftersight_core::{Clock, HealthReport};
use aftersight_crypto::DerivedKey;
use aftersight_db::{DbReader, DbWriter};
use governor::clock::DefaultClock;
use governor::state::keyed::DefaultKeyedStateStore;
use governor::RateLimiter;
use tokio::sync::{broadcast, watch, Semaphore};

use crate::control::{CaptureControl, PauseGate};
use crate::events::LiveEvent;
use crate::session::SessionBearers;
use crate::settings_handle::SettingsHandle;
use crate::token::TokenKey;

/// Per-token rate limiter. The key is the token id, or `0` when there is no token.
pub type Limiter = RateLimiter<i64, DefaultKeyedStateStore<i64>, DefaultClock>;

/// Dependencies the daemon passes in. The audit key stays on the database writer.
pub struct ApiDeps {
    /// Read-only pool.
    pub reader: DbReader,
    /// Single writer.
    pub writer: DbWriter,
    /// `KeyClass::TokenHmac`.
    pub token_hmac_key: DerivedKey,
    /// Clock for token timestamps and audit rows.
    pub clock: Arc<dyn Clock>,
    /// Latest supervisor report. `GET /v1/health` returns a clone.
    pub health: watch::Receiver<HealthReport>,
    /// User pause. `None` makes pause and resume fail closed.
    pub control: Option<Arc<dyn CaptureControl>>,
    /// Pipeline and state events. Payloads have no captured text.
    pub events: broadcast::Sender<LiveEvent>,
    /// Settings read and patched by the admin routes.
    pub settings: SettingsHandle,
    /// Root of encrypted frame files.
    pub media_dir: PathBuf,
    /// CLI session bearers, from `secrets.db`. Empty makes `POST /v1/session` fail closed.
    pub sessions: SessionBearers,
    /// Permission prompts and the test capture. `None` makes those routes 503.
    pub onboarding: Option<Arc<dyn crate::onboarding::Onboarding>>,
    /// "Delete all data". `None` answers 503.
    pub eraser: Option<Arc<dyn crate::data::DataEraser>>,
    /// Audio consent, permissions, mute, and the meeting banner (Prompt 12).
    pub audio: crate::audio_routes::AudioControls,
    /// Wakes the semantic indexer after a rebuild. `None` when it does not run.
    pub index_wake: Option<Arc<tokio::sync::Notify>>,
    /// Builds the chat answer engine. `None` makes asking answer 503.
    pub chat: Option<Arc<dyn crate::chat_routes::ChatBackend>>,
    /// Signed model manifest and installs. `None` makes the model routes 503.
    pub models: Option<Arc<dyn crate::model_routes::ModelCatalog>>,
    /// Installed Ollama models. `None` makes the LLM routes 503.
    pub llm: Option<Arc<dyn crate::model_routes::LlmCatalog>>,
    /// Update files through the egress broker. `None` makes the update routes 503.
    pub updates: Option<Arc<dyn crate::update_routes::UpdateSource>>,
    /// Offline mode and the kill switch. `None` makes the egress control routes 503.
    pub egress: Option<Arc<dyn crate::egress_routes::EgressControl>>,
    /// Cloud previews, grants and budget. `None` makes those routes 503.
    pub cloud: Option<Arc<dyn crate::cloud_routes::CloudApprovals>>,
    /// Cloud chat providers (P2-13). `None` (a local-only build) makes those
    /// routes 503 and refuses cloud chat sessions.
    pub cloud_providers: Option<Arc<dyn crate::cloud_provider_routes::CloudProviders>>,
    /// Cloud speech to text for the meeting in progress (P2-14). `None` (a
    /// local-only build) makes its route 503 and hides it from the banner.
    pub meeting_cloud_stt: Option<crate::meeting_cloud_routes::MeetingCloudSttHandle>,
    /// Where the master key is kept (keychain, TPM, DPAPI...). Named by the
    /// doctor's key check. `None` when unknown.
    pub keystore: Option<aftersight_platform::KeyStoreKind>,
}

impl ApiDeps {
    /// Fills pause, events, settings, and media with inert values.
    #[must_use]
    pub fn local(
        reader: DbReader,
        writer: DbWriter,
        token_hmac_key: DerivedKey,
        clock: Arc<dyn Clock>,
        health: watch::Receiver<HealthReport>,
    ) -> Self {
        let (events, _receiver) = broadcast::channel(16);
        Self {
            reader,
            writer,
            token_hmac_key,
            clock,
            health,
            control: Some(Arc::new(PauseGate::new())),
            events,
            settings: SettingsHandle::memory(Settings::default()),
            media_dir: PathBuf::new(),
            sessions: SessionBearers::default(),
            onboarding: None,
            eraser: None,
            audio: crate::audio_routes::AudioControls::default(),
            index_wake: None,
            chat: None,
            models: None,
            llm: None,
            updates: None,
            egress: None,
            cloud: None,
            cloud_providers: None,
            meeting_cloud_stt: None,
            keystore: None,
        }
    }
}

/// Cloned into the router.
#[derive(Clone)]
pub struct AppState {
    /// Read-only pool.
    pub reader: DbReader,
    /// Single writer.
    pub writer: DbWriter,
    /// Token HMAC key.
    pub token_key: TokenKey,
    /// Clock.
    pub clock: Arc<dyn Clock>,
    /// Health snapshots.
    pub health: watch::Receiver<HealthReport>,
    /// Rate limiter.
    pub limiter: Arc<Limiter>,
    /// User pause.
    pub control: Option<Arc<dyn CaptureControl>>,
    /// Event fanout.
    pub events: broadcast::Sender<LiveEvent>,
    /// Settings.
    pub settings: SettingsHandle,
    /// Encrypted media root.
    pub media_dir: PathBuf,
    /// One in-flight image decrypt per token id.
    pub image_slots: Arc<Mutex<HashMap<i64, Arc<Semaphore>>>>,
    /// One open audio stream per token id.
    pub stream_slots: Arc<Mutex<HashMap<i64, Arc<Semaphore>>>>,
    /// CLI session bearers.
    pub sessions: SessionBearers,
    /// Permission prompts and the test capture.
    pub onboarding: Option<Arc<dyn crate::onboarding::Onboarding>>,
    /// "Delete all data". `None` answers 503.
    pub eraser: Option<Arc<dyn crate::data::DataEraser>>,
    /// Audio consent and controls.
    pub audio: crate::audio_routes::AudioControls,
    /// Wakes the semantic indexer after a rebuild.
    pub index_wake: Option<Arc<tokio::sync::Notify>>,
    /// Builds the chat answer engine.
    pub chat: Option<Arc<dyn crate::chat_routes::ChatBackend>>,
    /// Signed model manifest and installs.
    pub models: Option<Arc<dyn crate::model_routes::ModelCatalog>>,
    /// Installed Ollama models.
    pub llm: Option<Arc<dyn crate::model_routes::LlmCatalog>>,
    /// Update files through the egress broker.
    pub updates: Option<Arc<dyn crate::update_routes::UpdateSource>>,
    /// Offline mode and the kill switch.
    pub egress: Option<Arc<dyn crate::egress_routes::EgressControl>>,
    /// Cloud previews, grants and budget.
    pub cloud: Option<Arc<dyn crate::cloud_routes::CloudApprovals>>,
    /// Cloud chat providers.
    pub cloud_providers: Option<Arc<dyn crate::cloud_provider_routes::CloudProviders>>,
    /// Cloud speech to text for the meeting in progress.
    pub meeting_cloud_stt: Option<crate::meeting_cloud_routes::MeetingCloudSttHandle>,
    /// Questions per token per minute.
    pub chat_limiter: Arc<Limiter>,
    /// One answer in progress per token id.
    pub chat_slots: crate::chat_routes::ChatSlots,
    /// Where the master key is kept.
    pub keystore: Option<aftersight_platform::KeyStoreKind>,
}

impl AppState {
    /// Builds the shared state.
    #[must_use]
    pub fn new(deps: ApiDeps, limiter: Arc<Limiter>) -> Self {
        Self {
            reader: deps.reader,
            writer: deps.writer,
            token_key: Arc::new(deps.token_hmac_key),
            clock: deps.clock,
            health: deps.health,
            limiter,
            control: deps.control,
            events: deps.events,
            settings: deps.settings,
            media_dir: deps.media_dir,
            image_slots: Arc::new(Mutex::new(HashMap::new())),
            stream_slots: Arc::new(Mutex::new(HashMap::new())),
            sessions: deps.sessions,
            onboarding: deps.onboarding,
            eraser: deps.eraser,
            audio: deps.audio,
            index_wake: deps.index_wake,
            chat: deps.chat,
            models: deps.models,
            llm: deps.llm,
            updates: deps.updates,
            egress: deps.egress,
            cloud: deps.cloud,
            cloud_providers: deps.cloud_providers,
            meeting_cloud_stt: deps.meeting_cloud_stt,
            chat_limiter: crate::chat_routes::question_limiter(),
            chat_slots: Arc::new(Mutex::new(HashMap::new())),
            keystore: deps.keystore,
        }
    }
}
