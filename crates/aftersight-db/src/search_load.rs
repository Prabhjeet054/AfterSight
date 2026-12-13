//! 50,000-frame search load. The generator is a pure function of the frame index.
//!
//! The redaction check is the ADR 0006 choice. The scrubber replaces the secret
//! before insert, the index stores `[REDACTED:APIKEY]`, and that label is what
//! search can find.

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::{AppId, FrameId, Metrics, SegmentId, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_scrub::{scrub, ScrubLevel};

use crate::rows::{FrameWrite, TextSource};
use crate::{CaptureDb, DbError, NopMediaCleanup, SearchQuery, WriteError, WriterSecrets};

type Pending =
    VecDeque<(i64, u32, Vec<String>, tokio::sync::oneshot::Receiver<Result<FrameId, DbError>>)>;

const COUNT: u32 = 50_000;
const APPS: u32 = 20;
const START_MS: i64 = 1_700_000_000_000;
const SPAN_MS: i64 = 30 * 24 * 60 * 60 * 1000;

struct Doc {
    id: i64,
    ts: i64,
    app: u32,
    tokens: Vec<String>,
}

fn ts_of(index: u32) -> i64 {
    START_MS + i64::from(index) * SPAN_MS / i64::from(COUNT)
}

fn tokens_of(index: u32) -> Vec<String> {
    let mut tokens = Vec::with_capacity(6);
    tokens.push(format!("common{}", index % 50));
    tokens.push(format!("solo{}", index % 1000));
    if index.is_multiple_of(17) {
        tokens.extend(["exact", "phrase", "alpha"].into_iter().map(str::to_owned));
    } else {
        tokens.push("filler".to_owned());
    }
    if index.is_multiple_of(23) {
        tokens.push("banned".to_owned());
    }
    if index.is_multiple_of(29) {
        tokens.push("prefixable".to_owned());
    }
    if index.is_multiple_of(31) {
        tokens.push("prefixother".to_owned());
    }
    tokens
}

fn has_token(tokens: &[String], want: &str) -> bool {
    tokens.iter().any(|token| token == want)
}

fn has_prefix(tokens: &[String], stem: &str) -> bool {
    tokens.iter().any(|token| token.starts_with(stem))
}

fn has_phrase(tokens: &[String], phrase: &[&str]) -> bool {
    tokens
        .windows(phrase.len())
        .any(|window| window.iter().zip(phrase).all(|(token, want)| token == want))
}

fn brute(docs: &[Doc], keep: impl Fn(&Doc) -> bool) -> BTreeSet<i64> {
    docs.iter().filter(|doc| keep(doc)).map(|doc| doc.id).collect()
}

fn planted_secret() -> String {
    concat!("zzqx", "91ab").to_owned()
}

struct Probe {
    q: String,
    from: Option<i64>,
    to: Option<i64>,
    app: Option<String>,
    limit: i64,
}

async fn collect(db: &CaptureDb, probe: &Probe) -> Vec<i64> {
    let mut cursor = None;
    let mut ids = Vec::new();
    for _ in 0..500 {
        let mut query = SearchQuery::new(probe.q.clone());
        query.limit = probe.limit;
        query.from = probe.from;
        query.to = probe.to;
        query.app = probe.app.clone();
        query.cursor = cursor;
        let page = db.reader().search(query).await.expect("search");
        for hit in &page.hits {
            ids.push(hit.frame_id.as_raw());
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => return ids,
        }
    }
    panic!("pagination did not finish");
}

fn assert_same(label: &str, found: &[i64], expected: &BTreeSet<i64>) {
    let mut unique = BTreeSet::new();
    for id in found {
        assert!(unique.insert(*id), "{label} duplicated {id}");
    }
    assert_eq!(&unique, expected, "{label} ids differ from the brute-force scan");
}

fn assert_clean(result: &Result<crate::SearchPage, DbError>) {
    if let Err(err) = result {
        let shown = err.to_string();
        let lower = shown.to_ascii_lowercase();
        assert!(!lower.contains("syntax"), "{shown}");
        assert!(!lower.contains("fts"), "{shown}");
        assert!(!lower.contains("sqlite"), "{shown}");
        assert_eq!(*err, DbError::Invalid, "{shown}");
    }
}

fn percentile(sorted: &[Duration], pct: usize) -> Duration {
    let rank = sorted.len().saturating_mul(pct).div_ceil(100).saturating_sub(1);
    sorted[rank]
}

async fn seed(db: &CaptureDb) -> (Vec<Doc>, FrameId) {
    let mut apps = Vec::with_capacity(usize::try_from(APPS).expect("apps"));
    for app in 0..APPS {
        let bundle = format!("com.example.app{app:02}");
        let name = format!("App{app:02}");
        let id = db.writer().upsert_app(&bundle, &name).await.expect("app");
        apps.push(id);
    }
    let segment = db.writer().insert_segment(START_MS, None, Some("load")).await.expect("segment");
    let docs = insert_frames(db, &apps, segment).await;
    let redacted = insert_redacted(db, apps[0], segment).await;
    (docs, redacted)
}

async fn insert_frames(db: &CaptureDb, apps: &[AppId], segment: SegmentId) -> Vec<Doc> {
    let writer = db.writer();
    let mut pending = VecDeque::new();
    let mut docs = Vec::with_capacity(usize::try_from(COUNT).expect("count"));
    for index in 0..COUNT {
        let tokens = tokens_of(index);
        let app = index % APPS;
        let ts = ts_of(index);
        let frame = frame_of(apps, segment, app, ts, tokens.join(" "), 0);
        loop {
            match writer.try_insert_frame(frame.clone()) {
                Ok(rx) => {
                    pending.push_back((ts, app, tokens, rx));
                    break;
                }
                Err(WriteError::Backpressure) => {
                    if pending.is_empty() {
                        tokio::task::yield_now().await;
                    } else {
                        finish_one(&mut pending, &mut docs).await;
                    }
                }
                Err(err) => panic!("enqueue {err:?}"),
            }
        }
        while pending.len() > 256 {
            finish_one(&mut pending, &mut docs).await;
        }
    }
    while !pending.is_empty() {
        finish_one(&mut pending, &mut docs).await;
    }
    docs
}

fn frame_of(
    apps: &[AppId],
    segment: SegmentId,
    app: u32,
    ts: i64,
    text: String,
    redaction_count: i64,
) -> FrameWrite {
    let index = usize::try_from(app).expect("app");
    FrameWrite {
        id: None,
        ts,
        segment_id: segment,
        monitor_id: 1,
        app_id: apps[index],
        window_title: Some(format!("Title{app:02}")),
        url: None,
        media_path: None,
        phash: None,
        text_source: TextSource::Ax,
        redaction_count,
        text,
    }
}

async fn finish_one(pending: &mut Pending, docs: &mut Vec<Doc>) {
    let (ts, app, tokens, rx) = pending.pop_front().expect("pending");
    let id = rx.await.expect("reply").expect("insert");
    docs.push(Doc { id: id.as_raw(), ts, app, tokens });
}

async fn insert_redacted(db: &CaptureDb, app: AppId, segment: SegmentId) -> FrameId {
    let secret = planted_secret();
    let raw = format!("dashboard api_key={secret} trailing");
    let scrubbed = scrub(&raw, ScrubLevel::Strict);
    assert!(scrubbed.text.contains("[REDACTED:APIKEY]"), "label missing");
    assert!(!scrubbed.text.contains(&secret), "secret survived scrubbing");
    let count = i64::try_from(scrubbed.redaction_count()).expect("count");
    let frame = FrameWrite {
        id: None,
        ts: ts_of(COUNT - 1) + 1,
        segment_id: segment,
        monitor_id: 1,
        app_id: app,
        window_title: Some("dashboard".to_owned()),
        url: None,
        media_path: None,
        phash: None,
        text_source: TextSource::Ax,
        redaction_count: count,
        text: scrubbed.text,
    };
    db.writer().try_insert_frame(frame).expect("queue").await.expect("reply").expect("redacted")
}

fn probe(q: &str, limit: i64) -> Probe {
    Probe { q: q.to_owned(), from: None, to: None, app: None, limit }
}

async fn check_queries(db: &CaptureDb, docs: &[Doc]) {
    let phrase = brute(docs, |doc| has_phrase(&doc.tokens, &["exact", "phrase", "alpha"]));
    let both =
        brute(docs, |doc| has_token(&doc.tokens, "common0") && has_token(&doc.tokens, "solo0"));
    let excluded =
        brute(docs, |doc| has_token(&doc.tokens, "common0") && !has_token(&doc.tokens, "banned"));
    let prefix = brute(docs, |doc| has_prefix(&doc.tokens, "pref"));
    let app_from = brute(docs, |doc| doc.app == 10 && has_token(&doc.tokens, "common0"));
    let from = ts_of(10_000);
    let to = ts_of(12_000);
    let ranged =
        brute(docs, |doc| doc.ts >= from && doc.ts <= to && has_token(&doc.tokens, "common0"));
    for (label, expected) in [
        ("phrase", &phrase),
        ("and", &both),
        ("exclude", &excluded),
        ("prefix", &prefix),
        ("app", &app_from),
        ("time", &ranged),
    ] {
        assert!(!expected.is_empty(), "{label} brute-force set is empty");
    }

    assert_same("phrase", &collect(db, &probe("\"exact phrase alpha\"", 200)).await, &phrase);
    assert_same("and", &collect(db, &probe("common0 solo0", 200)).await, &both);
    assert_same("exclude", &collect(db, &probe("common0 -banned", 200)).await, &excluded);
    assert_same("prefix", &collect(db, &probe("pref*", 200)).await, &prefix);
    let mut app_probe = probe("common0", 200);
    app_probe.app = Some("com.example.app10".to_owned());
    assert_same("app", &collect(db, &app_probe).await, &app_from);
    let mut time_probe = probe("common0", 200);
    time_probe.from = Some(from);
    time_probe.to = Some(to);
    assert_same("time", &collect(db, &time_probe).await, &ranged);

    let common = brute(docs, |doc| has_token(&doc.tokens, "common0"));
    let pages = collect(db, &probe("common0", 50)).await;
    assert!(pages.len() > 50, "expected more than one page");
    assert_same("pages", &pages, &common);
}

async fn check_redacted(db: &CaptureDb, redacted_id: FrameId) {
    let secret = planted_secret();
    let by_secret = collect(db, &probe(&secret, 50)).await;
    assert!(!by_secret.contains(&redacted_id.as_raw()), "secret value was searchable");
    assert_eq!(by_secret, Vec::<i64>::new());
    let by_label = collect(db, &probe("[REDACTED:APIKEY]", 50)).await;
    assert_eq!(by_label, vec![redacted_id.as_raw()]);
}

async fn check_hostile(db: &CaptureDb) {
    for query in ["NEAR(a b)", "text:foo", "\"unterminated", "*", "a OR b", "😀", "مرحبا"] {
        let result = db.reader().search(SearchQuery::new(query)).await;
        assert!(result.is_ok(), "{query} returned {result:?}");
    }
    let star = db.reader().search(SearchQuery::new("*")).await.expect("star");
    assert_eq!(star.hits.len(), 0);
    assert_clean(&db.reader().search(SearchQuery::new("!".repeat(10 * 1024))).await);
    let nul = db.reader().search(SearchQuery::new("a\0b")).await;
    assert_clean(&nul);
    assert_eq!(nul.expect_err("nul"), DbError::Invalid);
}

async fn check_latency(db: &CaptureDb) {
    db.reader().search(SearchQuery::new("common0")).await.expect("warmup");
    let mut samples = Vec::with_capacity(100);
    for index in 0..50 {
        for term in [format!("common{index}"), format!("solo{index}")] {
            let started = Instant::now();
            db.reader().search(SearchQuery::new(term)).await.expect("timed search");
            samples.push(started.elapsed());
        }
    }
    samples.sort();
    let p50 = percentile(&samples, 50);
    let p95 = percentile(&samples, 95);
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    eprintln!(
        "single-term search {profile}: n={} min={:?} p50={:?} p95={:?} max={:?}",
        samples.len(),
        samples[0],
        p50,
        p95,
        samples[samples.len() - 1]
    );
    assert!(p95 < Duration::from_millis(150), "{profile} p95 {p95:?}");
}

#[tokio::test]
async fn fifty_thousand_frames_match_a_brute_force_scan() {
    let dir = tempfile::tempdir().expect("tempdir");
    let metrics = Arc::new(Metrics::new());
    let master = MasterKey::generate().expect("os rng");
    let key = derive_key(&master, KeyClass::Db, b"").expect("phase 0 key class");
    let secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class"),
        audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("phase 1 key class"),
        audit_key: derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class"),
    };
    let db = CaptureDb::open(
        dir.path(),
        &key,
        secrets,
        Arc::new(NopMediaCleanup),
        "0.1.0-test",
        &TestClock::new(START_MS),
        metrics,
        4,
    )
    .expect("open");

    let started = Instant::now();
    let (docs, redacted_id) = seed(&db).await;
    eprintln!("seeded {} frames in {:?}", docs.len(), started.elapsed());
    assert_eq!(docs.len(), usize::try_from(COUNT).expect("count"));
    let first = ts_of(0);
    let last = ts_of(COUNT - 1);
    assert!(last - first >= SPAN_MS - (SPAN_MS / i64::from(COUNT)), "span is short of 30 days");
    assert_eq!(docs.iter().map(|doc| doc.app).collect::<BTreeSet<_>>().len(), 20);

    check_queries(&db, &docs).await;
    check_redacted(&db, redacted_id).await;
    check_hostile(&db).await;
    check_latency(&db).await;
}
