//! Tone analysis for the backends' live tests: a radix-2 FFT over
//! Hann-windowed frames, averaged (Welch), then the peak and band levels. No
//! dependencies, so `tests/tone_analysis.rs` checks it on every platform: a
//! broken analyser must not pass or fail a live run.

// Frequencies, rates and durations here are small and positive.
#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]

/// FFT size: 2^15 samples, under 1.5 Hz per bin at 48 kHz.
pub const FFT_SIZE: usize = 1 << 15;

/// An averaged power spectrum (linear power per bin).
pub struct Spectrum {
    pub power: Vec<f64>,
    pub sample_rate: u32,
    pub frames: usize,
}

/// In-place iterative radix-2 FFT. `re.len()` must be a power of two.
fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let angle = -std::f64::consts::TAU / len as f64;
        let (w_im, w_re) = angle.sin_cos();
        for start in (0..n).step_by(len) {
            let (mut c_re, mut c_im) = (1.0, 0.0);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let t_re = re[b] * c_re - im[b] * c_im;
                let t_im = re[b] * c_im + im[b] * c_re;
                re[b] = re[a] - t_re;
                im[b] = im[a] - t_im;
                re[a] += t_re;
                im[a] += t_im;
                let next = c_re * w_re - c_im * w_im;
                c_im = c_re * w_im + c_im * w_re;
                c_re = next;
            }
        }
        len <<= 1;
    }
}

/// The first channel of interleaved `samples`.
#[must_use]
pub fn first_channel(samples: &[f32], channels: u16) -> Vec<f32> {
    samples.iter().step_by(usize::from(channels.max(1))).copied().collect()
}

/// Welch average over half-overlapping frames of `FFT_SIZE`.
#[must_use]
pub fn spectrum(mono: &[f32], sample_rate: u32) -> Spectrum {
    let window: Vec<f64> = (0..FFT_SIZE)
        .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / FFT_SIZE as f64).cos())
        .collect();
    let mut power = vec![0.0; FFT_SIZE / 2];
    let mut frames = 0;
    let mut start = 0;
    while start + FFT_SIZE <= mono.len() {
        let mut re: Vec<f64> = mono[start..start + FFT_SIZE]
            .iter()
            .zip(&window)
            .map(|(s, w)| f64::from(*s) * w)
            .collect();
        let mut im = vec![0.0; FFT_SIZE];
        fft(&mut re, &mut im);
        for (bin, slot) in power.iter_mut().enumerate() {
            *slot += re[bin] * re[bin] + im[bin] * im[bin];
        }
        frames += 1;
        start += FFT_SIZE / 2;
    }
    if frames > 0 {
        for slot in &mut power {
            *slot /= frames as f64;
        }
    }
    Spectrum { power, sample_rate, frames }
}

impl Spectrum {
    fn bin_hz(&self) -> f64 {
        f64::from(self.sample_rate) / FFT_SIZE as f64
    }

    fn bin(&self, hz: f64) -> usize {
        ((hz / self.bin_hz()).round() as usize).min(self.power.len().saturating_sub(1))
    }

    /// The strongest frequency between `low` and `high` Hz.
    #[must_use]
    pub fn peak_hz(&self, low: f64, high: f64) -> f64 {
        let (from, to) = (self.bin(low), self.bin(high));
        let best =
            (from..=to).max_by(|a, b| self.power[*a].total_cmp(&self.power[*b])).unwrap_or(from);
        best as f64 * self.bin_hz()
    }

    /// Power within ±`width` Hz of `hz`, in dB (relative units).
    #[must_use]
    pub fn band_db(&self, hz: f64, width: f64) -> f64 {
        let (from, to) = (self.bin(hz - width), self.bin(hz + width));
        let total: f64 = self.power[from..=to].iter().sum();
        10.0 * (total + 1e-30).log10()
    }

    /// The median bin power between `low` and `high` Hz, in dB, per band of
    /// the same width as [`Spectrum::band_db`] uses: the noise floor.
    #[must_use]
    pub fn floor_db(&self, low: f64, high: f64, width: f64) -> f64 {
        let (from, to) = (self.bin(low), self.bin(high));
        let mut bins: Vec<f64> = self.power[from..=to].to_vec();
        bins.sort_by(f64::total_cmp);
        let median = bins.get(bins.len() / 2).copied().unwrap_or(0.0);
        let per_band = (2.0 * width / self.bin_hz()).max(1.0) + 1.0;
        10.0 * (median * per_band + 1e-30).log10()
    }
}

/// `seconds` of a sine at `hz` and amplitude `amp`, mono.
#[must_use]
pub fn sine(hz: f64, amp: f32, sample_rate: u32, seconds: f64) -> Vec<f32> {
    let count = (f64::from(sample_rate) * seconds) as usize;
    (0..count)
        .map(|i| {
            amp * (std::f64::consts::TAU * hz * i as f64 / f64::from(sample_rate)).sin() as f32
        })
        .collect()
}
