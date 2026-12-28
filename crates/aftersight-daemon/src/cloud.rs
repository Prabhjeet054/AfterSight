//! The outbound pipeline's daemon side (P2-12, ADR 0047): standing grants
//! and the monthly spend in the database, the preview and grant routes, and
//! preview events on the websocket.
//!
//! - Grants live in `egress_grants`; each use is taken atomically by the DB
//!   writer, so a revocation applies to the next request.
//! - Spend lives in `cloud_spend`, one row per month.
//! - `cloud.monthly_budget_usd` and `cloud.approval` are copied into the
//!   broker at start and then every second, so a settings change applies
//!   without a restart.
//! - The pseudonym key is `KeyClass::Pseudonym`, derived from the master key
//!   when a request is built (P2-13); it is never stored or logged.

use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{
    CloudApprovalError, CloudApprovals, CloudBudget, GrantCreateRequest, GrantView, LiveEvent,
    PreviewItemView, PreviewView, SettingsHandle,
};
use aftersight_core::{Clock, TokenId};
use aftersight_db::{DbError, DbReader, DbWriter, GrantRow, GrantTake, GrantWrite, WriteError};
use aftersight_egress::{
    month_of, AdminAction, BoxFuture, EgressBroker, EgressError, GrantStore, GrantUse, LedgerError,
    PreviewEvent, PreviewRequest, SpendStore,
};
use tokio::sync::broadcast;

/// How often the broker's budget and approval mode follow the settings.
const POLICY_SYNC: Duration = Duration::from_secs(1);

/// Grants in `egress_grants`.
pub(crate) struct DbGrants(pub(crate) DbWriter);

impl GrantStore for DbGrants {
    fn take(&self, request: GrantUse) -> BoxFuture<'_, Result<Option<i64>, LedgerError>> {
        Box::pin(async move {
            self.0
                .take_grant(GrantTake {
                    purpose: request.purpose,
                    provider_id: request.provider_id,
                    data_classes: request.data_classes,
                    bytes: request.bytes,
                    now_ms: request.now_ms,
                })
                .await
                .map_err(|_| LedgerError)
        })
    }
}

/// Spend in `cloud_spend`.
pub(crate) struct DbSpend {
    pub(crate) writer: DbWriter,
    pub(crate) reader: DbReader,
}

impl SpendStore for DbSpend {
    fn reserve(
        &self,
        month: u32,
        micro_usd: u64,
        limit_micro_usd: u64,
    ) -> BoxFuture<'_, Result<bool, LedgerError>> {
        Box::pin(async move {
            self.writer
                .reserve_cloud_spend(month, micro_usd, limit_micro_usd)
                .await
                .map_err(|_| LedgerError)
        })
    }

    fn spent(&self, month: u32) -> BoxFuture<'_, Result<u64, LedgerError>> {
        Box::pin(async move { self.reader.cloud_spend(month).await.map_err(|_| LedgerError) })
    }
}

