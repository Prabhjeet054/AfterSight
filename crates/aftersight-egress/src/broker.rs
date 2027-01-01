//! [`EgressBroker`]: the one place a request leaves the device.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use aftersight_core::Clock;
use bytes::Bytes;
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Method, StatusCode};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use url::Url;

use aftersight_config::CloudApproval;
use aftersight_scrub::outbound::{OutboundAudio, OutboundPayload};

use crate::approval::{ApprovalKind, ApprovalToken, Initiator};
use crate::body::{DataClasses, OutboundBody};
use crate::budget::{month_of, MemorySpend, SpendStore, MICRO_USD_PER_USD};
use crate::error::EgressError;
use crate::grant::{GrantStore, GrantUse};
use crate::ledger::{hex, LedgerRecord, LedgerSink, Outcome};
use crate::limits::{ByteCeiling, RateLimiter};
use crate::policy::{domain, Endpoint, HostRegistry};
use crate::preview::{Decision, PreviewEvent, PreviewMeta, PreviewRequest, Previews, PREVIEW_TTL};
use crate::purpose::{Purpose, PurposeClass, MAX_REDIRECTS};
use crate::resolve::{AddrRefusal, BoxFuture, Gate, Resolver, SystemResolver};
use crate::transport::{Clients, ProxyConfig, Trust};

/// Default global ceiling on bytes sent per hour (`egress.max_bytes_per_hour`).
pub const DEFAULT_MAX_BYTES_PER_HOUR: u64 = 256 * 1024 * 1024;

/// Most request headers a caller may set.
const MAX_HEADERS: usize = 32;
/// Most bytes of header names and values a caller may set.
const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Headers the broker owns or that route, identify or track: a caller may
/// never set them.
const FORBIDDEN_HEADERS: &[&str] = &[
    "accept-encoding",
    "connection",
    "content-length",
    "cookie",
    "cookie2",
    "forwarded",
    "host",
    "keep-alive",
    "origin",
    "proxy-authorization",
    "proxy-connection",
    "referer",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "user-agent",
    "via",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
];

/// Headers a model download or update check may set. Nothing else: those
/// requests carry no credentials and no user data.
const DOWNLOAD_HEADERS: &[&str] = &["accept", "range"];

/// How the broker starts.
#[derive(Debug, Clone)]
pub struct EgressConfig {
    /// `settings.egress.offline_mode`.
    pub offline: bool,
    /// `settings.egress.proxy`, with credentials from the secrets store.
    pub proxy: Option<ProxyConfig>,
    /// `settings.egress.max_bytes_per_hour`.
    pub max_bytes_per_hour: u64,
    /// A file whose presence means "Stop all network activity" is in force,
    /// so the kill switch survives a restart. `None` keeps it in memory only.
    pub stop_marker: Option<PathBuf>,
    /// `settings.cloud.monthly_budget_usd`. 0 refuses every cloud request.
    pub monthly_budget_usd: u32,
    /// `settings.cloud.approval`: always preview, or standing grants first.
    pub approval: CloudApproval,
}

impl Default for EgressConfig {
    /// Offline, no proxy, the default ceiling, no marker, no cloud budget,
    /// preview for every request.
    fn default() -> Self {
        Self {
            offline: true,
            proxy: None,
            max_bytes_per_hour: DEFAULT_MAX_BYTES_PER_HOUR,
            stop_marker: None,
            monthly_budget_usd: 0,
            approval: CloudApproval::Preview,
        }
    }
}

/// Offline mode and kill switch state, for the tray and health.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgressStatus {
    /// Offline mode is on.
    pub offline: bool,
    /// "Stop all network activity" is in force.
    pub stopped: bool,
}

/// Proof that the caller holds the admin scope. The API builds it only after
/// checking the token; the daemon's own tray action uses `actor_token_id: None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdminAction {
    /// The API token that asked, when it came through the API.
    pub actor_token_id: Option<i64>,
}

/// Where Offline mode and kill switch changes are audited. The daemon's
/// implementation appends to the HMAC-chained `audit_log`.
pub trait AdminAudit: Send + Sync {
    /// Records one admin action. `action` and `result` are short labels.
    fn record<'a>(
        &'a self,
        action: &'a str,
        actor: Option<i64>,
        result: &'a str,
    ) -> BoxFuture<'a, ()>;
}

/// An in-memory audit log for tests and the test model host.
#[derive(Default)]
pub struct MemoryAudit {
    entries: Mutex<Vec<(String, Option<i64>, String)>>,
}

impl MemoryAudit {
    /// `(action, actor, result)` for every record so far.
    #[must_use]
    pub fn entries(&self) -> Vec<(String, Option<i64>, String)> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl AdminAudit for MemoryAudit {
    fn record<'a>(
        &'a self,
        action: &'a str,
        actor: Option<i64>,
        result: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.entries.lock().unwrap_or_else(PoisonError::into_inner).push((
                action.to_owned(),
                actor,
                result.to_owned(),
            ));
        })
    }
}

/// Which kind of cloud provider a base URL is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudKind {
    /// [`Purpose::CloudLlm`].
    Llm,
    /// [`Purpose::CloudStt`].
    Stt,
}

/// One request. Every field is required; see [`EgressBroker::request`].
pub struct EgressRequest {
    /// Why it is made.
    pub purpose: Purpose,
    /// `GET` or `POST` (`GET` only for downloads).
    pub method: Method,
    /// `https` on a host the purpose allows.
    pub url: Url,
    /// Caller headers. Routing, cookie and encoding headers are refused.
    pub headers: HeaderMap,
    /// The body; see [`OutboundBody`] for who can build one.
    pub body: OutboundBody,
    /// What the body holds.
    pub data_classes: DataClasses,
    /// Single-use approval bound to the body.
    pub approval: ApprovalToken,
}

impl std::fmt::Debug for EgressRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EgressRequest")
            .field("purpose", &self.purpose)
            .field("method", &self.method)
            .field("body", &self.body)
            .field("data_classes", &self.data_classes)
            .finish_non_exhaustive()
    }
}

/// A cloud or lens request built from an outbound payload: see
/// [`EgressBroker::send_payload`].
pub struct CloudRequest {
    /// [`Purpose::CloudLlm`], [`Purpose::CloudStt`] or [`Purpose::Lens`].
    pub purpose: Purpose,
    /// What it is for, in words, for the preview.
    pub description: String,
    /// The provider, in words, for the preview.
    pub provider: String,
    /// `https` on the provider's host.
    pub url: Url,
    /// Caller headers (the provider's key, content type).
    pub headers: HeaderMap,
    /// What to send. Only the outbound pipeline can build one.
    pub payload: OutboundPayload,
    /// From the provider's price table; counted against the monthly budget.
    pub est_cost_micro_usd: u64,
}

