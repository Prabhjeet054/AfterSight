//! Testing 17 item 5: hybrid search over 1,000,000 synthetic chunks.
//!
//! Run with
//! `cargo test --profile eval -p aftersight-db --lib testing17 -- --ignored --nocapture`.
//! `T17_CHUNKS` sets a smaller size for a quick look. The database side is
//! measured here, with a precomputed query vector; the embedder's share is
//! measured in `aftersight-embed` (`testing17`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::{AppId, SegmentId};

use crate::index_sql::MAX_CHUNKS_PER_WRITE;
use crate::index_tests::HOUR;
use crate::{
    ChunkBatch, FrameWrite, HitSource, HybridQuery, IndexSource, NewChunk, QueryVector, SearchMode,
    SearchSources, TextSource, WriteError, MAX_VECTORS_PER_WRITE,
};

const MODEL: &str = "model-a";
const DIM: usize = 384;
const DAY: i64 = 24 * HOUR;
/// 2026-01-01: a year of history ends here.
const START: i64 = 1_767_225_600_000;
const CLUSTERS: u64 = 512;

/// A query filter applied to each timed search.
type Shape = Box<dyn Fn(HybridQuery) -> HybridQuery>;

const WORDS: [&str; 48] = [
    "invoice",
    "billing",
    "release",
    "deploy",
    "staging",
    "review",
    "design",
    "budget",
    "hiring",
    "offsite",
    "latency",
    "search",
    "index",
    "vector",
    "keyboard",
    "calendar",
    "standup",
    "roadmap",
    "pricing",
    "customer",
    "churn",
    "contract",
    "renewal",
    "security",
    "audit",
    "migration",
    "database",
    "backup",
    "rollback",
    "incident",
    "oncall",
    "metrics",
    "dashboard",
    "export",
    "onboarding",
    "tutorial",
    "feedback",
    "survey",
    "travel",
    "hotel",
    "flight",
    "receipt",
    "expense",
    "laptop",
    "monitor",
    "printer",
    "network",
    "password",
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    #[allow(clippy::cast_precision_loss)] // 24 bits
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1_u64 << 24) as f32 - 0.5
    }
}

/// A unit vector near one of [`CLUSTERS`] centres, so neighbours are not
/// uniform noise.
fn clustered(rng: &mut Rng, centres: &[Vec<f32>]) -> Vec<f32> {
    let centre = &centres[usize::try_from(rng.next() % CLUSTERS).unwrap_or(0)];
    let mut v: Vec<f32> = centre.iter().map(|c| c + 0.35 * rng.unit()).collect();
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    for x in &mut v {
        *x /= norm;
    }
    v
}

/// Words of a 20,000-word vocabulary with Zipf frequencies (exponent
/// 1.05), as natural text has; [`WORDS`] sit at ranks 40 to 1,450, so a
/// query word is in about 0.5–4% of frames.
struct Vocabulary {
    cumulative: Vec<f64>,
}

const VOCABULARY: usize = 20_000;