/// Gives the broker its stores and keeps its budget and approval mode in
/// step with the settings.
pub(crate) fn attach(
    broker: &Arc<EgressBroker>,
    writer: &DbWriter,
    reader: &DbReader,
    settings: SettingsHandle,
    events: broadcast::Sender<LiveEvent>,
) -> Vec<tokio::task::JoinHandle<()>> {
    broker.set_spend_store(Arc::new(DbSpend { writer: writer.clone(), reader: reader.clone() }));
    broker.set_grant_store(Some(Arc::new(DbGrants(writer.clone()))));
    let sync = {
        let broker = Arc::clone(broker);
        tokio::spawn(async move {
            loop {
                let cloud = settings.get().cloud;
                broker.set_cloud_policy(cloud.monthly_budget_usd, cloud.approval);
                tokio::time::sleep(POLICY_SYNC).await;
            }
        })
    };
    let forward = {
        let mut previews = broker.subscribe_previews();
        tokio::spawn(async move {
            loop {
                match previews.recv().await {
                    Ok(event) => {
                        let _ = events.send(live_event(event));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    };
    vec![sync, forward]
}

fn live_event(event: PreviewEvent) -> LiveEvent {
    match event {
        PreviewEvent::Requested { id } => LiveEvent::Preview { id, phase: "requested" },
        PreviewEvent::Resolved { id } => LiveEvent::Preview { id, phase: "resolved" },
    }
}

/// `/v1/previews/*`, `/v1/cloud/*` over the broker and the database.
pub(crate) struct BrokerCloud {
    pub(crate) broker: Arc<EgressBroker>,
    pub(crate) writer: DbWriter,
    pub(crate) reader: DbReader,
    pub(crate) clock: Arc<dyn Clock>,
}

fn wire(view: PreviewRequest) -> PreviewView {
    PreviewView {
        id: view.id,
        purpose: view.purpose,
        description: view.description,
        provider: view.provider,
        payload_text: view.payload_text,
        payload_sha256: view.payload_sha256,
        data_classes: view.data_classes,
        items: view
            .items
            .into_iter()
            .map(|item| PreviewItemView {
                id: item.id,
                kind: item.kind.to_owned(),
                bytes: item.bytes as u64,
                redactions: item.redactions,
                pseudonyms: u32::try_from(item.pseudonyms).unwrap_or(u32::MAX),
                data_classes: item.data_classes,
            })
            .collect(),
        redaction_count: view.redaction_count,
        pseudonym_count: view.pseudonym_count,
        size: view.size as u64,
        est_cost_micro_usd: view.est_cost_micro_usd,
        expires_at: view.expires_at_ms,
    }
}

fn grant_view(row: GrantRow) -> GrantView {
    GrantView {
        id: row.id,
        purpose: row.grant.purpose,
        provider_id: row.grant.provider_id,
        data_classes: row.grant.data_classes,
        max_requests: row.grant.max_requests,
        max_bytes: row.grant.max_bytes,
        used_requests: row.used_requests,
        used_bytes: row.used_bytes,
        created_at: row.grant.created_at,
        expires_at: row.grant.expires_at,
        revoked_at: row.revoked_at,
    }
}

fn preview_error(error: EgressError) -> CloudApprovalError {
    match error {
        EgressError::Approval => CloudApprovalError::Mismatch,
        _ => CloudApprovalError::Missing,
    }
}

fn write_error(error: WriteError) -> CloudApprovalError {
    match error {
        WriteError::Db(DbError::Invalid | DbError::Constraint) => {
            CloudApprovalError::Invalid("the grant is not valid or its provider is unknown")
        }
        _ => CloudApprovalError::Unavailable,
    }
}

fn admin(actor: Option<TokenId>) -> AdminAction {
    AdminAction { actor_token_id: actor.map(TokenId::as_raw) }
}

impl CloudApprovals for BrokerCloud {
    fn pending(&self) -> Vec<u64> {
        self.broker.pending_previews()
    }

    fn preview(&self, id: u64, removed: &[u32]) -> Result<PreviewView, CloudApprovalError> {
        if removed.is_empty() {
            return self.broker.preview(id).map(wire).ok_or(CloudApprovalError::Missing);
        }
        self.broker.preview_without(id, removed).map(wire).map_err(|_| {
            if self.broker.preview(id).is_some() {
                CloudApprovalError::Invalid("an item is unknown, or nothing would be left")
            } else {
                CloudApprovalError::Missing
            }
        })
    }

    fn approve(
        &self,
        id: u64,
        removed: Vec<u32>,
        payload_sha256: String,
        actor: Option<TokenId>,
    ) -> aftersight_api::CatalogFuture<'_, Result<(), CloudApprovalError>> {
        Box::pin(async move {
            self.broker
                .approve_preview(id, &removed, &payload_sha256, admin(actor))
                .await
                .map_err(preview_error)
        })
    }

    fn cancel(
        &self,
        id: u64,
        actor: Option<TokenId>,
    ) -> aftersight_api::CatalogFuture<'_, Result<(), CloudApprovalError>> {
        Box::pin(async move {
            self.broker.cancel_preview(id, admin(actor)).await.map_err(preview_error)
        })
    }

    fn grants(
        &self,
    ) -> aftersight_api::CatalogFuture<'_, Result<Vec<GrantView>, CloudApprovalError>> {
        Box::pin(async move {
            let rows =
                self.reader.egress_grants().await.map_err(|_| CloudApprovalError::Unavailable)?;
            Ok(rows.into_iter().map(grant_view).collect())
        })
    }

    fn create_grant(
        &self,
        request: GrantCreateRequest,
    ) -> aftersight_api::CatalogFuture<'_, Result<GrantView, CloudApprovalError>> {
        Box::pin(async move {
            let now = self.clock.now_ms();
            let write = GrantWrite {
                purpose: request.purpose,
                provider_id: request.provider_id,
                data_classes: request.data_classes,
                max_requests: request.max_requests,
                max_bytes: request.max_bytes,
                created_at: now,
                expires_at: now.saturating_add(request.expires_in_ms),
            };
            let id = self.writer.create_grant(write.clone()).await.map_err(write_error)?;
            Ok(grant_view(GrantRow {
                id,
                grant: write,
                used_requests: 0,
                used_bytes: 0,
                revoked_at: None,
            }))
        })
    }

    fn revoke_grant(
        &self,
        id: i64,
    ) -> aftersight_api::CatalogFuture<'_, Result<bool, CloudApprovalError>> {
        Box::pin(async move {
            let revoked =
                self.writer.revoke_grant(id, self.clock.now_ms()).await.map_err(write_error)?;
            if revoked {
                return Ok(true);
            }
            let rows =
                self.reader.egress_grants().await.map_err(|_| CloudApprovalError::Unavailable)?;
            if rows.iter().any(|row| row.id == id) {
                Ok(false)
            } else {
                Err(CloudApprovalError::Missing)
            }
        })
    }

    fn budget(&self) -> aftersight_api::CatalogFuture<'_, Result<CloudBudget, CloudApprovalError>> {
        Box::pin(async move {
            let (spent, limit) =
                self.broker.budget_status().await.map_err(|_| CloudApprovalError::Unavailable)?;
            Ok(CloudBudget {
                month: month_of(self.clock.now_ms()),
                spent_micro_usd: spent,
                limit_micro_usd: limit,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use aftersight_api::{CloudApprovals, GrantCreateRequest, LiveEvent, SettingsHandle};
    use aftersight_config::{CloudApproval, Settings};
    use aftersight_core::{Metrics, SystemClock, TestClock};
    use aftersight_crypto::{derive_key, KeyClass, MasterKey};
    use aftersight_db::{CaptureDb, CloudProviderWrite, NopMediaCleanup, WriterSecrets};
    use aftersight_egress::{
        CloudKind, CloudRequest, EgressConfig, EgressError, HeaderMap, Purpose, Url,
    };
    use aftersight_models_testkit::{FileRoute, Route, TestHost};
    use aftersight_scrub::outbound::{
        ContextSource, JsonFormat, OutboundPayload, OutboundPayloadBuilder, OutboundPolicy,
        PseudonymKey,
    };
    use tokio::sync::broadcast;

    use super::BrokerCloud;
    use crate::egress::{DbAudit, DbLedger};

    const URL: &str = "https://api.provider.test/v1/messages";

    fn open(dir: &std::path::Path, master: &MasterKey) -> CaptureDb {
        let key = |class| derive_key(master, class, b"").expect("key class");
        CaptureDb::open(
            dir,
            &key(KeyClass::Db),
            WriterSecrets {
                media_root: key(KeyClass::MediaRoot),
                audio_root: key(KeyClass::AudioRoot),
                audit_key: key(KeyClass::Audit),
            },
            Arc::new(NopMediaCleanup),
            "0.3.0-cloud",
            &TestClock::new(1_000),
            Arc::new(Metrics::new()),
            1,
        )
        .expect("open")
    }

    fn payload(master: &MasterKey, text: &str) -> OutboundPayload {
        let key = derive_key(master, KeyClass::Pseudonym, b"").expect("key class");
        let key = key.with_key(|bytes| PseudonymKey::new(*bytes));
        let mut builder = OutboundPayloadBuilder::new(
            OutboundPolicy { pseudonymize: true, ..OutboundPolicy::default() },
            &key,
            [5; 16],
        );
        builder
            .add(ContextSource::Frame {
                frame_id: 1,
                bundle_id: None,
                url: None,
                text: text.to_owned(),
            })
            .expect("allowed");
        builder.build(Arc::new(JsonFormat)).expect("payload").0
    }

    fn request(provider_id: i64, payload: OutboundPayload) -> CloudRequest {
        CloudRequest {
            purpose: Purpose::CloudLlm { provider_id },
            description: "Answer a chat question".to_owned(),
            provider: "Test provider".to_owned(),
            url: Url::parse(URL).expect("url"),
            headers: HeaderMap::new(),
            payload,
            est_cost_micro_usd: 2_500,
        }
    }

    async fn next_preview(events: &mut broadcast::Receiver<LiveEvent>) -> u64 {
        loop {
            if let LiveEvent::Preview { id, phase: "requested" } =
                tokio::time::timeout(Duration::from_secs(5), events.recv())
                    .await
                    .expect("event")
                    .expect("open")
            {
                return id;
            }
        }
    }

    /// TP2-12 items 4 to 6 against the real database: grant uses are taken
    /// in `egress_grants` and ledgered as `grant:<id>`, the fourth request
    /// asks through a websocket preview event, a revoked grant covers
    /// nothing on the next request, spend lands in `cloud_spend`, and a
    /// budget of 0 (applied from settings within a second) refuses with the
    /// budget code.
    // One scenario end to end; splitting it would rebuild the database rig
    // for each step.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn grants_previews_and_the_budget_against_the_database() {
        let dir = tempfile::tempdir().expect("dir");
        let master = MasterKey::generate().expect("rng");
        let db = open(dir.path(), &master);
        let host = TestHost::start().await;
        host.route(URL, Route::File(FileRoute::new(b"{}".to_vec())));
        let broker = host.broker_with(
            EgressConfig { offline: false, ..EgressConfig::default() },
            Arc::new(DbLedger(db.writer().clone())),
            Arc::new(DbAudit { writer: db.writer().clone(), clock: Arc::new(SystemClock) }),
        );
        let provider = db
            .writer()
            .insert_cloud_provider(CloudProviderWrite {
                kind: "anthropic".to_owned(),
                base_url: "https://api.provider.test/v1".to_owned(),
                model: Some("model-x".to_owned()),
                secret_ref: "cloud.anthropic".to_owned(),
                enabled: true,
                created_at: 1_000,
                private_gateway: false,
                auth_header: "bearer".to_owned(),
            })
            .await
            .expect("provider");
        broker
            .set_cloud_endpoint(
                CloudKind::Llm,
                provider,
                &Url::parse("https://api.provider.test/v1").expect("url"),
            )
            .expect("endpoint");
        let mut settings = Settings::default();
        settings.cloud.monthly_budget_usd = 1;
        settings.cloud.approval = CloudApproval::Grant;
        let handle = SettingsHandle::memory(settings.clone());
        let (events, mut live) = broadcast::channel(64);
        let _tasks = super::attach(&broker, db.writer(), db.reader(), handle.clone(), events);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let cloud = BrokerCloud {
            broker: Arc::clone(&broker),
            writer: db.writer().clone(),
            reader: db.reader().clone(),
            clock: Arc::new(SystemClock),
        };
        let grant = cloud
            .create_grant(GrantCreateRequest {
                purpose: "cloud_llm".to_owned(),
                provider_id: Some(provider),
                data_classes: 1,
                max_requests: 3,
                max_bytes: 1 << 20,
                expires_in_ms: 86_400_000,
            })
            .await
            .expect("grant");

        for index in 0..3 {
            broker
                .send_payload(request(provider, payload(&master, &format!("covered {index}"))))
                .await
                .expect("granted")
                .bytes()
                .await
                .expect("read");
        }
        let sender = Arc::clone(&broker);
        let fourth_payload = payload(&master, "the fourth");
        let fourth = tokio::spawn(async move {
            match sender.send_payload(request(provider, fourth_payload)).await {
                Ok(response) => response.bytes().await.map(|_| ()),
                Err(error) => Err(error),
            }
        });
        let id = next_preview(&mut live).await;
        let shown = cloud.preview(id, &[]).expect("preview");
        cloud.approve(id, Vec::new(), shown.payload_sha256.clone(), None).await.expect("approve");
        fourth.await.expect("task").expect("sent");
        assert_eq!(
            host.seen().last().and_then(|seen| seen.body_sha256.clone()),
            Some(shown.payload_sha256)
        );

        let second = cloud
            .create_grant(GrantCreateRequest {
                purpose: "cloud_llm".to_owned(),
                provider_id: Some(provider),
                data_classes: 1,
                max_requests: 10,
                max_bytes: 1 << 20,
                expires_in_ms: 86_400_000,
            })
            .await
            .expect("grant");
        assert!(cloud.revoke_grant(second.id).await.expect("revoke"));
        let revoked_at = Instant::now();
        let sender = Arc::clone(&broker);
        let after_revoke = payload(&master, "after the revoke");
        let next = tokio::spawn(async move {
            sender.send_payload(request(provider, after_revoke)).await.map(|_| ())
        });
        let id = next_preview(&mut live).await;
        assert!(
            revoked_at.elapsed() < Duration::from_secs(1),
            "the revoked grant was refused within 1 s"
        );
        cloud.cancel(id, None).await.expect("cancel");
        assert_eq!(next.await.expect("task"), Err(EgressError::Preview));

        let rows = db.reader().egress_ledger(i64::MIN, i64::MAX, None, 100).await.expect("rows");
        let summary: Vec<(Option<String>, String)> =
            rows.iter().map(|row| (row.row.approval.clone(), row.row.outcome.clone())).collect();
        let granted = Some(format!("grant:{}", grant.id));
        assert_eq!(
            summary,
            [
                (granted.clone(), "ok".to_owned()),
                (granted.clone(), "ok".to_owned()),
                (granted, "ok".to_owned()),
                (Some("preview".to_owned()), "ok".to_owned()),
                (Some("preview".to_owned()), "refused_preview".to_owned()),
            ]
        );
        assert_eq!(db.writer().verify_egress_chain().await.expect("verify"), None);
        let grants = cloud.grants().await.expect("grants");
        assert_eq!((grants[0].used_requests, grants[1].used_requests), (3, 0));
        assert!(grants[1].revoked_at.is_some());
        let budget = cloud.budget().await.expect("budget");
        assert_eq!((budget.spent_micro_usd, budget.limit_micro_usd), (4 * 2_500, 1_000_000));

        settings.cloud.monthly_budget_usd = 0;
        handle.replace(settings).expect("settings");
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        let refused = broker
            .send_payload(request(provider, payload(&master, "x")))
            .await
            .expect_err("refused");
        assert_eq!(refused.code(), "AS-EGRESS-017");
        let rows = db.reader().egress_ledger(i64::MIN, i64::MAX, None, 100).await.expect("rows");
        assert_eq!(rows.last().expect("row").row.outcome, "refused_budget");
    }
}
