//! Data types shared by the traits and the pipeline.

use std::fmt;
use std::sync::Arc;

use aftersight_core::{AudioChunkId, MeetingId, SpeakerId};
use sha2::{Digest, Sha256};

/// The pipeline's sample rate after resampling.
pub const SAMPLE_RATE: u32 = 16_000;
/// Samples per millisecond at [`SAMPLE_RATE`].
pub const SAMPLES_PER_MS: u64 = 16;
/// VAD frame length: 30 ms at 16 kHz.
pub const VAD_FRAME_SAMPLES: usize = 480;
/// Length of a speaker embedding.
///
/// The `CAM++` `VoxCeleb` model in the manifest; Prompt 10 checks it against the
/// model's output shape when the real diarizer loads.
pub const SPEAKER_EMBEDDING_DIM: usize = 512;

/// A device, by the SHA-256 of its OS unique id (the `audio_devices.uid_hash`
/// column, 64 hex characters). The OS id itself is never stored.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AudioDeviceId([u8; 32]);

impl AudioDeviceId {
    /// The id for an OS device uid: its SHA-256.
    #[must_use]
    pub fn from_uid(uid: &str) -> Self {
        Self(Sha256::digest(uid.as_bytes()).into())
    }

    /// Parses [`AudioDeviceId::to_hex`] output (64 lowercase hex characters).
    #[must_use]
    pub fn from_hex(hex: &str) -> Option<Self> {
        let digit = |byte: u8| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        };
        let text = hex.as_bytes();
        if text.len() != 64 {
            return None;
        }
        let mut bytes = [0_u8; 32];
        for (out, pair) in bytes.iter_mut().zip(text.as_chunks::<2>().0) {
            *out = (digit(pair[0])? << 4) | digit(pair[1])?;
        }
        Some(Self(bytes))
    }

    /// Raw bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// 64 lowercase hex characters.
    #[must_use]
    pub fn to_hex(self) -> String {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for byte in self.0 {
            out.push(char::from(DIGITS[usize::from(byte >> 4)]));
            out.push(char::from(DIGITS[usize::from(byte & 15)]));
        }
        out
    }
}

impl fmt::Debug for AudioDeviceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("AudioDeviceId").field(&self.to_hex()).finish()
    }
}

/// Microphone or system output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    /// An input device.
    Mic,
    /// System audio (a process tap or loopback).
    System,
}

impl DeviceKind {
    /// Lowercase name for storage and the API.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::System => "system",
        }
    }
}

/// A device as a source lists it. `Debug` leaves the name out: device names
/// often hold a person's name, as in `Alex's AirPods`.
#[derive(Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    /// Hash of the OS uid.
    pub uid_hash: AudioDeviceId,
    /// Mic or system.
    pub kind: DeviceKind,
    /// Display name, for settings and the UI. Never logged.
    pub name: String,
    /// Native sample rate in Hz.
    pub sample_rate: u32,
    /// Native channel count. Samples arrive interleaved.
    pub channels: u16,
}

impl fmt::Debug for AudioDeviceInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioDeviceInfo")
            .field("uid_hash", &self.uid_hash)
            .field("kind", &self.kind)
            .field("name_chars", &self.name.chars().count())
            .field("sample_rate", &self.sample_rate)
            .field("channels", &self.channels)
            .finish()
    }
}

/// One VAD frame's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadDecision {
    /// The frame holds speech.
    Speech,
    /// The frame holds no speech (silence, noise, music).
    Silence,
}

/// A speech chunk: 16 kHz mono f32, 1 to 30 s.
#[derive(Clone, PartialEq)]
pub struct AudioChunk16k {
    /// Source device.
    pub device: AudioDeviceId,
    /// Mic or system.
    pub kind: DeviceKind,
    /// Wall-clock start, Unix milliseconds.
    pub start_ts: i64,
    /// Samples. Shared so the STT queue and the store do not copy them.
    pub samples: Arc<[f32]>,
    /// Milliseconds the VAD marked as speech.
    pub speech_ms: u64,
    /// Where the VAD heard speech: `(start, end)` milliseconds from the chunk
    /// start. Timing only. The hallucination guard reads it.
    pub speech_spans: Arc<[(u32, u32)]>,
    /// The meeting in progress when the chunk was cut, if any. Speakers are
    /// clustered per meeting.
    pub meeting: Option<MeetingId>,
}

impl AudioChunk16k {
    /// Length in milliseconds.
    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        self.samples.len() as u64 / SAMPLES_PER_MS
    }

    /// Wall-clock end, Unix milliseconds.
    #[must_use]
    pub fn end_ts(&self) -> i64 {
        self.start_ts.saturating_add(i64::try_from(self.duration_ms()).unwrap_or(i64::MAX))
    }
}

impl fmt::Debug for AudioChunk16k {
    // Never prints samples.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AudioChunk16k")
            .field("device", &self.device)
            .field("start_ts", &self.start_ts)
            .field("duration_ms", &self.duration_ms())
            .field("speech_ms", &self.speech_ms)
            .field("meeting", &self.meeting)
            .finish_non_exhaustive()
    }
}

/// Transcription settings. There is no initial prompt field: the prompt is
/// always empty, so captured text can never seed the decoder (ADR 0022).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SttOptions {
    /// ISO 639-1 language, or `None` to detect.
    pub language: Option<String>,
}

/// One transcribed span, relative to the chunk start.
#[derive(Clone, PartialEq)]
pub struct TranscriptSegment {
    /// Start, milliseconds from the chunk start.
    pub start_ms: u64,
    /// End, milliseconds from the chunk start.
    pub end_ms: u64,
    /// Raw engine text. Scrubbed before it leaves the pipeline.
    pub text: String,
    /// Mean token log-probability.
    pub avg_logprob: f32,
    /// Probability the span holds no speech.
    pub no_speech_prob: f32,
}

