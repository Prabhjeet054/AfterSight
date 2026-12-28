//! The daemon's egress broker (P2-11, ADR 0046): built once at start, shared
//! by the model store and the update shim. The ledger goes to
//! `egress_ledger` and admin actions to `audit_log`, both through the DB
//! writer and HMAC-chained under the audit key.

use std::path::Path;
use std::sync::Arc;

use aftersight_config::Settings;
use aftersight_core::{Clock, TokenId};
use aftersight_db::{DbWriter, EgressLedgerWrite};
use aftersight_egress::{
    AdminAudit, BoxFuture, EgressBroker, EgressConfig, LedgerError, LedgerRecord, LedgerSink,
    ProxyConfig, ProxyCredentials,
};
use aftersight_models::{FetchResponse, ModelError, Transport};
use aftersight_secrets::SecretStore;
use secrecy::ExposeSecret;

/// `secrets.db` entry with the proxy user name (`settings.egress.proxy`).
pub(crate) const PROXY_USER_SECRET: &str = "egress.proxy.username";
/// `secrets.db` entry with the proxy password.
pub(crate) const PROXY_PASSWORD_SECRET: &str = "egress.proxy.password";
/// In the data directory: present while "Stop all network activity" is in force.
pub(crate) const STOP_MARKER: &str = "egress-stopped";

/// Ledger records into `egress_ledger`.
pub(crate) struct DbLedger(pub(crate) DbWriter);

impl LedgerSink for DbLedger {
    fn append(&self, record: LedgerRecord) -> BoxFuture<'_, Result<(), LedgerError>> {
        Box::pin(async move {
            let row = EgressLedgerWrite {
                ts: record.ts,
                purpose: record.purpose,
                host: record.host,
                bytes_out: record.bytes_out,
                bytes_in: record.bytes_in,
                data_classes: record.data_classes,
                redaction_count: record.redaction_count,
                pseudonym_count: record.pseudonym_count,
                payload_sha256: Some(record.payload_sha256),
                approval: Some(record.approval),
                outcome: record.outcome,
                private_gateway: record.private_gateway,
                provider_id: record.provider_id,
                audio_ms: record.audio_ms,
            };
            self.0.append_egress_ledger(row).await.map(|_| ()).map_err(|_| LedgerError)
        })
    }
}

/// Offline mode and kill switch changes into `audit_log`.
pub(crate) struct DbAudit {
    pub(crate) writer: DbWriter,
    pub(crate) clock: Arc<dyn Clock>,
}

impl AdminAudit for DbAudit {
    fn record<'a>(
        &'a self,
        action: &'a str,
        actor: Option<i64>,
        result: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let appended = self
                .writer
                .append_chained_audit(
                    self.clock.now_ms(),
                    actor.map(TokenId::from_raw),
                    action,
                    None,
                    result,
                )
                .await;
            if appended.is_err() {
                tracing::warn!(action, "an egress admin action could not be audited");
            }
        })
    }
}

/// The proxy credentials from `secrets.db`, when both entries exist.
pub(crate) fn proxy_credentials(secrets: &SecretStore) -> Option<ProxyCredentials> {
    let username = secrets.get(PROXY_USER_SECRET).ok()??;
    let password = secrets.get(PROXY_PASSWORD_SECRET).ok()??;
    Some(ProxyCredentials { username: username.expose_secret().to_owned(), password })
}

/// Builds the broker from the settings. `None` when TLS or the proxy cannot
/// be set up: nothing can then leave the device, and model downloads say so,
/// but capture and installed models keep working.
pub(crate) fn build_broker(
    settings: &Settings,
    data_dir: &Path,
    writer: &DbWriter,
    clock: Arc<dyn Clock>,
    credentials: Option<ProxyCredentials>,
) -> Option<Arc<EgressBroker>> {
    let proxy = match ProxyConfig::from_settings(&settings.egress.proxy, credentials) {
        Ok(proxy) => proxy,
        Err(err) => {
            tracing::warn!(code = err.code(), "the egress proxy setting is unusable; no network");
            return None;
        }
    };
    let config = EgressConfig {
        offline: settings.egress.offline_mode,
        proxy,
        max_bytes_per_hour: settings.egress.max_bytes_per_hour,
        stop_marker: Some(data_dir.join(STOP_MARKER)),
        monthly_budget_usd: settings.cloud.monthly_budget_usd,
        approval: settings.cloud.approval,
    };
    let ledger = Arc::new(DbLedger(writer.clone()));
    let audit = Arc::new(DbAudit { writer: writer.clone(), clock: Arc::clone(&clock) });
    match EgressBroker::new(config, ledger, audit, clock) {
        Ok(broker) => {
            let status = broker.status();
            tracing::info!(
                offline = status.offline,
                stopped = status.stopped,
                "egress broker ready"
            );
            Some(Arc::new(broker))
        }
        Err(err) => {
            tracing::warn!(code = err.code(), "the egress broker could not start; no network");
            None
        }
    }
}

