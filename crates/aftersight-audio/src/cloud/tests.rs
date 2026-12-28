//! Cloud speech-to-text (P2-14): request shapes, answer parsing, and the
//! pipeline end to end against a local HTTPS provider through the egress
//! broker. No real provider is called here; `docs/testing/cloud-providers.md`
//! has the live run sheet.
#![allow(clippy::cast_precision_loss)] // Test arithmetic on small values.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::{AudioChunkId, MeetingId, TestClock};
use aftersight_egress::{CloudKind, EgressBroker, EgressConfig, MemoryAudit, MemoryLedger, Url};
use aftersight_models_testkit::{Route, StreamRoute, TestHost};
use aftersight_scrub::outbound::AudioContainer;

use super::engine::{cost_micro_usd, join};
use super::{
    deepgram, list_stt_models, openai, CloudSttEngine, CloudSttError, CloudSttRouter, CloudSttSpec,
    CloudTranscriber, SttKey, SttProviderKind,
};
use crate::mock::{CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState};
use crate::traits::AudioStore;
use crate::types::{AudioChunk16k, AudioDeviceId, DeviceKind, SttOptions};
use crate::{AudioParts, AudioPipeline, PipelineConfig, VadFactory};

const PROVIDER: i64 = 21;
const BASE: &str = "https://api.provider.test/v1";
const OPTED_IN: i64 = 5;
const KEY: &str = "test-key-0000000000";

fn key() -> SttKey {
    SttKey::new(KEY).expect("key")
}

fn base() -> Url {
    Url::parse(BASE).expect("base")
}

// ---- Requests and answers ----

#[test]
fn deepgram_requests_opt_out_of_model_improvement_and_send_wav() {
    let prepared = deepgram::prepare(&base(), "nova-3", &key(), None).expect("prepare");
    let query: HashMap<_, _> = prepared.url.query_pairs().into_owned().collect();
    assert_eq!(prepared.url.path(), "/v1/listen");
    assert_eq!(query["mip_opt_out"], "true", "audio is never kept for model improvement");
    assert_eq!(query["model"], "nova-3");
    assert_eq!(query["language"], "multi", "no language set: detected");
    assert_eq!(query["utterances"], "true");
    assert_eq!(prepared.container, AudioContainer::Wav);
    let auth = &prepared.headers[aftersight_egress::header::AUTHORIZATION];
    assert!(auth.is_sensitive());
    assert_eq!(auth.to_str().expect("ascii"), format!("Token {KEY}"));
    let prepared = deepgram::prepare(&base(), "nova-3", &key(), Some("de")).expect("prepare");
    assert!(prepared.url.query().expect("query").contains("language=de"));
}

#[test]
fn openai_requests_are_multipart_json_with_the_model() {
    let prepared = openai::prepare(&base(), "gpt-transcribe", &key(), Some("fr")).expect("prep");
    assert_eq!(prepared.url.as_str(), "https://api.provider.test/v1/audio/transcriptions");
    let AudioContainer::Multipart { fields, file_field, file_name } = prepared.container else {
        panic!("multipart");
    };
    assert_eq!(file_field, "file");
    assert_eq!(file_name, "speech.wav");
    assert!(fields.contains(&("model".to_owned(), "gpt-transcribe".to_owned())));
    assert!(fields.contains(&("response_format".to_owned(), "json".to_owned())));
    assert!(fields.contains(&("languages[]".to_owned(), "fr".to_owned())));
    let auth = &prepared.headers[aftersight_egress::header::AUTHORIZATION];
    assert!(auth.is_sensitive());
    assert_eq!(auth.to_str().expect("ascii"), format!("Bearer {KEY}"));
}

