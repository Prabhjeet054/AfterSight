//! `NeMo`'s log-mel front end, for Parakeet.
//!
//! Matches `NeMo`'s `AudioToMelSpectrogramPreprocessor` as Parakeet TDT was
//! trained with it: pre-emphasis 0.97; a centred STFT (zero padding, 512-point
//! FFT, 400-sample symmetric Hann window, 160-sample hop); power spectrum;
//! Slaney-scale mel filters (librosa `norm="slaney"`, 0 to 8 kHz); natural log
//! with a 2^-24 guard; then each mel bin normalized to zero mean and unit
//! standard deviation over the chunk (`per_feature`). No dither.

// DSP on small, fixed sizes (512-point FFT, a 30 s chunk at most): the
// usize/f64/f32 conversions cannot lose anything that matters here.
#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]

/// FFT size.
pub(crate) const N_FFT: usize = 512;
/// Window length in samples (25 ms).
const WIN_LENGTH: usize = 400;
/// Hop in samples (10 ms).
pub(crate) const HOP: usize = 160;
const PREEMPHASIS: f32 = 0.97;
const LOG_GUARD: f32 = 1.0 / 16_777_216.0; // 2^-24
const NORM_EPSILON: f32 = 1e-5;
const BINS: usize = N_FFT / 2 + 1;

/// Computes log-mel features. Holds the window, filters and FFT tables.
pub(crate) struct MelFrontEnd {
    mels: usize,
    window: Vec<f32>,
    /// `mels` rows of `BINS` weights.
    filters: Vec<f32>,
    fft: Fft,
}

impl MelFrontEnd {
    /// A front end with `mels` filters (Parakeet: 128) at 16 kHz.
    pub(crate) fn new(mels: usize) -> Self {
        Self {
            mels,
            window: window(),
            filters: slaney_filters(mels, 16_000.0, 0.0, 8_000.0),
            fft: Fft::new(N_FFT),
        }
    }

    /// Frames for `samples` (centred: one per hop, plus one).
    pub(crate) fn frames(samples: usize) -> usize {
        samples / HOP + 1
    }

    /// Features, laid out `[mels][frames]` (row-major), and the frame count.
    pub(crate) fn features(&self, samples: &[f32]) -> (Vec<f32>, usize) {
        let frames = Self::frames(samples.len());
        // Pre-emphasis, then centre padding of N_FFT / 2 zeros each side.
        let pad = N_FFT / 2;
        let mut padded = vec![0.0f32; samples.len() + 2 * pad];
        for (index, sample) in samples.iter().enumerate() {
            let previous = if index == 0 { 0.0 } else { samples[index - 1] };
            padded[pad + index] =
                if index == 0 { *sample } else { sample - PREEMPHASIS * previous };
        }
        let mut out = vec![0.0f32; self.mels * frames];
        let mut real = vec![0.0f32; N_FFT];
        let mut imag = vec![0.0f32; N_FFT];
        let mut power = vec![0.0f32; BINS];
        for frame in 0..frames {
            let start = frame * HOP;
            for index in 0..N_FFT {
                real[index] =
                    padded.get(start + index).copied().unwrap_or(0.0) * self.window[index];
                imag[index] = 0.0;
            }
            self.fft.run(&mut real, &mut imag);
            for bin in 0..BINS {
                power[bin] = real[bin] * real[bin] + imag[bin] * imag[bin];
            }
            for mel in 0..self.mels {
                let row = &self.filters[mel * BINS..(mel + 1) * BINS];
                let energy: f32 =
                    row.iter().zip(&power).map(|(weight, value)| weight * value).sum();
                out[mel * frames + frame] = (energy + LOG_GUARD).ln();
            }
        }
        normalize(&mut out, self.mels, frames);
        (out, frames)
    }
}

