//! Silero VAD (v5/v6 ONNX) through ONNX Runtime.
//!
//! The model is opened only from a [`VerifiedModelPath`] of kind `vad`, so
//! only a file whose hash matched the signed manifest is ever run. ONNX
//! Runtime tries the `CoreML` execution provider and falls back to the CPU on
//! its own when `CoreML` cannot take the graph.
//!
//! The pipeline feeds 30 ms frames (480 samples) from its capture thread,
//! after the resampler; never from the device callback. Silero wants 512
//! sample windows with the previous window's last 64 samples as context, so
//! frames are buffered into windows; each frame's verdict is the speech state
//! after the windows it completed. A threshold starts speech, a lower
//! threshold plus a hangover ends it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use aftersight_models::{ModelKind, VerifiedModelPath};
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;

use crate::error::AudioError;
use crate::pipeline::VadFactory;
use crate::traits::Vad;
use crate::types::{VadDecision, SAMPLE_RATE};

/// Samples per Silero window at 16 kHz.
pub const SILERO_WINDOW: usize = 512;
/// Context samples carried from the previous window.
const CONTEXT: usize = 64;
/// Recurrent state: `[2, 1, 128]`.
const STATE_LEN: usize = 2 * 128;

/// VAD settings. Defaults come from `evals/vad` (see its README).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VadConfig {
    /// Speech starts when a window's probability reaches this.
    pub threshold: f32,
    /// Speech may end when a window's probability falls below this.
    pub negative_threshold: f32,
    /// ...and stays below it for this long.
    pub hangover_ms: u32,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self { threshold: 0.5, negative_threshold: 0.35, hangover_ms: 200 }
    }
}

impl VadConfig {
    /// Checks the settings.
    ///
    /// # Errors
    ///
    /// [`AudioError::Format`] when a threshold is outside 0..1, or the
    /// negative threshold is above the threshold.
    pub fn validate(&self) -> Result<(), AudioError> {
        let unit = |value: f32| value.is_finite() && (0.0..=1.0).contains(&value);
        if !unit(self.threshold)
            || !unit(self.negative_threshold)
            || self.negative_threshold > self.threshold
        {
            return Err(AudioError::Format(
                "VAD thresholds must satisfy 0 <= negative <= threshold <= 1",
            ));
        }
        if self.hangover_ms > 5_000 {
            return Err(AudioError::Format("VAD hangover must be at most 5 s"));
        }
        Ok(())
    }
}

