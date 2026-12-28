//! Deepgram pre-recorded speech to text (checked 2026-12-28; ADR 0049 "As
//! built (P2-14)").
//!
//! - `POST {base}/listen`, base `https://api.deepgram.com/v1`, with the WAV
//!   file as the body (`Content-Type: audio/wav`).
//! - `Authorization: Token <key>`.
//! - Query: `model`, `language` (an ISO 639-1 code, or `multi` to detect),
//!   `punctuate=true`, `smart_format=true`, `utterances=true`, and always
//!   `mip_opt_out=true`: without it a request joins Deepgram's Model
//!   Improvement Program and the audio is kept; with it no audio or
//!   transcript is kept once the response is sent.
//! - Answer: `results.utterances[]` (`start`, `end` in seconds,
//!   `transcript`); without utterances, `results.channels[0]
//!   .alternatives[0].transcript` as one segment.
//! - Key check: `GET {base}/models` -> `{"stt":[{"canonical_name": ...,
//!   "architecture": ...}], ...}`.

use aftersight_egress::{header, HeaderMap, Url};
use aftersight_scrub::outbound::AudioContainer;
use serde_json::Value;

use super::engine::{join, secret_header, CloudSttError, Prepared, SttKey};
use crate::types::TranscriptSegment;

fn auth(key: &SttKey) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let mut token = String::from("Token ");
    token.push_str(key.expose());
    if let Some(value) = secret_header(&token) {
        headers.insert(header::AUTHORIZATION, value);
    }
    zeroize::Zeroize::zeroize(&mut token);
    headers
}

pub(super) fn prepare(
    base: &Url,
    model: &str,
    key: &SttKey,
    language: Option<&str>,
) -> Result<Prepared, CloudSttError> {
    let mut url = join(base, "listen")?;
    url.query_pairs_mut()
        .append_pair("model", model)
        .append_pair("language", language.unwrap_or("multi"))
        .append_pair("punctuate", "true")
        .append_pair("smart_format", "true")
        .append_pair("utterances", "true")
        .append_pair("mip_opt_out", "true");
    Ok(Prepared { url, headers: auth(key), container: AudioContainer::Wav })
}

/// Seconds (a float) to milliseconds, clamped to the audio sent.
fn ms(seconds: Option<f64>, audio_ms: u64) -> Option<u64> {
    let seconds = seconds.filter(|s| s.is_finite() && *s >= 0.0)?;
    // Non-negative, and clamped below.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let value = (seconds * 1000.0).round() as u64;
    Some(value.min(audio_ms))
}

pub(super) fn parse(
    body: &[u8],
    offset_ms: u64,
    audio_ms: u64,
) -> Result<Vec<TranscriptSegment>, CloudSttError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| CloudSttError::Protocol)?;
    let results = value.get("results").ok_or(CloudSttError::Protocol)?;
    let segment = |start: u64, end: u64, text: &str| TranscriptSegment {
        start_ms: offset_ms + start,
        end_ms: offset_ms + end.max(start),
        text: text.trim().to_owned(),
        // Not reported per utterance as a log-probability: the guard's
        // confidence test passes them.
        avg_logprob: 0.0,
        no_speech_prob: 0.0,
    };
    if let Some(utterances) = results.get("utterances").and_then(Value::as_array) {
        let mut out = Vec::new();
        for utterance in utterances {
            let text = utterance
                .get("transcript")
                .and_then(Value::as_str)
                .ok_or(CloudSttError::Protocol)?;
            let start = ms(utterance.get("start").and_then(Value::as_f64), audio_ms)
                .ok_or(CloudSttError::Protocol)?;
            let end = ms(utterance.get("end").and_then(Value::as_f64), audio_ms)
                .ok_or(CloudSttError::Protocol)?;
            if !text.trim().is_empty() {
                out.push(segment(start, end, text));
            }
        }
        out.sort_by_key(|segment| segment.start_ms);
        return Ok(out);
    }
    let text = results
        .get("channels")
        .and_then(|channels| channels.get(0))
        .and_then(|channel| channel.get("alternatives"))
        .and_then(|alternatives| alternatives.get(0))
        .and_then(|alternative| alternative.get("transcript"))
        .and_then(Value::as_str)
        .ok_or(CloudSttError::Protocol)?;
    Ok(if text.trim().is_empty() { Vec::new() } else { vec![segment(0, audio_ms, text)] })
}

pub(super) fn models_request(base: &Url, key: &SttKey) -> Result<(Url, HeaderMap), CloudSttError> {
    Ok((join(base, "models")?, auth(key)))
}

pub(super) fn parse_models(body: &[u8]) -> Result<Vec<String>, CloudSttError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| CloudSttError::Protocol)?;
    let stt = value.get("stt").and_then(Value::as_array).ok_or(CloudSttError::Protocol)?;
    Ok(stt
        .iter()
        .flat_map(|model| {
            ["canonical_name", "architecture"]
                .into_iter()
                .filter_map(|field| model.get(field).and_then(Value::as_str))
        })
        .map(str::to_owned)
        .collect())
}