impl Vocabulary {
    fn new() -> Self {
        let mut total = 0.0;
        let cumulative = (1..=VOCABULARY)
            .map(|rank| {
                #[allow(clippy::cast_precision_loss)] // ranks < 2^24
                let weight = 1.0 / (rank as f64).powf(1.05);
                total += weight;
                total
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|c| c / total)
            .collect();
        Self { cumulative }
    }

    fn word(&self, rng: &mut Rng) -> String {
        #[allow(clippy::cast_precision_loss)] // 53 bits
        let u = (rng.next() >> 11) as f64 / (1_u64 << 53) as f64;
        let rank = self.cumulative.partition_point(|c| *c < u);
        match (rank >= 40)
            .then(|| (rank - 40) / 30)
            .filter(|i| (rank - 40) % 30 == 0 && *i < WORDS.len())
        {
            Some(i) => WORDS[i].to_owned(),
            None => ["w", &rank.to_string()].concat(),
        }
    }

    fn text(&self, rng: &mut Rng) -> String {
        (0..24).map(|_| self.word(rng)).collect::<Vec<_>>().join(" ")
    }
}

fn chunks_target() -> usize {
    std::env::var("T17_CHUNKS").ok().and_then(|v| v.parse().ok()).unwrap_or(1_000_000)
}

fn percentile(samples: &mut [Duration], p: usize) -> f64 {
    samples.sort_unstable();
    samples[(samples.len() * p / 100).min(samples.len() - 1)].as_secs_f64() * 1e3
}

struct Built {
    dir: tempfile::TempDir,
    db: Arc<crate::CaptureDb>,
    centres: Vec<Vec<f32>>,
    rng: Rng,
}

/// Opens a database with four readers.
fn open_db(dir: &std::path::Path) -> crate::CaptureDb {
    use aftersight_crypto::{derive_key, KeyClass, MasterKey};
    let master = MasterKey::generate().expect("os rng");
    let key = |class| derive_key(&master, class, b"").expect("key class");
    crate::CaptureDb::open(
        dir,
        &key(KeyClass::Db),
        crate::WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        Arc::new(crate::NopMediaCleanup),
        "0.2.0-testing17",
        &aftersight_core::TestClock::new(START),
        Arc::new(aftersight_core::Metrics::new()),
        4,
    )
    .expect("open")
}

#[allow(clippy::too_many_lines, clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
async fn build(target: usize) -> Built {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_db(dir.path());
    let db = Arc::new(db);
    let apps: Vec<AppId> = {
        let mut apps = Vec::new();
        for (bundle, name) in [
            ("com.example.notes", "Notes"),
            ("com.example.mail", "Mail"),
            ("com.example.chat", "Chat"),
        ] {
            apps.push(db.writer().upsert_app(bundle, name).await.expect("app"));
        }
        apps
    };
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let vocabulary = Vocabulary::new();
    let centres: Vec<Vec<f32>> = (0..CLUSTERS)
        .map(|_| {
            let v: Vec<f32> = (0..DIM).map(|_| rng.unit()).collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.into_iter().map(|x| x / norm).collect()
        })
        .collect();
    // A year of history, evenly spaced.
    let step = (365 * DAY) / target as i64;

    // Frames, chunks and vectors in blocks of MAX_CHUNKS_PER_WRITE.
    let started = Instant::now();
    let mut segments: Vec<(i64, SegmentId)> = Vec::new();
    let mut done = 0_usize;
    let mut next_chunk = 1_i64;
    while done < target {
        let block = MAX_CHUNKS_PER_WRITE.min(target - done);
        let mut pending = Vec::with_capacity(block);
        let mut rows = Vec::with_capacity(block);
        for i in 0..block {
            let ts = START + (done + i) as i64 * step;
            let hour = ts - ts.rem_euclid(HOUR);
            let segment = if let Some((_, segment)) = segments.last().filter(|(h, _)| *h == hour) {
                *segment
            } else {
                let segment = db.writer().segment_for(ts).await.expect("segment");
                segments.push((hour, segment));
                segment
            };
            let body = vocabulary.text(&mut rng);
            let write = FrameWrite {
                id: None,
                ts,
                segment_id: segment,
                monitor_id: 1,
                app_id: apps[(done + i) % apps.len()],
                window_title: Some("Plan".to_owned()),
                url: None,
                media_path: None,
                phash: None,
                text_source: TextSource::Ax,
                redaction_count: 0,
                text: body.clone(),
            };
            loop {
                match db.writer().try_insert_frame(write.clone()) {
                    Ok(reply) => {
                        pending.push(reply);
                        break;
                    }
                    Err(WriteError::Backpressure) => {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    Err(error) => panic!("{error}"),
                }
            }
            rows.push((ts, body));
        }
        let mut chunks = Vec::with_capacity(block);
        for (reply, (ts, body)) in pending.into_iter().zip(rows) {
            let id = reply.await.expect("reply").expect("frame").as_raw();
            chunks.push(NewChunk {
                source: IndexSource::Frame,
                ts,
                text: ["Notes — Plan\n", &body].concat(),
                token_count: 40,
                members: vec![id],
                join: None,
            });
        }
        db.writer()
            .index_chunks(ChunkBatch { chunks, frames_done: None, transcripts_done: None })
            .await
            .expect("chunks");
        let vectors: Vec<(i64, Vec<f32>)> =
            (0..block as i64).map(|i| (next_chunk + i, clustered(&mut rng, &centres))).collect();
        let mut writes = Vec::new();
        for part in vectors.chunks(MAX_VECTORS_PER_WRITE) {
            let vector_writer = db.writer().clone();
            let part = part.to_vec();
            writes.push(tokio::spawn(async move {
                vector_writer.index_vectors(MODEL, part, START, 2_000_000).await
            }));
        }
        for write in writes {
            let outcome = write.await.expect("join").expect("vectors");
            assert_eq!(outcome.capped, 0);
        }
        next_chunk += block as i64;
        done += block;
        if done % 100_000 < MAX_CHUNKS_PER_WRITE {
            eprintln!("item5: {done} chunks in {:.0} s", started.elapsed().as_secs_f64());
        }
    }
    let state = db.reader().index_state().await.expect("state");
    assert_eq!(state.vectors, target as u64, "every chunk has a vector");
    eprintln!("item5: built {target} chunks in {:.0} s", started.elapsed().as_secs_f64());
    let size: u64 = std::fs::read_dir(dir.path())
        .expect("dir")
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .map(|meta| meta.len())
        .sum();
    eprintln!("item5: database files {} MB", size / 1_000_000);

    Built { dir, db, centres, rng }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "slow: builds a 1,000,000-chunk index (T17_CHUNKS to change)"]
#[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
async fn item5_hybrid_p95_on_a_million_chunks() {
    let target = chunks_target();
    let Built { dir: _dir, db, centres, mut rng } = build(target).await;
    // Queries: two to four words, a vector near a random cluster; unfiltered,
    // by app, by the last 7 days.
    let shapes: [(&str, Shape); 3] = [
        ("unfiltered", Box::new(|q| q)),
        ("app", Box::new(|q| HybridQuery { app: Some("Mail".to_owned()), ..q })),
        (
            "last 7 days",
            Box::new(|q| HybridQuery {
                from: Some(START + 358 * DAY),
                to: Some(START + 365 * DAY),
                ..q
            }),
        ),
    ];
    let mut all = Vec::new();
    for mode in [SearchMode::Keyword, SearchMode::Semantic, SearchMode::Hybrid] {
        for (label, shape) in &shapes {
            let mut samples = Vec::new();
            for round in 0..25 {
                let words = 2 + round % 3;
                let q: Vec<&str> = (0..words).map(|_| WORDS[(rng.next() % 48) as usize]).collect();
                let query = shape(HybridQuery {
                    mode: Some(mode),
                    sources: SearchSources::ALL,
                    limit: 20,
                    // Measured past the product's 2 s timeout, to record
                    // how long the search takes.
                    timeout: Some(Duration::from_secs(60)),
                    ..HybridQuery::new(q.join(" "))
                });
                let vector =
                    QueryVector { model: MODEL.to_owned(), vector: clustered(&mut rng, &centres) };
                let t = Instant::now();
                let page = db.reader().hybrid_search(query, Some(vector)).await.expect("search");
                let took = t.elapsed();
                if round >= 5 {
                    samples.push(took);
                }
                assert!(page.degraded.is_none());
                assert!(page.hits.iter().all(|hit| hit.source == HitSource::Frame));
            }
            let (p50, p95) = (percentile(&mut samples, 50), percentile(&mut samples, 95));
            eprintln!("item5: {} {label}: p50 {p50:.1} ms, p95 {p95:.1} ms", mode.as_str());
            if mode == SearchMode::Hybrid {
                all.push(p95);
            }
        }
    }
    let worst = all.iter().copied().fold(0.0, f64::max);
    eprintln!("item5: hybrid worst p95 {worst:.1} ms (database side; the embedder adds its own)");
    assert!(worst < 300.0, "hybrid p95 {worst:.1} ms");
}
