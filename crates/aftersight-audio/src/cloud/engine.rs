//! The cloud speech-to-text client: builds the payload through the
//! outbound pipeline, sends it through the egress broker, reads the answer.

use std::sync::Arc;
use std::time::Instant;

use aftersight_core::AudioChunkId;
use aftersight_egress::{CloudAudioRequest, EgressBroker, EgressError, HeaderMap, Url};
use aftersight_scrub::outbound::{build_audio, AudioContainer, AudioSource, OutboundError};
use zeroize::Zeroizing;

use super::{deepgram, openai, CloudTranscriber};
use crate::error::AudioError;
use crate::types::{AudioChunk16k, SttOptions, TranscriptSegment};

/// OpenAI's API base.
pub const OPENAI_STT_API_BASE: &str = "https://api.openai.com/v1";
/// Deepgram's API base.
pub const DEEPGRAM_API_BASE: &str = "https://api.deepgram.com/v1";

/// Largest response read, bytes. A transcript of a 30 s chunk is a few kB.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Largest error body drained (and dropped unread), bytes.
const MAX_ERROR_BYTES: usize = 64 * 1024;

/// The speech-to-text providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SttProviderKind {
    /// OpenAI `POST /v1/audio/transcriptions`.
    OpenAi,
    /// Deepgram `POST /v1/listen` (pre-recorded).
    Deepgram,
}

impl SttProviderKind {
    /// From `cloud_providers.kind`: `stt_openai` or `stt_deepgram`.
    #[must_use]
    pub fn parse(kind: &str) -> Option<Self> {
        match kind {
            "stt_openai" => Some(Self::OpenAi),
            "stt_deepgram" => Some(Self::Deepgram),
            _ => None,
        }
    }

    /// The `cloud_providers.kind` value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "stt_openai",
            Self::Deepgram => "stt_deepgram",
        }
    }

    /// The `transcripts.engine` value.
    #[must_use]
    pub const fn engine_name(self) -> &'static str {
        match self {
            Self::OpenAi => "cloud:openai",
            Self::Deepgram => "cloud:deepgram",
        }
    }

    /// The provider's name, for the meeting banner and consent message.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Deepgram => "Deepgram",
        }
    }

    /// The public API base.
    #[must_use]
    pub const fn api_base(self) -> &'static str {
        match self {
            Self::OpenAi => OPENAI_STT_API_BASE,
            Self::Deepgram => DEEPGRAM_API_BASE,
        }
    }
}

/// An API key in a buffer wiped on drop. Never printed.
pub struct SttKey(Zeroizing<String>);

impl SttKey {
    /// Copies a key (trimmed). `None` when it is empty, too long, or not
    /// printable ASCII (it goes in a header). The caller wipes its own copy.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let trimmed = key.trim();
        let ok =
            (8..=512).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_graphic());
        ok.then(|| Self(Zeroizing::new(trimmed.to_owned())))
    }

    pub(super) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SttKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SttKey(..)")
    }
}

/// Why a cloud transcription or key check failed. Each has a stable code;
/// none carries text from the provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudSttError {
    /// Offline mode is on.
    Offline,
    /// The monthly cloud budget would be passed.
    Budget,
    /// The meeting is not opted in to this provider.
    NotApproved,
    /// The provider said 429.
    RateLimited,
    /// No answer in time.
    Timeout,
    /// The provider refused the key (401, 403).
    Auth,
    /// The provider refused the request (400, 404, 413, 415, 422).
    Rejected,
    /// The provider failed (5xx).
    Provider,
    /// A response that could not be read.
    Protocol,
    /// The egress broker refused or could not send it.
    Refused,
    /// The outbound pipeline refused the chunk (no meeting, no speech, too
    /// large).
    Outbound,
    /// The base URL or model is not valid.
    Config,
}

