//! P2-14: the meeting banner's cloud speech-to-text switch with the real
//! database, secret store and egress broker, against a local HTTPS host that
//! speaks Deepgram's wire format. No real provider is called.

#![allow(clippy::too_many_lines)] // One scenario, end to end.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_api::{
    CurrentMeeting, MeetingCloudSttControl as _, MeetingCloudSttError, SettingsHandle,
};
use aftersight_audio::{AudioChunk16k, AudioDeviceId, DeviceKind, SttOptions};
use aftersight_config::{CloudSttProvider, Settings};
use aftersight_core::{AudioChunkId, Clock as _, MeetingId, Metrics, SystemClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    CaptureDb, CloudProviderWrite, MeetingReason, MeetingStart, NopMediaCleanup, WriterSecrets,
};
use aftersight_egress::{CloudKind, EgressConfig, Url};
use aftersight_models_testkit::{Route, StreamRoute, TestHost};
use secrecy::SecretString;

use crate::cloud_stt::{CloudSttRoutes, DaemonMeetingCloudStt, MeetingCloudSttDeps};
use crate::egress::{DbAudit, DbLedger};

const BASE: &str = "https://api.provider.test/v1";
/// Not shaped like any provider's real keys.
const KEY: &str = "mock-key-5d1e8b3a90c247f6";
const SECRET: &str = "cloud.stt.1.0";

