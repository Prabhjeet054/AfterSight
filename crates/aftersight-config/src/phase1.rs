//! Phase 1 settings sections: audio, consent, search, llm, governor.
//!
//! Every default is the private choice: audio off, consent unset, chat off,
//! Ollama on loopback only. See `docs/adr/0021-audio-off-by-default-and-consent.md`
//! and `docs/adr/0027-local-llm-via-ollama.md`.

use serde::{Deserialize, Serialize};

/// Jurisdiction value meaning the user has not picked one. Audio cannot be on.
pub const JURISDICTION_UNSET: &str = "unset";

/// Version of the biometric (voiceprint) notice in `docs/LEGAL_AUDIO.md`
/// that `audio.remember_speakers` needs acknowledged. Raise it when the
/// notice text changes, so the user sees the new text before voiceprints
/// are kept again.
pub const BIOMETRIC_NOTICE_VERSION: u32 = 1;

/// Version of the meeting consent notice in `docs/LEGAL_AUDIO.md`. A
/// meeting's system audio (other people's voices) is kept only under a
/// `meeting_notice` acknowledgement of this version or later for the user's
/// jurisdiction. Raise it when the notice text changes.
pub const MEETING_NOTICE_VERSION: u32 = 1;

/// Version of the "Turn on audio" text (what is recorded, other people's
/// voices, the user's legal responsibilities). Audio cannot be enabled with
/// `consent.notice_text_version` below it. Raise it when the text changes.
pub const AUDIO_NOTICE_VERSION: u32 = 1;

/// Version of the confirmation shown before `always` mode, which can record
/// conversations the user is not part of. `always` needs
/// `consent.always_mode_version` at or above it.
pub const ALWAYS_MODE_NOTICE_VERSION: u32 = 1;

/// The default Ollama address. Only loopback addresses are accepted.
pub const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";

/// The default speech-to-text model id from the model manifest.
pub const DEFAULT_STT_MODEL: &str = "whisper-small";

/// Most entries `audio.excluded_bundle_ids_audio` may hold.
pub const MAX_AUDIO_EXCLUDED_BUNDLE_IDS: usize = 512;

/// Audio capture. Off by default; turning it on needs the consent flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct AudioSettings {
    /// When false, no audio device is opened and nothing is recorded.
    pub enabled: bool,
    /// When audio may be recorded.
    pub mode: AudioMode,
    /// `"default"` (the system default input) or a list of device uid hashes.
    pub devices: AudioDevices,
    /// Record system audio (what the Mac plays) while audio is enabled.
    /// `mic_only` mode never records system audio, whatever this says.
    pub system_audio: bool,
    /// Bundle ids whose sound is never recorded from system audio.
    #[cfg_attr(feature = "openapi", schema(max_items = 512))]
    pub excluded_bundle_ids_audio: Vec<String>,
    /// `"auto"` or an ISO 639-1 language code such as `"en"`.
    pub language: String,
    /// Speech-to-text engine. Both run on the device.
    pub stt_engine: SttEngine,
    /// Model id from the signed model manifest.
    pub stt_model: String,
    /// Days to keep audio files. At most `retention.keep_days`.
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 365))]
    pub keep_audio_days: u32,
    /// Days to keep transcripts. Absent means `retention.keep_days`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 3_650))]
    pub keep_transcripts_days: Option<u32>,
    /// Keep speaker voiceprints (embeddings) after a meeting, so a voice is
    /// recognised in later meetings. Off: voiceprints are deleted when the
    /// meeting ends and speaker labels are per meeting. Biometric data: on
    /// needs `consent.biometric_notice_version` acknowledged.
    pub remember_speakers: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: AudioMode::MeetingsOnly,
            devices: AudioDevices::Default,
            system_audio: true,
            excluded_bundle_ids_audio: Vec::new(),
            language: "auto".to_owned(),
            stt_engine: SttEngine::Whisper,
            stt_model: DEFAULT_STT_MODEL.to_owned(),
            keep_audio_days: 7,
            keep_transcripts_days: None,
            remember_speakers: false,
        }
    }
}

