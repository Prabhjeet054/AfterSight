// Callers live in the macOS boot path, so Linux clippy sees this module unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
//! The audio stack in the daemon (Phase 1 Prompt 23): pipeline, microphone
//! and system-audio supervisors, meeting detector, and the
//! [`AudioSupervisor`] over them.
//!
//! Portable: the platform (Core Audio on macOS, mocks in tests) comes in as
//! [`AudioPlatform`] and the models as [`AudioEngines`]. Nothing here touches
//! screen capture. A start that fails leaves no thread running and is
//! reported as `Disabled(start_failed)`; screen capture is unaffected.
//!
//! Shutdown is three explicit steps, called in [`crate::shutdown_plan`]
//! order: [`AudioStack::stop_sources`] releases the devices (each device's
//! partial chunk is cut and handed over as it stops),
//! [`AudioStack::flush_chunker`] cuts anything left and lets the persist
//! thread store it, and [`AudioStack::stop_stt`] stops speech to text after
//! the chunk in hand. Chunks not transcribed stay `pending` in the database
//! for the next start's backfill.

use std::sync::{Arc, Mutex, PoisonError};

use aftersight_audio::{
    AudioDeviceId, AudioError, AudioGate, AudioParts, AudioPipeline, AudioSource, AudioStore,
    AudioSystemState, DeviceKind, Diarizer, GatePolicy, MeetingCapture, MeetingConfig,
    MeetingController, MeetingPoller, MeetingSignalSource, MeetingStore, MeetingTimings,
    PipelineConfig, SttEngine, VadFactory, Workers, MEETING_POLL,
};
pub(crate) use aftersight_audio_macos::BrowserUrls;
use aftersight_audio_macos::{
    MicConfig, MicHealth, MicParts, MicReason, MicSupervisor, MicWorker, SystemConfig,
    SystemHealth, SystemParts, SystemPlatform, SystemReason, SystemScope, SystemSupervisor,
    SystemWorker,
};
#[cfg(all(test, target_os = "macos"))]
pub(crate) use aftersight_audio_macos::{MicPermission, MicSnapshot};
/// The microphone platform seam (the daemon's tests give a fake device
/// list through it). None of these can ask the user for anything.
pub(crate) use aftersight_audio_macos::{MicPlatform, Wake};
use aftersight_config::{AudioMode, Settings};
use aftersight_core::{AudioDeviceKind, AudioReason, Clock, HealthState, Metrics};
use aftersight_governor::Governor;

use crate::audio_supervisor::{AudioEffect, AudioSample, DeviceSample};

/// The platform's audio parts. Created only after consent, permission and
/// the start gate allow audio.
pub(crate) struct AudioPlatform {
    /// Microphones: the pipeline source and the supervisor's view.
    pub mic_source: Arc<dyn AudioSource>,
    pub mic_platform: Arc<dyn MicPlatform>,
    pub mic_wake: Arc<Wake>,
    /// System audio, when the setting is on, the mode is not `mic_only`,
    /// and this Mac can tap.
    pub system: Option<SystemAudio>,
}

/// System audio's parts.
pub(crate) struct SystemAudio {
    pub source: Arc<dyn AudioSource>,
    pub platform: Arc<dyn SystemPlatform>,
    pub wake: Arc<Wake>,
}

/// Models, loaded from the verified store.
pub(crate) struct AudioEngines {
    pub vad: VadFactory,
    pub stt: Arc<dyn SttEngine>,
    /// The smallest installed Whisper, for thermal pressure.
    pub smallest_stt: Option<Arc<dyn SttEngine>>,
    pub diarizer: Option<Arc<dyn Diarizer>>,
    /// Parakeet was chosen and Whisper runs.
    pub stt_fallback: bool,
}

/// Builds the chunk and meeting stores over the stack's gate (the store
/// asks the gate once more before it writes).
pub(crate) type StoreFactory =
    Box<dyn FnOnce(&AudioGate) -> (Arc<dyn AudioStore>, Arc<dyn MeetingStore>) + Send>;

/// What the stack needs from the daemon.
pub(crate) struct AudioDeps {
    pub settings: Settings,
    pub stores: StoreFactory,
    pub system_state: Arc<dyn AudioSystemState>,
    pub metrics: Arc<Metrics>,
    pub governor: Arc<Governor>,
    pub clock: Arc<dyn Clock>,
    /// Cloud speech to text for opted-in meetings (P2-14); `None` keeps
    /// every chunk local.
    pub cloud_stt: Option<Arc<dyn aftersight_audio::cloud::CloudSttRouter>>,
}

