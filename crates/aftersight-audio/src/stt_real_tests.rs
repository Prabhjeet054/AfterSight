//! Speech to text with the real engines (Testing prompt P1-09).
//!
//! Real Silero VAD, real Whisper, and the real encrypted store, driven
//! through the pipeline. Ignored by default; they need the models and
//! fixtures:
//!
//! ```sh
//! python3 -I evals/vad/fetch_model.py && python3 -I evals/vad/fixtures.py
//! python3 -I evals/stt/fetch_models.py whisper-small
//! python3 -I evals/stt/fixtures.py pipeline
//! cargo test -p aftersight-audio --lib stt_real_tests -- --ignored --nocapture --test-threads 1
//! ```
//!
//! Models are installed once into `evals/stt/.cache/` through the real
//! `ModelStore`. After that, opening them starts no server and touches no
//! network, so the tests also pass under `sandbox-exec` with the network
//! denied (`scripts/stt-sandbox-test.sh`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_config::{AudioMode, AudioSettings, SttEngine as SttChoice};
use aftersight_core::{
    HealthObservation, HealthReason, HealthReport, HealthState, MetricsSnapshot, Permissions,
};
use aftersight_db::DbError;
use aftersight_models::ModelError;

use crate::storage_tests::{fixture, play_with, Env};
use crate::wav::Wav;
use crate::{
    guard_segments, select_stt, AudioChunk16k, AudioDeviceId, AudioPipeline, DeviceKind,
    EngineConfigs, GatePolicy, SttEngine, SttFallback, SttOptions, WhisperConfig, WhisperEngine,
};

const RATE: usize = 16_000;
const MODEL: &str = "whisper-small";

fn stt_cache() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/stt/.cache")
}

fn clip(name: &str) -> Vec<f32> {
    let path = stt_cache().join("fixtures/pipeline").join(format!("{name}.wav"));
    let bytes = std::fs::read(&path).unwrap_or_else(|_| {
        panic!("{}: run python3 -I evals/stt/fixtures.py pipeline", path.display())
    });
    let wav = Wav::parse(&bytes).expect("wav");
    assert_eq!((wav.sample_rate, wav.channels), (16_000, 1));
    wav.samples
}

/// Opens `id` from a store under `evals/stt/.cache`, installing it from the
/// fetched files the first time.
fn verified(store: &Path, id: &str) -> aftersight_models::VerifiedModelPath {
    if let Some(verified) = crate::verified_stt::open_installed(store, id) {
        return verified;
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
    runtime.block_on(crate::verified_stt::open_or_install(store, id))
}

/// Silero from the same persistent store, installed through the test host the
/// first time (outside the sandbox) and only opened after that.
fn silero() -> crate::SileroModel {
    let store = crate::verified_stt::store_dir();
    let verified = crate::verified_stt::open_installed(&store, "silero-vad").unwrap_or_else(|| {
        let model =
            crate::verified_vad::cached_model().expect("run python3 -I evals/vad/fetch_model.py");
        let runtime =
            tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
        runtime.block_on(crate::verified_vad::install(&store, std::fs::read(model).expect("model")))
    });
    crate::SileroModel::load(&verified, crate::VadConfig::default()).expect("silero")
}

fn whisper() -> Arc<WhisperEngine> {
    let model = verified(&crate::verified_stt::store_dir(), MODEL);
    Arc::new(WhisperEngine::new(model, WhisperConfig::default()).expect("whisper"))
}

/// Plays `audio` through VAD, chunker, and store, then transcribes every
/// queued chunk.
fn run(env: &Env, stt: Arc<dyn SttEngine>, audio: &[f32]) -> AudioPipeline {
    let vad = silero();
    let pipeline = play_with(env, vad.factory(), stt, Arc::new(env.store()), audio);
    while pipeline.queued() > 0 {
        pipeline.transcribe_next();
    }
    let stats = pipeline.stats();
    assert_eq!(
        (count(&stats.stt_failed), count(&stats.stt_timeouts)),
        (0, 0),
        "no chunk failed or timed out"
    );
    pipeline
}

fn count(counter: &std::sync::atomic::AtomicU64) -> u64 {
    counter.load(std::sync::atomic::Ordering::SeqCst)
}

/// `(start_ts, end_ts, text, redaction_count)` of every stored segment, in order.
fn transcripts(env: &Env) -> Vec<(i64, i64, String, i64)> {
    env.runtime
        .block_on(env.db.reader().read(|conn| {
            let mut statement = conn
                .prepare("SELECT start_ts, end_ts, text, redaction_count FROM transcripts ORDER BY start_ts, id")
                .map_err(|_| DbError::Operation)?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
                .map_err(|_| DbError::Operation)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
        }))
        .expect("transcripts")
}

/// `(start_ts, end_ts)` of every stored chunk, in order.
fn chunks(env: &Env) -> Vec<(i64, i64)> {
    env.runtime
        .block_on(env.db.reader().read(|conn| {
            let mut statement = conn
                .prepare("SELECT start_ts, end_ts FROM audio_chunks ORDER BY start_ts")
                .map_err(|_| DbError::Operation)?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(|_| DbError::Operation)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
        }))
        .expect("chunks")
}

fn fts_hits(env: &Env, query: &str) -> i64 {
    let query = query.to_owned();
    env.runtime
        .block_on(env.db.reader().read(move |conn| {
            conn.query_row(
                "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH ?1",
                [query],
                |row| row.get(0),
            )
            .map_err(|_| DbError::Operation)
        }))
        .expect("fts")
}

/// Lowercase words, punctuation removed.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn occurrences(haystack: &[String], needle: &[String]) -> usize {
    haystack.windows(needle.len()).filter(|window| *window == needle).count()
}

