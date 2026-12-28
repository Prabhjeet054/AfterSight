//! Cloud speech to text for the meeting in progress (P2-14, ADR 0049).
//! Compiled only with `cloud-providers`; the local-only build has none of it
//! and its API answers the route 503.
//!
//! - [`CloudSttRoutes`] is what the audio pipeline asks, per chunk: a client
//!   only for a meeting the user opted in, and only while the egress broker
//!   holds the same opt-in (the broker checks it again on every send).
//! - [`DaemonMeetingCloudStt`] is the banner's switch. Turning it on needs a
//!   provider chosen in settings (`cloud.stt_provider`) with a key and a
//!   model, Offline mode off, a budget and a known price, the meeting's
//!   consent notice acknowledged ("Recording OK" where everyone must agree),
//!   and the one-time warning acknowledged for that provider.
//! - The opt-in lives in memory and in `meetings.cloud_stt_provider_id`
//!   (which records where the meeting's audio went). A restart forgets the
//!   opt-in; chunks left pending then are transcribed locally.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use aftersight_api::{
    cloud_consent_message, cloud_stt_warning, CatalogFuture, CloudSttProviderInfo, CurrentMeeting,
    MeetingCloudStt, MeetingCloudSttControl, MeetingCloudSttError, SettingsHandle,
};
use aftersight_audio::cloud::{
    CloudSttEngine, CloudSttRouter, CloudSttSpec, CloudTranscriber, SttKey, SttProviderKind,
};
use aftersight_config::{PriceTable, Settings};
use aftersight_core::{Clock, MeetingId, TokenId};
use aftersight_db::{CloudProviderRow, DbReader, DbWriter};
use aftersight_egress::EgressBroker;
use aftersight_secrets::SecretStore;
use secrecy::ExposeSecret;

/// A meeting's provider, its client, and when it was opted in (Unix
/// milliseconds): only audio recorded from then on is sent.
type Opted = (i64, Arc<dyn CloudTranscriber>, i64);

/// Clients for opted-in meetings, by meeting.
pub(crate) struct CloudSttRoutes {
    broker: Arc<EgressBroker>,
    clients: Mutex<HashMap<MeetingId, Opted>>,
}

impl CloudSttRoutes {
    pub(crate) fn new(broker: Arc<EgressBroker>) -> Self {
        Self { broker, clients: Mutex::new(HashMap::new()) }
    }

    fn insert(
        &self,
        meeting: MeetingId,
        provider_id: i64,
        client: Arc<dyn CloudTranscriber>,
        since: i64,
    ) {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(meeting, (provider_id, client, since));
        self.broker.set_meeting_stt(meeting.as_raw(), Some(provider_id));
    }

    fn remove(&self, meeting: MeetingId) {
        self.broker.set_meeting_stt(meeting.as_raw(), None);
        self.clients.lock().unwrap_or_else(PoisonError::into_inner).remove(&meeting);
    }

    fn enabled(&self, meeting: MeetingId) -> bool {
        self.for_meeting(meeting).is_some()
    }
}

impl CloudSttRoutes {
    /// The meeting's client while it is opted in, whatever the chunk.
    pub(crate) fn for_meeting(&self, meeting: MeetingId) -> Option<Arc<dyn CloudTranscriber>> {
        self.opted(meeting).map(|(client, _)| client)
    }

    fn opted(&self, meeting: MeetingId) -> Option<(Arc<dyn CloudTranscriber>, i64)> {
        let clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        let (provider_id, client, since) = clients.get(&meeting)?;
        // Both must agree: the broker's registry is the one every send is
        // checked against.
        (self.broker.meeting_stt(meeting.as_raw()) == Some(*provider_id))
            .then(|| (Arc::clone(client), *since))
    }
}

impl CloudSttRouter for CloudSttRoutes {
    fn for_chunk(&self, meeting: MeetingId, start_ts: i64) -> Option<Arc<dyn CloudTranscriber>> {
        let (client, since) = self.opted(meeting)?;
        // Recorded before the opt-in (a backlog on a slow machine, or the
        // time before "Recording OK"): stays local.
        (start_ts >= since).then_some(client)
    }
}

/// What the switch is built from.
pub(crate) struct MeetingCloudSttDeps {
    pub(crate) reader: DbReader,
    pub(crate) writer: DbWriter,
    pub(crate) broker: Arc<EgressBroker>,
    pub(crate) secrets: Arc<SecretStore>,
    pub(crate) settings: SettingsHandle,
    pub(crate) clock: Arc<dyn Clock>,
    /// Where the user's `prices.toml` may override the bundled prices.
    pub(crate) config_dir: PathBuf,
    pub(crate) routes: Arc<CloudSttRoutes>,
    /// The daemon's runtime: the STT worker thread blocks on it.
    pub(crate) runtime: tokio::runtime::Handle,
}

