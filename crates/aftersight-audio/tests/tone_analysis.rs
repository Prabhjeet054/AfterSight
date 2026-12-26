//! Checks the backends' live-test tone analysis
//! (`aftersight_audio::conformance::tone`) on synthetic signals, on every
//! platform: a broken analyser must not pass or fail a live run.

use aftersight_audio::conformance::tone::{self, first_channel, sine, spectrum};

fn lcg_noise(count: usize, amp: f32) -> Vec<f32> {
    let mut state: u32 = 0x1234_5678;
    (0..count)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            #[allow(clippy::cast_precision_loss)]
            let unit = (state >> 8) as f32 / (1u32 << 24) as f32;
            (unit * 2.0 - 1.0) * amp
        })
        .collect()
}

#[test]
fn a_1khz_tone_in_noise_peaks_at_1khz_well_above_the_floor() {
    let tone = sine(1_000.0, 0.05, 48_000, 5.0);
    let noise = lcg_noise(tone.len(), 0.05);
    let mixed: Vec<f32> = tone.iter().zip(&noise).map(|(a, b)| a + b).collect();
    let spectrum = spectrum(&mixed, 48_000);
    assert!(spectrum.frames >= 10);
    let peak = spectrum.peak_hz(100.0, 8_000.0);
    assert!((peak - 1_000.0).abs() < 5.0, "peak at {peak} Hz");
    let above = spectrum.band_db(1_000.0, 10.0) - spectrum.floor_db(100.0, 8_000.0, 10.0);
    assert!(above > 20.0, "only {above:.1} dB above the floor");
}

#[test]
fn a_2khz_tone_mixed_far_below_a_1khz_one_measures_its_gap() {
    let one = sine(1_000.0, 0.3, 48_000, 3.0);
    let two = sine(2_000.0, 0.003, 48_000, 3.0);
    let mixed: Vec<f32> = one.iter().zip(&two).map(|(a, b)| a + b).collect();
    let spectrum = spectrum(&mixed, 48_000);
    let gap = spectrum.band_db(1_000.0, 10.0) - spectrum.band_db(2_000.0, 10.0);
    assert!((gap - 40.0).abs() < 1.5, "a 40 dB gap measured as {gap:.1} dB");
}

#[test]
fn silence_has_no_tone_and_interleaved_input_uses_the_first_channel() {
    let stereo: Vec<f32> =
        sine(1_000.0, 0.3, 48_000, 2.0).into_iter().flat_map(|left| [left, 0.0]).collect();
    let left = first_channel(&stereo, 2);
    let spectrum = spectrum(&left, 48_000);
    assert!((spectrum.peak_hz(100.0, 8_000.0) - 1_000.0).abs() < 5.0);
    let quiet = spectrum_of_silence();
    assert!(quiet.band_db(1_000.0, 10.0) < -200.0);
}

fn spectrum_of_silence() -> tone::Spectrum {
    spectrum(&vec![0.0; 48_000 * 2], 48_000)
}
