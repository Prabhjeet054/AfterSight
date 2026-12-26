//! ONNX Runtime and the Hugging Face tokenizer, for the models in
//! [`crate::MODEL_SPECS`].
//!
//! Two paths, chosen per text by its own token count, so a text always takes
//! the same one:
//!
//! - `CoreML` (Apple silicon, the default there): one `MLProgram` session
//!   with fixed input shapes, [`COREML_ROWS`] × [`COREML_TOKENS`]. Texts of
//!   up to [`COREML_TOKENS`] tokens (every chunk the chunker makes) run here,
//!   padded. Fixed shapes are required: with dynamic shapes ONNX Runtime
//!   1.31's `CoreML` provider either takes almost none of the graph
//!   (`NeuralNetwork`) or crashes the process (`MLProgram`). ADR 0036.
//! - The CPU: one text per run at its own length, up to the model's 512
//!   tokens. Every text when the provider is [`Provider::Cpu`], and longer
//!   texts otherwise (that session is opened the first time one arrives).
//!
//! Determinism: fixed intra-op threads, one inter-op thread, ONNX Runtime's
//! deterministic compute, and the per-text path give bitwise-identical
//! vectors for the same text on the same machine, alone or in any batch.
//! Across machines kernels differ (NEON, AVX2, AVX-512, GPU families sum in
//! different orders): vectors agree to a cosine of at least 0.9999, not bit
//! for bit. ADR 0036.

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use aftersight_models::{ModelKind, VerifiedModelPath};
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use tokenizers::{Tokenizer, TruncationDirection, TruncationParams, TruncationStrategy};

use crate::embedder::{EmbedKind, InferenceEngine};
use crate::spec::{spec, ModelSpec, Pooling};
use crate::EmbedError;

/// Where inference runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    /// ONNX Runtime's CPU kernels.
    Cpu,
    /// `CoreML` with fixed shapes for texts of up to [`COREML_TOKENS`]
    /// tokens, the CPU for longer ones. Falls back to the CPU when `CoreML`
    /// cannot open the model.
    CoreMl,
    /// The build's opt-in GPU provider with the same fixed shapes as
    /// `CoreML`, the CPU for longer texts: `DirectML` (`DirectX` 12 GPUs,
    /// Windows builds with the `directml` feature) or CUDA (Linux builds with
    /// the `onnx-cuda` feature, off by default). Falls back to the CPU when
    /// the provider cannot open the model, and is the CPU in builds without
    /// either feature.
    DirectMl,
}

impl Default for Provider {
    /// `CoreML` on Apple silicon, `DirectML` on Windows builds with the
    /// `directml` feature, CUDA on Linux builds with `onnx-cuda`, the CPU
    /// elsewhere.
    fn default() -> Self {
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Self::CoreMl
        } else if aftersight_models::has_directml() || aftersight_models::has_cuda() {
            Self::DirectMl
        } else {
            Self::Cpu
        }
    }
}

/// Rows of the fixed `CoreML` input (the default batch size).
pub const COREML_ROWS: usize = 32;
/// Tokens of the fixed `CoreML` input: the chunker's window.
pub const COREML_TOKENS: usize = 256;

/// ONNX Runtime settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OnnxConfig {
    /// Intra-op threads (1 to 8): fixed, for determinism. Also the cores of
    /// each governor permit.
    pub threads: u16,
    /// Where inference runs.
    pub provider: Provider,
}

impl Default for OnnxConfig {
    fn default() -> Self {
        Self { threads: 2, provider: Provider::default() }
    }
}

impl OnnxConfig {
    /// The same settings with at most `max` threads (the governor's
    /// `max_ml_cores`).
    #[must_use]
    pub fn capped(self, max: u32) -> Self {
        let max = u16::try_from(max.max(1)).unwrap_or(u16::MAX);
        Self { threads: self.threads.clamp(1, max), ..self }
    }
}

/// A text is cut to this many characters per token of the model's maximum
/// before tokenizing, which bounds the tokenizer's work on huge inputs. A
/// token covers far fewer characters (16 at most in the e5 vocabulary), so
/// the tokens kept are the same as without the cut.
const MAX_CHARS_PER_TOKEN: usize = 64;