/// Offline mode and the kill switch behind `/v1/egress/*` and the tray.
pub(crate) struct BrokerControl(pub(crate) Arc<EgressBroker>);

fn wire(status: aftersight_egress::EgressStatus) -> aftersight_api::EgressState {
    aftersight_api::EgressState { offline: status.offline, stopped: status.stopped }
}

impl aftersight_api::EgressControl for BrokerControl {
    fn status(&self) -> aftersight_api::EgressState {
        wire(self.0.status())
    }

    fn set_offline(
        &self,
        on: bool,
        actor: Option<aftersight_core::TokenId>,
    ) -> aftersight_api::CatalogFuture<
        '_,
        Result<aftersight_api::EgressState, aftersight_api::EgressControlError>,
    > {
        Box::pin(async move {
            let admin = aftersight_egress::AdminAction {
                actor_token_id: actor.map(aftersight_core::TokenId::as_raw),
            };
            let refused = |err: aftersight_egress::EgressError| {
                aftersight_api::EgressControlError { message: err.message() }
            };
            if !on && self.0.status().stopped {
                self.0.clear_stop(admin).await.map_err(refused)?;
            }
            self.0.set_offline(on, Some(admin)).await.map_err(refused)?;
            Ok(wire(self.0.status()))
        })
    }

    fn panic_stop(
        &self,
        actor: Option<aftersight_core::TokenId>,
    ) -> aftersight_api::CatalogFuture<'_, aftersight_api::EgressState> {
        Box::pin(async move {
            self.0.panic_stop(actor.map(aftersight_core::TokenId::as_raw)).await;
            wire(self.0.status())
        })
    }
}

/// The update shim behind `POST /v1/update/manifest` and `/v1/update/package`:
/// user-started `UpdateCheck` requests (the app calls them only when the user
/// clicks "Check for updates" or "Install"), allowed while Offline mode is on.
pub(crate) struct BrokerUpdates(pub(crate) Arc<EgressBroker>);

fn update_error(err: aftersight_egress::EgressError) -> aftersight_api::UpdateFetchError {
    aftersight_api::UpdateFetchError { code: err.code(), message: err.message() }
}

