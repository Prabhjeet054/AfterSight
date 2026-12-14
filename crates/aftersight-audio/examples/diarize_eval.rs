//! Diarizes 16 kHz mono WAV clips the way the pipeline does and writes one
//! RTTM file per clip, for `evals/diarization/evaluate.py`.
//!
//! ```text
//! cargo run --profile eval -p aftersight-audio --example diarize_eval -- \
//!     --out DIR [--threshold 0.5] [--match 0.5] [--chunk-ms 30000] clip.wav...
//! ```
//!
//! Each clip is cut into chunks of `--chunk-ms` with the pipeline's 500 ms
//! overlap, as one system-audio stream in one meeting. Every chunk goes
//! through [`LocalDiarizer`] (both models installed through the real model
//! store and opened from a `VerifiedModelPath`) and the [`SpeakerTracker`],
//! so the RTTM labels are the cross-chunk speakers. Where two chunks overlap,
//! the later chunk's labels win. Prints one JSON object with timings.
//! Voiceprints are never printed.

// Frame-indexed bookkeeping over several parallel ranges reads best as
// index loops.
#![allow(clippy::needless_range_loop)]

#[path = "support/verified_stt.rs"]
mod verified_stt;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::wav::Wav;
use aftersight_audio::{
    AudioChunk16k, AudioDeviceId, DeviceKind, Diarizer, DiarizerConfig, LocalDiarizer, SpeakerKey,
    SpeakerTracker, TrackerConfig, OVERLAP_MS,
};