/// Opens and closes devices with meetings in `meetings_only` mode.
struct DeviceCapture {
    mic: MicSupervisor,
    system: Option<SystemSupervisor>,
}

impl MeetingCapture for DeviceCapture {
    fn start(&self, app: Option<&str>) {
        self.mic.set_enabled(true);
        if let Some(system) = &self.system {
            system.set_scope(
                app.map_or(SystemScope::Global, |app| SystemScope::Apps(vec![app.to_owned()])),
            );
            system.set_enabled(true);
        }
    }

    fn stop(&self) {
        self.mic.set_enabled(false);
        if let Some(system) = &self.system {
            system.set_enabled(false);
        }
    }
}

/// The running audio stack.
pub(crate) struct AudioStack {
    mode: AudioMode,
    pipeline: AudioPipeline,
    gate: AudioGate,
    mic: MicSupervisor,
    system: Option<SystemSupervisor>,
    controller: Arc<MeetingController>,
    stt_fallback: bool,
    handles: Mutex<Handles>,
}

/// Threads, stopped when dropped.
#[derive(Default)]
struct Handles {
    mic_worker: Option<MicWorker>,
    system_worker: Option<SystemWorker>,
    poller: Option<MeetingPoller>,
    workers: Option<Workers>,
}

impl AudioStack {
    /// Builds and starts the stack. On an error nothing is left running.
    pub(crate) fn start(
        deps: AudioDeps,
        platform: AudioPlatform,
        engines: AudioEngines,
    ) -> Result<Self, AudioError> {
        let audio = &deps.settings.audio;
        let mode = audio.mode;
        let mut policy = GatePolicy::recording(mode);
        policy.meeting_notice = false;
        let gate =
            AudioGate::new(Arc::clone(&deps.system_state), Arc::clone(&deps.metrics), policy);
        let (store, meeting_store) = (deps.stores)(&gate);
        let source: Arc<dyn AudioSource> = match &platform.system {
            Some(system) => Arc::new(aftersight_audio_macos::SplitSource {
                mic: Arc::clone(&platform.mic_source),
                system: Arc::clone(&system.source),
            }),
            None => Arc::clone(&platform.mic_source),
        };
        let pipeline = AudioPipeline::governed(
            AudioParts {
                source,
                vad: engines.vad,
                stt: engines.stt,
                diarizer: engines.diarizer,
                gate: gate.clone(),
                store,
                clock: Arc::clone(&deps.clock),
                config: PipelineConfig {
                    stt_options: aftersight_audio::SttOptions {
                        language: language(&audio.language),
                    },
                    scrub_level: deps.settings.privacy.scrub_level,
                    ..PipelineConfig::default()
                },
            },
            Arc::clone(&deps.governor),
            engines.smallest_stt,
        );
        pipeline.set_cloud_stt(deps.cloud_stt.clone());
        let mic = MicSupervisor::new(MicParts {
            pipeline: pipeline.clone(),
            platform: platform.mic_platform,
            system: Arc::clone(&deps.system_state),
            clock: Arc::clone(&deps.clock),
            wake: platform.mic_wake,
            config: MicConfig::default(),
        });
        let system = platform.system.map(|system| {
            let supervisor = SystemSupervisor::new(SystemParts {
                pipeline: pipeline.clone(),
                platform: system.platform,
                system: Arc::clone(&deps.system_state),
                clock: Arc::clone(&deps.clock),
                wake: system.wake,
                config: SystemConfig::default(),
            });
            supervisor.set_excluded(audio.excluded_bundle_ids_audio.clone());
            supervisor
        });
        let controller = Arc::new(MeetingController::new(
            MeetingConfig {
                mode,
                jurisdiction: deps.settings.consent.jurisdiction.clone(),
                notice: aftersight_config::meeting_notice(
                    &deps.settings.consent.jurisdiction,
                    deps.settings.consent.meeting_notice,
                ),
                timings: MeetingTimings::default(),
            },
            aftersight_audio::MeetingApps::builtin(),
            meeting_store,
            Arc::new(DeviceCapture { mic: mic.clone(), system: system.clone() }),
            gate.clone(),
            pipeline.clone(),
            Arc::clone(&deps.clock),
        ));
        // Threads, in an order whose failure leaves nothing behind: each
        // handle stops its thread when dropped.
        let workers = pipeline.spawn_workers()?;
        let mic_worker = mic.spawn()?;
        let system_worker = system.as_ref().map(SystemSupervisor::spawn).transpose()?;
        let stack = Self {
            mode,
            pipeline,
            gate,
            mic,
            system,
            controller,
            stt_fallback: engines.stt_fallback,
            handles: Mutex::new(Handles {
                mic_worker: Some(mic_worker),
                system_worker,
                poller: None,
                workers: Some(workers),
            }),
        };
        stack.open_devices();
        Ok(stack)
    }

