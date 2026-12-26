//! Parakeet TDT speech to text on ONNX Runtime (optional engine).
//!
//! The model is NVIDIA's Parakeet TDT 0.6B v3 as exported by sherpa-onnx
//! (int8): an encoder, a prediction network (decoder), a joiner, and a
//! `SentencePiece` token list, all opened from one [`VerifiedModelPath`].
//! Features come from [`crate::mel`] (`NeMo`'s front end); decoding is TDT
//! greedy search: at each encoder frame the joiner scores the next token and
//! how many frames to advance.
//!
//! - Runs on the CPU execution provider on every OS, `DirectML` builds
//!   included (the int8 graphs are built for it; ADR 0044 (As built, P2-07)).
//! - Loaded on first use, kept warm, unloaded after the idle limit, like
//!   [`crate::WhisperEngine`]. No prompt or context exists to seed.
//! - The deadline is checked before the encoder and at every decoding step.
//!   One encoder run is not interruptible; it is bounded by the 30 s chunk.
//! - The model detects the language itself (25 European languages);
//!   [`SttOptions::language`] is not used.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use aftersight_models::{ModelKind, VerifiedModelPath};
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;

use crate::error::AudioError;
use crate::mel::{MelFrontEnd, HOP};
use crate::silero::environment;
use crate::traits::SttEngine;
use crate::types::{AudioChunk16k, SttOptions, TranscriptSegment, SAMPLES_PER_MS};
use crate::warm::WarmSlot;

/// The files of a Parakeet model, by manifest name.
pub const PARAKEET_FILES: [&str; 4] =
    ["encoder.int8.onnx", "decoder.int8.onnx", "joiner.int8.onnx", "tokens.txt"];

/// Parakeet settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParakeetConfig {
    /// ONNX Runtime threads.
    pub threads: u16,
    /// Unload the model after this long without a chunk to transcribe.
    pub unload_after: Duration,
}

impl Default for ParakeetConfig {
    fn default() -> Self {
        let available = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
        Self {
            threads: u16::try_from(available.clamp(1, 4)).unwrap_or(4),
            unload_after: Duration::from_mins(10),
        }
    }
}

/// Encoder frames are 8 feature frames (80 ms).
const SUBSAMPLING: usize = 8;
const FRAME_MS: u64 = (HOP as u64 / SAMPLES_PER_MS) * SUBSAMPLING as u64;
/// Most tokens emitted on one encoder frame before it is forced to move on.
const MAX_SYMBOLS_PER_FRAME: usize = 5;
/// A pause between tokens longer than this starts a new segment.
const SEGMENT_GAP_MS: u64 = 800;
/// Longest a segment runs without punctuation before it is split.
const MAX_SEGMENT_MS: u64 = 15_000;

struct Model {
    encoder: Mutex<Session>,
    decoder: Mutex<Session>,
    joiner: Mutex<Session>,
    /// `SentencePiece` pieces by id; specials are empty.
    pieces: Vec<String>,
    blank: usize,
    features: usize,
    encoder_dim: usize,
    decoder_dim: usize,
    decoder_layers: usize,
    front: MelFrontEnd,
}

/// Parakeet TDT on ONNX Runtime. See the module docs.
pub struct ParakeetEngine {
    model: VerifiedModelPath,
    config: ParakeetConfig,
    slot: WarmSlot<Model>,
}

impl std::fmt::Debug for ParakeetEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ParakeetEngine")
            .field("model", &self.model.id())
            .field("loaded", &self.slot.is_loaded())
            .finish_non_exhaustive()
    }
}

fn engine_error(_: impl Sized) -> AudioError {
    AudioError::Engine("Parakeet inference failed")
}