/// Word edit distance.
fn distance(a: &[String], b: &[String]) -> usize {
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut current = vec![i + 1; b.len() + 1];
        for (j, y) in b.iter().enumerate() {
            current[j + 1] =
                (previous[j + 1] + 1).min(current[j] + 1).min(previous[j] + usize::from(x != y));
        }
        previous = current;
    }
    previous[b.len()]
}

/// Separate places in `heard` where `needle` is stored with at most one
/// word inserted, dropped, or changed (overlapping finds count once).
fn near_matches(heard: &[String], needle: &[String]) -> Vec<usize> {
    let mut starts: Vec<usize> = Vec::new();
    for start in 0..heard.len() {
        let close = (needle.len().saturating_sub(1)..=needle.len() + 1).any(|len| {
            start + len <= heard.len() && distance(&heard[start..start + len], needle) <= 1
        });
        if close && starts.last().is_none_or(|last| start > last + needle.len()) {
            starts.push(start);
        }
    }
    starts
}

fn files(under: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(under).expect("read_dir").flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn silence(seconds: usize) -> Vec<f32> {
    vec![0.0; seconds * RATE]
}

/// The VAD eval's synthetic typing (40 s), repeated to `seconds`.
fn keyboard(seconds: usize) -> Vec<f32> {
    let typing = fixture("keyboard_only");
    typing.iter().copied().cycle().take(seconds * RATE).collect()
}

// ------------------------------------------------- item 3: hallucinations --

#[test]
#[ignore = "needs evals/vad and evals/stt models and fixtures"]
fn a_minute_of_silence_or_typing_stores_no_transcript() {
    let stt = whisper();
    for (name, audio) in [("silence", silence(60)), ("keyboard", keyboard(60))] {
        // Through the whole pipeline: VAD, chunker, Whisper, guards, store.
        let env = Env::new(GatePolicy::recording(AudioMode::Always));
        let pipeline = run(&env, stt.clone(), &audio);
        let stored = transcripts(&env);
        println!(
            "{name}, pipeline: {} chunks stored, {} transcribed, {} segments stored",
            chunks(&env).len(),
            count(&pipeline.stats().transcribed),
            stored.len()
        );
        assert_eq!(stored.len(), 0, "{name}: no transcript segments");

        // Whisper itself, past the VAD: each 30 s as one chunk the VAD heard
        // nothing in, then the guards.
        let mut raw = 0;
        for (index, piece) in audio.chunks(30 * RATE).enumerate() {
            let chunk = AudioChunk16k {
                device: AudioDeviceId::from_uid("stt-real-test"),
                kind: DeviceKind::Mic,
                start_ts: 1_700_000_000_000 + i64::try_from(index).expect("index") * 30_000,
                samples: Arc::from(piece),
                speech_ms: 0,
                speech_spans: Arc::from(Vec::new()),
                meeting: None,
            };
            let segments = stt
                .transcribe(
                    &chunk,
                    &SttOptions::default(),
                    Instant::now() + Duration::from_secs(120),
                )
                .expect("transcribe");
            raw += segments.len();
            let (kept, counts) = guard_segments(segments, &chunk.speech_spans);
            println!(
                "{name}, Whisper on 30 s piece {index}: {} raw segments, {} kept after the guards ({counts:?})",
                kept.len() + usize::try_from(counts.low_confidence + counts.stock_phrase + counts.non_speech).expect("count"),
                kept.len()
            );
            assert_eq!(kept.len(), 0, "{name}: the guards leave nothing");
        }
        println!("{name}: {raw} raw Whisper segments in total, 0 kept");
    }
}

// ------------------------------------------------ item 4: overlap dedupe --

#[test]
#[ignore = "needs evals/vad and evals/stt models and fixtures"]
fn a_clause_across_the_30_second_cut_is_stored_once() {
    let audio = clip("boundary");
    let reference = std::fs::read_to_string(stt_cache().join("fixtures/pipeline/boundary.txt"))
        .expect("boundary.txt");
    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    let pipeline = run(&env, whisper(), &audio);

    let stored_chunks = chunks(&env);
    println!(
        "chunks (ms from the first): {:?}",
        stored_chunks
            .iter()
            .map(|(start, end)| (start - stored_chunks[0].0, end - stored_chunks[0].0))
            .collect::<Vec<_>>()
    );
    assert!(stored_chunks.len() >= 2, "the clip is cut");
    let (first_start, first_end) = stored_chunks[0];
    assert_eq!(first_end - first_start, 30_000, "the first chunk is cut at 30 s, mid-speech");
    assert!(stored_chunks[1].0 < first_end, "the next chunk overlaps the cut");

    let stored = transcripts(&env);
    let text = stored.iter().map(|row| row.2.as_str()).collect::<Vec<_>>().join(" ");
    println!("stored: {text}");
    println!("deduped words: {}", count(&pipeline.stats().deduped_words));
    let heard = words(&text);

    // The clause spoken across the cut: the one the second chunk's first
    // stored segment starts in.
    let clauses: Vec<Vec<String>> = reference
        .split(',')
        .map(|clause| words(clause.trim().trim_start_matches("then ").trim_start_matches("and ")))
        .filter(|clause| !clause.is_empty())
        .collect();
    let after_cut = stored
        .iter()
        .find(|row| row.0 >= first_end - 1_000)
        .map(|row| words(&row.2))
        .expect("a segment after the cut");
    let across = clauses
        .iter()
        .find(|clause| occurrences(clause, &after_cut[..2]) > 0)
        .expect("the cut falls inside a clause");
    println!("clause across the cut: {:?}", across.join(" "));

    // It is stored once. The cut may clip one word at the end of the first
    // chunk ("beta" heard as "base"), so one misheard word is allowed.
    let starts = near_matches(&heard, across);
    println!("stored near {starts:?} (word positions)");
    assert_eq!(starts.len(), 1, "the clause across the cut is stored exactly once");
    // Every other clause is stored once, word for word.
    for clause in clauses.iter().filter(|clause| *clause != across) {
        assert_eq!(occurrences(&heard, clause), 1, "stored once: {}", clause.join(" "));
    }
    // No word run from the overlap is stored twice anywhere.
    for window in heard.windows(3) {
        let reference_words = words(&reference);
        assert!(
            occurrences(&heard, window) <= occurrences(&reference_words, window).max(1),
            "repeated: {}",
            window.join(" ")
        );
    }
}

// ------------------------------------------------ item 5: spoken secrets --

#[test]
#[ignore = "needs evals/vad and evals/stt models and fixtures"]
fn spoken_card_numbers_and_codes_are_redacted_before_they_are_stored() {
    let mut audio = clip("secret_card");
    audio.extend(silence(2));
    audio.extend(clip("secret_code"));
    audio.extend(silence(1));
    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    run(&env, whisper(), &audio);

    let stored = transcripts(&env);
    for row in &stored {
        println!("stored: {:?} (redactions {})", row.2, row.3);
    }
    let text = stored.iter().map(|row| row.2.as_str()).collect::<Vec<_>>().join(" ");
    assert!(text.contains("[REDACTED:CREDITCARD]"), "card redacted: {text}");
    assert!(text.contains("[REDACTED:OTPCODE]"), "code redacted: {text}");
    assert!(stored.iter().map(|row| row.3).sum::<i64>() >= 2);

    // Not in the decrypted text in any spelling...
    let squashed: String =
        text.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect();
    for needle in ["4111", "482913", "oneoneoneone", "fouroneoneone", "foureighttwonine"] {
        assert!(!squashed.contains(needle), "{needle} in the stored text");
    }
    // ...nor in the search index...
    for query in ["4111", "482913", "\"four one one one\""] {
        assert_eq!(fts_hits(&env, query), 0, "{query} is searchable");
    }
    // ...nor anywhere in the raw bytes of the data directory: the database,
    // its WAL and shared memory, and the sealed audio.
    let mut paths = Vec::new();
    files(&env.data, &mut paths);
    let names: Vec<String> = paths
        .iter()
        .filter_map(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()))
        .collect();
    println!("raw files checked: {names:?}");
    assert!(names.iter().any(|name| name.ends_with("-wal")), "the WAL is checked too");
    for path in &paths {
        let bytes = std::fs::read(path).expect("read");
        for needle in [&b"4111"[..], b"482913"] {
            assert!(
                !bytes.windows(needle.len()).any(|window| window == needle),
                "{} holds {}",
                path.display(),
                String::from_utf8_lossy(needle)
            );
        }
    }
}

