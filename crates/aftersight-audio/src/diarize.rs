//! Local speaker diarization for one chunk (Prompt 10, ADR 0033).
//!
//! Two ONNX models, both opened from a [`VerifiedModelPath`] on the shared
//! ONNX Runtime environment, CPU provider (`DirectML` first on Windows builds
//! with the `directml` feature, falling back to the CPU; ADR 0044 (As built, P2-07)):
//!
//! - **Segmentation**: pyannote segmentation-3.0 (sherpa-onnx export). Raw
//!   16 kHz audio in 10 s windows; per frame (every 270 samples, 991-sample
//!   receptive field) a powerset class over up to 3 local speakers, at most 2
//!   at once.
//! - **Embedding**: 3D-Speaker CAM++ (`VoxCeleb`, English), 512 values from
//!   80-bin Kaldi filterbanks ([`crate::fbank`]).
//!
//! Per chunk: windows every [`DiarizerConfig::window_step_ms`] (one padded
//! window for a chunk up to 10 s); a voiceprint for every local speaker of
//! every window from the frames where only that speaker talks; average-linkage
//! clustering on cosine similarity, never joining two speakers of one window;
//! then, per 270-sample bin, a speaker is active when at least half of the
//! windows covering the bin say so. Turns shorter than
//! [`DiarizerConfig::min_turn_ms`] are dropped and gaps under
//! [`DiarizerConfig::merge_gap_ms`] are joined. Each turn carries its
//! cluster's mean voiceprint, which only [`crate::SpeakerTracker`] and the
//! encrypted store ever see.

// Sample and frame counts of a 30 s chunk: the usize/u64/f32 conversions
// cannot lose anything that matters.
#![allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use aftersight_models::{ModelKind, VerifiedModelPath};
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;

use crate::error::AudioError;
use crate::fbank::{Fbank, FBANK_BINS};
use crate::silero::environment;
use crate::traits::Diarizer;
use crate::types::{AudioChunk16k, Turn, SAMPLES_PER_MS, SPEAKER_EMBEDDING_DIM};
use crate::warm::WarmSlot;

/// Samples in one segmentation window (10 s).
const WINDOW: usize = 160_000;
/// Samples between segmentation frames.
const FRAME_STEP: usize = 270;
/// Samples one frame hears; its centre is half of this past its start.
const RECEPTIVE_FIELD: usize = 991;
/// Local speakers per window.
const LOCAL_SPEAKERS: usize = 3;
/// Powerset classes: none, {0}, {1}, {2}, {0,1}, {0,2}, {1,2}.
const CLASSES: usize = 7;
const POWERSET: [u8; CLASSES] = [0b000, 0b001, 0b010, 0b100, 0b011, 0b101, 0b110];
/// Chunks shorter than this have no turns.
const MIN_CHUNK_SAMPLES: usize = 8_000;

/// Diarizer settings. The thresholds come from `evals/diarization`.
#[derive(Debug, Clone, PartialEq)]
pub struct DiarizerConfig {
    /// ONNX Runtime threads per model.
    pub threads: u16,
    /// Unload both models after this long unused.
    pub unload_after: Duration,
    /// Milliseconds between segmentation windows in chunks over 10 s.
    pub window_step_ms: u32,
    /// Two clusters join while their mean cosine similarity is at least this.
    pub cluster_threshold: f32,
    /// Speech (one speaker alone) needed for a voiceprint, milliseconds.
    pub min_embed_ms: u32,
    /// A local speaker's speech is split into separate voiceprints at pauses
    /// this long, milliseconds.
    pub split_gap_ms: u32,
    /// Longest speech behind one voiceprint, milliseconds.
    pub max_piece_ms: u32,
    /// A cluster with less speech than this in a chunk joins the most
    /// similar larger one, milliseconds.
    pub min_cluster_ms: u32,
    /// Shorter turns are dropped, milliseconds.
    pub min_turn_ms: u32,
    /// Gaps in one speaker's speech shorter than this are joined, milliseconds.
    pub merge_gap_ms: u32,
}

