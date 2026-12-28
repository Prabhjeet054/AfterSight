//! The broker against a local HTTPS server (test CA injected only here).
//! Unit tests, so they can mint preview tokens and pipeline bodies, which no
//! code outside this crate can.

#![allow(clippy::too_many_lines)]

use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::SystemClock;
use http::{HeaderMap, HeaderValue, Method};
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use url::Url;

use crate::approval::{ApprovalToken, Initiator};
use crate::body::{DataClasses, OutboundBody, PipelinePayload};
use crate::broker::{
    AdminAction, CloudKind, EgressBroker, EgressConfig, EgressRequest, MemoryAudit, TestNetwork,
};
use crate::error::EgressError;
use crate::ledger::{hex, LedgerRecord, MemoryLedger};
use crate::purpose::Purpose;
use crate::resolve::{BoxFuture, Resolver};
use crate::transport::{ProxyConfig, ProxyCredentials};

#[path = "../tests/support/server.rs"]
pub(crate) mod server;

use server::{Route, TestProxy, TestServer};

const HOSTS: &[&str] = &[
    "huggingface.co",
    "cdn-lfs.hf.co",
    "github.com",
    "release-assets.githubusercontent.com",
    "api.provider.test",
    "other.provider.test",
    "lens.example.test",
    "evil.example",
];

const PROVIDER: i64 = 7;
const LENS: i64 = 3;

/// Names that are not pinned resolve here: one private, one loopback.
struct Dns;

impl Resolver for Dns {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        let answer = match host {
            "internal.test" => Ok(vec!["10.0.0.5".parse().expect("ip")]),
            "loop.test" => Ok(vec!["127.0.0.1".parse().expect("ip")]),
            _ => Err(io::Error::other("nxdomain")),
        };
        Box::pin(async move { answer })
    }
}

struct Rig {
    server: TestServer,
    broker: EgressBroker,
    ledger: Arc<MemoryLedger>,
    audit: Arc<MemoryAudit>,
}

async fn rig(config: EgressConfig) -> Rig {
    let server = TestServer::start(HOSTS).await;
    let ledger = Arc::new(MemoryLedger::new());
    let audit = Arc::new(MemoryAudit::default());
    let test = TestNetwork {
        ca_der: server.ca_der.clone(),
        pins: HOSTS.iter().map(|host| ((*host).to_owned(), server.addr)).collect(),
        resolver: Some(Arc::new(Dns)),
        time_divisor: 1,
    };
    let broker = EgressBroker::for_test_network(
        config,
        test,
        ledger.clone(),
        audit.clone(),
        Arc::new(SystemClock),
    )
    .expect("broker");
    broker
        .set_cloud_endpoint(CloudKind::Llm, PROVIDER, &url("https://api.provider.test/v1"))
        .expect("endpoint");
    broker
        .set_cloud_endpoint(CloudKind::Stt, PROVIDER, &url("https://api.provider.test/v1"))
        .expect("endpoint");
    broker.set_lens_hosts(
        LENS,
        &["lens.example.test".to_owned()],
        &["lens.example.test".to_owned()],
    );
    Rig { server, broker, ledger, audit }
}

fn online() -> EgressConfig {
    EgressConfig { offline: false, monthly_budget_usd: 1, ..EgressConfig::default() }
}

fn url(text: &str) -> Url {
    Url::parse(text).expect("url")
}

fn admin() -> AdminAction {
    AdminAction { actor_token_id: Some(1) }
}

fn pipeline(bytes: &[u8]) -> OutboundBody {
    OutboundBody::from_pipeline(PipelinePayload {
        bytes: bytes.to_vec().into(),
        redactions: 2,
        pseudonyms: 1,
        audio_ms: None,
    })
}

