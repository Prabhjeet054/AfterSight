//! P2-14: one real speech-to-text call to each provider, with the user's own
//! test keys. `#[ignore]`d: they need a key, cost a fraction of a cent, and
//! send the WAV you give them to the provider. Use a recording of your own
//! voice reading something harmless, or a synthetic one:
//!
//! ```sh
//! say -o /tmp/stt-live.wav --data-format=LEI16@16000 "The quarterly review moved to Thursday."
//! # TP2-14 item 4, with the test card number every payment sandbox accepts:
//! say -o /tmp/stt-card.wav --data-format=LEI16@16000 "My card number is 4111 1111 1111 1111."
//! chmod 600 ~/keys/deepgram-test.txt
//! AFTERSIGHT_LIVE_STT_WAV=/tmp/stt-live.wav AFTERSIGHT_LIVE_STT_EXPECT=thursday \
//! AFTERSIGHT_LIVE_DEEPGRAM_KEY_FILE=~/keys/deepgram-test.txt AFTERSIGHT_LIVE_DEEPGRAM_MODEL=nova-3 \
//!   cargo nextest run -p aftersight-daemon --test live_cloud_stt --run-ignored only -E 'test(deepgram)' --no-capture
//! ```
//!
//! | Variable | Meaning |
//! |---|---|
//! | `AFTERSIGHT_LIVE_STT_WAV` | 16 kHz mono 16-bit PCM WAV, at most a few minutes |
//! | `AFTERSIGHT_LIVE_STT_EXPECT` | optional: a word the transcript must contain (case ignored) |
//! | `AFTERSIGHT_LIVE_STT_CARD` | optional, `1`: the WAV speaks a test card number (TP2-14 item 4); the transcript must hold it and the scrubbed text must not |
//! | `AFTERSIGHT_LIVE_<P>_KEY_FILE` | path of a mode-0600 key file, `<P>` = `OPENAI` or `DEEPGRAM` |
//! | `AFTERSIGHT_LIVE_<P>_MODEL` | the model id, e.g. `gpt-transcribe` or `nova-3` |
//!
//! Each call goes through the production broker (system trust, real DNS,
//! the public-address rule) under a meeting opt-in. It checks: the provider's
//! model list holds the model (the key check), a transcript comes back, one
//! `ok` ledger row under `meeting:<id>` with the provider and the audio
//! length, and a second meeting that did not opt in is refused before
//! anything is sent. Run sheet: `docs/testing/cloud-providers.md`.

#![cfg(feature = "cloud-providers")]

use std::path::Path;
use std::sync::Arc;

use aftersight_audio::cloud::{
    list_stt_models, CloudSttEngine, CloudSttError, CloudSttSpec, SttKey, SttProviderKind,
};
use aftersight_audio::{AudioChunk16k, AudioDeviceId, DeviceKind, SttOptions};
use aftersight_config::CloudApproval;
use aftersight_core::{AudioChunkId, MeetingId, SystemClock};
use aftersight_egress::{CloudKind, EgressBroker, EgressConfig, MemoryAudit, MemoryLedger, Url};

const PROVIDER_ID: i64 = 7;
const MEETING: i64 = 42;

fn env(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("set {name}"))
}

fn read_key(path: &Path) -> Result<SttKey, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(path)
            .map_err(|_| "the key file could not be read".to_owned())?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!("the key file is mode {:o}; chmod 600 it", mode & 0o777));
        }
    }
    let text = zeroize::Zeroizing::new(
        std::fs::read_to_string(path).map_err(|_| "the key file could not be read".to_owned())?,
    );
    SttKey::new(&text).ok_or_else(|| "the key file does not hold one key".to_owned())
}

/// The samples of a 16 kHz mono PCM16 WAV.
fn read_wav(path: &Path) -> Result<Vec<f32>, String> {
    let bytes = std::fs::read(path).map_err(|_| "the WAV could not be read".to_owned())?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a WAV file".to_owned());
    }
    let mut at = 12;
    let mut format_ok = false;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]])
            as usize;
        let body = bytes.get(at + 8..at + 8 + size).ok_or("a truncated WAV")?;
        if id == b"fmt " && body.len() >= 16 {
            let tag = u16::from_le_bytes([body[0], body[1]]);
            let channels = u16::from_le_bytes([body[2], body[3]]);
            let rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            let bits = u16::from_le_bytes([body[14], body[15]]);
            format_ok = tag == 1 && channels == 1 && rate == 16_000 && bits == 16;
        }
        if id == b"data" {
            if !format_ok {
                return Err("the WAV must be 16 kHz mono 16-bit PCM".to_owned());
            }
            return Ok(body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32_768.0)
                .collect());
        }
        at += 8 + size + (size & 1);
    }
    Err("the WAV has no data".to_owned())
}