impl Default for DiarizerConfig {
    fn default() -> Self {
        Self {
            threads: 2,
            unload_after: Duration::from_mins(10),
            window_step_ms: 2_500,
            cluster_threshold: 0.55,
            min_embed_ms: 500,
            split_gap_ms: 100,
            max_piece_ms: 3_000,
            min_cluster_ms: 4_000,
            min_turn_ms: 250,
            merge_gap_ms: 500,
        }
    }
}

struct Models {
    segmentation: Mutex<Session>,
    embedding: Mutex<Session>,
    fbank: Fbank,
}

/// The local diarizer. See the module docs.
pub struct LocalDiarizer {
    segmentation: VerifiedModelPath,
    embedding: VerifiedModelPath,
    config: DiarizerConfig,
    slot: WarmSlot<Models>,
}

impl std::fmt::Debug for LocalDiarizer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalDiarizer")
            .field("segmentation", &self.segmentation.id())
            .field("embedding", &self.embedding.id())
            .field("loaded", &self.slot.is_loaded())
            .finish_non_exhaustive()
    }
}

fn engine_error(_: impl Sized) -> AudioError {
    AudioError::Engine("diarization inference failed")
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn check(deadline: Instant) -> Result<(), AudioError> {
    if Instant::now() >= deadline {
        Err(AudioError::Timeout)
    } else {
        Ok(())
    }
}

impl LocalDiarizer {
    /// A diarizer for the two models. Nothing is loaded until the first
    /// chunk or [`Diarizer::warm`].
    ///
    /// # Errors
    ///
    /// [`AudioError::Engine`] when the models are not a segmentation and a
    /// speaker embedding model; [`AudioError::Format`] for bad settings.
    pub fn new(
        segmentation: VerifiedModelPath,
        embedding: VerifiedModelPath,
        config: DiarizerConfig,
    ) -> Result<Self, AudioError> {
        if segmentation.kind() != ModelKind::DiarizeSeg
            || embedding.kind() != ModelKind::SpeakerEmbed
        {
            return Err(AudioError::Engine("the models are not diarization models"));
        }
        let threshold_ok = config.cluster_threshold.is_finite()
            && (-1.0..=1.0).contains(&config.cluster_threshold);
        if config.threads == 0
            || config.unload_after.is_zero()
            || config.window_step_ms == 0
            || config.window_step_ms > 10_000
            || !threshold_ok
        {
            return Err(AudioError::Format("diarizer settings are out of range"));
        }
        let slot = WarmSlot::new(config.unload_after);
        Ok(Self { segmentation, embedding, config, slot })
    }

    /// Whether the models are in memory now.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.slot.is_loaded()
    }

    /// How many times the models have been loaded.
    #[must_use]
    pub fn loads(&self) -> u64 {
        self.slot.loads()
    }

    fn session(&self, model: &VerifiedModelPath) -> Result<Session, AudioError> {
        let environment = environment()?;
        let threads = usize::from(self.config.threads);
        Session::builder(&environment)
            .and_then(|builder| {
                Ok(builder.with_execution_providers(aftersight_models::directml_then_cpu())?)
            })
            // DirectML takes neither memory patterns nor parallel execution.
            .and_then(|builder| Ok(builder.with_memory_pattern(!aftersight_models::has_directml())?))
            .and_then(|builder| Ok(builder.with_parallel_execution(false)?))
            .and_then(|builder| Ok(builder.with_intra_threads(threads)?))
            .and_then(
                |builder| Ok(builder.with_optimization_level(GraphOptimizationLevel::Level3)?),
            )
            .and_then(|mut builder| builder.commit_from_file(model.primary()))
            .map_err(|_| AudioError::Engine("a diarization model could not be opened"))
    }

    fn load(&self) -> Result<Models, AudioError> {
        let segmentation = self.session(&self.segmentation)?;
        let embedding = self.session(&self.embedding)?;
        let inputs = |session: &Session| -> Vec<String> {
            session.inputs().iter().map(|input| input.name().to_owned()).collect()
        };
        let outputs = |session: &Session| -> Vec<String> {
            session.outputs().iter().map(|output| output.name().to_owned()).collect()
        };
        let meta = |session: &Session, key: &str| -> Option<usize> {
            session.metadata().ok()?.custom(key)?.parse().ok()
        };
        let expected = inputs(&segmentation) == ["x"]
            && outputs(&segmentation) == ["y"]
            && inputs(&embedding) == ["x"]
            && outputs(&embedding) == ["embedding"]
            && meta(&segmentation, "window_size") == Some(WINDOW)
            && meta(&segmentation, "receptive_field_shift") == Some(FRAME_STEP)
            && meta(&segmentation, "receptive_field_size") == Some(RECEPTIVE_FIELD)
            && meta(&segmentation, "num_classes") == Some(CLASSES)
            && meta(&embedding, "output_dim") == Some(SPEAKER_EMBEDDING_DIM);
        if !expected {
            return Err(AudioError::Engine("the diarization models are not as expected"));
        }
        Ok(Models {
            segmentation: Mutex::new(segmentation),
            embedding: Mutex::new(embedding),
            fbank: Fbank::new(),
        })
    }
}

