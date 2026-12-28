//! `send_payload` end to end (TP2-12 items 4 to 6): preview, item removal,
//! hash binding, single use, standing grants and the monthly budget.

#![allow(clippy::too_many_lines)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_config::CloudApproval;
use aftersight_core::{Clock, SystemClock};
use aftersight_scrub::outbound::{
    ContextSource, JsonFormat, OutboundPayload, OutboundPayloadBuilder, OutboundPolicy,
    PseudonymKey,
};
use http::HeaderMap;
use sha2::{Digest, Sha256};
use url::Url;

use crate::approval::ApprovalToken;
use crate::body::{DataClasses, OutboundBody};
use crate::broker::{
    AdminAction, CloudKind, CloudRequest, EgressBroker, EgressConfig, EgressRequest, MemoryAudit,
    TestNetwork,
};
use crate::error::EgressError;
use crate::grant::{MemoryGrant, MemoryGrants, MAX_GRANT_MS};
use crate::ledger::{hex, MemoryLedger};
use crate::preview::PreviewEvent;
use crate::purpose::Purpose;

use crate::e2e::server::{Route, TestServer};

const PROVIDER: i64 = 7;
const HOST: &str = "api.provider.test";

struct Rig {
    server: TestServer,
    broker: Arc<EgressBroker>,
    ledger: Arc<MemoryLedger>,
    grants: Arc<MemoryGrants>,
}

async fn rig(budget: u32, approval: CloudApproval) -> Rig {
    let server = TestServer::start(&[HOST]).await;
    server.route(HOST, "/v1/messages", Route::File(br#"{"ok":true}"#.to_vec()));
    let ledger = Arc::new(MemoryLedger::new());
    let broker = EgressBroker::for_test_network(
        EgressConfig {
            offline: false,
            monthly_budget_usd: budget,
            approval,
            ..EgressConfig::default()
        },
        TestNetwork {
            ca_der: server.ca_der.clone(),
            pins: vec![(HOST.to_owned(), server.addr)],
            resolver: None,
            time_divisor: 1,
        },
        ledger.clone(),
        Arc::new(MemoryAudit::default()),
        Arc::new(SystemClock),
    )
    .expect("broker");
    broker
        .set_cloud_endpoint(
            CloudKind::Llm,
            PROVIDER,
            &Url::parse("https://api.provider.test/v1").expect("url"),
        )
        .expect("endpoint");
    let grants = Arc::new(MemoryGrants::default());
    broker.set_grant_store(Some(grants.clone()));
    Rig { server, broker: Arc::new(broker), ledger, grants }
}

fn payload(texts: &[&str]) -> OutboundPayload {
    let mut builder = OutboundPayloadBuilder::new(
        OutboundPolicy { pseudonymize: true, ..OutboundPolicy::default() },
        &PseudonymKey::new([9; 32]),
        [9; 16],
    );
    for (index, text) in texts.iter().enumerate() {
        builder
            .add(ContextSource::Frame {
                frame_id: i64::try_from(index).expect("small"),
                bundle_id: None,
                url: None,
                text: (*text).to_owned(),
            })
            .expect("allowed");
    }
    builder.build(Arc::new(JsonFormat)).expect("payload").0
}

fn cloud(payload: OutboundPayload) -> CloudRequest {
    CloudRequest {
        purpose: Purpose::CloudLlm { provider_id: PROVIDER },
        description: "Answer a chat question".to_owned(),
        provider: "Test provider".to_owned(),
        url: Url::parse("https://api.provider.test/v1/messages").expect("url"),
        headers: HeaderMap::new(),
        payload,
        est_cost_micro_usd: 1_000,
    }
}

fn admin() -> AdminAction {
    AdminAction { actor_token_id: Some(1) }
}

async fn next_preview(events: &mut tokio::sync::broadcast::Receiver<PreviewEvent>) -> u64 {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("a preview")
            .expect("open")
        {
            PreviewEvent::Requested { id } => return id,
            PreviewEvent::Resolved { .. } => {}
        }
    }
}

fn grant(id: i64, max_requests: u32, expires_in_ms: i64, data_classes: u32) -> MemoryGrant {
    MemoryGrant {
        id,
        purpose: "cloud_llm".to_owned(),
        provider_id: Some(PROVIDER),
        data_classes,
        max_requests,
        max_bytes: 1 << 20,
        used_requests: 0,
        used_bytes: 0,
        expires_at: SystemClock.now_ms() + expires_in_ms,
        revoked_at: None,
    }
}

/// Testing P2-12 item 4: the server receives exactly `payload_text`;
/// removing an item removes it from the request.
#[tokio::test]
async fn the_preview_shows_exactly_what_is_sent_and_removal_removes() {
    let rig = rig(5, CloudApproval::Preview).await;
    let mut events = rig.broker.subscribe_previews();
    let broker = Arc::clone(&rig.broker);
    let sent = tokio::spawn(async move {
        broker
            .send_payload(cloud(payload(&["keep this", "drop this", "and this stays"])))
            .await
            .map(|_| ())
    });
    let id = next_preview(&mut events).await;
    let preview = rig.broker.preview(id).expect("waiting");
    assert_eq!(preview.items.len(), 3);
    assert_eq!(preview.data_classes, DataClasses::SCREEN_TEXT.bits());
    assert_eq!(preview.payload_sha256, hex(&Sha256::digest(preview.payload_text.as_bytes())));
    assert_eq!(preview.est_cost_micro_usd, 1_000);
    let trimmed = rig.broker.preview_without(id, &[2]).expect("trim");
    assert!(
        !trimmed.payload_text.contains("drop this") && trimmed.payload_text.contains("keep this")
    );
    // The hash of the untrimmed text does not approve the trimmed request.
    assert_eq!(
        rig.broker.approve_preview(id, &[2], &preview.payload_sha256, admin()).await,
        Err(EgressError::Approval)
    );
    rig.broker.approve_preview(id, &[2], &trimmed.payload_sha256, admin()).await.expect("approve");
    sent.await.expect("task").expect("sent");
    let seen = rig.server.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].body,
        trimmed.payload_text.as_bytes(),
        "the server got exactly the approved bytes"
    );
    assert_eq!(hex(&Sha256::digest(&seen[0].body)), trimmed.payload_sha256);
    let records = rig.ledger.records();
    assert_eq!(records.last().expect("row").approval, "preview");
    assert_eq!(records.last().expect("row").payload_sha256, trimmed.payload_sha256);
    assert!(rig.broker.preview(id).is_none(), "resolved");
}

