//! Testing prompt 13 through the real server, over the Unix socket.
//!
//! 1. 50 meetings and 5,000 transcript segments: the meeting list, detail,
//!    transcript search, timeline, speaker filter, and pagination match a
//!    brute-force model of what was seeded.
//! 2. A Phase 0 `read` token: 403 on every audio route, the same body
//!    whether or not the thing exists; `/v1/search` has no transcripts, and
//!    naming `audio` returns exactly what a plain search returns.
//! 3. A `read,read_audio` token: transcripts are searchable (alone and in
//!    the unified search); the stream is Ogg/Opus that decodes, `no-store`,
//!    audited; a second stream on the same token is 429.
//! 4. Token scopes are listed as stored.
//! 5. Hostile full-text input against transcripts.
//! 6. No response carries a float run longer than 32; 500 websocket events
//!    carry no text, and none reach a screen-only token.
//! 7. Meeting forget removes rows, search hits, and media.
//!
//! Unix only: it speaks HTTP over the Unix socket directly. On Windows the
//! same routes are served over the named pipe (`aftersight_platform::PipeIpc`).

#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{
    issue_token, serve, ApiConfig, ApiDeps, Grant, LiveEvent, SettingsHandle, RATE_PER_SECOND,
};
use aftersight_audio::codec::{decode_ogg_opus, encode_ogg_opus, BufferPool};
use aftersight_config::Settings;
use aftersight_core::{
    AudioChunkId, FrameId, HealthObservation, HealthReport, HealthState, MeetingId, Metrics,
    Permissions, SystemClock,
};
use aftersight_crypto::{derive_key, encrypt_media_to_file, KeyClass, MasterKey, MediaObject};
use aftersight_db::{
    AudioChunkWrite, CaptureDb, ChunkSpeakerWrite, ChunkTranscriptWrite, DirectoryMediaCleanup,
    FrameWrite, MeetingReason, MeetingStart, SpeakerRef, SpeakerSource, TextSource,
    TranscriptWrite, WriterSecrets, DEFAULT_READER_COUNT,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const HOUR: i64 = 3_600_000;
const T0: i64 = 1_700_000_000_000 - 1_700_000_000_000 % HOUR;
const MEETINGS: i64 = 50;
const CHUNKS: i64 = 2;
const SEGMENTS: i64 = 50;
const HASH: &str = "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
const CANARY: &str = "zq7meetingcanaryk3m9";
/// The meeting that says the canary, and is forgotten in item 7.
const FORGET: i64 = 3;
/// The meeting whose chunks have real audio files for the stream.
const PLAY: i64 = 10;

fn meeting_start(m: i64) -> i64 {
    T0 + m * 30 * 60_000
}

fn segment_start(m: i64, c: i64, i: i64) -> i64 {
    meeting_start(m) + c * 10_000 + i * 150
}

fn chunk_id(m: i64, c: i64) -> i64 {
    m * CHUNKS + c + 1
}

/// Every segment says `common`; `m<m>` and `w<i % 7>` pick subsets.
fn text(m: i64, c: i64, i: i64) -> String {
    let mut out = format!("common m{m} w{} s{m}x{c}x{i}", i % 7);
    if (m, c, i) == (FORGET, 1, 7) {
        out.push(' ');
        out.push_str(CANARY);
    }
    out
}

/// `seconds` of noise as Ogg/Opus. Chunk (`PLAY`, 0) is 3 minutes, so its
/// stream cannot finish into socket and server buffers while the client is
/// not reading; the others are a real chunk's 30 seconds.
fn ogg(serial: u32, seconds: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_u32;
    let samples: Vec<f32> = (0..16_000 * seconds)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (f32::from(u16::try_from(state >> 16).unwrap_or(0)) / 65_535.0 - 0.5) * 0.6
        })
        .collect();
    encode_ogg_opus(&samples, serial, &BufferPool::new(1)).expect("encode").to_vec()
}

struct World {
    root: PathBuf,
    socket: PathBuf,
    db: CaptureDb,
    events: tokio::sync::broadcast::Sender<LiveEvent>,
    _health: tokio::sync::watch::Sender<HealthReport>,
    running: aftersight_api::RunningApi,
    read: String,
    audio: (i64, String),
    audio2: String,
    control: String,
    admin: String,
    played: Vec<Vec<u8>>,
}

