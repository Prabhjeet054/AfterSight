//! Owned rows. `Debug` prints identifiers only, never captured text or token hashes.

use aftersight_core::{
    AppId, AudioChunkId, FrameId, MeetingId, SegmentId, SessionId, SpeakerId, TokenId,
};
use aftersight_crypto::{MediaKeyId, SegmentKey};

use crate::error::DbError;

/// Where the text on a frame came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextSource {
    /// Accessibility tree.
    Ax,
    /// Apple Vision OCR.
    Ocr,
    /// No text was captured.
    None,
}

impl TextSource {
    /// The `text_source` value stored on a frame row.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ax => "ax",
            Self::Ocr => "ocr",
            Self::None => "none",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, DbError> {
        match value {
            "ax" => Ok(Self::Ax),
            "ocr" => Ok(Self::Ocr),
            "none" => Ok(Self::None),
            _ => Err(DbError::Integrity),
        }
    }
}

/// `schema_meta`, the single row that records how this file was created.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaMeta {
    /// Migration version currently applied.
    pub schema_version: i64,
    /// Unix milliseconds when the file was first migrated.
    pub created_at: i64,
    /// Application version that created the file.
    pub app_version: String,
}

/// One row of `apps`.
#[derive(Clone, Eq, PartialEq)]
pub struct AppRow {
    /// Row id.
    pub id: AppId,
    /// Bundle id, unique.
    pub bundle_id: String,
    /// Name shown for the app. This is captured metadata.
    pub display_name: String,
}

impl std::fmt::Debug for AppRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AppRow").field("id", &self.id).finish_non_exhaustive()
    }
}

/// One row of `segments`.
#[derive(Clone, Eq, PartialEq)]
pub struct SegmentRow {
    /// Row id.
    pub id: SegmentId,
    /// Bucket start, Unix milliseconds.
    pub started_at: i64,
    /// Bucket end, when the segment has been closed.
    pub ended_at: Option<i64>,
    /// Identifier of the media key. Not the key bytes.
    pub key_id: Option<String>,
    /// When the segment was crypto-shredded.
    pub shredded_at: Option<i64>,
}

impl std::fmt::Debug for SegmentRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SegmentRow").field("id", &self.id).finish_non_exhaustive()
    }
}

/// One row of `capture_sessions`.
#[derive(Clone, Eq, PartialEq)]
pub struct CaptureSessionRow {
    /// Row id.
    pub id: SessionId,
    /// When the daemon run started, Unix milliseconds.
    pub started_at: i64,
    /// When the run stopped.
    pub stopped_at: Option<i64>,
    /// Why the run stopped.
    pub stop_reason: Option<String>,
}

impl std::fmt::Debug for CaptureSessionRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("CaptureSessionRow").field("id", &self.id).finish_non_exhaustive()
    }
}

/// One row of `frames`.
#[derive(Clone, Eq, PartialEq)]
pub struct FrameRow {
    /// Row id.
    pub id: FrameId,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// Retention bucket.
    pub segment_id: SegmentId,
    /// Monitor the frame was taken from.
    pub monitor_id: i64,
    /// App that owned the window.
    pub app_id: AppId,
    /// Scrubbed window title.
    pub window_title: Option<String>,
    /// Scrubbed URL.
    pub url: Option<String>,
    /// Relative path of the encrypted image.
    pub media_path: Option<String>,
    /// Perceptual hash bytes.
    pub phash: Option<Vec<u8>>,
    /// How `frame_text` was produced.
    pub text_source: TextSource,
    /// How many spans the scrubber redacted.
    pub redaction_count: i64,
}

impl std::fmt::Debug for FrameRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("FrameRow").field("id", &self.id).finish_non_exhaustive()
    }
}

/// One row of `frame_text`.
#[derive(Clone, Eq, PartialEq)]
pub struct FrameTextRow {
    /// Frame this text belongs to.
    pub frame_id: FrameId,
    /// Scrubbed text.
    pub text: String,
    /// Unicode scalar count of `text`.
    pub char_len: i64,
}

impl std::fmt::Debug for FrameTextRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrameTextRow")
            .field("frame_id", &self.frame_id)
            .finish_non_exhaustive()
    }
}