// ------------------------------------------------- item 7: Parakeet fallback --

#[test]
#[ignore = "needs evals/stt models and fixtures"]
fn parakeet_without_its_model_falls_back_to_whisper_with_a_health_reason() {
    // A store with Whisper installed and Parakeet not.
    let store = stt_cache().join("store-whisper-only");
    let _ = verified(&store, MODEL);
    let open =
        |id: &str| crate::verified_stt::open_installed(&store, id).ok_or(ModelError::NotInstalled);
    let settings = AudioSettings { stt_engine: SttChoice::Parakeet, ..AudioSettings::default() };
    let selection = select_stt(&settings, &open, &EngineConfigs::default()).expect("an engine");
    assert_eq!(selection.fallback, Some(SttFallback::ParakeetNotInstalled));
    assert_eq!(selection.engine.name(), "whisper");
    assert_eq!(selection.engine.model_id(), MODEL);

    // The reason reaches the health report as the supervisor builds it.
    let report = HealthReport::from_observation(HealthObservation {
        state: HealthState::Running,
        reasons: selection.health_reasons(),
        last_frame_persisted_at: None,
        last_trigger_at: None,
        progress_stale: false,
        metrics: MetricsSnapshot::default(),
        disk_free_bytes: None,
        db_ok: true,
        permissions: Permissions { screen_recording: true, accessibility: true },
        recovery: None,
    });
    assert_eq!(report.reasons, vec![HealthReason::SttFallback]);

    // And Whisper really transcribes.
    let env = Env::new(GatePolicy::recording(AudioMode::Always));
    run(&env, selection.engine.clone(), &clip("secret_code"));
    let stored = transcripts(&env);
    println!("fallback engine stored: {:?}", stored.iter().map(|row| &row.2).collect::<Vec<_>>());
    assert!(!stored.is_empty(), "the fallback engine transcribed the clip");
}

