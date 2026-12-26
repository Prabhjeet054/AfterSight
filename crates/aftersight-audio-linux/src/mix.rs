//! The system-audio mixer, run in the real-time callback.
//!
//! Every linked app stream lands on the capture node's input ports (one per
//! channel, `FL` and `FR`); PipeWire's port mixer sums the links of each
//! port in this process's data thread. [`Mixer::mix`] then downmixes the
//! interleaved stereo buffer to mono into a buffer allocated once, at open,
//! and clamps it: summed apps can exceed full scale. Nothing here allocates,
//! locks, logs or makes a call that can block.

/// Most frames one callback carries (PipeWire's largest quantum is 8192;
/// more is cut, never reallocated).
pub const MAX_FRAMES: usize = 8_192;

/// A downmix buffer sized once.
#[derive(Debug)]
pub struct Mixer {
    out: Vec<f32>,
    channels: usize,
    scale: f32,
}

/// One mixed buffer.
#[derive(Debug, PartialEq)]
pub struct Mixed<'a> {
    /// Mono samples, clamped to [-1, 1].
    pub samples: &'a [f32],
    /// Every sample is zero.
    pub silent: bool,
    /// Frames dropped because the buffer exceeded [`MAX_FRAMES`].
    pub cut: usize,
}

impl Mixer {
    /// A mixer for `channels` interleaved input channels (1 to 64).
    #[must_use]
    pub fn new(channels: usize) -> Self {
        let channels = channels.clamp(1, 64);
        let scale = 1.0 / u16::try_from(channels).map_or(1.0, f32::from);
        Self { out: vec![0.0; MAX_FRAMES], channels, scale }
    }

    /// Input channels.
    #[must_use]
    pub const fn channels(&self) -> usize {
        self.channels
    }

    /// Mixes one interleaved buffer down to mono. A trailing partial frame
    /// is ignored. NaN becomes 0.
    pub fn mix(&mut self, interleaved: &[f32]) -> Mixed<'_> {
        let frames_in = interleaved.len() / self.channels;
        let frames = frames_in.min(self.out.len());
        let scale = self.scale;
        let mut silent = true;
        for (out, frame) in
            self.out.iter_mut().zip(interleaved.chunks_exact(self.channels)).take(frames)
        {
            let sum: f32 = frame.iter().sum::<f32>() * scale;
            let value = if sum.is_nan() { 0.0 } else { sum.clamp(-1.0, 1.0) };
            silent &= value == 0.0;
            *out = value;
        }
        Mixed { samples: &self.out[..frames], silent, cut: frames_in - frames }
    }
}

/// Decodes little-endian f32 samples (`F32LE`, what both streams ask for)
/// into `out`, as many as fit. Returns how many were written. A trailing
/// partial sample is ignored.
pub fn f32le_into(bytes: &[u8], out: &mut [f32]) -> usize {
    let mut written = 0;
    let (samples, _partial) = bytes.as_chunks::<4>();
    for (slot, raw) in out.iter_mut().zip(samples) {
        *slot = f32::from_le_bytes(*raw);
        written += 1;
    }
    written
}

/// Whether a buffer is all zeros (the microphone's counter).
#[must_use]
pub fn is_silent(samples: &[f32]) -> bool {
    samples.iter().all(|sample| *sample == 0.0)
}

#[cfg(test)]
mod tests {
    use super::{f32le_into, is_silent, Mixer, MAX_FRAMES};

    #[test]
    fn little_endian_samples_decode_into_a_fixed_buffer() {
        let bytes: Vec<u8> =
            [0.5_f32, -1.0, 0.25].iter().flat_map(|s| s.to_le_bytes()).chain([1, 2]).collect();
        let mut out = [0.0_f32; 2];
        assert_eq!(f32le_into(&bytes, &mut out), 2, "only what fits");
        assert_eq!(out, [0.5, -1.0]);
        let mut roomy = [9.0_f32; 8];
        assert_eq!(f32le_into(&bytes, &mut roomy), 3, "a partial sample is ignored");
        assert_eq!(&roomy[..4], &[0.5, -1.0, 0.25, 9.0]);
    }

    #[test]
    fn stereo_is_averaged_and_clamped() {
        let mut downmix = Mixer::new(2);
        let mixed = downmix.mix(&[0.5, 0.25, 1.0, 1.0, 2.0, 2.0, -3.0, 1.0, f32::NAN, 0.0]);
        assert_eq!(mixed.samples, &[0.375, 1.0, 1.0, -1.0, 0.0]);
        assert!(!mixed.silent);
        assert_eq!(mixed.cut, 0);
    }

    #[test]
    fn silence_is_reported_and_a_partial_frame_ignored() {
        let mut downmix = Mixer::new(2);
        let mixed = downmix.mix(&[0.0, 0.0, 0.0, 0.0, 0.7]);
        assert_eq!(mixed.samples.len(), 2);
        assert!(mixed.silent);
        assert!(is_silent(&[0.0, -0.0]));
        assert!(!is_silent(&[0.0, 1e-9]));
    }

    #[test]
    fn mono_passes_through() {
        let mut downmix = Mixer::new(0);
        assert_eq!(downmix.channels(), 1);
        assert_eq!(downmix.mix(&[0.1, -0.2]).samples, &[0.1, -0.2]);
    }

    #[test]
    fn an_oversized_buffer_is_cut_without_growing() {
        let mut downmix = Mixer::new(2);
        let before = downmix.out.as_ptr();
        let big = vec![0.5_f32; (MAX_FRAMES + 10) * 2];
        let mixed = downmix.mix(&big);
        assert_eq!(mixed.samples.len(), MAX_FRAMES);
        assert_eq!(mixed.cut, 10);
        assert_eq!(downmix.out.as_ptr(), before, "the buffer is never reallocated");
        assert_eq!(downmix.out.capacity(), MAX_FRAMES);
    }
}
