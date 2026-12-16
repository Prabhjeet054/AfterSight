//! The synthetic 30-day history of `evals/retrieval` as a capture database:
//! the hand-written documents of `corpus.json` inside deterministic filler.
//! Shared by `retrieval_eval` (aftersight-embed) and `chat_eval`
//! (aftersight-daemon).

#![allow(
    dead_code,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::too_many_lines
)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::{AudioChunkId, Metrics, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    AudioChunkWrite, CaptureDb, ChunkSpeakerWrite, ChunkTranscriptWrite, FrameWrite, HitSource,
    MeetingReason, MeetingStart, NopMediaCleanup, SpeakerRef, SpeakerSource, TextSource,
    TranscriptWrite, WriterSecrets,
};
use serde_json::Value;

/// The repository root.
pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A file of `evals/retrieval`.
pub fn load(name: &str) -> Value {
    let path = repo().join("evals/retrieval").join(name);
    serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json")
}

/// A string field.
pub fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_else(|| panic!("{key}")).to_owned()
}

pub const DAY: i64 = 86_400_000;
/// 2026-10-23 00:00 UTC: day 0 of the history.
pub const BASE: i64 = 20_750 * DAY;
pub const FILLER_FRAMES_PER_DAY: i64 = 100;
pub const DEVICE: &str = "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

pub fn at(day: i64, time: &str) -> i64 {
    let (hours, minutes) = time.split_once(':').expect("HH:MM");
    BASE + day * DAY
        + hours.parse::<i64>().expect("hours") * 3_600_000
        + minutes.parse::<i64>().expect("minutes") * 60_000
}

/// What each app shows around its content.
pub fn chrome(bundle: &str) -> &'static str {
    match bundle {
        "com.apple.mail" => "Inbox Flagged Sent Drafts Archive Reply Reply All Forward",
        "com.tinyspeck.slackmacgap" => "Channels Direct messages Threads Mentions Search Slack",
        "com.google.Chrome" => "Back Forward Reload New Tab Bookmarks",
        "com.microsoft.VSCode" => "EXPLORER OUTLINE TIMELINE src main.rs Cargo.toml",
        "com.apple.Terminal" => "zsh 120x40",
        "notion.id" => "Workspace Search Updates Settings Share Comments",
        "com.apple.iCal" => "Day Week Month Year Today",
        "com.linear" => "Inbox My issues Views Backlog Active",
        "com.figma.Desktop" => "Layers Assets Design Prototype Inspect",
        "com.apple.iWork.Numbers" => "Sheet 1 Table Chart Text Shape Format",
        "com.apple.MobileSMS" => "Messages iMessage Text Message",
        "com.apple.Notes" => "Folders Notes iCloud",
        _ => "",
    }
}

/// xorshift64*: deterministic filler.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

pub const THINGS: [&str; 18] = [
    "search indexer",
    "billing dashboard",
    "onboarding flow",
    "sync engine",
    "mobile settings",
    "export service",
    "auth middleware",
    "analytics pipeline",
    "notification service",
    "admin console",
    "pricing page",
    "feature flags",
    "release train",
    "test fixtures",
    "staging cluster",
    "invoice emails",
    "upgrade guide",
    "design system",
];
pub const PEOPLE: [&str; 8] = ["Alex", "Jordan", "Sam", "Kai", "Priya", "Tom", "Dev", "Lena"];
pub const CHANNELS: [&str; 6] = ["general", "eng", "product", "random", "support", "growth"];
pub const WEEKDAYS: [&str; 5] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday"];
pub const VENDORS: [&str; 6] = ["Amazon", "Uber", "Figma", "GitHub", "DigitalOcean", "Notion"];
pub const SITES: [&str; 5] = [
    "docs.rs",
    "developer.mozilla.org",
    "stackoverflow.com",
    "news.ycombinator.com",
    "youtube.com",
];
pub const LANGS: [&str; 4] = ["Rust", "TypeScript", "Python", "Go"];
pub const APPS: [(&str, &str); 9] = [
    ("Mail", "com.apple.mail"),
    ("Slack", "com.tinyspeck.slackmacgap"),
    ("Google Chrome", "com.google.Chrome"),
    ("Visual Studio Code", "com.microsoft.VSCode"),
    ("Terminal", "com.apple.Terminal"),
    ("Notion", "notion.id"),
    ("Calendar", "com.apple.iCal"),
    ("Linear", "com.linear"),
    ("Figma", "com.figma.Desktop"),
];

