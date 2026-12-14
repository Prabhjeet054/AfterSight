//! The OS side of the audio enable flow (Prompt 12): the Microphone and
//! system-audio prompts, and the VAD and speech-to-text installs.
//!
//! The API calls these only inside a consent window ("I understand"), so
//! nothing here runs at startup, and the daemon never prompts on its own
//! (docs/testing/macos-audio-mic.md, item 5). This is the one file in the
//! daemon that may name a prompt-capable call (`tests/no_prompt.rs`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use aftersight_api::{
    AudioGrants, AudioPermissionKind, AudioPlatform, MicGrant, SystemAudioGrant,
    AUDIO_PERMISSION_TIMEOUT,
};
use aftersight_core::Clock;
use aftersight_db::DbWriter;
use aftersight_models::{
    CancellationToken, InstallReason, Manifest, ModelId, ModelStore, NoProgress,
};

/// The VAD model `audio_enable` installs (with [`InstallReason::AudioConsent`]).
pub const VAD_MODEL: &str = "silero-vad";

/// The daemon's [`AudioPlatform`].
pub struct DaemonAudio {
    data_dir: std::path::PathBuf,
    writer: DbWriter,
    clock: Arc<dyn Clock>,
    store: Mutex<Option<Arc<ModelStore>>>,
    system_requested: AtomicBool,
}

impl DaemonAudio {
    /// Creates nothing and asks nothing until a route calls it.
    #[must_use]
    pub fn new(data_dir: std::path::PathBuf, writer: DbWriter, clock: Arc<dyn Clock>) -> Self {
        Self {
            data_dir,
            writer,
            clock,
            store: Mutex::new(None),
            system_requested: AtomicBool::new(false),
        }
    }

    /// The verified model store. `None` while the bundled manifest does not
    /// verify (it is signed by a maintainer): models then cannot install,
    /// and audio cannot be turned on. Never a fallback (S14).
    fn store(&self) -> Option<Arc<ModelStore>> {
        let mut slot = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            let manifest = Manifest::bundled().ok()?;
            let store = ModelStore::new(&self.data_dir, manifest, Arc::clone(&self.clock)).ok()?;
            *slot = Some(Arc::new(store));
        }
        slot.clone()
    }

    fn system_grant(&self) -> SystemAudioGrant {
        if !system_supported() {
            SystemAudioGrant::Unsupported
        } else if self.system_requested.load(Ordering::SeqCst) {
            SystemAudioGrant::Requested
        } else {
            SystemAudioGrant::NotRequested
        }
    }
}

impl AudioPlatform for DaemonAudio {
    fn grants(&self) -> AudioGrants {
        AudioGrants { microphone: mic_grant(), system_audio: self.system_grant() }
    }

    fn request(
        &self,
        kind: AudioPermissionKind,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AudioGrants> + Send + '_>> {
        Box::pin(async move {
            let wait = AUDIO_PERMISSION_TIMEOUT.saturating_sub(std::time::Duration::from_secs(5));
            match kind {
                AudioPermissionKind::Microphone => ask_microphone(wait).await,
                AudioPermissionKind::SystemAudio => {
                    if system_supported() {
                        let asked = tokio::task::spawn_blocking(move || ask_system_audio(wait));
                        if asked.await.unwrap_or(false) {
                            self.system_requested.store(true, Ordering::SeqCst);
                        }
                    }
                }
            }
            self.grants()
        })
    }

    fn models_ready(&self, stt_model: &str) -> bool {
        let Some(store) = self.store() else {
            return false;
        };
        [VAD_MODEL, stt_model]
            .iter()
            .all(|id| ModelId::parse(id).is_some_and(|id| store.open(&id).is_ok()))
    }

