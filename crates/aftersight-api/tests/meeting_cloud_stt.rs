//! P2-14 through the real server: `POST /v1/meetings/current/cloud-stt`
//! is admin, audited, only for the meeting in progress (the one the banner
//! shows), passes the daemon's refusals through with their `cloud_code`,
//! and answers 503 in a build without cloud speech to text. `GET /v1/audio`
//! carries the banner's view.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use aftersight_api::{
    create_token_local, serve, ApiConfig, ApiDeps, AudioControls, AudioRuntime, CatalogFuture,
    ClientError, CurrentMeeting, LocalClient, MeetingCloudStt, MeetingCloudSttControl,
    MeetingCloudSttError, MeetingCloudSttRequest, MeetingDecisionResult, RunningApi,
};
use aftersight_core::{
    HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock, TokenId,
};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};

const MEETING: i64 = 9;

struct Runtime;

impl AudioRuntime for Runtime {
    fn set_muted(&self, _: bool, _: Option<TokenId>) {}
    fn meeting(&self) -> Option<CurrentMeeting> {
        Some(CurrentMeeting { id: MEETING, notice_required: true, consented: true })
    }
    fn recording_ok(&self, _: Option<TokenId>) -> Option<i64> {
        Some(MEETING)
    }
    fn dont_record(&self, _: Option<TokenId>) -> Option<MeetingDecisionResult> {
        None
    }
    fn start_meeting(&self, _: Option<TokenId>) -> Option<i64> {
        None
    }
    fn stop_meeting(&self, _: Option<TokenId>) -> Option<i64> {
        None
    }
}

#[derive(Default)]
struct Control {
    calls: Mutex<Vec<(i64, bool, bool)>>,
    refuse: Mutex<Option<(&'static str, &'static str)>>,
}

fn view(meeting: i64, enabled: bool) -> MeetingCloudStt {
    MeetingCloudStt {
        meeting,
        provider: None,
        enabled,
        available: true,
        unavailable: None,
        warning_acknowledged: enabled,
        warning: Some("a warning naming Deepgram".to_owned()),
        consent_message: Some("a message naming Deepgram".to_owned()),
    }
}

impl MeetingCloudSttControl for Control {
    fn state(
        &self,
        meeting: CurrentMeeting,
    ) -> CatalogFuture<'_, Result<MeetingCloudStt, MeetingCloudSttError>> {
        Box::pin(async move { Ok(view(meeting.id, false)) })
    }

    fn set(
        &self,
        meeting: CurrentMeeting,
        enabled: bool,
        warning_acknowledged: bool,
        _actor: Option<TokenId>,
    ) -> CatalogFuture<'_, Result<MeetingCloudStt, MeetingCloudSttError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((meeting.id, enabled, warning_acknowledged));
            if let Some((code, message)) = *self.refuse.lock().unwrap() {
                return Err(MeetingCloudSttError::Refused(code, message));
            }
            Ok(view(meeting.id, enabled))
        })
    }
}

