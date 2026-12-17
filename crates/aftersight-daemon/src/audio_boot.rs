// Callers live in the macOS boot path, so Linux clippy sees this module unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
//! Whether audio may start, and its models (Phase 1 Prompt 23).
//!
//! Audio starts only when all of these hold, checked in this order:
//! `audio.enabled`; the last three crashes were not in the audio or ML stack
//! (or the user has resumed since); an `audio_enable` consent
//! acknowledgement exists for the current notice and jurisdiction;
//! microphone permission is already granted (read without prompting, never
//! requested here); the VAD and speech-to-text models are installed and
//! verify. The first that fails is the reason in the health report.

use std::sync::Arc;

use aftersight_audio::{
    select_smallest_stt, select_stt, DiarizerConfig, EngineConfigs, LocalDiarizer, SileroModel,
    VadConfig,
};
use aftersight_config::Settings;
use aftersight_models::{ModelError, ModelId, ModelStore, VerifiedModelPath};

use crate::audio_runtime::AudioEngines;
use crate::audio_supervisor::StartBlock;
use crate::crash::AudioStartGate;

/// The diarization models, used when both are installed.
const SEGMENTATION_MODEL: &str = "pyannote-segmentation-3.0";
const SPEAKER_MODEL: &str = "campplus-en-voxceleb";

/// What the start decision reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // Independent facts from independent sources.
pub(crate) struct AudioPreconditions {
    /// `audio.enabled`.
    pub enabled: bool,
    /// The crash-loop gate.
    pub crash: AudioStartGate,
    /// An `audio_enable` acknowledgement of the current notice.
    pub consented: bool,
    /// Microphone permission is `Authorized` (read, never requested).
    pub permitted: bool,
    /// The ML governor runs (speech to text and diarization run under it).
    /// The models themselves are checked when they load.
    pub ml_ok: bool,
}

/// The first reason audio may not start, or `None`.
pub(crate) const fn start_block(pre: AudioPreconditions) -> Option<StartBlock> {
    if !pre.enabled {
        Some(StartBlock::Off)
    } else if matches!(pre.crash, AudioStartGate::CrashLoop) {
        Some(StartBlock::CrashLoop)
    } else if !pre.consented {
        Some(StartBlock::NoConsent)
    } else if !pre.permitted {
        Some(StartBlock::NoPermission)
    } else if !pre.ml_ok {
        Some(StartBlock::ModelsUnavailable)
    } else {
        None
    }
}

/// Loads the VAD, the speech-to-text engine (Parakeet when chosen and
/// usable, else Whisper; never a cloud engine), the smallest Whisper for
/// thermal pressure, and the diarizer when its models are installed.
/// Verified models only (S14). Blocking: model files are hashed.
pub(crate) fn load_engines(
    store: &ModelStore,
    settings: &Settings,
) -> Result<AudioEngines, StartBlock> {
    let open = |id: &str| -> Result<VerifiedModelPath, ModelError> {
        let id = ModelId::parse(id).ok_or(ModelError::NotInManifest)?;
        store.open(&id)
    };
    let vad_path =
        open(crate::audio_consent::VAD_MODEL).map_err(|_| StartBlock::ModelsUnavailable)?;
    let vad = SileroModel::load(&vad_path, VadConfig::default())
        .map_err(|_| StartBlock::ModelsUnavailable)?;
    let configs = EngineConfigs::default();
    let selection =
        select_stt(&settings.audio, &open, &configs).map_err(|_| StartBlock::ModelsUnavailable)?;
    let english = settings.audio.language == "en";
    let smallest = select_smallest_stt(&open, &configs, &settings.audio.stt_model, english);
    let diarizer = match (open(SEGMENTATION_MODEL), open(SPEAKER_MODEL)) {
        (Ok(segmentation), Ok(speaker)) => {
            LocalDiarizer::new(segmentation, speaker, DiarizerConfig::default())
                .ok()
                .map(|diarizer| Arc::new(diarizer) as Arc<dyn aftersight_audio::Diarizer>)
        }
        _ => None,
    };
    Ok(AudioEngines {
        vad: vad.factory(),
        stt: selection.engine,
        smallest_stt: smallest,
        diarizer,
        stt_fallback: selection.fallback.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::{start_block, AudioPreconditions};
    use crate::audio_supervisor::StartBlock;
    use crate::crash::AudioStartGate;

    const ALL: AudioPreconditions = AudioPreconditions {
        enabled: true,
        crash: AudioStartGate::Run,
        consented: true,
        permitted: true,
        ml_ok: true,
    };

    #[test]
    fn audio_starts_only_when_every_precondition_holds_and_says_which_failed() {
        assert_eq!(start_block(ALL), None);
        assert_eq!(
            start_block(AudioPreconditions { enabled: false, ..ALL }),
            Some(StartBlock::Off)
        );
        assert_eq!(
            start_block(AudioPreconditions { crash: AudioStartGate::CrashLoop, ..ALL }),
            Some(StartBlock::CrashLoop)
        );
        assert_eq!(
            start_block(AudioPreconditions { consented: false, ..ALL }),
            Some(StartBlock::NoConsent)
        );
        assert_eq!(
            start_block(AudioPreconditions { permitted: false, ..ALL }),
            Some(StartBlock::NoPermission)
        );
        assert_eq!(
            start_block(AudioPreconditions { ml_ok: false, ..ALL }),
            Some(StartBlock::ModelsUnavailable)
        );
        // Off wins over everything: nothing else is even read.
        let nothing = AudioPreconditions {
            enabled: false,
            crash: AudioStartGate::CrashLoop,
            consented: false,
            permitted: false,
            ml_ok: false,
        };
        assert_eq!(start_block(nothing), Some(StartBlock::Off));
    }
}