#[test]
fn answers_are_parsed_into_segments_on_the_chunk_clock() {
    let deepgram = br#"{"metadata":{"duration":4.2},"results":{"channels":[],
        "utterances":[{"start":0.5,"end":1.75,"confidence":0.9,"transcript":"hello there","channel":0},
                      {"start":2.0,"end":99.0,"transcript":"  ","channel":0},
                      {"start":2.25,"end":3.5,"transcript":"second part","channel":0}]}}"#;
    let segments = deepgram::parse(deepgram, 1_000, 4_000).expect("parse");
    assert_eq!(segments.len(), 2, "empty utterances are dropped");
    assert_eq!((segments[0].start_ms, segments[0].end_ms), (1_500, 2_750));
    assert_eq!(segments[1].text, "second part");
    assert_eq!(segments[1].avg_logprob, 0.0);
    let channels = br#"{"results":{"channels":[{"alternatives":[{"transcript":"only text"}]}]}}"#;
    let segments = deepgram::parse(channels, 200, 3_000).expect("parse");
    assert_eq!((segments[0].start_ms, segments[0].end_ms), (200, 3_200));
    let openai = br#"{"text":" the whole chunk ","languages":[{"code":"en"}],"usage":{}}"#;
    let segments = openai::parse(openai, 300, 2_000).expect("parse");
    assert_eq!(segments.len(), 1);
    assert_eq!((segments[0].start_ms, segments[0].end_ms), (300, 2_300));
    assert_eq!(segments[0].text, "the whole chunk");
    assert_eq!(openai::parse(br#"{"text":""}"#, 0, 1).expect("empty").len(), 0);
    for bad in [&b"not json"[..], br#"{"results":{"utterances":[{"start":"x"}]}}"#, b"{}"] {
        assert_eq!(deepgram::parse(bad, 0, 1).expect_err("bad"), CloudSttError::Protocol);
    }
    assert_eq!(openai::parse(b"{}", 0, 1).expect_err("bad"), CloudSttError::Protocol);
}

#[test]
fn model_lists_keep_speech_models_only() {
    let openai = br#"{"data":[{"id":"gpt-transcribe"},{"id":"gpt-5"},{"id":"whisper-1"}]}"#;
    assert_eq!(openai::parse_models(openai).expect("ids"), ["gpt-transcribe", "whisper-1"]);
    let deepgram = br#"{"stt":[{"name":"general","canonical_name":"nova-3-general",
        "architecture":"nova-3"}],"tts":[{"canonical_name":"aura-2"}]}"#;
    assert_eq!(deepgram::parse_models(deepgram).expect("ids"), ["nova-3-general", "nova-3"]);
}

#[test]
fn cost_is_rounded_up_to_a_micro_dollar() {
    assert_eq!(cost_micro_usd(60_000, 0.0045), 4_500);
    assert_eq!(cost_micro_usd(30_000, 0.0052), 2_600);
    assert_eq!(cost_micro_usd(1, 0.0052), 1);
    assert_eq!(cost_micro_usd(1_000, f64::NAN), 0);
}

#[test]
fn keys_are_checked_and_never_printed() {
    assert!(SttKey::new("short").is_none());
    assert!(SttKey::new("has a space inside").is_none());
    assert_eq!(format!("{:?}", key()), "SttKey(..)");
    assert!(join(&base(), "listen").expect("join").as_str().ends_with("/v1/listen"));
}

// ---- End to end ----

struct Map(HashMap<MeetingId, Arc<dyn CloudTranscriber>>);

impl CloudSttRouter for Map {
    fn for_chunk(&self, meeting: MeetingId, _start_ts: i64) -> Option<Arc<dyn CloudTranscriber>> {
        self.0.get(&meeting).cloned()
    }
}

struct Rig {
    runtime: tokio::runtime::Runtime,
    host: TestHost,
    broker: Arc<EgressBroker>,
    ledger: Arc<MemoryLedger>,
    store: Arc<MockAudioStore>,
    local: Arc<CannedStt>,
    pipeline: AudioPipeline,
}