    fn install_models(
        &self,
        stt_model: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            let Some(store) = self.store() else {
                tracing::warn!("the model manifest does not verify; audio models cannot install");
                return false;
            };
            let cancel = CancellationToken::new();
            // The VAD is installed under the audio consent; the speech model
            // is the one the user picked in the same flow.
            for (id, reason) in [
                (VAD_MODEL, InstallReason::AudioConsent),
                (stt_model.as_str(), InstallReason::UserAction),
            ] {
                let Some(id) = ModelId::parse(id) else {
                    return false;
                };
                if store.open(&id).is_ok() {
                    continue;
                }
                let installed = crate::models::install_model(
                    &store,
                    &self.writer,
                    self.clock.as_ref(),
                    &id,
                    reason,
                    &NoProgress,
                    &cancel,
                )
                .await;
                if installed.is_err() {
                    tracing::warn!(model = %id, "audio model install failed");
                    return false;
                }
            }
            true
        })
    }
}

#[cfg(target_os = "macos")]
fn mic_grant() -> MicGrant {
    use aftersight_audio_macos::{microphone_permission, MicPermission};
    match microphone_permission() {
        MicPermission::Authorized => MicGrant::Authorized,
        MicPermission::NotDetermined => MicGrant::NotDetermined,
        MicPermission::Restricted => MicGrant::Restricted,
        MicPermission::Denied => MicGrant::Denied,
    }
}

#[cfg(not(target_os = "macos"))]
const fn mic_grant() -> MicGrant {
    MicGrant::Denied
}

#[cfg(target_os = "macos")]
fn system_supported() -> bool {
    aftersight_audio_macos::system_audio_availability().is_ok()
}

#[cfg(not(target_os = "macos"))]
const fn system_supported() -> bool {
    false
}

/// The Microphone prompt (shown only when undetermined); waits for the
/// answer or `wait`.
#[cfg(target_os = "macos")]
async fn ask_microphone(wait: std::time::Duration) {
    let (done, answered) = tokio::sync::oneshot::channel::<bool>();
    let done = Mutex::new(Some(done));
    let asked = aftersight_audio_macos::request_microphone_access(move |granted| {
        if let Some(done) = done.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = done.send(granted);
        }
    });
    if asked.is_ok() {
        let _ = tokio::time::timeout(wait, answered).await;
    }
}

#[cfg(not(target_os = "macos"))]
async fn ask_microphone(_wait: std::time::Duration) {}

/// The system-audio prompt: macOS shows it when a process tap's aggregate
/// device first starts, and holds the start until the user answers. The
/// tap is global (excluding this process), its samples go to a ring that
/// is dropped unread, and it stops at once: nothing is kept. True when the
/// start returned (the decision is stored).
#[cfg(target_os = "macos")]
fn ask_system_audio(wait: std::time::Duration) -> bool {
    use aftersight_audio::{ring_for, AudioSource};
    use aftersight_audio_macos::{
        plan, system_audio_device, MacSystemAudio, SystemPlatform, SystemScope, Wake,
    };
    let Ok(audio) = MacSystemAudio::new(Arc::new(Wake::default())) else {
        return false;
    };
    let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(2);
    let Some(snapshot) = audio.snapshot(deadline()) else {
        return false;
    };
    let Some(tap) = plan(&SystemScope::Global, &[], &snapshot) else {
        return false;
    };
    audio.set_plan(tap);
    let rate = snapshot.tap_rate.or(snapshot.output.map(|output| output.sample_rate));
    let Some(rate) = rate else {
        return false;
    };
    let device = system_audio_device();
    let (producer, consumer) = ring_for(rate, 1);
    let started = audio.start(&device, producer, std::time::Instant::now() + wait).is_ok();
    let _ = audio.stop(&device, deadline());
    drop(consumer);
    started
}

#[cfg(not(target_os = "macos"))]
fn ask_system_audio(_wait: std::time::Duration) -> bool {
    false
}

/// The meeting controller as the API's [`aftersight_api::AudioRuntime`].
/// [`aftersight_api::AudioControls::attach_runtime`] takes it once the audio
/// pipeline runs (Prompt 23 wires the pipeline into the daemon).
#[allow(dead_code)] // Constructed by the audio wiring in Prompt 23.
pub struct MeetingRuntime(pub Arc<aftersight_audio::MeetingController>);