    /// Starts the meeting detector: polls `signals` on `aftersight-meetings`.
    /// A failure leaves audio running without detection (manual meetings
    /// still work).
    pub(crate) fn start_meeting_detector(
        &self,
        signals: Box<dyn MeetingSignalSource>,
    ) -> Result<(), AudioError> {
        let poller = MeetingPoller::spawn(Arc::clone(&self.controller), signals, MEETING_POLL)?;
        self.handles().poller = Some(poller);
        Ok(())
    }

    fn handles(&self) -> std::sync::MutexGuard<'_, Handles> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Devices wanted outside meetings: all of them in `always`, the
    /// microphone in `mic_only`, none in `meetings_only` (the meeting
    /// detector opens them).
    fn open_devices(&self) {
        let (mic, system) = match self.mode {
            AudioMode::Always => (true, true),
            AudioMode::MicOnly => (true, false),
            AudioMode::MeetingsOnly => (false, false),
        };
        self.mic.set_enabled(mic);
        if let Some(supervisor) = &self.system {
            supervisor.set_scope(SystemScope::Global);
            supervisor.set_enabled(system);
        }
    }

    fn close_devices(&self) {
        self.mic.set_enabled(false);
        if let Some(system) = &self.system {
            system.set_enabled(false);
        }
    }

    /// The configured mode.
    pub(crate) const fn mode(&self) -> AudioMode {
        self.mode
    }

    /// Audio events (chunks, transcripts, devices, meetings) for the
    /// websocket. Ids, times and counts only.
    pub(crate) fn subscribe(
        &self,
    ) -> tokio::sync::broadcast::Receiver<aftersight_audio::AudioEvent> {
        self.pipeline.subscribe()
    }

    /// The meeting controller, for the API's audio runtime.
    pub(crate) fn controller(&self) -> Arc<MeetingController> {
        Arc::clone(&self.controller)
    }

    /// Devices and progress for the supervisor. Ids stay inside the daemon.
    pub(crate) fn devices(&self) -> Vec<DeviceSample> {
        let mut devices: Vec<DeviceSample> = self
            .pipeline
            .devices()
            .into_iter()
            .map(|(id, kind)| {
                let health = self.pipeline.health(&id).unwrap_or_default();
                DeviceSample {
                    id,
                    kind: device_kind(kind),
                    started_at: health.started_at,
                    last_buffer_at: health.last_buffer_at,
                    last_chunk_persisted_at: health.last_chunk_persisted_at,
                    platform: None,
                }
            })
            .collect();
        let mic_reason = mic_reason(self.mic.health());
        attach(&mut devices, AudioDeviceKind::Mic, mic_reason, mic_placeholder());
        if let Some(system) = &self.system {
            let reason = system_reason(system.health());
            attach(
                &mut devices,
                AudioDeviceKind::System,
                reason,
                aftersight_audio_macos::system_audio_device(),
            );
        }
        devices
    }

    /// Parakeet was chosen and Whisper runs.
    pub(crate) const fn stt_fallback(&self) -> bool {
        self.stt_fallback
    }

    /// Runs one supervisor effect. Device calls can wait up to the OS
    /// deadline (2 s): call it off the async runtime.
    pub(crate) fn apply(&self, effect: AudioEffect) {
        match effect {
            AudioEffect::RestartDevice(id) => self.restart(id),
            AudioEffect::SetCapture(true) => {
                self.gate.set_policy(|policy| policy.consent = true);
                self.mic.resume();
                if let Some(system) = &self.system {
                    system.resume();
                }
                self.open_devices();
            }
            AudioEffect::SetCapture(false) => {
                self.gate.set_policy(|policy| policy.consent = false);
                self.close_devices();
            }
            AudioEffect::SetMeetingsOnly(narrow) => {
                let mode = if narrow { AudioMode::MeetingsOnly } else { self.mode };
                // Devices stay as they are; the gate keeps meeting audio only.
                self.gate.set_policy(|policy| policy.mode = mode);
            }
            AudioEffect::PauseIndexer(_) | AudioEffect::NotifyUser(_) => {}
        }
    }