/// `CoreML` first on macOS; ONNX Runtime falls back to the CPU on its own when
/// a provider cannot take the graph (dispatch fails silently by default).
fn execution_providers() -> Vec<ort::ep::ExecutionProviderDispatch> {
    #[cfg(target_os = "macos")]
    {
        vec![ort::ep::coreml::CoreML::default().build()]
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// ONNX Runtime allows one environment per process, and refuses to build
/// another even after the first is dropped. Every model shares this one.
static ENVIRONMENT: OnceLock<Option<Environment>> = OnceLock::new();

pub(crate) fn environment() -> Result<Environment, AudioError> {
    ENVIRONMENT
        .get_or_init(|| {
            ort::init()
                .with_name("aftersight-vad")
                .with_execution_providers(execution_providers())
                .build()
                .ok()
        })
        .clone()
        .ok_or(AudioError::Engine("ONNX Runtime could not start"))
}

struct Shared {
    session: Mutex<Session>,
    failures: AtomicU64,
    // Held so the shared environment outlives every run of this session.
    _environment: Environment,
}

/// A loaded Silero model. Clones share the session; each [`SileroVad`] keeps
/// its own recurrent state.
#[derive(Clone)]
pub struct SileroModel {
    shared: Arc<Shared>,
    config: VadConfig,
}

impl SileroModel {
    /// Loads the model.
    ///
    /// # Errors
    ///
    /// [`AudioError::Engine`] when `model` is not a VAD model or ONNX Runtime
    /// cannot open it; [`AudioError::Format`] for bad settings.
    pub fn load(model: &VerifiedModelPath, config: VadConfig) -> Result<Self, AudioError> {
        config.validate()?;
        if model.kind() != ModelKind::Vad {
            return Err(AudioError::Engine("the model is not a VAD model"));
        }
        let environment = environment()?;
        let session = Session::builder(&environment)
            .and_then(|builder| Ok(builder.with_intra_threads(1)?))
            .and_then(
                |builder| Ok(builder.with_optimization_level(GraphOptimizationLevel::Level3)?),
            )
            .and_then(|mut builder| builder.commit_from_file(model.primary()))
            .map_err(|_| AudioError::Engine("the VAD model could not be opened"))?;
        let names: Vec<&str> = session.inputs().iter().map(ort::value::Outlet::name).collect();
        if names != ["input", "state", "sr"] {
            return Err(AudioError::Engine("the VAD model has unexpected inputs"));
        }
        Ok(Self {
            shared: Arc::new(Shared {
                session: Mutex::new(session),
                failures: AtomicU64::new(0),
                _environment: environment,
            }),
            config,
        })
    }

    /// The same model with other settings.
    ///
    /// # Errors
    ///
    /// [`AudioError::Format`] for bad settings.
    pub fn with_config(&self, config: VadConfig) -> Result<Self, AudioError> {
        config.validate()?;
        Ok(Self { shared: Arc::clone(&self.shared), config })
    }

    /// A fresh detector (one per device).
    #[must_use]
    pub fn vad(&self) -> SileroVad {
        SileroVad::new(self.clone())
    }

    /// A factory for the pipeline.
    #[must_use]
    pub fn factory(&self) -> VadFactory {
        let model = self.clone();
        Arc::new(move || Box::new(model.vad()))
    }

    /// Inference failures so far. A failed window counts as no speech.
    #[must_use]
    pub fn failures(&self) -> u64 {
        self.shared.failures.load(Ordering::Relaxed)
    }

    fn infer(&self, input: Vec<f32>, state: &mut Vec<f32>) -> Result<f32, AudioError> {
        let engine = |_| AudioError::Engine("VAD inference failed");
        let input =
            Tensor::from_array(([1_usize, CONTEXT + SILERO_WINDOW], input)).map_err(engine)?;
        let previous = std::mem::take(state);
        let state_in = Tensor::from_array(([2_usize, 1, 128], previous)).map_err(engine)?;
        let rate = Tensor::from_array(((), vec![i64::from(SAMPLE_RATE)])).map_err(engine)?;
        let mut session = self.shared.session.lock().unwrap_or_else(PoisonError::into_inner);
        let outputs = session
            .run(ort::inputs!["input" => input, "state" => state_in, "sr" => rate])
            .map_err(engine)?;
        let (_, probability) = outputs["output"].try_extract_tensor::<f32>().map_err(engine)?;
        let (_, next) = outputs["stateN"].try_extract_tensor::<f32>().map_err(engine)?;
        if next.len() != STATE_LEN {
            return Err(AudioError::Engine("the VAD state has the wrong size"));
        }
        state.extend_from_slice(next);
        probability.first().copied().ok_or(AudioError::Engine("the VAD returned no probability"))
    }
}

/// One device's detector.
pub struct SileroVad {
    model: SileroModel,
    state: Vec<f32>,
    context: [f32; CONTEXT],
    pending: Vec<f32>,
    speaking: bool,
    quiet_samples: usize,
    hangover_samples: usize,
    last_probability: f32,
}

impl SileroVad {
    fn new(model: SileroModel) -> Self {
        let hangover_samples = model.config.hangover_ms as usize * (SAMPLE_RATE as usize / 1_000);
        Self {
            model,
            state: vec![0.0; STATE_LEN],
            context: [0.0; CONTEXT],
            pending: Vec::with_capacity(2 * SILERO_WINDOW),
            speaking: false,
            quiet_samples: 0,
            hangover_samples,
            last_probability: 0.0,
        }
    }

    /// The probability of the last window run.
    #[must_use]
    pub fn last_probability(&self) -> f32 {
        self.last_probability
    }

    fn window(&mut self) {
        let mut input = Vec::with_capacity(CONTEXT + SILERO_WINDOW);
        input.extend_from_slice(&self.context);
        input.extend_from_slice(&self.pending[..SILERO_WINDOW]);
        self.context.copy_from_slice(&self.pending[SILERO_WINDOW - CONTEXT..SILERO_WINDOW]);
        self.pending.drain(..SILERO_WINDOW);
        let probability = if let Ok(probability) = self.model.infer(input, &mut self.state) {
            probability
        } else {
            self.model.shared.failures.fetch_add(1, Ordering::Relaxed);
            self.state = vec![0.0; STATE_LEN];
            0.0
        };
        self.last_probability = probability;
        let config = self.model.config;
        if probability >= config.threshold {
            self.speaking = true;
            self.quiet_samples = 0;
        } else if self.speaking && probability < config.negative_threshold {
            self.quiet_samples += SILERO_WINDOW;
            if self.quiet_samples >= self.hangover_samples {
                self.speaking = false;
                self.quiet_samples = 0;
            }
        }
    }
}

impl Vad for SileroVad {
    fn process(&mut self, frame: &[f32]) -> VadDecision {
        self.pending.extend_from_slice(frame);
        while self.pending.len() >= SILERO_WINDOW {
            self.window();
        }
        if self.speaking {
            VadDecision::Speech
        } else {
            VadDecision::Silence
        }
    }
}