impl Models {
    /// Per window, per frame: the bit set of active local speakers.
    fn segment(&self, audio: &[f32], windows: usize) -> Result<Vec<Vec<u8>>, AudioError> {
        let input = Tensor::from_array(([windows, 1_usize, WINDOW], audio.to_vec()))
            .map_err(engine_error)?;
        let mut session = lock(&self.segmentation);
        let outputs = session.run(ort::inputs!["x" => input]).map_err(engine_error)?;
        let (shape, scores) = outputs["y"].try_extract_tensor::<f32>().map_err(engine_error)?;
        let dims: Vec<i64> = shape.iter().copied().collect();
        let [count, frames, classes] = dims[..] else {
            return Err(AudioError::Engine("the segmentation output is not as expected"));
        };
        let (count, frames, classes) = (
            usize::try_from(count).map_err(engine_error)?,
            usize::try_from(frames).map_err(engine_error)?,
            usize::try_from(classes).map_err(engine_error)?,
        );
        if count != windows || classes != CLASSES || scores.len() != count * frames * classes {
            return Err(AudioError::Engine("the segmentation output is not as expected"));
        }
        Ok((0..count)
            .map(|window| {
                (0..frames)
                    .map(|frame| {
                        let row = &scores[(window * frames + frame) * CLASSES..][..CLASSES];
                        let best =
                            (0..CLASSES).max_by(|a, b| row[*a].total_cmp(&row[*b])).unwrap_or(0);
                        POWERSET[best]
                    })
                    .collect()
            })
            .collect())
    }

    /// A unit-length voiceprint, or `None` when there is too little audio.
    fn embed(&self, samples: &[f32]) -> Result<Option<Vec<f32>>, AudioError> {
        let (features, frames) = self.fbank.features(samples);
        if frames < 10 {
            return Ok(None);
        }
        let input =
            Tensor::from_array(([1_usize, frames, FBANK_BINS], features)).map_err(engine_error)?;
        let mut session = lock(&self.embedding);
        let outputs = session.run(ort::inputs!["x" => input]).map_err(engine_error)?;
        let (_, values) = outputs["embedding"].try_extract_tensor::<f32>().map_err(engine_error)?;
        if values.len() != SPEAKER_EMBEDDING_DIM || values.iter().any(|value| !value.is_finite()) {
            return Err(AudioError::Engine("the speaker embedding is not as expected"));
        }
        Ok(normalized(values.to_vec()))
    }
}

/// `vector` scaled to unit length, or `None` if it is all zeros.
pub(crate) fn normalized(mut vector: Vec<f32>) -> Option<Vec<f32>> {
    let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm <= f32::EPSILON || !norm.is_finite() {
        return None;
    }
    for value in &mut vector {
        *value /= norm;
    }
    Some(vector)
}

pub(crate) fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Window starts for `samples`: one window for up to 10 s, else every
/// `step`, the last one ending at the chunk's end.
fn window_starts(samples: usize, step: usize) -> Vec<usize> {
    if samples <= WINDOW {
        return vec![0];
    }
    let last = samples - WINDOW;
    let mut starts = Vec::new();
    let mut start = 0;
    while start < last {
        starts.push(start);
        start += step;
    }
    starts.push(last);
    starts
}

