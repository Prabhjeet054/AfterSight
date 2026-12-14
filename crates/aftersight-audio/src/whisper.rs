//! Whisper speech to text through whisper.cpp (`whisper-rs`), with Metal on
//! Apple Silicon.
//!
//! - The model is opened only from a [`VerifiedModelPath`] of kind `stt`.
//! - It is loaded on first use (or by [`SttEngine::warm`]) and kept warm while
//!   audio is on. [`SttEngine::idle`] unloads it after
//!   [`WhisperConfig::unload_after`] (10 minutes) without speech, and
//!   [`SttEngine::release`] unloads it when audio is turned off.
//! - Decoding: language fixed or detected, never translated; temperature 0
//!   with fallback in 0.2 steps; token timestamps on; blank and non-speech
//!   tokens suppressed; no initial prompt and no context carried between
//!   chunks, so captured text never seeds the decoder (ADR 0022).
//! - The deadline is enforced inside whisper.cpp through its abort callback.
//! - whisper.cpp's own log output is discarded, never printed.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use aftersight_models::{ModelKind, VerifiedModelPath};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::error::AudioError;
use crate::traits::SttEngine;
use crate::types::{AudioChunk16k, SttOptions, TranscriptSegment, SAMPLE_RATE};
use crate::warm::WarmSlot;

/// Whisper settings.
#[derive(Debug, Clone, PartialEq)]
pub struct WhisperConfig {
    /// Run on the GPU (Metal on Apple Silicon). CPU otherwise.
    pub use_gpu: bool,
    /// CPU threads for the parts that run on the CPU.
    pub threads: u16,
    /// Unload the model after this long without a chunk to transcribe.
    pub unload_after: Duration,
}

impl Default for WhisperConfig {
    fn default() -> Self {
        Self { use_gpu: true, threads: default_threads(), unload_after: Duration::from_mins(10) }
    }
}

fn default_threads() -> u16 {
    let available = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    u16::try_from(available.clamp(1, 4)).unwrap_or(4)
}

/// whisper.cpp language codes. `SttOptions::language` must be one of these
/// (or `None`, to detect).
pub const WHISPER_LANGUAGES: &[&str] = &[
    "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar", "sv", "it",
    "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu", "ta", "no", "th", "ur",
    "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa", "lv", "bn", "sr", "az", "sl", "kn",
    "et", "mk", "br", "eu", "is", "hy", "ne", "mn", "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si",
    "km", "sn", "yo", "so", "af", "oc", "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo",
    "ht", "ps", "tk", "nn", "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln",
    "ha", "ba", "jw", "su", "yue",
];

/// The static code for `language`, or `None` when whisper.cpp does not know it.
fn whisper_language(language: &str) -> Option<&'static str> {
    WHISPER_LANGUAGES.iter().copied().find(|code| *code == language)
}

/// The deadline the abort callback reads. One inference runs at a time per
/// loaded model, so one slot is enough.
/// Tries per chunk: the first and two retries.
const MAX_ATTEMPTS: u32 = 3;

struct Abort {
    anchor: Instant,
    /// Milliseconds after `anchor`; `u64::MAX` when no inference is running.
    deadline_ms: AtomicU64,
    fired: AtomicBool,
}

impl Abort {
    fn expired(&self) -> bool {
        let deadline = self.deadline_ms.load(Ordering::Acquire);
        let now = u64::try_from(self.anchor.elapsed().as_millis()).unwrap_or(u64::MAX);
        let expired = now >= deadline;
        if expired {
            self.fired.store(true, Ordering::Release);
        }
        expired
    }

    fn arm(&self, deadline: Instant) {
        let at = deadline.saturating_duration_since(self.anchor);
        self.fired.store(false, Ordering::Release);
        self.deadline_ms
            .store(u64::try_from(at.as_millis()).unwrap_or(u64::MAX), Ordering::Release);
    }

    fn disarm(&self) {
        self.deadline_ms.store(u64::MAX, Ordering::Release);
    }
}

struct Loaded {
    context: WhisperContext,
    /// Decoding settings, built once. Cloning shares the abort callback, so
    /// none is allocated per chunk.
    template: FullParams<'static, 'static>,
    abort: Arc<Abort>,
    /// One inference at a time on this model.
    running: Mutex<()>,
}