fn open_db(dir: &std::path::Path, master: &MasterKey) -> CaptureDb {
    let key = |class| derive_key(master, class, b"").expect("key class");
    std::fs::create_dir_all(dir).expect("db dir");
    CaptureDb::open(
        dir,
        &key(KeyClass::Db),
        WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        Arc::new(NopMediaCleanup),
        "0.3.0-p2-14",
        &SystemClock,
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open")
}

fn refused_code(
    result: Result<aftersight_api::MeetingCloudStt, MeetingCloudSttError>,
) -> &'static str {
    match result {
        Err(MeetingCloudSttError::Refused(code, _)) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A 3 s chunk of the meeting with speech at 0.5 to 2.5 s.
fn chunk(meeting: MeetingId) -> AudioChunk16k {
    #[allow(clippy::cast_precision_loss)]
    let samples: Vec<f32> = (0..48_000).map(|i| ((i as f32) * 0.05).sin() * 0.3).collect();
    AudioChunk16k {
        device: AudioDeviceId::from_uid("test-mic"),
        kind: DeviceKind::Mic,
        start_ts: SystemClock.now_ms(),
        samples: Arc::from(samples),
        speech_ms: 2_000,
        speech_spans: Arc::from(vec![(500, 2_500)]),
        meeting: Some(meeting),
    }
}

/// P2-14 items 1, 2, 3 and 6 through the daemon: every precondition is
/// enforced, the warning is recorded once, the opt-in is per meeting, the
/// chunk goes out through the broker as `cloud_stt` / audio /
/// `meeting:<id>`, and the ledger row in the database holds the provider and
/// the audio length, never the key or the audio.
#[tokio::test(flavor = "multi_thread")]
async fn the_banner_switch_enforces_every_precondition_and_sends_through_the_broker() {
    let root = tempfile::tempdir().expect("dir");
    let master = MasterKey::generate().expect("rng");
    let db = open_db(&root.path().join("data"), &master);
    let config_dir = root.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    let secrets = Arc::new(
        aftersight_secrets::SecretStore::open(
            &root.path().join("data/secrets.db"),
            &master,
            Arc::new(SystemClock),
        )
        .expect("secrets"),
    );
    let host = TestHost::start().await;
    host.route(
        &format!(
            "{BASE}/listen?model=nova-3&language=multi&punctuate=true&smart_format=true\
             &utterances=true&mip_opt_out=true"
        ),
        Route::Stream(StreamRoute::status(
            200,
            br#"{"results":{"utterances":[{"start":0.1,"end":1.9,"transcript":"ship it friday"}]}}"#,
        )),
    );
    let broker = host.broker_with(
        EgressConfig { offline: false, ..EgressConfig::default() },
        Arc::new(DbLedger(db.writer().clone())),
        Arc::new(DbAudit { writer: db.writer().clone(), clock: Arc::new(SystemClock) }),
    );
    let mut settings = Settings::default();
    settings.cloud.monthly_budget_usd = 5;
    let handle = SettingsHandle::memory(settings.clone());
    broker.set_cloud_policy(5, settings.cloud.approval);

    let provider_id = db
        .writer()
        .insert_cloud_provider(CloudProviderWrite {
            kind: "stt_deepgram".to_owned(),
            base_url: BASE.to_owned(),
            model: Some("nova-3".to_owned()),
            secret_ref: SECRET.to_owned(),
            enabled: true,
            created_at: 1_000,
            private_gateway: false,
            auth_header: "bearer".to_owned(),
        })
        .await
        .expect("provider");
    broker
        .set_cloud_endpoint(CloudKind::Stt, provider_id, &Url::parse(BASE).expect("url"))
        .expect("endpoint");
    secrets.put(SECRET, SecretString::from(KEY.to_owned())).expect("key");
    let meeting_id = db
        .writer()
        .start_meeting(MeetingStart {
            app_bundle_id: None,
            title: None,
            started_at: 1_000,
            reason: MeetingReason::Manual,
            consent_ack_id: None,
        })
        .await
        .expect("meeting");
    let routes = Arc::new(CloudSttRoutes::new(Arc::clone(&broker)));
    let control = DaemonMeetingCloudStt::new(MeetingCloudSttDeps {
        reader: db.reader().clone(),
        writer: db.writer().clone(),
        broker: Arc::clone(&broker),
        secrets: Arc::clone(&secrets),
        settings: handle.clone(),
        clock: Arc::new(SystemClock),
        config_dir,
        routes: Arc::clone(&routes),
        runtime: tokio::runtime::Handle::current(),
    });
    let waiting =
        CurrentMeeting { id: meeting_id.as_raw(), notice_required: true, consented: false };
    let consented = CurrentMeeting { consented: true, ..waiting };

    // No provider chosen: not offered at all.
    let state = control.state(consented).await.expect("state");
    assert_eq!(state.provider, None);
    assert_eq!(state.unavailable.as_deref(), Some("cloud_not_configured"));
    assert_eq!(
        refused_code(control.set(consented, true, true, None).await),
        "cloud_not_configured"
    );

    settings.cloud.stt_provider = CloudSttProvider::Deepgram;
    handle.replace(settings.clone()).expect("settings");
    // All-party, before "Recording OK": unavailable.
    let state = control.state(waiting).await.expect("state");
    assert_eq!(state.provider.as_ref().map(|p| p.name.as_str()), Some("Deepgram"));
    assert_eq!(state.unavailable.as_deref(), Some("consent_required"));
    assert!(state.consent_message.as_deref().is_some_and(|m| m.contains("Deepgram")));
    assert!(state.warning.as_deref().is_some_and(|w| w.contains("Deepgram")));
    assert_eq!(refused_code(control.set(waiting, true, true, None).await), "consent_required");
    // One-party with no acknowledged notice on the meeting: unavailable too.
    let reminder = CurrentMeeting { notice_required: false, consented: false, ..waiting };
    assert_eq!(refused_code(control.set(reminder, true, true, None).await), "consent_required");

    // Offline, then a zero budget: unavailable.
    broker.set_offline(true, None).await.expect("offline");
    assert_eq!(refused_code(control.set(consented, true, true, None).await), "cloud_offline");
    let admin = aftersight_egress::AdminAction { actor_token_id: Some(1) };
    broker.set_offline(false, Some(admin)).await.expect("online");
    settings.cloud.monthly_budget_usd = 0;
    handle.replace(settings.clone()).expect("settings");
    assert_eq!(refused_code(control.set(consented, true, true, None).await), "cloud_budget");
    settings.cloud.monthly_budget_usd = 5;
    handle.replace(settings.clone()).expect("settings");

    // The one-time warning must be acknowledged.
    let state = control.state(consented).await.expect("state");
    assert!(state.available && !state.warning_acknowledged && !state.enabled);
    assert_eq!(refused_code(control.set(consented, true, false, None).await), "cloud_stt_warning");
    assert!(routes.for_meeting(meeting_id).is_none());
    assert_eq!(broker.meeting_stt(meeting_id.as_raw()), None);

    let state = control.set(consented, true, true, None).await.expect("on");
    assert!(state.enabled && state.warning_acknowledged);
    let rows = db.reader().cloud_providers().await.expect("rows");
    assert!(rows[0].audio_warning_acked_at.is_some(), "recorded once, per provider");
    let meetings = db.reader().meetings(i64::MAX, i64::MAX).await.expect("meetings");
    assert_eq!(meetings[0].cloud_stt_provider_id, Some(provider_id));
    assert_eq!(broker.meeting_stt(meeting_id.as_raw()), Some(provider_id));
    // Another meeting is not opted in.
    assert!(routes.for_meeting(MeetingId::from_raw(meeting_id.as_raw() + 1)).is_none());

    // A chunk goes out from a plain thread, as the STT worker sends it.
    let client = routes.for_meeting(meeting_id).expect("client");
    let sent = std::thread::spawn(move || {
        client.transcribe(
            AudioChunkId::from_raw(1),
            &chunk(meeting_id),
            &SttOptions::default(),
            Instant::now() + Duration::from_secs(20),
        )
    })
    .join()
    .expect("thread")
    .expect("transcribed");
    assert_eq!(sent[0].text, "ship it friday");
    let seen = host.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].path.contains("mip_opt_out=true"));
    let ledger = db.reader().egress_ledger(0, i64::MAX, None, 10).await.expect("ledger");
    let row = &ledger.last().expect("row").row;
    assert_eq!(row.purpose, "cloud_stt");
    assert_eq!(row.data_classes, 16);
    assert_eq!(row.approval.as_deref(), Some(format!("meeting:{}", meeting_id.as_raw()).as_str()));
    assert_eq!(row.provider_id, Some(provider_id));
    assert_eq!(row.audio_ms, Some(2_400));
    assert_eq!(row.outcome, "ok");
    assert!(!format!("{row:?}").contains(KEY));
    assert_eq!(db.writer().verify_egress_chain().await.expect("chain"), None);

    // Off: nothing more is sent; the meeting row keeps where audio went.
    let state = control.set(consented, false, false, None).await.expect("off");
    assert!(!state.enabled);
    assert!(routes.for_meeting(meeting_id).is_none());
    assert_eq!(broker.meeting_stt(meeting_id.as_raw()), None);
    let meetings = db.reader().meetings(i64::MAX, i64::MAX).await.expect("meetings");
    assert_eq!(meetings[0].cloud_stt_provider_id, Some(provider_id));
}