/// One row of `api_tokens`. The hash is the HMAC of the bearer secret.
#[derive(Clone, Eq, PartialEq)]
pub struct ApiTokenRow {
    /// Row id.
    pub id: TokenId,
    /// Label chosen for the token.
    pub name: String,
    /// Scope stored for the token.
    pub scope: String,
    /// HMAC-SHA256 of the bearer secret.
    pub hmac_hash: Vec<u8>,
    /// When the token was created, Unix milliseconds.
    pub created_at: i64,
    /// Last successful use.
    pub last_used_at: Option<i64>,
    /// When the token was revoked.
    pub revoked_at: Option<i64>,
}

impl std::fmt::Debug for ApiTokenRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ApiTokenRow").field("id", &self.id).finish_non_exhaustive()
    }
}

/// One row of `audit_log`. HMAC fields are the chain, not captured text.
#[derive(Clone, Eq, PartialEq)]
pub struct AuditLogRow {
    /// Row id.
    pub id: i64,
    /// When the action was recorded, Unix milliseconds.
    pub ts: i64,
    /// Token that performed the action, when a token did.
    pub actor_token_id: Option<TokenId>,
    /// Action name.
    pub action: String,
    /// Target of the action.
    pub target: Option<String>,
    /// Outcome.
    pub result: String,
    /// Previous link in the HMAC chain.
    pub prev_hmac: Option<Vec<u8>>,
    /// HMAC of this row.
    pub hmac: Vec<u8>,
}

impl std::fmt::Debug for AuditLogRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AuditLogRow").field("id", &self.id).finish_non_exhaustive()
    }
}

/// One row of `forget_requests`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForgetRequestRow {
    /// Row id.
    pub id: i64,
    /// Inclusive start, Unix milliseconds.
    pub from_ts: i64,
    /// Inclusive end, Unix milliseconds.
    pub to_ts: i64,
    /// When the request was recorded.
    pub requested_at: i64,
    /// When the delete finished.
    pub completed_at: Option<i64>,
}

/// Values for one audit row. HMAC slices are borrowed for the insert.
#[derive(Clone, Copy)]
pub struct NewAudit<'a> {
    /// When the action was recorded, Unix milliseconds.
    pub ts: i64,
    /// Token that performed the action.
    pub actor_token_id: Option<TokenId>,
    /// Action name.
    pub action: &'a str,
    /// Target of the action.
    pub target: Option<&'a str>,
    /// Outcome.
    pub result: &'a str,
    /// Previous link in the HMAC chain.
    pub prev_hmac: Option<&'a [u8]>,
    /// HMAC of this row. 32 bytes.
    pub hmac: &'a [u8],
}

/// Values for a new frame. Strings are borrowed for the duration of the insert.
#[derive(Clone, Copy)]
pub struct NewFrame<'a> {
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// Retention bucket. The segment row must already exist.
    pub segment_id: SegmentId,
    /// Monitor the frame was taken from.
    pub monitor_id: i64,
    /// App that owned the window. The app row must already exist.
    pub app_id: AppId,
    /// Scrubbed window title.
    pub window_title: Option<&'a str>,
    /// Scrubbed URL.
    pub url: Option<&'a str>,
    /// Relative path of the encrypted image.
    pub media_path: Option<&'a str>,
    /// Perceptual hash.
    pub phash: Option<&'a [u8]>,
    /// How the text was produced.
    pub text_source: TextSource,
    /// How many spans the scrubber redacted.
    pub redaction_count: i64,
}

/// Owned frame, text, and search fields for the writer queue.
///
/// [`Debug`] prints the type name. It does not print titles, URLs, or text.
#[derive(Clone)]
pub struct FrameWrite {
    /// Explicit row id. `None` lets the database assign one.
    pub id: Option<FrameId>,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// Retention bucket. The segment row must already exist.
    pub segment_id: SegmentId,
    /// Monitor the frame was taken from.
    pub monitor_id: i64,
    /// App that owned the window. The app row must already exist.
    pub app_id: AppId,
    /// Scrubbed window title.
    pub window_title: Option<String>,
    /// Scrubbed URL.
    pub url: Option<String>,
    /// Relative path of the encrypted image. The writer stores it and returns
    /// it from forget and shred. It does not delete the file.
    pub media_path: Option<String>,
    /// Perceptual hash, 1 through 64 bytes when present.
    pub phash: Option<Vec<u8>>,
    /// How the text was produced.
    pub text_source: TextSource,
    /// How many spans the scrubber redacted.
    pub redaction_count: i64,
    /// Scrubbed text indexed with the frame.
    pub text: String,
}