impl AudioSettings {
    /// Days transcripts are kept, resolving an absent value to `keep_days`.
    #[must_use]
    pub fn effective_keep_transcripts_days(&self, keep_days: u32) -> u32 {
        self.keep_transcripts_days.unwrap_or(keep_days)
    }
}

/// When audio is recorded. Ordered from narrowest to broadest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    /// The microphone only, never system audio.
    MicOnly,
    /// Only while a meeting is detected. The microphone is released between meetings.
    #[default]
    MeetingsOnly,
    /// Whenever audio is enabled.
    Always,
}

impl AudioMode {
    /// Higher records more. Used to tell a broadening change from a narrowing one.
    #[must_use]
    pub const fn breadth(self) -> u8 {
        match self {
            Self::MicOnly => 0,
            Self::MeetingsOnly => 1,
            Self::Always => 2,
        }
    }
}

/// Which input devices to record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AudioDevices {
    /// The system default input device.
    #[default]
    Default,
    /// These devices, by the SHA-256 hash of their CoreAudio UID (64 hex characters).
    List(Vec<String>),
}

/// Speech-to-text engine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SttEngine {
    /// whisper.cpp with Metal. The default.
    #[default]
    Whisper,
    /// NVIDIA Parakeet via ONNX Runtime. Falls back to Whisper if its model is missing.
    Parakeet,
}

/// What the user acknowledged before audio was turned on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct ConsentSettings {
    /// ISO 3166-1 or 3166-2 code from `docs/LEGAL_AUDIO.md` (such as `US-CA`), or `"unset"`.
    pub jurisdiction: String,
    /// Version of the consent notice text the user acknowledged. `0` means none.
    pub notice_text_version: u32,
    /// Version of the biometric (voiceprint) notice the user acknowledged
    /// before turning on `audio.remember_speakers`. `0` means none.
    pub biometric_notice_version: u32,
    /// What a meeting start shows. `always_ask` shows the consent banner even
    /// where one-party consent is the law; nothing makes it looser than the
    /// jurisdiction's rule.
    pub meeting_notice: MeetingNoticeLevel,
    /// Version of the `always` mode confirmation the user accepted. `0` means
    /// none; `always` mode needs [`ALWAYS_MODE_NOTICE_VERSION`].
    pub always_mode_version: u32,
}

/// How strict the meeting notice is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MeetingNoticeLevel {
    /// The consent banner in all-party (and mixed or unclear) places, a
    /// smaller reminder in one-party places.
    #[default]
    ByJurisdiction,
    /// The consent banner at every meeting.
    AlwaysAsk,
}

impl Default for ConsentSettings {
    fn default() -> Self {
        Self {
            jurisdiction: JURISDICTION_UNSET.to_owned(),
            notice_text_version: 0,
            biometric_notice_version: 0,
            meeting_notice: MeetingNoticeLevel::ByJurisdiction,
            always_mode_version: 0,
        }
    }
}

/// Local semantic and hybrid search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct SearchSettings {
    /// Build and query the local vector index.
    pub semantic_enabled: bool,
    /// Embedding model id from the manifest, or `"default"`.
    pub embed_model: String,
    /// Weight of semantic results in hybrid ranking, 0.0 (keyword only) to 1.0.
    #[cfg_attr(feature = "openapi", schema(minimum = 0.0, maximum = 1.0))]
    pub hybrid_alpha: f64,
    /// Most vectors kept in the index. Past it the oldest chunks lose their
    /// vectors first; their text stays keyword-searchable.
    #[cfg_attr(feature = "openapi", schema(minimum = 1_000, maximum = 50_000_000))]
    pub max_vectors: u64,
}

/// Default of `search.max_vectors`.
pub const DEFAULT_MAX_VECTORS: u64 = 2_000_000;
/// Allowed range of `search.max_vectors`.
pub const MAX_VECTORS_RANGE: std::ops::RangeInclusive<u64> = 1_000..=50_000_000;

impl Default for SearchSettings {
    fn default() -> Self {
        Self {
            semantic_enabled: true,
            embed_model: "default".to_owned(),
            hybrid_alpha: 0.5,
            max_vectors: DEFAULT_MAX_VECTORS,
        }
    }
}