/// The text's first `max_chars` characters, ending on a char boundary.
fn precut(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

#[cfg(test)]
pub(crate) fn precut_for_tests(text: &str, max_chars: usize) -> &str {
    precut(text, max_chars)
}

/// The token ids of the model's input for `text`: prefix, text, special
/// tokens, cut by tokens to the model's maximum.
pub(crate) fn token_ids(
    tokenizer: &Tokenizer,
    spec: &ModelSpec,
    text: &str,
    kind: EmbedKind,
) -> Result<Vec<u32>, EmbedError> {
    Ok(encode(tokenizer, spec, text, kind)?.1.get_ids().to_vec())
}

/// The model's input string for `text` (prefix and pre-cut text) and its
/// encoding, whose offsets index that string.
pub(crate) fn encode(
    tokenizer: &Tokenizer,
    spec: &ModelSpec,
    text: &str,
    kind: EmbedKind,
) -> Result<(String, tokenizers::Encoding), EmbedError> {
    let prefix = match kind {
        EmbedKind::Query => spec.query_prefix,
        EmbedKind::Passage => spec.passage_prefix,
    };
    let input = format!("{prefix}{}", precut(text, spec.max_tokens * MAX_CHARS_PER_TOKEN));
    let encoding = tokenizer
        .encode(input.as_str(), true)
        .map_err(|_| EmbedError::Engine("the text could not be tokenized"))?;
    Ok((input, encoding))
}

/// The tokenizer from `tokenizer.json`, cutting at the model's maximum.
pub(crate) fn load_tokenizer(
    model: &VerifiedModelPath,
    spec: &ModelSpec,
) -> Result<Tokenizer, EmbedError> {
    let path =
        model.file("tokenizer.json").ok_or(EmbedError::Model("tokenizer.json is missing"))?;
    let mut tokenizer = Tokenizer::from_file(path)
        .map_err(|_| EmbedError::Model("tokenizer.json could not be read"))?;
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: spec.max_tokens,
            strategy: TruncationStrategy::LongestFirst,
            stride: 0,
            direction: TruncationDirection::Right,
        }))
        .map_err(|_| EmbedError::Model("the tokenizer cannot truncate"))?;
    tokenizer.with_padding(None);
    Ok(tokenizer)
}

/// A session and the fixed shape it was compiled for, if any.
struct Runner {
    session: Mutex<Session>,
    fixed: Option<(usize, usize)>,
}

pub(crate) struct OnnxEngine {
    spec: &'static ModelSpec,
    model_id: String,
    tokenizer: Tokenizer,
    pad_id: i64,
    primary: PathBuf,
    token_types: bool,
    threads: u16,
    coreml: Option<Runner>,
    /// Opened at load for [`Provider::Cpu`], otherwise on first need.
    cpu: Mutex<Option<Runner>>,
    // Held so the shared environment outlives the sessions.
    environment: Environment,
}

const INPUTS: [&str; 3] = ["input_ids", "attention_mask", "token_type_ids"];
const OUTPUT: &str = "last_hidden_state";

impl OnnxEngine {
    pub(crate) fn load(model: &VerifiedModelPath, config: OnnxConfig) -> Result<Self, EmbedError> {
        if model.kind() != ModelKind::TextEmbed {
            return Err(EmbedError::Model("not a text-embedding model"));
        }
        let spec = spec(model.id().as_str())
            .ok_or(EmbedError::Model("no model card spec for this embedding model"))?;
        let tokenizer = load_tokenizer(model, spec)?;
        let pad_id = tokenizer.token_to_id("<pad>").map_or(0, i64::from);
        let environment = aftersight_models::onnx_environment()
            .ok_or(EmbedError::Engine("ONNX Runtime could not start"))?;
        let threads = config.threads.clamp(1, 8);
        let primary = model.primary().to_path_buf();
        let cpu = open(&environment, &primary, threads, None, Provider::Cpu)?;
        let token_types = check_io(&cpu)?;
        let coreml = match config.provider {
            Provider::Cpu => None,
            Provider::CoreMl | Provider::DirectMl => {
                let fixed = Some((COREML_ROWS, COREML_TOKENS));
                let opened = open(&environment, &primary, threads, fixed, config.provider);
                if opened.is_err() {
                    tracing::warn!(provider = ?config.provider, "the GPU provider could not open the embedding model; using the CPU");
                }
                opened.ok()
            }
        };
        // With CoreML the CPU session is only for long texts: freed now,
        // opened again when one arrives.
        let cpu = if coreml.is_some() { None } else { Some(cpu) };
        Ok(Self {
            spec,
            model_id: model.id().as_str().to_owned(),
            tokenizer,
            pad_id,
            primary,
            token_types,
            threads,
            coreml,
            cpu: Mutex::new(cpu),
            environment,
        })
    }