const SEGMENTATION: &str = "pyannote-segmentation-3.0";
const EMBEDDING: &str = "campplus-en-voxceleb";

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .init();
    let mut args = std::env::args().skip(1);
    let mut out = None;
    let mut config = DiarizerConfig::default();
    let mut tracker = TrackerConfig::default();
    let mut chunk_ms: usize = 30_000;
    let mut files = Vec::new();
    let mut probe = false;
    while let Some(arg) = args.next() {
        let mut value = || args.next().expect("a value after the flag");
        match arg.as_str() {
            "--out" => out = Some(PathBuf::from(value())),
            "--threshold" => config.cluster_threshold = value().parse().expect("number"),
            "--match" => tracker.match_threshold = value().parse().expect("number"),
            "--probe" => probe = true,
            "--chunk-ms" => chunk_ms = value().parse().expect("number"),
            "--min-turn-ms" => config.min_turn_ms = value().parse().expect("number"),
            "--split-gap-ms" => config.split_gap_ms = value().parse().expect("number"),
            "--max-piece-ms" => config.max_piece_ms = value().parse().expect("number"),
            "--min-embed-ms" => config.min_embed_ms = value().parse().expect("number"),
            "--min-cluster-ms" => config.min_cluster_ms = value().parse().expect("number"),
            "--merge-gap-ms" => config.merge_gap_ms = value().parse().expect("number"),
            _ => files.push(PathBuf::from(arg)),
        }
    }
    let out = out.expect("--out <dir>");
    std::fs::create_dir_all(&out).expect("out dir");
    assert!(!files.is_empty(), "no clips");

    let runtime =
        tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let store = verified_stt::store_dir();
    std::fs::create_dir_all(&store).expect("store dir");
    let segmentation = runtime.block_on(verified_stt::open_or_install(&store, SEGMENTATION));
    let embedding = runtime.block_on(verified_stt::open_or_install(&store, EMBEDDING));
    let diarizer = LocalDiarizer::new(segmentation, embedding, config).expect("diarizer");
    let load_started = Instant::now();
    diarizer.warm().expect("load models");
    let load = load_started.elapsed();

    if probe {
        // Cosine similarity between the first voiceprint of each clip (one
        // voice per clip). Similarities only; no voiceprint is printed.
        let prints: Vec<Vec<f32>> = files
            .iter()
            .map(|file| {
                let wav = Wav::parse(&std::fs::read(file).expect("read wav")).expect("wav");
                let chunk = AudioChunk16k {
                    device: AudioDeviceId::from_uid("eval"),
                    kind: DeviceKind::System,
                    start_ts: 0,
                    speech_ms: (wav.samples.len() / 16) as u64,
                    samples: Arc::from(wav.samples),
                    speech_spans: Arc::from(Vec::new()),
                    meeting: None,
                };
                let turns = diarizer
                    .diarize(&chunk, Instant::now() + Duration::from_secs(60))
                    .expect("diarize");
                turns.first().map(|turn| turn.embedding.to_vec()).unwrap_or_default()
            })
            .collect();
        for (a, name) in prints.iter().zip(&files) {
            let row: Vec<String> = prints
                .iter()
                .map(|b| format!("{:.2}", a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>()))
                .collect();
            println!("{:<24} {}", name.file_stem().unwrap().to_string_lossy(), row.join(" "));
        }
        return;
    }
    let step = chunk_ms - OVERLAP_MS as usize;
    let mut audio_total = 0.0_f64;
    let mut busy = Duration::ZERO;
    let mut slowest = 0.0_f64;
    let mut clips = Vec::new();
    for file in &files {
        let wav = Wav::parse(&std::fs::read(file).expect("read wav")).expect("wav");
        assert!(wav.sample_rate == 16_000 && wav.channels == 1, "{}", file.display());
        let samples = wav.samples;
        let tracker = SpeakerTracker::new(tracker.clone());
        // Per 10 ms frame: the speaker key active there (later chunks win).
        let frames = samples.len() / 160 + 1;
        let mut owner: Vec<Vec<SpeakerKey>> = vec![Vec::new(); frames];
        let mut start = 0;
        loop {
            let end = (start + chunk_ms * 16).min(samples.len());
            let chunk = AudioChunk16k {
                device: AudioDeviceId::from_uid("eval"),
                kind: DeviceKind::System,
                start_ts: 0,
                samples: Arc::from(&samples[start..end]),
                speech_ms: ((end - start) / 16) as u64,
                speech_spans: Arc::from(Vec::new()),
                meeting: None,
            };
            let started = Instant::now();
            let deadline = started + Duration::from_millis(chunk.duration_ms() * 2);
            let turns = diarizer.diarize(&chunk, deadline).expect("diarize");
            let assignment =
                tracker.assign(DeviceKind::System, None, &turns, Instant::now(), Vec::new);
            let took = started.elapsed();
            busy += took;
            slowest = slowest.max(took.as_secs_f64() / (chunk.duration_ms() as f64 / 1_000.0));
            // This chunk owns its frames from the middle of the overlap on.
            let own_from = if start == 0 { 0 } else { (start / 16 + OVERLAP_MS as usize / 2) / 10 };
            let own_to = end / 160;
            for frame in own_from..own_to.min(frames) {
                owner[frame].clear();
            }
            if std::env::var_os("DIARIZE_EVAL_TRACE").is_some() {
                for turn in &turns {
                    let key = assignment.speakers[assignment.local[&turn.local_speaker]].key;
                    eprintln!(
                        "chunk@{:.1} {:.2}-{:.2} local {} -> {key:?}",
                        start as f64 / 16_000.0,
                        start as f64 / 16_000.0 + turn.start_ms as f64 / 1_000.0,
                        start as f64 / 16_000.0 + turn.end_ms as f64 / 1_000.0,
                        turn.local_speaker
                    );
                }
            }
            for turn in &turns {
                let key = assignment.speakers[assignment.local[&turn.local_speaker]].key;
                let first = (start / 16 + turn.start_ms as usize) / 10;
                let last = (start / 16 + turn.end_ms as usize) / 10;
                for frame in first.max(own_from)..last.min(own_to).min(frames) {
                    if !owner[frame].contains(&key) {
                        owner[frame].push(key);
                    }
                }
            }
            if end == samples.len() {
                break;
            }
            start += step * 16;
        }
        audio_total += samples.len() as f64 / 16_000.0;
        let name = file.file_stem().expect("name").to_string_lossy().into_owned();
        let mut labels: HashMap<SpeakerKey, String> = HashMap::new();
        let mut rttm = String::new();
        let mut keys: Vec<SpeakerKey> = owner.iter().flatten().copied().collect();
        keys.dedup();
        for key in keys {
            let next = labels.len() + 1;
            labels.entry(key).or_insert_with(|| format!("spk{next}"));
        }
        for (key, label) in &labels {
            let mut run: Option<usize> = None;
            for frame in 0..=frames {
                let on = frame < frames && owner[frame].contains(key);
                match (on, run) {
                    (true, None) => run = Some(frame),
                    (false, Some(first)) => {
                        let _ = writeln!(
                            rttm,
                            "SPEAKER {name} 1 {:.3} {:.3} <NA> <NA> {label} <NA> <NA>",
                            first as f64 / 100.0,
                            (frame - first) as f64 / 100.0
                        );
                        run = None;
                    }
                    _ => {}
                }
            }
        }
        std::fs::write(out.join(format!("{name}.rttm")), rttm).expect("write rttm");
        clips.push(serde_json::json!({ "clip": name, "speakers": labels.len() }));
    }
    println!(
        "{}",
        serde_json::json!({
            "load_ms": load.as_millis() as u64,
            "audio_s": audio_total,
            "busy_s": busy.as_secs_f64(),
            "rtf": busy.as_secs_f64() / audio_total,
            "slowest_chunk_rtf": slowest,
            "clips": clips,
        })
    );
}