// `hybrid_alpha` is validated to be finite, so equality is total for every
// value that passes validation.
impl Eq for SearchSettings {}

/// Local chat. Off by default; reached only on loopback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct LlmSettings {
    /// When false, the ask endpoints return a stable "disabled" error.
    pub enabled: bool,
    /// The only provider in Phase 1. There is no cloud provider.
    pub provider: LlmProvider,
    /// Ollama base URL. Must be `http://` on `127.0.0.1`, `[::1]`, or `localhost`.
    pub ollama_url: String,
    /// Model name chosen by the user from the installed Ollama models. No default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// SHA-256 digest Ollama reported for `model` when the user chose it: 64
    /// lowercase hex characters. Every request checks it (ADR 0027); a model
    /// replaced under the same name is refused until re-confirmed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_digest: Option<String>,
    /// Most tokens of retrieved context in one prompt.
    #[cfg_attr(feature = "openapi", schema(minimum = 512, maximum = 131_072))]
    pub max_context_tokens: u32,
}

impl Default for LlmSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: LlmProvider::Ollama,
            ollama_url: DEFAULT_OLLAMA_URL.to_owned(),
            model: None,
            model_digest: None,
            max_context_tokens: 8_192,
        }
    }
}

/// Chat model runtime. Phase 1 has exactly one, on the device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum LlmProvider {
    /// Ollama on loopback.
    #[default]
    Ollama,
}

/// Background ML budgets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct GovernorSettings {
    /// On battery below this percentage, embeddings and backfill pause.
    #[cfg_attr(feature = "openapi", schema(minimum = 0, maximum = 100))]
    pub pause_ml_on_battery_below: u32,
    /// Most ML jobs that run at once.
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 64))]
    pub max_ml_cores: u32,
    /// Back off ML work when the Mac reports thermal pressure.
    pub thermal_backoff: bool,
}

impl Default for GovernorSettings {
    fn default() -> Self {
        Self { pause_ml_on_battery_below: 30, max_ml_cores: 2, thermal_backoff: true }
    }
}

/// True for `"unset"` or an ISO 3166 code: two uppercase letters, optionally
/// followed by `-` and one to three uppercase letters or digits.
#[must_use]
pub fn valid_jurisdiction(value: &str) -> bool {
    if value == JURISDICTION_UNSET {
        return true;
    }
    let (country, subdivision) = match value.split_once('-') {
        Some((country, subdivision)) => (country, Some(subdivision)),
        None => (value, None),
    };
    let country_ok = country.len() == 2 && country.bytes().all(|b| b.is_ascii_uppercase());
    let subdivision_ok = subdivision.is_none_or(|part| {
        (1..=3).contains(&part.len())
            && part.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    });
    country_ok && subdivision_ok
}

/// True for `"auto"` or a lowercase ISO 639 code of two or three letters.
#[must_use]
pub fn valid_language(value: &str) -> bool {
    value == "auto"
        || ((2..=3).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_lowercase()))
}

/// True for a model id: 1 to 128 characters from `A-Z a-z 0-9 . _ - : /`.
#[must_use]
pub fn valid_model_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/'))
}

/// True for a device uid hash: 64 lowercase hexadecimal characters.
#[must_use]
pub fn valid_uid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// True when `url` is `http://` to `127.0.0.1`, `[::1]`, or `localhost`, with an
/// optional port and an optional trailing `/`, and nothing else.
///
/// No user info, path, query, or fragment is accepted, so a URL cannot smuggle
/// a different host past this check (`http://127.0.0.1@evil.com`,
/// `http://localhost.evil.com`). DNS is never consulted.
#[must_use]
pub fn is_loopback_http_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.bytes().any(|b| matches!(b, b'/' | b'@' | b'?' | b'#' | b'%' | b'\\'))
        || authority.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let Some((host, after)) = v6.split_once(']') else {
            return false;
        };
        let port = match after {
            "" => None,
            _ => match after.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
        };
        (host, port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let host_ok = matches!(host, "127.0.0.1" | "::1") || host.eq_ignore_ascii_case("localhost");
    // A bare "::1" without brackets is not a valid URL host.
    let bracketed_v6 = authority.starts_with('[');
    let host_ok = host_ok && (host == "::1") == bracketed_v6;
    let port_ok = port.is_none_or(|port| {
        !port.is_empty()
            && port.len() <= 5
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u32>().is_ok_and(|n| (1..=65_535).contains(&n))
    });
    host_ok && port_ok
}