/// Per mel bin: subtract the mean, divide by the standard deviation (N - 1)
/// plus a small constant, as `NeMo`'s `normalize_batch(per_feature)`.
fn normalize(features: &mut [f32], mels: usize, frames: usize) {
    if frames < 2 {
        return;
    }
    for mel in 0..mels {
        let row = &mut features[mel * frames..(mel + 1) * frames];
        let mean = row.iter().map(|value| f64::from(*value)).sum::<f64>() / frames as f64;
        let variance = row.iter().map(|value| (f64::from(*value) - mean).powi(2)).sum::<f64>()
            / (frames - 1) as f64;
        let std = variance.sqrt() as f32 + NORM_EPSILON;
        let mean = mean as f32;
        for value in row {
            *value = (*value - mean) / std;
        }
    }
}

/// A symmetric 400-point Hann window, zero-padded to `N_FFT` and centred, as
/// `torch.stft` does with `win_length < n_fft`.
fn window() -> Vec<f32> {
    let mut window = vec![0.0f32; N_FFT];
    let offset = (N_FFT - WIN_LENGTH) / 2;
    let denominator = (WIN_LENGTH - 1) as f64;
    for index in 0..WIN_LENGTH {
        let value = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * index as f64 / denominator).cos();
        window[offset + index] = value as f32;
    }
    window
}

fn hz_to_mel(hz: f64) -> f64 {
    const MIN_LOG_HZ: f64 = 1_000.0;
    const MIN_LOG_MEL: f64 = 15.0;
    let step = 6.4f64.ln() / 27.0;
    if hz >= MIN_LOG_HZ {
        MIN_LOG_MEL + (hz / MIN_LOG_HZ).ln() / step
    } else {
        3.0 * hz / 200.0
    }
}

fn mel_to_hz(mel: f64) -> f64 {
    const MIN_LOG_HZ: f64 = 1_000.0;
    const MIN_LOG_MEL: f64 = 15.0;
    let step = 6.4f64.ln() / 27.0;
    if mel >= MIN_LOG_MEL {
        MIN_LOG_HZ * (step * (mel - MIN_LOG_MEL)).exp()
    } else {
        200.0 * mel / 3.0
    }
}

/// librosa's `filters.mel(norm="slaney", htk=False)`: `mels` rows of `BINS`.
fn slaney_filters(mels: usize, rate: f64, low: f64, high: f64) -> Vec<f32> {
    let fft_freqs: Vec<f64> = (0..BINS).map(|bin| bin as f64 * rate / N_FFT as f64).collect();
    let (low_mel, high_mel) = (hz_to_mel(low), hz_to_mel(high));
    let points: Vec<f64> = (0..mels + 2)
        .map(|index| mel_to_hz(low_mel + (high_mel - low_mel) * index as f64 / (mels + 1) as f64))
        .collect();
    let mut filters = vec![0.0f32; mels * BINS];
    for mel in 0..mels {
        let (left, centre, right) = (points[mel], points[mel + 1], points[mel + 2]);
        let norm = 2.0 / (right - left);
        for (bin, freq) in fft_freqs.iter().enumerate() {
            let lower = (freq - left) / (centre - left);
            let upper = (right - freq) / (right - centre);
            let weight = lower.min(upper).max(0.0);
            filters[mel * BINS + bin] = (weight * norm) as f32;
        }
    }
    filters
}

/// An in-place iterative radix-2 complex FFT of a fixed power-of-two size.
pub(crate) struct Fft {
    size: usize,
    cos: Vec<f32>,
    sin: Vec<f32>,
    reversed: Vec<usize>,
}

impl Fft {
    pub(crate) fn new(size: usize) -> Self {
        debug_assert!(size.is_power_of_two());
        let bits = size.trailing_zeros();
        let reversed =
            (0..size).map(|index| index.reverse_bits() >> (usize::BITS - bits)).collect();
        let (cos, sin) = (0..size / 2)
            .map(|index| {
                let angle = -2.0 * std::f64::consts::PI * index as f64 / size as f64;
                (angle.cos() as f32, angle.sin() as f32)
            })
            .unzip();
        Self { size, cos, sin, reversed }
    }

