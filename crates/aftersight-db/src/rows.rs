//! Owned rows. `Debug` prints identifiers only, never captured text or token hashes.

use aftersight_core::{AppId, AudioChunkId, FrameId, SegmentId, SessionId, TokenId};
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
}

impl std::fmt::Debug for TranscriptWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TranscriptWrite")
            .field("start_ts", &self.start_ts)
            .field("end_ts", &self.end_ts)
            .field("text_len", &self.text.len())
            .field("redaction_count", &self.redaction_count)
            .finish_non_exhaustive()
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
    media_paths: Vec<String>,
}

impl ForgetOutcome {
    pub(crate) fn new(request_id: i64, frames_removed: u64, media_paths: Vec<String>) -> Self {
        Self { request_id, frames_removed, media_paths }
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
            .finish_non_exhaustive()
    }
}

/// Result of a retention pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionReport {
    /// Segments whose wrapped key was cleared.
    pub segments_shredded: u64,
    /// Frames removed.
    pub frames_removed: u64,
    /// Media files unlinked.
    pub media_removed: u64,
    /// Media paths still queued.
    pub media_remaining: u64,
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

/// One row of `models_installed`: a model the daemon installed and verified.
///
/// Written by the daemon after `aftersight-models` verified the files. Holds
/// manifest facts and a local path, never captured content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelInstalledRow {
    /// Manifest model id.
    pub model_id: String,
    /// `vad`, `stt`, `diarize_seg`, `speaker_embed`, `text_embed`, or `reranker`.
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