impl std::fmt::Debug for CloudRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CloudRequest")
            .field("purpose", &self.purpose)
            .field("payload", &self.payload)
            .finish_non_exhaustive()
    }
}

/// One chunk of a meeting's speech for cloud speech-to-text: see
/// [`EgressBroker::send_audio`] (P2-14, ADR 0049).
pub struct CloudAudioRequest {
    /// `cloud_providers.id` of the speech-to-text provider.
    pub provider_id: i64,
    /// `https` on the provider's host.
    pub url: Url,
    /// Caller headers (the provider's key, content type).
    pub headers: HeaderMap,
    /// What to send. Only the outbound pipeline can build one; it carries
    /// its meeting.
    pub audio: OutboundAudio,
    /// From the provider's price; counted against the monthly budget.
    pub est_cost_micro_usd: u64,
}

impl std::fmt::Debug for CloudAudioRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CloudAudioRequest")
            .field("provider_id", &self.provider_id)
            .field("audio", &self.audio)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
struct CloudPolicy {
    monthly_budget_usd: u32,
    approval: CloudApproval,
}

/// Test-only network: one CA, host pins, an injected resolver.
#[cfg(any(test, feature = "test-network"))]
#[derive(Clone, Default)]
pub struct TestNetwork {
    /// The only CA the clients trust (DER).
    pub ca_der: Vec<u8>,
    /// Host names sent to these addresses, unchecked (the test server is on
    /// loopback). Every other name goes through `resolver` and the check.
    pub pins: Vec<(String, std::net::SocketAddr)>,
    /// Replaces the system resolver for names that are not pinned.
    pub resolver: Option<Arc<dyn Resolver>>,
    /// Divides every timeout (read and total), so a timeout test does not
    /// wait a minute. 0 and 1 keep the production timeouts.
    pub time_divisor: u32,
}

/// State shared with response bodies, which write their ledger record when
/// they finish or are dropped.
struct Shared {
    ledger: Arc<dyn LedgerSink>,
    state: watch::Sender<EgressStatus>,
    stop_marker: Option<PathBuf>,
}

impl Shared {
    /// Appends a record. A failed append stops the broker: nothing more
    /// leaves until an admin clears it.
    async fn record(&self, record: LedgerRecord) -> Result<(), EgressError> {
        if self.ledger.append(record).await.is_err() {
            tracing::error!("the egress ledger failed; stopping all network activity");
            self.halt();
            return Err(EgressError::Ledger);
        }
        Ok(())
    }

    fn halt(&self) {
        self.state.send_modify(|status| {
            status.offline = true;
            status.stopped = true;
        });
        if let Some(marker) = &self.stop_marker {
            if aftersight_fs::atomic_write(marker, b"stopped\n").is_err() {
                tracing::warn!("the kill switch marker could not be written");
            }
        }
    }
}

/// The one outbound network path. Build one per daemon and share it.
pub struct EgressBroker {
    clients: Clients,
    gate: Arc<Gate>,
    hosts: RwLock<HostRegistry>,
    shared: Arc<Shared>,
    cancel: Mutex<CancellationToken>,
    rate: RateLimiter,
    ceiling: ByteCeiling,
    audit: Arc<dyn AdminAudit>,
    clock: Arc<dyn Clock>,
    /// 1 in production; larger only in a test network ([`TestNetwork`]).
    time_divisor: u32,
    used: Mutex<HashSet<u64>>,
    previews: Previews,
    cloud: RwLock<CloudPolicy>,
    spend: RwLock<Arc<dyn SpendStore>>,
    grants: RwLock<Option<Arc<dyn GrantStore>>>,
    /// Meetings opted in to cloud speech-to-text, and the provider each
    /// chose (P2-14). Nothing else can approve audio.
    meeting_stt: RwLock<HashMap<i64, i64>>,
}