    fn run_cpu(&self, ids: &[&[u32]]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let mut cpu = self.cpu.lock().unwrap_or_else(PoisonError::into_inner);
        if cpu.is_none() {
            *cpu = Some(open(&self.environment, &self.primary, self.threads, None, Provider::Cpu)?);
        }
        let runner = cpu.as_ref().ok_or(EmbedError::Engine("no CPU session"))?;
        // One text per run: with dynamic shapes the kernels' blocking, and so
        // the last bits, depend on the padded shape. Alone, a text's shape is
        // its own.
        let mut out = Vec::with_capacity(ids.len());
        for tokens in ids {
            out.extend(self.run(runner, &[tokens])?);
        }
        Ok(out)
    }

    /// Vectors for `ids` (at most the runner's rows when it is fixed).
    fn run(&self, runner: &Runner, ids: &[&[u32]]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let longest = ids.iter().map(|tokens| tokens.len()).max().unwrap_or(0).max(1);
        let (rows, width) = runner.fixed.unwrap_or((ids.len(), longest));
        if ids.len() > rows || longest > width {
            return Err(EmbedError::Engine("a batch does not fit the session's shape"));
        }
        let mut input_ids = vec![self.pad_id; rows * width];
        let mut mask = vec![0_i64; rows * width];
        for (row, tokens) in ids.iter().enumerate() {
            for (column, id) in tokens.iter().enumerate() {
                input_ids[row * width + column] = i64::from(*id);
                mask[row * width + column] = 1;
            }
        }
        let tensor = |values: Vec<i64>| Tensor::from_array(([rows, width], values));
        let mut inputs: Vec<(&str, SessionInputValue<'_>)> = vec![
            (INPUTS[0], tensor(input_ids).map_err(engine_error)?.into()),
            (INPUTS[1], tensor(mask.clone()).map_err(engine_error)?.into()),
        ];
        if self.token_types {
            inputs.push((INPUTS[2], tensor(vec![0; rows * width]).map_err(engine_error)?.into()));
        }
        let mut session = runner.session.lock().unwrap_or_else(PoisonError::into_inner);
        let outputs = session.run(inputs).map_err(engine_error)?;
        let (shape, hidden) = outputs[OUTPUT].try_extract_tensor::<f32>().map_err(engine_error)?;
        let dim = self.spec.dim;
        if shape.len() != 3
            || usize::try_from(shape[0]).ok() != Some(rows)
            || usize::try_from(shape[1]).ok() != Some(width)
            || usize::try_from(shape[2]).ok() != Some(dim)
        {
            return Err(EmbedError::Engine("the embedding model returned an unexpected shape"));
        }
        Ok((0..ids.len())
            .map(|row| {
                let tokens = &hidden[row * width * dim..(row + 1) * width * dim];
                let used = &mask[row * width..(row + 1) * width];
                pool(tokens, used, dim, self.spec.pooling, self.spec.normalize)
            })
            .collect())
    }
}