/// Whisper through whisper.cpp. See the module docs.
pub struct WhisperEngine {
    model: VerifiedModelPath,
    config: WhisperConfig,
    slot: WarmSlot<Loaded>,
}

impl std::fmt::Debug for WhisperEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WhisperEngine")
            .field("model", &self.model.id())
            .field("loaded", &self.is_loaded())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

static QUIET: Once = Once::new();

/// Routes whisper.cpp and ggml logging into `whisper-rs`, which drops it
/// (neither of its logging features is enabled), so nothing reaches stderr.
fn silence_native_logs() {
    QUIET.call_once(whisper_rs::install_logging_hooks);
}

impl WhisperEngine {
    /// An engine for `model`. Nothing is loaded until the first chunk or
    /// [`SttEngine::warm`].
    ///
    /// # Errors
    ///
    /// [`AudioError::Engine`] when `model` is not a speech-to-text model or is
    /// not a whisper.cpp (`ggml`) file.
    pub fn new(model: VerifiedModelPath, config: WhisperConfig) -> Result<Self, AudioError> {
        if model.kind() != ModelKind::Stt {
            return Err(AudioError::Engine("the model is not a speech-to-text model"));
        }
        if model.primary().extension().and_then(std::ffi::OsStr::to_str) != Some("bin") {
            return Err(AudioError::Engine("the model is not a whisper.cpp model"));
        }
        if config.threads == 0 || config.unload_after.is_zero() {
            return Err(AudioError::Format("whisper settings are out of range"));
        }
        silence_native_logs();
        Ok(Self { model, slot: WarmSlot::new(config.unload_after), config })
    }

    /// The model's manifest id.
    #[must_use]
    pub fn model_id(&self) -> &str {
        self.model.id().as_str()
    }

    /// Whether the model is in memory now.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.slot.is_loaded()
    }

    /// How many times the model has been loaded.
    #[must_use]
    pub fn loads(&self) -> u64 {
        self.slot.loads()
    }

    fn loaded(&self) -> Result<Arc<Loaded>, AudioError> {
        self.slot.get(|| self.load())
    }

    /// Whether the last inference's abort callback saw its deadline pass:
    /// proof that whisper.cpp called back into this engine's own state.
    #[cfg(test)]
    pub(crate) fn deadline_fired(&self) -> bool {
        self.loaded().is_ok_and(|loaded| loaded.abort.fired.load(Ordering::Acquire))
    }

    fn load(&self) -> Result<Loaded, AudioError> {
        let path = self
            .model
            .primary()
            .to_str()
            .ok_or(AudioError::Engine("the model path is not valid UTF-8"))?;
        let mut parameters = WhisperContextParameters::default();
        parameters.use_gpu(self.config.use_gpu);
        let context = WhisperContext::new_with_params(path, parameters)
            .map_err(|_| AudioError::Engine("the Whisper model could not be loaded"))?;
        let abort = Arc::new(Abort {
            anchor: Instant::now(),
            deadline_ms: AtomicU64::new(u64::MAX),
            fired: AtomicBool::new(false),
        });
        let mut template = FullParams::new(SamplingStrategy::Greedy { best_of: 5 });
        template.set_n_threads(i32::from(self.config.threads));
        template.set_translate(false);
        // No prompt and no context between chunks: captured text never seeds the decoder.
        template.set_no_context(true);
        template.set_token_timestamps(true);
        template.set_suppress_blank(true);
        template.set_suppress_nst(true);
        // Temperature fallback, as in OpenAI's reference decoder.
        template.set_temperature(0.0);
        template.set_temperature_inc(0.2);
        template.set_entropy_thold(2.4);
        template.set_logprob_thold(-1.0);
        template.set_no_speech_thold(0.6);
        template.set_print_special(false);
        template.set_print_progress(false);
        template.set_print_realtime(false);
        template.set_print_timestamps(false);
        let reader = Arc::clone(&abort);
        // Passed already boxed as `Box<dyn FnMut() -> bool>`, on purpose.
        // whisper-rs 0.16.0 stores the closure as `Box<Box<dyn FnMut>>` but its
        // C trampoline casts the pointer to the closure's own type `F`. With a
        // plain closure that captures something, the callback reads and writes
        // the wrong memory: it returned "abort" at random (whisper.cpp then
        // fails with -6 or -8) and could corrupt the heap. When `F` is itself
        // `Box<dyn FnMut() -> bool>`, the stored value has exactly type `F` and
        // the cast is right. ADR 0032; checked by
        // `stt_real_tests::the_abort_callback_reads_the_real_deadline`.
        let callback: Box<dyn FnMut() -> bool> = Box::new(move || reader.expired());
        template.set_abort_callback_safe(callback);
        Ok(Loaded { context, template, abort, running: Mutex::new(()) })
    }
}