    /// Stops and starts a stalled device through its supervisor, which owns
    /// the stream: off, one tick (the stream is released), on again, one
    /// tick (the stream is opened). Done here, not at the worker's next
    /// wake, so the next supervisor sample sees the restart.
    fn restart(&self, id: AudioDeviceId) {
        if id == aftersight_audio_macos::system_audio_device() {
            if let Some(system) = &self.system {
                system.set_enabled(false);
                system.tick();
                system.set_enabled(true);
                system.tick();
            }
            return;
        }
        let wanted = self.mode != AudioMode::MeetingsOnly || self.controller.current().is_some();
        self.mic.set_enabled(false);
        self.mic.tick();
        self.mic.set_enabled(wanted);
        self.mic.tick();
        tracing::warn!("a stalled audio device was restarted");
    }

    /// The user resumed: clears the platform supervisors' faults.
    pub(crate) fn resume(&self) {
        self.mic.resume();
        if let Some(system) = &self.system {
            system.resume();
        }
    }

    /// Shutdown step 1: stop the meeting poller and every source, releasing
    /// the microphone and the tap. Each device's partial chunk is handed over.
    pub(crate) fn stop_sources(&self) {
        let (poller, mic, system) = {
            let mut handles = self.handles();
            (handles.poller.take(), handles.mic_worker.take(), handles.system_worker.take())
        };
        drop(poller);
        self.close_devices();
        drop(mic);
        drop(system);
    }

    /// Shutdown step 2: cut whatever speech is left and hand it to the
    /// persist thread, which stores it before it exits.
    pub(crate) fn flush_chunker(&self) {
        self.pipeline.cut();
    }

    /// Shutdown step 3: stop the capture, persist and STT workers. STT
    /// finishes the chunk in hand; the rest stay `pending` in the database.
    pub(crate) fn stop_stt(&self) {
        let workers = self.handles().workers.take();
        drop(workers);
        self.pipeline.persist_ready();
    }
}

impl Drop for AudioStack {
    fn drop(&mut self) {
        self.stop_sources();
        self.flush_chunker();
        self.stop_stt();
    }
}

/// Collects one sample's audio inputs.
pub(crate) fn sample(
    stack: Option<&AudioStack>,
    now_ms: i64,
    paused: bool,
    muted: bool,
    disk_free_bytes: Option<u64>,
    backlog: (u64, Option<i64>),
) -> AudioSample {
    AudioSample {
        now_ms,
        paused,
        muted,
        disk_free_bytes,
        devices: stack.map_or_else(Vec::new, AudioStack::devices),
        backlog: backlog.0,
        oldest_pending_ts: backlog.1,
        stt_fallback: stack.is_some_and(AudioStack::stt_fallback),
    }
}

const fn device_kind(kind: DeviceKind) -> AudioDeviceKind {
    match kind {
        DeviceKind::Mic => AudioDeviceKind::Mic,
        DeviceKind::System => AudioDeviceKind::System,
    }
}

/// A stand-in id for a microphone the supervisor could not start (none is
/// running, so there is no real one). Internal only; never reported.
fn mic_placeholder() -> AudioDeviceId {
    AudioDeviceId::from_uid("aftersight:microphone")
}

/// Adds the platform's reason to the device of `kind`, or a not-started
/// entry for it when the pipeline has none.
fn attach(
    devices: &mut Vec<DeviceSample>,
    kind: AudioDeviceKind,
    reason: Option<AudioReason>,
    placeholder: AudioDeviceId,
) {
    if let Some(device) = devices.iter_mut().find(|device| device.kind == kind) {
        device.platform = reason;
        return;
    }
    if reason.is_some() {
        devices.push(DeviceSample {
            id: placeholder,
            kind,
            started_at: None,
            last_buffer_at: None,
            last_chunk_persisted_at: None,
            platform: reason,
        });
    }
}

/// The microphone supervisor's problem, if it is one the health shows.
/// Disabled, paused and locked are not problems: the supervisor's own
/// paused and muted state covers them.
const fn mic_reason(health: MicHealth) -> Option<AudioReason> {
    match health.reason {
        Some(MicReason::PermissionRevoked) => Some(AudioReason::PermissionRevoked),
        Some(MicReason::NeedsConsent | MicReason::PermissionDenied) => {
            Some(AudioReason::NoPermission)
        }
        Some(MicReason::NoDevice) => Some(AudioReason::NoDevice),
        Some(MicReason::StartFailed) => Some(AudioReason::StartFailed),
        Some(MicReason::Wedged) => Some(AudioReason::Wedged),
        Some(
            MicReason::Disabled
            | MicReason::Paused
            | MicReason::Locked
            | MicReason::RestartDeferred,
        )
        | None => match health.state {
            HealthState::Faulted => Some(AudioReason::PermissionRevoked),
            _ => None,
        },
    }
}