impl aftersight_api::AudioRuntime for MeetingRuntime {
    fn set_muted(&self, muted: bool, actor: Option<aftersight_core::TokenId>) {
        self.0.set_muted(muted, actor);
    }

    fn meeting(&self) -> Option<aftersight_api::CurrentMeeting> {
        self.0.current().map(|(meeting, notice_required, consented)| {
            aftersight_api::CurrentMeeting { id: meeting.as_raw(), notice_required, consented }
        })
    }

    fn recording_ok(&self, actor: Option<aftersight_core::TokenId>) -> Option<i64> {
        self.0.recording_ok(actor).map(aftersight_core::MeetingId::as_raw)
    }

    fn dont_record(
        &self,
        actor: Option<aftersight_core::TokenId>,
    ) -> Option<aftersight_api::MeetingDecisionResult> {
        self.0.dont_record(actor).map(|(meeting, forgotten)| {
            aftersight_api::MeetingDecisionResult {
                meeting: meeting.as_raw(),
                deleted_chunks: forgotten.chunks,
                deleted_transcripts: forgotten.transcripts,
                shredded_segments: forgotten.segments_shredded,
            }
        })
    }
    fn start_meeting(&self, actor: Option<aftersight_core::TokenId>) -> Option<i64> {
        self.0.manual_start(actor).map(aftersight_core::MeetingId::as_raw)
    }

    fn stop_meeting(&self, actor: Option<aftersight_core::TokenId>) -> Option<i64> {
        self.0.manual_stop(actor).map(aftersight_core::MeetingId::as_raw)
    }
}

#[cfg(test)]
mod tests {
    //! Testing prompt 12, item 1, on the daemon's real audio platform. It
    //! never calls `grants` or `request`: those reach macOS privacy (TCC).

    use std::path::Path;
    use std::sync::Arc;

    use aftersight_api::{AudioPlatform, SystemAudioGrant};
    use aftersight_config::{Settings, DEFAULT_STT_MODEL};
    use aftersight_core::{Metrics, SystemClock};
    use aftersight_crypto::{derive_key, KeyClass, MasterKey};
    use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};

    use super::{DaemonAudio, VAD_MODEL};

    fn files(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(files(&path));
            } else {
                out.push(path.display().to_string());
            }
        }
        out
    }

    #[tokio::test]
    async fn a_fresh_install_has_audio_off_asks_nothing_and_holds_no_models() {
        let settings = Settings::default();
        assert!(!settings.audio.enabled, "audio is off by default");
        assert_eq!(settings.consent.jurisdiction, "unset");

        let root = tempfile::tempdir().expect("temp");
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).expect("data");
        let master = MasterKey::generate().expect("rng");
        let secrets = WriterSecrets {
            media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("key class"),
            audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("key class"),
            audit_key: derive_key(&master, KeyClass::Audit, b"").expect("key class"),
        };
        let db = CaptureDb::open(
            &data,
            &derive_key(&master, KeyClass::Db, b"").expect("key class"),
            secrets,
            Arc::new(NopMediaCleanup),
            "0.1.0-test",
            &SystemClock,
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("open");
        let before = files(&data);

        // What boot does: build the platform. Then what `GET /v1/audio` and
        // `GET /v1/audio/permissions` read without prompting.
        let audio = DaemonAudio::new(data.clone(), db.writer().clone(), Arc::new(SystemClock));
        assert!(!audio.models_ready(DEFAULT_STT_MODEL), "no speech model on a fresh install");
        assert!(!audio.models_ready(VAD_MODEL), "no VAD on a fresh install");
        assert_ne!(audio.system_grant(), SystemAudioGrant::Requested, "system audio not asked");

        let after = files(&data);
        assert_eq!(before, after, "nothing was downloaded or written");
        assert!(after.iter().all(|path| !path.contains("models")), "{after:?}");
    }
}