/// Average-linkage agglomerative clustering of unit vectors. Clusters join
/// while their mean pairwise similarity is at least `threshold`. `owners`
/// are (window, local speaker): two items of different local speakers of
/// one window never share a cluster (the segmentation model heard them as
/// different people). Returns a cluster number per item.
pub(crate) fn agglomerate(
    vectors: &[Vec<f32>],
    owners: &[(usize, usize)],
    threshold: f32,
) -> Vec<usize> {
    let count = vectors.len();
    let similarity: Vec<Vec<f32>> = (0..count)
        .map(|i| (0..count).map(|j| cosine(&vectors[i], &vectors[j])).collect())
        .collect();
    let mut clusters: Vec<Vec<usize>> = (0..count).map(|index| vec![index]).collect();
    loop {
        let mut best: Option<(f32, usize, usize)> = None;
        for a in 0..clusters.len() {
            for b in a + 1..clusters.len() {
                let apart = clusters[a].iter().any(|i| {
                    clusters[b]
                        .iter()
                        .any(|j| owners[*i].0 == owners[*j].0 && owners[*i].1 != owners[*j].1)
                });
                if apart {
                    continue;
                }
                let total: f32 = clusters[a]
                    .iter()
                    .flat_map(|i| clusters[b].iter().map(move |j| (*i, *j)))
                    .map(|(i, j)| similarity[i][j])
                    .sum();
                #[allow(clippy::cast_precision_loss)] // At most a few dozen items.
                let mean = total / (clusters[a].len() * clusters[b].len()) as f32;
                if best.is_none_or(|(score, _, _)| mean > score) {
                    best = Some((mean, a, b));
                }
            }
        }
        match best {
            Some((score, a, b)) if score >= threshold => {
                let merged = clusters.swap_remove(b);
                clusters[a].extend(merged);
            }
            _ => break,
        }
    }
    let mut labels = vec![0; count];
    for (number, members) in clusters.iter().enumerate() {
        for member in members {
            labels[*member] = number;
        }
    }
    labels
}

/// Clusters with less than `min` frames of speech join the large cluster
/// whose mean voiceprint is most similar (when there is one); clusters are
/// then renumbered from 0. A short, odd voiceprint is more often a bad
/// piece than a new person.
pub(crate) fn absorb_small(
    vectors: &[Vec<f32>],
    labels: &[usize],
    sizes: &[usize],
    min: usize,
) -> Vec<usize> {
    let clusters = labels.iter().max().map_or(0, |max| max + 1);
    let mut speech = vec![0_usize; clusters];
    let mut sums = vec![vec![0.0_f32; vectors.first().map_or(0, Vec::len)]; clusters];
    for ((vector, &label), &size) in vectors.iter().zip(labels).zip(sizes) {
        speech[label] += size;
        for (sum, value) in sums[label].iter_mut().zip(vector) {
            *sum += value;
        }
    }
    let large: Vec<usize> = (0..clusters).filter(|cluster| speech[*cluster] >= min).collect();
    let mut target: Vec<usize> = (0..clusters).collect();
    if !large.is_empty() {
        for cluster in (0..clusters).filter(|cluster| speech[*cluster] < min) {
            target[cluster] = *large
                .iter()
                .max_by(|a, b| {
                    cosine(&sums[cluster], &sums[**a])
                        .total_cmp(&cosine(&sums[cluster], &sums[**b]))
                })
                .unwrap_or(&cluster);
        }
    }
    // Renumber densely.
    let mut numbers: HashMap<usize, usize> = HashMap::new();
    labels
        .iter()
        .map(|label| {
            let next = numbers.len();
            *numbers.entry(target[*label]).or_insert(next)
        })
        .collect()
}

/// Runs of `true`, as `(first, end)` bin ranges, with gaps under `gap` bins
/// joined and runs under `min` bins dropped.
fn runs(active: &[bool], gap: usize, min: usize) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut start = None;
    for (index, &on) in active.iter().chain(std::iter::once(&false)).enumerate() {
        match (on, start) {
            (true, None) => start = Some(index),
            (false, Some(first)) => {
                match out.last_mut() {
                    Some(last) if first - last.1 < gap => last.1 = index,
                    _ => out.push((first, index)),
                }
                start = None;
            }
            _ => {}
        }
    }
    out.retain(|(first, end)| end - first >= min);
    out
}

fn ms_to_bins(ms: u32) -> usize {
    (u64::from(ms) * SAMPLES_PER_MS).div_ceil(FRAME_STEP as u64) as usize
}

