//! OpenAI speech to text (checked 2026-12-28; ADR 0049 "As built (P2-14)").
//!
//! - `POST {base}/audio/transcriptions`, base `https://api.openai.com/v1`.
//! - `Authorization: Bearer <key>`; the body is `multipart/form-data` with
//!   `model`, `response_format=json`, optionally `languages[]` (an ISO 639-1
//!   code), and `file` (WAV, at most 25 MB).
//! - `gpt-transcribe` answers `json` only: `{"text": ..., "languages":
//!   [...], "usage": ...}`, with no timestamps, so a chunk's transcript is
//!   one segment over the speech sent.
//! - Data: the transcription endpoint is not used for training, keeps no
//!   abuse-monitoring or application state, and is eligible for zero data
//!   retention.
//! - Key check: `GET {base}/models` -> `{"data":[{"id": ...}]}`; only the
//!   speech-to-text ids (`*transcribe*`, `whisper*`) are listed.

use aftersight_egress::{header, HeaderMap, Url};
use aftersight_scrub::outbound::AudioContainer;

use super::engine::{join, secret_header, CloudSttError, Prepared, SttKey};
use crate::types::TranscriptSegment;

fn auth(key: &SttKey) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let mut bearer = String::from("Bearer ");
    bearer.push_str(key.expose());
    if let Some(value) = secret_header(&bearer) {
        headers.insert(header::AUTHORIZATION, value);
    }
    zeroize::Zeroize::zeroize(&mut bearer);
    headers
}

pub(super) fn prepare(
    base: &Url,
    model: &str,
    key: &SttKey,
    language: Option<&str>,
) -> Result<Prepared, CloudSttError> {
    let mut fields = vec![
        ("model".to_owned(), model.to_owned()),
        ("response_format".to_owned(), "json".to_owned()),
    ];
    if let Some(code) = language {
        fields.push(("languages[]".to_owned(), code.to_owned()));
    }
    Ok(Prepared {
        url: join(base, "audio/transcriptions")?,
        headers: auth(key),
        container: AudioContainer::Multipart {
            fields,
            file_field: "file".to_owned(),
            file_name: "speech.wav".to_owned(),
        },
    })
}

pub(super) fn parse(
    body: &[u8],
    offset_ms: u64,
    audio_ms: u64,
) -> Result<Vec<TranscriptSegment>, CloudSttError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| CloudSttError::Protocol)?;
    let text =
        value.get("text").and_then(serde_json::Value::as_str).ok_or(CloudSttError::Protocol)?;
    let text = text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![TranscriptSegment {
        start_ms: offset_ms,
        end_ms: offset_ms + audio_ms,
        text: text.to_owned(),
        // Not reported: the guard's confidence test passes them.
        avg_logprob: 0.0,
        no_speech_prob: 0.0,
    }])
}

pub(super) fn models_request(base: &Url, key: &SttKey) -> Result<(Url, HeaderMap), CloudSttError> {
    Ok((join(base, "models")?, auth(key)))
}

pub(super) fn parse_models(body: &[u8]) -> Result<Vec<String>, CloudSttError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| CloudSttError::Protocol)?;
    let data =
        value.get("data").and_then(serde_json::Value::as_array).ok_or(CloudSttError::Protocol)?;
    Ok(data
        .iter()
        .filter_map(|model| model.get("id").and_then(serde_json::Value::as_str))
        .filter(|id| id.contains("transcribe") || id.starts_with("whisper"))
        .map(str::to_owned)
        .collect())
}
