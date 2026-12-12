//! Testing prompt 06, item 2: record 30 s from the microphone while a known
//! tone plays; the resampled 16 kHz stream must peak at the tone frequency.
//!
//! The live test is `#[ignore]` and needs Microphone permission for the
//! process running it (it refuses to open the microphone otherwise, because
//! that would prompt). Run it with the speakers on at a moderate volume:
//!
//! ```text
//! cargo test -p aftersight-audio-macos --test mic_live -- --ignored --nocapture
//! ```
//!
//! The detector is checked on synthetic audio in a normal test.

use aftersight_audio::Resampler16k;

const TONE_HZ: f32 = 1_000.0;

/// Goertzel power at `hz` over `window` (16 kHz samples).
fn power(window: &[f32], hz: f32) -> f32 {
    let coefficient = 2.0 * (2.0 * std::f32::consts::PI * hz / 16_000.0).cos();
    let (mut previous, mut before) = (0.0_f32, 0.0_f32);
    for &sample in window {
        let current = sample + coefficient * previous - before;
        before = previous;
        previous = current;
    }
    before.mul_add(before, previous * previous - coefficient * previous * before)
}

/// For each 1 s window: the strongest frequency on a 10 Hz grid from 200 Hz
/// to 4 kHz, and how many times stronger it is than the median bin.
fn peaks(mono16: &[f32]) -> Vec<(f32, f32)> {
    mono16
        .as_chunks::<16_000>()
        .0
        .iter()
        .map(|window| {
            let mut bins: Vec<(f32, f32)> = (20..=400)
                .map(|step| {
                    #[allow(clippy::cast_precision_loss)]
                    let hz = step as f32 * 10.0;
                    (hz, power(window, hz))
                })
                .collect();
            let (peak_hz, peak) =
                bins.iter().copied().fold((0.0, 0.0), |a, b| if b.1 > a.1 { b } else { a });
            bins.sort_by(|a, b| a.1.total_cmp(&b.1));
            let median = bins[bins.len() / 2].1.max(f32::MIN_POSITIVE);
            (peak_hz, peak / median)
        })
        .collect()
}

fn tone(rate: u32, seconds: f32, amplitude: f32) -> Vec<f32> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
    let frames = (rate as f32 * seconds) as usize;
    #[allow(clippy::cast_precision_loss)]
    (0..frames)
        .map(|i| amplitude * (2.0 * std::f32::consts::PI * TONE_HZ * i as f32 / rate as f32).sin())
        .collect()
}

#[test]
fn the_detector_finds_a_tone_through_the_resampler() {
    // 48 kHz tone plus deterministic noise, through the same resampler.
    let mut noise = 0x1234_5678_u32;
    let input: Vec<f32> = tone(48_000, 5.0, 0.05)
        .into_iter()
        .map(|sample| {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            #[allow(clippy::cast_precision_loss)]
            let n = (noise as f32 / u32::MAX as f32 - 0.5) * 0.05;
            sample + n
        })
        .collect();
    let mut resampler = Resampler16k::new(48_000, 1, 4_800).unwrap();
    let mut mono16 = Vec::new();
    for block in input.chunks(4_800) {
        resampler.process(block, &mut mono16).unwrap();
    }
    let found = peaks(&mono16);
    assert!(found.len() >= 4);
    for (hz, ratio) in found {
        assert!((hz - TONE_HZ).abs() <= 10.0, "peak at {hz} Hz");
        assert!(ratio > 10.0, "peak only {ratio:.1}x the median");
    }
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "needs Microphone permission and speakers; manual (docs/testing/macos-audio-mic.md)"]
fn a_played_tone_is_heard_at_its_frequency_after_resampling() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use aftersight_audio::{ring_for, AudioSource};
    use aftersight_audio_macos::{
        microphone_permission, MacMicrophone, MicPermission, MicPlatform, Wake,
    };

    assert_eq!(
        microphone_permission(),
        MicPermission::Authorized,
        "grant Microphone to this terminal first (see docs/testing/macos-audio-mic.md); not opening the microphone, which would prompt"
    );
    let dir = std::env::temp_dir().join(format!("aftersight-tone-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav_path = dir.join("tone.wav");
    let wav = aftersight_audio::wav::Wav {
        sample_rate: 48_000,
        channels: 1,
        samples: tone(48_000, 34.0, 0.5),
    };
    std::fs::write(&wav_path, wav.to_pcm16()).unwrap();

    let mic = MacMicrophone::new(Arc::new(Wake::default())).unwrap();
    let snapshot = mic.snapshot(Instant::now() + Duration::from_secs(2)).expect("snapshot");
    let default = snapshot.default_input.expect("an input device");
    let info = snapshot.devices.iter().find(|info| info.uid_hash == default).unwrap().clone();
    println!("device {:?}: {} Hz, {} ch", info.uid_hash, info.sample_rate, info.channels);

    let mut player =
        std::process::Command::new("/usr/bin/afplay").arg(&wav_path).spawn().expect("afplay");
    std::thread::sleep(Duration::from_millis(500));
    let (producer, mut consumer) = ring_for(info.sample_rate, info.channels);
    let capacity = consumer.capacity();
    let mut resampler = Resampler16k::new(info.sample_rate, info.channels, capacity).unwrap();
    mic.start(&default, producer, Instant::now() + Duration::from_secs(2)).expect("start");
    let (mut raw, mut mono16) = (Vec::with_capacity(capacity), Vec::new());
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
        raw.clear();
        consumer.drain(&mut raw);
        resampler.process(&raw, &mut mono16).unwrap();
    }
    mic.stop(&default, Instant::now() + Duration::from_secs(2)).expect("stop");
    let _ = player.kill();
    let _ = player.wait();
    let _ = std::fs::remove_dir_all(&dir);

    let overruns = consumer.overrun_samples();
    // Skip the first 2 s (device warm-up, the player starting).
    let found = peaks(&mono16[32_000.min(mono16.len())..]);
    let hits =
        found.iter().filter(|(hz, ratio)| (hz - TONE_HZ).abs() <= 15.0 && *ratio >= 10.0).count();
    #[allow(clippy::cast_precision_loss)]
    let seconds = mono16.len() as f32 / 16_000.0;
    println!("captured {seconds:.1} s at 16 kHz; {hits}/{} windows peak at {TONE_HZ} Hz; overruns {overruns}", found.len());
    for (hz, ratio) in &found {
        println!("  peak {hz:>6.0} Hz  {ratio:>8.1}x median");
    }
    assert!(seconds > 29.0, "only {seconds} s captured");
    assert!(
        hits * 10 >= found.len() * 8,
        "the tone was found in only {hits}/{} windows",
        found.len()
    );
    assert_eq!(overruns, 0);
}