/// A filler frame: (app index, title, text).
pub fn filler_frame(rng: &mut Rng) -> (usize, String, String) {
    let app = rng.below(APPS.len());
    let thing = rng.pick(&THINGS);
    let other = rng.pick(&THINGS);
    let person = rng.pick(&PEOPLE);
    let n = 100 + rng.below(9_000);
    let (title, body) = match app {
        0 => match rng.below(3) {
            0 => (format!("{thing} weekly digest"), format!("Weekly digest: {n} updates about the {thing} and the {other}. Read more in the newsletter.")),
            1 => {
                let vendor = rng.pick(&VENDORS);
                (format!("Your receipt from {vendor}"), format!("Receipt from {vendor}. Order {n}. Total {}.{:02} USD. Thank you for your purchase.", n % 300, n % 100))
            }
            _ => (format!("Invitation: {thing} sync"), format!("{person} invited you to {thing} sync on {}. Accept Decline Maybe.", rng.pick(&WEEKDAYS))),
        },
        1 => {
            let channel = rng.pick(&CHANNELS);
            let line = match rng.below(6) {
                0 => format!("pushed the fix for the {thing}, can someone review?"),
                1 => format!("running {} minutes late to the {other} meeting", 5 + rng.below(20)),
                2 => "the build on main is green again".to_owned(),
                3 => format!("who owns the {thing} alerts?"),
                4 => format!("shipping the {thing} change behind a flag tomorrow"),
                _ => format!("thanks for the help with the {other} yesterday"),
            };
            (format!("#{channel}"), format!("#{channel} {person}: {line}"))
        }
        2 => {
            let site = rng.pick(&SITES);
            let lang = rng.pick(&LANGS);
            (site.to_owned(), format!("{site} how to configure the {thing} in {lang}, {n} views, answered. Related: {other} best practices."))
        }
        3 => (
            format!("{}.rs", thing.replace(' ', "_")),
            format!("fn update_{}(ctx: &Context, id: u64) -> Result<()> {{ let state = ctx.load(id)?; state.{}.refresh(); Ok(()) }}", thing.replace(' ', "_"), other.replace(' ', "_")),
        ),
        4 => (
            "zsh".to_owned(),
            format!("$ cargo test -p {} running {} tests test result: ok. {} passed; 0 failed", thing.replace(' ', "-"), n % 200, n % 200),
        ),
        5 => (
            format!("Notes: {thing}"),
            format!("Meeting notes {}: discussed the {thing} and the {other}. Owner {person}. Follow up next week.", rng.pick(&WEEKDAYS)),
        ),
        6 => (
            format!("{thing} sync"),
            format!("{thing} sync {} {}:00 to {}:30. Attendees {person}, {}.", rng.pick(&WEEKDAYS), 9 + n % 8, 9 + n % 8, rng.pick(&PEOPLE)),
        ),
        7 => (
            format!("ENG-{n}"),
            format!("ENG-{n} {thing}: flaky test in the {other} suite. Status in progress. Assignee {person}."),
        ),
        _ => (
            format!("{thing} v2"),
            format!("{thing} v2 frame, components, auto layout, {n} px grid, comments from {person}."),
        ),
    };
    (app, title, [chrome(APPS[app].1), " ", &body].concat())
}

pub const CHATTER: [&str; 10] = [
    "can everyone hear me okay",
    "let me share my screen",
    "sorry, you were on mute",
    "next slide please",
    "let's take that offline",
    "any other updates before we wrap",
    "I think the numbers look fine so far",
    "thanks everyone, talk tomorrow",
    "give me a second, my internet is slow",
    "I'll send the notes after this call",
];

pub struct Segment {
    pub doc: Option<String>,
    pub offset: i64,
    pub speaker: usize,
    pub text: String,
}

pub fn open(dir: &Path) -> CaptureDb {
    let master = MasterKey::generate().expect("os rng");
    let key = |class| derive_key(&master, class, b"").expect("key class");
    CaptureDb::open(
        dir,
        &key(KeyClass::Db),
        WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        Arc::new(NopMediaCleanup),
        "0.2.0-retrieval-eval",
        &TestClock::new(BASE),
        Arc::new(Metrics::new()),
        4,
    )
    .expect("open")
}