fn rig(kind: SttProviderKind) -> Rig {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let host = runtime.block_on(TestHost::start());
    let ledger = Arc::new(MemoryLedger::new());
    let broker = host.broker_with(
        EgressConfig { offline: false, monthly_budget_usd: 1, ..EgressConfig::default() },
        ledger.clone(),
        Arc::new(MemoryAudit::default()),
    );
    broker.set_cloud_endpoint(CloudKind::Stt, PROVIDER, &base()).expect("endpoint");
    broker.set_meeting_stt(OPTED_IN, Some(PROVIDER));
    let model = match kind {
        SttProviderKind::OpenAi => "gpt-transcribe",
        SttProviderKind::Deepgram => "nova-3",
    };
    let engine = CloudSttEngine::new(CloudSttSpec {
        broker: Arc::clone(&broker),
        runtime: runtime.handle().clone(),
        kind,
        provider_id: PROVIDER,
        base_url: BASE.to_owned(),
        model: model.to_owned(),
        key: key(),
        usd_per_minute: 0.0052,
    })
    .expect("engine");
    let local = Arc::new(CannedStt::new(&["local words"]));
    let store = Arc::new(MockAudioStore::default());
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source: Arc::new(MockAudioSource::new(Vec::new())),
        vad,
        stt: local.clone(),
        diarizer: None,
        gate: crate::AudioGate::always(Arc::new(MockSystemState::default())),
        store: store.clone(),
        clock: Arc::new(TestClock::new(1_000_000)),
        config: PipelineConfig::default(),
    });
    let mut routes: HashMap<MeetingId, Arc<dyn CloudTranscriber>> = HashMap::new();
    routes.insert(MeetingId::from_raw(OPTED_IN), Arc::new(engine));
    pipeline.set_cloud_stt(Some(Arc::new(Map(routes))));
    Rig { runtime, host, broker, ledger, store, local, pipeline }
}

/// A 3 s chunk with speech at 0.5 to 2.5 s.
fn chunk(meeting: Option<i64>, start_ts: i64) -> AudioChunk16k {
    let samples: Vec<f32> = (0..48_000).map(|i| ((i as f32) * 0.05).sin() * 0.3).collect();
    AudioChunk16k {
        device: AudioDeviceId::from_uid("test-mic"),
        kind: DeviceKind::Mic,
        start_ts,
        samples: Arc::from(samples),
        speech_ms: 2_000,
        speech_spans: Arc::from(vec![(500, 2_500)]),
        meeting: meeting.map(MeetingId::from_raw),
    }
}

impl Rig {
    /// Stores the chunk and leaves it for the backfill.
    fn add(&self, chunk: &AudioChunk16k) -> AudioChunkId {
        let id = self.store.persist(chunk).expect("persist");
        self.store.mark_transcribe_pending(id).expect("pending");
        id
    }

    /// Runs the STT step until nothing is left, failures included.
    fn drain(&self) {
        for _ in 0..8 {
            let _ = self.pipeline.transcribe_next();
        }
    }

    fn transcript(&self, id: AudioChunkId) -> Option<crate::ChunkTranscript> {
        self.store.transcripts().into_iter().find(|t| t.chunk == id)
    }

    fn route(&self, path: &str, status: u16, body: &[u8]) {
        let url = format!("https://api.provider.test{path}");
        self.host.route(&url, Route::Stream(StreamRoute::status(status, body)));
    }
}

const LISTEN: &str =
    "/v1/listen?model=nova-3&language=multi&punctuate=true&smart_format=true&utterances=true&mip_opt_out=true";