/// The meeting banner's "Transcribe this meeting in the cloud" switch.
pub(crate) struct DaemonMeetingCloudStt {
    deps: MeetingCloudSttDeps,
}

/// The provider chosen in settings, ready or not.
struct Chosen {
    row: CloudProviderRow,
    kind: SttProviderKind,
}

const NOT_CONFIGURED: (&str, &str) = (
    "cloud_not_configured",
    "no speech-to-text provider is set up: choose one, add its key and a model",
);
const OFFLINE: (&str, &str) = ("cloud_offline", "Offline mode is on; cloud transcription is off");
const BUDGET: (&str, &str) = ("cloud_budget", "the monthly cloud budget is zero");
const NO_PRICE: (&str, &str) =
    ("cloud_no_price", "no price is known for this model; add one to prices.toml");
const CONSENT: (&str, &str) =
    ("consent_required", "acknowledge the meeting's consent notice (Recording OK) first");
const WARNING: (&str, &str) = (
    "cloud_stt_warning",
    "acknowledge that spoken secrets reach the provider before sending this meeting",
);

fn refused((code, message): (&'static str, &'static str)) -> MeetingCloudSttError {
    MeetingCloudSttError::Refused(code, message)
}

impl DaemonMeetingCloudStt {
    pub(crate) fn new(deps: MeetingCloudSttDeps) -> Self {
        Self { deps }
    }

    /// The provider of the kind chosen in settings: the enabled row of that
    /// kind with the lowest id, else any row of it.
    async fn chosen(&self, settings: &Settings) -> Result<Option<Chosen>, MeetingCloudSttError> {
        let Some(kind) = settings.cloud.stt_provider.kind().and_then(SttProviderKind::parse) else {
            return Ok(None);
        };
        let mut rows: Vec<CloudProviderRow> = self
            .deps
            .reader
            .cloud_providers()
            .await
            .map_err(|_| MeetingCloudSttError::Unavailable)?
            .into_iter()
            .filter(|row| row.provider.kind == kind.label())
            .collect();
        rows.sort_by_key(|row| (!row.provider.enabled, row.id));
        Ok(rows.into_iter().next().map(|row| Chosen { row, kind }))
    }

    fn key(&self, row: &CloudProviderRow) -> Result<Option<SttKey>, MeetingCloudSttError> {
        let stored = self
            .deps
            .secrets
            .get(&row.provider.secret_ref)
            .map_err(|_| MeetingCloudSttError::Unavailable)?;
        Ok(stored.and_then(|secret| SttKey::new(secret.expose_secret())))
    }

    fn price(&self, chosen: &Chosen) -> Option<f64> {
        let model = chosen.row.provider.model.as_deref()?;
        let table = PriceTable::load(&self.deps.config_dir).ok()?;
        table.stt_price(chosen.kind.label(), model).map(|price| price.usd_per_minute)
    }

    /// The meeting's consent notice was acknowledged: "Recording OK" where
    /// everyone must agree; elsewhere the meeting was recorded under an
    /// acknowledged notice.
    async fn consented(&self, meeting: CurrentMeeting) -> Result<bool, MeetingCloudSttError> {
        if meeting.notice_required {
            return Ok(meeting.consented);
        }
        // Open meetings only: an open meeting overlaps any window.
        let open = self
            .deps
            .reader
            .meetings(i64::MAX, i64::MAX)
            .await
            .map_err(|_| MeetingCloudSttError::Unavailable)?;
        Ok(open.iter().any(|row| row.id.as_raw() == meeting.id && row.consent_ack_id.is_some()))
    }

    /// Why it cannot be turned on now, if it cannot.
    async fn blocked(
        &self,
        settings: &Settings,
        meeting: CurrentMeeting,
        chosen: Option<&Chosen>,
    ) -> Result<Option<(&'static str, &'static str)>, MeetingCloudSttError> {
        let Some(chosen) = chosen else {
            return Ok(Some(NOT_CONFIGURED));
        };
        let row = &chosen.row;
        if !row.provider.enabled || row.provider.model.is_none() || self.key(row)?.is_none() {
            return Ok(Some(NOT_CONFIGURED));
        }
        if self.deps.broker.status().offline {
            return Ok(Some(OFFLINE));
        }
        if settings.cloud.monthly_budget_usd == 0 {
            return Ok(Some(BUDGET));
        }
        if self.price(chosen).is_none() {
            return Ok(Some(NO_PRICE));
        }
        if !self.consented(meeting).await? {
            return Ok(Some(CONSENT));
        }
        Ok(None)
    }

