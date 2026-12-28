//! `send_audio` end to end (P2-14, ADR 0049): only an opted-in meeting's
//! speech is sent, to the provider it chose; one ledger row per chunk with
//! the provider, the bytes and the audio length, never content.
#![allow(clippy::cast_precision_loss)] // Test samples from small integers.

use std::sync::Arc;

use aftersight_config::CloudApproval;
use aftersight_core::SystemClock;
use aftersight_scrub::outbound::{build_audio, AudioContainer, AudioSource, OutboundAudio};
use http::HeaderMap;
use sha2::{Digest, Sha256};
use url::Url;

use crate::approval::ApprovalToken;
use crate::body::{DataClasses, OutboundBody};
use crate::broker::{
    CloudAudioRequest, CloudKind, CloudRequest, EgressBroker, EgressConfig, EgressRequest,
    MemoryAudit, TestNetwork,
};
use crate::error::EgressError;
use crate::ledger::{hex, MemoryLedger};
use crate::purpose::Purpose;

use crate::e2e::server::{Route, TestServer};

const STT: i64 = 11;
const OTHER_STT: i64 = 12;
const MEETING: i64 = 5;
const HOST: &str = "api.stt.test";
const OTHER_HOST: &str = "api.other-stt.test";

struct Rig {
    server: TestServer,
    broker: Arc<EgressBroker>,
    ledger: Arc<MemoryLedger>,
}