#[tokio::test]
async fn a_cancelled_preview_sends_nothing_and_is_ledgered() {
    let rig = rig(5, CloudApproval::Preview).await;
    let mut events = rig.broker.subscribe_previews();
    let broker = Arc::clone(&rig.broker);
    let sent =
        tokio::spawn(async move { broker.send_payload(cloud(payload(&["x"]))).await.map(|_| ()) });
    let id = next_preview(&mut events).await;
    rig.broker.cancel_preview(id, admin()).await.expect("cancel");
    assert_eq!(sent.await.expect("task"), Err(EgressError::Preview));
    assert!(rig.server.seen().is_empty());
    assert_eq!(rig.ledger.records().last().expect("row").outcome, "refused_preview");
    assert_eq!(rig.broker.cancel_preview(id, admin()).await, Err(EgressError::Preview), "gone");
}

#[tokio::test]
async fn the_kill_switch_cancels_waiting_previews() {
    let rig = rig(5, CloudApproval::Preview).await;
    let mut events = rig.broker.subscribe_previews();
    let broker = Arc::clone(&rig.broker);
    let sent =
        tokio::spawn(async move { broker.send_payload(cloud(payload(&["x"]))).await.map(|_| ()) });
    let _ = next_preview(&mut events).await;
    rig.broker.panic_stop(None).await;
    assert_eq!(sent.await.expect("task"), Err(EgressError::Preview));
    assert_eq!(rig.broker.pending_previews(), Vec::<u64>::new());
}