/// A Phase 0 frame whose stored image has not been region-redacted yet
/// (ADR 0028). [`Debug`] prints the id only.
#[derive(Clone, PartialEq, Eq)]
pub struct ImageBacklogFrame {
    /// Frame id; the ASM1 header binds it.
    pub id: FrameId,
    /// Capture time; selects the segment key.
    pub ts: i64,
    /// Relative path of the encrypted image.
    pub media_path: String,
    /// Spans the text scrubber removed from the frame's text, title and URL.
    pub redaction_count: i64,
    /// A stopped run stored the boxes to paint but did not finish: the file
    /// may already be the painted image. Repaint the stored boxes; do not OCR.
    pub staged: bool,
}

impl std::fmt::Debug for ImageBacklogFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ImageBacklogFrame").field("id", &self.id).finish_non_exhaustive()
    }
}

/// What [`crate::DbWriter::finish_image_redaction`] or
/// [`crate::DbWriter::stage_image_redaction`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageRedactionFinish {
    /// Marked done (or staged); the image stays.
    Kept,
    /// Marked done and `media_path` cleared. The caller deletes this file.
    Dropped {
        /// The path that was cleared.
        media_path: String,
    },
    /// The frame was deleted or already done. A file the caller just wrote
    /// for it must be deleted.
    Gone,
}

/// One text box of a frame, for `ocr_boxes` (ADR 0028).
///
/// Coordinates are normalized to the frame's image, top-left origin. `text`
/// is scrubbed: a redacted span reads `[REDACTED:<LABEL>]`. [`Debug`] does not
/// print the text.
#[derive(Clone, PartialEq)]
pub struct OcrBoxWrite {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
    /// Scrubbed text of the box.
    pub text: String,
    /// The box held a redacted span and was painted over.
    pub redacted: bool,
}

impl std::fmt::Debug for OcrBoxWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OcrBoxWrite")
            .field("x", &self.x)
            .field("y", &self.y)
            .field("w", &self.w)
            .field("h", &self.h)
            .field("redacted", &self.redacted)
            .finish_non_exhaustive()
    }
}

/// One stored `ocr_boxes` row. [`Debug`] does not print the text.
#[derive(Clone, PartialEq)]
pub struct OcrBoxRow {
    /// Position in the frame's reading order.
    pub block_idx: i64,
    /// Left edge, 0 through 1.
    pub x: f64,
    /// Top edge, 0 through 1.
    pub y: f64,
    /// Width, 0 through 1.
    pub w: f64,
    /// Height, 0 through 1.
    pub h: f64,
    /// Scrubbed text.
    pub text: String,
    /// Painted over in the stored image.
    pub redacted: bool,
}

impl std::fmt::Debug for OcrBoxRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OcrBoxRow")
            .field("block_idx", &self.block_idx)
            .field("redacted", &self.redacted)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for FrameWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("FrameWrite")
    }
}

/// A segment key opened for one media file.
///
/// [`Debug`] prints the segment id. It does not print the key.
pub struct OpenedSegmentKey {
    /// Segment that owns the key.
    pub segment_id: SegmentId,
    /// Plaintext media key. It stays in this process.
    pub key: SegmentKey,
    /// Non-secret id stored in the ASM1 header.
    pub key_id: MediaKeyId,
}

impl std::fmt::Debug for OpenedSegmentKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenedSegmentKey")
            .field("segment_id", &self.segment_id)
            .finish_non_exhaustive()
    }
}

/// One speech chunk for `audio_chunks`. Its encrypted file must already be
/// written; the id is the one bound into the file's ASM1 header.
#[derive(Clone, PartialEq, Eq)]
pub struct AudioChunkWrite {
    /// Row id, chosen by the caller and authenticated by the file.
    pub id: AudioChunkId,
    /// The `audio_devices` row (from [`crate::DbWriter::upsert_audio_device`]).
    pub device_id: i64,
    /// The audio segment whose key encrypted the file.
    pub segment_id: SegmentId,
    /// Wall-clock start, Unix milliseconds.
    pub start_ts: i64,
    /// Wall-clock end, Unix milliseconds.
    pub end_ts: i64,
    /// `audio/<yyyy>/<mm>/<dd>/<segment_id>/<chunk_id>.asm`, relative to the
    /// media directory.
    pub media_path: String,
    /// Milliseconds the VAD marked as speech.
    pub vad_speech_ms: i64,
    /// The meeting in progress, when one is (Prompt 13 fills this in).
    pub meeting_id: Option<i64>,
    /// VAD speech spans, milliseconds from the chunk start. Timing only.
    pub vad_spans: Vec<(u32, u32)>,
}

