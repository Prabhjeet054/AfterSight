//! Picks the speech-to-text engine from settings.
//!
//! `audio.stt_engine` chooses Whisper (the default) or Parakeet. Parakeet's
//! model is optional: when it is not installed or cannot be used, Whisper runs
//! instead and the selection carries a reason for the health report. There
//! is no other fallback: without an installed Whisper model there is no
//! engine, and chunks wait for the backfill. Nothing is ever sent off the
//! device.

use std::sync::Arc;

use aftersight_config::{AudioSettings, SttEngine as SttChoice, DEFAULT_STT_MODEL};
use aftersight_core::HealthReason;
use aftersight_models::{ModelError, VerifiedModelPath};

use crate::error::AudioError;
use crate::parakeet::{ParakeetConfig, ParakeetEngine};
use crate::traits::SttEngine;
use crate::whisper::{WhisperConfig, WhisperEngine};

/// The Parakeet model in the manifest.
pub const PARAKEET_MODEL: &str = "parakeet-tdt-0.6b-v3";

/// Why Parakeet was chosen but Whisper runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SttFallback {
    /// The Parakeet model is not installed.
    ParakeetNotInstalled,
    /// The Parakeet model is installed but failed verification or could not
    /// be opened.
    ParakeetUnusable,
}

impl SttFallback {
    /// A stable name for logs and the API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ParakeetNotInstalled => "parakeet_not_installed",
            Self::ParakeetUnusable => "parakeet_unusable",
        }
    }
}

/// The engine to run, and why it is not the one chosen, if it is not.
pub struct SttSelection {
    /// The engine.
    pub engine: Arc<dyn SttEngine>,
    /// Set when Parakeet was chosen and Whisper runs instead.
    pub fallback: Option<SttFallback>,
}

impl std::fmt::Debug for SttSelection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SttSelection")
            .field("engine", &self.engine.name())
            .field("model", &self.engine.model_id())
            .field("fallback", &self.fallback)
            .finish()
    }
}

impl SttSelection {
    /// Health reasons this selection adds: [`HealthReason::SttFallback`] when
    /// Whisper runs in place of Parakeet.
    #[must_use]
    pub fn health_reasons(&self) -> Vec<HealthReason> {
        self.fallback.map(|_| HealthReason::SttFallback).into_iter().collect()
    }
}

/// Engine settings for [`select_stt`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineConfigs {
    /// Whisper settings.
    pub whisper: WhisperConfig,
    /// Parakeet settings.
    pub parakeet: ParakeetConfig,
}

/// The Whisper model to use: `audio.stt_model` when it names a Whisper model,
/// otherwise the default.
fn whisper_model(settings: &AudioSettings) -> &str {
    if settings.stt_model.starts_with("whisper-") {
        &settings.stt_model
    } else {
        DEFAULT_STT_MODEL
    }
}

impl EngineConfigs {
    /// The same settings with every engine's CPU threads capped at
    /// `max_cores` (the governor's `max_ml_cores`), so one transcription
    /// never uses more cores than the governor accounts for.
    #[must_use]
    pub fn capped(mut self, max_cores: u32) -> Self {
        let cap = u16::try_from(max_cores.max(1)).unwrap_or(u16::MAX);
        self.whisper.threads = self.whisper.threads.min(cap).max(1);
        self.parakeet.threads = self.parakeet.threads.min(cap).max(1);
        self
    }
}

/// Whisper models in the manifest, smallest first.
pub const WHISPER_BY_SIZE: &[&str] =
    &["whisper-base.en", "whisper-small.en", "whisper-small", "whisper-large-v3-turbo-q5"];

/// The smallest installed Whisper model, for the governor's thermal
/// fallback: `None` when none is installed, or when the smallest is
/// `running` (the model already in use). English-only models are skipped
/// unless `english` is true. A model that cannot be opened is skipped;
/// nothing is downloaded.
#[must_use]
pub fn select_smallest_stt(
    open: &dyn Fn(&str) -> Result<VerifiedModelPath, ModelError>,
    configs: &EngineConfigs,
    running: &str,
    english: bool,
) -> Option<Arc<dyn SttEngine>> {
    for model in WHISPER_BY_SIZE {
        if model.rsplit_once('.').is_some_and(|(_, suffix)| suffix == "en") && !english {
            continue;
        }
        if *model == running {
            return None;
        }
        let Ok(path) = open(model) else { continue };
        if let Ok(engine) = WhisperEngine::new(path, configs.whisper.clone()) {
            return Some(Arc::new(engine));
        }
    }
    None
}

/// Chooses and builds the engine. `open` is the model store's verified open
/// (`ModelStore::open`); no model is downloaded here.
///
/// # Errors
///
/// [`AudioError::Engine`] when no Whisper model can be opened (and Parakeet
/// was not chosen or could not be used either).
pub fn select_stt(
    settings: &AudioSettings,
    open: &dyn Fn(&str) -> Result<VerifiedModelPath, ModelError>,
    configs: &EngineConfigs,
) -> Result<SttSelection, AudioError> {
    let mut fallback = None;
    if settings.stt_engine == SttChoice::Parakeet {
        let model = if settings.stt_model.starts_with("parakeet") {
            settings.stt_model.as_str()
        } else {
            PARAKEET_MODEL
        };
        match open(model) {
            Ok(path) => match ParakeetEngine::new(path, configs.parakeet.clone()) {
                Ok(engine) => return Ok(SttSelection { engine: Arc::new(engine), fallback: None }),
                Err(_) => fallback = Some(SttFallback::ParakeetUnusable),
            },
            Err(ModelError::NotInstalled | ModelError::NotInManifest) => {
                fallback = Some(SttFallback::ParakeetNotInstalled);
            }
            Err(_) => fallback = Some(SttFallback::ParakeetUnusable),
        }
        if let Some(reason) = fallback {
            tracing::warn!(reason = reason.as_str(), "Parakeet is unavailable; using Whisper");
        }
    }
    let path = open(whisper_model(settings))
        .map_err(|_| AudioError::Engine("no speech-to-text model is installed"))?;
    let engine = WhisperEngine::new(path, configs.whisper.clone())?;
    Ok(SttSelection { engine: Arc::new(engine), fallback })
}