impl Diarizer for LocalDiarizer {
    fn diarize(&self, chunk: &AudioChunk16k, deadline: Instant) -> Result<Vec<Turn>, AudioError> {
        check(deadline)?;
        let samples = &chunk.samples[..];
        let length = samples.len();
        if length < MIN_CHUNK_SAMPLES {
            return Ok(Vec::new());
        }
        let models = self.slot.get(|| self.load())?;
        check(deadline)?;
        let step = (u64::from(self.config.window_step_ms) * SAMPLES_PER_MS) as usize;
        let starts = window_starts(length, step);
        let mut audio = vec![0.0_f32; starts.len() * WINDOW];
        for (window, &start) in starts.iter().enumerate() {
            let end = (start + WINDOW).min(length);
            audio[window * WINDOW..window * WINDOW + (end - start)]
                .copy_from_slice(&samples[start..end]);
        }
        let masks = models.segment(&audio, starts.len())?;
        check(deadline)?;

        // A voiceprint per (window, local speaker) from its solo frames.
        let mut pieces = self.voiceprints(&models, samples, &starts, &masks, deadline)?;
        if pieces.is_empty() {
            return Ok(Vec::new());
        }
        let owners: Vec<(usize, usize)> =
            pieces.iter().map(|piece| (piece.window, piece.speaker)).collect();
        let vectors: Vec<Vec<f32>> =
            pieces.iter_mut().map(|piece| std::mem::take(&mut piece.vector)).collect();
        let labels = agglomerate(&vectors, &owners, self.config.cluster_threshold);
        let sizes: Vec<usize> = pieces.iter().map(|piece| piece.end - piece.first).collect();
        let labels =
            absorb_small(&vectors, &labels, &sizes, ms_to_bins(self.config.min_cluster_ms));
        let clusters = labels.iter().max().map_or(0, |max| max + 1);
        let found = self.cluster_runs(length, &starts, &masks, &pieces, &labels, clusters);
        Ok(turns(chunk, found, &vectors, &labels, clusters))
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
}

/// A piece's first frame, end frame, and cluster.
type Span = (usize, usize, usize);

/// One stretch of one local speaker's solo speech in one window, and its
/// voiceprint.
struct Piece {
    window: usize,
    speaker: usize,
    /// First and one-past-last segmentation frame.
    first: usize,
    end: usize,
    vector: Vec<f32>,
}

impl LocalDiarizer {
    /// Voiceprints of each local speaker's solo speech, split at pauses of
    /// [`DiarizerConfig::split_gap_ms`] and into pieces of at most
    /// [`DiarizerConfig::max_piece_ms`]: the segmentation model can give two
    /// similar voices one local label within a window, and per-piece
    /// voiceprints let clustering tell them apart.
    fn voiceprints(
        &self,
        models: &Models,
        samples: &[f32],
        starts: &[usize],
        masks: &[Vec<u8>],
        deadline: Instant,
    ) -> Result<Vec<Piece>, AudioError> {
        let length = samples.len();
        let min_frames = ms_to_bins(self.config.min_embed_ms);
        let split_gap = ms_to_bins(self.config.split_gap_ms).max(1);
        let max_frames = ms_to_bins(self.config.max_piece_ms).max(min_frames);
        let mut pieces = Vec::new();
        for (window, mask) in masks.iter().enumerate() {
            for speaker in 0..LOCAL_SPEAKERS {
                let solo = 1_u8 << speaker;
                let frames: Vec<usize> = mask
                    .iter()
                    .enumerate()
                    .filter(|(frame, bits)| {
                        **bits == solo && starts[window] + frame * FRAME_STEP < length
                    })
                    .map(|(frame, _)| frame)
                    .collect();
                // Runs of solo frames, split at pauses and at the size limit.
                let mut runs: Vec<Vec<usize>> = Vec::new();
                for frame in frames {
                    match runs.last_mut() {
                        Some(run)
                            if frame - run[run.len() - 1] <= split_gap
                                && frame - run[0] < max_frames =>
                        {
                            run.push(frame);
                        }
                        _ => runs.push(vec![frame]),
                    }
                }
                for run in runs {
                    if run.len() < min_frames {
                        continue;
                    }
                    let mut speech = Vec::with_capacity(run.len() * FRAME_STEP);
                    for &frame in &run {
                        let from = starts[window] + frame * FRAME_STEP;
                        speech.extend_from_slice(&samples[from..(from + FRAME_STEP).min(length)]);
                    }
                    check(deadline)?;
                    if let Some(vector) = models.embed(&speech)? {
                        pieces.push(Piece {
                            window,
                            speaker,
                            first: run[0],
                            end: run[run.len() - 1] + 1,
                            vector,
                        });
                    }
                }
            }
        }
        Ok(pieces)
    }