    async fn view(
        &self,
        settings: &Settings,
        meeting: CurrentMeeting,
    ) -> Result<MeetingCloudStt, MeetingCloudSttError> {
        let chosen = self.chosen(settings).await?;
        let blocked = self.blocked(settings, meeting, chosen.as_ref()).await?;
        let name = chosen.as_ref().map(|chosen| chosen.kind.display_name());
        Ok(MeetingCloudStt {
            meeting: meeting.id,
            provider: chosen.as_ref().map(|chosen| CloudSttProviderInfo {
                id: chosen.row.id,
                kind: chosen.kind.label().to_owned(),
                name: chosen.kind.display_name().to_owned(),
            }),
            enabled: self.deps.routes.enabled(MeetingId::from_raw(meeting.id)),
            available: blocked.is_none(),
            unavailable: blocked.map(|(code, _)| code.to_owned()),
            warning_acknowledged: chosen
                .as_ref()
                .is_some_and(|chosen| chosen.row.audio_warning_acked_at.is_some()),
            warning: name.map(cloud_stt_warning),
            consent_message: name.map(cloud_consent_message),
        })
    }

    async fn turn_on(
        &self,
        settings: &Settings,
        meeting: CurrentMeeting,
        warning_acknowledged: bool,
    ) -> Result<(), MeetingCloudSttError> {
        let chosen = self.chosen(settings).await?;
        if let Some(reason) = self.blocked(settings, meeting, chosen.as_ref()).await? {
            return Err(refused(reason));
        }
        let chosen = chosen.ok_or(refused(NOT_CONFIGURED))?;
        if chosen.row.audio_warning_acked_at.is_none() {
            if !warning_acknowledged {
                return Err(refused(WARNING));
            }
            let at = self.deps.clock.now_ms();
            self.deps
                .writer
                .ack_cloud_audio_warning(chosen.row.id, at)
                .await
                .map_err(|_| MeetingCloudSttError::Unavailable)?;
        }
        let key = self.key(&chosen.row)?.ok_or(refused(NOT_CONFIGURED))?;
        let model = chosen.row.provider.model.clone().ok_or(refused(NOT_CONFIGURED))?;
        let usd_per_minute = self.price(&chosen).ok_or(refused(NO_PRICE))?;
        let client = CloudSttEngine::new(CloudSttSpec {
            broker: Arc::clone(&self.deps.broker),
            runtime: self.deps.runtime.clone(),
            kind: chosen.kind,
            provider_id: chosen.row.id,
            base_url: chosen.row.provider.base_url.clone(),
            model,
            key,
            usd_per_minute,
        })
        .map_err(|_| refused(NOT_CONFIGURED))?;
        let id = MeetingId::from_raw(meeting.id);
        // Recorded first: the meeting row says where its audio may go
        // before any of it goes.
        self.deps
            .writer
            .set_meeting_cloud_stt(id, Some(chosen.row.id))
            .await
            .map_err(|_| MeetingCloudSttError::Unavailable)?;
        let since = self.deps.clock.now_ms();
        self.deps.routes.insert(id, chosen.row.id, Arc::new(client), since);
        Ok(())
    }
}

impl MeetingCloudSttControl for DaemonMeetingCloudStt {
    fn state(
        &self,
        meeting: CurrentMeeting,
    ) -> CatalogFuture<'_, Result<MeetingCloudStt, MeetingCloudSttError>> {
        Box::pin(async move {
            let settings = self.deps.settings.get();
            self.view(&settings, meeting).await
        })
    }

    fn set(
        &self,
        meeting: CurrentMeeting,
        enabled: bool,
        warning_acknowledged: bool,
        _actor: Option<TokenId>,
    ) -> CatalogFuture<'_, Result<MeetingCloudStt, MeetingCloudSttError>> {
        Box::pin(async move {
            let settings = self.deps.settings.get();
            if enabled {
                self.turn_on(&settings, meeting, warning_acknowledged).await?;
            } else {
                // Off at once. Chunks not yet sent are transcribed locally;
                // the meeting row keeps the provider its audio went to.
                self.deps.routes.remove(MeetingId::from_raw(meeting.id));
            }
            self.view(&settings, meeting).await
        })
    }
}