impl std::fmt::Debug for AudioChunkWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioChunkWrite")
            .field("id", &self.id)
            .field("segment_id", &self.segment_id)
            .field("start_ts", &self.start_ts)
            .field("end_ts", &self.end_ts)
            .finish_non_exhaustive()
    }
}

/// A stored chunk's key and file, opened for playback or the backfill.
pub struct OpenedAudioChunk {
    /// The chunk.
    pub chunk: AudioChunkId,
    /// Its audio segment's key and ASM1 key id. Stays in this process.
    pub key: OpenedSegmentKey,
    /// Relative path of the encrypted file under the media directory.
    pub media_path: String,
    /// Wall-clock start, Unix milliseconds.
    pub start_ts: i64,
    /// Wall-clock end, Unix milliseconds.
    pub end_ts: i64,
    /// Milliseconds the VAD marked as speech.
    pub vad_speech_ms: i64,
    /// The device's `uid_hash` (64 hex characters).
    pub device_uid_hash: String,
    /// `"mic"` or `"system"`.
    pub device_kind: String,
    /// VAD speech spans, milliseconds from the chunk start.
    pub vad_spans: Vec<(u32, u32)>,
    /// The meeting it was recorded in, if any.
    pub meeting: Option<MeetingId>,
}

/// One scrubbed transcript segment for `transcripts` (and `transcript_fts`).
///
/// The text must already be scrubbed. [`Debug`] prints its length only.
#[derive(Clone, PartialEq)]
pub struct TranscriptWrite {
    /// Wall-clock start, Unix milliseconds.
    pub start_ts: i64,
    /// Wall-clock end, Unix milliseconds.
    pub end_ts: i64,
    /// Scrubbed text.
    pub text: String,
    /// Mean token log-probability, when the engine reports one.
    pub avg_logprob: Option<f32>,
    /// Spans the scrubber replaced.
    pub redaction_count: u32,
    /// Index into [`ChunkTranscriptWrite::speakers`]; `None` when the
    /// speaker is unknown (diarization failed, timed out, or heard no one).
    pub speaker: Option<usize>,
    /// Share of the segment the speaker's turns cover, 0.0 to 1.0.
    pub speaker_confidence: Option<f32>,
}

impl std::fmt::Debug for TranscriptWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TranscriptWrite")
            .field("start_ts", &self.start_ts)
            .field("end_ts", &self.end_ts)
            .field("text_len", &self.text.len())
            .field("redaction_count", &self.redaction_count)
            .field("speaker", &self.speaker)
            .finish_non_exhaustive()
    }
}

/// Which stream a speaker was heard on. Microphone and system audio are
/// never mixed, so every speaker has exactly one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeakerSource {
    /// The user's microphone: the user, or someone in the room.
    Mic,
    /// What the Mac played: remote participants.
    System,
}

impl SpeakerSource {
    /// The `speakers.source` value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::System => "system",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "mic" => Some(Self::Mic),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// Which `speakers` row a chunk's speaker is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeakerRef {
    /// A speaker already stored: one remembered from an earlier meeting.
    Existing(SpeakerId),
    /// The `ordinal`th speaker of a clustering scope (a meeting, or audio
    /// outside meetings until it goes quiet). Created on first use; later
    /// chunks of the scope name the same row.
    Scoped {
        /// Random per-scope token, never reused.
        scope: i64,
        /// Shown as "Speaker {ordinal}"; at least 1.
        ordinal: u32,
    },
}

/// One speaker heard in a chunk.
///
/// `embedding` is a voiceprint: biometric data. It is written only to
/// `speaker_embeddings` inside `SQLCipher`. [`Debug`] never prints it.
#[derive(Clone, PartialEq)]
pub struct ChunkSpeakerWrite {
    /// The row.
    pub speaker: SpeakerRef,
    /// The meeting, when the chunk belongs to one.
    pub meeting: Option<MeetingId>,
    /// Microphone or system audio.
    pub source: SpeakerSource,
    /// The user (a microphone chunk with one voice).
    pub is_self: bool,
    /// Kept after the meeting (`audio.remember_speakers` was on).
    pub remembered: bool,
    /// This chunk's voiceprint for the speaker, [`SPEAKER_EMBEDDING_DIM`] values.
    pub embedding: Option<Vec<f32>>,
}