/// Inserts frames `(ts, bundle, app, title, text)`, queued together.
pub async fn insert_frames(
    db: &CaptureDb,
    frames: &[(i64, String, String, String, String)],
) -> Vec<i64> {
    let mut apps = HashMap::new();
    let mut segments = HashMap::new();
    let mut pending = Vec::new();
    for (ts, bundle, app, title, body) in frames {
        let app_id = match apps.get(bundle) {
            Some(id) => *id,
            None => {
                let id = db.writer().upsert_app(bundle, app).await.expect("app");
                apps.insert(bundle.clone(), id);
                id
            }
        };
        let hour = ts - ts.rem_euclid(3_600_000);
        let segment = match segments.get(&hour) {
            Some(segment) => *segment,
            None => {
                let segment = db.writer().segment_for(*ts).await.expect("segment");
                segments.insert(hour, segment);
                segment
            }
        };
        let write = FrameWrite {
            id: None,
            ts: *ts,
            segment_id: segment,
            monitor_id: 1,
            app_id,
            window_title: Some(title.clone()),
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
                Err(aftersight_db::WriteError::Backpressure) => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(error) => panic!("{error}"),
            }
        }
    }
    let mut ids = Vec::new();
    for reply in pending {
        ids.push(reply.await.expect("reply").expect("frame").as_raw());
    }
    ids
}

