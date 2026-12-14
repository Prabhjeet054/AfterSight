//! Kaldi log-mel filterbank features, for the CAM++ speaker embedding model.
//!
//! Matches Kaldi's `compute-fbank-feats` (and kaldi-native-fbank, which
//! sherpa-onnx uses for this model) with its defaults: 25 ms frames every
//! 10 ms with `snip_edges`, the frame's mean removed, pre-emphasis 0.97, the
//! Povey window, a 512-point power spectrum, 80 triangular filters on Kaldi's
//! mel scale from 20 Hz to 8 kHz, and the natural log with a float-epsilon
//! floor. No dither. Samples are in [-1, 1] (the model's
//! `normalize_samples = 1`). The model then expects each bin's mean over the
//! utterance removed (`global-mean`), which [`Fbank::features`] does.

// DSP on small, fixed sizes: the usize/f64/f32 conversions cannot lose
// anything that matters here.
#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]

use crate::mel::Fft;

/// Filterbank bins.
pub(crate) const FBANK_BINS: usize = 80;
const FRAME_LENGTH: usize = 400;
const FRAME_SHIFT: usize = 160;
const N_FFT: usize = 512;
const PREEMPHASIS: f32 = 0.97;
const LOW_HZ: f64 = 20.0;
const RATE: f64 = 16_000.0;

pub(crate) struct Fbank {
    window: Vec<f32>,
    /// `FBANK_BINS` rows of `N_FFT / 2` weights.
    filters: Vec<f32>,
    fft: Fft,
}

impl Fbank {
    pub(crate) fn new() -> Self {
        let step = 2.0 * std::f64::consts::PI / (FRAME_LENGTH - 1) as f64;
        let window = (0..FRAME_LENGTH)
            .map(|index| (0.5 - 0.5 * (step * index as f64).cos()).powf(0.85) as f32)
            .collect();
        Self { window, filters: kaldi_filters(), fft: Fft::new(N_FFT) }
    }

    /// Frames for `samples` samples (`snip_edges`: only whole frames).
    pub(crate) const fn frames(samples: usize) -> usize {
        if samples < FRAME_LENGTH {
            0
        } else {
            1 + (samples - FRAME_LENGTH) / FRAME_SHIFT
        }
    }

    /// `[frames][FBANK_BINS]`, row-major, each bin's mean over the frames
    /// removed. Returns the frame count too.
    pub(crate) fn features(&self, samples: &[f32]) -> (Vec<f32>, usize) {
        let (mut out, frames) = self.log_energies(samples);
        if frames > 0 {
            for bin in 0..FBANK_BINS {
                let mean = (0..frames).map(|frame| out[frame * FBANK_BINS + bin]).sum::<f32>()
                    / frames as f32;
                for frame in 0..frames {
                    out[frame * FBANK_BINS + bin] -= mean;
                }
            }
        }
        (out, frames)
    }

    /// Log filterbank energies, before mean removal.
    fn log_energies(&self, samples: &[f32]) -> (Vec<f32>, usize) {
        let frames = Self::frames(samples.len());
        let mut out = vec![0.0_f32; frames * FBANK_BINS];
        let mut real = vec![0.0_f32; N_FFT];
        let mut imag = vec![0.0_f32; N_FFT];
        let mut power = vec![0.0_f32; N_FFT / 2];
        for frame in 0..frames {
            let start = frame * FRAME_SHIFT;
            let source = &samples[start..start + FRAME_LENGTH];
            let mean = source.iter().sum::<f32>() / FRAME_LENGTH as f32;
            real.fill(0.0);
            imag.fill(0.0);
            for (target, &value) in real.iter_mut().zip(source) {
                *target = value - mean;
            }
            for index in (1..FRAME_LENGTH).rev() {
                real[index] -= PREEMPHASIS * real[index - 1];
            }
            real[0] -= PREEMPHASIS * real[0];
            for (value, weight) in real.iter_mut().zip(&self.window) {
                *value *= weight;
            }
            self.fft.run(&mut real, &mut imag);
            for (bin, slot) in power.iter_mut().enumerate() {
                *slot = real[bin] * real[bin] + imag[bin] * imag[bin];
            }
            let row = &mut out[frame * FBANK_BINS..(frame + 1) * FBANK_BINS];
            for (mel, value) in row.iter_mut().enumerate() {
                let weights = &self.filters[mel * (N_FFT / 2)..(mel + 1) * (N_FFT / 2)];
                let energy: f32 = weights.iter().zip(&power).map(|(w, p)| w * p).sum();
                *value = energy.max(f32::EPSILON).ln();
            }
        }
        (out, frames)
    }
}

fn kaldi_mel(hz: f64) -> f64 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

/// Kaldi's `MelBanks`: triangles evenly spaced on its mel scale, weights by
/// each FFT bin's mel value. The Nyquist bin is not used.
fn kaldi_filters() -> Vec<f32> {
    let bins = N_FFT / 2;
    let low = kaldi_mel(LOW_HZ);
    let high = kaldi_mel(RATE / 2.0);
    let delta = (high - low) / (FBANK_BINS + 1) as f64;
    let mut filters = vec![0.0_f32; FBANK_BINS * bins];
    for mel in 0..FBANK_BINS {
        let left = low + mel as f64 * delta;
        let center = left + delta;
        let right = center + delta;
        for bin in 0..bins {
            let at = kaldi_mel(bin as f64 * RATE / N_FFT as f64);
            if at > left && at < right {
                let weight = if at <= center {
                    (at - left) / (center - left)
                } else {
                    (right - at) / (right - center)
                };
                filters[mel * bins + bin] = weight as f32;
            }
        }
    }
    filters
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_count_follows_snip_edges() {
        assert_eq!(Fbank::frames(399), 0);
        assert_eq!(Fbank::frames(400), 1);
        assert_eq!(Fbank::frames(16_000), 98);
    }

    #[test]
    fn a_tone_peaks_in_the_filter_that_holds_it_and_means_are_removed() {
        let fbank = Fbank::new();
        let tone: Vec<f32> = (0..16_000)
            .map(|index| {
                (2.0 * std::f32::consts::PI * 1_000.0 * index as f32 / 16_000.0).sin() * 0.5
            })
            .collect();
        let (raw, frames) = fbank.log_energies(&tone);
        assert_eq!(frames, 98);
        // The filter whose centre is nearest 1 kHz on Kaldi's mel scale.
        let low = kaldi_mel(LOW_HZ);
        let delta = (kaldi_mel(8_000.0) - low) / (FBANK_BINS + 1) as f64;
        let expected = ((kaldi_mel(1_000.0) - low) / delta - 1.0).round() as usize;
        let row = &raw[50 * FBANK_BINS..51 * FBANK_BINS];
        let peak = (0..FBANK_BINS).max_by(|a, b| row[*a].total_cmp(&row[*b])).unwrap();
        assert_eq!(peak, expected, "{row:?}");

        let (normalized, _) = fbank.features(&tone);
        for bin in 0..FBANK_BINS {
            let mean = (0..frames).map(|frame| normalized[frame * FBANK_BINS + bin]).sum::<f32>()
                / frames as f32;
            assert!(mean.abs() < 1e-3, "bin {bin} mean {mean}");
        }
    }
}