/// P2-14 items 2 to 6: only the opted-in meeting's chunk reaches the
/// provider (once, speech only, no key in the ledger); its transcript is
/// scrubbed and stored as `cloud:deepgram`; a chunk outside any meeting and
/// one of a meeting not opted in stay local.
#[test]
fn only_an_opted_in_meetings_chunks_go_to_the_cloud() {
    let rig = rig(SttProviderKind::Deepgram);
    rig.route(
        LISTEN,
        200,
        br#"{"results":{"utterances":[{"start":0.2,"end":1.8,
            "transcript":"mail it to alice at example dot com or alice@example.com"}]}}"#,
    );
    let cloud = rig.add(&chunk(Some(OPTED_IN), 1_000_000));
    let outside = rig.add(&chunk(None, 1_010_000));
    let other = rig.add(&chunk(Some(OPTED_IN + 1), 1_020_000));
    rig.drain();
    let stored = rig.transcript(cloud).expect("cloud transcript");
    assert_eq!(stored.engine, "cloud:deepgram");
    assert_eq!(stored.model_id, "nova-3");
    let text: String = stored.segments.iter().map(|s| s.text.as_str()).collect();
    assert_ne!(text, "");
    assert!(!text.contains("alice@example.com"), "scrubbed before it is stored");
    assert!(stored.segments.iter().all(|s| s.redaction_count > 0 || !s.text.contains('@')));
    // On the chunk clock: speech sent from 0.3 s (0.5 s less the pad).
    assert_eq!(stored.segments[0].start_ts, 1_000_000 + 300 + 200);
    for id in [outside, other] {
        assert_eq!(rig.transcript(id).expect("local").engine, "whisper");
    }
    assert_eq!(rig.local.calls(), 2);
    let seen = rig.host.seen();
    assert_eq!(seen.len(), 1, "one request, for the opted-in chunk");
    assert_eq!(seen[0].method, "POST");
    assert_eq!(&seen[0].body[..4], b"RIFF");
    // 0.3 s to 2.7 s of speech and pad: 2.4 s of 16-bit 16 kHz audio.
    assert_eq!(seen[0].body.len(), 44 + 2_400 * 32);
    assert!(seen[0].headers.iter().any(|(n, v)| n == "content-type" && v == "audio/wav"));
    let records = rig.ledger.records();
    assert_eq!(records.len(), 1, "one ledger row per chunk");
    assert_eq!(records[0].purpose, "cloud_stt");
    assert_eq!(records[0].approval, "meeting:5");
    assert_eq!(records[0].audio_ms, Some(2_400));
    assert_eq!(records[0].provider_id, Some(PROVIDER));
    assert!(!format!("{:?}", records[0]).contains(KEY));
    assert_eq!(rig.pipeline.stats().cloud_transcribed.load(std::sync::atomic::Ordering::SeqCst), 1);
    drop(rig.runtime);
}

/// P2-14 item 5: a provider failure leaves the chunk `transcribe_pending`;
/// the local engine transcribes it; it is never sent again.
#[test]
fn a_provider_failure_falls_back_to_the_local_engine_once() {
    for status in [500, 401, 429] {
        let rig = rig(SttProviderKind::OpenAi);
        rig.route("/v1/audio/transcriptions", status, br#"{"error":{"message":"no"}}"#);
        let id = rig.add(&chunk(Some(OPTED_IN), 1_000_000));
        assert!(!rig.pipeline.transcribe_next(), "the cloud attempt fails");
        assert_eq!(rig.store.pending(), [id], "still pending");
        assert!(rig.pipeline.transcribe_next(), "the local engine takes it");
        assert_eq!(rig.transcript(id).expect("local").engine, "whisper");
        assert_eq!(rig.host.seen().len(), 1, "never sent again");
        let stats = rig.pipeline.stats();
        assert_eq!(stats.cloud_failed.load(std::sync::atomic::Ordering::SeqCst), 1);
        let records = rig.ledger.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, format!("http_{status}"));
        drop(rig.runtime);
    }
}