/// One meeting with its segments; returns the transcript ids in order.
pub async fn insert_meeting(
    db: &CaptureDb,
    index: i64,
    start: i64,
    app: &str,
    title: &str,
    speakers: usize,
    segments: &[Segment],
) -> Vec<i64> {
    let writer = db.writer();
    let device = writer.upsert_audio_device(DEVICE, "mic", start).await.expect("device");
    let meeting = writer
        .start_meeting(MeetingStart {
            app_bundle_id: Some(app.to_owned()),
            title: Some(title.to_owned()),
            started_at: start,
            reason: MeetingReason::App,
            consent_ack_id: None,
        })
        .await
        .expect("meeting");
    let end = start + segments.iter().map(|s| s.offset).max().unwrap_or(0) * 1_000 + 20_000;
    let hour = writer.open_audio_segment_key(start).await.expect("hour").segment_id;
    let chunk = writer
        .try_insert_audio_chunk(AudioChunkWrite {
            id: AudioChunkId::from_raw(index + 1),
            device_id: device,
            segment_id: hour,
            start_ts: start,
            end_ts: end,
            media_path: ["audio/eval/", &index.to_string(), ".asm"].concat(),
            vad_speech_ms: 10_000,
            meeting_id: Some(meeting.as_raw()),
            vad_spans: Vec::new(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("chunk");
    let speaker_writes = (1..=speakers)
        .map(|ordinal| ChunkSpeakerWrite {
            speaker: SpeakerRef::Scoped { scope: 10_000 + index, ordinal: ordinal as u32 },
            meeting: Some(meeting),
            source: SpeakerSource::Mic,
            is_self: false,
            remembered: false,
            embedding: None,
        })
        .collect();
    let writes = segments
        .iter()
        .map(|segment| TranscriptWrite {
            start_ts: start + segment.offset * 1_000,
            end_ts: start + segment.offset * 1_000 + 8_000,
            text: segment.text.clone(),
            avg_logprob: None,
            redaction_count: 0,
            speaker: Some(segment.speaker),
            speaker_confidence: Some(1.0),
        })
        .collect();
    let ids = writer
        .insert_transcript(ChunkTranscriptWrite {
            chunk,
            engine: "whisper",
            model_id: "whisper-small".into(),
            segments: writes,
            speakers: speaker_writes,
        })
        .await
        .expect("transcript");
    writer.end_meeting(meeting, end).await.expect("end");
    ids
}

/// Builds the history in `db`. Returns each frame's and transcript
/// segment's label: the corpus id, or `~title` / `~meeting` for filler.
pub async fn build(db: &CaptureDb) -> HashMap<(HitSource, i64), String> {
    let corpus = load("corpus.json");
    let mut docs: HashMap<(HitSource, i64), String> = HashMap::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);

    // Screen: the documents and filler, in time order.
    let mut frames: Vec<(i64, String, String, String, String, Option<String>)> = Vec::new();
    for doc in corpus["screen"].as_array().expect("screen") {
        let bundle = text(doc, "bundle");
        let body = [chrome(&bundle), " ", &text(doc, "text")].concat();
        frames.push((
            at(doc["day"].as_i64().expect("day"), &text(doc, "time")),
            bundle,
            text(doc, "app"),
            text(doc, "title"),
            body,
            Some(text(doc, "id")),
        ));
    }
    for day in 0..30 {
        for _ in 0..FILLER_FRAMES_PER_DAY {
            let ts = BASE + day * DAY + 8 * 3_600_000 + rng.below(11 * 3_600) as i64 * 1_000 + 500;
            let (app, title, body) = filler_frame(&mut rng);
            frames.push((ts, APPS[app].1.to_owned(), APPS[app].0.to_owned(), title, body, None));
        }
    }
    frames.sort_by_key(|frame| frame.0);
    let started = Instant::now();
    let rows: Vec<_> = frames
        .iter()
        .map(|(ts, b, a, t, x, _)| (*ts, b.clone(), a.clone(), t.clone(), x.clone()))
        .collect();
    let ids = insert_frames(db, &rows).await;
    for (id, frame) in ids.iter().zip(&frames) {
        // Unlabelled frames show as `~title` in the per-query output.
        let doc = frame.5.clone().unwrap_or_else(|| ["~", &frame.3].concat());
        docs.insert((HitSource::Frame, *id), doc);
    }

    // Audio: each story meeting with chatter around its turns, and filler meetings.
    let mut meetings = 0_i64;
    let mut segments_total = 0;
    for meeting in corpus["meetings"].as_array().expect("meetings") {
        let id = text(meeting, "id");
        let names: Vec<String> = meeting["speakers"]
            .as_array()
            .expect("speakers")
            .iter()
            .map(|n| n.as_str().expect("name").to_owned())
            .collect();
        let mut segments =
            vec![Segment { doc: None, offset: 5, speaker: 0, text: rng.pick(&CHATTER).to_owned() }];
        for turn in corpus["audio"]
            .as_array()
            .expect("audio")
            .iter()
            .filter(|a| a["meeting"] == id.as_str())
        {
            segments.push(Segment {
                doc: Some(text(turn, "id")),
                offset: turn["offset"].as_i64().expect("offset"),
                speaker: names.iter().position(|n| *n == text(turn, "speaker")).expect("speaker"),
                text: text(turn, "text"),
            });
        }
        let last = segments.iter().map(|s| s.offset).max().unwrap_or(0);
        segments.push(Segment {
            doc: None,
            offset: last + 40,
            speaker: names.len() - 1,
            text: rng.pick(&CHATTER).to_owned(),
        });
        let start = at(meeting["day"].as_i64().expect("day"), &text(meeting, "time"));
        let transcripts = insert_meeting(
            db,
            meetings,
            start,
            &text(meeting, "app"),
            &text(meeting, "title"),
            names.len(),
            &segments,
        )
        .await;
        segments_total += transcripts.len();
        for (tid, segment) in transcripts.iter().zip(&segments) {
            // Unlabelled turns show as `~meeting` in the per-query output.
            let doc = segment.doc.clone().unwrap_or_else(|| ["~", &id].concat());
            docs.insert((HitSource::Transcript, *tid), doc);
        }
        meetings += 1;
    }
    for day in (1..30).step_by(2) {
        let segments: Vec<Segment> = (0..10)
            .map(|i| {
                let thing = rng.pick(&THINGS);
                let line = match rng.below(3) {
                    0 => rng.pick(&CHATTER).to_owned(),
                    1 => format!("I'll follow up on the {thing} after this"),
                    _ => {
                        format!("we're a little behind on the {thing} but it should land next week")
                    }
                };
                Segment { doc: None, offset: 10 + i * 25, speaker: (i % 2) as usize, text: line }
            })
            .collect();
        let start = BASE + day * DAY + 15 * 3_600_000 + 1_800_000;
        segments_total +=
            insert_meeting(db, meetings, start, "us.zoom.xos", "Sync", 2, &segments).await.len();
        meetings += 1;
    }
    eprintln!(
        "corpus: {} frames ({} labelled), {meetings} meetings, {segments_total} transcript segments; inserted in {:.1} s",
        frames.len(),
        corpus["screen"].as_array().map_or(0, Vec::len),
        started.elapsed().as_secs_f64()
    );

    docs
}