/// Testing P2-12 item 4: a reused token is refused, and a token for payload
/// A used with payload B is refused.
#[tokio::test]
async fn tokens_are_single_use_and_bound_to_their_payload() {
    let rig = rig(5, CloudApproval::Preview).await;
    let a = OutboundBody::from_payload(&payload(&["payload A"]));
    let b = OutboundBody::from_payload(&payload(&["payload B"]));
    let token_a = ApprovalToken::preview(&a, 0);
    let request = |body, approval| EgressRequest {
        purpose: Purpose::CloudLlm { provider_id: PROVIDER },
        method: http::Method::POST,
        url: Url::parse("https://api.provider.test/v1/messages").expect("url"),
        headers: HeaderMap::new(),
        body,
        data_classes: DataClasses::SCREEN_TEXT,
        approval,
    };
    assert_eq!(
        rig.broker.request(request(b, token_a)).await.err(),
        Some(EgressError::Approval),
        "A's token with B"
    );
    let a_again = OutboundBody::from_payload(&payload(&["payload A"]));
    let token = ApprovalToken::preview(&a_again, 0);
    let reused = ApprovalToken::forge_for_test(&token, token.serial());
    rig.broker
        .request(request(a_again, token))
        .await
        .expect("first use")
        .bytes()
        .await
        .expect("read");
    let a_third = OutboundBody::from_payload(&payload(&["payload A"]));
    assert_eq!(
        rig.broker.request(request(a_third, reused)).await.err(),
        Some(EgressError::Approval),
        "reuse"
    );
    let outcomes: Vec<String> =
        rig.ledger.records().into_iter().map(|record| record.outcome).collect();
    assert_eq!(outcomes, ["refused_approval", "ok", "refused_approval"]);
}

/// Testing P2-12 item 5: `max_requests` = 3, so the fourth request falls back
/// to the preview; every use is ledgered with the grant's id.
#[tokio::test]
async fn a_grant_covers_its_requests_then_the_preview_asks() {
    let rig = rig(5, CloudApproval::Grant).await;
    rig.grants.add(grant(11, 3, 60_000, DataClasses::SCREEN_TEXT.bits()));
    for _ in 0..3 {
        rig.broker
            .send_payload(cloud(payload(&["covered"])))
            .await
            .expect("granted")
            .bytes()
            .await
            .expect("read");
    }
    let mut events = rig.broker.subscribe_previews();
    let broker = Arc::clone(&rig.broker);
    let fourth =
        tokio::spawn(
            async move { broker.send_payload(cloud(payload(&["covered"]))).await.map(|_| ()) },
        );
    let id = next_preview(&mut events).await;
    let preview = rig.broker.preview(id).expect("preview");
    rig.broker.approve_preview(id, &[], &preview.payload_sha256, admin()).await.expect("approve");
    fourth.await.expect("task").expect("sent");
    let approvals: Vec<String> =
        rig.ledger.records().into_iter().map(|record| record.approval).collect();
    assert_eq!(approvals, ["grant:11", "grant:11", "grant:11", "preview"]);
    assert_eq!(rig.grants.all()[0].used_requests, 3);
}

/// Testing P2-12 item 5: an expired grant and a revoked grant cover nothing;
/// a revocation applies to the very next request.
#[tokio::test]
async fn expired_and_revoked_grants_are_refused() {
    let rig = rig(5, CloudApproval::Grant).await;
    rig.grants.add(grant(21, 10, -1, DataClasses::SCREEN_TEXT.bits()));
    rig.grants.add(grant(22, 10, MAX_GRANT_MS, DataClasses::SCREEN_TEXT.bits()));
    rig.broker
        .send_payload(cloud(payload(&["one"])))
        .await
        .expect("granted")
        .bytes()
        .await
        .expect("read");
    assert_eq!(
        rig.ledger.records().last().expect("row").approval,
        "grant:22",
        "not the expired one"
    );
    let revoked_at = Instant::now();
    rig.grants.revoke(22, SystemClock.now_ms());
    let mut events = rig.broker.subscribe_previews();
    let broker = Arc::clone(&rig.broker);
    let next =
        tokio::spawn(
            async move { broker.send_payload(cloud(payload(&["two"]))).await.map(|_| ()) },
        );
    let id = next_preview(&mut events).await;
    assert!(
        revoked_at.elapsed() < Duration::from_secs(1),
        "the revoked grant was refused within 1 s"
    );
    rig.broker.cancel_preview(id, admin()).await.expect("cancel");
    assert_eq!(next.await.expect("task"), Err(EgressError::Preview));
}

/// A grant without the audio class never covers a transcript.
#[tokio::test]
async fn a_grant_covers_only_the_classes_it_names() {
    let rig = rig(5, CloudApproval::Grant).await;
    rig.grants.add(grant(31, 10, 60_000, DataClasses::SCREEN_TEXT.bits()));
    let mut builder = OutboundPayloadBuilder::new(
        OutboundPolicy {
            send_audio_transcripts: true,
            caller_read_audio: true,
            ..OutboundPolicy::default()
        },
        &PseudonymKey::new([9; 32]),
        [9; 16],
    );
    builder
        .add(ContextSource::Transcript { segment_id: 1, text: "we agreed".to_owned() })
        .expect("allowed");
    let transcript = builder.build(Arc::new(JsonFormat)).expect("payload").0;
    let mut events = rig.broker.subscribe_previews();
    let broker = Arc::clone(&rig.broker);
    let sent =
        tokio::spawn(async move { broker.send_payload(cloud(transcript)).await.map(|_| ()) });
    let id = next_preview(&mut events).await;
    rig.broker.cancel_preview(id, admin()).await.expect("cancel");
    assert_eq!(sent.await.expect("task"), Err(EgressError::Preview));
    assert_eq!(rig.grants.all()[0].used_requests, 0);
}