impl CloudSttError {
    /// Stable code: `AS-CLOUDSTT-001` to `AS-CLOUDSTT-012`.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Offline => "AS-CLOUDSTT-001",
            Self::Budget => "AS-CLOUDSTT-002",
            Self::NotApproved => "AS-CLOUDSTT-003",
            Self::RateLimited => "AS-CLOUDSTT-004",
            Self::Timeout => "AS-CLOUDSTT-005",
            Self::Auth => "AS-CLOUDSTT-006",
            Self::Rejected => "AS-CLOUDSTT-007",
            Self::Provider => "AS-CLOUDSTT-008",
            Self::Protocol => "AS-CLOUDSTT-009",
            Self::Refused => "AS-CLOUDSTT-010",
            Self::Outbound => "AS-CLOUDSTT-011",
            Self::Config => "AS-CLOUDSTT-012",
        }
    }

    /// The API's `cloud_code` for it (the cloud chat codes, P2-13).
    #[must_use]
    pub const fn cloud_code(self) -> &'static str {
        match self {
            Self::Offline => "cloud_offline",
            Self::Budget => "cloud_budget",
            Self::NotApproved => "cloud_not_approved",
            Self::RateLimited => "cloud_rate_limited",
            Self::Timeout => "cloud_timeout",
            Self::Auth => "cloud_auth",
            Self::Rejected => "cloud_rejected",
            Self::Provider => "cloud_provider_error",
            Self::Protocol => "cloud_protocol",
            Self::Refused | Self::Outbound => "cloud_refused",
            Self::Config => "cloud_not_configured",
        }
    }

    /// A fixed sentence.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Offline => "Offline mode is on",
            Self::Budget => "the monthly cloud budget would be passed",
            Self::NotApproved => "this meeting is not opted in to cloud transcription",
            Self::RateLimited => "the speech-to-text provider is rate limiting requests",
            Self::Timeout => "the speech-to-text provider did not answer in time",
            Self::Auth => "the speech-to-text provider refused the API key",
            Self::Rejected => "the speech-to-text provider refused the request",
            Self::Provider => "the speech-to-text provider failed to answer",
            Self::Protocol => "the speech-to-text provider sent a response that could not be read",
            Self::Refused => "the request was refused before it was sent",
            Self::Outbound => "the chunk cannot be sent",
            Self::Config => "the speech-to-text provider is not configured correctly",
        }
    }

    fn into_audio(self) -> AudioError {
        match self {
            Self::Timeout => AudioError::Timeout,
            other => AudioError::Engine(other.message()),
        }
    }

    fn from_egress(error: &EgressError) -> Self {
        match error {
            EgressError::Offline => Self::Offline,
            EgressError::Budget => Self::Budget,
            EgressError::Approval => Self::NotApproved,
            _ => Self::Refused,
        }
    }

    fn from_status(status: u16) -> Self {
        match status {
            401 | 403 => Self::Auth,
            429 => Self::RateLimited,
            400..=499 => Self::Rejected,
            _ => Self::Provider,
        }
    }

    fn from_outbound(_: OutboundError) -> Self {
        Self::Outbound
    }
}

impl std::fmt::Display for CloudSttError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({})", self.message(), self.code())
    }
}

impl std::error::Error for CloudSttError {}

/// What a client is built from.
pub struct CloudSttSpec {
    /// The one outbound path.
    pub broker: Arc<EgressBroker>,
    /// The daemon's runtime; the STT worker (a plain thread) blocks on it.
    pub runtime: tokio::runtime::Handle,
    /// Which provider.
    pub kind: SttProviderKind,
    /// `cloud_providers.id`.
    pub provider_id: i64,
    /// `cloud_providers.base_url`.
    pub base_url: String,
    /// The chosen model.
    pub model: String,
    /// The provider's key.
    pub key: SttKey,
    /// From the price table; counted against the monthly budget.
    pub usd_per_minute: f64,
}

/// A cloud speech-to-text client for one provider.
pub struct CloudSttEngine {
    spec: CloudSttSpec,
    base: Url,
}

impl std::fmt::Debug for CloudSttEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CloudSttEngine")
            .field("kind", &self.spec.kind)
            .field("provider_id", &self.spec.provider_id)
            .finish_non_exhaustive()
    }
}

