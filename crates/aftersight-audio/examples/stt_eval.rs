//! Transcribes 16 kHz mono WAV clips (each at most 30 s, like a pipeline
//! chunk) with one engine and model, and prints one JSON object: per clip the
//! hypothesis, audio length, and processing time, plus load time and the
//! real-time factor after warm-up.
//!
//! ```text
//! cargo run --release -p aftersight-audio --example stt_eval -- \
//!     --model whisper-small [--engine whisper|parakeet] [--cpu] \
//!     [--language en] clip.wav...
//! ```
//!
//! The model is installed through the real model store (every file checked
//! against its pinned SHA-256) and opened from a `VerifiedModelPath`. The
//! first clip is transcribed once before timing starts (warm-up). Used by
//! `evals/stt/evaluate.py`. Eval fixtures are public-domain or synthetic.

#[path = "support/verified_stt.rs"]
mod verified_stt;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::wav::Wav;
use aftersight_audio::{
    AudioChunk16k, AudioDeviceId, DeviceKind, ParakeetConfig, ParakeetEngine, SttEngine,
    SttOptions, WhisperConfig, WhisperEngine,
};

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .init();
    let mut args = std::env::args().skip(1);
    let mut model = None;
    let mut engine = None;
    let mut gpu = true;
    let mut options = SttOptions::default();
    let mut files = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = || args.next().expect("a value after the flag");
        match arg.as_str() {
            "--model" => model = Some(value()),
            "--engine" => engine = Some(value()),
            "--cpu" => gpu = false,
            "--language" => options.language = Some(value()),
            _ => files.push(PathBuf::from(arg)),
        }
    }
    let model = model.expect("--model <manifest id>");
    let engine = engine.unwrap_or_else(|| {
        if model.starts_with("parakeet") { "parakeet" } else { "whisper" }.to_owned()
    });
    assert!(!files.is_empty(), "no clips");

    let runtime =
        tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let store = verified_stt::store_dir();
    std::fs::create_dir_all(&store).expect("store dir");
    let verify_started = Instant::now();
    let verified = runtime.block_on(verified_stt::open_or_install(&store, &model));
    let verify = verify_started.elapsed();

    let stt: Box<dyn SttEngine> = match engine.as_str() {
        "whisper" => Box::new(
            WhisperEngine::new(
                verified,
                WhisperConfig { use_gpu: gpu, ..WhisperConfig::default() },
            )
            .expect("whisper engine"),
        ),
        "parakeet" => Box::new(
            ParakeetEngine::new(verified, ParakeetConfig::default()).expect("parakeet engine"),
        ),
        other => panic!("unknown engine {other}"),
    };
    let load_started = Instant::now();
    stt.warm().expect("load model");
    let load = load_started.elapsed();

    let chunks: Vec<(String, AudioChunk16k)> = files
        .iter()
        .map(|file| {
            let wav = Wav::parse(&std::fs::read(file).expect("read wav")).expect("wav");
            assert!(
                wav.sample_rate == 16_000 && wav.channels == 1,
                "{}: 16 kHz mono only",
                file.display()
            );
            assert!(wav.samples.len() <= 30 * 16_000, "{}: over 30 s", file.display());
            let name = file.file_stem().expect("name").to_string_lossy().into_owned();
            let chunk = AudioChunk16k {
                device: AudioDeviceId::from_uid("stt-eval"),
                kind: DeviceKind::System,
                start_ts: 0,
                speech_ms: wav.samples.len() as u64 / 16,
                speech_spans: vec![(0, (wav.samples.len() / 16) as u32)].into(),
                meeting: None,
                samples: Arc::from(wav.samples),
            };
            (name, chunk)
        })
        .collect();

    let far = || Instant::now() + Duration::from_secs(3_600);
    let warm_started = Instant::now();
    if let Err(error) = stt.transcribe(&chunks[0].1, &options, far()) {
        eprintln!("warm-up: {error:?}");
    }
    let warm_up = warm_started.elapsed();

    let mut clips = serde_json::Map::new();
    let mut audio_ms = 0_u64;
    let mut busy = Duration::ZERO;
    let mut failed: Vec<String> = Vec::new();
    for (name, chunk) in &chunks {
        let started = Instant::now();
        let segments = match stt.transcribe(chunk, &options, far()) {
            Ok(segments) => segments,
            Err(error) => {
                // Reported, and scored as an empty hypothesis (every word missed).
                eprintln!("{name}: {error:?}");
                failed.push(name.clone());
                Vec::new()
            }
        };
        let elapsed = started.elapsed();
        busy += elapsed;
        audio_ms += chunk.duration_ms();
        let text = segments.iter().map(|segment| segment.text.trim()).collect::<Vec<_>>().join(" ");
        clips.insert(
            name.clone(),
            serde_json::json!({
                "hyp": text,
                "audio_ms": chunk.duration_ms(),
                "elapsed_ms": elapsed.as_secs_f64() * 1_000.0,
                "segments": segments.len(),
            }),
        );
    }
    let report = serde_json::json!({
        "engine": engine,
        "model": model,
        // Whisper asked for its GPU backend; Parakeet built with ONNX
        // Runtime's CUDA provider (`onnx-cuda`, Linux) asks for CUDA. A
        // provider that cannot register falls back to the CPU silently.
        "gpu": (gpu && engine == "whisper") || (engine == "parakeet" && aftersight_models::has_cuda()),
        "verify_ms": verify.as_millis() as u64,
        "load_ms": load.as_millis() as u64,
        "warm_up_ms": warm_up.as_millis() as u64,
        "audio_ms": audio_ms,
        "busy_ms": busy.as_secs_f64() * 1_000.0,
        "rtf": busy.as_secs_f64() / (audio_ms as f64 / 1_000.0),
        "clips": clips,
        "failed": failed,
    });
    println!("{}", serde_json::to_string_pretty(&report).expect("json"));
}