impl SttEngine for WhisperEngine {
    fn transcribe(
        &self,
        chunk: &AudioChunk16k,
        options: &SttOptions,
        deadline: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError> {
        let language = match options.language.as_deref() {
            None | Some("auto") => "auto",
            Some(code) => whisper_language(code)
                .ok_or(AudioError::Format("whisper.cpp does not know this language"))?,
        };
        if Instant::now() >= deadline {
            return Err(AudioError::Timeout);
        }
        let loaded = self.loaded()?;
        let _running = lock(&loaded.running);
        // A failed whisper_full is retried on a fresh state, at most twice,
        // within the deadline; after that the pipeline leaves the chunk for
        // the backfill. No failure is known since the abort callback fix
        // above; the retry stays as a cheap guard. ADR 0032.
        let mut attempt = 0;
        let state = loop {
            attempt += 1;
            let mut state = loaded
                .context
                .create_state()
                .map_err(|_| AudioError::Engine("whisper.cpp could not start"))?;
            let mut params = loaded.template.clone();
            params.set_language(Some(language));
            loaded.abort.arm(deadline);
            let outcome = state.full(params, &chunk.samples);
            loaded.abort.disarm();
            if loaded.abort.fired.load(Ordering::Acquire) || Instant::now() >= deadline {
                return Err(AudioError::Timeout);
            }
            match outcome {
                Ok(()) => break state,
                // The error is a whisper.cpp status code; it never holds text.
                Err(error) if attempt < MAX_ATTEMPTS => {
                    tracing::warn!(?error, attempt, "whisper.cpp failed on a chunk; retrying");
                }
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        "whisper.cpp failed on a chunk; leaving it for the backfill"
                    );
                    return Err(AudioError::Engine("whisper.cpp could not transcribe the chunk"));
                }
            }
        };
        let duration_ms = chunk.duration_ms();
        let eot = loaded.context.token_eot();
        let mut segments = Vec::new();
        for segment in state.as_iter() {
            let Ok(text) = segment.to_str_lossy() else { continue };
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            // Timestamps are in 10 ms units.
            let start_ms = u64::try_from(segment.start_timestamp()).unwrap_or(0) * 10;
            let end_ms = u64::try_from(segment.end_timestamp()).unwrap_or(0) * 10;
            let mut sum = 0.0f32;
            let mut count = 0u16;
            for index in 0..segment.n_tokens() {
                let Some(token) = segment.get_token(index) else { continue };
                // Special tokens (timestamps, end of text) are not words.
                if token.token_id() >= eot {
                    continue;
                }
                sum += token.token_data().plog;
                count = count.saturating_add(1);
            }
            segments.push(TranscriptSegment {
                start_ms: start_ms.min(duration_ms),
                end_ms: end_ms.clamp(start_ms.min(duration_ms), duration_ms),
                text: text.to_owned(),
                avg_logprob: if count == 0 { 0.0 } else { sum / f32::from(count) },
                no_speech_prob: segment.no_speech_probability(),
            });
        }
        Ok(segments)
    }

    fn warm(&self) -> Result<(), AudioError> {
        self.loaded().map(drop)
    }

    fn idle(&self, now: Instant) {
        self.slot.idle(now);
    }

    fn release(&self) {
        self.slot.release();
    }

    fn cores(&self) -> u32 {
        u32::from(self.config.threads.max(1))
    }

    fn name(&self) -> &'static str {
        "whisper"
    }

    fn model_id(&self) -> String {
        self.model.id().as_str().to_owned()
    }
}

const _: () = assert!(SAMPLE_RATE == 16_000, "whisper.cpp expects 16 kHz mono");