    pub(crate) fn run(&self, real: &mut [f32], imag: &mut [f32]) {
        for (index, &target) in self.reversed.iter().enumerate() {
            if target > index {
                real.swap(index, target);
                imag.swap(index, target);
            }
        }
        let mut length = 2;
        while length <= self.size {
            let half = length / 2;
            let stride = self.size / length;
            for start in (0..self.size).step_by(length) {
                for offset in 0..half {
                    let (cos, sin) = (self.cos[offset * stride], self.sin[offset * stride]);
                    let (a, b) = (start + offset, start + offset + half);
                    let tr = real[b] * cos - imag[b] * sin;
                    let ti = real[b] * sin + imag[b] * cos;
                    real[b] = real[a] - tr;
                    imag[b] = imag[a] - ti;
                    real[a] += tr;
                    imag[a] += ti;
                }
            }
            length *= 2;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)] // Small test values.

    use super::*;

    #[test]
    fn the_fft_matches_a_direct_dft() {
        let fft = Fft::new(16);
        let input: Vec<f32> = (0..16).map(|index| ((index * 7 % 5) as f32 - 2.0) * 0.3).collect();
        let (mut real, mut imag) = (input.clone(), vec![0.0; 16]);
        fft.run(&mut real, &mut imag);
        for bin in 0..16 {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (index, value) in input.iter().enumerate() {
                let angle = -2.0 * std::f64::consts::PI * (bin * index) as f64 / 16.0;
                re += f64::from(*value) * angle.cos();
                im += f64::from(*value) * angle.sin();
            }
            assert!(
                (f64::from(real[bin]) - re).abs() < 1e-4
                    && (f64::from(imag[bin]) - im).abs() < 1e-4
            );
        }
    }

    #[test]
    fn slaney_filters_match_librosa_reference_points() {
        // librosa.filters.mel(sr=16000, n_fft=512, n_mels=128, fmax=8000), norm="slaney".
        assert!((hz_to_mel(1_000.0) - 15.0).abs() < 1e-9);
        assert!((mel_to_hz(hz_to_mel(4_321.0)) - 4_321.0).abs() < 1e-6);
        let filters = slaney_filters(128, 16_000.0, 0.0, 8_000.0);
        // Every filter has some weight, and none reaches past Nyquist.
        for mel in 0..128 {
            let row = &filters[mel * BINS..(mel + 1) * BINS];
            assert!(row.iter().any(|weight| *weight > 0.0), "filter {mel} is empty");
        }
        // Slaney normalization: each triangle has area ~1 in Hz (weights x bin width).
        let bin_hz = 16_000.0 / N_FFT as f32;
        let area: f32 = filters[100 * BINS..101 * BINS].iter().sum::<f32>() * bin_hz;
        assert!((area - 1.0).abs() < 0.1, "area {area}");
    }

    #[test]
    fn features_are_normalized_per_bin_and_sized_like_nemo() {
        let front = MelFrontEnd::new(128);
        let samples: Vec<f32> = (0..16_000)
            .map(|index| {
                (index as f32 * 0.07).sin() * 0.2 + ((index * 31 % 17) as f32 - 8.0) * 0.001
            })
            .collect();
        let (features, frames) = front.features(&samples);
        assert_eq!(frames, 101, "one frame per 10 ms hop, plus one (centred)");
        assert_eq!(features.len(), 128 * frames);
        for mel in [0, 64, 127] {
            let row = &features[mel * frames..(mel + 1) * frames];
            let mean: f32 = row.iter().sum::<f32>() / frames as f32;
            assert!(mean.abs() < 1e-3, "mean {mean}");
            assert!(row.iter().all(|value| value.is_finite()));
        }
        // Silence stays finite (the log guard).
        let (silent, _) = front.features(&vec![0.0; 3_200]);
        assert!(silent.iter().all(|value| value.is_finite()));
    }
}
