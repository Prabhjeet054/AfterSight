//! Testing prompt 14, item 6: the Phase 0 capture budgets under full ML
//! load. The real capture pipeline (mock screen and text sources, real
//! scrubbing, JPEG, ASM1 encryption, `DbWriter`, `SQLCipher`) runs while the
//! governor's pools are busy: `whisper-small` transcribing real speech
//! back to back on the STT pool (Metal plus one CPU thread, so one core is
//! left in the `max_ml_cores = 2` budget), and CPU-bound stand-ins on the
//! diarization and embedding pools taking turns on the other core (the
//! embedding engine arrives in Prompt 15). Every ML job holds a governor
//! permit, and capture latency feeds the governor, as in the daemon.
//!
//! Measured here: capture-to-searchable (trigger pushed to the frame
//! returned by search), p95 < 5 s. The `InsertFrame` budget (p99 < 50 ms
//! while retention runs) is the Phase 0 test itself, `just perf-budget`, run
//! in a second process while this load is held: set
//! `AFTERSIGHT_ML_LOAD_HOLD_SECS` and start it once this test prints
//! `ml-load: ready`. The `eval` profile is release optimisation with debug
//! assertions, which the test model key needs:
//!
//! ```sh
//! cargo test --profile eval -p aftersight-daemon --lib ml_load_tests -- --ignored --nocapture
//! ```

#[path = "../../aftersight-audio/examples/support/verified_stt.rs"]
mod verified_stt;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::wav::Wav;
use aftersight_audio::{
    AudioChunk16k, AudioDeviceId, DeviceKind, EngineConfigs, SttEngine, SttOptions, WhisperEngine,
};
use aftersight_capture::{
    AxSnapshot, DbMediaSealer, DbWriterSink, MockOcr, MockScreen, MockSystem, MockText, Pipeline,
    PipelineConfig, PipelineParts, TextBlock, Trigger, TriggerKind,
};
use aftersight_config::Settings;
use aftersight_core::{Clock, Metrics, SystemClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, NopMediaCleanup, SearchQuery, WriterSecrets, DEFAULT_READER_COUNT};
use aftersight_governor::{
    Cost, FixedInputs, Governor, GovernorConfig, GovernorSources, MlPool, WorkClass,
};

const PROBES: usize = 40;

