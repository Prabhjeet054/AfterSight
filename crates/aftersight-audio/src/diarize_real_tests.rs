//! The real diarization models through the pipeline and the encrypted store
//! (Prompt 10, Testing 10 items 3 and 5). Ignored by default: they need
//!
//! ```text
//! python3 -I evals/diarization/fetch_models.py
//! python3 -I evals/diarization/fixtures.py
//! cargo test -p aftersight-audio --lib diarize_real_tests -- --ignored --test-threads 1
//! ```
//!
//! The models are installed through the real model store (SHA-256 checked)
//! into `evals/stt/.cache/store` and opened from a `VerifiedModelPath`.

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aftersight_config::AudioMode;
use aftersight_db::DbError;

use crate::mock::{CannedStt, EnergyVad};
use crate::storage_tests::{play_parts, Env};
use crate::wav::Wav;
use crate::{DiarizerConfig, GatePolicy, LocalDiarizer, PipelineConfig, TrackerConfig, VadFactory};

const SENTENCES: [&str; 16] = [
    "alpha one",
    "bravo two",
    "charlie three",
    "delta four",
    "echo five",
    "foxtrot six",
    "golf seven",
    "hotel eight",
    "india nine",
    "juliet ten",
    "kilo eleven",
    "lima twelve",
    "mike thirteen",
    "november fourteen",
    "oscar fifteen",
    "papa sixteen",
];

fn verified(id: &str) -> aftersight_models::VerifiedModelPath {
    let store = crate::verified_stt::store_dir();
    std::fs::create_dir_all(&store).expect("store dir");
    if let Some(verified) = crate::verified_stt::open_installed(&store, id) {
        return verified;
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
    runtime.block_on(crate::verified_stt::open_or_install(&store, id))
}

fn diarizer() -> Arc<LocalDiarizer> {
    Arc::new(
        LocalDiarizer::new(
            verified("pyannote-segmentation-3.0"),
            verified("campplus-en-voxceleb"),
            DiarizerConfig::default(),
        )
        .expect("diarizer"),
    )
}

fn two_speakers() -> Vec<f32> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../evals/diarization/.cache/fixtures/two/2spk_1003.wav");
    let bytes = std::fs::read(&path).unwrap_or_else(|_| {
        panic!("{}: run python3 -I evals/diarization/fixtures.py", path.display())
    });
    let wav = Wav::parse(&bytes).expect("wav");
    assert_eq!((wav.sample_rate, wav.channels), (16_000, 1));
    wav.samples
}

/// The longest run of decimal numbers (tokens with a `.`) in `text`, split
/// on brackets, commas, and whitespace: a printed float array.
fn longest_float_run(text: &str) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for token in text.split(|c: char| c.is_whitespace() || "[](),;{}\"".contains(c)) {
        if token.is_empty() {
            continue;
        }
        if token.contains('.') && token.parse::<f64>().is_ok() {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn count(env: &Env, sql: &'static str) -> i64 {
    env.runtime
        .block_on(env.db.reader().read(move |conn| {
            conn.query_row(sql, [], |row| row.get(0)).map_err(|_| DbError::Operation)
        }))
        .expect("count")
}

#[test]
fn the_float_scanner_finds_arrays() {
    let values: Vec<f32> = (0_u8..40).map(|i| f32::from(i) * 0.25 + 0.5).collect();
    assert_eq!(longest_float_run(&format!("{values:?}")), 40);
    assert_eq!(longest_float_run("rtf 0.027 took 1.5 s, chunk 3"), 1);
}

#[test]
#[ignore = "needs the diarization models and clips: see the module docs"]
fn real_voices_are_stored_as_speakers_and_no_voiceprint_reaches_a_log_or_the_disk_in_clear() {
    let captured = Captured::default();
    let sink = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || sink.clone())
        .with_ansi(false)
        .finish();
    // Global, so the writer's and the runtime's threads are captured too.
    tracing::subscriber::set_global_default(subscriber)
        .expect("run this test alone: it captures logs process-wide");
    // From another thread, as the writer and STT threads log.
    std::thread::spawn(|| tracing::trace!(canary = true, "log capture works"))
        .join()
        .expect("canary");

    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let config = PipelineConfig {
        speakers: TrackerConfig { remember: false, ..TrackerConfig::default() },
        ..PipelineConfig::default()
    };
    let diarizer = diarizer();
    let pipeline = play_parts(
        &env,
        vad,
        // A different sentence per chunk, so overlap dedupe keeps them all.
        Arc::new(CannedStt::new(&SENTENCES)),
        Some(diarizer.clone()),
        config,
        Arc::new(env.store()),
        &two_speakers(),
    );
    let mut stored = 0;
    while pipeline.transcribe_next() {
        stored += 1;
    }
    let stats = format!("{:?}", pipeline.stats());
    println!("chunks transcribed: {stored}; {stats}");
    assert!(stored >= 3, "{stats}");
    assert_eq!(count(&env, "SELECT count(*) FROM transcripts"), stored);
    let speakers = count(&env, "SELECT count(*) FROM speakers");
    let voiceprints = count(&env, "SELECT count(*) FROM speaker_embeddings");
    let named = count(&env, "SELECT count(*) FROM diarization_turns WHERE speaker_id IS NOT NULL");
    println!("speakers {speakers}, voiceprints {voiceprints}, turns with a speaker {named}");
    assert!(speakers >= 2, "two voices: at least two speakers");
    assert!(voiceprints >= speakers);
    assert!(named >= stored - 1, "nearly every segment has a speaker");

    // Voiceprints are inside SQLCipher only: a stored vector's bytes appear
    // in no file under the data directory.
    let vector: Vec<u8> = env
        .runtime
        .block_on(env.db.reader().read(|conn| {
            conn.query_row("SELECT vector FROM speaker_embeddings LIMIT 1", [], |row| row.get(0))
                .map_err(|_| DbError::Operation)
        }))
        .expect("a voiceprint");
    assert_eq!(vector.len(), 512 * 4);
    let needle = &vector[64..96];
    for entry in walk(&env.data) {
        let bytes = std::fs::read(&entry).expect("read");
        assert!(
            !bytes.windows(needle.len()).any(|window| window == needle),
            "{} holds a voiceprint in clear",
            entry.display()
        );
    }

    // Item 5: no log line, and no Debug of anything the pipeline or the DB
    // hands out, holds a float array longer than 32 values.
    let rows = env.runtime.block_on(env.db.reader().speakers()).expect("speakers");
    let remembered = env.runtime.block_on(env.db.reader().remembered_speakers()).expect("rows");
    let logs = String::from_utf8_lossy(&captured.0.lock().expect("logs")).into_owned();
    println!("captured {} bytes of logs at TRACE", logs.len());
    assert!(logs.contains("log capture works"), "logs are captured");
    for (what, text) in [
        ("logs", logs),
        ("stats", stats),
        ("speakers", format!("{rows:?}")),
        ("remembered", format!("{remembered:?}")),
        ("diarizer", format!("{diarizer:?}")),
    ] {
        let run = longest_float_run(&text);
        assert!(run <= 32, "{what}: a run of {run} floats");
    }

    // Item 3: the scope ends (ambient audio, idle 10 min): no voiceprint left.
    pipeline.idle_tick(Instant::now() + Duration::from_mins(11));
    assert_eq!(count(&env, "SELECT count(*) FROM speaker_embeddings"), 0);
    assert_eq!(count(&env, "SELECT count(*) FROM speakers"), speakers, "labels stay");
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).expect("dir").flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}
