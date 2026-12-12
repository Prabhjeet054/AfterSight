//! Native interleaved audio to 16 kHz mono f32.
//!
//! Channels are averaged to mono, then rubato's sinc resampler converts the
//! rate. Every buffer is allocated once, in [`Resampler16k::new`]; processing
//! reuses them. Runs on the capture thread, not in the OS callback.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

use crate::error::AudioError;
use crate::types::SAMPLE_RATE;

/// Input frames rubato takes per call.
const CHUNK_FRAMES: usize = 1024;

/// Converts one device's audio to 16 kHz mono.
pub struct Resampler16k {
    channels: usize,
    mono: Vec<f32>,
    pending: Vec<f32>,
    scratch: Vec<f32>,
    inner: Option<Async<f32>>,
}

impl Resampler16k {
    /// A converter for `channels`-channel audio at `sample_rate`. At 16 kHz it
    /// only downmixes. `max_input_samples` is the most interleaved samples one
    /// [`Resampler16k::process`] call will see (the ring size).
    ///
    /// # Errors
    ///
    /// [`AudioError::Format`] for a zero rate or channel count.
    pub fn new(
        sample_rate: u32,
        channels: u16,
        max_input_samples: usize,
    ) -> Result<Self, AudioError> {
        if sample_rate == 0 || channels == 0 {
            return Err(AudioError::Format("the device reported no sample rate or channels"));
        }
        let channels = usize::from(channels);
        let max_frames = max_input_samples / channels + CHUNK_FRAMES;
        let inner = if sample_rate == SAMPLE_RATE {
            None
        } else {
            let parameters = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: None,
                oversampling_factor: 128,
                interpolation: SincInterpolationType::Cubic,
                window: WindowFunction::Blackman2,
            };
            let ratio = f64::from(SAMPLE_RATE) / f64::from(sample_rate);
            Some(
                Async::<f32>::new_sinc(ratio, 1.0, &parameters, CHUNK_FRAMES, 1, FixedAsync::Input)
                    .map_err(|_| AudioError::Format("the resampler could not be built"))?,
            )
        };
        let scratch_len = inner.as_ref().map_or(0, Resampler::output_frames_max);
        Ok(Self {
            channels,
            mono: Vec::with_capacity(max_frames),
            pending: Vec::with_capacity(max_frames + CHUNK_FRAMES),
            scratch: vec![0.0; scratch_len],
            inner,
        })
    }

    /// Converts `interleaved` and appends 16 kHz mono samples to `out`.
    /// Leftover input shorter than one resampler chunk waits for the next call.
    ///
    /// # Errors
    ///
    /// [`AudioError::Format`] when rubato refuses a buffer.
    pub fn process(&mut self, interleaved: &[f32], out: &mut Vec<f32>) -> Result<(), AudioError> {
        self.mono.clear();
        if self.channels == 1 {
            self.mono.extend_from_slice(interleaved);
        } else {
            #[allow(clippy::cast_precision_loss)] // channel counts are tiny.
            let scale = 1.0 / self.channels as f32;
            self.mono.extend(
                interleaved
                    .chunks_exact(self.channels)
                    .map(|frame| frame.iter().sum::<f32>() * scale),
            );
        }
        let Some(inner) = self.inner.as_mut() else {
            out.extend_from_slice(&self.mono);
            return Ok(());
        };
        self.pending.extend_from_slice(&self.mono);
        let mut used = 0;
        loop {
            let need = inner.input_frames_next();
            if self.pending.len() - used < need {
                break;
            }
            let input = InterleavedSlice::new(&self.pending[used..used + need], 1, need)
                .map_err(|_| AudioError::Format("resampler input size"))?;
            let frames = self.scratch.len();
            let mut output = InterleavedSlice::new_mut(&mut self.scratch, 1, frames)
                .map_err(|_| AudioError::Format("resampler output size"))?;
            let (consumed, produced) = inner
                .process_into_buffer(&input, &mut output, None)
                .map_err(|_| AudioError::Format("the resampler failed"))?;
            out.extend_from_slice(&self.scratch[..produced]);
            used += consumed;
        }
        self.pending.drain(..used);
        Ok(())
    }

    /// Drops buffered input, after a gap (overrun, pause, restart).
    pub fn reset(&mut self) {
        self.pending.clear();
        if let Some(inner) = self.inner.as_mut() {
            inner.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_lossless,
        clippy::cast_sign_loss
    )] // Test arithmetic on small, known values.

    use super::*;

    fn sine(rate: u32, hz: f32, seconds: f32, channels: usize) -> Vec<f32> {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let frames = (rate as f32 * seconds) as usize;
        let mut out = Vec::with_capacity(frames * channels);
        for frame in 0..frames {
            #[allow(clippy::cast_precision_loss)]
            let value = (std::f32::consts::TAU * hz * frame as f32 / rate as f32).sin() * 0.5;
            for _ in 0..channels {
                out.push(value);
            }
        }
        out
    }

    #[test]
    fn sixteen_k_mono_passes_through() {
        let mut resampler = Resampler16k::new(16_000, 1, 16_000).unwrap();
        let input = sine(16_000, 440.0, 0.5, 1);
        let mut out = Vec::new();
        resampler.process(&input, &mut out).unwrap();
        assert_eq!(out, input);
    }

    #[test]
    fn stereo_48k_becomes_16k_mono_with_the_same_length_in_time() {
        let mut resampler = Resampler16k::new(48_000, 2, 96_000).unwrap();
        let input = sine(48_000, 440.0, 2.0, 2);
        let mut out = Vec::new();
        for block in input.chunks(960) {
            resampler.process(block, &mut out).unwrap();
        }
        // 2 s at 16 kHz, less what is still inside the resampler.
        assert!((30_000..=32_000).contains(&out.len()), "{}", out.len());
        let peak = out[4_000..].iter().fold(0.0_f32, |max, v| max.max(v.abs()));
        assert!((0.45..0.55).contains(&peak), "peak {peak}");
    }

    #[test]
    fn opposite_channels_cancel_in_the_downmix() {
        let mut resampler = Resampler16k::new(16_000, 2, 1_000).unwrap();
        let mut out = Vec::new();
        resampler.process(&[0.5, -0.5, 0.25, -0.25], &mut out).unwrap();
        assert_eq!(out, [0.0, 0.0]);
    }
}
