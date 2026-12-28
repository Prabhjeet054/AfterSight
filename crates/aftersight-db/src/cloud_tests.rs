//! Standing grants and the monthly spend through the writer (P2-12, ADR 0047).

use std::sync::Arc;

use aftersight_core::{Metrics, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::{
    CaptureDb, CloudProviderWrite, DbError, GrantTake, GrantWrite, NopMediaCleanup, WriteError,
    WriterSecrets, GRANT_MAX_MS,
};

fn open(dir: &std::path::Path) -> CaptureDb {
    let master = MasterKey::generate().expect("rng");
    let key = |class| derive_key(&master, class, b"").expect("key class");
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

async fn provider(db: &CaptureDb) -> i64 {
    db.writer()
        .insert_cloud_provider(CloudProviderWrite {
            kind: "anthropic".to_owned(),
            base_url: "https://api.provider.example/v1".to_owned(),
            model: Some("model-x".to_owned()),
            secret_ref: "cloud.anthropic".to_owned(),
            enabled: true,
            created_at: 1_000,
            private_gateway: false,
            auth_header: "bearer".to_owned(),
        })
        .await
        .expect("provider")
}

fn grant(provider_id: i64, max_requests: u32, expires_at: i64) -> GrantWrite {
    GrantWrite {
        purpose: "cloud_llm".to_owned(),
        provider_id: Some(provider_id),
        data_classes: 1 | 8,
        max_requests,
        max_bytes: 10_000,
        created_at: 1_000,
        expires_at,
    }
}

fn take(provider_id: i64, data_classes: u32, bytes: u64, now_ms: i64) -> GrantTake {
    GrantTake {
        purpose: "cloud_llm".to_owned(),
        provider_id: Some(provider_id),
        data_classes,
        bytes,
        now_ms,
    }
}

#[tokio::test]
async fn a_grant_is_used_up_then_refuses() {
    let dir = tempfile::tempdir().expect("dir");
    let db = open(dir.path());
    let provider = provider(&db).await;
    let id = db.writer().create_grant(grant(provider, 3, 100_000)).await.expect("grant");
    for _ in 0..3 {
        assert_eq!(
            db.writer().take_grant(take(provider, 1, 100, 2_000)).await.expect("take"),
            Some(id)
        );
    }
    assert_eq!(
        db.writer().take_grant(take(provider, 1, 100, 2_000)).await.expect("take"),
        None,
        "the fourth"
    );
    let rows = db.reader().egress_grants().await.expect("list");
    assert_eq!((rows[0].used_requests, rows[0].used_bytes), (3, 300));
}

#[tokio::test]
async fn a_grant_covers_only_its_purpose_provider_classes_bytes_and_time() {
    let dir = tempfile::tempdir().expect("dir");
    let db = open(dir.path());
    let provider = provider(&db).await;
    let id = db.writer().create_grant(grant(provider, 10, 100_000)).await.expect("grant");
    let writer = db.writer();
    assert_eq!(
        writer.take_grant(take(provider, 2, 1, 2_000)).await.expect("take"),
        None,
        "audio is not named"
    );
    assert_eq!(
        writer.take_grant(take(provider + 1, 1, 1, 2_000)).await.expect("take"),
        None,
        "another provider"
    );
    assert_eq!(
        writer.take_grant(take(provider, 1, 10_001, 2_000)).await.expect("take"),
        None,
        "too many bytes"
    );
    assert_eq!(
        writer.take_grant(take(provider, 1, 1, 100_000)).await.expect("take"),
        None,
        "expired"
    );
    let mut stt = take(provider, 1, 1, 2_000);
    stt.purpose = "cloud_stt".to_owned();
    assert_eq!(writer.take_grant(stt).await.expect("take"), None, "another purpose");
    assert_eq!(writer.take_grant(take(provider, 8 | 1, 1, 2_000)).await.expect("take"), Some(id));
    assert!(writer.revoke_grant(id, 3_000).await.expect("revoke"));
    assert!(!writer.revoke_grant(id, 3_001).await.expect("again"), "already revoked");
    assert_eq!(
        writer.take_grant(take(provider, 1, 1, 3_000)).await.expect("take"),
        None,
        "revoked"
    );
}

#[tokio::test]
async fn grants_are_bounded_to_thirty_days_and_need_a_provider() {
    let dir = tempfile::tempdir().expect("dir");
    let db = open(dir.path());
    let provider = provider(&db).await;
    let writer = db.writer();
    let invalid =
        |result: Result<i64, WriteError>| matches!(result, Err(WriteError::Db(DbError::Invalid)));
    assert!(invalid(writer.create_grant(grant(provider, 1, 1_000 + GRANT_MAX_MS + 1)).await));
    assert!(invalid(writer.create_grant(grant(provider, 0, 5_000)).await));
    let mut lens = grant(provider, 1, 5_000);
    lens.purpose = "lens:3".to_owned();
    assert!(invalid(writer.create_grant(lens.clone()).await), "a lens grant has no provider");
    lens.provider_id = None;
    writer.create_grant(lens).await.expect("lens grant");
    writer.create_grant(grant(provider, 1, 1_000 + GRANT_MAX_MS)).await.expect("exactly 30 days");
}

#[tokio::test]
async fn spend_is_reserved_up_to_the_limit_per_month() {
    let dir = tempfile::tempdir().expect("dir");
    let db = open(dir.path());
    let writer = db.writer();
    assert!(writer.reserve_cloud_spend(202_612, 700_000, 1_000_000).await.expect("reserve"));
    assert!(!writer.reserve_cloud_spend(202_612, 300_001, 1_000_000).await.expect("reserve"));
    assert!(writer.reserve_cloud_spend(202_612, 300_000, 1_000_000).await.expect("reserve"));
    assert!(writer.reserve_cloud_spend(202_701, 1, 1_000_000).await.expect("new month"));
    assert_eq!(db.reader().cloud_spend(202_612).await.expect("spent"), 1_000_000);
    assert_eq!(db.reader().cloud_spend(202_611).await.expect("spent"), 0);
    assert!(matches!(
        writer.reserve_cloud_spend(202_613, 1, 10).await,
        Err(WriteError::Db(DbError::Invalid))
    ));
}

/// P2-13: providers are listed, their model and state change, a bad model or
/// header is refused, and deleting one takes its grants with it.
#[tokio::test]
async fn providers_are_listed_updated_and_deleted() {
    let dir = tempfile::tempdir().expect("dir");
    let db = open(dir.path());
    let id = provider(&db).await;
    let writer = db.writer();
    let gateway = writer
        .insert_cloud_provider(CloudProviderWrite {
            kind: "openai_compat".to_owned(),
            base_url: "https://llm.corp.example/openai/v1".to_owned(),
            model: None,
            secret_ref: "cloud.provider.2".to_owned(),
            enabled: false,
            created_at: 2_000,
            private_gateway: true,
            auth_header: "api_key".to_owned(),
        })
        .await
        .expect("gateway");
    let rows = db.reader().cloud_providers().await.expect("list");
    assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), [id, gateway]);
    assert!(rows[1].provider.private_gateway);
    assert_eq!(rows[1].provider.auth_header, "api_key");

    assert!(writer.set_cloud_provider_model(gateway, Some("gpt-x".to_owned())).await.expect("set"));
    assert!(writer.set_cloud_provider_enabled(gateway, true).await.expect("enable"));
    assert!(!writer.set_cloud_provider_model(99, None).await.expect("absent"));
    assert!(writer.set_cloud_provider_model(gateway, Some("has space".to_owned())).await.is_err());
    let row = db.reader().cloud_providers().await.expect("list").pop().expect("row");
    assert_eq!(row.provider.model.as_deref(), Some("gpt-x"));
    assert!(row.provider.enabled);

    let bad = CloudProviderWrite { auth_header: "cookie".to_owned(), ..row.provider.clone() };
    assert!(writer.insert_cloud_provider(bad).await.is_err());

    writer.create_grant(grant(gateway, 3, 10_000)).await.expect("grant");
    assert!(writer.delete_cloud_provider(gateway).await.expect("delete"));
    assert_eq!(db.reader().egress_grants().await.expect("grants").len(), 0);
    assert_eq!(db.reader().cloud_providers().await.expect("list").len(), 1);
}