/// A request ready for the broker, less its audio.
pub(super) struct Prepared {
    pub(super) url: Url,
    pub(super) headers: HeaderMap,
    pub(super) container: AudioContainer,
}

/// A model id: 1 to 200 printable ASCII characters, no spaces.
fn valid_model(model: &str) -> bool {
    (1..=200).contains(&model.len()) && model.bytes().all(|b| b.is_ascii_graphic())
}

/// ISO 639-1 (or -3) code, lowercase.
pub(super) fn language_code(options: &SttOptions) -> Option<&str> {
    options.language.as_deref().filter(|code| {
        (2..=3).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_lowercase())
    })
}

/// A header value marked sensitive (kept out of any debug output).
pub(super) fn secret_header(value: &str) -> Option<aftersight_egress::header::HeaderValue> {
    let mut value = aftersight_egress::header::HeaderValue::from_str(value).ok()?;
    value.set_sensitive(true);
    Some(value)
}

/// `{base}/{path}`.
pub(super) fn join(base: &Url, path: &str) -> Result<Url, CloudSttError> {
    let mut text = base.as_str().trim_end_matches('/').to_owned();
    text.push('/');
    text.push_str(path);
    Url::parse(&text).map_err(|_| CloudSttError::Config)
}

fn parse_base(raw: &str) -> Result<Url, CloudSttError> {
    let url = Url::parse(raw).map_err(|_| CloudSttError::Config)?;
    if url.scheme() != "https" || url.domain().is_none() {
        return Err(CloudSttError::Config);
    }
    Ok(url)
}

/// Milliseconds to whole micro-dollars, rounded up.
pub(super) fn cost_micro_usd(audio_ms: u64, usd_per_minute: f64) -> u64 {
    if !usd_per_minute.is_finite() || usd_per_minute <= 0.0 {
        return 0;
    }
    // Precision: a chunk is at most minutes long; the product is far below
    // 2^52.
    #[allow(clippy::cast_precision_loss)]
    let minutes = audio_ms as f64 / 60_000.0;
    let micro = (minutes * usd_per_minute * 1_000_000.0).ceil();
    // Non-negative and bounded by the line above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let micro = micro as u64;
    micro
}

/// Reads a response: the body of a success (capped), or the status
/// mapped to an error with the body drained unread.
async fn read_response(
    mut response: aftersight_egress::Response,
) -> Result<Vec<u8>, CloudSttError> {
    let status = response.status();
    let cap = if status.is_success() { MAX_RESPONSE_BYTES } else { MAX_ERROR_BYTES };
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > cap {
                    return Err(if status.is_success() {
                        CloudSttError::Protocol
                    } else {
                        CloudSttError::from_status(status.as_u16())
                    });
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) if !status.is_success() => break,
            Err(error) => return Err(CloudSttError::from_egress(&error)),
        }
    }
    if status.is_success() {
        Ok(body)
    } else {
        Err(CloudSttError::from_status(status.as_u16()))
    }
}

impl CloudSttEngine {
    /// A client for `spec`.
    ///
    /// # Errors
    ///
    /// [`CloudSttError::Config`] for a base URL that is not `https` on a
    /// domain name, or a model id that is not valid.
    pub fn new(spec: CloudSttSpec) -> Result<Self, CloudSttError> {
        let base = parse_base(&spec.base_url)?;
        if !valid_model(&spec.model) {
            return Err(CloudSttError::Config);
        }
        Ok(Self { spec, base })
    }

    fn prepare(&self, options: &SttOptions) -> Result<Prepared, CloudSttError> {
        let language = language_code(options);
        match self.spec.kind {
            SttProviderKind::OpenAi => {
                openai::prepare(&self.base, &self.spec.model, &self.spec.key, language)
            }
            SttProviderKind::Deepgram => {
                deepgram::prepare(&self.base, &self.spec.model, &self.spec.key, language)
            }
        }
    }