/// Testing P2-12 item 6: a budget of 0 refuses every cloud request with the
/// budget code, before any preview; a small budget runs out.
#[tokio::test]
async fn the_budget_refuses_cloud_requests() {
    let zero = rig(0, CloudApproval::Grant).await;
    zero.grants.add(grant(41, 10, 60_000, DataClasses::SCREEN_TEXT.bits()));
    for _ in 0..3 {
        let error = zero.broker.send_payload(cloud(payload(&["x"]))).await.expect_err("refused");
        assert_eq!(error.code(), "AS-EGRESS-017");
    }
    assert!(zero.broker.pending_previews().is_empty() && zero.server.seen().is_empty());
    assert!(zero.ledger.records().iter().all(|record| record.outcome == "refused_budget"));
    assert_eq!(zero.grants.all()[0].used_requests, 0, "no grant use is spent on a refused request");

    let small = rig(1, CloudApproval::Grant).await;
    small.grants.add(grant(42, 10, 60_000, DataClasses::SCREEN_TEXT.bits()));
    let mut costly = cloud(payload(&["x"]));
    costly.est_cost_micro_usd = 600_000;
    small.broker.send_payload(costly).await.expect("within budget").bytes().await.expect("read");
    let mut costly = cloud(payload(&["x"]));
    costly.est_cost_micro_usd = 600_000;
    assert_eq!(small.broker.send_payload(costly).await.err(), Some(EgressError::Budget));
    assert_eq!(small.broker.budget_status().await.expect("status"), (600_000, 1_000_000));
}

