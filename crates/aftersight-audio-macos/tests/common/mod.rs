//! Shared by the live audio tests: tones, a Goertzel detector, and (macOS)
//! an in-process tone player and a tap capture loop. Each test binary uses
//! a different subset.
#![allow(dead_code)] // Each test binary uses part of this module.

#[cfg(target_os = "macos")]
pub mod live;
#[cfg(target_os = "macos")]
pub mod player;

use std::path::Path;

/// `seconds` of a sine at `hz`, mono.
pub fn tone(rate: u32, hz: f32, seconds: f32, amplitude: f32) -> Vec<f32> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
    let frames = (rate as f32 * seconds) as usize;
    #[allow(clippy::cast_precision_loss)]
    (0..frames)
        .map(|i| amplitude * (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin())
        .collect()
}

/// Writes a 48 kHz mono 16-bit WAV of a tone.
pub fn write_tone(path: &Path, hz: f32, seconds: f32, amplitude: f32) {
    let wav = aftersight_audio::wav::Wav {
        sample_rate: 48_000,
        channels: 1,
        samples: tone(48_000, hz, seconds, amplitude),
    };
    std::fs::write(path, wav.to_pcm16()).unwrap();
}

/// Goertzel power at `hz` over `window` (16 kHz samples).
pub fn power(window: &[f32], hz: f32) -> f32 {
    let coefficient = 2.0 * (2.0 * std::f32::consts::PI * hz / 16_000.0).cos();
    let (mut previous, mut before) = (0.0_f32, 0.0_f32);
    for &sample in window {
        let current = sample + coefficient * previous - before;
        before = previous;
        previous = current;
    }
    before.mul_add(before, previous * previous - coefficient * previous * before)
}

fn grid(window: &[f32]) -> Vec<(f32, f32)> {
    (20..=400)
        .map(|step| {
            #[allow(clippy::cast_precision_loss)]
            let hz = step as f32 * 10.0;
            (hz, power(window, hz))
        })
        .collect()
}

fn median(bins: &mut [(f32, f32)]) -> f32 {
    bins.sort_by(|a, b| a.1.total_cmp(&b.1));
    bins[bins.len() / 2].1.max(f32::MIN_POSITIVE)
}

/// For each 1 s window: the strongest frequency on a 10 Hz grid from 200 Hz
/// to 4 kHz, and how many times stronger it is than the median bin.
pub fn peaks(mono16: &[f32]) -> Vec<(f32, f32)> {
    mono16
        .as_chunks::<16_000>()
        .0
        .iter()
        .map(|window| {
            let mut bins = grid(window);
            let (peak_hz, peak) =
                bins.iter().copied().fold((0.0, 0.0), |a, b| if b.1 > a.1 { b } else { a });
            (peak_hz, peak / median(&mut bins))
        })
        .collect()
}

/// For each 1 s window: power at `hz` over the median bin. A tone that is
/// present scores in the thousands; an absent one stays near 1.
pub fn strength(mono16: &[f32], hz: f32) -> Vec<f32> {
    mono16
        .as_chunks::<16_000>()
        .0
        .iter()
        .map(|window| {
            let mut bins = grid(window);
            power(window, hz) / median(&mut bins)
        })
        .collect()
}

/// Present: at least 80% of windows at 10x the median or more.
pub fn present(strengths: &[f32]) -> bool {
    !strengths.is_empty()
        && strengths.iter().filter(|s| **s >= 10.0).count() * 10 >= strengths.len() * 8
}

/// Absent: at most 10% of windows reach 10x the median. A frequency with no
/// tone is a noise bin, which often scores 3-4x and reaches 10x in about one
/// window in a thousand; a tone 30 dB under the rest still scores in the
/// thousands in every window.
pub fn absent(strengths: &[f32]) -> bool {
    !strengths.is_empty()
        && strengths.iter().filter(|s| **s >= 10.0).count() * 10 <= strengths.len()
}