    fn parse(
        &self,
        body: &[u8],
        offset_ms: u64,
        audio_ms: u64,
    ) -> Result<Vec<TranscriptSegment>, CloudSttError> {
        match self.spec.kind {
            SttProviderKind::OpenAi => openai::parse(body, offset_ms, audio_ms),
            SttProviderKind::Deepgram => deepgram::parse(body, offset_ms, audio_ms),
        }
    }

    /// Sends one chunk and reads its transcript.
    ///
    /// # Errors
    ///
    /// A [`CloudSttError`].
    pub async fn transcribe_async(
        &self,
        id: AudioChunkId,
        chunk: &AudioChunk16k,
        options: &SttOptions,
    ) -> Result<Vec<TranscriptSegment>, CloudSttError> {
        let Prepared { url, headers, container } = self.prepare(options)?;
        // Decrypted samples in memory only: encoded here, sent, wiped.
        let audio = build_audio(
            AudioSource {
                meeting_id: chunk.meeting.map(aftersight_core::MeetingId::as_raw),
                chunk_id: id.as_raw(),
                samples: &chunk.samples,
                speech_spans: &chunk.speech_spans,
            },
            &container,
        )
        .map_err(CloudSttError::from_outbound)?;
        let offset_ms = audio.offset_ms();
        let audio_ms = audio.audio_ms();
        let mut headers = headers;
        if let Ok(value) = aftersight_egress::header::HeaderValue::from_str(audio.content_type()) {
            headers.insert(aftersight_egress::header::CONTENT_TYPE, value);
        }
        let request = CloudAudioRequest {
            provider_id: self.spec.provider_id,
            url,
            headers,
            est_cost_micro_usd: cost_micro_usd(audio_ms, self.spec.usd_per_minute),
            audio,
        };
        let response = self
            .spec
            .broker
            .send_audio(request)
            .await
            .map_err(|error| CloudSttError::from_egress(&error))?;
        let body = read_response(response).await?;
        self.parse(&body, offset_ms, audio_ms)
    }
}

impl CloudTranscriber for CloudSttEngine {
    fn name(&self) -> &'static str {
        self.spec.kind.engine_name()
    }

    fn model_id(&self) -> String {
        self.spec.model.clone()
    }

    fn transcribe(
        &self,
        id: AudioChunkId,
        chunk: &AudioChunk16k,
        options: &SttOptions,
        deadline: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError> {
        // The STT worker is a plain thread, never a runtime worker: blocking
        // on the daemon's runtime here is allowed.
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(AudioError::Engine("cloud speech-to-text cannot run on a runtime thread"));
        }
        let deadline = tokio::time::Instant::from_std(deadline);
        self.spec
            .runtime
            .block_on(async {
                tokio::time::timeout_at(deadline, self.transcribe_async(id, chunk, options)).await
            })
            .map_err(|_| AudioError::Timeout)?
            .map_err(CloudSttError::into_audio)
    }
}

/// The provider's speech-to-text models, with `key`: the key check (a `GET`
/// with nothing of the user's in it, ledgered as `cloud_stt`, approval
/// `system`).
///
/// # Errors
///
/// A [`CloudSttError`]: [`CloudSttError::Auth`] when the provider refused
/// the key.
pub async fn list_stt_models(
    broker: &EgressBroker,
    kind: SttProviderKind,
    provider_id: i64,
    base_url: &str,
    key: &SttKey,
) -> Result<Vec<String>, CloudSttError> {
    let base = parse_base(base_url)?;
    let (url, headers) = match kind {
        SttProviderKind::OpenAi => openai::models_request(&base, key)?,
        SttProviderKind::Deepgram => deepgram::models_request(&base, key)?,
    };
    let response = broker
        .stt_account_get(provider_id, url, headers)
        .await
        .map_err(|error| CloudSttError::from_egress(&error))?;
    let body = read_response(response).await?;
    let mut models = match kind {
        SttProviderKind::OpenAi => openai::parse_models(&body)?,
        SttProviderKind::Deepgram => deepgram::parse_models(&body)?,
    };
    models.retain(|model| valid_model(model));
    models.sort();
    models.dedup();
    Ok(models)
}