/// The broker is the last word: a router that offers a client for a meeting
/// the broker does not have opted in sends nothing; Offline mode sends
/// nothing; either way the local engine transcribes the chunk.
#[test]
fn without_the_brokers_opt_in_or_when_offline_nothing_is_sent() {
    let rig = rig(SttProviderKind::Deepgram);
    rig.route(LISTEN, 200, br#"{"results":{"utterances":[]}}"#);
    rig.broker.set_meeting_stt(OPTED_IN, None);
    let id = rig.add(&chunk(Some(OPTED_IN), 1_000_000));
    rig.drain();
    assert_eq!(rig.transcript(id).expect("local").engine, "whisper");
    rig.broker.set_meeting_stt(OPTED_IN, Some(PROVIDER));
    rig.runtime.block_on(rig.broker.set_offline(true, None)).expect("offline");
    let id = rig.add(&chunk(Some(OPTED_IN), 1_010_000));
    rig.drain();
    assert_eq!(rig.transcript(id).expect("local").engine, "whisper");
    assert_eq!(rig.host.seen().len(), 0);
    let outcomes: Vec<_> = rig.ledger.records().into_iter().map(|r| r.outcome).collect();
    assert_eq!(outcomes, ["refused_approval", "refused_offline"]);
    drop(rig.runtime);
}

/// A chunk with no speech span is not sent at all.
#[test]
fn a_chunk_without_speech_is_not_sent() {
    let rig = rig(SttProviderKind::Deepgram);
    let mut silent = chunk(Some(OPTED_IN), 1_000_000);
    silent.speech_spans = Arc::from(Vec::new());
    let id = rig.add(&silent);
    rig.drain();
    assert_eq!(rig.transcript(id).expect("local").engine, "whisper");
    assert!(rig.host.seen().is_empty() && rig.ledger.records().is_empty());
    drop(rig.runtime);
}

/// The client refuses to block a runtime thread, and a deadline in the past
/// times out without waiting.
#[test]
fn the_client_never_blocks_a_runtime_thread() {
    let rig = rig(SttProviderKind::Deepgram);
    let client = CloudSttEngine::new(CloudSttSpec {
        broker: Arc::clone(&rig.broker),
        runtime: rig.runtime.handle().clone(),
        kind: SttProviderKind::Deepgram,
        provider_id: PROVIDER,
        base_url: BASE.to_owned(),
        model: "nova-3".to_owned(),
        key: key(),
        usd_per_minute: 0.0052,
    })
    .expect("client");
    let chunk = chunk(Some(OPTED_IN), 1_000_000);
    let on_runtime = rig.runtime.block_on(async {
        client.transcribe(
            AudioChunkId::from_raw(1),
            &chunk,
            &SttOptions::default(),
            Instant::now() + Duration::from_secs(5),
        )
    });
    assert!(matches!(on_runtime, Err(crate::AudioError::Engine(_))));
    rig.route(LISTEN, 200, br#"{"results":{"utterances":[]}}"#);
    let late = client.transcribe(
        AudioChunkId::from_raw(1),
        &chunk,
        &SttOptions::default(),
        Instant::now().checked_sub(Duration::from_millis(1)).expect("past"),
    );
    assert_eq!(late.expect_err("late"), crate::AudioError::Timeout);
    assert!(CloudSttEngine::new(CloudSttSpec {
        broker: Arc::clone(&rig.broker),
        runtime: rig.runtime.handle().clone(),
        kind: SttProviderKind::Deepgram,
        provider_id: PROVIDER,
        base_url: "http://api.provider.test/v1".to_owned(),
        model: "nova-3".to_owned(),
        key: key(),
        usd_per_minute: 0.0052,
    })
    .is_err());
    drop(rig.runtime);
}

/// The key check: a `GET` with nothing in it, ledgered `cloud_stt` with
/// approval `system`; a refused key is [`CloudSttError::Auth`].
#[test]
fn the_key_check_lists_models_and_reports_a_refused_key() {
    let rig = rig(SttProviderKind::Deepgram);
    rig.route(
        "/v1/models",
        200,
        br#"{"stt":[{"canonical_name":"nova-3","architecture":"nova-3"}]}"#,
    );
    let models = rig
        .runtime
        .block_on(list_stt_models(&rig.broker, SttProviderKind::Deepgram, PROVIDER, BASE, &key()))
        .expect("models");
    assert_eq!(models, ["nova-3"]);
    let seen = rig.host.seen();
    assert_eq!((seen[0].method.as_str(), seen[0].body.len()), ("GET", 0));
    let record = rig.ledger.records().pop().expect("record");
    assert_eq!((record.purpose.as_str(), record.approval.as_str()), ("cloud_stt", "system"));
    rig.route("/v1/models", 401, br#"{"err_code":"INVALID_AUTH"}"#);
    let refused = rig.runtime.block_on(list_stt_models(
        &rig.broker,
        SttProviderKind::Deepgram,
        PROVIDER,
        BASE,
        &key(),
    ));
    assert_eq!(refused.expect_err("401"), CloudSttError::Auth);
    drop(rig.runtime);
}