/// Testing P2-12 item 3, end to end: the provider receives tokens and never
/// a real name or address; its answer, re-hydrated locally, shows the real
/// names; the ledger holds only counts and a hash.
#[tokio::test]
async fn real_names_are_shown_only_locally() {
    let rig = rig(5, CloudApproval::Grant).await;
    rig.grants.add(grant(51, 1, 60_000, DataClasses::SCREEN_TEXT.bits()));
    let mut builder = OutboundPayloadBuilder::new(
        OutboundPolicy { pseudonymize: true, ..OutboundPolicy::default() },
        &PseudonymKey::new([9; 32]),
        [7; 16],
    )
    .known_names(vec!["Priya Raman".to_owned()], Vec::new());
    builder
        .add(ContextSource::Frame {
            frame_id: 1,
            bundle_id: None,
            url: None,
            text: "Priya Raman (priya.raman@example.com) owns the launch.".to_owned(),
        })
        .expect("allowed");
    let (payload, back) = builder.build(Arc::new(JsonFormat)).expect("payload");
    let sent_text = payload.text().to_owned();
    let start = sent_text.find("[PERSON_").expect("a person token");
    let end = start + sent_text[start..].find(']').expect("closed") + 1;
    let person = sent_text[start..end].to_owned();
    // The mock provider answers with the token, as a model would.
    let answer = format!(r#"{{"answer":"{person} owns the launch."}}"#);
    rig.server.route(HOST, "/v1/messages", Route::File(answer.clone().into_bytes()));

    let response = rig.broker.send_payload(cloud(payload)).await.expect("granted");
    let received = String::from_utf8(response.bytes().await.expect("read")).expect("utf8");
    assert_eq!(received, answer);

    let seen = rig.server.seen();
    let wire = String::from_utf8(seen[0].body.clone()).expect("utf8");
    assert_eq!(wire, sent_text, "the provider got exactly the previewable text");
    for real in ["Priya", "Raman", "priya.raman", "example.com"] {
        assert!(!wire.contains(real), "{real} reached the provider: {wire}");
    }
    assert!(wire.contains(&person) && wire.contains("[EMAIL_"));

    let shown = back.rehydrate(&received);
    assert_eq!(shown, r#"{"answer":"Priya Raman owns the launch."}"#);

    let record = rig.ledger.records().pop().expect("row");
    assert_eq!(record.pseudonym_count, 2);
    let ledgered =
        [record.purpose, record.host, record.payload_sha256, record.approval, record.outcome]
            .join(" ");
    assert!(!ledgered.contains("Priya") && !ledgered.contains(&person), "{ledgered}");
    drop(back);
}

/// P2-13: the key check and model list are a `GET` with no body and no data
/// class, ledgered as `cloud_llm` / `system`, free of budget (the budget is
/// 0 here), and refused in Offline mode. A `system` approval on anything
/// else for a cloud purpose is refused.
#[tokio::test]
async fn account_checks_carry_nothing_and_are_ledgered_as_system() {
    let rig = rig(0, CloudApproval::Preview).await;
    rig.server.route(HOST, "/v1/models", Route::File(br#"{"data":[]}"#.to_vec()));
    let url = Url::parse("https://api.provider.test/v1/models").expect("url");
    let response =
        rig.broker.cloud_account_get(PROVIDER, url.clone(), HeaderMap::new()).await.expect("get");
    assert_eq!(&response.bytes().await.expect("body")[..], br#"{"data":[]}"#);
    let seen = rig.server.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].body.len(), 0);
    let record = rig.ledger.records().pop().expect("record");
    assert_eq!(record.purpose, "cloud_llm");
    assert_eq!(record.approval, "system");
    assert_eq!(record.data_classes, 0);
    assert_eq!(record.outcome, "ok");
    assert!(!record.private_gateway);

    // Off the provider's host: refused.
    let elsewhere = Url::parse("https://api.other.test/v1/models").expect("url");
    assert_eq!(
        rig.broker.cloud_account_get(PROVIDER, elsewhere, HeaderMap::new()).await.err(),
        Some(EgressError::HostNotAllowed)
    );

    // A POST with a system approval, even empty, is not an account check.
    let body = OutboundBody::empty();
    let approval = ApprovalToken::system(crate::approval::Initiator::User, &body);
    let refused = rig
        .broker
        .request(EgressRequest {
            purpose: Purpose::CloudLlm { provider_id: PROVIDER },
            method: http::Method::POST,
            url: url.clone(),
            headers: HeaderMap::new(),
            body,
            data_classes: DataClasses::NONE,
            approval,
        })
        .await;
    assert_eq!(refused.err(), Some(EgressError::Approval));
    // Nor is one for speech to text.
    let body = OutboundBody::empty();
    let approval = ApprovalToken::system(crate::approval::Initiator::User, &body);
    let refused = rig
        .broker
        .request(EgressRequest {
            purpose: Purpose::CloudStt { provider_id: PROVIDER },
            method: http::Method::POST,
            url: url.clone(),
            headers: HeaderMap::new(),
            body,
            data_classes: DataClasses::NONE,
            approval,
        })
        .await;
    assert_eq!(refused.err(), Some(EgressError::Approval));

    rig.broker.set_offline(true, None).await.expect("offline");
    assert_eq!(
        rig.broker.cloud_account_get(PROVIDER, url, HeaderMap::new()).await.err(),
        Some(EgressError::Offline)
    );
    assert_eq!(rig.server.seen().len(), 1);
}

/// P2-13: every request to a host marked as a private gateway is marked in
/// the ledger; unmarking it clears the mark.
#[tokio::test]
async fn private_gateway_requests_are_marked_in_the_ledger() {
    let rig = rig(10, CloudApproval::Preview).await;
    rig.server.route(HOST, "/v1/models", Route::File(b"{}".to_vec()));
    let base = Url::parse("https://api.provider.test/v1").expect("url");
    rig.broker.set_cloud_gateway(CloudKind::Llm, PROVIDER, &base, true).expect("gateway");
    let url = Url::parse("https://api.provider.test/v1/models").expect("url");
    let response =
        rig.broker.cloud_account_get(PROVIDER, url.clone(), HeaderMap::new()).await.expect("get");
    response.bytes().await.expect("body");
    assert!(rig.ledger.records().last().expect("record").private_gateway);

    rig.broker.set_cloud_gateway(CloudKind::Llm, PROVIDER, &base, false).expect("public");
    let response =
        rig.broker.cloud_account_get(PROVIDER, url, HeaderMap::new()).await.expect("get");
    response.bytes().await.expect("body");
    assert!(!rig.ledger.records().last().expect("record").private_gateway);
}