async fn run(kind: SttProviderKind, env_name: &str) {
    let fail = |error: String| -> ! { panic!("{error}") };
    let key = read_key(Path::new(
        &env(&format!("AFTERSIGHT_LIVE_{env_name}_KEY_FILE")).unwrap_or_else(|e| fail(e)),
    ))
    .unwrap_or_else(|e| fail(e));
    let model = env(&format!("AFTERSIGHT_LIVE_{env_name}_MODEL")).unwrap_or_else(|e| fail(e));
    let samples = read_wav(Path::new(&env("AFTERSIGHT_LIVE_STT_WAV").unwrap_or_else(|e| fail(e))))
        .unwrap_or_else(|e| fail(e));
    let expect = std::env::var("AFTERSIGHT_LIVE_STT_EXPECT").ok();

    let ledger = Arc::new(MemoryLedger::new());
    let broker = Arc::new(
        EgressBroker::new(
            EgressConfig { offline: false, ..EgressConfig::default() },
            Arc::clone(&ledger) as _,
            Arc::new(MemoryAudit::default()),
            Arc::new(SystemClock),
        )
        .expect("broker"),
    );
    let base = kind.api_base();
    broker
        .set_cloud_endpoint(CloudKind::Stt, PROVIDER_ID, &Url::parse(base).expect("base"))
        .expect("endpoint");
    broker.set_cloud_policy(1, CloudApproval::Preview);
    broker.set_meeting_stt(MEETING, Some(PROVIDER_ID));

    let models =
        list_stt_models(&broker, kind, PROVIDER_ID, base, &key).await.expect("the key check");
    assert!(models.contains(&model), "{model} is not in the provider's list: {models:?}");

    let engine = CloudSttEngine::new(CloudSttSpec {
        broker: Arc::clone(&broker),
        runtime: tokio::runtime::Handle::current(),
        kind,
        provider_id: PROVIDER_ID,
        base_url: base.to_owned(),
        model: model.clone(),
        key,
        usd_per_minute: 0.0052,
    })
    .expect("engine");
    let length_ms = u32::try_from(samples.len() / 16).expect("length");
    let chunk = |meeting: i64| AudioChunk16k {
        device: AudioDeviceId::from_uid("live-test"),
        kind: DeviceKind::Mic,
        start_ts: 0,
        samples: Arc::from(samples.clone()),
        speech_ms: u64::from(length_ms),
        speech_spans: Arc::from(vec![(0, length_ms)]),
        meeting: Some(MeetingId::from_raw(meeting)),
    };
    let options = SttOptions { language: Some("en".to_owned()) };

    let segments = engine
        .transcribe_async(AudioChunkId::from_raw(1), &chunk(MEETING), &options)
        .await
        .expect("a transcript");
    let text: String = segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ");
    println!("{} segment(s): {text}", segments.len());
    assert_ne!(text.trim(), "", "an empty transcript");
    if std::env::var("AFTERSIGHT_LIVE_STT_CARD").as_deref() == Ok("1") {
        // What the pipeline stores is the scrubbed text (Strict, its default).
        let digits: String = text.chars().filter(char::is_ascii_digit).collect();
        assert!(digits.contains("4111111111111111"), "the provider heard the number: {text}");
        let stored =
            aftersight_scrub::scrub_spoken(&text, aftersight_scrub::ScrubLevel::Strict).text;
        let left: String = stored.chars().filter(char::is_ascii_digit).collect();
        assert!(!left.contains("4111111111111111"), "stored unredacted: {stored}");
        println!("stored: {stored}");
    }
    if let Some(word) = expect {
        assert!(
            text.to_lowercase().contains(&word.to_lowercase()),
            "no \"{word}\" in the transcript"
        );
    }

    // A meeting that did not opt in is refused before anything is sent.
    let refused =
        engine.transcribe_async(AudioChunkId::from_raw(2), &chunk(MEETING + 1), &options).await;
    assert!(matches!(refused, Err(CloudSttError::Refused)), "{refused:?}");

    let rows: Vec<_> =
        ledger.records().into_iter().filter(|row| row.approval.starts_with("meeting:")).collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(
        (row.purpose.as_str(), row.approval.as_str(), row.outcome.as_str()),
        ("cloud_stt", "meeting:42", "ok")
    );
    assert_eq!((row.provider_id, row.data_classes), (Some(PROVIDER_ID), 16));
    assert!(row.audio_ms.is_some_and(|ms| ms > 0 && ms <= u64::from(length_ms)), "{row:?}");
    assert!(row.bytes_out > 44 && row.bytes_in > 0, "{row:?}");
    let refusals = ledger.records().iter().filter(|row| row.outcome != "ok").count();
    println!("ledger: {} row(s), {refusals} refused", ledger.records().len());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real call: needs AFTERSIGHT_LIVE_OPENAI_* and AFTERSIGHT_LIVE_STT_WAV"]
async fn openai_transcribes_one_chunk() {
    run(SttProviderKind::OpenAi, "OPENAI").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real call: needs AFTERSIGHT_LIVE_DEEPGRAM_* and AFTERSIGHT_LIVE_STT_WAV"]
async fn deepgram_transcribes_one_chunk() {
    run(SttProviderKind::Deepgram, "DEEPGRAM").await;
}