impl std::fmt::Debug for ChunkSpeakerWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChunkSpeakerWrite")
            .field("speaker", &self.speaker)
            .field("meeting", &self.meeting)
            .field("source", &self.source)
            .field("is_self", &self.is_self)
            .field("remembered", &self.remembered)
            .field("has_embedding", &self.embedding.is_some())
            .finish()
    }
}

/// Values in one speaker embedding (CAM++).
pub const SPEAKER_EMBEDDING_DIM: usize = 512;

/// A speaker kept across meetings, for recognising them in the next one.
///
/// `centroid` is the mean of their stored voiceprints: biometric data, read
/// only by the diarizer in this process. [`Debug`] never prints it.
#[derive(Clone, PartialEq)]
pub struct RememberedSpeaker {
    /// The row.
    pub id: SpeakerId,
    /// Microphone or system audio.
    pub source: SpeakerSource,
    /// The user.
    pub is_self: bool,
    /// "Speaker {ordinal}" when unnamed.
    pub ordinal: u32,
    /// Mean voiceprint, [`SPEAKER_EMBEDDING_DIM`] values.
    pub centroid: Vec<f32>,
}

impl std::fmt::Debug for RememberedSpeaker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RememberedSpeaker")
            .field("id", &self.id)
            .field("source", &self.source)
            .field("is_self", &self.is_self)
            .field("ordinal", &self.ordinal)
            .finish_non_exhaustive()
    }
}

/// A speaker as the UI and API see it. Never carries a voiceprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeakerRow {
    /// The row.
    pub id: SpeakerId,
    /// The user's name for them, scrubbed. `None` until named.
    pub label: Option<String>,
    /// The user.
    pub is_self: bool,
    /// Microphone or system audio.
    pub source: SpeakerSource,
    /// The meeting they were first heard in.
    pub meeting: Option<MeetingId>,
    /// "Speaker {ordinal}" when unnamed.
    pub ordinal: u32,
    /// Kept across meetings.
    pub remembered: bool,
    /// Stored voiceprints (a count only).
    pub embeddings: u32,
}

impl SpeakerRow {
    /// What to show: the user's name, "You", or "Speaker N".
    #[must_use]
    pub fn display_label(&self) -> String {
        match (&self.label, self.is_self) {
            (Some(label), _) => label.clone(),
            (None, true) => "You".to_owned(),
            (None, false) => {
                let mut label = "Speaker ".to_owned();
                label.push_str(&self.ordinal.to_string());
                label
            }
        }
    }
}

/// A chunk's transcript: its segments, and the engine that made them.
#[derive(Clone, PartialEq, Debug)]
pub struct ChunkTranscriptWrite {
    /// The chunk transcribed.
    pub chunk: AudioChunkId,
    /// `"whisper"` or `"parakeet"`.
    pub engine: &'static str,
    /// The manifest id of the model, such as `whisper-small`.
    pub model_id: String,
    /// Segments in time order. May be empty: the chunk held no words.
    pub segments: Vec<TranscriptWrite>,
    /// Speakers the segments name, by index.
    pub speakers: Vec<ChunkSpeakerWrite>,
}

impl std::fmt::Debug for OpenedAudioChunk {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenedAudioChunk")
            .field("chunk", &self.chunk)
            .finish_non_exhaustive()
    }
}

/// Owned audit row for the writer queue.
///
/// [`Debug`] prints the type name. It does not print the HMAC.
#[derive(Clone)]
pub struct AuditWrite {
    /// When the action was recorded, Unix milliseconds.
    pub ts: i64,
    /// Token that performed the action.
    pub actor_token_id: Option<TokenId>,
    /// Action name.
    pub action: String,
    /// Target of the action.
    pub target: Option<String>,
    /// Outcome.
    pub result: String,
    /// Previous link in the HMAC chain. 32 bytes when present.
    pub prev_hmac: Option<Vec<u8>>,
    /// HMAC of this row. 32 bytes.
    pub hmac: Vec<u8>,
}

impl std::fmt::Debug for AuditWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AuditWrite")
    }
}

