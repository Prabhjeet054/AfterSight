//! The Phase 1 components in the daemon, apart from the platform (Prompt 23):
//! when audio may start, the audio stack and its supervisor, and one
//! supervisor tick for audio. The macOS daemon (`boot_mac.rs`) runs this with
//! the real devices and models ([`AudioBackend`]); the integration tests run
//! the same code with mocks, a test clock and a fake disk.
//!
//! Nothing here can stop screen capture. A failure becomes a reason in the
//! health report's `audio` section, and the daemon goes on.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aftersight_api::AudioControls;
use aftersight_audio::{AudioSystemState, MeetingSignalSource};
use aftersight_config::Settings;
use aftersight_core::{Clock, HealthReport, Metrics};
use aftersight_db::{DbReader, DbWriter};
use aftersight_governor::Governor;
use aftersight_models::{Manifest, ModelError, ModelStore};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use crate::audio_boot::{start_block, AudioPreconditions};
use crate::audio_runtime::{AudioDeps, AudioEngines, AudioPlatform, AudioStack, BrowserUrls};
use crate::audio_supervisor::{AudioEffect, AudioSupervisor, StartBlock};
use crate::crash::{audio_start_gate, forget_audio_crashes, AudioStartGate};
use crate::startup::PhaseOutcome;

/// How often the transcription backlog is read from the database, in ticks.
pub(crate) const BACKLOG_EVERY: u32 = 5;
/// How often a blocked audio start is looked at again (settings, consent,
/// permission or models may have changed), in ticks.
pub(crate) const AUDIO_RECHECK_EVERY: u32 = 5;

/// The devices for one audio start, and the meeting signals over them.
pub(crate) struct BootDevices {
    pub platform: AudioPlatform,
    pub signals: Box<dyn MeetingSignalSource>,
}

/// What audio needs from the platform. macOS: the Core Audio devices, the
/// installed and verified models, the microphone permission (read, never
/// asked). Tests: mocks.
pub(crate) trait AudioBackend: Send + Sync {
    /// Microphone permission is already granted. Must never prompt.
    fn microphone_authorized(&self) -> bool;
    /// The VAD, speech-to-text and diarization engines, from verified
    /// models only. Blocking.
    fn engines(
        &self,
        models: Option<&ModelStore>,
        settings: &Settings,
    ) -> Result<AudioEngines, StartBlock>;
    /// The devices. Opens nothing. Blocking.
    fn devices(
        &self,
        data_dir: &Path,
        settings: &Settings,
        urls: BrowserUrls,
    ) -> Option<BootDevices>;
    /// Why the platform cannot record at all, checked after the other
    /// preconditions pass (Linux without `PipeWire`). Never prompts. Blocking.
    fn unavailable(&self) -> Option<StartBlock> {
        None
    }
}

/// Opens the model store with the bundled signed manifest and hashes every
/// installed model. `None` when the manifest does not verify or the store
/// cannot open: no model may load then (S14), and audio and semantic search
/// say so.
pub(crate) async fn verify_models(
    data_dir: PathBuf,
    clock: Arc<dyn Clock>,
    transport: Arc<dyn aftersight_models::Transport>,
) -> Option<Arc<ModelStore>> {
    let opened = tokio::task::spawn_blocking(move || {
        let Ok(manifest) = Manifest::bundled() else {
            return Err("the model manifest does not verify");
        };
        ModelStore::with_transport(&data_dir, manifest, clock, transport).map(Arc::new).map_err(
            |err| match err {
                ModelError::Network(why) | ModelError::Manifest(why) | ModelError::Io(why) => why,
                _ => "the model store cannot open its folder",
            },
        )
    })
    .await
    .unwrap_or(Err("the model store task failed"));
    match opened {
        Ok(store) => Some(verify_installed(store).await),
        Err(reason) => {
            tracing::warn!(reason, "the model store is unavailable; ML features stay off");
            None
        }
    }
}

/// Hashes every installed model once, so a damaged one is found at start.
/// The store refuses a damaged model at every open anyway.
pub(crate) async fn verify_installed(store: Arc<ModelStore>) -> Arc<ModelStore> {
    let checked = Arc::clone(&store);
    let results = tokio::task::spawn_blocking(move || checked.verify_all()).await;
    if let Ok(results) = results {
        let failed = results.iter().filter(|(_, result)| result.is_err()).count();
        if failed > 0 {
            tracing::warn!(
                failed,
                installed = results.len(),
                "installed models failed verification"
            );
        } else {
            tracing::info!(installed = results.len(), "installed models verified");
        }
    }
    store
}