impl Serialize for AudioDevices {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Default => serializer.serialize_str("default"),
            Self::List(ids) => ids.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for AudioDevices {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = AudioDevices;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("the string \"default\" or an array of device uid hashes")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value == "default" {
                    Ok(AudioDevices::Default)
                } else {
                    Err(E::custom("devices must be \"default\" or an array of uid hashes"))
                }
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&value)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut ids = Vec::new();
                while let Some(id) = seq.next_element::<String>()? {
                    ids.push(id);
                }
                Ok(AudioDevices::List(ids))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// `"default"` or a list of uid hashes, matching the hand-written serde above.
#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for AudioDevices {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{ArrayBuilder, ObjectBuilder, OneOfBuilder, Type};
        let default = ObjectBuilder::new()
            .schema_type(Type::String)
            .enum_values(Some(["default"]))
            .description(Some("The system default input device."));
        let id = ObjectBuilder::new().schema_type(Type::String).pattern(Some("^[0-9a-f]{64}$"));
        let list = ArrayBuilder::new()
            .items(id)
            .description(Some("These devices, by SHA-256 hash of their CoreAudio UID."));
        OneOfBuilder::new()
            .item(default)
            .item(list)
            .description(Some("Which input devices to record."))
            .into()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for AudioDevices {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_urls_are_accepted() {
        for url in [
            "http://127.0.0.1:11434",
            "http://127.0.0.1:11434/",
            "http://127.0.0.1",
            "http://[::1]:11434",
            "http://[::1]",
            "http://localhost:11434",
            "http://LOCALHOST:11434",
        ] {
            assert!(is_loopback_http_url(url), "{url}");
        }
    }

    #[test]
    fn anything_else_is_refused() {
        for url in [
            "http://192.168.1.5:11434",
            "http://10.0.0.5:11434",
            "http://localhost.evil.com:11434",
            "http://evil.com:11434",
            "http://127.0.0.1.nip.io:11434",
            "http://127.0.0.2:11434",
            "http://0.0.0.0:11434",
            "http://127.0.0.1@evil.com:11434",
            "http://evil.com@127.0.0.1:11434",
            "http://127.0.0.1:11434/api",
            "http://127.0.0.1:11434?x=1",
            "http://127.0.0.1:11434#x",
            "http://127.0.0.1:0",
            "http://127.0.0.1:65536",
            "http://127.0.0.1:",
            "http://127.0.0.1:11434:1",
            "http://::1:11434",
            "http://[::1]x",
            "http://[::2]:11434",
            "http://[127.0.0.1]:11434",
            "http://127%2e0.0.1:11434",
            "https://127.0.0.1:11434",
            "127.0.0.1:11434",
            "http://",
            "http:// 127.0.0.1:11434",
            "",
        ] {
            assert!(!is_loopback_http_url(url), "{url}");
        }
    }

    #[test]
    fn jurisdictions_follow_iso_3166() {
        for code in ["unset", "US", "US-CA", "AU-NSW", "GB", "DE", "EU", "IN", "AU-ACT"] {
            assert!(valid_jurisdiction(code), "{code}");
        }
        for code in ["", "us-ca", "USA", "US-", "US-CALI", "U", "US_CA", "Unset", "US-C@"] {
            assert!(!valid_jurisdiction(code), "{code}");
        }
    }

    #[test]
    fn audio_mode_breadth_orders_the_modes() {
        assert!(AudioMode::MicOnly.breadth() < AudioMode::MeetingsOnly.breadth());
        assert!(AudioMode::MeetingsOnly.breadth() < AudioMode::Always.breadth());
    }
}