/// Result of a forget command.
///
/// Media paths are for the daemon to delete after the transaction commits.
/// [`Debug`] omits them.
pub struct ForgetOutcome {
    /// `forget_requests` row id.
    pub request_id: i64,
    /// Frames removed.
    pub frames_removed: u64,
    /// Audio chunk rows removed. Their hour key was cleared first.
    pub audio_chunks_removed: u64,
    /// Transcript rows removed, with their search index and turns.
    pub transcripts_removed: u64,
    /// Chats that cited what was deleted: deleted, or kept with the citations removed.
    pub chats: crate::ChatForgotten,
    media_paths: Vec<String>,
}

impl ForgetOutcome {
    pub(crate) fn new(
        request_id: i64,
        frames_removed: u64,
        audio_chunks_removed: u64,
        transcripts_removed: u64,
        chats: crate::ChatForgotten,
        media_paths: Vec<String>,
    ) -> Self {
        Self {
            request_id,
            frames_removed,
            audio_chunks_removed,
            transcripts_removed,
            chats,
            media_paths,
        }
    }

    /// Encrypted-image paths that belonged to the deleted frames.
    #[must_use]
    pub fn media_paths(&self) -> &[String] {
        &self.media_paths
    }
}

impl std::fmt::Debug for ForgetOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ForgetOutcome")
            .field("request_id", &self.request_id)
            .field("frames_removed", &self.frames_removed)
            .field("chats", &self.chats)
            .finish_non_exhaustive()
    }
}

/// How long each data class is kept, and what the storage cap may delete.
///
/// `keep_audio_days` and `keep_transcripts_days` are at most `keep_days`.
/// A storage cap shreds oldest audio, then oldest screen media, then oldest
/// vectors. Transcripts and frame text are shredded only when
/// `shred_text_over_cap` is set and the store is still over the cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetainPolicy {
    /// Days to keep screen frames.
    pub keep_days: u32,
    /// Days to keep audio files. Text can outlive this.
    pub keep_audio_days: u32,
    /// Days to keep transcripts.
    pub keep_transcripts_days: u32,
    /// Storage cap, in gigabytes of 10^9 bytes.
    pub max_storage_gb: u32,
    /// When false, retention deletes every speaker embedding.
    pub remember_speakers: bool,
    /// When true, a store that is still over the cap after media and vectors
    /// may delete transcripts and frame text, oldest first.
    pub shred_text_over_cap: bool,
}

/// Result of a retention pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionReport {
    /// Screen segments whose wrapped key was cleared.
    pub segments_shredded: u64,
    /// Frames removed.
    pub frames_removed: u64,
    /// Media files unlinked.
    pub media_removed: u64,
    /// Media paths still queued.
    pub media_remaining: u64,
    /// Chat messages older than `keep_days` deleted.
    pub chat_messages_removed: u64,
    /// Answers whose cited source this pass deleted, kept with the ids removed.
    pub chat_messages_marked: u64,
    /// Audio hours whose wrapped key was cleared.
    pub audio_segments_shredded: u64,
    /// Transcript rows removed.
    pub transcripts_removed: u64,
    /// Vector rows removed because the store was over its cap.
    pub vectors_removed: u64,
    /// Cap classes touched, in order: 1 audio, 2 screen media, 3 vectors, 4 text.
    /// Unused slots are 0.
    pub cap_order: [u8; 4],
}

/// Result of a shred command.
///
/// Media paths are for the daemon to delete after the transaction commits.
/// [`Debug`] omits them.
pub struct ShredOutcome {
    /// Frames removed.
    pub frames_removed: u64,
    media_paths: Vec<String>,
}

impl ShredOutcome {
    pub(crate) fn new(frames_removed: u64, media_paths: Vec<String>) -> Self {
        Self { frames_removed, media_paths }
    }

    /// Encrypted-image paths that belonged to the deleted frames.
    #[must_use]
    pub fn media_paths(&self) -> &[String] {
        &self.media_paths
    }
}

impl std::fmt::Debug for ShredOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShredOutcome")
            .field("frames_removed", &self.frames_removed)
            .finish_non_exhaustive()
    }
}

/// One row of `platform_info`: what this install runs on, recorded at each
/// start of capture. Names only, never captured content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlatformInfoRow {
    /// `macos`, `windows` or `linux`.
    pub os: String,
    /// The OS version string (at most 128 characters).
    pub os_version: String,
    /// `sck`, `wgc`, `portal` or `x11`.
    pub capture_backend: String,
    /// `keychain`, `tpm`, `dpapi`, `secret_service` or `passphrase`.
    pub keystore_kind: String,
    /// Unix milliseconds.
    pub recorded_at: i64,
}