async fn rig(budget: u32) -> Rig {
    let server = TestServer::start(&[HOST, OTHER_HOST]).await;
    server.route(HOST, "/v1/listen?model=nova-3", Route::File(br#"{"results":{}}"#.to_vec()));
    server.route(OTHER_HOST, "/v1/listen?model=nova-3", Route::File(br#"{"results":{}}"#.to_vec()));
    server.route(HOST, "/v1/models", Route::File(br#"{"stt":[]}"#.to_vec()));
    let ledger = Arc::new(MemoryLedger::new());
    let broker = EgressBroker::for_test_network(
        EgressConfig {
            offline: false,
            monthly_budget_usd: budget,
            approval: CloudApproval::Grant,
            ..EgressConfig::default()
        },
        TestNetwork {
            ca_der: server.ca_der.clone(),
            pins: vec![(HOST.to_owned(), server.addr), (OTHER_HOST.to_owned(), server.addr)],
            resolver: None,
            time_divisor: 1,
        },
        ledger.clone(),
        Arc::new(MemoryAudit::default()),
        Arc::new(SystemClock),
    )
    .expect("broker");
    for (id, host) in [(STT, HOST), (OTHER_STT, OTHER_HOST)] {
        broker
            .set_cloud_endpoint(
                CloudKind::Stt,
                id,
                &Url::parse(&format!("https://{host}/v1")).expect("url"),
            )
            .expect("endpoint");
    }
    Rig { server, broker: Arc::new(broker), ledger }
}

fn audio(meeting: i64) -> OutboundAudio {
    let samples: Vec<f32> = (0..32_000).map(|i| ((i as f32) * 0.03).sin() * 0.4).collect();
    build_audio(
        AudioSource {
            meeting_id: Some(meeting),
            chunk_id: 77,
            samples: &samples,
            speech_spans: &[(500, 1_500)],
        },
        &AudioContainer::Wav,
    )
    .expect("audio")
}

fn send(provider_id: i64, host: &str, audio: OutboundAudio) -> CloudAudioRequest {
    CloudAudioRequest {
        provider_id,
        url: Url::parse(&format!("https://{host}/v1/listen?model=nova-3")).expect("url"),
        headers: HeaderMap::new(),
        audio,
        est_cost_micro_usd: 100,
    }
}

/// P2-14 items 2, 3 and 6: an opted-in meeting's chunk reaches its provider
/// byte for byte; the ledger row is `cloud_stt`, data class audio, approval
/// `meeting:<id>`, the provider, the bytes and the audio length, with only
/// a hash of the content.
#[tokio::test]
async fn an_opted_in_meeting_chunk_is_sent_and_ledgered_without_content() {
    let rig = rig(1).await;
    rig.broker.set_meeting_stt(MEETING, Some(STT));
    let chunk = audio(MEETING);
    let expected = chunk.bytes().to_vec();
    let audio_ms = chunk.audio_ms();
    rig.broker.send_audio(send(STT, HOST, chunk)).await.expect("sent").bytes().await.expect("read");
    let seen = rig.server.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].body, expected);
    let records = rig.ledger.records();
    assert_eq!(records.len(), 1, "one row per chunk");
    let record = &records[0];
    assert_eq!(record.purpose, "cloud_stt");
    assert_eq!(record.data_classes, DataClasses::AUDIO.bits());
    assert_eq!(record.approval, "meeting:5");
    assert_eq!(record.provider_id, Some(STT));
    assert_eq!(record.audio_ms, Some(audio_ms));
    assert_eq!(record.bytes_out, expected.len() as u64);
    assert_eq!(record.redaction_count, 0);
    assert_eq!(record.payload_sha256, hex(&Sha256::digest(&expected)));
    assert_eq!(record.outcome, "ok");
    let debug = format!("{record:?}");
    assert!(!debug.contains("RIFF"), "no content in the record");
}

/// P2-14 item 2: no opt-in, another meeting's opt-in, an opt-in to another
/// provider, or one withdrawn: refused, ledgered, nothing sent.
#[tokio::test]
async fn audio_without_this_meetings_opt_in_is_refused() {
    let rig = rig(1).await;
    let refused = |result: Result<_, EgressError>| result.err() == Some(EgressError::Approval);
    assert!(refused(rig.broker.send_audio(send(STT, HOST, audio(MEETING))).await));
    rig.broker.set_meeting_stt(MEETING + 1, Some(STT));
    assert!(refused(rig.broker.send_audio(send(STT, HOST, audio(MEETING))).await));
    rig.broker.set_meeting_stt(MEETING, Some(OTHER_STT));
    assert!(
        refused(rig.broker.send_audio(send(STT, HOST, audio(MEETING))).await),
        "never another provider than the meeting chose"
    );
    rig.broker.set_meeting_stt(MEETING, None);
    assert!(refused(rig.broker.send_audio(send(OTHER_STT, OTHER_HOST, audio(MEETING))).await));
    // Removing the provider withdraws every meeting's opt-in to it.
    rig.broker.set_meeting_stt(MEETING, Some(STT));
    rig.broker.remove_cloud_provider(STT);
    assert_eq!(rig.broker.meeting_stt(MEETING), None);
    assert!(rig.server.seen().is_empty());
    let records = rig.ledger.records();
    assert_eq!(records.len(), 4);
    assert!(records.iter().all(|r| r.outcome == "refused_approval" && r.bytes_out == 0));
    assert!(records.iter().all(|r| r.approval == "meeting:5" && r.audio_ms.is_some()));
}

/// Offline mode, the kill switch and the budget refuse audio as they do
/// every cloud request; each refusal is one ledger row.
#[tokio::test]
async fn offline_stopped_and_budget_refuse_audio() {
    let zero = rig(0).await;
    zero.broker.set_meeting_stt(MEETING, Some(STT));
    assert_eq!(
        zero.broker.send_audio(send(STT, HOST, audio(MEETING))).await.err(),
        Some(EgressError::Budget)
    );
    let rig = rig(1).await;
    rig.broker.set_meeting_stt(MEETING, Some(STT));
    rig.broker.set_offline(true, None).await.expect("offline");
    assert_eq!(
        rig.broker.send_audio(send(STT, HOST, audio(MEETING))).await.err(),
        Some(EgressError::Offline)
    );
    assert!(zero.server.seen().is_empty() && rig.server.seen().is_empty());
    assert_eq!(zero.ledger.records()[0].outcome, "refused_budget");
    assert_eq!(rig.ledger.records()[0].outcome, "refused_offline");
}

/// Audio never goes out under a preview or a grant, a meeting approval
/// never covers anything but audio for speech-to-text, and a meeting
/// approval cannot be forged for a text payload.
#[tokio::test]
async fn a_meeting_approval_covers_audio_only_and_audio_needs_one() {
    let rig = rig(1).await;
    rig.broker.set_meeting_stt(MEETING, Some(STT));
    let url = Url::parse("https://api.stt.test/v1/listen").expect("url");
    // An audio body under a preview token.
    let body = OutboundBody::from_audio(&audio(MEETING));
    let approval = ApprovalToken::preview(&body, 0);
    let refused = rig
        .broker
        .request(EgressRequest {
            purpose: Purpose::CloudStt { provider_id: STT },
            method: http::Method::POST,
            url: url.clone(),
            headers: HeaderMap::new(),
            body,
            data_classes: DataClasses::AUDIO,
            approval,
        })
        .await;
    assert_eq!(refused.err(), Some(EgressError::Approval));
    // A meeting token for a chat purpose.
    let body = OutboundBody::from_audio(&audio(MEETING));
    let approval = ApprovalToken::meeting(MEETING, &body, 0);
    let refused = rig
        .broker
        .request(EgressRequest {
            purpose: Purpose::CloudLlm { provider_id: STT },
            method: http::Method::POST,
            url: url.clone(),
            headers: HeaderMap::new(),
            body,
            data_classes: DataClasses::AUDIO,
            approval,
        })
        .await;
    assert_eq!(refused.err(), Some(EgressError::Approval));
    // A meeting token on an empty (non-audio) body.
    let body = OutboundBody::empty();
    let approval = ApprovalToken::meeting(MEETING, &body, 0);
    let refused = rig
        .broker
        .request(EgressRequest {
            purpose: Purpose::CloudStt { provider_id: STT },
            method: http::Method::POST,
            url: url.clone(),
            headers: HeaderMap::new(),
            body,
            data_classes: DataClasses::AUDIO,
            approval,
        })
        .await;
    assert_eq!(refused.err(), Some(EgressError::Approval));
    assert!(rig.server.seen().is_empty());
    // CloudRequest is text only: it cannot carry audio at all (its payload
    // type has no audio constructor), so the preview never shows audio.
    let _: fn(CloudRequest) = |_| {};
}

/// The speech-to-text key check: a GET with nothing in it, ledgered as
/// `cloud_stt` with approval `system`.
#[tokio::test]
async fn the_stt_key_check_carries_nothing() {
    let rig = rig(0).await;
    let url = Url::parse("https://api.stt.test/v1/models").expect("url");
    rig.broker
        .stt_account_get(STT, url, HeaderMap::new())
        .await
        .expect("get")
        .bytes()
        .await
        .expect("read");
    let record = rig.ledger.records().pop().expect("record");
    assert_eq!(record.purpose, "cloud_stt");
    assert_eq!(record.approval, "system");
    assert_eq!(record.data_classes, 0);
    assert_eq!(record.provider_id, Some(STT));
    assert_eq!(record.audio_ms, None);
    assert_eq!(rig.server.seen()[0].body.len(), 0);
}