/// Opens the model: dynamic shapes on the CPU, or `fixed` (rows, tokens) on
/// `provider` (`CoreML` as an `MLProgram`, or `DirectML`).
fn open(
    environment: &Environment,
    path: &PathBuf,
    threads: u16,
    fixed: Option<(usize, usize)>,
    provider: Provider,
) -> Result<Runner, EmbedError> {
    let providers = match (fixed, provider) {
        (None, _) | (Some(_), Provider::Cpu) => cpu_providers(),
        (Some(_), Provider::CoreMl) => coreml_providers(),
        (Some(_), Provider::DirectMl) => directml_providers(),
    };
    // DirectML supports neither memory patterns nor parallel execution
    // (ONNX Runtime's DirectML provider documentation).
    let directml = fixed.is_some() && provider == Provider::DirectMl;
    let mut builder = Session::builder(environment)
        .and_then(|builder| Ok(builder.with_no_environment_execution_providers()?))
        .and_then(|builder| Ok(builder.with_execution_providers(providers)?))
        .and_then(|builder| Ok(builder.with_intra_threads(usize::from(threads))?))
        .and_then(|builder| Ok(builder.with_inter_threads(1)?))
        .and_then(|builder| Ok(builder.with_intra_op_spinning(false)?))
        .and_then(|builder| Ok(builder.with_deterministic_compute(true)?))
        .and_then(|builder| Ok(builder.with_optimization_level(GraphOptimizationLevel::Level3)?))
        .and_then(|builder| Ok(builder.with_memory_pattern(!directml)?))
        .and_then(|builder| Ok(builder.with_parallel_execution(false)?))
        .map_err(|_| EmbedError::Engine("ONNX Runtime session options failed"))?;
    if let Some((rows, tokens)) = fixed {
        let as_dim = |value: usize| i64::try_from(value).unwrap_or(i64::MAX);
        let options = |_| EmbedError::Engine("ONNX Runtime session options failed");
        builder = builder.with_dimension_override("batch_size", as_dim(rows)).map_err(options)?;
        builder =
            builder.with_dimension_override("sequence_length", as_dim(tokens)).map_err(options)?;
    }
    let session = builder
        .commit_from_file(path)
        .map_err(|_| EmbedError::Engine("the embedding model could not be opened"))?;
    Ok(Runner { session: Mutex::new(session), fixed })
}

/// Checks the inputs and output; returns whether `token_type_ids` is taken.
fn check_io(runner: &Runner) -> Result<bool, EmbedError> {
    let session = runner.session.lock().unwrap_or_else(PoisonError::into_inner);
    let inputs: Vec<&str> = session.inputs().iter().map(ort::value::Outlet::name).collect();
    if !inputs.contains(&INPUTS[0])
        || !inputs.contains(&INPUTS[1])
        || inputs.iter().any(|name| !INPUTS.contains(name))
    {
        return Err(EmbedError::Model("the embedding model has unexpected inputs"));
    }
    if !session.outputs().iter().any(|outlet| outlet.name() == OUTPUT) {
        return Err(EmbedError::Model("the embedding model has no last_hidden_state"));
    }
    Ok(inputs.contains(&INPUTS[2]))
}

fn cpu_providers() -> Vec<ort::ep::ExecutionProviderDispatch> {
    vec![ort::ep::cpu::CPU::default().build()]
}

/// `CoreML` as an `MLProgram` on every compute unit, the CPU for any node it
/// does not take.
fn coreml_providers() -> Vec<ort::ep::ExecutionProviderDispatch> {
    #[cfg(target_os = "macos")]
    {
        use ort::ep::coreml::{ComputeUnits, CoreML, ModelFormat};
        vec![
            CoreML::default()
                .with_model_format(ModelFormat::MLProgram)
                .with_compute_units(ComputeUnits::All)
                .with_static_input_shapes(true)
                .build(),
            ort::ep::cpu::CPU::default().build(),
        ]
    }
    #[cfg(not(target_os = "macos"))]
    {
        cpu_providers()
    }
}

/// `DirectML` on every `DirectX` 12 adapter it picks (device 0), the CPU for any
/// node it does not take. The CPU alone in builds without the feature.
fn directml_providers() -> Vec<ort::ep::ExecutionProviderDispatch> {
    aftersight_models::gpu_then_cpu()
}

fn engine_error(_: ort::Error) -> EmbedError {
    EmbedError::Engine("ONNX Runtime failed")
}