/// What [`AudioHost`] is built from.
pub(crate) struct AudioHostParts {
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub media_dir: PathBuf,
    pub writer: DbWriter,
    pub reader: DbReader,
    pub metrics: Arc<Metrics>,
    pub governor: Option<Arc<Governor>>,
    /// Screen lock and the user pause, as audio reads them.
    pub system: Arc<dyn AudioSystemState>,
    pub models: Option<Arc<ModelStore>>,
    pub controls: AudioControls,
    pub urls: BrowserUrls,
    pub events: broadcast::Sender<aftersight_api::LiveEvent>,
    pub health: Option<watch::Sender<HealthReport>>,
    pub clock: Arc<dyn Clock>,
    pub backend: Arc<dyn AudioBackend>,
    /// The pause gate's resume count when the host starts.
    pub resumes: u64,
    /// Cloud speech to text for opted-in meetings (P2-14). `None` in a
    /// local-only build: every chunk stays local.
    pub cloud_stt: Option<Arc<dyn aftersight_audio::cloud::CloudSttRouter>>,
}

/// One tick's inputs from the daemon.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TickInputs {
    /// Supervisor clock.
    pub now_ms: i64,
    /// The screen is locked or the user paused capture.
    pub paused: bool,
    /// Free bytes on the data volume.
    pub disk_free_bytes: Option<u64>,
    /// The pause gate's resume count: a change is the user's explicit resume.
    pub resumes: u64,
}

/// The audio stack, its supervisor, and what a (re)start needs.
pub(crate) struct AudioHost {
    parts: AudioHostParts,
    forward: Option<JoinHandle<()>>,
    stack: Option<Arc<AudioStack>>,
    supervisor: AudioSupervisor,
    ticks: u32,
    backlog: (u64, Option<i64>),
    /// Device effects run off the runtime; the last one, for tests.
    pending: Option<JoinHandle<()>>,
}

impl AudioHost {
    /// A host with audio not started.
    pub(crate) fn new(parts: AudioHostParts, settings: &Settings) -> Self {
        let now = parts.clock.now_ms();
        Self {
            supervisor: AudioSupervisor::new(settings.audio.mode, Some(StartBlock::Off), now),
            parts,
            forward: None,
            stack: None,
            ticks: 0,
            backlog: (0, None),
            pending: None,
        }
    }

    /// The running stack.
    #[cfg(test)]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // macOS-only test modules
    pub(crate) fn stack(&self) -> Option<&Arc<AudioStack>> {
        self.stack.as_ref()
    }

    /// Starts audio when every precondition holds, then the meeting
    /// detector. Never fails the daemon: a failure is a health reason.
    pub(crate) async fn start(&mut self, settings: &Settings) -> (PhaseOutcome, PhaseOutcome) {
        let now = self.parts.clock.now_ms();
        let block = self.preconditions(settings, now).await;
        self.supervisor = AudioSupervisor::new(settings.audio.mode, block, now);
        let outcome = if block.is_some() {
            (PhaseOutcome::Skipped, PhaseOutcome::Skipped)
        } else {
            match self.build(settings).await {
                Ok((stack, signals)) => {
                    let detector = if stack.start_meeting_detector(signals).is_ok() {
                        PhaseOutcome::Started
                    } else {
                        tracing::warn!("the meeting detector could not start; meetings are manual");
                        PhaseOutcome::Failed
                    };
                    self.parts.controls.attach_runtime(Some(Arc::new(
                        crate::audio_consent::MeetingRuntime(stack.controller()),
                    )));
                    self.forward =
                        Some(forward_audio(stack.subscribe(), self.parts.events.clone()));
                    self.stack = Some(stack);
                    (PhaseOutcome::Started, detector)
                }
                Err(block) => {
                    self.supervisor.set_blocked(Some(block));
                    (PhaseOutcome::Failed, PhaseOutcome::Skipped)
                }
            }
        };
        self.publish(now);
        outcome
    }

    /// The first reason audio may not start. Reads the microphone
    /// permission without prompting.
    async fn preconditions(&self, settings: &Settings, now: i64) -> Option<StartBlock> {
        let enabled = settings.audio.enabled;
        let crash = if enabled {
            audio_start_gate(&self.parts.runtime_dir, now).unwrap_or(AudioStartGate::Run)
        } else {
            AudioStartGate::Run
        };
        let consented = enabled
            && self
                .parts
                .writer
                .consent_ack(
                    aftersight_db::ConsentKind::AudioEnable,
                    &settings.consent.jurisdiction,
                    aftersight_config::AUDIO_NOTICE_VERSION,
                    0,
                )
                .await
                .is_ok_and(|ack| ack.is_some());
        let backend = Arc::clone(&self.parts.backend);
        let permitted = enabled
            && consented
            && tokio::task::spawn_blocking(move || backend.microphone_authorized())
                .await
                .unwrap_or(false);
        let mut block = start_block(AudioPreconditions {
            enabled,
            crash,
            consented,
            permitted,
            ml_ok: self.parts.governor.is_some(),
        });
        if block.is_none() {
            let backend = Arc::clone(&self.parts.backend);
            block = tokio::task::spawn_blocking(move || backend.unavailable())
                .await
                .unwrap_or(Some(StartBlock::StartFailed));
        }
        if block == Some(StartBlock::CrashLoop) {
            tracing::error!(
                "audio stayed off: the last three crashes were in the audio or ML stack"
            );
        }
        block
    }