/// One row of `models_installed`: a model the daemon installed and verified.
///
/// Written by the daemon after `aftersight-models` verified the files. Holds
/// manifest facts and a local path, never captured content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelInstalledRow {
    /// Manifest model id.
    pub model_id: String,
    /// `vad`, `stt`, `diarize_seg`, `speaker_embed`, `text_embed`, `reranker`
    /// or `ocr`.
    pub kind: String,
    /// Manifest version.
    pub version: String,
    /// SHA-256 of the main file, 64 lowercase hex characters.
    pub sha256: String,
    /// Install folder.
    pub path: String,
    /// SPDX licence id.
    pub licence: String,
    /// When the files were last fully verified, Unix milliseconds.
    pub verified_at: i64,
}

/// Why a meeting was detected (`meetings.detection_reason`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MeetingReason {
    /// A known meeting app is using the microphone.
    App,
    /// A browser on a meeting site (by scrubbed URL host) is using the microphone.
    Browser,
    /// A window title names a meeting and its app is using the microphone.
    Title,
    /// The user started it.
    Manual,
}

impl MeetingReason {
    /// The stored label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Browser => "browser",
            Self::Title => "title",
            Self::Manual => "manual",
        }
    }

    /// The reason a stored label names.
    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        [Self::App, Self::Browser, Self::Title, Self::Manual]
            .into_iter()
            .find(|reason| reason.as_str() == label)
    }
}

/// A meeting to record (`StartMeeting`).
#[derive(Clone, Eq, PartialEq)]
pub struct MeetingStart {
    /// The meeting app (or browser) bundle id.
    pub app_bundle_id: Option<String>,
    /// The window title. Scrubbed by the writer before it is stored.
    pub title: Option<String>,
    /// When the meeting began, Unix milliseconds.
    pub started_at: i64,
    /// Why it was detected.
    pub reason: MeetingReason,
    /// The meeting consent notice acknowledgement in force, if any.
    pub consent_ack_id: Option<i64>,
}

impl std::fmt::Debug for MeetingStart {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MeetingStart")
            .field("started_at", &self.started_at)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

/// One `meetings` row.
#[derive(Clone, Eq, PartialEq)]
pub struct MeetingRow {
    /// The row.
    pub id: MeetingId,
    /// The meeting app (or browser) bundle id.
    pub app_bundle_id: Option<String>,
    /// The scrubbed window title.
    pub title: Option<String>,
    /// Unix milliseconds.
    pub started_at: i64,
    /// Unix milliseconds; `None` while it is in progress.
    pub ended_at: Option<i64>,
    /// The consent notice acknowledgement it was recorded under.
    pub consent_ack_id: Option<i64>,
    /// Why it was detected.
    pub reason: MeetingReason,
    /// The cloud speech-to-text provider the user chose for this meeting
    /// (`cloud_providers.id`), if any (P2-14).
    pub cloud_stt_provider_id: Option<i64>,
}

impl std::fmt::Debug for MeetingRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MeetingRow")
            .field("id", &self.id)
            .field("started_at", &self.started_at)
            .field("ended_at", &self.ended_at)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

/// One `consent_acks` row. Dates and the notice version only: no transcript.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsentAck {
    /// Row id.
    pub id: i64,
    /// `audio_enable` or `meeting_notice`.
    pub kind: String,
    /// The jurisdiction the user picked.
    pub jurisdiction: String,
    /// Notice text version they acknowledged.
    pub text_version: u32,
    /// Unix milliseconds.
    pub acked_at: i64,
}

/// Kinds of `consent_acks` rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsentKind {
    /// The audio enable flow (Prompt 12).
    AudioEnable,
    /// The meeting consent notice.
    MeetingNotice,
}

impl ConsentKind {
    /// The stored label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AudioEnable => "audio_enable",
            Self::MeetingNotice => "meeting_notice",
        }
    }
}

/// What "Don't record this meeting" deleted.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MeetingForgotten {
    /// Audio chunks deleted (their files are queued for unlinking).
    pub chunks: u64,
    /// Transcript segments deleted, with their FTS rows and speaker turns.
    pub transcripts: u64,
    /// Audio hours whose key was shredded because the meeting was all they held.
    pub segments_shredded: u64,
    /// Chats that cited the meeting: deleted, or kept with the citations removed.
    pub chats: crate::ChatForgotten,
}