impl World {
    async fn start() -> Self {
        let root = PathBuf::from(format!("/tmp/as-p13-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["data", "media", "config"] {
            fs::create_dir_all(root.join(dir)).expect("dir");
        }
        let master = MasterKey::generate().expect("rng");
        let key = |class| derive_key(&master, class, b"").expect("key class");
        let db = CaptureDb::open(
            &root.join("data"),
            &key(KeyClass::Db),
            WriterSecrets {
                media_root: key(KeyClass::MediaRoot),
                audio_root: key(KeyClass::AudioRoot),
                audit_key: key(KeyClass::Audit),
            },
            Arc::new(DirectoryMediaCleanup::new(root.join("media"))),
            "0.2.0-p13",
            &SystemClock,
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("open");
        let played = seed(&db, &root.join("media")).await;
        let (health_tx, health_rx) = health();
        let mut deps = ApiDeps::local(
            db.reader().clone(),
            db.writer().clone(),
            key(KeyClass::TokenHmac),
            Arc::new(SystemClock),
            health_rx,
        );
        let (events, _) = tokio::sync::broadcast::channel(1_024);
        deps.events = events.clone();
        deps.settings = SettingsHandle::persisted(Settings::default(), root.join("config"));
        deps.media_dir = root.join("media");
        let token_key = key(KeyClass::TokenHmac);
        let issue = |name: &'static str, grant: &'static str| {
            let writer = db.writer().clone();
            let token_key = &token_key;
            async move {
                issue_token(
                    &writer,
                    token_key,
                    &SystemClock,
                    name,
                    Grant::parse(grant).expect("grant"),
                )
                .await
                .expect("token")
            }
        };
        let read = issue("mcp", "read").await.bearer().to_owned();
        let audio = issue("notes", "read,read_audio").await;
        let audio = (audio.id.as_raw(), audio.bearer().to_owned());
        let audio2 = issue("player", "read_audio").await.bearer().to_owned();
        let control = issue("keys", "control").await.bearer().to_owned();
        let admin = issue("app", "admin").await.bearer().to_owned();
        let running = serve(
            ApiConfig {
                runtime_dir: root.join("run"),
                uds_enabled: true,
                tcp_enabled: false,
                tcp_port: 0,
            },
            deps,
        )
        .await
        .expect("serve");
        let socket = running.socket_path().expect("socket").to_path_buf();
        Self {
            root,
            socket,
            db,
            events,
            _health: health_tx,
            running,
            read,
            audio,
            audio2,
            control,
            admin,
            played,
        }
    }

    async fn get(&self, token: &str, path: &str) -> Reply {
        self.call("GET", path, token, None).await
    }

    /// Paced under the per-token rate: rate limits are a security control.
    async fn call(&self, method: &str, path: &str, token: &str, body: Option<&str>) -> Reply {
        tokio::time::sleep(Duration::from_millis(1_000 / u64::from(RATE_PER_SECOND) + 5)).await;
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n"
        );
        let body = body.unwrap_or("");
        if method != "GET" {
            request.push_str("Content-Type: application/json\r\n");
        }
        request.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        let mut stream = UnixStream::connect(&self.socket).await.expect("uds");
        // A refused oversized request may close the socket mid-write.
        let _ = stream.write_all(request.as_bytes()).await;
        let mut raw = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut raw))
            .await
            .expect("response in time");
        match read {
            // Linux: a server that refuses a request and closes with request
            // bytes still unread makes the kernel send a reset, which can
            // discard the response before it is read (macOS returns EOF).
            // Only a refusal closes early, so this is a refusal, not a 500.
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {
                // Whatever arrived before the reset: a full head is parsed,
                // anything less is a bare refusal.
                if !raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    return Reply::reset();
                }
            }
            other => {
                other.expect("read");
            }
        }
        let reply = Reply::parse(&raw);
        assert!(longest_float_run(&reply.text()) <= 32, "{path}: a response carries a float array");
        reply
    }

    async fn stop(self) {
        self.running.shutdown().await.expect("shutdown");
        drop(self.db);
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Seeds the meetings, one screen frame, and real audio for meetings
/// `FORGET` and `PLAY`. Returns the plaintext Ogg of `PLAY`'s two chunks.
#[allow(clippy::too_many_lines)]
async fn seed(db: &CaptureDb, media: &Path) -> Vec<Vec<u8>> {
    let writer = db.writer();
    let device = writer.upsert_audio_device(HASH, "mic", T0).await.expect("device");
    let mut played = Vec::new();
    for m in 0..MEETINGS {
        let meeting = writer
            .start_meeting(MeetingStart {
                app_bundle_id: Some("us.zoom.xos".to_owned()),
                title: Some(format!("Standup {m}")),
                started_at: meeting_start(m),
                reason: MeetingReason::App,
                consent_ack_id: None,
            })
            .await
            .expect("meeting");
        assert_eq!(meeting.as_raw(), m + 1, "meeting ids follow the seed order");
        for c in 0..CHUNKS {
            let start = segment_start(m, c, 0);
            let segment = writer.open_audio_segment_key(start).await.expect("hour").segment_id;
            let id = AudioChunkId::from_raw(chunk_id(m, c));
            let relative = format!("audio/p13/{}.asm", id.as_raw());
            let chunk = writer
                .try_insert_audio_chunk(AudioChunkWrite {
                    id,
                    device_id: device,
                    segment_id: segment,
                    start_ts: start,
                    end_ts: start + 9_000,
                    media_path: relative.clone(),
                    vad_speech_ms: 8_000,
                    meeting_id: Some(meeting.as_raw()),
                    vad_spans: Vec::new(),
                })
                .expect("queue")
                .await
                .expect("reply")
                .expect("chunk");
            if m == FORGET || m == PLAY {
                let seconds = if (m, c) == (PLAY, 0) { 180 } else { 30 };
                let bytes = ogg(u32::try_from(id.as_raw()).expect("small"), seconds);
                let opened = writer.open_audio_chunk(id).await.expect("key");
                let path = media.join(&relative);
                fs::create_dir_all(path.parent().expect("parent")).expect("dir");
                encrypt_media_to_file(
                    &opened.key.key,
                    &opened.key.key_id,
                    MediaObject::AudioChunk(id),
                    Cursor::new(&bytes),
                    &path,
                )
                .expect("seal");
                if m == PLAY {
                    played.push(bytes);
                }
            }
            let speakers = (1..=2)
                .map(|ordinal| ChunkSpeakerWrite {
                    speaker: SpeakerRef::Scoped { scope: 1_000 + m, ordinal },
                    meeting: Some(meeting),
                    source: SpeakerSource::Mic,
                    is_self: false,
                    remembered: false,
                    // A voiceprint is stored for every speaker: no route may
                    // send it (item 6).
                    embedding: Some(vec![0.7312_f32; aftersight_audio::SPEAKER_EMBEDDING_DIM]),
                })
                .collect();
            let segments = (0..SEGMENTS)
                .map(|i| TranscriptWrite {
                    start_ts: segment_start(m, c, i),
                    end_ts: segment_start(m, c, i) + 140,
                    text: text(m, c, i),
                    avg_logprob: None,
                    redaction_count: 0,
                    speaker: Some(usize::try_from(i % 2).expect("index")),
                    speaker_confidence: Some(1.0),
                })
                .collect();
            writer
                .insert_transcript(ChunkTranscriptWrite {
                    chunk,
                    engine: "whisper",
                    model_id: "whisper-small".into(),
                    segments,
                    speakers,
                })
                .await
                .expect("transcript");
        }
        writer.end_meeting(meeting, meeting_start(m) + 20 * 60_000).await.expect("end");
    }
    let app = writer.upsert_app("com.example.notes", "Notes").await.expect("app");
    let segment = writer.segment_for(T0).await.expect("segment");
    writer
        .try_insert_frame(FrameWrite {
            id: Some(FrameId::from_raw(1)),
            ts: T0,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: Some("notes".to_owned()),
            url: None,
            media_path: None,
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: "common screen words".to_owned(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("frame");
    writer.flush_and_checkpoint().await.expect("flush");
    played
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    /// The connection was reset before a response arrived (see `request`).
    const RESET: u16 = 0;

    fn reset() -> Self {
        Self { status: Self::RESET, headers: Vec::new(), body: Vec::new() }
    }

    fn parse(raw: &[u8]) -> Self {
        let split = raw.windows(4).position(|window| window == b"\r\n\r\n").expect("headers");
        let head = std::str::from_utf8(&raw[..split]).expect("ascii head");
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .expect("status");
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        let mut body = raw[split + 4..].to_vec();
        if headers.iter().any(|(name, value)| name == "transfer-encoding" && value == "chunked") {
            body = dechunk(&body);
        }
        Self { status, headers, body }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        assert_eq!(self.status, 200, "{}", self.text());
        serde_json::from_slice(&self.body).expect("json")
    }
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = raw.windows(2).position(|window| window == b"\r\n") else {
            return out;
        };
        let size_text = std::str::from_utf8(&raw[..line_end]).expect("hex");
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .expect("chunk size");
        raw = &raw[line_end + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

/// The longest run of decimal numbers in `text`: a printed float array.
fn longest_float_run(text: &str) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for token in text.split(|c: char| c.is_whitespace() || "[](),;{}\":".contains(c)) {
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

/// The sender is kept by [`World`]: the websocket ends when health ends.
fn health() -> (tokio::sync::watch::Sender<HealthReport>, tokio::sync::watch::Receiver<HealthReport>)
{
    let (tx, rx) = tokio::sync::watch::channel(HealthReport::from_observation(HealthObservation {
        state: HealthState::Running,
        reasons: Vec::new(),
        last_frame_persisted_at: Some(1),
        last_trigger_at: Some(1),
        progress_stale: false,
        metrics: Metrics::new().snapshot(),
        disk_free_bytes: Some(1),
        db_ok: true,
        permissions: Permissions { screen_recording: true, accessibility: true },
        recovery: None,
    }));
    (tx, rx)
}

fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Every page of a paged GET; `key` names the list. Checks the page size.
async fn all_pages(world: &World, token: &str, path: &str, key: &str, limit: usize) -> Vec<Value> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let separator = if path.contains('?') { '&' } else { '?' };
        let mut url = format!("{path}{separator}limit={limit}");
        if let Some(cursor) = &cursor {
            url.push_str("&cursor=");
            url.push_str(cursor);
        }
        let page = world.get(token, &url).await.json();
        let items = page[key].as_array().expect("list").clone();
        assert!(items.len() <= limit);
        out.extend(items);
        match page["next"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => return out,
        }
    }
}

fn starts(items: &[Value]) -> Vec<i64> {
    items.iter().map(|item| item["start_ts"].as_i64().expect("start_ts")).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn testing_prompt_13() {
    let world = World::start().await;
    item_1_listings_match_brute_force(&world).await;
    item_2_a_phase_0_read_token_sees_no_audio(&world).await;
    item_3_read_audio_searches_and_streams(&world).await;
    item_4_scopes_are_listed_as_stored(&world).await;
    item_5_hostile_queries(&world).await;
    item_6_events_carry_no_text(&world).await;
    item_7_forget_removes_rows_hits_and_media(&world).await;
    world.stop().await;
}

#[allow(clippy::too_many_lines)]
async fn item_1_listings_match_brute_force(world: &World) {
    let token = world.audio.1.as_str();
    // Meetings overlapping [start(5), start(30)], newest first, 7 a page.
    let path = format!("/v1/meetings?from={}&to={}", meeting_start(5), meeting_start(30));
    let listed = all_pages(world, token, &path, "meetings", 7).await;
    let ids: Vec<i64> = listed.iter().map(|m| m["id"].as_i64().expect("id")).collect();
    let want: Vec<i64> = (5..=30).rev().map(|m| m + 1).collect();
    assert_eq!(ids, want);
    for meeting in &listed {
        assert_eq!(meeting["transcripts"], CHUNKS * SEGMENTS);
        assert_eq!(meeting["reason"], "app");
    }
    // All 50, by the default page.
    assert_eq!(all_pages(world, token, "/v1/meetings", "meetings", 200).await.len(), 50);

    // Detail: meeting 9, every turn in time order, 30 a page, labelled.
    let mut turns = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut url = "/v1/meetings/10?limit=30".to_owned();
        if let Some(cursor) = &cursor {
            url.push_str("&cursor=");
            url.push_str(cursor);
        }
        let page = world.get(token, &url).await.json();
        assert_eq!(page["untrusted"], true);
        assert_eq!(page["meeting"]["title"], "Standup 9");
        assert_eq!(page["meeting"]["transcripts"], CHUNKS * SEGMENTS);
        turns.extend(page["turns"].as_array().expect("turns").clone());
        match page["next"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    let texts: Vec<String> =
        turns.iter().map(|t| t["text"].as_str().expect("text").to_owned()).collect();
    let want: Vec<String> =
        (0..CHUNKS).flat_map(|c| (0..SEGMENTS).map(move |i| text(9, c, i))).collect();
    assert_eq!(texts, want);
    let labels: BTreeSet<&str> =
        turns.iter().map(|t| t["speaker"]["label"].as_str().expect("label")).collect();
    assert_eq!(labels, BTreeSet::from(["Speaker 1", "Speaker 2"]));
    // A turn cursor from meeting 10 is refused on meeting 11.
    let page = world.get(token, "/v1/meetings/10?limit=1").await.json();
    let foreign = page["next"].as_str().expect("next");
    assert_eq!(world.get(token, &format!("/v1/meetings/11?cursor={foreign}")).await.status, 400);
    assert_eq!(world.get(token, "/v1/meetings/999999").await.status, 404);

    // Search: exact hit sets, rank order, no page overlap.
    for (q, filter) in [
        ("m7", Box::new(|m: i64, _c: i64, _i: i64| m == 7) as Box<dyn Fn(i64, i64, i64) -> bool>),
        ("w3", Box::new(|_m, _c, i| i % 7 == 3)),
        ("s4x1x9", Box::new(|m, c, i| (m, c, i) == (4, 1, 9))),
        ("nothinghere", Box::new(|_m, _c, _i| false)),
    ] {
        let hits =
            all_pages(world, token, &format!("/v1/transcripts/search?q={q}"), "hits", 200).await;
        let got = starts(&hits);
        let unique: BTreeSet<i64> = got.iter().copied().collect();
        assert_eq!(unique.len(), got.len(), "{q}: a hit on two pages");
        let mut want = BTreeSet::new();
        for m in 0..MEETINGS {
            for c in 0..CHUNKS {
                for i in 0..SEGMENTS {
                    if filter(m, c, i) {
                        want.insert(segment_start(m, c, i));
                    }
                }
            }
        }
        assert_eq!(unique, want, "{q}");
        let ranks: Vec<f64> = hits.iter().map(|h| h["rank"].as_f64().expect("rank")).collect();
        assert!(ranks.windows(2).all(|pair| pair[0] <= pair[1]), "{q}: rank order");
    }
    // Speaker filter: one speaker of meeting 12, through the window.
    let detail = world.get(token, "/v1/meetings/13?limit=1").await.json();
    let speaker = detail["turns"][0]["speaker"]["id"].as_i64().expect("speaker id");
    let path = format!(
        "/v1/transcripts/search?q=common&from={}&to={}&speaker={speaker}",
        meeting_start(10),
        meeting_start(20)
    );
    let hits = all_pages(world, token, &path, "hits", 37).await;
    let got: BTreeSet<i64> = starts(&hits).into_iter().collect();
    let want: BTreeSet<i64> = (0..CHUNKS)
        .flat_map(|c| (0..SEGMENTS).filter(|i| i % 2 == 0).map(move |i| segment_start(12, c, i)))
        .collect();
    assert_eq!(got, want);
    // Timeline (empty q): newest first, exactly.
    let path = format!("/v1/transcripts/search?from={}", meeting_start(40));
    let got = starts(&all_pages(world, token, &path, "hits", 113).await);
    let mut want: Vec<i64> = (40..MEETINGS)
        .flat_map(|m| {
            (0..CHUNKS).flat_map(move |c| (0..SEGMENTS).map(move |i| segment_start(m, c, i)))
        })
        .collect();
    want.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(got, want);
    // A search cursor is refused by the timeline and the reverse.
    let page = world.get(token, "/v1/transcripts/search?q=common&limit=1").await.json();
    let rank_cursor = page["next"].as_str().expect("next");
    assert_eq!(
        world.get(token, &format!("/v1/transcripts/search?cursor={rank_cursor}")).await.status,
        400
    );
}

async fn item_2_a_phase_0_read_token_sees_no_audio(world: &World) {
    let token = world.read.as_str();
    let refused = world.get(token, "/v1/tokens").await;
    assert_eq!(refused.status, 403);
    for path in [
        "/v1/meetings".to_owned(),
        "/v1/meetings/4".to_owned(),
        "/v1/meetings/999999".to_owned(),
        format!("/v1/transcripts/search?q={CANARY}"),
        "/v1/transcripts/search?q=nothinghere".to_owned(),
        format!("/v1/audio/chunks/{}/stream", chunk_id(PLAY, 0)),
        "/v1/audio/chunks/999999/stream".to_owned(),
    ] {
        let reply = world.get(token, &path).await;
        assert_eq!(reply.status, 403, "{path}");
        assert_eq!(reply.body, refused.body, "{path}: the 403 says more than a 403");
    }
    // `/v1/search` has no audio source for this token: naming one gives
    // the same answer as not naming it (ADR 0026).
    let plain = world.get(token, "/v1/search?q=common").await;
    for path in [
        "/v1/search?q=common&sources=screen",
        "/v1/search?q=common&sources=audio",
        "/v1/search?q=common&sources=screen,audio",
    ] {
        let reply = world.get(token, path).await;
        assert_eq!(reply.body, plain.body, "{path}");
    }
    let page = plain.json();
    assert!(page.get("transcripts").is_none());
    let hits = page["hits"].as_array().expect("hits");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["frame_id"], 1);
    for q in [CANARY, "s4x1x9"] {
        let page = world.get(token, &format!("/v1/search?q={q}&sources=audio")).await.json();
        assert_eq!(
            page.to_string(),
            r#"{"degraded":"semantic_unavailable","hits":[],"mode":"hybrid","next":null,"untrusted":true}"#,
            "{q}"
        );
    }
    // The control token is not a reader of audio either; admin is.
    assert_eq!(world.get(&world.control, "/v1/meetings").await.status, 403);
    assert_eq!(world.get(&world.admin, "/v1/meetings?limit=1").await.status, 200);
}

#[allow(clippy::too_many_lines)]
async fn item_3_read_audio_searches_and_streams(world: &World) {
    let (token_id, token) = (world.audio.0, world.audio.1.as_str());
    let hit = world.get(token, &format!("/v1/transcripts/search?q={CANARY}")).await.json();
    assert_eq!(hit["hits"].as_array().expect("hits").len(), 1);
    assert_eq!(hit["hits"][0]["meeting"], FORGET + 1);
    // Unified search includes audio when the caller names it. The default
    // source is screen.
    let page = world.get(token, "/v1/search?q=common&sources=screen,audio&limit=10").await.json();
    // Hybrid shares one page budget across sources: the screen hit takes a slot.
    assert_eq!(page["hits"].as_array().expect("hits").len(), 1);
    assert_eq!(page["transcripts"].as_array().expect("transcripts").len(), 9);
    // Paging the unified search: screen runs out on page 1, audio continues.
    let mut cursor: Option<String> = None;
    let (mut screen, mut audio) = (0, BTreeSet::new());
    loop {
        let mut url = "/v1/search?q=w3&sources=screen,audio&limit=200".to_owned();
        if let Some(cursor) = &cursor {
            url.push_str("&cursor=");
            url.push_str(cursor);
        }
        let page = world.get(token, &url).await.json();
        screen += page["hits"].as_array().expect("hits").len();
        for hit in page["transcripts"].as_array().expect("transcripts") {
            assert!(audio.insert(hit["start_ts"].as_i64().expect("ts")), "a hit on two pages");
        }
        match page["next"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!((screen, audio.len()), (0, 700));
    // A cursor from a page that included audio, replayed as screen only,
    // returns no transcripts.
    let page = world.get(token, "/v1/search?q=common&sources=screen,audio&limit=1").await.json();
    let unified = page["next"].as_str().expect("next");
    let narrowed = world
        .get(token, &format!("/v1/search?q=common&sources=screen&cursor={unified}"))
        .await
        .json();
    assert!(narrowed.get("transcripts").is_none(), "{narrowed}");
    assert_eq!(world.get(token, "/v1/search?sources=video").await.status, 400);

    // The stream: a real 30 s chunk's Ogg/Opus that decodes, no-store.
    let chunk = chunk_id(PLAY, 1);
    let reply = world.get(token, &format!("/v1/audio/chunks/{chunk}/stream")).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.header("content-type"), Some("audio/ogg"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(reply.body, world.played[1], "the stream is the stored Ogg/Opus");
    assert_eq!(&reply.body[..4], b"OggS");
    let samples = decode_ogg_opus(&reply.body).expect("decodes as Ogg/Opus");
    assert!(samples.len() >= 16_000 * 29, "{} samples", samples.len());
    let audit = world.db.reader().audit_log().await.expect("audit");
    assert!(
        audit.iter().any(|row| row.action == "audio.stream"
            && row.target.as_deref() == Some(&chunk.to_string())
            && row.result == "ok"
            && row.actor_token_id.map(|id| id.as_raw()) == Some(token_id)),
        "no audit row for the stream"
    );
    assert_eq!(world.get(token, "/v1/audio/chunks/999999/stream").await.status, 404);

    // Two at once on one token: the second is 429. Another token is not
    // held up. The first is the 3-minute chunk.
    let path = format!("/v1/audio/chunks/{}/stream", chunk_id(PLAY, 0));
    let mut first = UnixStream::connect(&world.socket).await.expect("uds");
    first
        .write_all(
            format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write");
    let mut head = Vec::new();
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let mut byte = [0_u8; 1];
        first.read_exact(&mut byte).await.expect("head");
        head.push(byte[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&head));
    // Let the server fill every buffer while the client reads nothing.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second = world.get(token, &path).await;
    assert_eq!(second.status, 429, "{}", second.text());
    let other = world.get(&world.audio2, &format!("/v1/audio/chunks/{chunk}/stream")).await;
    assert_eq!(other.status, 200);
    assert_eq!(other.body, world.played[1]);
    let mut rest = Vec::new();
    first.read_to_end(&mut rest).await.expect("rest");
    head.extend_from_slice(&rest);
    let finished = Reply::parse(&head);
    assert_eq!(finished.body, world.played[0]);
    // Once the first is read, the token streams again.
    let mut again = world.get(token, &path).await;
    for _ in 0..20 {
        if again.status == 200 {
            break;
        }
        again = world.get(token, &path).await;
    }
    assert_eq!(again.status, 200);
}

async fn item_4_scopes_are_listed_as_stored(world: &World) {
    let list = world.get(&world.admin, "/v1/tokens").await.json();
    let scopes: BTreeSet<(String, String)> = list["tokens"]
        .as_array()
        .expect("tokens")
        .iter()
        .map(|t| {
            (
                t["name"].as_str().expect("name").to_owned(),
                t["scope"].as_str().expect("scope").to_owned(),
            )
        })
        .collect();
    for pair in
        [("mcp", "read"), ("notes", "read,read_audio"), ("keys", "control"), ("app", "admin")]
    {
        assert!(scopes.contains(&(pair.0.to_owned(), pair.1.to_owned())), "{pair:?}");
    }
    // Creating a token with an unknown or non-canonical scope is refused.
    for scope in ["read_audio,read", "admin,chat", "write"] {
        let body = format!("{{\"name\":\"x\",\"scope\":\"{scope}\"}}");
        let reply = world.call("POST", "/v1/tokens", &world.admin, Some(&body)).await;
        assert_eq!(reply.status, 400, "{scope}");
    }
    let body = "{\"name\":\"agent\",\"scope\":\"read,read_audio\"}";
    let created = world.call("POST", "/v1/tokens", &world.admin, Some(body)).await.json();
    assert_eq!(created["scope"], "read,read_audio");
    assert!(created["token"].as_str().expect("bearer").starts_with("as_audio_"));
}

async fn item_5_hostile_queries(world: &World) {
    let token = world.audio.1.as_str();
    for query in [
        "NEAR(a b)",
        "text:foo",
        "\"unterminated",
        "*",
        "a OR b",
        "😀",
        "مرحبا",
        "common) OR (1",
        "'; DROP TABLE transcripts; --",
    ] {
        let reply = world.get(token, &format!("/v1/transcripts/search?q={}", encode(query))).await;
        assert_eq!(reply.status, 200, "{query}: {}", reply.text());
        assert_eq!(reply.json()["untrusted"], true);
    }
    let star = world.get(token, "/v1/transcripts/search?q=*").await.json();
    assert!(star["hits"].as_array().expect("hits").is_empty());
    // NUL and an over-long query are refused by the handler; 10 KiB does
    // not get past the server's header limit (431). Neither is a 500.
    for (query, status) in
        [("a\0b".to_owned(), 400), ("!".repeat(600), 400), ("!".repeat(10 * 1024), 431)]
    {
        let reply = world.get(token, &format!("/v1/transcripts/search?q={}", encode(&query))).await;
        // A header-limit refusal may arrive as a reset on Linux (see `request`).
        let refused_early = status == 431 && reply.status == Reply::RESET;
        assert!(
            reply.status == status || refused_early,
            "{status}: {} {}",
            reply.status,
            reply.text()
        );
        assert!(
            !reply.text().contains("fts5") && !reply.text().contains("SQL"),
            "{}",
            reply.text()
        );
    }
    for bad in ["limit=0", "limit=201", "from=9&to=1", "speaker=0", "speaker=abc", "cursor=%%%"] {
        assert_eq!(
            world.get(token, &format!("/v1/transcripts/search?{bad}")).await.status,
            400,
            "{bad}"
        );
    }
    // Transcripts survived it all.
    let reply = world.get(token, "/v1/transcripts/search?q=common&limit=1").await.json();
    assert_eq!(reply["hits"].as_array().expect("hits").len(), 1);
}

/// Reads websocket text frames until `want` arrive (or 10 s pass).
async fn frames(stream: &mut UnixStream, buffer: &mut Vec<u8>, want: usize) -> Vec<String> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while out.len() < want {
        while let Some((frame, used)) = next_frame(buffer) {
            buffer.drain(..used);
            out.push(frame);
            if out.len() == want {
                return out;
            }
        }
        let mut chunk = [0_u8; 8_192];
        let Ok(Ok(read)) = tokio::time::timeout_at(deadline, stream.read(&mut chunk)).await else {
            break;
        };
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    out
}

fn next_frame(buffer: &[u8]) -> Option<(String, usize)> {
    let (&first, rest) = buffer.split_first()?;
    let (&second, rest) = rest.split_first()?;
    assert_eq!(first, 0x81, "a final text frame");
    let (len, header) = match second & 0x7f {
        126 => (usize::from(u16::from_be_bytes(rest.get(..2)?.try_into().ok()?)), 4),
        127 => panic!("an oversized event"),
        len => (usize::from(len), 2),
    };
    let payload = buffer.get(header..header + len)?;
    Some((String::from_utf8(payload.to_vec()).expect("utf-8"), header + len))
}

async fn open_events(world: &World, token: &str) -> (UnixStream, Vec<u8>) {
    let mut stream = UnixStream::connect(&world.socket).await.expect("uds");
    let request = format!(
        "GET /v1/events HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: aftersight, {token}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        let mut chunk = [0_u8; 1_024];
        let read = stream.read(&mut chunk).await.expect("read");
        assert!(read > 0, "the websocket closed");
        raw.extend_from_slice(&chunk[..read]);
    }
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n").expect("head") + 4;
    assert!(raw.starts_with(b"HTTP/1.1 101"));
    let mut buffer = raw[split..].to_vec();
    // The first frame is the state; it means the socket is subscribed.
    let first = frames(&mut stream, &mut buffer, 1).await;
    assert!(first[0].contains("\"kind\":\"state\""), "{first:?}");
    (stream, buffer)
}

async fn item_6_events_carry_no_text(world: &World) {
    let (mut audio, mut audio_buffer) = open_events(world, &world.audio.1).await;
    let (mut screen, mut screen_buffer) = open_events(world, &world.read).await;
    for n in 0..500_i64 {
        let event = match n % 5 {
            0 => LiveEvent::AudioChunk { chunk: n, start_ts: T0 + n, duration_ms: 30_000 },
            1 => LiveEvent::AudioTranscribed { chunk: n, segments: 3, backfill: false },
            2 => LiveEvent::Meeting {
                meeting: n,
                state: "started",
                manual: Some(false),
                notice_required: Some(true),
            },
            3 => LiveEvent::AudioMuted { muted: n % 2 == 0 },
            _ => LiveEvent::AudioDevice { change: "recovered" },
        };
        world.events.send(event).expect("send");
    }
    world.events.send(LiveEvent::Persisted { monitor_id: 1, ts: T0 }).expect("marker");
    let got = frames(&mut audio, &mut audio_buffer, 501).await;
    assert_eq!(got.len(), 501);
    let labels = [
        "audio_chunk",
        "audio_transcribed",
        "meeting",
        "audio_muted",
        "audio_device",
        "persisted",
        "started",
        "recovered",
    ];
    let seeded: Vec<String> = (0..SEGMENTS).map(|i| text(PLAY, 0, i)).collect();
    for frame in &got {
        let value: Value = serde_json::from_str(frame).expect("json");
        for field in value.as_object().expect("object").values() {
            if let Some(text) = field.as_str() {
                assert!(labels.contains(&text), "{text}");
            }
        }
        assert!(!frame.contains("common") && !frame.contains(CANARY) && !frame.contains("Standup"));
        assert!(seeded.iter().all(|said| !frame.contains(said.as_str())));
        assert!(longest_float_run(frame) <= 32);
    }
    // The screen-only token got the marker and none of the audio events.
    let screen_frames = frames(&mut screen, &mut screen_buffer, 1).await;
    assert_eq!(screen_frames.len(), 1);
    assert!(screen_frames[0].contains("\"kind\":\"persisted\""), "{screen_frames:?}");
}

async fn item_7_forget_removes_rows_hits_and_media(world: &World) {
    let token = world.audio.1.as_str();
    let meeting = FORGET + 1;
    let files: Vec<PathBuf> = (0..CHUNKS)
        .map(|c| world.root.join("media").join(format!("audio/p13/{}.asm", chunk_id(FORGET, c))))
        .collect();
    assert!(files.iter().all(|file| file.exists()));
    // `read_audio` cannot forget; control can.
    assert_eq!(
        world.call("POST", &format!("/v1/meetings/{meeting}/forget"), token, None).await.status,
        403
    );
    let done = world
        .call("POST", &format!("/v1/meetings/{meeting}/forget"), &world.control, None)
        .await
        .json();
    assert_eq!(done["meeting"], meeting);
    assert_eq!(done["deleted_chunks"], CHUNKS);
    assert_eq!(done["deleted_transcripts"], CHUNKS * SEGMENTS);
    assert_eq!(
        world.call("POST", "/v1/meetings/999999/forget", &world.control, None).await.status,
        404
    );
    let hits = world.get(token, &format!("/v1/transcripts/search?q={CANARY}")).await.json();
    assert!(hits["hits"].as_array().expect("hits").is_empty());
    let hits = world.get(token, &format!("/v1/transcripts/search?q=m{FORGET}")).await.json();
    assert!(hits["hits"].as_array().expect("hits").is_empty());
    assert_eq!(world.get(token, &format!("/v1/meetings/{meeting}")).await.status, 404);
    let stream = format!("/v1/audio/chunks/{}/stream", chunk_id(FORGET, 0));
    assert_eq!(world.get(token, &stream).await.status, 404);
    let listed = all_pages(world, token, "/v1/meetings", "meetings", 200).await;
    assert_eq!(listed.len(), 49);
    assert!(listed.iter().all(|m| m["id"] != meeting));
    // Files are unlinked by the media cleanup, after the commit.
    for _ in 0..50 {
        if files.iter().all(|file| !file.exists()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(files.iter().all(|file| !file.exists()), "audio files remain");
    let audit = world.db.reader().audit_log().await.expect("audit");
    assert!(audit.iter().any(|row| row.action == "meetings.forget" && row.result == "ok"));
    // The encrypted files hold no plaintext canary. (The decrypted-schema
    // check is `forget_leaves_no_canary_bytes_in_an_unencrypted_copy_of_the_schema`
    // in aftersight-db.)
    for name in ["capture.db", "capture.db-wal"] {
        let bytes = fs::read(world.root.join("data").join(name)).unwrap_or_default();
        assert!(!bytes.windows(CANARY.len()).any(|window| window == CANARY.as_bytes()), "{name}");
    }
    let _ = MeetingId::from_raw(meeting);
}