    /// Loads the models and starts the stack, off the async runtime.
    async fn build(
        &self,
        settings: &Settings,
    ) -> Result<(Arc<AudioStack>, Box<dyn MeetingSignalSource>), StartBlock> {
        let Some(governor) = self.parts.governor.clone() else {
            return Err(StartBlock::ModelsUnavailable);
        };
        let settings = settings.clone();
        let writer = self.parts.writer.clone();
        let media_dir = self.parts.media_dir.clone();
        let metrics = Arc::clone(&self.parts.metrics);
        let system = Arc::clone(&self.parts.system);
        let runtime = tokio::runtime::Handle::current();
        let data_dir = self.parts.data_dir.clone();
        let urls = self.parts.urls.clone();
        let models = self.parts.models.clone();
        let backend = Arc::clone(&self.parts.backend);
        let clock = Arc::clone(&self.parts.clock);
        let cloud_stt = self.parts.cloud_stt.clone();
        // Chunks a previous run left queued for speech to text (its
        // in-memory queue died with it) go back to pending, so the backfill
        // transcribes them. Before the workers start.
        match writer.requeue_audio().await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "audio chunks requeued for transcription"),
            Err(_) => tracing::warn!("queued audio chunks could not be requeued"),
        }
        let built = tokio::task::spawn_blocking(move || {
            let engines = backend.engines(models.as_deref(), &settings)?;
            let devices =
                backend.devices(&data_dir, &settings, urls).ok_or(StartBlock::StartFailed)?;
            let stack = AudioStack::start(
                AudioDeps {
                    settings,
                    stores: Box::new(move |gate| {
                        let store = Arc::new(aftersight_audio::DbAudioStore::new(
                            runtime,
                            writer,
                            media_dir,
                            gate.clone(),
                        ));
                        (
                            Arc::clone(&store) as Arc<dyn aftersight_audio::AudioStore>,
                            store as Arc<dyn aftersight_audio::MeetingStore>,
                        )
                    }),
                    system_state: system,
                    metrics,
                    governor,
                    clock,
                    cloud_stt,
                },
                devices.platform,
                engines,
            )
            .map_err(|_| StartBlock::StartFailed)?;
            Ok((Arc::new(stack), devices.signals))
        })
        .await;
        match built {
            Ok(Ok(built)) => {
                tracing::info!(
                    mode = crate::audio_supervisor::mode_name(built.0.mode()),
                    "audio started"
                );
                Ok(built)
            }
            Ok(Err(block)) => {
                tracing::warn!(reason = ?block, "audio did not start; screen capture is unaffected");
                Err(block)
            }
            Err(_) => Err(StartBlock::StartFailed),
        }
    }

    /// One supervisor tick: the user's resume, a start that may now run,
    /// the backlog, liveness and disk, the effects, and the health section.
    pub(crate) async fn tick(
        &mut self,
        settings: &Settings,
        inputs: TickInputs,
        pause_indexer: &(dyn Fn(bool) + Sync),
    ) {
        self.ticks = self.ticks.wrapping_add(1);
        if inputs.resumes != self.parts.resumes {
            self.parts.resumes = inputs.resumes;
            self.resume(settings).await;
        }
        let blocked = self.supervisor.blocked().is_some_and(|block| block != StartBlock::CrashLoop);
        let turned_off = self.stack.is_some() && !settings.audio.enabled;
        if turned_off || (blocked && self.ticks.is_multiple_of(AUDIO_RECHECK_EVERY)) {
            self.recheck(settings).await;
        }
        if self.ticks % BACKLOG_EVERY == 1 {
            if let Ok(found) = self.parts.reader.transcribe_backlog().await {
                self.backlog = (found.chunks, found.oldest_start_ts);
            }
        }
        let sample = crate::audio_runtime::sample(
            self.stack.as_deref(),
            inputs.now_ms,
            inputs.paused,
            self.parts.controls.is_muted(),
            inputs.disk_free_bytes,
            self.backlog,
        );
        let effects = self.supervisor.poll(&sample);
        self.apply(effects, pause_indexer);
        self.publish(inputs.now_ms);
    }

    /// Reads the backlog at the next tick (tests change it between ticks).
    #[cfg(test)]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // macOS-only test modules
    pub(crate) fn reread_backlog(&mut self) {
        // The next tick is one where `ticks % BACKLOG_EVERY == 1`.
        self.ticks = self.ticks - self.ticks % BACKLOG_EVERY + BACKLOG_EVERY;
    }

    fn publish(&self, now_ms: i64) {
        if let Some(health) = &self.parts.health {
            let section = self.supervisor.health(now_ms);
            health.send_modify(|report| report.audio = Some(section));
        }
    }

    /// Runs effects that touch devices off the async runtime.
    fn apply(&mut self, effects: Vec<AudioEffect>, pause_indexer: &(dyn Fn(bool) + Sync)) {
        let mut device = Vec::new();
        for effect in effects {
            match effect {
                AudioEffect::PauseIndexer(paused) => pause_indexer(paused),
                AudioEffect::NotifyUser(message) => tracing::warn!("{message}"),
                other => device.push(other),
            }
        }
        if let (Some(stack), false) = (self.stack.as_ref(), device.is_empty()) {
            let stack = Arc::clone(stack);
            self.pending = Some(tokio::task::spawn_blocking(move || {
                for effect in device {
                    stack.apply(effect);
                }
            }));
        }
    }

    /// Waits for the last device effects (tests).
    #[cfg(test)]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // macOS-only test modules
    pub(crate) async fn settle(&mut self) {
        if let Some(pending) = self.pending.take() {
            let _ = pending.await;
        }
    }

    /// The user's resume: clears an audio fault, forgets audio crashes, and
    /// starts audio if a crash loop had kept it off.
    async fn resume(&mut self, settings: &Settings) {
        let now = self.parts.clock.now_ms();
        if !self.supervisor.resume(now) {
            return;
        }
        if forget_audio_crashes(&self.parts.runtime_dir).is_err() {
            tracing::warn!("the audio crash history could not be cleared");
        }
        tracing::info!("audio resumed by the user");
        match self.stack.as_ref() {
            Some(stack) => {
                let stack = Arc::clone(stack);
                self.pending = Some(tokio::task::spawn_blocking(move || {
                    stack.resume();
                    stack.apply(AudioEffect::SetCapture(true));
                }));
            }
            None => {
                let _ = self.start(settings).await;
            }
        }
    }

    /// Settings changed at run time: start audio once it may run, stop it
    /// when it is turned off.
    async fn recheck(&mut self, settings: &Settings) {
        match (&self.stack, settings.audio.enabled) {
            (Some(_), false) => {
                self.stop().await;
                self.supervisor = AudioSupervisor::new(
                    settings.audio.mode,
                    Some(StartBlock::Off),
                    self.parts.clock.now_ms(),
                );
            }
            (None, _) if self.supervisor.blocked() != Some(StartBlock::CrashLoop) => {
                let _ = self.start(settings).await;
            }
            _ => {}
        }
    }

    /// Shutdown step 1: releases the devices.
    pub(crate) async fn stop_sources(&self) {
        self.blocking(AudioStack::stop_sources).await;
    }

    /// Shutdown step 2: persists the partial speech chunk.
    pub(crate) async fn flush_chunker(&self) {
        self.blocking(AudioStack::flush_chunker).await;
    }

    /// Shutdown step 3: speech to text stops after its current chunk.
    pub(crate) async fn stop_stt(&self) {
        self.blocking(AudioStack::stop_stt).await;
    }

    /// Stops the whole stack (shutdown order) and detaches it from the API.
    pub(crate) async fn stop(&mut self) {
        self.stop_sources().await;
        self.flush_chunker().await;
        self.stop_stt().await;
        self.parts.controls.attach_runtime(None);
        if let Some(forward) = self.forward.take() {
            forward.abort();
        }
        self.stack = None;
    }

    async fn blocking(&self, step: fn(&AudioStack)) {
        if let Some(stack) = self.stack.as_ref() {
            let stack = Arc::clone(stack);
            let _ = tokio::task::spawn_blocking(move || step(&stack)).await;
        }
    }
}

/// Audio events to the websocket (the API sends them to `read_audio`
/// callers only).
fn forward_audio(
    mut incoming: broadcast::Receiver<aftersight_audio::AudioEvent>,
    outgoing: broadcast::Sender<aftersight_api::LiveEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match incoming.recv().await {
                Ok(event) => {
                    let _ = outgoing.send(crate::local_api::audio_live_event(event));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

/// Asks the LLM backend for its section and publishes it. Loopback only;
/// nothing is sent but the pinned model's name.
pub(crate) async fn publish_llm(
    chat: &crate::chat::DaemonChat,
    settings: &Settings,
    health: Option<&watch::Sender<HealthReport>>,
) -> aftersight_core::LlmHealth {
    let section = chat.health(settings).await;
    if let Some(health) = health {
        let published = section.clone();
        health.send_modify(|report| report.llm = Some(published));
    }
    section
}