impl BrokerUpdates {
    async fn fetch(
        &self,
        url: &aftersight_egress::Url,
        max: usize,
    ) -> Result<Vec<u8>, aftersight_api::UpdateFetchError> {
        let mut response = self
            .0
            .update_fetch(url, aftersight_egress::Initiator::User)
            .await
            .map_err(update_error)?;
        if !response.status().is_success() {
            // Read to the end so the ledger records the status.
            while response.chunk().await.map_err(update_error)?.is_some() {}
            return Err(aftersight_api::UpdateFetchError {
                code: "AS-EGRESS-013",
                message: "the release server refused the request",
            });
        }
        let mut out = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(update_error)? {
            if out.len() + chunk.len() > max {
                return Err(update_error(aftersight_egress::EgressError::TooLarge));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
}

impl aftersight_api::UpdateSource for BrokerUpdates {
    fn manifest(
        &self,
    ) -> aftersight_api::CatalogFuture<'_, Result<Vec<u8>, aftersight_api::UpdateFetchError>> {
        Box::pin(async move {
            let url = aftersight_egress::Url::parse(aftersight_api::UPDATE_MANIFEST_URL)
                .map_err(|_| update_error(aftersight_egress::EgressError::HostNotAllowed))?;
            self.fetch(&url, aftersight_api::MAX_UPDATE_MANIFEST_BYTES).await
        })
    }

    fn package(
        &self,
        url: String,
    ) -> aftersight_api::CatalogFuture<'_, Result<Vec<u8>, aftersight_api::UpdateFetchError>> {
        Box::pin(async move {
            let url = aftersight_egress::Url::parse(&url)
                .map_err(|_| update_error(aftersight_egress::EgressError::HostNotAllowed))?;
            let max = usize::try_from(
                aftersight_egress::Purpose::UpdateCheck.limits().max_response_bytes,
            )
            .unwrap_or(usize::MAX);
            self.fetch(&url, max).await
        })
    }
}

/// The model store's transport: the broker, or a refusal when it did not start.
pub(crate) fn model_transport(broker: Option<&Arc<EgressBroker>>) -> Arc<dyn Transport> {
    match broker {
        Some(broker) => Arc::new(aftersight_models::BrokerTransport::new(Arc::clone(broker))),
        None => Arc::new(NoNetwork),
    }
}

/// Refuses every download: the egress broker did not start.
struct NoNetwork;

impl Transport for NoNetwork {
    fn fetch<'a>(
        &'a self,
        _url: &'a aftersight_egress::Url,
        _offset: u64,
    ) -> aftersight_models::BoxFuture<'a, Result<FetchResponse, ModelError>> {
        Box::pin(async { Err(ModelError::Network("the network path is unavailable")) })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use aftersight_core::{Metrics, SystemClock, TestClock};
    use aftersight_crypto::{derive_key, KeyClass, MasterKey};
    use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets};
    use aftersight_egress::{EgressConfig, Initiator, Url};
    use aftersight_models_testkit::{FileRoute, Route, TestHost};

    use super::{DbAudit, DbLedger};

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
            "0.3.0-egress",
            &TestClock::new(1_000),
            Arc::new(Metrics::new()),
            1,
        )
        .expect("open")
    }

    /// The daemon's broker writes one chained `egress_ledger` row per request
    /// and audits Offline mode changes in `audit_log`.
    #[tokio::test]
    async fn requests_are_ledgered_in_the_database_and_admin_actions_audited() {
        let dir = tempfile::tempdir().expect("dir");
        let master = MasterKey::generate().expect("rng");
        let db = open(dir.path(), &master);
        let host = TestHost::start().await;
        host.route(
            "https://huggingface.co/o/r/resolve/abc/m.onnx",
            Route::File(FileRoute::new(b"model".to_vec())),
        );
        let broker = host.broker_with(
            EgressConfig::default(),
            Arc::new(DbLedger(db.writer().clone())),
            Arc::new(DbAudit { writer: db.writer().clone(), clock: Arc::new(SystemClock) }),
        );
        let url = Url::parse("https://huggingface.co/o/r/resolve/abc/m.onnx").expect("url");
        for _ in 0..3 {
            let response = broker.model_download(&url, 0, Initiator::User).await.expect("download");
            assert_eq!(response.bytes().await.expect("body"), b"model");
        }
        let refused = broker.model_download(&url, 0, Initiator::Background).await;
        assert!(refused.is_err(), "Offline mode refuses a background download");
        assert!(broker.set_offline(false, None).await.is_err(), "not without admin");

        let rows = db.reader().egress_ledger(i64::MIN, i64::MAX, None, 100).await.expect("rows");
        let outcomes: Vec<_> = rows.iter().map(|row| row.row.outcome.as_str()).collect();
        assert_eq!(outcomes, ["ok", "ok", "ok", "refused_offline"]);
        assert!(rows.iter().all(|row| row.row.purpose == "model_download"
            && row.row.host == "huggingface.co"
            && row.row.approval.as_deref() == Some("system")));
        assert_eq!(rows[0].row.bytes_in, 5);
        assert_eq!(db.writer().verify_egress_chain().await.expect("verify"), None);
        let audit = db.reader().audit_log().await.expect("audit");
        assert!(audit
            .iter()
            .any(|row| row.action == "egress.offline_off" && row.result == "refused"));
        assert_eq!(db.writer().verify_audit_chain().await.expect("verify"), None);
    }

    /// The update shim fetches the fixed manifest and a GitHub-hosted package
    /// through the broker, follows GitHub's CDN redirect, and refuses any
    /// other host. Same hosts as the Phase 0 updater.
    #[tokio::test]
    async fn the_update_shim_fetches_only_from_the_updater_host() {
        use aftersight_api::UpdateSource;

        let host = TestHost::start().await;
        host.route(
            aftersight_api::UPDATE_MANIFEST_URL,
            Route::File(FileRoute::new(br#"{"version":"9.9.9"}"#.to_vec())),
        );
        host.route(
            "https://github.com/o/r/releases/download/v9.9.9/Aftersight.app.tar.gz",
            Route::Redirect("https://release-assets.githubusercontent.com/a/1?sig=x".to_owned()),
        );
        host.route(
            "https://release-assets.githubusercontent.com/a/1?sig=x",
            Route::File(FileRoute::new(b"package".to_vec())),
        );
        host.route(
            "https://huggingface.co/o/r/resolve/abc/pkg.tar.gz",
            Route::File(FileRoute::new(b"nope".to_vec())),
        );
        let updates = super::BrokerUpdates(host.broker());

        assert_eq!(updates.manifest().await.expect("manifest"), br#"{"version":"9.9.9"}"#);
        let package = updates
            .package(
                "https://github.com/o/r/releases/download/v9.9.9/Aftersight.app.tar.gz".to_owned(),
            )
            .await
            .expect("package");
        assert_eq!(package, b"package");
        let refused =
            updates.package("https://huggingface.co/o/r/resolve/abc/pkg.tar.gz".to_owned()).await;
        assert_eq!(refused.expect_err("other host").code, "AS-EGRESS-003");

        let ledger = host.ledger();
        let outcomes: Vec<_> = ledger
            .iter()
            .map(|record| (record.purpose.as_str(), record.host.as_str(), record.outcome.as_str()))
            .collect();
        assert_eq!(
            outcomes,
            [
                ("update_check", "github.com", "ok"),
                ("update_check", "github.com", "redirect"),
                ("update_check", "release-assets.githubusercontent.com", "ok"),
                ("update_check", "huggingface.co", "refused_host"),
            ]
        );
        assert!(host.seen().iter().all(|seen| seen.host != "huggingface.co"));
    }

    fn data_files(dir: &std::path::Path) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).expect("dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(data_files(&path));
            } else if let Ok(bytes) = std::fs::read(&path) {
                out.push(bytes);
            }
        }
        out
    }

    /// TP2-11 item 5, against the real database: 100 cloud requests make 100
    /// chained `egress_ledger` rows, each row's SHA-256 is what the server
    /// received, and after a checkpoint no file under the data directory and
    /// no row field holds a payload byte string or the URL path.
    #[tokio::test]
    async fn a_hundred_requests_make_a_hundred_verified_rows_without_the_payload() {
        use aftersight_egress::{
            testing, CloudKind, DataClasses, EgressRequest, HeaderMap, Method, Purpose,
        };

        let dir = tempfile::tempdir().expect("dir");
        let master = MasterKey::generate().expect("rng");
        let db = open(dir.path(), &master);
        let host = TestHost::start().await;
        let url = Url::parse("https://api.provider.test/v1/secret-path-canary").expect("url");
        host.route(url.as_str(), Route::File(FileRoute::new(b"{}".to_vec())));
        let broker = host.broker_with(
            EgressConfig { monthly_budget_usd: 1, ..EgressConfig::default() },
            Arc::new(DbLedger(db.writer().clone())),
            Arc::new(DbAudit { writer: db.writer().clone(), clock: Arc::new(SystemClock) }),
        );
        broker
            .set_cloud_endpoint(
                CloudKind::Stt,
                1,
                &Url::parse("https://api.provider.test/").expect("base"),
            )
            .expect("endpoint");
        broker
            .set_offline(false, Some(aftersight_egress::AdminAction { actor_token_id: Some(1) }))
            .await
            .expect("offline off");

        let mut sent = Vec::new();
        for index in 0..100 {
            let canary = format!("PAYLOAD-CANARY-{index:03}-spoken words about the merger");
            let body = testing::pipeline_body(canary.clone().into_bytes(), 2, 1);
            let approval = testing::preview_token(&body);
            let response = broker
                .request(EgressRequest {
                    purpose: Purpose::CloudStt { provider_id: 1 },
                    method: Method::POST,
                    url: url.clone(),
                    headers: HeaderMap::new(),
                    body,
                    data_classes: DataClasses::AUDIO_TRANSCRIPT,
                    approval,
                })
                .await
                .expect("request");
            assert_eq!(response.bytes().await.expect("body"), b"{}");
            sent.push(canary);
        }

        let rows = db.reader().egress_ledger(i64::MIN, i64::MAX, None, 1000).await.expect("rows");
        assert_eq!(rows.len(), 100);
        assert_eq!(db.writer().verify_egress_chain().await.expect("verify"), None);
        let mut ledger: Vec<String> =
            rows.iter().map(|row| row.row.payload_sha256.clone().expect("sha")).collect();
        let mut received: Vec<String> =
            host.seen().into_iter().map(|seen| seen.body_sha256.expect("body")).collect();
        ledger.sort();
        received.sort();
        assert_eq!(ledger, received, "the ledger hash is the hash of the bytes the server got");
        for row in &rows {
            assert_eq!(
                (row.row.purpose.as_str(), row.row.host.as_str(), row.row.outcome.as_str()),
                ("cloud_stt", "api.provider.test", "ok")
            );
            assert_eq!((row.row.redaction_count, row.row.pseudonym_count), (2, 1));
            assert_eq!(row.row.approval.as_deref(), Some("preview"));
            assert_eq!(row.row.data_classes, DataClasses::AUDIO_TRANSCRIPT.bits());
            let fields = format!("{:?}", row.row);
            assert!(!fields.contains("CANARY") && !fields.contains("secret-path"), "{fields}");
        }

        db.writer().flush_and_checkpoint().await.expect("checkpoint");
        drop(broker);
        drop(db);
        let files = data_files(dir.path());
        assert!(files.len() > 1, "{} files", files.len());
        for needle in sent
            .iter()
            .map(String::as_bytes)
            .chain([b"PAYLOAD-CANARY".as_slice(), b"secret-path-canary".as_slice()])
        {
            for file in &files {
                assert!(
                    !file.windows(needle.len()).any(|window| window == needle),
                    "a payload or URL path is in a database file"
                );
            }
        }
    }

    /// The controls behind `/v1/egress/*` and the tray: panic stop sets the
    /// kill switch and Offline mode; turning Offline mode off clears both,
    /// and each step is audited with the admin token.
    #[tokio::test]
    async fn the_controls_stop_and_resume_and_are_audited() {
        use aftersight_api::EgressControl;

        let dir = tempfile::tempdir().expect("dir");
        let master = MasterKey::generate().expect("rng");
        let db = open(dir.path(), &master);
        let host = TestHost::start().await;
        let broker = host.broker_with(
            EgressConfig {
                stop_marker: Some(dir.path().join(super::STOP_MARKER)),
                ..EgressConfig::default()
            },
            Arc::new(DbLedger(db.writer().clone())),
            Arc::new(DbAudit { writer: db.writer().clone(), clock: Arc::new(SystemClock) }),
        );
        let control = super::BrokerControl(Arc::clone(&broker));
        let token_key = derive_key(&master, KeyClass::TokenHmac, b"").expect("key class");
        let issued = aftersight_api::issue_token(
            db.writer(),
            &token_key,
            &SystemClock,
            "desktop",
            aftersight_api::Scope::Admin,
        )
        .await
        .expect("token");
        let admin = Some(issued.id);
        assert_eq!(control.status(), aftersight_api::EgressState { offline: true, stopped: false });

        let stopped = control.panic_stop(admin).await;
        assert_eq!(stopped, aftersight_api::EgressState { offline: true, stopped: true });
        assert!(dir.path().join(super::STOP_MARKER).exists(), "survives a restart");
        let url = Url::parse("https://huggingface.co/o/r/resolve/abc/m.onnx").expect("url");
        assert!(broker.model_download(&url, 0, Initiator::User).await.is_err());

        let resumed = control.set_offline(false, admin).await.expect("resume");
        assert_eq!(resumed, aftersight_api::EgressState { offline: false, stopped: false });
        assert!(!dir.path().join(super::STOP_MARKER).exists());
        let back = control.set_offline(true, admin).await.expect("offline on");
        assert_eq!(back, aftersight_api::EgressState { offline: true, stopped: false });

        let audit = db.reader().audit_log().await.expect("audit");
        let actions: Vec<_> = audit
            .iter()
            .filter(|row| row.action.starts_with("egress."))
            .inspect(|row| assert_eq!(row.actor_token_id, admin, "{}", row.action))
            .map(|row| (row.action.as_str(), row.result.as_str()))
            .collect();
        assert_eq!(
            actions,
            [
                ("egress.panic_stop", "ok"),
                ("egress.stop_cleared", "ok"),
                ("egress.offline_off", "ok"),
                ("egress.offline_on", "ok"),
            ]
        );
        assert_eq!(db.writer().verify_audit_chain().await.expect("verify"), None);
    }
}