    /// `(cluster, first bin, end bin)` runs: each frame where a local speaker
    /// talks votes for the cluster of that speaker's nearest piece in the
    /// window. Per bin, the number of people talking is the mean count over
    /// the windows covering it, rounded; that many clusters, most votes
    /// first, are active (pyannote's reconstruction).
    fn cluster_runs(
        &self,
        length: usize,
        starts: &[usize],
        masks: &[Vec<u8>],
        pieces: &[Piece],
        labels: &[usize],
        clusters: usize,
    ) -> Vec<(usize, usize, usize)> {
        // Pieces per (window, local speaker), in frame order.
        let mut owned: HashMap<(usize, usize), Vec<Span>> = HashMap::new();
        for (piece, &label) in pieces.iter().zip(labels) {
            owned.entry((piece.window, piece.speaker)).or_default().push((
                piece.first,
                piece.end,
                label,
            ));
        }
        let bins = length.div_ceil(FRAME_STEP);
        let mut coverage = vec![0_u16; bins];
        let mut talking = vec![0_u16; bins];
        let mut votes = vec![vec![0_u16; bins]; clusters];
        for (window, mask) in masks.iter().enumerate() {
            for (frame, &bits) in mask.iter().enumerate() {
                let centre = starts[window] + frame * FRAME_STEP + RECEPTIVE_FIELD / 2;
                if centre >= length {
                    continue;
                }
                let bin = centre / FRAME_STEP;
                coverage[bin] = coverage[bin].saturating_add(1);
                talking[bin] = talking[bin].saturating_add(bits.count_ones() as u16);
                for speaker in 0..LOCAL_SPEAKERS {
                    if bits & (1 << speaker) == 0 {
                        continue;
                    }
                    let nearest = owned.get(&(window, speaker)).and_then(|list| {
                        list.iter()
                            .min_by_key(|(first, end, _)| {
                                if frame < *first {
                                    first - frame
                                } else if frame >= *end {
                                    frame + 1 - end
                                } else {
                                    0
                                }
                            })
                            .map(|(_, _, label)| *label)
                    });
                    if let Some(cluster) = nearest {
                        votes[cluster][bin] = votes[cluster][bin].saturating_add(1);
                    }
                }
            }
        }
        let gap = ms_to_bins(self.config.merge_gap_ms);
        let min = ms_to_bins(self.config.min_turn_ms);
        let mut active = vec![vec![false; bins]; clusters];
        let mut ranked: Vec<usize> = (0..clusters).collect();
        for bin in 0..bins {
            if coverage[bin] == 0 {
                continue;
            }
            // Mean speaker count, rounded half up.
            let count = usize::from((2 * talking[bin] + coverage[bin]) / (2 * coverage[bin]));
            ranked.sort_by_key(|cluster| std::cmp::Reverse(votes[*cluster][bin]));
            for &cluster in ranked.iter().take(count) {
                if votes[cluster][bin] > 0 {
                    active[cluster][bin] = true;
                }
            }
        }
        let mut found: Vec<(usize, usize, usize)> = Vec::new();
        for (cluster, cluster_active) in active.iter().enumerate() {
            for (first, end) in runs(cluster_active, gap, min) {
                found.push((cluster, first, end));
            }
        }
        found
    }
}

/// Turns from cluster runs, each with its cluster's mean voiceprint; local
/// speakers numbered by first appearance.
fn turns(
    chunk: &AudioChunk16k,
    mut found: Vec<(usize, usize, usize)>,
    vectors: &[Vec<f32>],
    labels: &[usize],
    clusters: usize,
) -> Vec<Turn> {
    // Mean voiceprint per cluster.
    let mut centroids: Vec<Vec<f32>> = vec![vec![0.0; SPEAKER_EMBEDDING_DIM]; clusters];
    for (vector, &label) in vectors.iter().zip(labels) {
        for (sum, value) in centroids[label].iter_mut().zip(vector) {
            *sum += value;
        }
    }
    // Local speakers numbered by first appearance.
    found.sort_by_key(|(_, first, _)| *first);
    let mut numbers: HashMap<usize, u32> = HashMap::new();
    let mut turns = Vec::with_capacity(found.len());
    for (cluster, first, end) in found {
        let next = u32::try_from(numbers.len()).unwrap_or(u32::MAX);
        let local_speaker = *numbers.entry(cluster).or_insert(next);
        let Some(centroid) = normalized(centroids[cluster].clone()) else {
            continue;
        };
        let mut embedding = Box::new([0.0_f32; SPEAKER_EMBEDDING_DIM]);
        embedding.copy_from_slice(&centroid);
        let to_ms =
            |bin: usize| ((bin * FRAME_STEP) as u64 / SAMPLES_PER_MS).min(chunk.duration_ms());
        turns.push(Turn { start_ms: to_ms(first), end_ms: to_ms(end), local_speaker, embedding });
    }
    turns
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(values: &[f32]) -> Vec<f32> {
        normalized(values.to_vec()).expect("non-zero")
    }

    #[test]
    fn windows_cover_the_chunk_and_end_at_its_end() {
        assert_eq!(window_starts(16_000, 40_000), [0]);
        assert_eq!(window_starts(WINDOW, 40_000), [0]);
        assert_eq!(
            window_starts(480_000, 40_000),
            [0, 40_000, 80_000, 120_000, 160_000, 200_000, 240_000, 280_000, 320_000]
        );
        let starts = window_starts(200_000, 40_000);
        assert_eq!(starts, [0, 40_000]);
    }

    #[test]
    fn clustering_joins_alike_voices_but_never_two_of_one_window() {
        let a = unit(&[1.0, 0.1, 0.0]);
        let a2 = unit(&[0.9, 0.2, 0.0]);
        let b = unit(&[0.0, 1.0, 0.1]);
        let b2 = unit(&[0.1, 0.9, 0.0]);
        let labels =
            agglomerate(&[a.clone(), b.clone(), a2, b2], &[(0, 0), (0, 1), (1, 0), (1, 1)], 0.5);
        assert_eq!(labels[0], labels[2]);
        assert_eq!(labels[1], labels[3]);
        assert_ne!(labels[0], labels[1]);
        // Even identical voices stay apart as two local speakers of a window,
        let same = agglomerate(&[a.clone(), a.clone()], &[(0, 0), (0, 1)], 0.5);
        assert_ne!(same[0], same[1]);
        // but two pieces of one local speaker may join.
        let pieces = agglomerate(&[a.clone(), a], &[(0, 0), (0, 0)], 0.5);
        assert_eq!(pieces[0], pieces[1]);
        // Below the threshold nothing joins.
        let apart = agglomerate(&[unit(&[1.0, 0.0]), unit(&[0.0, 1.0])], &[(0, 0), (1, 0)], 0.5);
        assert_ne!(apart[0], apart[1]);
    }

    #[test]
    fn small_clusters_join_the_most_similar_large_one() {
        let a = unit(&[1.0, 0.0, 0.0]);
        let b = unit(&[0.0, 1.0, 0.0]);
        let near_b = unit(&[0.2, 1.0, 0.3]);
        let labels = absorb_small(&[a, b, near_b], &[0, 1, 2], &[100, 100, 10], 50);
        assert_eq!(labels, [0, 1, 1]);
        // With no large cluster, nothing moves.
        let alone = absorb_small(&[unit(&[1.0, 0.0])], &[0], &[1], 50);
        assert_eq!(alone, [0]);
    }

    #[test]
    fn runs_join_short_gaps_and_drop_short_runs() {
        let active = [true, true, false, true, true, false, false, false, true, false];
        assert_eq!(runs(&active, 2, 1), [(0, 5), (8, 9)]);
        assert_eq!(runs(&active, 2, 2), [(0, 5)]);
        assert_eq!(runs(&active, 1, 1), [(0, 2), (3, 5), (8, 9)]);
    }
}