impl InferenceEngine for OnnxEngine {
    fn infer(&self, texts: &[&str], kind: EmbedKind) -> Result<Vec<Vec<f32>>, EmbedError> {
        let ids = texts
            .iter()
            .map(|text| token_ids(&self.tokenizer, self.spec, text, kind))
            .collect::<Result<Vec<_>, _>>()?;
        // Each text's path depends on its own length only.
        let fits = |tokens: &Vec<u32>| self.coreml.is_some() && tokens.len() <= COREML_TOKENS;
        let (short, long): (Vec<usize>, Vec<usize>) = (0..ids.len()).partition(|&i| fits(&ids[i]));
        let mut out: Vec<Option<Vec<f32>>> = vec![None; ids.len()];
        if let Some(coreml) = &self.coreml {
            for group in short.chunks(COREML_ROWS) {
                let batch: Vec<&[u32]> = group.iter().map(|&i| ids[i].as_slice()).collect();
                for (&i, vector) in group.iter().zip(self.run(coreml, &batch)?) {
                    out[i] = Some(vector);
                }
            }
        }
        if !long.is_empty() {
            let batch: Vec<&[u32]> = long.iter().map(|&i| ids[i].as_slice()).collect();
            for (&i, vector) in long.iter().zip(self.run_cpu(&batch)?) {
                out[i] = Some(vector);
            }
        }
        out.into_iter()
            .map(|vector| vector.ok_or(EmbedError::Engine("a text got no vector")))
            .collect()
    }

    fn dim(&self) -> usize {
        self.spec.dim
    }

    fn installed(&self) -> bool {
        self.primary.is_file()
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn cores(&self) -> u32 {
        u32::from(self.threads)
    }

    fn token_count(&self, text: &str, kind: EmbedKind) -> Result<usize, EmbedError> {
        Ok(token_ids(&self.tokenizer, self.spec, text, kind)?.len())
    }

    fn token_spans(&self, text: &str) -> Result<Vec<std::ops::Range<usize>>, EmbedError> {
        token_spans(&self.tokenizer, text)
    }
}

/// Byte ranges of `text`'s tokens with no special tokens. The tokenizer
/// cuts at the model's maximum; the rest comes back as overflowing
/// encodings, whose offsets also index `text`.
pub(crate) fn token_spans(
    tokenizer: &Tokenizer,
    text: &str,
) -> Result<Vec<std::ops::Range<usize>>, EmbedError> {
    let encoding = tokenizer
        .encode(text, false)
        .map_err(|_| EmbedError::Engine("the text could not be tokenized"))?;
    let mut spans: Vec<std::ops::Range<usize>> = std::iter::once(&encoding)
        .chain(encoding.get_overflowing())
        .flat_map(|part| part.get_offsets().iter().map(|&(start, end)| start..end))
        .filter(|span| span.start < span.end && span.end <= text.len())
        .collect();
    spans.sort_by_key(|span| (span.start, span.end));
    spans.dedup();
    // Offsets are byte offsets on char boundaries; drop any that are not, so
    // slicing by them cannot panic.
    spans.retain(|span| text.is_char_boundary(span.start) && text.is_char_boundary(span.end));
    Ok(spans)
}

/// One text's vector from its token vectors (`width × dim`, row-major) and
/// attention mask, summed in token order so the result is reproducible.
pub(crate) fn pool(
    tokens: &[f32],
    mask: &[i64],
    dim: usize,
    pooling: Pooling,
    normalize: bool,
) -> Vec<f32> {
    let mut out = vec![0.0_f32; dim];
    match pooling {
        Pooling::Cls => out.copy_from_slice(&tokens[..dim]),
        Pooling::Mean => {
            let mut count = 0_u32;
            for (token, used) in tokens.chunks_exact(dim).zip(mask) {
                if *used == 0 {
                    continue;
                }
                count += 1;
                for (sum, value) in out.iter_mut().zip(token) {
                    *sum += value;
                }
            }
            let count = f32::from(u16::try_from(count.max(1)).unwrap_or(u16::MAX));
            for value in &mut out {
                *value /= count;
            }
        }
    }
    if normalize {
        let norm = out.iter().map(|value| value * value).sum::<f32>().sqrt();
        if norm > 0.0 {
            for value in &mut out {
                *value /= norm;
            }
        }
    }
    out
}