impl fmt::Debug for TranscriptSegment {
    // Never prints text.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TranscriptSegment")
            .field("start_ms", &self.start_ms)
            .field("end_ms", &self.end_ms)
            .field("text_len", &self.text.len())
            .finish_non_exhaustive()
    }
}

/// One speaker turn, relative to the chunk start.
#[derive(Clone, PartialEq)]
pub struct Turn {
    /// Start, milliseconds from the chunk start.
    pub start_ms: u64,
    /// End, milliseconds from the chunk start.
    pub end_ms: u64,
    /// Speaker number within this chunk (0, 1, ...).
    pub local_speaker: u32,
    /// Speaker embedding. Biometric: stored only inside the encrypted DB.
    pub embedding: Box<[f32; SPEAKER_EMBEDDING_DIM]>,
}

impl fmt::Debug for Turn {
    // Never prints the embedding.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Turn")
            .field("start_ms", &self.start_ms)
            .field("end_ms", &self.end_ms)
            .field("local_speaker", &self.local_speaker)
            .finish_non_exhaustive()
    }
}

/// A scrubbed transcript segment with its speaker, ready for the writer.
#[derive(Clone, PartialEq)]
pub struct ScrubbedSegment {
    /// Wall-clock start, Unix milliseconds.
    pub start_ts: i64,
    /// Wall-clock end, Unix milliseconds.
    pub end_ts: i64,
    /// Text after `aftersight-scrub`.
    pub text: String,
    /// Replacements the scrubber made.
    pub redaction_count: usize,
    /// Mean token log-probability.
    pub avg_logprob: f32,
    /// Probability the span holds no speech.
    pub no_speech_prob: f32,
    /// Index into [`ChunkTranscript::speakers`] of the speaker whose turns
    /// overlap the segment most; `None` when unknown (no diarizer, or it
    /// failed or timed out).
    pub speaker: Option<usize>,
    /// The share of the segment that speaker's turns cover, 0 to 1.
    pub speaker_confidence: Option<f32>,
    /// The chunk's source: microphone chunks are the user (default
    /// `is_self`), system-audio chunks are remote participants. The two
    /// streams are never mixed, so this is known for every segment.
    pub kind: DeviceKind,
    /// The speaker is the user: the speaker's own flag when known, else true
    /// for microphone segments (device prior); never for system audio.
    pub is_self: bool,
}

impl fmt::Debug for ScrubbedSegment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScrubbedSegment")
            .field("start_ts", &self.start_ts)
            .field("end_ts", &self.end_ts)
            .field("redaction_count", &self.redaction_count)
            .field("speaker", &self.speaker)
            .field("speaker_confidence", &self.speaker_confidence)
            .field("kind", &self.kind)
            .field("is_self", &self.is_self)
            .finish_non_exhaustive()
    }
}

/// Everything the writer stores for one transcribed chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkTranscript {
    /// The chunk.
    pub chunk: AudioChunkId,
    /// Scrubbed segments in time order.
    pub segments: Vec<ScrubbedSegment>,
    /// The chunk's speakers, with their voiceprints for the encrypted DB
    /// only. Empty when diarization did not run, failed, or timed out.
    pub speakers: Vec<ChunkSpeaker>,
    /// The engine that made it: `"whisper"` or `"parakeet"`.
    pub engine: &'static str,
    /// The manifest id of the model, such as `whisper-small`.
    pub model_id: String,
}

/// Which `speakers` row a chunk speaker is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpeakerKey {
    /// A remembered speaker, matched again.
    Known(SpeakerId),
    /// A speaker of one clustering scope (a meeting, or audio outside one):
    /// the row is created on first use.
    Scoped {
        /// The scope's token.
        scope: i64,
        /// "Speaker N" within the scope, from 1.
        ordinal: u32,
    },
}

/// One speaker of one chunk, after cross-chunk tracking.
#[derive(Clone, PartialEq)]
pub struct ChunkSpeaker {
    /// The speaker.
    pub key: SpeakerKey,
    /// Mic speakers and system-audio ("remote") speakers are never the same.
    pub kind: DeviceKind,
    /// The meeting, if any.
    pub meeting: Option<MeetingId>,
    /// The user (device prior: the one voice of a mic chunk).
    pub is_self: bool,
    /// Kept across meetings (`audio.remember_speakers`).
    pub remembered: bool,
    /// This chunk's voiceprint. Biometric data: written only to the
    /// encrypted DB, never logged or serialized.
    pub embedding: Box<[f32; SPEAKER_EMBEDDING_DIM]>,
}

impl fmt::Debug for ChunkSpeaker {
    // Never prints the embedding.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChunkSpeaker")
            .field("key", &self.key)
            .field("kind", &self.kind)
            .field("meeting", &self.meeting)
            .field("is_self", &self.is_self)
            .field("remembered", &self.remembered)
            .finish_non_exhaustive()
    }
}

/// A remembered speaker and the mean of its voiceprints, to match again.
#[derive(Clone, PartialEq)]
pub struct RememberedVoice {
    /// Its row.
    pub id: SpeakerId,
    /// Mic or system audio.
    pub kind: DeviceKind,
    /// The user.
    pub is_self: bool,
    /// Its "Speaker N" number.
    pub ordinal: u32,
    /// Mean voiceprint. Biometric data.
    pub centroid: Vec<f32>,
}

impl fmt::Debug for RememberedVoice {
    // Never prints the centroid.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RememberedVoice")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("is_self", &self.is_self)
            .field("ordinal", &self.ordinal)
            .finish_non_exhaustive()
    }
}
