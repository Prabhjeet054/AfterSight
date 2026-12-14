//! Testing prompt 12 through the real server: the audio enable flow's order
//! is enforced by the daemon, every change is audited, `always` needs its
//! own confirmation, the indicator cannot be hidden while audio is on, and
//! the meeting banner's choices reach the audio runtime.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use aftersight_api::{
    create_token_local, serve, ApiConfig, ApiDeps, AudioConsentRequest, AudioControls, AudioGrants,
    AudioModeRequest, AudioPermissionKind, AudioPlatform, AudioRuntime, ClientError,
    CurrentMeeting, JurisdictionRequest, LocalClient, MeetingDecision, MeetingDecisionResult,
    MicGrant, ModelsState, RunningApi, SettingsHandle, SettingsPatch, SystemAudioGrant, UiPatch,
};
use aftersight_config::{AudioMode, ConsentRule, Settings};
use aftersight_core::{
    HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock, TokenId,
};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, DbError, NopMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};

/// Records every OS call, in order.
#[derive(Default)]
struct FakePlatform {
    calls: Mutex<Vec<&'static str>>,
    mic: Mutex<Option<MicGrant>>,
    installed: Mutex<bool>,
}

impl FakePlatform {
    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

impl AudioPlatform for FakePlatform {
    fn grants(&self) -> AudioGrants {
        AudioGrants {
            microphone: self.mic.lock().unwrap().unwrap_or(MicGrant::NotDetermined),
            system_audio: SystemAudioGrant::NotRequested,
        }
    }

    fn request(
        &self,
        kind: AudioPermissionKind,
    ) -> Pin<Box<dyn Future<Output = AudioGrants> + Send + '_>> {
        Box::pin(async move {
            match kind {
                AudioPermissionKind::Microphone => {
                    self.calls.lock().unwrap().push("request_microphone");
                    let mut mic = self.mic.lock().unwrap();
                    if mic.is_none() {
                        *mic = Some(MicGrant::Authorized);
                    }
                }
                AudioPermissionKind::SystemAudio => {
                    self.calls.lock().unwrap().push("request_system_audio");
                }
            }
            self.grants()
        })
    }

    fn models_ready(&self, _stt_model: &str) -> bool {
        *self.installed.lock().unwrap()
    }

    fn install_models(&self, stt_model: String) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            assert_eq!(stt_model, aftersight_config::DEFAULT_STT_MODEL);
            self.calls.lock().unwrap().push("install_models");
            *self.installed.lock().unwrap() = true;
            true
        })
    }
}