impl std::fmt::Debug for EgressBroker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EgressBroker")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl EgressBroker {
    /// The production broker: OS and Mozilla trust roots, the system resolver.
    ///
    /// # Errors
    ///
    /// [`EgressError::Config`] when TLS or the proxy cannot be set up.
    pub fn new(
        config: EgressConfig,
        ledger: Arc<dyn LedgerSink>,
        audit: Arc<dyn AdminAudit>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, EgressError> {
        Self::build(
            config,
            &Trust::Platform,
            Arc::new(SystemResolver),
            HashMap::new(),
            ledger,
            audit,
            clock,
            1,
        )
    }

    /// A broker for tests: trusts only `test.ca_der`, sends pinned names to
    /// their addresses, resolves the rest with `test.resolver`. Every other
    /// rule is the production one.
    ///
    /// # Errors
    ///
    /// When the CA is not a certificate or a client cannot be built.
    #[cfg(any(test, feature = "test-network"))]
    pub fn for_test_network(
        config: EgressConfig,
        test: TestNetwork,
        ledger: Arc<dyn LedgerSink>,
        audit: Arc<dyn AdminAudit>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, EgressError> {
        let resolver = test.resolver.unwrap_or_else(|| Arc::new(SystemResolver));
        let pins = test.pins.into_iter().collect();
        Self::build(
            config,
            &Trust::TestCa(test.ca_der),
            resolver,
            pins,
            ledger,
            audit,
            clock,
            test.time_divisor.max(1),
        )
    }

    // The broker's parts, one argument each; `time_divisor` is 1 outside
    // the test network.
    #[allow(clippy::too_many_arguments)]
    fn build(
        config: EgressConfig,
        trust: &Trust,
        resolver: Arc<dyn Resolver>,
        pins: HashMap<String, std::net::SocketAddr>,
        ledger: Arc<dyn LedgerSink>,
        audit: Arc<dyn AdminAudit>,
        clock: Arc<dyn Clock>,
        time_divisor: u32,
    ) -> Result<Self, EgressError> {
        let proxy_host = config.proxy.as_ref().and_then(ProxyConfig::host).map(str::to_owned);
        let gate = Arc::new(Gate::new(resolver, pins, proxy_host));
        let clients = Clients::build(trust, &gate, config.proxy.as_ref(), time_divisor)?;
        let stopped = config.stop_marker.as_ref().is_some_and(|marker| marker.exists());
        let (state, _) =
            watch::channel(EgressStatus { offline: config.offline || stopped, stopped });
        Ok(Self {
            clients,
            gate,
            hosts: RwLock::new(HostRegistry::default()),
            shared: Arc::new(Shared { ledger, state, stop_marker: config.stop_marker }),
            cancel: Mutex::new(CancellationToken::new()),
            rate: RateLimiter::default(),
            ceiling: ByteCeiling::new(config.max_bytes_per_hour),
            audit,
            clock,
            time_divisor,
            used: Mutex::new(HashSet::new()),
            previews: Previews::default(),
            cloud: RwLock::new(CloudPolicy {
                monthly_budget_usd: config.monthly_budget_usd,
                approval: config.approval,
            }),
            spend: RwLock::new(Arc::new(MemorySpend::default())),
            grants: RwLock::new(None),
            meeting_stt: RwLock::new(HashMap::new()),
        })
    }

    /// Offline mode and kill switch state now.
    #[must_use]
    pub fn status(&self) -> EgressStatus {
        *self.shared.state.borrow()
    }

    /// Follows [`Self::status`], for the tray and health.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<EgressStatus> {
        self.shared.state.subscribe()
    }

    /// Turns Offline mode on (anyone) or off (admin only, and not while the
    /// kill switch is in force). Audited either way.
    ///
    /// # Errors
    ///
    /// [`EgressError::NotAdmin`] to turn it off without `admin`;
    /// [`EgressError::Stopped`] to turn it off while stopped.
    pub async fn set_offline(
        &self,
        on: bool,
        admin: Option<AdminAction>,
    ) -> Result<(), EgressError> {
        let actor = admin.and_then(|admin| admin.actor_token_id);
        if on {
            self.shared.state.send_modify(|status| status.offline = true);
            self.audit.record("egress.offline_on", actor, "ok").await;
            return Ok(());
        }
        if admin.is_none() {
            self.audit.record("egress.offline_off", actor, "refused").await;
            return Err(EgressError::NotAdmin);
        }
        if self.status().stopped {
            self.audit.record("egress.offline_off", actor, "stopped").await;
            return Err(EgressError::Stopped);
        }
        self.shared.state.send_modify(|status| status.offline = false);
        self.audit.record("egress.offline_off", actor, "ok").await;
        Ok(())
    }

    /// "Stop all network activity": cancels every request in flight, turns
    /// Offline mode on and refuses everything, model downloads and update
    /// checks included, until an admin calls [`Self::clear_stop`]. Survives a
    /// restart when the config named a stop marker.
    pub async fn panic_stop(&self, actor_token_id: Option<i64>) {
        // Refuse new requests first, then cancel the ones in flight.
        self.shared.halt();
        let previous = {
            let mut slot = self.cancel.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::replace(&mut *slot, CancellationToken::new())
        };
        previous.cancel();
        self.previews.cancel_all();
        tracing::warn!("all network activity stopped");
        self.audit.record("egress.panic_stop", actor_token_id, "ok").await;
    }

    /// Clears the kill switch. Offline mode stays on.
    ///
    /// # Errors
    ///
    /// [`EgressError::Config`] when the stop marker cannot be removed; the
    /// switch then stays in force.
    pub async fn clear_stop(&self, admin: AdminAction) -> Result<(), EgressError> {
        if let Some(marker) = &self.shared.stop_marker {
            match std::fs::remove_file(marker) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    self.audit.record("egress.stop_cleared", admin.actor_token_id, "failed").await;
                    return Err(EgressError::Config("the kill switch marker could not be removed"));
                }
            }
        }
        self.shared.state.send_modify(|status| {
            status.stopped = false;
            status.offline = true;
        });
        self.audit.record("egress.stop_cleared", admin.actor_token_id, "ok").await;
        Ok(())
    }

    /// Cancels every request in flight without changing Offline mode
    /// (daemon shutdown). Their ledger outcome is `cancelled`.
    pub fn cancel_all(&self) {
        let previous = {
            let mut slot = self.cancel.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::replace(&mut *slot, CancellationToken::new())
        };
        previous.cancel();
    }

    /// Allows a cloud provider's base host (and port) for its purpose.
    ///
    /// # Errors
    ///
    /// [`EgressError::HostNotAllowed`] unless the URL is `https` on a domain
    /// name with no user info.
    pub fn set_cloud_endpoint(
        &self,
        kind: CloudKind,
        provider_id: i64,
        base_url: &Url,
    ) -> Result<(), EgressError> {
        let endpoint = Endpoint::from_base_url(base_url).ok_or(EgressError::HostNotAllowed)?;
        let mut hosts = self.hosts.write().unwrap_or_else(PoisonError::into_inner);
        match kind {
            CloudKind::Llm => hosts.set_llm(provider_id, endpoint),
            CloudKind::Stt => hosts.set_stt(provider_id, endpoint),
        }
        Ok(())
    }

    /// Allows a cloud provider's base host like [`Self::set_cloud_endpoint`];
    /// with `private_gateway`, its name may also resolve to a private,
    /// loopback or link-local address (the user marked it a gateway on their
    /// own network, P2-13). Every request to that host is marked in the
    /// ledger. It must still be `https` on a domain name.
    ///
    /// # Errors
    ///
    /// [`EgressError::HostNotAllowed`] as for [`Self::set_cloud_endpoint`].
    pub fn set_cloud_gateway(
        &self,
        kind: CloudKind,
        provider_id: i64,
        base_url: &Url,
        private_gateway: bool,
    ) -> Result<(), EgressError> {
        self.set_cloud_endpoint(kind, provider_id, base_url)?;
        let host = private_gateway.then(|| domain(base_url)).flatten();
        self.gate.set_private(provider_id, host);
        Ok(())
    }

    /// Forgets a cloud provider's host, and every meeting's opt-in to it.
    pub fn remove_cloud_provider(&self, provider_id: i64) {
        self.hosts.write().unwrap_or_else(PoisonError::into_inner).remove_provider(provider_id);
        self.gate.set_private(provider_id, None);
        self.meeting_stt
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, provider| *provider != provider_id);
    }

    /// Opts a meeting in to cloud speech-to-text with one provider, or
    /// (`None`) out again (P2-14). The opt-in is per meeting; the daemon
    /// sets it only from the meeting banner, after the consent notice and
    /// the audio warning, and clears it when the meeting ends.
    pub fn set_meeting_stt(&self, meeting_id: i64, provider_id: Option<i64>) {
        let mut meetings = self.meeting_stt.write().unwrap_or_else(PoisonError::into_inner);
        match provider_id {
            Some(provider_id) => meetings.insert(meeting_id, provider_id),
            None => meetings.remove(&meeting_id),
        };
    }

    /// The provider a meeting is opted in to, if any.
    #[must_use]
    pub fn meeting_stt(&self, meeting_id: i64) -> Option<i64> {
        self.meeting_stt.read().unwrap_or_else(PoisonError::into_inner).get(&meeting_id).copied()
    }

    /// Sends one chunk of an opted-in meeting's speech to the provider the
    /// meeting chose (P2-14, ADR 0049). Audio cannot be redacted and has no
    /// preview: the per-meeting opt-in is the approval, ledgered as
    /// `meeting:<id>` with data class audio, the provider and the audio
    /// length, never content.
    ///
    /// Refused, and ledgered, when the kill switch or Offline mode is on,
    /// when the monthly budget would be passed, or when the meeting is not
    /// opted in to this provider.
    ///
    /// # Errors
    ///
    /// [`EgressError::Stopped`], [`EgressError::Offline`],
    /// [`EgressError::Budget`], [`EgressError::Approval`], or anything
    /// [`Self::request`] returns.
    pub async fn send_audio(&self, request: CloudAudioRequest) -> Result<Response, EgressError> {
        let CloudAudioRequest { provider_id, url, headers, audio, est_cost_micro_usd } = request;
        let purpose = Purpose::CloudStt { provider_id };
        let body = OutboundBody::from_audio(&audio);
        let meeting_id = audio.meeting_id();
        drop(audio);
        let refuse =
            |outcome, error| self.refuse_audio(purpose, meeting_id, &url, &body, outcome, error);
        let status = self.status();
        if status.stopped {
            return refuse(Outcome::RefusedStopped, EgressError::Stopped).await;
        }
        if status.offline {
            return refuse(Outcome::RefusedOffline, EgressError::Offline).await;
        }
        if self.meeting_stt(meeting_id) != Some(provider_id) {
            return refuse(Outcome::RefusedApproval, EgressError::Approval).await;
        }
        if !self.budget_allows(est_cost_micro_usd).await {
            return refuse(Outcome::RefusedBudget, EgressError::Budget).await;
        }
        let approval = ApprovalToken::meeting(meeting_id, &body, est_cost_micro_usd);
        self.request(EgressRequest {
            purpose,
            method: Method::POST,
            url,
            headers,
            body,
            data_classes: DataClasses::AUDIO,
            approval,
        })
        .await
    }

    /// A `GET` to a cloud LLM provider that carries no user content: the key
    /// check and the model list (P2-13). The body is empty and no data class
    /// is named; it is ledgered as `cloud_llm` with approval `system`. Offline
    /// mode and the kill switch refuse it; it costs nothing against the
    /// budget. The URL must be on the provider's allowed host.
    ///
    /// # Errors
    ///
    /// As for [`Self::request`].
    pub async fn cloud_account_get(
        &self,
        provider_id: i64,
        url: Url,
        headers: HeaderMap,
    ) -> Result<Response, EgressError> {
        let body = OutboundBody::empty();
        let approval = ApprovalToken::system(Initiator::User, &body);
        self.request(EgressRequest {
            purpose: Purpose::CloudLlm { provider_id },
            method: Method::GET,
            url,
            headers,
            body,
            data_classes: DataClasses::NONE,
            approval,
        })
        .await
    }

    /// [`Self::cloud_account_get`] for a cloud speech-to-text provider:
    /// the key check (P2-14). Ledgered as `cloud_stt` with approval
    /// `system`, no data class, nothing sent.
    ///
    /// # Errors
    ///
    /// As for [`Self::request`].
    pub async fn stt_account_get(
        &self,
        provider_id: i64,
        url: Url,
        headers: HeaderMap,
    ) -> Result<Response, EgressError> {
        let body = OutboundBody::empty();
        let approval = ApprovalToken::system(Initiator::User, &body);
        self.request(EgressRequest {
            purpose: Purpose::CloudStt { provider_id },
            method: Method::GET,
            url,
            headers,
            body,
            data_classes: DataClasses::NONE,
            approval,
        })
        .await
    }

    /// Allows a lens the hosts it both declared and was granted.
    pub fn set_lens_hosts(&self, lens_id: i64, declared: &[String], granted: &[String]) {
        self.hosts
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .set_lens(lens_id, declared, granted);
    }

    /// Forgets a lens's hosts.
    pub fn remove_lens(&self, lens_id: i64) {
        self.hosts.write().unwrap_or_else(PoisonError::into_inner).remove_lens(lens_id);
    }

    /// Sends one request, or refuses it. Either way exactly one ledger record
    /// is written per hop (a followed redirect is a hop).
    ///
    /// Checked in this order, before anything is sent: the kill switch; the
    /// approval (unused, bound to this body, the right kind for the purpose);
    /// Offline mode; data classes; the host allowlist; method and headers;
    /// body size; the purpose's rate; the global bytes-per-hour ceiling; DNS
    /// (no private, loopback or link-local answer); for user content, that
    /// the ledger can be written.
    ///
    /// # Errors
    ///
    /// The [`EgressError`] for the first rule that fails, or the transport
    /// failure.
    pub async fn request(&self, request: EgressRequest) -> Result<Response, EgressError> {
        let EgressRequest { purpose, method, url, headers, body, data_classes, approval } = request;
        let cost = approval.cost_micro_usd();
        let pending = PendingRecord {
            ts: self.clock.now_ms(),
            purpose: purpose.label(),
            host: host_label(&url),
            data_classes,
            redactions: body.redaction_count(),
            pseudonyms: body.pseudonym_count(),
            payload_sha256: hex(&body.sha256()),
            approval: approval.kind().label(),
            private_gateway: self.gate.is_private_gateway(&host_label(&url)),
            provider_id: purpose.provider_id(),
            audio_ms: body.audio_ms(),
        };
        if let Err((outcome, error)) =
            self.admit(purpose, &method, &url, &headers, &body, data_classes, &approval)
        {
            self.shared.record(pending.finish(outcome, 0, 0)).await?;
            return Err(error);
        }
        if let Err((outcome, error)) = self.check_address(&url).await {
            self.shared.record(pending.finish(outcome, 0, 0)).await?;
            return Err(error);
        }
        // An account check is free and carries nothing: not charged.
        let charged =
            purpose.class() == PurposeClass::Cloud && approval.kind() != ApprovalKind::System;
        if charged && !self.charge(cost).await {
            self.shared.record(pending.finish(Outcome::RefusedBudget, 0, 0)).await?;
            return Err(EgressError::Budget);
        }
        if purpose.carries_user_content() && !self.shared.ledger.ready().await {
            self.shared.halt();
            return Err(EgressError::Ledger);
        }
        self.send(purpose, method, url, headers, body.into_bytes(), pending).await
    }

    /// Sends an outbound payload to a cloud provider or for a lens: the only
    /// way captured content leaves (ADR 0047).
    ///
    /// 1. Refused at once, and ledgered, when the kill switch or Offline mode
    ///    is on, or (cloud purposes) when the monthly budget would be passed.
    /// 2. With `cloud.approval = "grant"`, an active standing grant that
    ///    covers the purpose, provider, every data class and the size is
    ///    used (one use taken, ledgered as `grant:<id>`).
    /// 3. Otherwise the preview: the user sees the exact bytes and approves,
    ///    cancels, or removes items and approves the rest.
    /// 4. The approved bytes go through [`Self::request`] with a single-use
    ///    token bound to their hash.
    ///
    /// # Errors
    ///
    /// [`EgressError::Budget`], [`EgressError::Preview`] (cancelled or
    /// expired), or anything [`Self::request`] returns.
    pub async fn send_payload(&self, request: CloudRequest) -> Result<Response, EgressError> {
        self.send_payload_within(request, PREVIEW_TTL).await
    }

    /// [`Self::send_payload`] with a shorter preview wait: the preview is
    /// cancelled (and the refusal ledgered) after `preview_wait`, at most
    /// [`PREVIEW_TTL`]. A lens request uses its run's remaining wall time, so
    /// the user can never approve a request whose lens has stopped waiting.
    ///
    /// # Errors
    ///
    /// As [`Self::send_payload`].
    pub async fn send_payload_within(
        &self,
        request: CloudRequest,
        preview_wait: Duration,
    ) -> Result<Response, EgressError> {
        let preview_wait = preview_wait.min(PREVIEW_TTL);
        let CloudRequest {
            purpose,
            description,
            provider,
            url,
            headers,
            payload,
            est_cost_micro_usd,
        } = request;
        if !purpose.carries_user_content() {
            return Err(EgressError::RequestRefused(
                "only cloud and lens requests carry a payload",
            ));
        }
        let status = self.status();
        if status.stopped {
            return self
                .refuse(purpose, &url, &payload, Outcome::RefusedStopped, EgressError::Stopped)
                .await;
        }
        if status.offline {
            return self
                .refuse(purpose, &url, &payload, Outcome::RefusedOffline, EgressError::Offline)
                .await;
        }
        if purpose.class() == PurposeClass::Cloud && !self.budget_allows(est_cost_micro_usd).await {
            return self
                .refuse(purpose, &url, &payload, Outcome::RefusedBudget, EgressError::Budget)
                .await;
        }
        if let Some(grant_id) = self.take_grant(purpose, &payload).await {
            let body = OutboundBody::from_payload(&payload);
            let approval = ApprovalToken::grant(grant_id, &body, est_cost_micro_usd);
            return self.send_approved(purpose, url, headers, body, &payload, approval).await;
        }
        let meta = PreviewMeta {
            purpose: purpose.label(),
            description,
            provider,
            est_cost_micro_usd,
            expires_at_ms: self
                .clock
                .now_ms()
                .saturating_add(i64::try_from(preview_wait.as_millis()).unwrap_or(i64::MAX)),
        };
        match self.previews.ask(meta, payload.clone(), preview_wait).await {
            Ok(Decision::Approve(approved)) => {
                let body = OutboundBody::from_payload(&approved);
                let approval = ApprovalToken::preview(&body, est_cost_micro_usd);
                self.send_approved(purpose, url, headers, body, &approved, approval).await
            }
            Ok(Decision::Cancel) => {
                self.refuse(purpose, &url, &payload, Outcome::RefusedPreview, EgressError::Preview)
                    .await
            }
            Err(error) => {
                self.refuse(purpose, &url, &payload, Outcome::RefusedPreview, error).await
            }
        }
    }

    async fn send_approved(
        &self,
        purpose: Purpose,
        url: Url,
        headers: HeaderMap,
        body: OutboundBody,
        payload: &OutboundPayload,
        approval: ApprovalToken,
    ) -> Result<Response, EgressError> {
        let data_classes = DataClasses::from_bits(payload.data_classes())
            .ok_or(EgressError::RequestRefused("unknown data classes"))?;
        self.request(EgressRequest {
            purpose,
            method: Method::POST,
            url,
            headers,
            body,
            data_classes,
            approval,
        })
        .await
    }

    /// Ledgers a refusal decided before any approval, and returns `error`.
    async fn refuse(
        &self,
        purpose: Purpose,
        url: &Url,
        payload: &OutboundPayload,
        outcome: Outcome,
        error: EgressError,
    ) -> Result<Response, EgressError> {
        let pending = PendingRecord {
            ts: self.clock.now_ms(),
            purpose: purpose.label(),
            host: host_label(url),
            data_classes: DataClasses::from_bits(payload.data_classes()).unwrap_or_default(),
            redactions: payload.redaction_count(),
            pseudonyms: payload.pseudonym_count(),
            payload_sha256: hex(&payload.sha256()),
            approval: ApprovalKind::Preview.label(),
            private_gateway: self.gate.is_private_gateway(&host_label(url)),
            provider_id: purpose.provider_id(),
            audio_ms: None,
        };
        self.shared.record(pending.finish(outcome, 0, 0)).await?;
        Err(error)
    }

    /// Ledgers an audio refusal decided before the meeting approval was
    /// minted (recorded under the meeting it asked for), and returns `error`.
    async fn refuse_audio(
        &self,
        purpose: Purpose,
        meeting_id: i64,
        url: &Url,
        body: &OutboundBody,
        outcome: Outcome,
        error: EgressError,
    ) -> Result<Response, EgressError> {
        let pending = PendingRecord {
            ts: self.clock.now_ms(),
            purpose: purpose.label(),
            host: host_label(url),
            data_classes: DataClasses::AUDIO,
            redactions: 0,
            pseudonyms: 0,
            payload_sha256: hex(&body.sha256()),
            approval: ApprovalKind::Meeting { meeting_id }.label(),
            private_gateway: self.gate.is_private_gateway(&host_label(url)),
            provider_id: purpose.provider_id(),
            audio_ms: body.audio_ms(),
        };
        self.shared.record(pending.finish(outcome, 0, 0)).await?;
        Err(error)
    }

    async fn take_grant(&self, purpose: Purpose, payload: &OutboundPayload) -> Option<i64> {
        if self.cloud_policy().approval != CloudApproval::Grant {
            return None;
        }
        let store = self.grants.read().unwrap_or_else(PoisonError::into_inner).clone()?;
        let provider_id = purpose.provider_id();
        let request = GrantUse {
            purpose: purpose.label(),
            provider_id,
            data_classes: payload.data_classes(),
            bytes: payload.len() as u64,
            now_ms: self.clock.now_ms(),
        };
        // A store that fails covers nothing: the preview asks instead.
        store.take(request).await.ok().flatten()
    }

    fn cloud_policy(&self) -> CloudPolicy {
        *self.cloud.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn budget_limit(&self) -> u64 {
        u64::from(self.cloud_policy().monthly_budget_usd) * MICRO_USD_PER_USD
    }

    fn spend_store(&self) -> Arc<dyn SpendStore> {
        Arc::clone(&self.spend.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// True when `cost` fits in what is left of this month's budget.
    async fn budget_allows(&self, cost: u64) -> bool {
        let limit = self.budget_limit();
        if limit == 0 {
            return false;
        }
        let month = month_of(self.clock.now_ms());
        match self.spend_store().spent(month).await {
            Ok(spent) => spent.checked_add(cost).is_some_and(|total| total <= limit),
            Err(_) => false,
        }
    }

    /// Adds `cost` to this month's spend, or refuses.
    async fn charge(&self, cost: u64) -> bool {
        let limit = self.budget_limit();
        if limit == 0 {
            return false;
        }
        let month = month_of(self.clock.now_ms());
        matches!(self.spend_store().reserve(month, cost, limit).await, Ok(true))
    }

    /// Updates the budget and approval mode from settings.
    pub fn set_cloud_policy(&self, monthly_budget_usd: u32, approval: CloudApproval) {
        *self.cloud.write().unwrap_or_else(PoisonError::into_inner) =
            CloudPolicy { monthly_budget_usd, approval };
    }

    /// Where monthly spend is kept. The default is in memory.
    pub fn set_spend_store(&self, store: Arc<dyn SpendStore>) {
        *self.spend.write().unwrap_or_else(PoisonError::into_inner) = store;
    }

    /// Where standing grants are kept. With none, every request previews.
    pub fn set_grant_store(&self, store: Option<Arc<dyn GrantStore>>) {
        *self.grants.write().unwrap_or_else(PoisonError::into_inner) = store;
    }

    /// Micro-dollars counted against this month's budget, and the budget.
    ///
    /// # Errors
    ///
    /// [`EgressError::Ledger`] when the spend store cannot be read.
    pub async fn budget_status(&self) -> Result<(u64, u64), EgressError> {
        let spent = self
            .spend_store()
            .spent(month_of(self.clock.now_ms()))
            .await
            .map_err(|_| EgressError::Ledger)?;
        Ok((spent, self.budget_limit()))
    }

    /// Follows previews as they are requested and resolved.
    #[must_use]
    pub fn subscribe_previews(&self) -> tokio::sync::broadcast::Receiver<PreviewEvent> {
        self.previews.subscribe()
    }

    /// A waiting preview.
    #[must_use]
    pub fn preview(&self, id: u64) -> Option<PreviewRequest> {
        self.previews.get(id)
    }

    /// Ids of the previews waiting, oldest first.
    #[must_use]
    pub fn pending_previews(&self) -> Vec<u64> {
        self.previews.pending()
    }

    /// A waiting preview as it would be with `removed` items taken out.
    ///
    /// # Errors
    ///
    /// [`EgressError::Preview`] for an unknown preview or item, or when
    /// nothing would be left.
    pub fn preview_without(&self, id: u64, removed: &[u32]) -> Result<PreviewRequest, EgressError> {
        self.previews.without(id, removed)
    }

    /// Approves a waiting preview without `removed` items. `payload_sha256`
    /// must be the hash of exactly the bytes the user saw for that choice.
    /// Audited.
    ///
    /// # Errors
    ///
    /// [`EgressError::Preview`] for an unknown preview or item;
    /// [`EgressError::Approval`] when the hash does not match.
    pub async fn approve_preview(
        &self,
        id: u64,
        removed: &[u32],
        payload_sha256: &str,
        admin: AdminAction,
    ) -> Result<(), EgressError> {
        let result = self.previews.approve(id, removed, payload_sha256);
        let label = if result.is_ok() { "ok" } else { "refused" };
        self.audit.record("egress.preview_approve", admin.actor_token_id, label).await;
        result
    }

    /// Cancels a waiting preview. Audited.
    ///
    /// # Errors
    ///
    /// [`EgressError::Preview`] for an unknown preview.
    pub async fn cancel_preview(&self, id: u64, admin: AdminAction) -> Result<(), EgressError> {
        let result = self.previews.cancel(id);
        let label = if result.is_ok() { "ok" } else { "refused" };
        self.audit.record("egress.preview_cancel", admin.actor_token_id, label).await;
        result
    }

    /// Every check that needs no network. `Err` carries the ledger outcome.
    #[allow(clippy::too_many_arguments)]
    fn admit(
        &self,
        purpose: Purpose,
        method: &Method,
        url: &Url,
        headers: &HeaderMap,
        body: &OutboundBody,
        data_classes: DataClasses,
        approval: &ApprovalToken,
    ) -> Result<(), (Outcome, EgressError)> {
        let status = self.status();
        if status.stopped {
            return Err((Outcome::RefusedStopped, EgressError::Stopped));
        }
        self.check_approval(purpose, method, body, data_classes, approval)?;
        if status.offline
            && (purpose.carries_user_content() || approval.initiator() == Initiator::Background)
        {
            return Err((Outcome::RefusedOffline, EgressError::Offline));
        }
        let allowed =
            self.hosts.read().unwrap_or_else(PoisonError::into_inner).request_allowed(purpose, url);
        if !allowed {
            return Err((Outcome::RefusedHost, EgressError::HostNotAllowed));
        }
        check_method(purpose, method)?;
        check_headers(purpose, headers)?;
        let limits = purpose.limits();
        if body.len() as u64 > limits.max_request_bytes {
            return Err((
                Outcome::RefusedRequest,
                EgressError::RequestRefused("the body is too large"),
            ));
        }
        let now = Instant::now();
        if !self.rate.try_take(purpose, now) {
            return Err((Outcome::RefusedRate, EgressError::RateLimited));
        }
        if !self.ceiling.try_reserve(body.len() as u64, now) {
            return Err((Outcome::RefusedCeiling, EgressError::Ceiling));
        }
        Ok(())
    }

    fn check_approval(
        &self,
        purpose: Purpose,
        method: &Method,
        body: &OutboundBody,
        data_classes: DataClasses,
        approval: &ApprovalToken,
    ) -> Result<(), (Outcome, EgressError)> {
        let refused = (Outcome::RefusedApproval, EgressError::Approval);
        // Seen once, refused forever, whatever happens next.
        if !self.used.lock().unwrap_or_else(PoisonError::into_inner).insert(approval.serial()) {
            return Err(refused);
        }
        if approval.payload_sha256() != &body.sha256() {
            return Err(refused);
        }
        match (purpose.carries_user_content(), approval.kind()) {
            // Downloads: system approval, no user content, no data classes.
            (false, ApprovalKind::System) => {
                if body.is_pipeline() || !data_classes.is_empty() {
                    return Err((
                        Outcome::RefusedRequest,
                        EgressError::RequestRefused("a download carries no user data"),
                    ));
                }
            }
            // User content: a preview or a grant, and a pipeline body with
            // its classes named (an empty body needs none).
            (true, ApprovalKind::Preview | ApprovalKind::Grant { .. }) => {
                // Audio is never previewed or granted: only a meeting opt-in
                // sends it (P2-14).
                if data_classes.contains(DataClasses::AUDIO) || body.audio_ms().is_some() {
                    return Err(refused);
                }
                if !body.is_empty() && (!body.is_pipeline() || data_classes.is_empty()) {
                    return Err((
                        Outcome::RefusedRequest,
                        EgressError::RequestRefused(
                            "the body did not come from the outbound pipeline",
                        ),
                    ));
                }
            }
            // A cloud account check (key validation, model list), for a
            // chat or a speech-to-text provider (P2-13, P2-14): a GET
            // with an empty body and no data class, so nothing of the user's
            // can be in it (P2-13).
            (true, ApprovalKind::System)
                if matches!(purpose, Purpose::CloudLlm { .. } | Purpose::CloudStt { .. })
                    && *method == Method::GET
                    && body.is_empty()
                    && !body.is_pipeline()
                    && data_classes.is_empty() => {}
            // Cloud speech-to-text for an opted-in meeting: a POST of an
            // audio body from the outbound pipeline, audio its only class,
            // to the provider the meeting chose (P2-14).
            (true, ApprovalKind::Meeting { meeting_id })
                if matches!(purpose, Purpose::CloudStt { provider_id }
                    if self.meeting_stt(meeting_id) == Some(provider_id))
                    && *method == Method::POST
                    && body.is_pipeline()
                    && body.audio_ms().is_some()
                    && data_classes == DataClasses::AUDIO => {}
            _ => return Err(refused),
        }
        Ok(())
    }

    async fn check_address(&self, url: &Url) -> Result<(), (Outcome, EgressError)> {
        let Some(host) = domain(url) else {
            return Err((Outcome::RefusedHost, EgressError::HostNotAllowed));
        };
        match self.gate.check(host).await {
            Ok(_) => Ok(()),
            // Through a proxy the proxy resolves the name; a local failure is
            // not a refusal. A private answer still is.
            Err(AddrRefusal::Unresolved) if self.gate.has_proxy() => Ok(()),
            Err(_) => Err((Outcome::RefusedAddress, EgressError::AddressRefused)),
        }
    }

    fn cancel_token(&self) -> CancellationToken {
        self.cancel.lock().unwrap_or_else(PoisonError::into_inner).child_token()
    }

    async fn send(
        &self,
        purpose: Purpose,
        method: Method,
        first: Url,
        mut headers: HeaderMap,
        body: Bytes,
        mut pending: PendingRecord,
    ) -> Result<Response, EgressError> {
        let limits = purpose.limits();
        let deadline = tokio::time::Instant::now() + limits.total / self.time_divisor;
        let cancel = self.cancel_token();
        let client = self.clients.get(purpose.class());
        let mut current = first.clone();
        let mut hops = 0_usize;
        loop {
            let sent_body = if body.is_empty() { 0 } else { body.len() as u64 };
            let mut builder = client
                .request(method.clone(), current.clone())
                .headers(headers.clone())
                .header(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
            if !body.is_empty() {
                builder = builder.body(body.clone());
            }
            let sent = tokio::select! {
                biased;
                () = cancel.cancelled() => Err((Outcome::Cancelled, EgressError::Cancelled, sent_body)),
                () = tokio::time::sleep_until(deadline) => Err((Outcome::Timeout, EgressError::Timeout, sent_body)),
                result = builder.send() => result.map_err(|err| {
                    let (outcome, error) = classify(&err);
                    (outcome, error, if err.is_connect() { 0 } else { sent_body })
                }),
            };
            let response = match sent {
                Ok(response) => response,
                Err((outcome, error, bytes_out)) => {
                    self.shared.record(pending.finish(outcome, bytes_out, 0)).await?;
                    return Err(error);
                }
            };
            let status = response.status();
            if status.is_redirection() {
                let next = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|location| current.join(location).ok());
                drop(response);
                let follow = matches!(method, Method::GET | Method::HEAD)
                    && hops < MAX_REDIRECTS
                    && next.as_ref().is_some_and(|next| {
                        self.hosts
                            .read()
                            .unwrap_or_else(PoisonError::into_inner)
                            .redirect_allowed(purpose, &first, next)
                    });
                let Some(next) = next.filter(|_| follow) else {
                    self.shared
                        .record(pending.finish(Outcome::RefusedRedirect, sent_body, 0))
                        .await?;
                    return Err(EgressError::Redirect);
                };
                self.shared.record(pending.finish(Outcome::Redirect, sent_body, 0)).await?;
                pending.ts = self.clock.now_ms();
                pending.host = host_label(&next);
                pending.private_gateway = self.gate.is_private_gateway(&pending.host);
                if let Err((outcome, error)) = self.check_address(&next).await {
                    self.shared.record(pending.finish(outcome, 0, 0)).await?;
                    return Err(error);
                }
                if domain(&next) != domain(&current) {
                    headers.remove(header::AUTHORIZATION);
                }
                current = next;
                hops += 1;
                continue;
            }
            let cap = limits.max_response_bytes;
            if response.content_length().is_some_and(|len| len > cap) {
                self.shared.record(pending.finish(Outcome::TooLarge, sent_body, 0)).await?;
                return Err(EgressError::TooLarge);
            }
            return Ok(Response {
                status,
                headers: response.headers().clone(),
                url: current,
                content_length: response.content_length(),
                body: Some(response),
                read: 0,
                cap,
                deadline,
                cancel,
                record: Some(pending.with_bytes_out(sent_body)),
                shared: Arc::clone(&self.shared),
            });
        }
    }
}

fn check_method(purpose: Purpose, method: &Method) -> Result<(), (Outcome, EgressError)> {
    let ok = match purpose.class() {
        PurposeClass::Models | PurposeClass::Updates => *method == Method::GET,
        PurposeClass::Cloud | PurposeClass::Lens => matches!(*method, Method::GET | Method::POST),
    };
    if ok {
        Ok(())
    } else {
        Err((Outcome::RefusedRequest, EgressError::RequestRefused("the method is not allowed")))
    }
}

fn check_headers(purpose: Purpose, headers: &HeaderMap) -> Result<(), (Outcome, EgressError)> {
    let refuse = |why| Err((Outcome::RefusedRequest, EgressError::RequestRefused(why)));
    if headers.len() > MAX_HEADERS {
        return refuse("too many headers");
    }
    let mut total = 0_usize;
    for (name, value) in headers {
        total += name.as_str().len() + value.len();
        if forbidden(name) {
            return refuse("a header is not allowed");
        }
        if !purpose.carries_user_content() && !DOWNLOAD_HEADERS.contains(&name.as_str()) {
            return refuse("a download sends no extra headers");
        }
    }
    if total > MAX_HEADER_BYTES {
        return refuse("the headers are too large");
    }
    Ok(())
}

fn forbidden(name: &HeaderName) -> bool {
    let name = name.as_str();
    FORBIDDEN_HEADERS.contains(&name) || name.starts_with("proxy-") || name.starts_with("sec-")
}

fn classify(err: &reqwest::Error) -> (Outcome, EgressError) {
    if err.is_timeout() {
        (Outcome::Timeout, EgressError::Timeout)
    } else if err.is_connect() {
        // A refused address at connect time (DNS rebinding) lands here too.
        (Outcome::NetworkError, EgressError::Network("could not connect"))
    } else {
        (Outcome::NetworkError, EgressError::Network("the request failed"))
    }
}

fn host_label(url: &Url) -> String {
    match url.host_str() {
        Some(host) if !host.is_empty() && host.len() <= crate::policy::MAX_HOST_LEN => {
            host.to_ascii_lowercase()
        }
        _ => "-".to_owned(),
    }
}

/// A ledger record waiting for its outcome.
#[derive(Clone)]
struct PendingRecord {
    ts: i64,
    purpose: String,
    host: String,
    data_classes: DataClasses,
    redactions: u32,
    pseudonyms: u32,
    payload_sha256: String,
    approval: String,
    private_gateway: bool,
    provider_id: Option<i64>,
    audio_ms: Option<u64>,
}

impl PendingRecord {
    fn finish(&self, outcome: Outcome, bytes_out: u64, bytes_in: u64) -> LedgerRecord {
        LedgerRecord {
            ts: self.ts,
            purpose: self.purpose.clone(),
            host: self.host.clone(),
            bytes_out,
            bytes_in,
            data_classes: self.data_classes.bits(),
            redaction_count: self.redactions,
            pseudonym_count: self.pseudonyms,
            payload_sha256: self.payload_sha256.clone(),
            approval: self.approval.clone(),
            outcome: outcome.label(),
            private_gateway: self.private_gateway,
            provider_id: self.provider_id,
            audio_ms: self.audio_ms,
        }
    }

    fn with_bytes_out(self, bytes_out: u64) -> SentRecord {
        SentRecord { pending: self, bytes_out }
    }
}

struct SentRecord {
    pending: PendingRecord,
    bytes_out: u64,
}

/// A response. Read the body with [`Self::chunk`] or [`Self::bytes`]; the
/// ledger record is written when the body ends, fails or is dropped.
pub struct Response {
    status: StatusCode,
    headers: HeaderMap,
    url: Url,
    content_length: Option<u64>,
    body: Option<reqwest::Response>,
    read: u64,
    cap: u64,
    deadline: tokio::time::Instant,
    cancel: CancellationToken,
    record: Option<SentRecord>,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Response")
            .field("status", &self.status)
            .field("read", &self.read)
            .finish_non_exhaustive()
    }
}

impl Response {
    /// The status code.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The response headers.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The URL of the last hop.
    #[must_use]
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// `Content-Length`, when the server sent it.
    #[must_use]
    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    /// The next piece of the body, or `None` at the end.
    ///
    /// # Errors
    ///
    /// [`EgressError::Cancelled`] (kill switch, shutdown),
    /// [`EgressError::Timeout`], [`EgressError::TooLarge`],
    /// [`EgressError::Network`], or [`EgressError::Ledger`] when the final
    /// record cannot be written.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, EgressError> {
        let Some(body) = self.body.as_mut() else {
            return Ok(None);
        };
        let next = tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err((Outcome::Cancelled, EgressError::Cancelled)),
            () = tokio::time::sleep_until(self.deadline) => Err((Outcome::Timeout, EgressError::Timeout)),
            chunk = body.chunk() => chunk.map_err(|err| classify(&err)),
        };
        match next {
            Ok(Some(bytes)) => {
                self.read = self.read.saturating_add(bytes.len() as u64);
                if self.read > self.cap {
                    self.finish(Outcome::TooLarge).await?;
                    return Err(EgressError::TooLarge);
                }
                Ok(Some(bytes))
            }
            Ok(None) => {
                let outcome = if self.status.is_success() {
                    Outcome::Ok
                } else {
                    Outcome::Http(self.status.as_u16())
                };
                self.finish(outcome).await?;
                Ok(None)
            }
            Err((outcome, error)) => {
                self.finish(outcome).await?;
                Err(error)
            }
        }
    }

    /// The whole body, at most the purpose's size limit.
    ///
    /// # Errors
    ///
    /// As [`Self::chunk`].
    pub async fn bytes(mut self) -> Result<Vec<u8>, EgressError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.chunk().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    async fn finish(&mut self, outcome: Outcome) -> Result<(), EgressError> {
        self.body = None;
        if let Some(sent) = self.record.take() {
            let record = sent.pending.finish(outcome, sent.bytes_out, self.read);
            self.shared.record(record).await?;
        }
        Ok(())
    }
}