fn percentile(samples: &[Duration], pct: usize) -> Duration {
    let mut sorted = samples.to_vec();
    sorted.sort();
    let rank = (sorted.len() * pct).div_ceil(100).max(1);
    sorted[rank - 1]
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

/// 30 s of real speech: the boundary fixture, looped.
fn speech_chunk() -> AudioChunk16k {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../evals/stt/.cache/fixtures/pipeline/boundary.wav");
    let wav = Wav::parse(&std::fs::read(&path).expect("run evals/stt/fixtures.py pipeline"))
        .expect("wav");
    let samples: Vec<f32> = wav.samples.iter().copied().cycle().take(16_000 * 30).collect();
    AudioChunk16k {
        device: AudioDeviceId::from_uid("ml-load"),
        kind: DeviceKind::Mic,
        start_ts: 1_700_000_000_000,
        samples: Arc::from(samples),
        speech_ms: 30_000,
        speech_spans: Arc::from(vec![(0_u32, 30_000_u32)]),
        meeting: None,
    }
}

/// CPU work in `slices` of about 50 ms, under a permit for `class`, yielding
/// when told: the shape of a diarization or embedding batch.
fn burn(governor: &Governor, class: WorkClass, stop: &AtomicBool, slices: &AtomicU64) {
    while !stop.load(Ordering::SeqCst) {
        let Some(permit) =
            governor.acquire_until(class, Cost::ONE, Instant::now() + Duration::from_millis(100))
        else {
            continue;
        };
        loop {
            let started = Instant::now();
            let mut x = 0x9e37_79b9_7f4a_7c15_u64;
            while started.elapsed() < Duration::from_millis(50) {
                for _ in 0..1_000 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                }
            }
            std::hint::black_box(x);
            slices.fetch_add(1, Ordering::Relaxed);
            if permit.should_yield() || stop.load(Ordering::SeqCst) {
                break;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)] // One scenario; report arithmetic.
#[ignore = "needs evals/stt models and fixtures; run in release"]
async fn item6_phase0_capture_budgets_hold_under_full_ml_load() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path().join("data");
    let media = dir.path().join("media");
    std::fs::create_dir_all(&data).expect("data");
    std::fs::create_dir_all(&media).expect("media");
    let master = MasterKey::generate().expect("rng");
    let secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("key"),
        audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("key"),
        audit_key: derive_key(&master, KeyClass::Audit, b"").expect("key"),
    };
    let db = CaptureDb::open(
        &data,
        &derive_key(&master, KeyClass::Db, b"").expect("key"),
        secrets,
        Arc::new(NopMediaCleanup),
        "0.1.0-test",
        &SystemClock,
        Arc::new(Metrics::new()),
        DEFAULT_READER_COUNT,
    )
    .expect("open");

    // The governor, fed by the capture pipeline's own metrics. On mains
    // power at nominal temperature so the ML load is not shed for power;
    // capture latency still sheds as in the daemon.
    let capture_metrics = Arc::new(Metrics::new());
    let inputs = Arc::new(FixedInputs::new());
    let governor = Governor::new(
        GovernorConfig::default(),
        GovernorSources::fixed(&inputs),
        Arc::clone(&capture_metrics),
    );
    governor.poll_now();
    let poller = governor.start().expect("poller");

    // ---- Full ML load ----
    let store = verified_stt::store_dir();
    let model = verified_stt::open_installed(&store, "whisper-small")
        .expect("whisper-small installed: python3 -I evals/stt/fetch_models.py whisper-small");
    let configs = EngineConfigs::default().capped(1);
    let whisper = Arc::new(WhisperEngine::new(model, configs.whisper.clone()).expect("whisper"));
    whisper.warm().expect("load whisper-small");
    let chunk = speech_chunk();
    let stop = Arc::new(AtomicBool::new(false));
    let transcribed = Arc::new(AtomicU64::new(0));
    let stt_busy = Arc::new(AtomicU64::new(0));
    let diarize_slices = Arc::new(AtomicU64::new(0));
    let embed_slices = Arc::new(AtomicU64::new(0));
    let stt_job = {
        let (governor, stop, done, busy) = (
            Arc::clone(&governor),
            Arc::clone(&stop),
            Arc::clone(&transcribed),
            Arc::clone(&stt_busy),
        );
        let engine = Arc::clone(&whisper);
        governor
            .clone()
            .spawn_on(MlPool::Stt, move || {
                while !stop.load(Ordering::SeqCst) {
                    let Some(permit) = governor.acquire_until(
                        WorkClass::Stt,
                        Cost::cores(engine.cores()),
                        Instant::now() + Duration::from_millis(100),
                    ) else {
                        continue;
                    };
                    let started = Instant::now();
                    let _ = engine.transcribe(
                        &chunk,
                        &SttOptions::default(),
                        Instant::now() + Duration::from_secs(120),
                    );
                    drop(permit);
                    busy.fetch_add(
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                    done.fetch_add(1, Ordering::Relaxed);
                }
            })
            .expect("stt pool")
    };
    let burners: Vec<_> = [
        (MlPool::Diarize, WorkClass::Diarize, &diarize_slices),
        (MlPool::Embed, WorkClass::Embed, &embed_slices),
    ]
    .into_iter()
    .map(|(pool, class, slices)| {
        let (governor, stop, slices) =
            (Arc::clone(&governor), Arc::clone(&stop), Arc::clone(slices));
        governor
            .clone()
            .spawn_on(pool, move || burn(&governor, class, &stop, &slices))
            .expect("pool")
    })
    .collect();
    // Let the load settle: the first transcription is under way.
    tokio::time::sleep(Duration::from_secs(3)).await;

    // ---- Governor watch: highest shed level and cores in use ----
    let most_shed = Arc::new(AtomicU8::new(0));
    let core_samples = Arc::new(std::sync::Mutex::new(Vec::new()));
    let watch_task = {
        let (governor, stop, most_shed, core_samples) = (
            Arc::clone(&governor),
            Arc::clone(&stop),
            Arc::clone(&most_shed),
            Arc::clone(&core_samples),
        );
        tokio::spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                let state = governor.state();
                most_shed.fetch_max(state.shed_level, Ordering::Relaxed);
                core_samples.lock().expect("lock").push(state.cores_in_use);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
    };

    // ---- Capture to searchable ----
    let snapshot = |word: &str| AxSnapshot {
        bundle_id: "com.example.notes".to_owned(),
        app_name: "Notes".to_owned(),
        window_title: Some("Load test".to_owned()),
        url: None,
        text_nodes: vec![format!("meeting notes {word} for the quarterly review")],
        contains_secure_field: false,
        is_private_window: false,
        truncated: false,
    };
    let text = Arc::new(MockText::new(snapshot("warmup")));
    let screen = Arc::new(MockScreen::new(1, 1_920, 1_080, 10));
    let mut config = PipelineConfig::from_settings(&Settings::default());
    config.min_interval_ms = 0;
    let pipeline = Pipeline::start(PipelineParts {
        screen: Arc::clone(&screen) as Arc<dyn aftersight_capture::ScreenSource>,
        text: Arc::clone(&text) as Arc<dyn aftersight_capture::TextSource>,
        ocr: Arc::new(MockOcr::new(Vec::<TextBlock>::new(), Duration::ZERO)),
        system: Arc::new(MockSystem::new()),
        sink: Arc::new(DbWriterSink::new(db.writer().clone())),
        sealer: Arc::new(DbMediaSealer::new(db.writer().clone(), &media)),
        config,
        metrics: Arc::clone(&capture_metrics),
    });
    let hold = std::env::var("AFTERSIGHT_ML_LOAD_HOLD_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(Duration::ZERO, Duration::from_secs);
    eprintln!("ml-load: ready (holding the load for at least {hold:?})");
    let holding = Instant::now();
    let mut searchable = Vec::new();
    let mut probe = 0;
    while probe < PROBES || holding.elapsed() < hold {
        let word = format!("mlprobe{probe:03}x");
        text.set_snapshot(snapshot(&word));
        screen.set_fill(u8::try_from(20 + probe * 5 % 200).unwrap_or(7));
        let pushed = Instant::now();
        pipeline.push(Trigger::all(TriggerKind::WindowFocus, SystemClock.now_ms()));
        loop {
            let page = db.reader().search(SearchQuery::new(&word)).await.expect("search");
            if !page.hits.is_empty() {
                searchable.push(pushed.elapsed());
                break;
            }
            assert!(pushed.elapsed() < Duration::from_secs(30), "{word} never searchable");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Phase 0 spacing: a capture every 1.5 s at most.
        tokio::time::sleep(Duration::from_millis(1_500).saturating_sub(pushed.elapsed())).await;
        probe += 1;
    }

    // ---- Stop and report ----
    stop.store(true, Ordering::SeqCst);
    watch_task.await.expect("watch");
    stt_job.join();
    for job in burners {
        job.join();
    }
    drop(poller);
    drop(pipeline);

    let p95 = percentile(&searchable, 95);
    let p50 = percentile(&searchable, 50);
    let runs = transcribed.load(Ordering::Relaxed);
    let cores = core_samples.lock().expect("lock").clone();
    let busy_share = cores.iter().filter(|used| **used >= 2).count() * 100 / cores.len().max(1);
    let max = searchable.iter().copied().max().unwrap_or_default();
    eprintln!(
        "ml-load: whisper-small transcriptions={runs} (30 s chunks, mean {:.0} ms each), \
         diarize slices={} embed slices={}, cores_in_use>=2 in {busy_share}% of samples, \
         highest shed level={}",
        stt_busy.load(Ordering::Relaxed) as f64 / runs.max(1) as f64,
        diarize_slices.load(Ordering::Relaxed),
        embed_slices.load(Ordering::Relaxed),
        most_shed.load(Ordering::Relaxed),
    );
    eprintln!(
        "ml-load: capture-to-searchable n={} p50={:.1} ms p95={:.1} ms max={:.1} ms; \
         governor capture p95={:?} ms",
        searchable.len(),
        ms(p50),
        ms(p95),
        ms(max),
        governor.state().capture_p95_ms,
    );
    assert!(runs >= 2, "the STT load did not run: {runs}");
    assert!(
        diarize_slices.load(Ordering::Relaxed) > 0 && embed_slices.load(Ordering::Relaxed) > 0,
        "every pool carried load"
    );
    assert!(p95 < Duration::from_secs(5), "capture-to-searchable p95 {p95:?}");
}