struct Rig {
    db: CaptureDb,
    audio: AudioControls,
    _running: RunningApi,
    admin: LocalClient,
    control: LocalClient,
    root: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn health() -> tokio::sync::watch::Receiver<HealthReport> {
    let (_tx, rx) =
        tokio::sync::watch::channel(HealthReport::from_observation(HealthObservation {
            state: HealthState::Running,
            reasons: Vec::new(),
            last_frame_persisted_at: Some(1),
            last_trigger_at: Some(1),
            progress_stale: false,
            metrics: Metrics::new().snapshot(),
            disk_free_bytes: Some(1),
            db_ok: true,
            permissions: Permissions { screen_recording: true, accessibility: true },
            recovery: None,
        }));
    rx
}

async fn rig(name: &str, control: Option<Arc<Control>>) -> Rig {
    let root = PathBuf::from(format!("/tmp/as-cloud-stt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("data")).unwrap();
    let master = MasterKey::generate().unwrap();
    let key = |class| derive_key(&master, class, b"").unwrap();
    let db = CaptureDb::open(
        &root.join("data"),
        &key(KeyClass::Db),
        WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        Arc::new(NopMediaCleanup),
        "0.3.0-test",
        &SystemClock,
        Arc::new(Metrics::new()),
        DEFAULT_READER_COUNT,
    )
    .unwrap();
    let audio = AudioControls::new(None);
    let mut deps = ApiDeps::local(
        db.reader().clone(),
        db.writer().clone(),
        key(KeyClass::TokenHmac),
        Arc::new(SystemClock),
        health(),
    );
    deps.audio = audio.clone();
    deps.meeting_cloud_stt = control.map(|control| control as Arc<dyn MeetingCloudSttControl>);
    let running = serve(
        ApiConfig {
            runtime_dir: root.join("run"),
            uds_enabled: true,
            tcp_enabled: false,
            tcp_port: 0,
        },
        deps,
    )
    .await
    .unwrap();
    let socket = running.socket_path().unwrap().to_path_buf();
    let client = |token: String| LocalClient::new(&socket).with_token(token);
    let admin = client(create_token_local(&socket, "app", "admin").await.unwrap());
    let control = client(create_token_local(&socket, "keys", "control").await.unwrap());
    Rig { db, audio, _running: running, admin, control, root }
}

fn request(meeting: i64, enabled: bool) -> MeetingCloudSttRequest {
    MeetingCloudSttRequest { meeting, enabled, warning_acknowledged: true }
}

fn error_of(result: Result<MeetingCloudStt, ClientError>) -> (u16, Option<String>) {
    match result {
        Err(ClientError::Api { status, cloud_code, .. }) => (status, cloud_code),
        other => panic!("expected an API error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_build_without_cloud_speech_to_text_answers_503() {
    let rig = rig("local-only", None).await;
    rig.audio.attach_runtime(Some(Arc::new(Runtime)));
    assert_eq!(error_of(rig.admin.meeting_cloud_stt(request(MEETING, true)).await).0, 503);
    let status = rig.admin.audio_status().await.unwrap();
    assert_eq!(status.meeting.map(|m| m.id), Some(MEETING));
    assert_eq!(status.cloud_stt, None, "the banner offers nothing");
}

#[tokio::test]
async fn only_the_meeting_in_progress_and_only_admin() {
    let control = Arc::new(Control::default());
    let rig = rig("switch", Some(Arc::clone(&control))).await;
    // No meeting.
    assert_eq!(
        error_of(rig.admin.meeting_cloud_stt(request(MEETING, true)).await),
        (409, Some("no_meeting".to_owned()))
    );
    assert_eq!(rig.admin.audio_status().await.unwrap().cloud_stt, None);
    rig.audio.attach_runtime(Some(Arc::new(Runtime)));
    // The banner showed another meeting.
    assert_eq!(
        error_of(rig.admin.meeting_cloud_stt(request(MEETING - 1, true)).await),
        (409, Some("meeting_changed".to_owned()))
    );
    // A control token may not send a meeting to the cloud.
    assert_eq!(error_of(rig.control.meeting_cloud_stt(request(MEETING, true)).await).0, 403);
    assert!(control.calls.lock().unwrap().is_empty(), "nothing reached the daemon");

    let on = rig.admin.meeting_cloud_stt(request(MEETING, true)).await.unwrap();
    assert!(on.enabled && on.meeting == MEETING);
    let status = rig.admin.audio_status().await.unwrap();
    assert_eq!(status.cloud_stt.map(|view| view.meeting), Some(MEETING));
    *control.refuse.lock().unwrap() = Some(("cloud_stt_warning", "acknowledge the warning"));
    assert_eq!(
        error_of(rig.admin.meeting_cloud_stt(request(MEETING, true)).await),
        (409, Some("cloud_stt_warning".to_owned()))
    );
    *control.refuse.lock().unwrap() = None;
    let off = rig.admin.meeting_cloud_stt(request(MEETING, false)).await.unwrap();
    assert!(!off.enabled);
    assert_eq!(
        *control.calls.lock().unwrap(),
        [(MEETING, true, true), (MEETING, true, true), (MEETING, false, true)]
    );
    let audited = rig
        .db
        .reader()
        .audit_log()
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.action == "meeting.cloud_stt")
        .count();
    assert!(audited >= 5, "every attempt is audited, refused ones included: {audited}");
}