// ------------------------------------- the deadline inside whisper.cpp --

fn as_chunk(samples: &[f32]) -> AudioChunk16k {
    AudioChunk16k {
        device: AudioDeviceId::from_uid("stt-real-test"),
        kind: DeviceKind::Mic,
        start_ts: 1_700_000_000_000,
        samples: Arc::from(samples),
        speech_ms: u64::try_from(samples.len() / 16).expect("ms"),
        speech_spans: Arc::from(Vec::new()),
        meeting: None,
    }
}

/// Regression test for the whisper-rs 0.16.0 trampoline (see `whisper.rs`):
/// the abort callback must read this engine's own deadline. With the bug,
/// a far deadline aborted at random and an expired one was not reported as
/// a timeout.
#[test]
#[ignore = "needs evals/stt models and fixtures"]
fn the_abort_callback_reads_the_real_deadline() {
    let stt = whisper();
    let options = SttOptions::default();
    let speech = clip("boundary");
    let thirty = as_chunk(&speech[..30 * RATE]);

    // Already expired: refused before whisper.cpp runs.
    let error = stt.transcribe(&thirty, &options, Instant::now()).expect_err("expired");
    assert!(matches!(error, crate::AudioError::Timeout), "{error:?}");

    // 300 ms on 30 s of speech: stopped mid-decode, long before it would end.
    let started = Instant::now();
    let error = stt
        .transcribe(&thirty, &options, Instant::now() + Duration::from_millis(300))
        .expect_err("short deadline");
    let elapsed = started.elapsed();
    println!("300 ms deadline on 30 s of speech: {error:?} after {elapsed:?}");
    assert!(matches!(error, crate::AudioError::Timeout), "{error:?}");
    assert!(elapsed < Duration::from_secs(2), "interrupted, not run to the end: {elapsed:?}");
    assert!(stt.deadline_fired(), "stopped by this engine's own deadline");

    // A far deadline never aborts.
    let short = as_chunk(&clip("secret_card"));
    for run in 0..40 {
        let segments = stt
            .transcribe(&short, &options, Instant::now() + Duration::from_secs(120))
            .unwrap_or_else(|error| panic!("run {run}: {error:?}"));
        assert!(!segments.is_empty(), "run {run}");
        assert!(!stt.deadline_fired(), "run {run}: no abort before the deadline");
    }
}