/// System audio's problem, if it is one the health shows. Denied system
/// audio is a degraded microphone-only state, not a fault of audio.
const fn system_reason(health: SystemHealth) -> Option<AudioReason> {
    match health.reason {
        Some(SystemReason::PermissionDenied) => Some(AudioReason::NoPermission),
        Some(SystemReason::NoOutputDevice) => Some(AudioReason::NoDevice),
        Some(SystemReason::StartFailed) => Some(AudioReason::StartFailed),
        Some(SystemReason::Wedged) => Some(AudioReason::Wedged),
        Some(
            SystemReason::Disabled
            | SystemReason::Unavailable(_)
            | SystemReason::Paused
            | SystemReason::Locked
            | SystemReason::NoMatchingProcess
            | SystemReason::ExcludedAppActive
            | SystemReason::RestartDeferred,
        )
        | None => None,
    }
}

/// `audio.language`: `auto` lets the engine detect it.
fn language(setting: &str) -> Option<String> {
    (setting != "auto" && !setting.is_empty()).then(|| setting.to_owned())
}

#[cfg(test)]
#[path = "audio_runtime_tests.rs"]
mod tests;

/// The screen sink, noting each stored frame's scrubbed URL for the meeting
/// detector (ADR 0034: a browser meeting tab counts for 10 minutes). Only
/// browsers on the meeting list are kept, in memory; nothing is logged.
pub struct UrlNotingSink {
    inner: Arc<dyn aftersight_capture::FrameSink>,
    urls: BrowserUrls,
    apps: aftersight_audio::MeetingApps,
}

impl UrlNotingSink {
    /// Notes into `urls`, then hands the frame to `inner` unchanged.
    #[must_use]
    pub fn new(inner: Arc<dyn aftersight_capture::FrameSink>, urls: BrowserUrls) -> Self {
        Self { inner, urls, apps: aftersight_audio::MeetingApps::builtin() }
    }
}

impl aftersight_capture::FrameSink for UrlNotingSink {
    fn persist<'a>(
        &'a self,
        frame: aftersight_capture::PersistFrame,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<(), aftersight_capture::SinkError>> + Send + 'a,
        >,
    > {
        if let Some(url) = frame.url.as_deref() {
            self.urls.note(&self.apps, &frame.bundle_id, url, std::time::Instant::now());
        }
        self.inner.persist(frame)
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn boot_devices(
    data_dir: &std::path::Path,
    settings: &Settings,
    urls: BrowserUrls,
) -> Option<crate::phase1::BootDevices> {
    let mic_wake = Arc::new(Wake::default());
    let mic = aftersight_audio_macos::MacMicrophone::new(Arc::clone(&mic_wake)).ok()?;
    let (system, signals) =
        crate::audio_consent::system_devices(data_dir, settings, mic.clone(), urls)?;
    Some(crate::phase1::BootDevices {
        platform: AudioPlatform {
            mic_source: Arc::new(mic.clone()),
            mic_platform: Arc::new(mic),
            mic_wake,
            system,
        },
        signals,
    })
}

/// The real devices and models.
#[cfg(target_os = "macos")]
pub(crate) struct MacAudioBackend;

#[cfg(target_os = "macos")]
impl crate::phase1::AudioBackend for MacAudioBackend {
    fn microphone_authorized(&self) -> bool {
        crate::audio_consent::microphone_authorized()
    }

    fn engines(
        &self,
        models: Option<&aftersight_models::ModelStore>,
        settings: &Settings,
    ) -> Result<AudioEngines, crate::audio_supervisor::StartBlock> {
        let models = models.ok_or(crate::audio_supervisor::StartBlock::ModelsUnavailable)?;
        crate::audio_boot::load_engines(models, settings)
    }

    fn devices(
        &self,
        data_dir: &std::path::Path,
        settings: &Settings,
        urls: BrowserUrls,
    ) -> Option<crate::phase1::BootDevices> {
        boot_devices(data_dir, settings, urls)
    }
}