impl Drop for Response {
    /// A body dropped before its end is `cancelled` in the ledger.
    fn drop(&mut self) {
        let Some(sent) = self.record.take() else {
            return;
        };
        let record = sent.pending.finish(Outcome::Cancelled, sent.bytes_out, self.read);
        let shared = Arc::clone(&self.shared);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = shared.record(record).await;
            });
        } else {
            tracing::error!("a dropped response could not be ledgered; stopping network activity");
            shared.halt();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_and_tracking_headers_are_refused() {
        let cloud = Purpose::CloudLlm { provider_id: 1 };
        for name in [
            "host",
            "cookie",
            "proxy-authorization",
            "x-forwarded-for",
            "user-agent",
            "sec-fetch-mode",
            "accept-encoding",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(HeaderName::from_static(name), HeaderValue::from_static("x"));
            assert!(check_headers(cloud, &headers).is_err(), "{name}");
        }
        let mut ok = HeaderMap::new();
        ok.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer k"));
        ok.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert!(check_headers(cloud, &ok).is_ok());
        assert!(
            check_headers(Purpose::ModelDownload, &ok).is_err(),
            "downloads carry no credentials"
        );
        let mut range = HeaderMap::new();
        range.insert(header::RANGE, HeaderValue::from_static("bytes=10-"));
        assert!(check_headers(Purpose::ModelDownload, &range).is_ok());
    }

    #[test]
    fn downloads_are_get_only() {
        assert!(check_method(Purpose::ModelDownload, &Method::GET).is_ok());
        assert!(check_method(Purpose::ModelDownload, &Method::POST).is_err());
        assert!(check_method(Purpose::UpdateCheck, &Method::PUT).is_err());
        assert!(check_method(Purpose::Lens { lens_id: 1 }, &Method::POST).is_ok());
        assert!(check_method(Purpose::Lens { lens_id: 1 }, &Method::DELETE).is_err());
    }
}