#[derive(Default)]
struct FakeRuntime {
    calls: Mutex<Vec<(&'static str, Option<TokenId>)>>,
}

impl AudioRuntime for FakeRuntime {
    fn set_muted(&self, muted: bool, actor: Option<TokenId>) {
        self.calls.lock().unwrap().push((if muted { "mute" } else { "unmute" }, actor));
    }
    fn meeting(&self) -> Option<CurrentMeeting> {
        Some(CurrentMeeting { id: 9, notice_required: true, consented: false })
    }
    fn recording_ok(&self, actor: Option<TokenId>) -> Option<i64> {
        self.calls.lock().unwrap().push(("recording_ok", actor));
        Some(9)
    }
    fn dont_record(&self, actor: Option<TokenId>) -> Option<MeetingDecisionResult> {
        self.calls.lock().unwrap().push(("dont_record", actor));
        Some(MeetingDecisionResult {
            meeting: 9,
            deleted_chunks: 4,
            deleted_transcripts: 7,
            shredded_segments: 1,
        })
    }
    fn start_meeting(&self, actor: Option<TokenId>) -> Option<i64> {
        self.calls.lock().unwrap().push(("start", actor));
        Some(9)
    }
    fn stop_meeting(&self, actor: Option<TokenId>) -> Option<i64> {
        self.calls.lock().unwrap().push(("stop", actor));
        Some(9)
    }
}

struct Rig {
    db: CaptureDb,
    platform: Arc<FakePlatform>,
    audio: AudioControls,
    settings: SettingsHandle,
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

async fn rig(name: &str) -> Rig {
    let root = PathBuf::from(format!("/tmp/as-audio-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["data", "config"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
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
        "0.2.0-test",
        &SystemClock,
        Arc::new(Metrics::new()),
        DEFAULT_READER_COUNT,
    )
    .unwrap();
    let platform = Arc::new(FakePlatform::default());
    let audio = AudioControls::new(Some(platform.clone()));
    let mut deps = ApiDeps::local(
        db.reader().clone(),
        db.writer().clone(),
        key(KeyClass::TokenHmac),
        Arc::new(SystemClock),
        health(),
    );
    let settings = SettingsHandle::persisted(Settings::default(), root.join("config"));
    deps.settings = settings.clone();
    deps.audio = audio.clone();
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
    Rig { db, platform, audio, settings, _running: running, admin, control, root }
}

fn status_of(result: Result<impl std::fmt::Debug, ClientError>) -> u16 {
    match result {
        Err(ClientError::Api { status, .. }) => status,
        other => panic!("expected an API error, got {other:?}"),
    }
}

fn consent(jurisdiction: &str, mode: AudioMode) -> AudioConsentRequest {
    AudioConsentRequest {
        jurisdiction: jurisdiction.to_owned(),
        mode,
        understood: true,
        text_version: aftersight_config::AUDIO_NOTICE_VERSION,
        confirm_always: false,
    }
}

impl Rig {
    async fn audits(&self) -> Vec<(String, Option<String>, String)> {
        self.db
            .reader()
            .audit_log()
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.action.starts_with("audio.") || row.action.starts_with("meeting."))
            .map(|row| (row.action, row.target, row.result))
            .collect()
    }

    async fn acks(&self) -> Vec<(String, String, i64)> {
        self.db
            .reader()
            .read(|conn| {
                let mut statement = conn
                    .prepare(
                        "SELECT kind, jurisdiction, text_version FROM consent_acks ORDER BY id",
                    )
                    .map_err(|_| DbError::Operation)?;
                let rows = statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .map_err(|_| DbError::Operation)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
            })
            .await
            .unwrap()
    }

    /// The whole enable flow, in order.
    async fn enable(&self, jurisdiction: &str) {
        self.admin.audio_consent(&consent(jurisdiction, AudioMode::MeetingsOnly)).await.unwrap();
        let mic = self.admin.audio_request_permission(AudioPermissionKind::Microphone).await;
        assert_eq!(mic.unwrap().microphone, MicGrant::Authorized);
        self.admin.audio_request_permission(AudioPermissionKind::SystemAudio).await.unwrap();
        self.admin.audio_install_models().await.unwrap();
        for _ in 0..100 {
            if self.admin.audio_status().await.unwrap().models == ModelsState::Ready {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let on = self.admin.audio_enable().await.unwrap();
        assert!(on.enabled && on.recording_possible);
    }
}

/// Item 1: a fresh install has audio off, asked nothing, installed nothing.
/// Item 2 (daemon side): no prompt and no model before "I understand".
#[tokio::test]
async fn nothing_prompts_or_downloads_before_i_understand() {
    let rig = rig("order").await;
    let fresh = rig.admin.audio_status().await.unwrap();
    assert!(!fresh.enabled && !fresh.muted && !fresh.recording_possible);
    assert_eq!(fresh.jurisdiction, "unset");
    assert_eq!(fresh.models, ModelsState::Missing);
    assert_eq!(fresh.consent_window, None);
    assert_eq!(
        rig.admin.audio_permissions().await.unwrap().microphone,
        MicGrant::NotDetermined,
        "reading the grants never prompts"
    );

    for refused in [
        status_of(rig.admin.audio_request_permission(AudioPermissionKind::Microphone).await),
        status_of(rig.admin.audio_request_permission(AudioPermissionKind::SystemAudio).await),
        status_of(rig.admin.audio_install_models().await),
        status_of(rig.admin.audio_enable().await),
    ] {
        assert_eq!(refused, 409);
    }
    // A bad "I understand" opens nothing.
    assert_eq!(
        status_of(rig.admin.audio_consent(&consent("unset", AudioMode::MeetingsOnly)).await),
        400
    );
    assert_eq!(
        status_of(rig.admin.audio_consent(&consent("XX-YY", AudioMode::MeetingsOnly)).await),
        400
    );
    let mut not_understood = consent("US-CA", AudioMode::MeetingsOnly);
    not_understood.understood = false;
    assert_eq!(status_of(rig.admin.audio_consent(&not_understood).await), 400);
    let mut old_text = consent("US-CA", AudioMode::MeetingsOnly);
    old_text.text_version = 0;
    assert_eq!(status_of(rig.admin.audio_consent(&old_text).await), 400);
    assert_eq!(status_of(rig.admin.audio_consent(&consent("US-CA", AudioMode::Always)).await), 409);
    assert_eq!(
        status_of(rig.control.audio_consent(&consent("US-CA", AudioMode::MeetingsOnly)).await),
        403,
        "consent needs the admin (app) token"
    );
    assert_eq!(rig.platform.calls(), Vec::<&str>::new(), "no prompt, no download");
    assert!(rig.acks().await.is_empty());
    assert!(!rig.settings.get().audio.enabled);

    rig.enable("US-CA").await;
    assert_eq!(
        rig.platform.calls(),
        ["request_microphone", "request_system_audio", "install_models"]
    );
    assert_eq!(rig.acks().await, [("audio_enable".to_owned(), "US-CA".to_owned(), 1)]);
    let settings = rig.settings.get();
    assert!(settings.audio.enabled);
    assert_eq!(settings.audio.mode, AudioMode::MeetingsOnly);
    assert_eq!(settings.consent.jurisdiction, "US-CA");
    assert_eq!(settings.consent.notice_text_version, 1);
    let on = rig.admin.audio_status().await.unwrap();
    assert_eq!(on.rule, ConsentRule::AllParty);
    assert_eq!(on.consent_window, None, "the window closes once used");
    assert_eq!(
        rig.audits().await,
        [
            // The refused steps are on record too.
            ("audio.permission_request".to_owned(), None, "error".to_owned()),
            ("audio.permission_request".to_owned(), None, "error".to_owned()),
            ("audio.models_install".to_owned(), None, "error".to_owned()),
            ("audio.consent".to_owned(), Some("US-CA".to_owned()), "ok".to_owned()),
            ("audio.permission_request".to_owned(), None, "ok".to_owned()),
            ("audio.permission_request".to_owned(), None, "ok".to_owned()),
            ("audio.models_install".to_owned(), None, "ok".to_owned()),
            ("audio.enable".to_owned(), Some("US-CA meetings_only".to_owned()), "ok".to_owned()),
        ]
    );
}

#[tokio::test]
async fn enable_needs_the_microphone() {
    let rig = rig("denied").await;
    *rig.platform.mic.lock().unwrap() = Some(MicGrant::Denied);
    *rig.platform.installed.lock().unwrap() = true;
    rig.admin.audio_consent(&consent("US-NY", AudioMode::MicOnly)).await.unwrap();
    rig.admin.audio_request_permission(AudioPermissionKind::Microphone).await.unwrap();
    assert_eq!(status_of(rig.admin.audio_enable().await), 409);
    assert!(!rig.settings.get().audio.enabled);
    assert!(rig.acks().await.is_empty(), "no ack without the microphone");
}

/// Item 5: with audio on, the indicator cannot be hidden.
/// Item 6: `always` without its confirmation fails; with it, it is audited.
#[tokio::test]
async fn the_indicator_stays_and_always_needs_confirmation() {
    let rig = rig("modes").await;
    rig.enable("US-NY").await;
    let hide = SettingsPatch {
        confirm_weaken: true,
        ui: Some(UiPatch { show_menu_bar_indicator: Some(false), ..UiPatch::default() }),
        ..SettingsPatch::default()
    };
    // With screen capture off, only audio keeps it shown.
    let screen_off = SettingsPatch {
        capture: Some(aftersight_api::CapturePatch {
            enabled: Some(false),
            ..aftersight_api::CapturePatch::default()
        }),
        ..SettingsPatch::default()
    };
    rig.admin.update_settings(&screen_off).await.unwrap();
    assert_eq!(status_of(rig.admin.update_settings(&hide).await), 400);
    assert!(rig.settings.get().ui.show_menu_bar_indicator);

    let always = AudioModeRequest { mode: AudioMode::Always, confirm_always: false };
    assert_eq!(status_of(rig.admin.audio_mode(&always).await), 409);
    assert_eq!(rig.settings.get().audio.mode, AudioMode::MeetingsOnly);
    let confirmed = AudioModeRequest { mode: AudioMode::Always, confirm_always: true };
    assert_eq!(rig.admin.audio_mode(&confirmed).await.unwrap().mode, AudioMode::Always);
    assert_eq!(rig.settings.get().consent.always_mode_version, 1);
    let back = AudioModeRequest { mode: AudioMode::MicOnly, confirm_always: false };
    rig.admin.audio_mode(&back).await.unwrap();

    let place =
        JurisdictionRequest { jurisdiction: "DE".to_owned(), understood: true, text_version: 1 };
    rig.admin.audio_jurisdiction(&place).await.unwrap();
    rig.admin
        .audio_meeting_notice(&aftersight_api::MeetingNoticeRequest {
            level: aftersight_config::MeetingNoticeLevel::AlwaysAsk,
        })
        .await
        .unwrap();
    rig.admin.audio_disable().await.unwrap();
    // With audio off it may be hidden again.
    rig.admin.update_settings(&hide).await.unwrap();

    let audits: Vec<_> = rig
        .audits()
        .await
        .into_iter()
        .skip(5)
        .map(|(action, target, _)| (action, target.unwrap_or_default()))
        .collect();
    let expect = [
        ("audio.mode", "always"),
        ("audio.mode", "mic_only"),
        ("audio.jurisdiction", "DE"),
        ("audio.meeting_notice", "always_ask"),
        ("audio.disable", "off"),
    ];
    assert_eq!(
        audits,
        expect.map(|(action, target)| (action.to_owned(), target.to_owned())),
        "the refused always change wrote nothing"
    );
    let acks = rig.acks().await;
    assert_eq!(acks.last().unwrap().1, "DE", "a new place is acknowledged again");
}

/// Mute and the banner's choices go to the runtime with the caller.
#[tokio::test]
async fn mute_and_the_meeting_choices_reach_the_runtime() {
    let rig = rig("runtime").await;
    // No runtime yet: nothing to decide, but the attempt is audited.
    assert_eq!(status_of(rig.control.meeting_decision(MeetingDecision::DontRecord).await), 409);
    let muted = rig.control.audio_mute(true).await.unwrap();
    assert!(muted.muted);
    assert!(rig.admin.audio_status().await.unwrap().muted);

    let runtime = Arc::new(FakeRuntime::default());
    rig.audio.attach_runtime(Some(runtime.clone()));
    let status = rig.admin.audio_status().await.unwrap();
    assert_eq!(status.meeting.map(|meeting| meeting.id), Some(9));
    let ok = rig.control.meeting_decision(MeetingDecision::RecordingOk).await.unwrap();
    assert_eq!(ok.meeting, 9);
    let gone = rig.control.meeting_decision(MeetingDecision::DontRecord).await.unwrap();
    assert_eq!((gone.deleted_chunks, gone.deleted_transcripts, gone.shredded_segments), (4, 7, 1));
    rig.control.audio_mute(false).await.unwrap();
    let calls: Vec<_> = runtime.calls.lock().unwrap().iter().map(|call| call.0).collect();
    assert_eq!(calls, ["mute", "recording_ok", "dont_record", "unmute"], "attach replays the mute");
    assert!(runtime.calls.lock().unwrap()[1].1.is_some(), "the caller is the actor");
    assert_eq!(
        rig.audits().await,
        [
            ("meeting.dont_record".to_owned(), None, "no_meeting".to_owned()),
            ("audio.mute".to_owned(), Some("audio".to_owned()), "ok".to_owned()),
        ],
        "with a runtime attached, the runtime writes the rows"
    );

    // Testing prompt 12, item 7, through the route ⌥⌘M calls: the runtime's
    // gate is closed before the daemon answers, well inside 500 ms.
    let started = std::time::Instant::now();
    assert!(rig.control.audio_mute(true).await.unwrap().muted);
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_millis(500), "mute took {took:?}");
    assert_eq!(runtime.calls.lock().unwrap().last().map(|call| call.0), Some("mute"));
}

#[tokio::test]
async fn the_picker_lists_legal_audio_with_the_consent_message() {
    let rig = rig("list").await;
    let list = rig.admin.audio_jurisdictions().await.unwrap();
    assert_eq!(list.jurisdictions.len(), 68);
    assert_eq!(list.notice_version, 1);
    assert!(list.consent_message.contains("local note-taker"));
    let ca = list.jurisdictions.iter().find(|row| row.code == "US-CA").unwrap();
    assert_eq!((ca.name.as_str(), ca.rule), ("California", ConsentRule::AllParty));
}
