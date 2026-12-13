//! Runs Silero VAD over 16 kHz mono WAV fixtures, 30 ms frame by 30 ms frame
//! as the pipeline does, and prints one JSON object: fixture name -> a string
//! of `1` (speech) and `0` per frame, plus the run's settings and timing.
//!
//! ```text
//! cargo run -p aftersight-audio --example vad_eval -- \
//!     --model evals/vad/.cache/silero-vad-<hash>.onnx \
//!     [--threshold 0.5] [--negative 0.35] [--hangover-ms 300] fixture.wav...
//! ```
//!
//! The model is installed through the real model store (hash-checked against
//! the manifest entry) and opened from a `VerifiedModelPath`. Used by
//! `evals/vad/evaluate.py`.

#[path = "support/verified_vad.rs"]
mod verified_vad;

use std::path::PathBuf;
use std::time::Instant;

use aftersight_audio::wav::Wav;
use aftersight_audio::{SileroModel, Vad, VadConfig, VadDecision, VAD_FRAME_SAMPLES};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut model = None;
    let mut config = VadConfig::default();
    let mut files = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = || args.next().expect("a value after the flag");
        match arg.as_str() {
            "--model" => model = Some(PathBuf::from(value())),
            "--threshold" => config.threshold = value().parse().expect("threshold"),
            "--negative" => config.negative_threshold = value().parse().expect("negative"),
            "--hangover-ms" => config.hangover_ms = value().parse().expect("hangover"),
            _ => files.push(PathBuf::from(arg)),
        }
    }
    let model = model
        .or_else(verified_vad::cached_model)
        .expect("--model, or run evals/vad/fetch_model.py");
    let data = tempfile::tempdir().expect("temp dir");
    let runtime =
        tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let verified =
        runtime.block_on(verified_vad::install(data.path(), std::fs::read(&model).expect("model")));
    let silero = SileroModel::load(&verified, config).expect("load silero");

    let mut out = serde_json::Map::new();
    let mut audio_ms = 0_u64;
    let started = Instant::now();
    for file in &files {
        let wav = Wav::parse(&std::fs::read(file).expect("read wav")).expect("wav");
        assert!(
            wav.sample_rate == 16_000 && wav.channels == 1,
            "{}: 16 kHz mono only",
            file.display()
        );
        let mut vad = silero.vad();
        let frames: String = wav
            .samples
            .as_chunks::<VAD_FRAME_SAMPLES>()
            .0
            .iter()
            .map(|frame| if vad.process(frame) == VadDecision::Speech { '1' } else { '0' })
            .collect();
        audio_ms += frames.len() as u64 * 30;
        let name = file.file_stem().expect("name").to_string_lossy().into_owned();
        out.insert(name, serde_json::Value::String(frames));
    }
    let elapsed = started.elapsed();
    let report = serde_json::json!({
        "config": {
            "threshold": config.threshold,
            "negative_threshold": config.negative_threshold,
            "hangover_ms": config.hangover_ms,
        },
        "audio_ms": audio_ms,
        "elapsed_ms": elapsed.as_millis() as u64,
        "failures": silero.failures(),
        "frames": out,
    });
    println!("{report}");
}