fn cloud_post(purpose: Purpose, target: &str, bytes: &[u8]) -> EgressRequest {
    let body = pipeline(bytes);
    let approval = ApprovalToken::preview(&body, 0);
    let mut headers = HeaderMap::new();
    headers.insert(http::header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    EgressRequest {
        purpose,
        method: Method::POST,
        url: url(target),
        headers,
        body,
        data_classes: DataClasses::SCREEN_TEXT,
        approval,
    }
}

fn llm(target: &str, bytes: &[u8]) -> EgressRequest {
    cloud_post(Purpose::CloudLlm { provider_id: PROVIDER }, target, bytes)
}

fn outcomes(records: &[LedgerRecord]) -> Vec<String> {
    records.iter().map(|record| record.outcome.clone()).collect()
}

#[tokio::test]
async fn offline_mode_refuses_cloud_and_lens_but_not_a_user_model_download() {
    let rig = rig(EgressConfig::default()).await;
    assert!(rig.broker.status().offline, "Offline mode is on by default");
    rig.server.route("huggingface.co", "/m/model.onnx", Route::File(b"model-bytes".to_vec()));
    rig.server.route("api.provider.test", "/v1/chat", Route::File(b"{}".to_vec()));

    let err = rig.broker.request(llm("https://api.provider.test/v1/chat", b"{\"q\":1}")).await;
    assert_eq!(err.expect_err("offline").code(), EgressError::Offline.code());
    let lens = cloud_post(Purpose::Lens { lens_id: LENS }, "https://lens.example.test/x", b"hi");
    assert_eq!(rig.broker.request(lens).await.expect_err("offline"), EgressError::Offline);
    let background = rig
        .broker
        .model_download(&url("https://huggingface.co/m/model.onnx"), 0, Initiator::Background)
        .await;
    assert_eq!(background.expect_err("offline"), EgressError::Offline);
    assert_eq!(rig.server.connections(), 0, "nothing reached the network");

    let response = rig
        .broker
        .model_download(&url("https://huggingface.co/m/model.onnx"), 0, Initiator::User)
        .await
        .expect("a user-started download is allowed offline");
    assert_eq!(response.bytes().await.expect("body"), b"model-bytes");

    let records = rig.ledger.records();
    assert_eq!(outcomes(&records), ["refused_offline", "refused_offline", "refused_offline", "ok"]);
    assert_eq!(records[0].purpose, "cloud_llm");
    assert_eq!(records[1].purpose, "lens:3");
    assert_eq!(records[0].bytes_out, 0, "refused: nothing sent");
    assert_eq!(records[0].approval, "preview");
    assert_eq!(records[3].purpose, "model_download");
    assert_eq!(records[3].approval, "system");
    assert_eq!(records[3].bytes_in, 11);
    assert_eq!(records[3].data_classes, 0);
}

#[tokio::test]
async fn hosts_redirects_and_private_addresses_are_refused_before_connecting() {
    let rig = rig(online()).await;
    let other = rig.broker.request(llm("https://other.provider.test/v1/chat", b"{}")).await;
    assert_eq!(other.expect_err("not the base host"), EgressError::HostNotAllowed);
    let port = rig.broker.request(llm("https://api.provider.test:8443/v1/chat", b"{}")).await;
    assert_eq!(port.expect_err("not the base port"), EgressError::HostNotAllowed);
    let plain = rig.broker.request(llm("http://api.provider.test/v1/chat", b"{}")).await;
    assert_eq!(plain.expect_err("http"), EgressError::HostNotAllowed);
    let literal = rig.broker.request(llm("https://127.0.0.1/v1/chat", b"{}")).await;
    assert_eq!(literal.expect_err("ip literal"), EgressError::HostNotAllowed);
    assert_eq!(rig.server.connections(), 0);

    for (provider, host) in [(20, "internal.test"), (21, "loop.test")] {
        let base = url(&format!("https://{host}/"));
        rig.broker.set_cloud_endpoint(CloudKind::Llm, provider, &base).expect("endpoint");
        let request = cloud_post(Purpose::CloudLlm { provider_id: provider }, base.as_str(), b"{}");
        assert_eq!(rig.broker.request(request).await.expect_err(host), EgressError::AddressRefused);
    }
    assert_eq!(rig.server.connections(), 0, "refused before connecting");

    // A redirect off the provider's host is refused, and so is a model
    // redirect off the publishers' CDNs.
    rig.server.route(
        "api.provider.test",
        "/v1/models",
        Route::Redirect("https://evil.example/steal".into()),
    );
    let body = OutboundBody::empty();
    let approval = ApprovalToken::preview(&body, 0);
    let get = EgressRequest {
        purpose: Purpose::CloudLlm { provider_id: PROVIDER },
        method: Method::GET,
        url: url("https://api.provider.test/v1/models"),
        headers: HeaderMap::new(),
        body,
        data_classes: DataClasses::NONE,
        approval,
    };
    assert_eq!(rig.broker.request(get).await.expect_err("redirect"), EgressError::Redirect);
    rig.server.route(
        "huggingface.co",
        "/m/a.onnx",
        Route::Redirect("https://evil.example/a.onnx".into()),
    );
    let model = rig
        .broker
        .model_download(&url("https://huggingface.co/m/a.onnx"), 0, Initiator::User)
        .await;
    assert_eq!(model.expect_err("redirect"), EgressError::Redirect);
    assert!(rig.server.seen().iter().all(|seen| seen.host != "evil.example"));

    // An allowed CDN redirect is followed, one record per hop.
    rig.server.route(
        "huggingface.co",
        "/m/b.onnx",
        Route::Redirect("https://cdn-lfs.hf.co/b?sig=1".into()),
    );
    rig.server.route("cdn-lfs.hf.co", "/b?sig=1", Route::File(b"b".to_vec()));
    let followed = rig
        .broker
        .model_download(&url("https://huggingface.co/m/b.onnx"), 0, Initiator::User)
        .await;
    assert_eq!(followed.expect("followed").bytes().await.expect("body"), b"b");

    let records = rig.ledger.records();
    assert_eq!(
        outcomes(&records),
        [
            "refused_host",
            "refused_host",
            "refused_host",
            "refused_host",
            "refused_address",
            "refused_address",
            "refused_redirect",
            "refused_redirect",
            "redirect",
            "ok",
        ]
    );
    assert_eq!(records[4].host, "internal.test");
    assert_eq!(records[8].host, "huggingface.co");
    assert_eq!(records[9].host, "cdn-lfs.hf.co");
}

#[tokio::test]
async fn an_explicit_proxy_carries_the_traffic_with_its_credentials() {
    let server = TestServer::start(HOSTS).await;
    server.route("api.provider.test", "/v1/chat", Route::File(b"{\"a\":1}".to_vec()));
    let proxy = TestProxy::start(server.addr).await;
    let setting = aftersight_config::ProxySetting::Explicit(aftersight_config::ExplicitProxy {
        url: format!("http://127.0.0.1:{}", proxy.addr.port()),
        no_proxy: Vec::new(),
    });
    let credentials = ProxyCredentials {
        username: "corp-user".to_owned(),
        password: SecretString::from("corp-pass".to_owned()),
    };
    let config = EgressConfig {
        offline: false,
        proxy: ProxyConfig::from_settings(&setting, Some(credentials)).expect("proxy"),
        monthly_budget_usd: 1,
        ..EgressConfig::default()
    };
    let ledger = Arc::new(MemoryLedger::new());
    let test = TestNetwork {
        ca_der: server.ca_der.clone(),
        pins: vec![("api.provider.test".to_owned(), server.addr)],
        resolver: Some(Arc::new(Dns)),
        time_divisor: 1,
    };
    let broker = EgressBroker::for_test_network(
        config,
        test,
        ledger.clone(),
        Arc::new(MemoryAudit::default()),
        Arc::new(SystemClock),
    )
    .expect("broker");
    broker
        .set_cloud_endpoint(CloudKind::Llm, PROVIDER, &url("https://api.provider.test/"))
        .expect("endpoint");
    let response =
        broker.request(llm("https://api.provider.test/v1/chat", b"{}")).await.expect("sent");
    assert_eq!(response.bytes().await.expect("body"), b"{\"a\":1}");
    assert_eq!(proxy.tunnels(), [("api.provider.test:443".to_owned(), true)]);
    assert_eq!(server.seen().len(), 1);
    assert_eq!(outcomes(&ledger.records()), ["ok"]);
}

#[tokio::test]
async fn every_request_is_one_record_with_the_hash_of_what_the_server_got() {
    let rig = rig(online()).await;
    rig.server.route("api.provider.test", "/v1/stt", Route::File(b"{\"text\":\"\"}".to_vec()));
    let canary = "CANARY-7f3c9e-payload-never-stored";
    for i in 0..100 {
        let payload = format!("{{\"n\":{i},\"t\":\"{canary}\"}}");
        let request = cloud_post(
            Purpose::CloudStt { provider_id: PROVIDER },
            "https://api.provider.test/v1/stt",
            payload.as_bytes(),
        );
        let response = rig.broker.request(request).await.expect("sent");
        response.bytes().await.expect("body");
    }
    let records = rig.ledger.records();
    let seen = rig.server.seen();
    assert_eq!(records.len(), 100);
    assert_eq!(seen.len(), 100);
    for (record, got) in records.iter().zip(&seen) {
        assert_eq!(record.outcome, "ok");
        assert_eq!(
            record.payload_sha256,
            hex(&got.body_sha256),
            "the ledger hash is of the bytes sent"
        );
        assert_eq!(record.bytes_out, got.body.len() as u64);
        assert_eq!(record.redaction_count, 2);
        assert_eq!(record.pseudonym_count, 1);
        assert_eq!(record.data_classes, DataClasses::SCREEN_TEXT.bits());
        let shown =
            format!("{record:?} {} {} {}", record.host, record.purpose, record.payload_sha256);
        assert!(!shown.contains(canary), "a record never holds the payload");
        // Headers the broker owns: no cookie, no proxy, identity encoding.
        assert!(!got
            .header_names
            .iter()
            .any(|name| name == "cookie" || name.starts_with("proxy-")));
        assert!(got.header_names.iter().any(|name| name == "accept-encoding"));
    }
}

#[tokio::test]
async fn approvals_are_bound_to_the_body_and_the_purpose() {
    let rig = rig(online()).await;
    rig.server.route("api.provider.test", "/v1/chat", Route::File(b"{}".to_vec()));
    // A token minted for payload A, sent with payload B.
    let a = pipeline(b"payload A");
    let token_for_a = ApprovalToken::preview(&a, 0);
    let mut swapped = llm("https://api.provider.test/v1/chat", b"payload B");
    swapped.approval = token_for_a;
    assert_eq!(rig.broker.request(swapped).await.expect_err("swap"), EgressError::Approval);
    // A system token cannot approve user content.
    let mut system = llm("https://api.provider.test/v1/chat", b"payload C");
    system.approval = ApprovalToken::system(Initiator::User, &system.body);
    assert_eq!(rig.broker.request(system).await.expect_err("system"), EgressError::Approval);
    // A preview cannot approve a download.
    let body = OutboundBody::empty();
    let approval = ApprovalToken::preview(&body, 0);
    let download = EgressRequest {
        purpose: Purpose::ModelDownload,
        method: Method::GET,
        url: url("https://huggingface.co/m/x.onnx"),
        headers: HeaderMap::new(),
        body,
        data_classes: DataClasses::NONE,
        approval,
    };
    assert_eq!(rig.broker.request(download).await.expect_err("preview"), EgressError::Approval);
    // Bytes that did not come from the pipeline are refused for user content.
    let raw = OutboundBody::no_user_content(&b"raw text"[..]);
    let approval = ApprovalToken::preview(&raw, 0);
    let mut not_pipeline = llm("https://api.provider.test/v1/chat", b"");
    not_pipeline.body = raw;
    not_pipeline.approval = approval;
    assert!(matches!(
        rig.broker.request(not_pipeline).await.expect_err("raw"),
        EgressError::RequestRefused(_)
    ));
    assert_eq!(rig.server.connections(), 0);
    assert_eq!(
        outcomes(&rig.ledger.records()),
        ["refused_approval", "refused_approval", "refused_approval", "refused_request"]
    );
}

#[tokio::test]
async fn a_token_serial_is_honoured_once() {
    let rig = rig(online()).await;
    rig.server.route("api.provider.test", "/v1/chat", Route::File(b"{}".to_vec()));
    let first = llm("https://api.provider.test/v1/chat", b"same");
    let serial = first.approval.serial();
    rig.broker.request(first).await.expect("first").bytes().await.expect("body");
    // A forged second token with the same serial (only possible inside the crate).
    let mut second = llm("https://api.provider.test/v1/chat", b"same");
    second.approval = ApprovalToken::forge_for_test(&second.approval, serial);
    assert_eq!(rig.broker.request(second).await.expect_err("reuse"), EgressError::Approval);
}

#[tokio::test]
async fn panic_stop_cancels_a_50_mb_download_within_a_second() {
    let rig = rig(online()).await;
    rig.server.route(
        "huggingface.co",
        "/m/big.onnx",
        Route::Slow { total: 50 * 1024 * 1024, chunk: 64 * 1024, every: Duration::from_millis(5) },
    );
    let broker = Arc::new(rig.broker);
    let mut response = broker
        .model_download(&url("https://huggingface.co/m/big.onnx"), 0, Initiator::User)
        .await
        .expect("started");
    let mut read = 0_usize;
    while read < 1024 * 1024 {
        read += response.chunk().await.expect("chunk").expect("more").len();
    }
    let stopper = Arc::clone(&broker);
    let pressed = Instant::now();
    tokio::spawn(async move { stopper.panic_stop(None).await });
    let ended = loop {
        match response.chunk().await {
            Ok(Some(_)) => {}
            other => break other,
        }
    };
    let took = pressed.elapsed();
    assert_eq!(ended.expect_err("cancelled"), EgressError::Cancelled);
    assert!(took < Duration::from_secs(1), "took {took:?}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let status = broker.status();
    assert!(status.offline && status.stopped);
    let records = rig.ledger.records();
    assert_eq!(records.last().expect("record").outcome, "cancelled");
    assert!(records.last().expect("record").bytes_in >= 1024 * 1024);

    // Everything is refused now, user-started downloads included.
    let after =
        broker.model_download(&url("https://huggingface.co/m/big.onnx"), 0, Initiator::User).await;
    assert_eq!(after.expect_err("stopped"), EgressError::Stopped);
    assert_eq!(broker.set_offline(false, Some(admin())).await, Err(EgressError::Stopped));
    broker.clear_stop(admin()).await.expect("admin clears");
    assert!(broker.status().offline, "clearing the switch leaves Offline mode on");
    assert_eq!(broker.set_offline(false, None).await, Err(EgressError::NotAdmin));
    broker.set_offline(false, Some(admin())).await.expect("admin turns it off");
    assert!(!broker.status().offline);
    let actions: Vec<_> =
        rig.audit.entries().into_iter().map(|(action, _, result)| (action, result)).collect();
    assert_eq!(
        actions,
        [
            ("egress.panic_stop".to_owned(), "ok".to_owned()),
            ("egress.offline_off".to_owned(), "stopped".to_owned()),
            ("egress.stop_cleared".to_owned(), "ok".to_owned()),
            ("egress.offline_off".to_owned(), "refused".to_owned()),
            ("egress.offline_off".to_owned(), "ok".to_owned()),
        ]
    );
}

#[tokio::test]
async fn the_kill_switch_survives_a_restart() {
    let dir = tempfile::tempdir().expect("dir");
    let marker = dir.path().join("egress-stopped");
    let config = EgressConfig {
        offline: false,
        stop_marker: Some(marker.clone()),
        ..EgressConfig::default()
    };
    let first = rig(config.clone()).await;
    first.broker.panic_stop(Some(4)).await;
    assert!(marker.exists());
    let second = rig(config.clone()).await;
    assert!(second.broker.status().stopped && second.broker.status().offline);
    second.broker.clear_stop(admin()).await.expect("clear");
    assert!(!marker.exists());
    let third = rig(config).await;
    assert!(!third.broker.status().stopped);
}

#[tokio::test]
async fn the_rate_and_the_hourly_ceiling_are_backstops() {
    let rig = rig(EgressConfig {
        offline: false,
        max_bytes_per_hour: 100,
        monthly_budget_usd: 1,
        ..EgressConfig::default()
    })
    .await;
    rig.server.route("api.provider.test", "/v1/chat", Route::File(b"{}".to_vec()));
    rig.broker
        .request(llm("https://api.provider.test/v1/chat", &[b'x'; 60]))
        .await
        .expect("60 B")
        .bytes()
        .await
        .expect("body");
    let over = rig.broker.request(llm("https://api.provider.test/v1/chat", &[b'x'; 41])).await;
    assert_eq!(over.expect_err("ceiling"), EgressError::Ceiling);

    rig.server.route("lens.example.test", "/q", Route::File(b"ok".to_vec()));
    let lens = Purpose::Lens { lens_id: LENS };
    for _ in 0..30 {
        let request = cloud_post(lens, "https://lens.example.test/q", b"");
        rig.broker.request(request).await.expect("within the rate").bytes().await.expect("body");
    }
    let request = cloud_post(lens, "https://lens.example.test/q", b"");
    assert_eq!(rig.broker.request(request).await.expect_err("rate"), EgressError::RateLimited);
}

#[tokio::test]
async fn responses_over_the_purpose_limit_are_cut_off() {
    let rig = rig(online()).await;
    rig.server.route("lens.example.test", "/big", Route::File(vec![b'a'; 300 * 1024]));
    let request = cloud_post(Purpose::Lens { lens_id: LENS }, "https://lens.example.test/big", b"");
    assert_eq!(rig.broker.request(request).await.expect_err("too large"), EgressError::TooLarge);
    assert_eq!(outcomes(&rig.ledger.records()), ["too_large"]);
}

#[tokio::test]
async fn a_ledger_failure_stops_everything() {
    let rig = rig(online()).await;
    rig.server.route("api.provider.test", "/v1/chat", Route::File(b"{}".to_vec()));
    rig.ledger.fail();
    let result = rig.broker.request(llm("https://api.provider.test/v1/chat", b"{}")).await;
    assert_eq!(result.expect_err("ledger"), EgressError::Ledger);
    assert_eq!(rig.server.connections(), 0, "user content waits for a writable ledger");
    assert!(rig.broker.status().stopped);
}

#[tokio::test]
async fn non_2xx_and_dropped_bodies_are_recorded() {
    let rig = rig(online()).await;
    rig.server.route("api.provider.test", "/v1/limited", Route::Status(429));
    rig.server.route("huggingface.co", "/m/c.onnx", Route::File(vec![1; 4096]));
    let response =
        rig.broker.request(llm("https://api.provider.test/v1/limited", b"{}")).await.expect("sent");
    assert_eq!(response.status().as_u16(), 429);
    response.bytes().await.expect("body");
    let dropped = rig
        .broker
        .model_download(&url("https://huggingface.co/m/c.onnx"), 0, Initiator::User)
        .await
        .expect("started");
    drop(dropped);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(outcomes(&rig.ledger.records()), ["http_429", "cancelled"]);
}

#[tokio::test]
async fn a_resumed_download_sends_only_a_range() {
    let rig = rig(EgressConfig::default()).await;
    rig.server.route("huggingface.co", "/m/r.onnx", Route::File(b"0123456789".to_vec()));
    let response = rig
        .broker
        .model_download(&url("https://huggingface.co/m/r.onnx"), 4, Initiator::User)
        .await
        .expect("resumed");
    assert_eq!(response.status().as_u16(), 206);
    assert_eq!(response.bytes().await.expect("body"), b"456789");
    let seen = rig.server.seen();
    assert!(seen[0].header_names.contains(&"range".to_owned()));
    assert!(!seen[0].header_names.contains(&"authorization".to_owned()));
    assert_eq!(seen[0].body_sha256, <[u8; 32]>::from(Sha256::digest(b"")));
}

#[tokio::test]
async fn a_grant_is_named_in_the_ledger() {
    let rig = rig(online()).await;
    rig.server.route("api.provider.test", "/v1/chat", Route::File(b"{}".to_vec()));
    let mut request = llm("https://api.provider.test/v1/chat", b"{\"q\":2}");
    request.approval = ApprovalToken::grant(5, &request.body, 0);
    rig.broker.request(request).await.expect("granted").bytes().await.expect("body");
    assert_eq!(rig.ledger.records()[0].approval, "grant:5");
}
