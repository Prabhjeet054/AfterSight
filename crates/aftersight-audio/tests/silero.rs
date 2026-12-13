//! Silero VAD through ONNX Runtime, opened from a `VerifiedModelPath`.
//!
//! Ignored by default: these need the model, fetched and hash-checked by
//! `python3 -I evals/vad/fetch_model.py`. Run with
//! `cargo test -p aftersight-audio --test silero -- --ignored`.

#[path = "../examples/support/verified_vad.rs"]
mod verified_vad;

use std::sync::Arc;

use aftersight_audio::{SileroModel, Vad, VadConfig, VadDecision, VAD_FRAME_SAMPLES};

const NEEDS_MODEL: &str = "run python3 -I evals/vad/fetch_model.py first";

fn model_bytes() -> Vec<u8> {
    std::fs::read(verified_vad::cached_model().expect(NEEDS_MODEL)).expect("model")
}

fn load(config: VadConfig) -> (SileroModel, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
    let verified = runtime.block_on(verified_vad::install(dir.path(), model_bytes()));
    (SileroModel::load(&verified, config).expect("load"), dir)
}

fn speech_fraction(vad: &mut dyn Vad, samples: &[f32]) -> f64 {
    let frames: Vec<VadDecision> =
        samples.as_chunks::<VAD_FRAME_SAMPLES>().0.iter().map(|f| vad.process(f)).collect();
    frames.iter().filter(|d| **d == VadDecision::Speech).count() as f64 / frames.len() as f64
}

#[test]
#[ignore = "needs the Silero model: python3 -I evals/vad/fetch_model.py"]
fn a_model_that_does_not_match_the_manifest_is_never_installed() {
    let mut bytes = model_bytes();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x40;
    let dir = tempfile::tempdir().expect("temp");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
    let installed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(verified_vad::install(dir.path(), bytes))
    }));
    assert!(installed.is_err(), "a tampered model has no VerifiedModelPath");
}

#[test]
#[ignore = "needs the Silero model: python3 -I evals/vad/fetch_model.py"]
fn silence_and_noise_are_not_speech() {
    let (model, _dir) = load(VadConfig::default());
    let silence = vec![0.0_f32; 16_000 * 5];
    assert_eq!(speech_fraction(&mut model.vad(), &silence), 0.0);
    let mut state = 0x2545_f491_u32;
    let noise: Vec<f32> = (0..16_000 * 5)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state as f32 / u32::MAX as f32 - 0.5) * 0.2
        })
        .collect();
    assert!(speech_fraction(&mut model.vad(), &noise) < 0.05);
    assert_eq!(model.failures(), 0);
}

#[test]
#[ignore = "needs the Silero model: python3 -I evals/vad/fetch_model.py"]
fn devices_keep_separate_state_on_one_shared_session() {
    let (model, _dir) = load(VadConfig::default());
    let factory = model.factory();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../evals/vad/.cache/fixtures/speech_clean.wav");
    let Ok(bytes) = std::fs::read(&fixture) else {
        panic!("run python3 -I evals/vad/fixtures.py first");
    };
    let speech = aftersight_audio::wav::Wav::parse(&bytes).expect("wav").samples;
    let silence = vec![0.0_f32; speech.len()];
    let threads: Vec<_> = [speech, silence]
        .into_iter()
        .map(|samples| {
            let factory = Arc::clone(&factory);
            std::thread::spawn(move || speech_fraction(factory().as_mut(), &samples))
        })
        .collect();
    let fractions: Vec<f64> = threads.into_iter().map(|t| t.join().expect("thread")).collect();
    assert!(fractions[0] > 0.6, "speech: {}", fractions[0]);
    assert_eq!(fractions[1], 0.0, "silence on the other device stays silent");
}

/// Testing Prompt 08 item 1: the targets from `evals/vad/evaluate.py`, with the
/// default `VadConfig`, frame by frame as the pipeline runs it.
#[test]
#[ignore = "needs evals/vad: fetch_model.py and fixtures.py"]
fn speech_frame_recall_and_precision_meet_the_targets() {
    let evals = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/vad");
    let labels: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evals.join("labels.json")).expect("labels"))
            .expect("json");
    let (model, _dir) = load(VadConfig::default());
    let (mut tp, mut fp, mut fn_) = (0_u64, 0_u64, 0_u64);
    let mut fractions = std::collections::BTreeMap::new();
    for (name, label) in labels["fixtures"].as_object().expect("fixtures") {
        let path = evals.join(".cache/fixtures").join(format!("{name}.wav"));
        let bytes = std::fs::read(&path).expect("run python3 -I evals/vad/fixtures.py first");
        let samples = aftersight_audio::wav::Wav::parse(&bytes).expect("wav").samples;
        let mut vad = model.vad();
        let got: Vec<bool> = samples
            .as_chunks::<VAD_FRAME_SAMPLES>()
            .0
            .iter()
            .map(|frame| vad.process(frame) == VadDecision::Speech)
            .collect();
        let mut truth = vec![false; got.len()];
        for run in label["speech"].as_array().expect("runs") {
            let (start, end) =
                (run[0].as_u64().expect("start") as usize, run[1].as_u64().expect("end") as usize);
            truth[start..end.min(got.len())].iter_mut().for_each(|frame| *frame = true);
        }
        let (t, f, n) = got.iter().zip(&truth).fold((0, 0, 0), |(t, f, n), (g, l)| match (g, l) {
            (true, true) => (t + 1, f, n),
            (true, false) => (t, f + 1, n),
            (false, true) => (t, f, n + 1),
            (false, false) => (t, f, n),
        });
        let fraction = got.iter().filter(|g| **g).count() as f64 / got.len() as f64;
        if truth.iter().any(|l| *l) {
            println!(
                "{name:14} precision {:.3} recall {:.3} speech {:.1}%",
                t as f64 / (t + f).max(1) as f64,
                t as f64 / (t + n).max(1) as f64,
                fraction * 100.0
            );
            (tp, fp, fn_) = (tp + t, fp + f, fn_ + n);
        } else {
            println!("{name:14} speech {:.1}%", fraction * 100.0);
        }
        fractions.insert(name.clone(), fraction);
    }
    let precision = tp as f64 / (tp + fp) as f64;
    let recall = tp as f64 / (tp + fn_) as f64;
    println!(
        "overall        precision {precision:.3} recall {recall:.3}  (failures {})",
        model.failures()
    );
    assert!(recall >= 0.95, "recall {recall:.3}");
    assert!(precision >= 0.85, "precision {precision:.3}");
    assert!(fractions["music_only"] < 0.05, "music {:.3}", fractions["music_only"]);
    assert!(fractions["keyboard_only"] < 0.05, "keyboard {:.3}", fractions["keyboard_only"]);
    assert_eq!(model.failures(), 0);
}

#[test]
#[ignore = "needs the Silero model: python3 -I evals/vad/fetch_model.py"]
fn models_load_again_and_side_by_side_in_one_process() {
    // ONNX Runtime has one environment per process; a reload must reuse it.
    let first = load(VadConfig::default());
    let second = load(VadConfig { threshold: 0.6, negative_threshold: 0.4, hangover_ms: 100 });
    drop(first);
    let third = load(VadConfig::default());
    for (model, _) in [&second, &third] {
        assert_eq!(speech_fraction(&mut model.vad(), &vec![0.0; 16_000]), 0.0);
    }
}