impl ParakeetEngine {
    /// An engine for `model`. Nothing is loaded until the first chunk or
    /// [`SttEngine::warm`].
    ///
    /// # Errors
    ///
    /// [`AudioError::Engine`] when `model` is not a speech-to-text model with
    /// the four Parakeet files.
    pub fn new(model: VerifiedModelPath, config: ParakeetConfig) -> Result<Self, AudioError> {
        if model.kind() != ModelKind::Stt {
            return Err(AudioError::Engine("the model is not a speech-to-text model"));
        }
        if PARAKEET_FILES.iter().any(|name| model.file(name).is_none()) {
            return Err(AudioError::Engine("the model is not a Parakeet model"));
        }
        if config.threads == 0 || config.unload_after.is_zero() {
            return Err(AudioError::Format("Parakeet settings are out of range"));
        }
        Ok(Self { slot: WarmSlot::new(config.unload_after), model, config })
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

    fn session(&self, name: &str) -> Result<Session, AudioError> {
        let path = self.model.file(name).ok_or(AudioError::Engine("a Parakeet file is missing"))?;
        let environment = environment()?;
        let threads = usize::from(self.config.threads);
        // The CPU, except in a Linux build with ONNX Runtime's CUDA provider
        // (the `onnx-cuda` feature, off by default): CUDA first, then the CPU
        // for anything it does not take. DirectML builds keep the CPU (the
        // int8 graph runs no faster there, P2-07).
        let providers = if aftersight_models::has_cuda() {
            aftersight_models::gpu_then_cpu()
        } else {
            vec![ort::ep::cpu::CPU::default().build()]
        };
        Session::builder(&environment)
            .and_then(|builder| Ok(builder.with_execution_providers(providers)?))
            .and_then(|builder| Ok(builder.with_intra_threads(threads)?))
            .and_then(
                |builder| Ok(builder.with_optimization_level(GraphOptimizationLevel::Level3)?),
            )
            .and_then(|mut builder| builder.commit_from_file(path))
            .map_err(|_| AudioError::Engine("a Parakeet model file could not be opened"))
    }

    fn load(&self) -> Result<Model, AudioError> {
        let encoder = self.session("encoder.int8.onnx")?;
        let decoder = self.session("decoder.int8.onnx")?;
        let joiner = self.session("joiner.int8.onnx")?;
        let names = |session: &Session| -> Vec<String> {
            session.inputs().iter().map(|input| input.name().to_owned()).collect()
        };
        if names(&encoder) != ["audio_signal", "length"]
            || names(&decoder) != ["targets", "target_length", "states.1", "onnx::Slice_3"]
            || names(&joiner) != ["encoder_outputs", "decoder_outputs"]
        {
            return Err(AudioError::Engine("the Parakeet model has unexpected inputs"));
        }
        let metadata =
            |key: &str| -> Option<usize> { encoder.metadata().ok()?.custom(key)?.parse().ok() };
        let (Some(vocab), Some(features), Some(layers), Some(hidden), Some(8)) = (
            metadata("vocab_size"),
            metadata("feat_dim"),
            metadata("pred_rnn_layers"),
            metadata("pred_hidden"),
            metadata("subsampling_factor"),
        ) else {
            return Err(AudioError::Engine("the Parakeet model metadata is not as expected"));
        };
        let tokens_path = self
            .model
            .file("tokens.txt")
            .ok_or(AudioError::Engine("a Parakeet file is missing"))?;
        let text = std::fs::read_to_string(tokens_path)
            .map_err(|_| AudioError::Engine("the Parakeet token list could not be read"))?;
        let pieces = parse_tokens(&text, vocab + 1)?;
        Ok(Model {
            encoder: Mutex::new(encoder),
            decoder: Mutex::new(decoder),
            joiner: Mutex::new(joiner),
            pieces,
            blank: vocab,
            features,
            encoder_dim: 1024,
            decoder_dim: hidden,
            decoder_layers: layers,
            front: MelFrontEnd::new(features),
        })
    }
}

/// `piece id` per line. Specials (`<unk>`, `<|...|>`, `<blk>`) become empty.
fn parse_tokens(text: &str, expected: usize) -> Result<Vec<String>, AudioError> {
    let mut pieces = vec![String::new(); expected];
    let mut seen = 0;
    for line in text.lines() {
        let Some((piece, id)) = line.rsplit_once(' ') else { continue };
        let Ok(id) = id.trim().parse::<usize>() else {
            return Err(AudioError::Engine("the Parakeet token list is not valid"));
        };
        let slot =
            pieces.get_mut(id).ok_or(AudioError::Engine("the Parakeet token list is not valid"))?;
        let special = piece.starts_with('<') && piece.ends_with('>');
        *slot = if special { String::new() } else { piece.replace('\u{2581}', " ") };
        seen += 1;
    }
    if seen != expected {
        return Err(AudioError::Engine("the Parakeet token list does not match the model"));
    }
    Ok(pieces)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Emitted {
    token: usize,
    frame: usize,
    logprob: f32,
}

impl Model {
    fn encode(&self, samples: &[f32]) -> Result<(Vec<f32>, usize), AudioError> {
        let (features, frames) = self.front.features(samples);
        let signal = Tensor::from_array(([1_usize, self.features, frames], features))
            .map_err(engine_error)?;
        let length =
            Tensor::from_array(([1_usize], vec![i64::try_from(frames).map_err(engine_error)?]))
                .map_err(engine_error)?;
        let mut session = lock(&self.encoder);
        let outputs = session
            .run(ort::inputs!["audio_signal" => signal, "length" => length])
            .map_err(engine_error)?;
        let (shape, encoded) =
            outputs["outputs"].try_extract_tensor::<f32>().map_err(engine_error)?;
        let (_, valid_lengths) =
            outputs["encoded_lengths"].try_extract_tensor::<i64>().map_err(engine_error)?;
        let dims: Vec<i64> = shape.iter().copied().collect();
        let [1, dim, steps] = dims[..] else {
            return Err(AudioError::Engine("the Parakeet encoder output is not as expected"));
        };
        let (dim, steps) = (
            usize::try_from(dim).map_err(engine_error)?,
            usize::try_from(steps).map_err(engine_error)?,
        );
        if dim != self.encoder_dim {
            return Err(AudioError::Engine("the Parakeet encoder output is not as expected"));
        }
        let valid = valid_lengths
            .first()
            .and_then(|length| usize::try_from(*length).ok())
            .unwrap_or(steps)
            .min(steps);
        // [dim][steps] -> [steps][dim], one row per frame for the joiner.
        let mut rows = vec![0.0f32; valid * dim];
        for channel in 0..dim {
            for step in 0..valid {
                rows[step * dim + channel] = encoded[channel * steps + step];
            }
        }
        Ok((rows, valid))
    }

    /// Runs the prediction network on `token`, updating `state` (h then c).
    fn predict(
        &self,
        token: usize,
        state: &mut (Vec<f32>, Vec<f32>),
    ) -> Result<Vec<f32>, AudioError> {
        let shape = [self.decoder_layers, 1_usize, self.decoder_dim];
        let targets =
            Tensor::from_array(([1_usize, 1], vec![i32::try_from(token).map_err(engine_error)?]))
                .map_err(engine_error)?;
        let length = Tensor::from_array(([1_usize], vec![1_i32])).map_err(engine_error)?;
        let hidden =
            Tensor::from_array((shape, std::mem::take(&mut state.0))).map_err(engine_error)?;
        let cell =
            Tensor::from_array((shape, std::mem::take(&mut state.1))).map_err(engine_error)?;
        let mut decoder = lock(&self.decoder);
        let outputs = decoder
            .run(ort::inputs![
                "targets" => targets,
                "target_length" => length,
                "states.1" => hidden,
                "onnx::Slice_3" => cell
            ])
            .map_err(engine_error)?;
        let (_, out) = outputs["outputs"].try_extract_tensor::<f32>().map_err(engine_error)?;
        let (_, next_hidden) =
            outputs["states"].try_extract_tensor::<f32>().map_err(engine_error)?;
        let (_, next_cell) = outputs["162"].try_extract_tensor::<f32>().map_err(engine_error)?;
        let size = self.decoder_layers * self.decoder_dim;
        if out.len() != self.decoder_dim || next_hidden.len() != size || next_cell.len() != size {
            return Err(AudioError::Engine("the Parakeet decoder output is not as expected"));
        }
        state.0 = next_hidden.to_vec();
        state.1 = next_cell.to_vec();
        Ok(out.to_vec())
    }

    fn join(&self, encoder_row: &[f32], decoder_out: &[f32]) -> Result<Vec<f32>, AudioError> {
        let encoder = Tensor::from_array(([1_usize, self.encoder_dim, 1], encoder_row.to_vec()))
            .map_err(engine_error)?;
        let decoder = Tensor::from_array(([1_usize, self.decoder_dim, 1], decoder_out.to_vec()))
            .map_err(engine_error)?;
        let mut joiner = lock(&self.joiner);
        let outputs = joiner
            .run(ort::inputs!["encoder_outputs" => encoder, "decoder_outputs" => decoder])
            .map_err(engine_error)?;
        let (_, logits) = outputs["outputs"].try_extract_tensor::<f32>().map_err(engine_error)?;
        if logits.len() <= self.blank + 1 {
            return Err(AudioError::Engine("the Parakeet joiner output is not as expected"));
        }
        Ok(logits.to_vec())
    }

    /// TDT greedy search, as sherpa-onnx decodes `NeMo` TDT models.
    fn decode(
        &self,
        rows: &[f32],
        steps: usize,
        deadline: Instant,
    ) -> Result<Vec<Emitted>, AudioError> {
        let size = self.decoder_layers * self.decoder_dim;
        let mut state = (vec![0.0f32; size], vec![0.0f32; size]);
        let mut decoder_out = self.predict(self.blank, &mut state)?;
        let mut emitted = Vec::new();
        let mut frame = 0;
        let mut on_frame = 0;
        while frame < steps {
            if Instant::now() >= deadline {
                return Err(AudioError::Timeout);
            }
            let row = &rows[frame * self.encoder_dim..(frame + 1) * self.encoder_dim];
            let logits = self.join(row, &decoder_out)?;
            let (tokens, durations) = logits.split_at(self.blank + 1);
            let token = argmax(tokens);
            let mut skip = argmax(durations);
            if token != self.blank {
                emitted.push(Emitted { token, frame, logprob: log_softmax_at(tokens, token) });
                decoder_out = self.predict(token, &mut state)?;
                on_frame += 1;
            }
            if skip > 0 {
                on_frame = 0;
            }
            if on_frame >= MAX_SYMBOLS_PER_FRAME {
                on_frame = 0;
                skip = 1;
            }
            if token == self.blank && skip == 0 {
                on_frame = 0;
                skip = 1;
            }
            frame += skip;
        }
        Ok(emitted)
    }

    fn segments(&self, emitted: &[Emitted], duration_ms: u64) -> Vec<TranscriptSegment> {
        let mut segments = Vec::new();
        let mut text = String::new();
        let mut start_ms = 0;
        let mut last_ms = 0;
        let mut logprob = 0.0f32;
        let mut count = 0u32;
        let flush = |text: &mut String,
                     start: u64,
                     end: u64,
                     logprob: f32,
                     count: u32,
                     out: &mut Vec<TranscriptSegment>| {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.push(TranscriptSegment {
                    start_ms: start.min(duration_ms),
                    end_ms: end.clamp(start.min(duration_ms), duration_ms),
                    text: trimmed.to_owned(),
                    #[allow(clippy::cast_precision_loss)] // A token count, far below 2^23.
                    avg_logprob: if count == 0 { 0.0 } else { logprob / count as f32 },
                    // TDT has no no-speech head; the VAD already chose speech.
                    no_speech_prob: 0.0,
                });
            }
            text.clear();
        };
        for item in emitted {
            let piece = self.pieces.get(item.token).map_or("", String::as_str);
            if piece.is_empty() {
                continue;
            }
            let at = item.frame as u64 * FRAME_MS;
            let word_start = piece.starts_with(' ');
            let gap = !text.is_empty() && at.saturating_sub(last_ms) > SEGMENT_GAP_MS;
            let long = !text.is_empty() && at.saturating_sub(start_ms) > MAX_SEGMENT_MS;
            if word_start && (gap || long) {
                flush(&mut text, start_ms, last_ms + FRAME_MS, logprob, count, &mut segments);
                logprob = 0.0;
                count = 0;
            }
            if text.is_empty() {
                start_ms = at;
            }
            text.push_str(piece);
            logprob += item.logprob;
            count += 1;
            last_ms = at;
            if piece.ends_with(['.', '?', '!']) {
                flush(&mut text, start_ms, last_ms + FRAME_MS, logprob, count, &mut segments);
                logprob = 0.0;
                count = 0;
            }
        }
        flush(&mut text, start_ms, last_ms + FRAME_MS, logprob, count, &mut segments);
        segments
    }
}

fn argmax(values: &[f32]) -> usize {
    let mut best = 0;
    for (index, value) in values.iter().enumerate() {
        if *value > values[best] {
            best = index;
        }
    }
    best
}

fn log_softmax_at(values: &[f32], index: usize) -> f32 {
    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let sum: f32 = values.iter().map(|value| (value - max).exp()).sum();
    values[index] - max - sum.ln()
}

impl SttEngine for ParakeetEngine {
    fn transcribe(
        &self,
        chunk: &AudioChunk16k,
        _options: &SttOptions,
        deadline: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError> {
        if Instant::now() >= deadline {
            return Err(AudioError::Timeout);
        }
        let model = self.slot.get(|| self.load())?;
        let (rows, steps) = model.encode(&chunk.samples)?;
        if Instant::now() >= deadline {
            return Err(AudioError::Timeout);
        }
        let emitted = model.decode(&rows, steps, deadline)?;
        Ok(model.segments(&emitted, chunk.duration_ms()))
    }

    fn warm(&self) -> Result<(), AudioError> {
        self.slot.get(|| self.load()).map(drop)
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
        "parakeet"
    }

    fn model_id(&self) -> String {
        self.model.id().as_str().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_list_is_read_strictly() {
        let text = "<unk> 0\n\u{2581}the 1\ning 2\n<blk> 3\n";
        let pieces = parse_tokens(text, 4).expect("tokens");
        assert_eq!(pieces, ["", " the", "ing", ""]);
        assert!(parse_tokens(text, 5).is_err(), "a count that does not match the model");
        assert!(parse_tokens("a x\n", 1).is_err());
        assert!(parse_tokens("a 9\n", 1).is_err(), "an id out of range");
    }

    #[test]
    fn argmax_and_log_softmax_agree() {
        let values = [0.1, 2.0, -1.0, 1.5];
        assert_eq!(argmax(&values), 1);
        let total: f32 = (0..values.len()).map(|index| log_softmax_at(&values, index).exp()).sum();
        assert!((total - 1.0).abs() < 1e-5);
        assert!(log_softmax_at(&values, 1) > log_softmax_at(&values, 3));
    }
}