/// P2-13: a chat session records who answers it; anything but `local` or
/// `cloud:<id>` is refused.
#[tokio::test]
async fn chat_sessions_record_their_provider() {
    let dir = tempfile::tempdir().expect("dir");
    let db = open(dir.path());
    let writer = db.writer();
    let local = writer.create_chat_session(10, "llama").await.expect("local");
    let cloud = writer.create_chat_session_for(11, "claude-x", "cloud:7").await.expect("cloud");
    for bad in ["cloud:", "cloud:07", "cloud:x", "remote", "cloud:1 ", "CLOUD:1"] {
        assert!(writer.create_chat_session_for(12, "m", bad).await.is_err(), "{bad}");
    }
    let (session, _) = db.reader().chat_session(cloud).await.expect("read").expect("row");
    assert_eq!(session.provider, "cloud:7");
    let (session, _) = db.reader().chat_session(local).await.expect("read").expect("row");
    assert_eq!(session.provider, "local");
}

/// P2-14: the one-time audio warning is kept per speech-to-text provider
/// (first time wins), and a meeting records the provider it was sent to;
/// deleting the provider clears the meeting's mark, not the meeting.
#[tokio::test(flavor = "multi_thread")]
async fn audio_warning_and_meeting_cloud_stt_are_recorded() {
    let dir = tempfile::tempdir().expect("dir");
    let db = open(dir.path());
    let writer = db.writer();
    let chat = provider(&db).await;
    let stt = writer
        .insert_cloud_provider(CloudProviderWrite {
            kind: "stt_deepgram".to_owned(),
            base_url: "https://api.deepgram.com/v1".to_owned(),
            model: Some("nova-3".to_owned()),
            secret_ref: "cloud.stt.1".to_owned(),
            enabled: true,
            created_at: 1_000,
            private_gateway: false,
            auth_header: "bearer".to_owned(),
        })
        .await
        .expect("stt provider");
    assert!(writer.ack_cloud_audio_warning(stt, 5_000).await.expect("ack"));
    assert!(writer.ack_cloud_audio_warning(stt, 9_000).await.expect("again"));
    assert!(
        !writer.ack_cloud_audio_warning(chat, 5_000).await.expect("chat"),
        "not an STT provider"
    );
    let rows = db.reader().cloud_providers().await.expect("rows");
    let acked = |id| rows.iter().find(|row| row.id == id).expect("row").audio_warning_acked_at;
    assert_eq!(acked(stt), Some(5_000));
    assert_eq!(acked(chat), None);

    let meeting = writer
        .start_meeting(crate::MeetingStart {
            app_bundle_id: None,
            title: None,
            started_at: 2_000,
            reason: crate::MeetingReason::Manual,
            consent_ack_id: None,
        })
        .await
        .expect("meeting");
    writer.set_meeting_cloud_stt(meeting, Some(stt)).await.expect("mark");
    assert!(writer.set_meeting_cloud_stt(meeting, Some(0)).await.is_err());
    let meetings = db.reader().meetings(0, i64::MAX).await.expect("meetings");
    assert_eq!(meetings[0].cloud_stt_provider_id, Some(stt));
    assert!(writer.delete_cloud_provider(stt).await.expect("delete"));
    let meetings = db.reader().meetings(0, i64::MAX).await.expect("meetings");
    assert_eq!(meetings.len(), 1);
    assert_eq!(meetings[0].cloud_stt_provider_id, None);
}
