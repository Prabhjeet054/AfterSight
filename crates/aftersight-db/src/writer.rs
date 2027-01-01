//! The single writer task. Capture uses `try_send`. API writes wait with a timeout.

use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::audio_sql;
use crate::error::{FaultKind, StatementError, WriteError};
use crate::guard::WriterGuard;
use crate::lifecycle::{self, Job, Outcome, Progress, StepCtx};
use crate::media::MediaCleanup;
use crate::open::connect_reader;
use crate::reader::DbReader;
use crate::rows::{
    AudioChunkWrite, AuditWrite, ChunkTranscriptWrite, ForgetOutcome, FrameWrite,
    ImageRedactionFinish, OcrBoxWrite, OpenedAudioChunk, OpenedSegmentKey, RetentionReport,
    ShredOutcome,
};
use crate::write_sql::{self, validate_frame};
use crate::{meeting_sql, speaker_sql};
use crate::{Db, DbError};
use aftersight_config::{KEEP_DAYS_RANGE, MAX_STORAGE_GB_RANGE};
use aftersight_core::{
    AppId, AudioChunkId, Clock, FrameId, MeetingId, Metrics, SegmentId, SessionId, SpeakerId,
    TokenId, TurnId,
};
use aftersight_crypto::DerivedKey;
use tokio::sync::{mpsc, oneshot, watch};

/// Queue length between capture and the writer task.
pub const WRITE_CHANNEL_CAPACITY: usize = 1024;

const FRAME_BATCH_LIMIT: usize = 64;
const FRAME_BATCH_WAIT: Duration = Duration::from_millis(250);
/// How long to keep collecting frames while a retention or forget step is waiting.
///
/// The idle writer waits 250 ms so sparse frames share a transaction. A lifecycle
/// job is in the same task, so that wait would also stall the next delete and
/// push `InsertFrame` past the 50 ms capture budget.
const LIFECYCLE_FRAME_WAIT: Duration = Duration::from_millis(5);
/// How long after a semantic-index write the writer keeps the short frame
/// wait. The indexer sends its writes back to back while it has a backlog,
/// and each one would otherwise queue behind a frame batch's 250 ms wait
/// (and a frame behind each of those batches).
const INDEX_ACTIVE_FOR: Duration = Duration::from_secs(2);
const API_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_READERS: usize = 32;
const FORGET_LAST_MINUTES: RangeInclusive<u32> = 1..=1_440;

type Reply<T> = oneshot::Sender<Result<T, DbError>>;

enum Command {
    InsertFrame {
        frame: FrameWrite,
        boxes: Vec<OcrBoxWrite>,
        reply: Reply<FrameId>,
    },
    InsertAudioChunk {
        chunk: AudioChunkWrite,
        reply: Reply<AudioChunkId>,
    },
    FinishImageRedaction {
        frame_id: FrameId,
        boxes: Vec<OcrBoxWrite>,
        step: write_sql::ImageStep,
        reply: Reply<ImageRedactionFinish>,
    },
    UpsertAudioDevice {
        uid_hash: String,
        kind: &'static str,
        seen_at: i64,
        reply: Reply<i64>,
    },
    OpenAudioSegment {
        ts: i64,
        reply: Reply<OpenedSegmentKey>,
    },
    OpenAudioChunk {
        chunk: AudioChunkId,
        reply: Reply<OpenedAudioChunk>,
    },
    InsertTranscript {
        transcript: ChunkTranscriptWrite,
        reply: Reply<Vec<i64>>,
    },
    MarkAudioPending {
        chunk: AudioChunkId,
        reply: Reply<()>,
    },
    ClaimPendingAudio {
        reply: Reply<Option<AudioChunkId>>,
    },
    RenameSpeaker {
        speaker: SpeakerId,
        name: Option<String>,
        reply: Reply<Option<String>>,
    },
    MergeSpeakers {
        keep: SpeakerId,
        merge: SpeakerId,
        reply: Reply<()>,
    },
    ReassignTurn {
        turn: TurnId,
        speaker: Option<SpeakerId>,
        reply: Reply<()>,
    },
    DeleteSpeaker {
        speaker: SpeakerId,
        reply: Reply<()>,
    },
    EndSpeakerScope {
        scope: i64,
        reply: Reply<u64>,
    },
    ForgetSpeakerEmbeddings {
        all: bool,
        reply: Reply<u64>,
    },
    RememberedSpeakers {
        reply: Reply<Vec<crate::RememberedSpeaker>>,
    },
    RequeueAudio {
        reply: Reply<u64>,
    },
    StartMeeting {
        start: crate::MeetingStart,
        reply: Reply<MeetingId>,
    },
    EndMeeting {
        meeting: MeetingId,
        ended_at: i64,
        reply: Reply<bool>,
    },
    SetMeetingConsent {
        meeting: MeetingId,
        ack: i64,
        reply: Reply<()>,
    },
    CloseOpenMeetings {
        reply: Reply<u64>,
    },
    RecordConsentAck {
        kind: crate::ConsentKind,
        jurisdiction: String,
        text_version: u32,
        acked_at: i64,
        reply: Reply<i64>,
    },
    ConsentAck {
        kind: crate::ConsentKind,
        jurisdiction: String,
        min_version: u32,
        since: i64,
        reply: Reply<Option<i64>>,
    },
    ForgetMeeting {
        meeting: MeetingId,
        at: i64,
        delete_cited_chats: bool,
        reply: Reply<crate::MeetingForgotten>,
    },
    ChatCreateSession {
        created_at: i64,
        model_id: String,
        provider: String,
        reply: Reply<i64>,
    },
    ChatAppend {
        exchange: crate::ChatExchangeWrite,
        reply: Reply<crate::ChatExchangeIds>,
    },
    ChatDeleteSession {
        id: i64,
        reply: Reply<bool>,
    },
    ChatDeleteAll {
        reply: Reply<u64>,
    },
    UpsertApp {
        bundle_id: String,
        display_name: String,
        reply: Reply<AppId>,
    },
    RecordModel {
        row: crate::ModelInstalledRow,
        reply: Reply<()>,
    },
    RecordPlatform {
        row: crate::PlatformInfoRow,
        reply: Reply<bool>,
    },
    DeleteModel {
        model_id: String,
        reply: Reply<bool>,
    },
    InsertSegment {
        started_at: i64,
        ended_at: Option<i64>,
        key_id: Option<String>,
        reply: Reply<SegmentId>,
    },
    StartSession {
        started_at: i64,
        reply: Reply<SessionId>,
    },
    EndSession {
        id: SessionId,
        stopped_at: i64,
        stop_reason: Option<String>,
        reply: Reply<()>,
    },
    InsertAudit {
        audit: AuditWrite,
        reply: Reply<i64>,
    },
    ForgetRange {
        from_ts: i64,
        to_ts: i64,
        requested_at: i64,
        delete_cited_chats: bool,
        reply: Reply<ForgetOutcome>,
    },
    ShredSegment {
        id: SegmentId,
        shredded_at: i64,
        reply: Reply<ShredOutcome>,
    },
    TokenCreate {
        name: String,
        scope: String,
        hmac: Vec<u8>,
        created_at: i64,
        reply: Reply<TokenId>,
    },
    TokenRevoke {
        id: TokenId,
        revoked_at: i64,
        reply: Reply<()>,
    },
    TokenTouch {
        id: TokenId,
        last_used_at: i64,
        reply: Reply<()>,
    },
    TokenSetHmac {
        id: TokenId,
        hmac: Vec<u8>,
        reply: Reply<()>,
    },
    VerifyAudit {
        reply: Reply<Option<i64>>,
    },
    AppendEgress {
        row: crate::EgressLedgerWrite,
        reply: Reply<i64>,
    },
    VerifyEgress {
        reply: Reply<Option<i64>>,
    },
    GrantCreate {
        grant: crate::GrantWrite,
        reply: Reply<i64>,
    },
    GrantRevoke {
        id: i64,
        at: i64,
        reply: Reply<bool>,
    },
    GrantTake {
        take: crate::GrantTake,
        reply: Reply<Option<i64>>,
    },
    LensRunRecord {
        run: crate::LensRunWrite,
        reply: Reply<crate::LensRunTally>,
    },
    LensStoragePut {
        write: crate::LensStorageWrite,
        reply: Reply<()>,
    },
    LensStorageDelete {
        lens_id: i64,
        key: String,
        reply: Reply<bool>,
    },
    LensReceived {
        lens_id: i64,
        sources: Vec<(String, i64)>,
        at: i64,
        reply: Reply<()>,
    },
    LensSuggestion {
        write: crate::LensSuggestionWrite,
        reply: Reply<Option<i64>>,
    },
    LensRegister {
        lens: crate::LensRegistration,
        reply: Reply<i64>,
    },
    LensInstallBegin {
        lens: crate::LensInstallWrite,
        reply: Reply<i64>,
    },
    LensActivate {
        activation: crate::LensActivation,
        reply: Reply<()>,
    },
    LensUpdate {
        update: crate::LensUpdateWrite,
        reply: Reply<()>,
    },
    LensSetState {
        change: crate::LensStateWrite,
        reply: Reply<bool>,
    },
    LensUninstall {
        lens_id: i64,
        keep_suggestions: bool,
        at: i64,
        reply: Reply<Option<crate::LensUninstallTally>>,
    },
    PublisherTrust {
        publisher: crate::TrustedPublisherWrite,
        reply: Reply<bool>,
    },
    PublisherUntrust {
        key_id: String,
        at: i64,
        reply: Reply<crate::PublisherRemoval>,
    },
    RevocationApply {
        revocation: crate::RevocationWrite,
        reply: Reply<crate::RevocationOutcome>,
    },
    SpendReserve {
        month: u32,
        micro_usd: u64,
        limit: u64,
        reply: Reply<bool>,
    },
    ProviderInsert {
        provider: crate::CloudProviderWrite,
        reply: Reply<i64>,
    },
    ProviderModel {
        id: i64,
        model: Option<String>,
        reply: Reply<bool>,
    },
    ProviderEnabled {
        id: i64,
        enabled: bool,
        reply: Reply<bool>,
    },
    ProviderAudioWarning {
        id: i64,
        at: i64,
        reply: Reply<bool>,
    },
    MeetingCloudStt {
        meeting: MeetingId,
        provider_id: Option<i64>,
        reply: Reply<()>,
    },
    ProviderDelete {
        id: i64,
        reply: Reply<bool>,
    },
    AppendAudit {
        ts: i64,
        actor: Option<TokenId>,
        action: String,
        target: Option<String>,
        result: String,
        reply: Reply<i64>,
    },
    RebuildSearch {
        reply: Reply<()>,
    },
    IndexChunks {
        batch: crate::index_sql::ChunkBatch,
        reply: Reply<crate::index_sql::ChunkWriteOutcome>,
    },
    IndexVectors {
        model: String,
        vectors: Vec<(i64, Vec<f32>)>,
        at: i64,
        cap: u64,
        reply: Reply<crate::index_sql::VectorWriteOutcome>,
    },
    IndexRefuse {
        chunk: i64,
        reply: Reply<()>,
    },
    IndexActivate {
        model: String,
        reply: Reply<u64>,
    },
    IndexReset {
        reply: Reply<u64>,
    },
    SegmentFor {
        ts: i64,
        reply: Reply<SegmentId>,
    },
    OpenSegment {
        ts: i64,
        reply: Reply<OpenedSegmentKey>,
    },
    Retain {
        now: i64,
        policy: crate::RetainPolicy,
        reply: Reply<RetentionReport>,
    },
    /// Commit the open frame batch, then `PRAGMA wal_checkpoint(TRUNCATE)`.
    FlushCheckpoint {
        reply: Reply<()>,
    },
}

struct PendingFrame {
    frame: FrameWrite,
    boxes: Vec<OcrBoxWrite>,
    reply: Reply<FrameId>,
}

struct PendingAudio {
    chunk: AudioChunkWrite,
    reply: Reply<AudioChunkId>,
}

/// Frames and audio chunks committed together: audio is batched like frames.
#[derive(Default)]
struct Batch {
    frames: Vec<PendingFrame>,
    audio: Vec<PendingAudio>,
}

impl Batch {
    fn len(&self) -> usize {
        self.frames.len() + self.audio.len()
    }

    /// Adds an insert command; any other command is handed back.
    fn absorb(&mut self, command: Command) -> Option<Command> {
        match command {
            Command::InsertFrame { frame, boxes, reply } => {
                self.frames.push(PendingFrame { frame, boxes, reply });
            }
            Command::InsertAudioChunk { chunk, reply } => {
                self.audio.push(PendingAudio { chunk, reply });
            }
            other => return Some(other),
        }
        None
    }
}

/// Handle for the writer task.
///
/// Cloning this handle clones the queue sender. The task exits after every
/// clone is dropped and the queue has been drained. [`Debug`] prints the type name.
#[derive(Clone)]
pub struct DbWriter {
    tx: mpsc::Sender<Command>,
    faults: watch::Receiver<Option<FaultKind>>,
    metrics: Arc<Metrics>,
    // Held so the actor's watch channels stay open. Tests read them.
    #[cfg_attr(not(test), allow(dead_code))]
    pause: watch::Sender<bool>,
    #[cfg_attr(not(test), allow(dead_code))]
    pause_ack: watch::Receiver<bool>,
    #[cfg_attr(not(test), allow(dead_code))]
    inject: Arc<AtomicU8>,
    #[cfg_attr(not(test), allow(dead_code))]
    stop_after_key: Arc<AtomicBool>,
}

impl std::fmt::Debug for DbWriter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DbWriter")
    }
}

impl DbWriter {
    /// The latest fault, if the writer has stopped accepting writes.
    #[must_use]
    pub fn faults(&self) -> watch::Receiver<Option<FaultKind>> {
        self.faults.clone()
    }

    /// Enqueues a frame without waiting.
    ///
    /// [`WriteError::Backpressure`] means the queue is full. The dropped-frame
    /// counter is incremented once for that result. Do not await the returned
    /// receiver on the capture callback.
    pub fn try_insert_frame(
        &self,
        frame: FrameWrite,
    ) -> Result<oneshot::Receiver<Result<FrameId, DbError>>, WriteError> {
        self.try_insert_frame_with_boxes(frame, Vec::new())
    }

    /// [`try_insert_frame`](Self::try_insert_frame) plus the frame's text
    /// boxes for `ocr_boxes`, written in the same transaction (ADR 0028).
    ///
    /// Box text must already be scrubbed. Coordinates are clamped to 0..1.
    ///
    /// # Errors
    ///
    /// As [`try_insert_frame`](Self::try_insert_frame); too many boxes, or a
    /// box that is not finite, is [`DbError::Invalid`].
    pub fn try_insert_frame_with_boxes(
        &self,
        frame: FrameWrite,
        boxes: Vec<OcrBoxWrite>,
    ) -> Result<oneshot::Receiver<Result<FrameId, DbError>>, WriteError> {
        if self.faults.borrow().is_some() {
            return Err(WriteError::Db(DbError::Faulted));
        }
        validate_frame(&frame)?;
        write_sql::validate_boxes(&boxes)?;
        let (reply, rx) = oneshot::channel();
        match self.tx.try_send(Command::InsertFrame { frame, boxes, reply }) {
            Ok(()) => Ok(rx),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.metrics.record_frame_dropped_backpressure();
                Err(WriteError::Backpressure)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(WriteError::Closed),
        }
    }

    /// Enqueues an audio chunk row without waiting, batched with frames.
    ///
    /// The chunk's encrypted file must already exist. When this or the reply
    /// fails, the caller deletes the file. [`WriteError::Backpressure`] means
    /// the queue is full.
    pub fn try_insert_audio_chunk(
        &self,
        chunk: AudioChunkWrite,
    ) -> Result<oneshot::Receiver<Result<AudioChunkId, DbError>>, WriteError> {
        if self.faults.borrow().is_some() {
            return Err(WriteError::Db(DbError::Faulted));
        }
        audio_sql::validate_audio_chunk(&chunk)?;
        let (reply, rx) = oneshot::channel();
        match self.tx.try_send(Command::InsertAudioChunk { chunk, reply }) {
            Ok(()) => Ok(rx),
            Err(mpsc::error::TrySendError::Full(_)) => Err(WriteError::Backpressure),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(WriteError::Closed),
        }
    }

    /// Marks a Phase 0 or staged frame's image as region-redacted and stores
    /// its boxes (ADR 0028). With `drop_image`, `media_path` is cleared and
    /// returned for the caller to delete. A deleted or already-done frame is
    /// [`ImageRedactionFinish::Gone`].
    pub async fn finish_image_redaction(
        &self,
        frame_id: FrameId,
        boxes: Vec<OcrBoxWrite>,
        drop_image: bool,
    ) -> Result<ImageRedactionFinish, WriteError> {
        self.image_step(frame_id, boxes, write_sql::ImageStep::Finish { drop_image }).await
    }

    /// Stores the boxes the backfill is about to paint and marks the frame
    /// staged, before its file is replaced: a run stopped after the replace
    /// repaints these boxes instead of reading the painted image with OCR.
    /// A deleted or already-handled frame is [`ImageRedactionFinish::Gone`].
    pub async fn stage_image_redaction(
        &self,
        frame_id: FrameId,
        boxes: Vec<OcrBoxWrite>,
    ) -> Result<ImageRedactionFinish, WriteError> {
        self.image_step(frame_id, boxes, write_sql::ImageStep::Stage).await
    }

    async fn image_step(
        &self,
        frame_id: FrameId,
        boxes: Vec<OcrBoxWrite>,
        step: write_sql::ImageStep,
    ) -> Result<ImageRedactionFinish, WriteError> {
        write_sql::validate_boxes(&boxes)?;
        let (reply, rx) = oneshot::channel();
        let command = Command::FinishImageRedaction { frame_id, boxes, step, reply };
        self.send_wait(command, rx).await
    }

    /// The `audio_devices` row for a device hash (64 hex characters) of kind
    /// `"mic"` or `"system"`, created on first sight with a generic label,
    /// never the device's name. Waits up to 5 seconds for a queue slot.
    pub async fn upsert_audio_device(
        &self,
        uid_hash: &str,
        kind: &'static str,
        seen_at: i64,
    ) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command =
            Command::UpsertAudioDevice { uid_hash: uid_hash.to_owned(), kind, seen_at, reply };
        self.send_wait(command, rx).await
    }

    /// Opens the audio key for the hour that contains `ts`, creating the audio
    /// segment (and its key, wrapped under the audio root) when needed.
    ///
    /// The plaintext key is returned to the caller and is not logged.
    pub async fn open_audio_segment_key(&self, ts: i64) -> Result<OpenedSegmentKey, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::OpenAudioSegment { ts, reply }, rx).await
    }

    /// Opens a stored chunk's key and file path, for playback and the
    /// backfill. Creates nothing. An unknown or shredded chunk is
    /// [`DbError::Invalid`].
    pub async fn open_audio_chunk(
        &self,
        chunk: AudioChunkId,
    ) -> Result<OpenedAudioChunk, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::OpenAudioChunk { chunk, reply }, rx).await
    }

    /// Stores a chunk's scrubbed transcript with its full-text rows and marks
    /// the chunk `done`, in one transaction. Returns the transcript row ids.
    /// A chunk that is unknown or already done is [`DbError::Invalid`].
    pub async fn insert_transcript(
        &self,
        transcript: ChunkTranscriptWrite,
    ) -> Result<Vec<i64>, WriteError> {
        audio_sql::validate_transcript(&transcript)?;
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::InsertTranscript { transcript, reply }, rx).await
    }

    /// Leaves a chunk for the transcription backfill (`pending`), unless its
    /// transcript is already stored.
    pub async fn mark_audio_pending(&self, chunk: AudioChunkId) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::MarkAudioPending { chunk, reply }, rx).await
    }

    /// Claims the oldest `pending` chunk for the backfill, if any.
    pub async fn claim_pending_audio(&self) -> Result<Option<AudioChunkId>, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ClaimPendingAudio { reply }, rx).await
    }

    /// Names a speaker, or clears the name with `None`. The name is scrubbed
    /// at strict level (`scrub_title`) and cut to
    /// [`SPEAKER_LABEL_MAX_CHARS`](crate::SPEAKER_LABEL_MAX_CHARS); returns
    /// what was stored. Names come from the user only, never from screen
    /// content or calendars. An unknown speaker is [`DbError::Invalid`].
    pub async fn rename_speaker(
        &self,
        speaker: SpeakerId,
        name: Option<String>,
    ) -> Result<Option<String>, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::RenameSpeaker { speaker, name, reply }, rx).await
    }

    /// Merges `merge` into `keep`: turns and voiceprints move, `merge` is
    /// deleted, `keep` keeps its name (or takes `merge`'s if it has none).
    pub async fn merge_speakers(
        &self,
        keep: SpeakerId,
        merge: SpeakerId,
    ) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::MergeSpeakers { keep, merge, reply }, rx).await
    }

    /// Says who said one turn; `None` makes it unknown.
    pub async fn reassign_turn(
        &self,
        turn: TurnId,
        speaker: Option<SpeakerId>,
    ) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ReassignTurn { turn, speaker, reply }, rx).await
    }

    /// Deletes a speaker and its voiceprints; its turns become unknown.
    pub async fn delete_speaker(&self, speaker: SpeakerId) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::DeleteSpeaker { speaker, reply }, rx).await
    }

    /// A clustering scope ended: deletes the voiceprints of its speakers that
    /// are not remembered. Returns how many.
    pub async fn end_speaker_scope(&self, scope: i64) -> Result<u64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::EndSpeakerScope { scope, reply }, rx).await
    }

    /// Deletes the voiceprints of every speaker not remembered (at startup), or
    /// of every speaker (`all`: `audio.remember_speakers` was turned off).
    pub async fn forget_speaker_embeddings(&self, all: bool) -> Result<u64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ForgetSpeakerEmbeddings { all, reply }, rx).await
    }

    /// Remembered speakers and their mean voiceprints, read on the writer's
    /// connection so it sees every write before it. For the diarizer in this
    /// process only: biometric data, never serialized.
    pub async fn remembered_speakers(&self) -> Result<Vec<crate::RememberedSpeaker>, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::RememberedSpeakers { reply }, rx).await
    }

    /// Records a meeting in progress. Its title is scrubbed before it is
    /// stored.
    pub async fn start_meeting(&self, start: crate::MeetingStart) -> Result<MeetingId, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::StartMeeting { start, reply }, rx).await
    }

    /// Ends a meeting in progress at `ended_at`. Returns whether it was in
    /// progress.
    pub async fn end_meeting(&self, meeting: MeetingId, ended_at: i64) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::EndMeeting { meeting, ended_at, reply }, rx).await
    }

    /// Records the consent acknowledgement a meeting is recorded under.
    pub async fn set_meeting_consent(
        &self,
        meeting: MeetingId,
        ack: i64,
    ) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::SetMeetingConsent { meeting, ack, reply }, rx).await
    }

    /// At startup: meetings a crash left open end at their last audio chunk.
    pub async fn close_open_meetings(&self) -> Result<u64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::CloseOpenMeetings { reply }, rx).await
    }

    /// Records a consent acknowledgement. Returns its id.
    pub async fn record_consent_ack(
        &self,
        kind: crate::ConsentKind,
        jurisdiction: &str,
        text_version: u32,
        acked_at: i64,
    ) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        let jurisdiction = jurisdiction.to_owned();
        let command =
            Command::RecordConsentAck { kind, jurisdiction, text_version, acked_at, reply };
        self.send_wait(command, rx).await
    }

    /// The latest acknowledgement of `kind` for `jurisdiction` at
    /// `min_version` or later, given at `since` or later, read on the
    /// writer's connection so a new one is seen at once.
    pub async fn consent_ack(
        &self,
        kind: crate::ConsentKind,
        jurisdiction: &str,
        min_version: u32,
        since: i64,
    ) -> Result<Option<i64>, WriteError> {
        let (reply, rx) = oneshot::channel();
        let jurisdiction = jurisdiction.to_owned();
        let command = Command::ConsentAck { kind, jurisdiction, min_version, since, reply };
        self.send_wait(command, rx).await
    }

    /// "Don't record this meeting": deletes the meeting's audio chunks
    /// (files queued for unlinking), their transcripts with the FTS rows,
    /// speaker turns, embedding text units and voiceprints, and the meeting
    /// row itself, in one transaction. An audio hour left with no chunks has
    /// its key shredded. A chunk of the meeting written later is refused (its
    /// meeting no longer exists).
    ///
    /// Chats whose answer cited the meeting are deleted with their question
    /// (the app's default); [`DbWriter::forget_meeting_with`] can keep them.
    pub async fn forget_meeting(
        &self,
        meeting: MeetingId,
        at: i64,
    ) -> Result<crate::MeetingForgotten, WriteError> {
        self.forget_meeting_with(meeting, at, true).await
    }

    /// [`DbWriter::forget_meeting`], choosing what happens to chats that
    /// cited it: deleted with their question (`delete_cited_chats`), or kept
    /// with those citations removed and marked "sources forgotten".
    pub async fn forget_meeting_with(
        &self,
        meeting: MeetingId,
        at: i64,
        delete_cited_chats: bool,
    ) -> Result<crate::MeetingForgotten, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ForgetMeeting { meeting, at, delete_cited_chats, reply }, rx).await
    }

    /// Starts a local chat session for `model_id`. Its title is set by the first question.
    pub async fn create_chat_session(
        &self,
        created_at: i64,
        model_id: &str,
    ) -> Result<i64, WriteError> {
        self.create_chat_session_for(created_at, model_id, "local").await
    }

    /// Starts a chat session answered by `provider` (`local` or
    /// `cloud:<id>`, P2-13) with `model_id`.
    pub async fn create_chat_session_for(
        &self,
        created_at: i64,
        model_id: &str,
        provider: &str,
    ) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::ChatCreateSession {
            created_at,
            model_id: model_id.to_owned(),
            provider: provider.to_owned(),
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Stores a question and its validated answer in one transaction. A cited
    /// source deleted meanwhile is dropped and the answer marked. An unknown
    /// session is a constraint error.
    pub async fn append_chat_exchange(
        &self,
        exchange: crate::ChatExchangeWrite,
    ) -> Result<crate::ChatExchangeIds, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ChatAppend { exchange, reply }, rx).await
    }

    /// Deletes a chat session and its messages, then checkpoints so the WAL
    /// keeps no copy. `false` when there was no such session.
    pub async fn delete_chat_session(&self, id: i64) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ChatDeleteSession { id, reply }, rx).await
    }

    /// "Delete all chat history", then a checkpoint. Returns sessions deleted.
    pub async fn delete_all_chats(&self) -> Result<u64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ChatDeleteAll { reply }, rx).await
    }

    /// At startup, before transcription starts: chunks a previous run left
    /// `queued` (its in-memory queue is gone) become `pending`. Returns how many.
    pub async fn requeue_audio(&self) -> Result<u64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::RequeueAudio { reply }, rx).await
    }

    /// Inserts or updates an app. Waits up to 5 seconds for a queue slot.
    pub async fn upsert_app(
        &self,
        bundle_id: &str,
        display_name: &str,
    ) -> Result<AppId, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::UpsertApp {
            bundle_id: bundle_id.to_owned(),
            display_name: display_name.to_owned(),
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Records a verified model install. Waits up to 5 seconds for a queue slot.
    pub async fn record_model_installed(
        &self,
        row: crate::ModelInstalledRow,
    ) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::RecordModel { row, reply }, rx).await
    }

    /// Records which OS, capture backend and key store this start uses, unless
    /// it repeats the latest record. Waits up to 5 seconds for a queue slot.
    ///
    /// # Errors
    ///
    /// [`WriteError`] when a value is outside the table's checks or the
    /// writer is gone.
    pub async fn record_platform_info(
        &self,
        row: crate::PlatformInfoRow,
    ) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::RecordPlatform { row, reply }, rx).await
    }

    /// Deletes the install record for `model_id`. Waits up to 5 seconds for a queue slot.
    ///
    /// # Errors
    ///
    /// [`WriteError`] when the id is not a model id or the writer is gone.
    pub async fn delete_model_installed(&self, model_id: &str) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::DeleteModel { model_id: model_id.to_owned(), reply }, rx).await
    }

    /// Inserts a segment. Frames reference it. Waits up to 5 seconds for a queue slot.
    pub async fn insert_segment(
        &self,
        started_at: i64,
        ended_at: Option<i64>,
        key_id: Option<&str>,
    ) -> Result<SegmentId, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::InsertSegment {
            started_at,
            ended_at,
            key_id: key_id.map(str::to_owned),
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Starts a capture session. Waits up to 5 seconds for a queue slot.
    pub async fn start_session(&self, started_at: i64) -> Result<SessionId, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::StartSession { started_at, reply }, rx).await
    }

    /// Ends a capture session. Waits up to 5 seconds for a queue slot.
    pub async fn end_session(
        &self,
        id: SessionId,
        stopped_at: i64,
        stop_reason: Option<&str>,
    ) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::EndSession {
            id,
            stopped_at,
            stop_reason: stop_reason.map(str::to_owned),
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Commits the open frame batch and checkpoints the WAL.
    ///
    /// The checkpoint is `wal_checkpoint(TRUNCATE)`. This does not delete the
    /// database. A faulted writer returns an error and leaves the file in
    /// place for `aftersight doctor`.
    ///
    /// # Errors
    ///
    /// [`WriteError::Timeout`] when the queue does not accept the command
    /// within 5 seconds, [`WriteError::Closed`] when the writer has exited,
    /// and [`WriteError::Db`] when the statement fails or the writer is faulted.
    pub async fn flush_and_checkpoint(&self) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::FlushCheckpoint { reply }, rx).await
    }

    /// Appends an audit row. Waits up to 5 seconds for a queue slot.
    pub async fn insert_audit(&self, audit: AuditWrite) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::InsertAudit { audit, reply }, rx).await
    }

    /// Deletes frames in the inclusive timestamp range.
    ///
    /// The `forget_requests` row is committed before any delete. A segment whose
    /// whole hour is inside the range loses its wrapped key first. Media paths
    /// are queued for [`crate::MediaCleanup`]. `PRAGMA wal_checkpoint(TRUNCATE)`
    /// runs before the request is marked complete. Work yields between batches
    /// of 128 rows so capture inserts can commit.
    ///
    /// Chats whose answer cited a deleted frame or transcript are deleted
    /// with their question (the app's default); [`DbWriter::forget_range_with`]
    /// can keep them.
    pub async fn forget_range(
        &self,
        from_ts: i64,
        to_ts: i64,
        requested_at: i64,
    ) -> Result<ForgetOutcome, WriteError> {
        self.forget_range_with(from_ts, to_ts, requested_at, true).await
    }

    /// [`DbWriter::forget_range`], choosing what happens to chats that cited
    /// what was deleted: deleted with their question (`delete_cited_chats`),
    /// or kept with those citations removed and marked "sources forgotten".
    /// The choice is stored with the request, so a resumed forget keeps it.
    pub async fn forget_range_with(
        &self,
        from_ts: i64,
        to_ts: i64,
        requested_at: i64,
        delete_cited_chats: bool,
    ) -> Result<ForgetOutcome, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command =
            Command::ForgetRange { from_ts, to_ts, requested_at, delete_cited_chats, reply };
        self.send_wait(command, rx).await
    }

    /// Crypto-shreds one segment: clears its wrapped key, then deletes its frames.
    ///
    /// Media paths are queued for [`crate::MediaCleanup`] and an audit row is
    /// written. An unknown segment is a constraint error.
    pub async fn shred_segment(
        &self,
        id: SegmentId,
        shredded_at: i64,
    ) -> Result<ShredOutcome, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ShredSegment { id, shredded_at, reply }, rx).await
    }

    /// Inserts an API token row. `hmac` is 32 bytes and is not the bearer secret.
    pub async fn create_token(
        &self,
        name: &str,
        scope: &str,
        hmac: &[u8],
        created_at: i64,
    ) -> Result<TokenId, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::TokenCreate {
            name: name.to_owned(),
            scope: scope.to_owned(),
            hmac: hmac.to_vec(),
            created_at,
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Revokes a token. A second revoke of the same token succeeds.
    pub async fn revoke_token(&self, id: TokenId, revoked_at: i64) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::TokenRevoke { id, revoked_at, reply }, rx).await
    }

    /// Replaces the stored HMAC of an active token. `hmac` is 32 bytes.
    ///
    /// A revoked token is left unchanged.
    pub async fn set_token_hmac(&self, id: TokenId, hmac: &[u8]) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::TokenSetHmac { id, hmac: hmac.to_vec(), reply }, rx).await
    }

    /// Appends an audit row and links it to the previous HMAC with the audit key.
    ///
    /// The previous link is read on the writer task, so concurrent appends stay
    /// one chain. `action` and `result` are short labels, not captured text.
    pub async fn append_chained_audit(
        &self,
        ts: i64,
        actor: Option<TokenId>,
        action: &str,
        target: Option<&str>,
        result: &str,
    ) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        let command = Command::AppendAudit {
            ts,
            actor,
            action: action.to_owned(),
            target: target.map(str::to_owned),
            result: result.to_owned(),
            reply,
        };
        self.send_wait(command, rx).await
    }

    /// Checks the whole audit chain with the audit key.
    ///
    /// Runs on the writer task, so no append lands mid-check. `Ok(None)` is an
    /// intact chain; `Ok(Some(id))` is the first row that does not match.
    pub async fn verify_audit_chain(&self) -> Result<Option<i64>, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::VerifyAudit { reply }, rx).await
    }

    /// Appends one `egress_ledger` row, chained to the previous one with the
    /// audit key (ADR 0046). Runs on the writer task, so concurrent appends
    /// stay one chain. The row is metadata only, never a payload.
    pub async fn append_egress_ledger(
        &self,
        row: crate::EgressLedgerWrite,
    ) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::AppendEgress { row, reply }, rx).await
    }

    /// Checks the whole egress ledger chain with the audit key. `Ok(None)` is
    /// an intact chain; `Ok(Some(id))` is the first row that does not match.
    pub async fn verify_egress_chain(&self) -> Result<Option<i64>, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::VerifyEgress { reply }, rx).await
    }

    /// Creates a standing grant (desktop app only, ADR 0047) and returns its id.
    pub async fn create_grant(&self, grant: crate::GrantWrite) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::GrantCreate { grant, reply }, rx).await
    }

    /// Revokes a grant now. `Ok(false)` when it is unknown or already revoked.
    pub async fn revoke_grant(&self, id: i64, at: i64) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::GrantRevoke { id, at, reply }, rx).await
    }

    /// Records one lens run (ADR 0050) and quarantines the lens after
    /// [`crate::LENS_QUARANTINE_AFTER`] consecutive failures, in one
    /// transaction.
    pub async fn record_lens_run(
        &self,
        run: crate::LensRunWrite,
    ) -> Result<crate::LensRunTally, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensRunRecord { run, reply }, rx).await
    }

    /// Writes one sealed lens storage value (P2-17). The host has already
    /// checked the caps, the quota and that every source was received.
    pub async fn put_lens_storage(&self, write: crate::LensStorageWrite) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensStoragePut { write, reply }, rx).await
    }

    /// Deletes one lens storage key. `Ok(true)` when it existed.
    pub async fn delete_lens_storage(&self, lens_id: i64, key: String) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensStorageDelete { lens_id, key, reply }, rx).await
    }

    /// Adds to a lens's seen-set: `(kind, id)` with kind `F`, `T`, `N` or
    /// `E` (P2-17). Keeps at most [`crate::LENS_RECEIVED_MAX`] per lens.
    pub async fn record_lens_received(
        &self,
        lens_id: i64,
        sources: Vec<(String, i64)>,
        at: i64,
    ) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensReceived { lens_id, sources, at, reply }, rx).await
    }

    /// Adds a lens suggestion unless the lens already added `per_day` in the
    /// last 24 hours (checked in the same transaction). `Ok(None)` when rate
    /// limited.
    pub async fn add_lens_suggestion(
        &self,
        write: crate::LensSuggestionWrite,
    ) -> Result<Option<i64>, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensSuggestion { write, reply }, rx).await
    }

    /// Writes an installing lens's row (`disabled`, reason `installing`, no
    /// key yet) and returns its id (ADR 0051).
    pub async fn begin_lens_install(
        &self,
        lens: crate::LensInstallWrite,
    ) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensInstallBegin { lens, reply }, rx).await
    }

    /// Stores the wrapped key and enables an installing lens; audited.
    pub async fn activate_lens(&self, activation: crate::LensActivation) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensActivate { activation, reply }, rx).await
    }

    /// Replaces an installed lens's version, manifest, component hash and
    /// grants, if `from_version` is still current; audited.
    pub async fn update_lens(&self, update: crate::LensUpdateWrite) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensUpdate { update, reply }, rx).await
    }

    /// Enables, disables or quarantines a lens; audited. `Ok(false)` when
    /// nothing changed. A quarantine is lifted only by uninstalling.
    pub async fn set_lens_state(&self, change: crate::LensStateWrite) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensSetState { change, reply }, rx).await
    }

    /// Deletes a lens's storage rows, crypto-shreds its key, deletes (or keeps)
    /// its suggestions and its row, and audits it, in one transaction.
    /// `Ok(None)` when no such lens.
    pub async fn uninstall_lens(
        &self,
        lens_id: i64,
        keep_suggestions: bool,
        at: i64,
    ) -> Result<Option<crate::LensUninstallTally>, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensUninstall { lens_id, keep_suggestions, at, reply }, rx).await
    }

    /// Trusts a publisher key; audited. `Ok(false)` when already trusted.
    pub async fn trust_publisher(
        &self,
        publisher: crate::TrustedPublisherWrite,
    ) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::PublisherTrust { publisher, reply }, rx).await
    }

    /// Stops trusting a user-added publisher with no installed lenses; audited.
    pub async fn untrust_publisher(
        &self,
        key_id: String,
        at: i64,
    ) -> Result<crate::PublisherRemoval, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::PublisherUntrust { key_id, at, reply }, rx).await
    }

    /// Applies a verified revocation list: records its sequence and
    /// quarantines the listed lenses, with an audit row each.
    pub async fn apply_revocation(
        &self,
        revocation: crate::RevocationWrite,
    ) -> Result<crate::RevocationOutcome, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::RevocationApply { revocation, reply }, rx).await
    }

    /// Inserts an enabled `lenses` row and returns its id (ADR 0050). A
    /// duplicate package id is a constraint error.
    pub async fn register_lens(&self, lens: crate::LensRegistration) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::LensRegister { lens, reply }, rx).await
    }

    /// Takes one use of an active grant that covers `take`; its id, or `None`.
    pub async fn take_grant(&self, take: crate::GrantTake) -> Result<Option<i64>, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::GrantTake { take, reply }, rx).await
    }

    /// Adds estimated spend to a month (`yyyymm`) unless the total would pass
    /// `limit`, in micro-dollars. `Ok(true)` when added.
    pub async fn reserve_cloud_spend(
        &self,
        month: u32,
        micro_usd: u64,
        limit: u64,
    ) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::SpendReserve { month, micro_usd, limit, reply }, rx).await
    }

    /// Sets a cloud provider's chosen model. False when the id is absent.
    pub async fn set_cloud_provider_model(
        &self,
        id: i64,
        model: Option<String>,
    ) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ProviderModel { id, model, reply }, rx).await
    }

    /// Turns a cloud provider on or off. False when the id is absent.
    pub async fn set_cloud_provider_enabled(
        &self,
        id: i64,
        enabled: bool,
    ) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ProviderEnabled { id, enabled, reply }, rx).await
    }

    /// Records the one-time warning that spoken secrets reach a cloud
    /// speech-to-text provider (P2-14). The first time is kept. False when
    /// the id is absent or not a speech-to-text provider.
    pub async fn ack_cloud_audio_warning(&self, id: i64, at: i64) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ProviderAudioWarning { id, at, reply }, rx).await
    }

    /// Records (or clears) the cloud speech-to-text provider the user chose
    /// for a meeting (P2-14).
    pub async fn set_meeting_cloud_stt(
        &self,
        meeting: MeetingId,
        provider_id: Option<i64>,
    ) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::MeetingCloudStt { meeting, provider_id, reply }, rx).await
    }

    /// Deletes a cloud provider and its grants. False when the id is absent.
    pub async fn delete_cloud_provider(&self, id: i64) -> Result<bool, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ProviderDelete { id, reply }, rx).await
    }

    /// Adds a configured cloud provider and returns its id.
    pub async fn insert_cloud_provider(
        &self,
        provider: crate::CloudProviderWrite,
    ) -> Result<i64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::ProviderInsert { provider, reply }, rx).await
    }

    /// Records `last_used_at` for a token that is still active.
    pub async fn touch_token(&self, id: TokenId, last_used_at: i64) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::TokenTouch { id, last_used_at, reply }, rx).await
    }

    /// Rebuilds `frame_text_fts` from the frames already stored.
    ///
    /// Runs on the writer task, in one transaction, so it does not race an insert.
    pub async fn rebuild_search(&self) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::RebuildSearch { reply }, rx).await
    }

    /// Stores a chunker round: chunks, near-duplicate merges, and how far it
    /// has read, in one transaction. Chunks with a member deleted meanwhile
    /// are dropped.
    pub async fn index_chunks(
        &self,
        batch: crate::index_sql::ChunkBatch,
    ) -> Result<crate::index_sql::ChunkWriteOutcome, WriteError> {
        crate::index_sql::validate_chunks(&batch)?;
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::IndexChunks { batch, reply }, rx).await
    }

    /// Stores up to 64 of `model`'s vectors (384 floats each) and holds the
    /// index to `cap` vectors, oldest dropped first. Vectors are never
    /// logged or returned.
    pub async fn index_vectors(
        &self,
        model: &str,
        vectors: Vec<(i64, Vec<f32>)>,
        at: i64,
        cap: u64,
    ) -> Result<crate::index_sql::VectorWriteOutcome, WriteError> {
        crate::index_sql::validate_vectors(model, &vectors)?;
        let (reply, rx) = oneshot::channel();
        let model = model.to_owned();
        self.send_wait(Command::IndexVectors { model, vectors, at, cap, reply }, rx).await
    }

    /// Marks a chunk refused by the embedder's scrubber check.
    pub async fn index_refuse(&self, chunk: i64) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::IndexRefuse { chunk, reply }, rx).await
    }

    /// Makes `model` the search model; see `index_sql::activate`. A model
    /// still missing vectors is [`DbError::Constraint`].
    pub async fn index_activate(&self, model: &str) -> Result<u64, WriteError> {
        crate::index_sql::validate_vectors(model, &[])?;
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::IndexActivate { model: model.to_owned(), reply }, rx).await
    }

    /// `reindex`: deletes every chunk and vector; the indexer starts over.
    pub async fn index_reset(&self) -> Result<u64, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::IndexReset { reply }, rx).await
    }

    /// Returns the 1-hour segment that contains `ts`, creating it when needed.
    ///
    /// The new segment's media key is wrapped under the media root and stored in
    /// `segments.wrapped_key`. The plaintext key is not returned.
    pub async fn segment_for(&self, ts: i64) -> Result<SegmentId, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::SegmentFor { ts, reply }, rx).await
    }

    /// Opens the media key for the hour that contains `ts`.
    ///
    /// The plaintext key is returned to the caller and is not logged.
    pub async fn open_segment_key(&self, ts: i64) -> Result<OpenedSegmentKey, WriteError> {
        let (reply, rx) = oneshot::channel();
        self.send_wait(Command::OpenSegment { ts, reply }, rx).await
    }

    /// Shreds segments older than `keep_days` and, when the store is over
    /// `max_storage_gb`, the oldest segments until usage is at most 90% of that cap.
    ///
    /// The open hour is kept. Work runs on the writer queue in batches of at most
    /// 128 rows, yielding to frame inserts between batches. A gigabyte is
    /// `1_000_000_000` bytes.
    pub async fn retain(
        &self,
        now_ms: i64,
        keep_days: u32,
        max_storage_gb: u32,
    ) -> Result<RetentionReport, WriteError> {
        self.retain_with(
            now_ms,
            crate::RetainPolicy {
                keep_days,
                keep_audio_days: keep_days,
                keep_transcripts_days: keep_days,
                max_storage_gb,
                remember_speakers: true,
                shred_text_over_cap: false,
            },
        )
        .await
    }

    /// [`DbWriter::retain`] with a separate audio and transcript lifetime.
    ///
    /// Audio older than `keep_audio_days` is crypto-shredded (wrapped key
    /// first). Transcripts last until `keep_transcripts_days`. Work is one
    /// small transaction at a time on this queue, so a waiting frame or audio
    /// insert runs between batches.
    pub async fn retain_with(
        &self,
        now_ms: i64,
        policy: crate::RetainPolicy,
    ) -> Result<RetentionReport, WriteError> {
        if !KEEP_DAYS_RANGE.contains(&policy.keep_days)
            || !KEEP_DAYS_RANGE.contains(&policy.keep_audio_days)
            || !KEEP_DAYS_RANGE.contains(&policy.keep_transcripts_days)
            || !MAX_STORAGE_GB_RANGE.contains(&policy.max_storage_gb)
            || policy.keep_audio_days > policy.keep_days
            || policy.keep_transcripts_days > policy.keep_days
        {
            return Err(WriteError::Db(DbError::Invalid));
        }
        let (reply, rx) = oneshot::channel();
        let command = Command::Retain { now: now_ms, policy, reply };
        self.send_wait(command, rx).await
    }

    /// Forgets the last `minutes` ending at `now_ms`.
    ///
    /// `minutes` is 1 through 1440. This is the UI and CLI helper for 5, 15, and
    /// 60 minutes.
    pub async fn forget_last(
        &self,
        minutes: u32,
        now_ms: i64,
    ) -> Result<ForgetOutcome, WriteError> {
        self.forget_last_with(minutes, now_ms, true).await
    }

    /// [`DbWriter::forget_last`] with the chat choice of [`DbWriter::forget_range_with`].
    pub async fn forget_last_with(
        &self,
        minutes: u32,
        now_ms: i64,
        delete_cited_chats: bool,
    ) -> Result<ForgetOutcome, WriteError> {
        if !FORGET_LAST_MINUTES.contains(&minutes) {
            return Err(WriteError::Db(DbError::Invalid));
        }
        let from = now_ms.saturating_sub(i64::from(minutes).saturating_mul(60_000));
        self.forget_range_with(from, now_ms, now_ms, delete_cited_chats).await
    }

    async fn send_wait<T>(
        &self,
        command: Command,
        rx: oneshot::Receiver<Result<T, DbError>>,
    ) -> Result<T, WriteError> {
        if self.faults.borrow().is_some() {
            return Err(WriteError::Db(DbError::Faulted));
        }
        match tokio::time::timeout(API_WRITE_TIMEOUT, self.tx.send(command)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(WriteError::Closed),
            Err(_) => return Err(WriteError::Timeout),
        }
        match rx.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => Err(WriteError::Db(err)),
            Err(_) => Err(WriteError::Closed),
        }
    }

    /// Pauses the writer and injects a fault. Compiled for tests.
    #[cfg(test)]
    pub(crate) fn test_controls(&self) -> TestControls {
        TestControls {
            pause: self.pause.clone(),
            ack: self.pause_ack.clone(),
            inject: Arc::clone(&self.inject),
            stop_after_key: Arc::clone(&self.stop_after_key),
        }
    }
}

/// Test-only pause and fault injection.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestControls {
    pause: watch::Sender<bool>,
    ack: watch::Receiver<bool>,
    inject: Arc<AtomicU8>,
    stop_after_key: Arc<AtomicBool>,
}

#[cfg(test)]
impl TestControls {
    /// Blocks until the writer has stopped taking commands.
    pub(crate) async fn pause(&mut self) {
        let _ = self.pause.send(true);
        loop {
            if *self.ack.borrow() {
                return;
            }
            if self.ack.changed().await.is_err() {
                return;
            }
        }
    }

    /// Lets the writer take commands again.
    pub(crate) fn resume(&self) {
        let _ = self.pause.send(false);
    }

    /// The next key-clear commit stops that job. Rows and media stay for resume.
    pub(crate) fn stop_after_key_shred(&self) {
        self.stop_after_key.store(true, Ordering::SeqCst);
    }

    /// The next transaction fails as `kind` and the writer latches that fault.
    pub(crate) fn inject(&self, kind: FaultKind) {
        let code = match kind {
            FaultKind::Io => 1,
            FaultKind::Corrupt => 2,
            FaultKind::Full => 3,
            FaultKind::NotADatabase => 4,
        };
        self.inject.store(code, Ordering::SeqCst);
    }
}

/// The writer task plus the read-only pool.
///
/// Dropping this drops the queue sender. The task drains queued commands, then
/// releases `writer.lock`. [`Debug`] prints the type name.
pub struct CaptureDb {
    writer: DbWriter,
    reader: DbReader,
}

impl std::fmt::Debug for CaptureDb {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CaptureDb")
    }
}

impl CaptureDb {
    /// Opens `data_dir/capture.db` and spawns the writer.
    ///
    /// `data_dir` must already exist. A second open of the same directory, in
    /// this process or another, returns [`DbError::AlreadyRunning`]. Call this
    /// on a tokio runtime. `reader_count` is 1 through 32. The default pool size
    /// is [`crate::DEFAULT_READER_COUNT`]. `secrets` stays with the writer for
    /// segment wrapping and the audit chain. `cleanup` unlinks media after a
    /// shred or a forget.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        data_dir: &Path,
        key: &DerivedKey,
        secrets: WriterSecrets,
        cleanup: Arc<dyn MediaCleanup>,
        app_version: &str,
        clock: &dyn Clock,
        metrics: Arc<Metrics>,
        reader_count: usize,
    ) -> Result<Self, DbError> {
        if !(1..=MAX_READERS).contains(&reader_count) {
            return Err(DbError::Invalid);
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(DbError::Operation);
        }
        let guard = WriterGuard::acquire(data_dir)?;
        let path = data_dir.join("capture.db");
        let db = Db::open(&path, key, app_version, clock)?;
        let mut connections = Vec::with_capacity(reader_count);
        for _ in 0..reader_count {
            connections.push(connect_reader(&path, key)?);
        }
        let reader = DbReader::new(connections)?;
        let (tx, rx) = mpsc::channel(WRITE_CHANNEL_CAPACITY);
        let (fault_tx, fault_rx) = watch::channel(None);
        let (pause_tx, pause_rx) = watch::channel(false);
        let (ack_tx, ack_rx) = watch::channel(false);
        let inject = Arc::new(AtomicU8::new(0));
        let stop_after_key = Arc::new(AtomicBool::new(false));
        let writer = DbWriter {
            tx,
            faults: fault_rx,
            metrics: Arc::clone(&metrics),
            pause: pause_tx,
            pause_ack: ack_rx,
            inject: Arc::clone(&inject),
            stop_after_key: Arc::clone(&stop_after_key),
        };
        let actor = Actor {
            db: Some(db),
            db_path: path,
            media: Some(secrets.media_root),
            audio: Some(secrets.audio_root),
            audit: Some(secrets.audit_key),
            cleanup,
            rx,
            faults: fault_tx,
            metrics,
            pause: pause_rx,
            pause_ack: ack_tx,
            inject,
            stop_after_key,
            active: None,
            queued: VecDeque::new(),
            resume: true,
            index_busy_until: None,
            _guard: guard,
        };
        tokio::spawn(async move { actor.run().await });
        Ok(Self { writer, reader })
    }

    /// The read-write handle.
    #[must_use]
    pub fn writer(&self) -> &DbWriter {
        &self.writer
    }

    /// The read-only pool.
    #[must_use]
    pub fn reader(&self) -> &DbReader {
        &self.reader
    }

    /// Deletes media files that have no frame row.
    ///
    /// Call this at startup, after the database is open. Symlinks are left alone.
    pub async fn reconcile_media(&self, media_dir: &Path) -> Result<u64, DbError> {
        let known = self.reader.media_paths().await?;
        Ok(crate::media::sweep_orphan_files(media_dir, &known))
    }

    /// Searches captured text. An empty query lists the timeline.
    ///
    /// The deadline defaults to [`crate::SEARCH_TIMEOUT`]. Dropping the future
    /// interrupts the statement.
    pub async fn search(&self, query: crate::SearchQuery) -> Result<crate::SearchPage, DbError> {
        self.reader.search(query).await
    }
}

type PanicPayload = Box<dyn std::any::Any + Send>;
type BatchResult<I> = Result<Vec<Result<I, DbError>>, StatementError>;
type BatchJoin<I> = Result<(Db, Result<BatchResult<I>, PanicPayload>), tokio::task::JoinError>;

struct Actor {
    db: Option<Db>,
    db_path: PathBuf,
    media: Option<DerivedKey>,
    audio: Option<DerivedKey>,
    audit: Option<DerivedKey>,
    cleanup: Arc<dyn MediaCleanup>,
    rx: mpsc::Receiver<Command>,
    faults: watch::Sender<Option<FaultKind>>,
    metrics: Arc<Metrics>,
    pause: watch::Receiver<bool>,
    pause_ack: watch::Sender<bool>,
    inject: Arc<AtomicU8>,
    stop_after_key: Arc<AtomicBool>,
    active: Option<Active>,
    queued: VecDeque<Active>,
    resume: bool,
    /// Until when the semantic indexer counts as busy; see `INDEX_ACTIVE_FOR`.
    index_busy_until: Option<tokio::time::Instant>,
    _guard: WriterGuard,
}

impl Actor {
    async fn run(mut self) {
        loop {
            if self.parked().await.is_err() {
                break;
            }
            if self.faults.borrow().is_some() {
                match self.rx.recv().await {
                    Some(command) => reject(command),
                    None => break,
                }
                continue;
            }
            tokio::select! {
                biased;
                changed = self.pause.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                incoming = self.rx.recv() => {
                    match incoming {
                        None => break,
                        Some(command @ (Command::InsertFrame { .. } | Command::InsertAudioChunk { .. })) => {
                            let mut batch = Batch::default();
                            let _ = batch.absorb(command);
                            if self.collect_and_commit(batch).await.is_err() {
                                break;
                            }
                        }
                        Some(other) => self.dispatch(other).await,
                    }
                }
                () = std::future::ready(()), if self.wants_lifecycle() => {
                    self.lifecycle().await;
                }
            }
        }
    }

    async fn parked(&mut self) -> Result<(), ()> {
        loop {
            let paused = *self.pause.borrow();
            let _ = self.pause_ack.send(paused);
            if !paused {
                return Ok(());
            }
            if self.pause.changed().await.is_err() {
                return Err(());
            }
        }
    }

    async fn collect_and_commit(&mut self, mut batch: Batch) -> Result<(), ()> {
        let wait = if self.wants_lifecycle() || self.indexing() {
            LIFECYCLE_FRAME_WAIT
        } else {
            FRAME_BATCH_WAIT
        };
        let sleep = tokio::time::sleep(wait);
        tokio::pin!(sleep);
        loop {
            if batch.len() >= FRAME_BATCH_LIMIT {
                self.commit_batch(std::mem::take(&mut batch)).await;
                return Ok(());
            }
            tokio::select! {
                biased;
                changed = self.pause.changed() => {
                    self.commit_batch(std::mem::take(&mut batch)).await;
                    if changed.is_err() {
                        return Err(());
                    }
                    return Ok(());
                }
                () = &mut sleep => {
                    self.commit_batch(std::mem::take(&mut batch)).await;
                    return Ok(());
                }
                incoming = self.rx.recv() => {
                    match incoming.map(|command| batch.absorb(command)) {
                        Some(None) => {}
                        Some(Some(other)) => {
                            self.commit_batch(std::mem::take(&mut batch)).await;
                            self.dispatch(other).await;
                            return Ok(());
                        }
                        None => {
                            self.commit_batch(std::mem::take(&mut batch)).await;
                            return Err(());
                        }
                    }
                }
            }
        }
    }

    async fn commit_batch(&mut self, batch: Batch) {
        self.commit_frames(batch.frames).await;
        self.commit_audio(batch.audio).await;
    }

    async fn commit_audio(&mut self, chunks: Vec<PendingAudio>) {
        if chunks.is_empty() {
            return;
        }
        let (owned, replies): (Vec<_>, Vec<_>) =
            chunks.into_iter().map(|pending| (pending.chunk, pending.reply)).unzip();
        if self.faults.borrow().is_some() {
            replies.into_iter().for_each(fail);
            return;
        }
        let Some(db) = self.db.take() else {
            replies.into_iter().for_each(fail);
            return;
        };
        let inject = Arc::clone(&self.inject);
        let joined = tokio::task::spawn_blocking(move || {
            let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(kind) = take_inject(&inject) {
                    return Err(StatementError::Fatal(kind));
                }
                audio_sql::commit_audio_batch(db.connection(), &owned)
            }));
            (db, caught)
        })
        .await;
        self.finish_batch(joined, replies);
    }

    async fn commit_frames(&mut self, frames: Vec<PendingFrame>) {
        if frames.is_empty() {
            return;
        }
        if self.faults.borrow().is_some() {
            reply_faulted(frames);
            return;
        }
        let Some(db) = self.db.take() else {
            reply_faulted(frames);
            return;
        };
        let inject = Arc::clone(&self.inject);
        let mut replies = Vec::with_capacity(frames.len());
        let mut owned = Vec::with_capacity(frames.len());
        for pending in frames {
            owned.push((pending.frame, pending.boxes));
            replies.push(pending.reply);
        }
        let joined = tokio::task::spawn_blocking(move || {
            let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(kind) = take_inject(&inject) {
                    return Err(StatementError::Fatal(kind));
                }
                write_sql::commit_frame_batch(db.connection(), &owned)
            }));
            (db, caught)
        })
        .await;
        self.finish_batch(joined, replies);
    }

    fn finish_batch<I>(&mut self, joined: BatchJoin<I>, replies: Vec<Reply<I>>) {
        match joined {
            Ok((db, Ok(Ok(results)))) => {
                self.db = Some(db);
                for (reply, result) in replies.into_iter().zip(results) {
                    let _ = reply.send(result);
                }
            }
            Ok((db, Ok(Err(StatementError::Fatal(kind))))) => {
                self.db = Some(db);
                self.enter_fault(kind);
                for reply in replies {
                    let _ = reply.send(Err(DbError::Faulted));
                }
            }
            Ok((db, Ok(Err(StatementError::Db(err))))) => {
                self.db = Some(db);
                for reply in replies {
                    let _ = reply.send(Err(err));
                }
            }
            Ok((db, Err(_panic))) => {
                self.db = Some(db);
                self.enter_fault(FaultKind::Io);
                for reply in replies {
                    let _ = reply.send(Err(DbError::Faulted));
                }
            }
            Err(_join) => {
                self.enter_fault(FaultKind::Io);
                for reply in replies {
                    let _ = reply.send(Err(DbError::Faulted));
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn dispatch(&mut self, command: Command) {
        match command {
            Command::InsertFrame { frame, boxes, reply } => {
                self.commit_frames(vec![PendingFrame { frame, boxes, reply }]).await;
            }
            Command::InsertAudioChunk { chunk, reply } => {
                self.commit_audio(vec![PendingAudio { chunk, reply }]).await;
            }
            Command::FinishImageRedaction { frame_id, boxes, step, reply } => {
                self.run_sql(reply, move |conn| {
                    write_sql::image_redaction_step(conn, frame_id, &boxes, step)
                })
                .await;
            }
            Command::UpsertAudioDevice { uid_hash, kind, seen_at, reply } => {
                self.run_sql(reply, move |conn| {
                    audio_sql::upsert_audio_device(conn, &uid_hash, kind, seen_at)
                })
                .await;
            }
            Command::OpenAudioSegment { ts, reply } => {
                self.with_root(Root::Audio, reply, move |conn, audio| {
                    audio_sql::open_audio_segment(conn, audio, ts)
                })
                .await;
            }
            Command::OpenAudioChunk { chunk, reply } => {
                self.with_root(Root::Audio, reply, move |conn, audio| {
                    audio_sql::open_audio_chunk(conn, audio, chunk)
                })
                .await;
            }
            Command::InsertTranscript { transcript, reply } => {
                self.run_sql(reply, move |conn| audio_sql::insert_transcript(conn, &transcript))
                    .await;
            }
            Command::MarkAudioPending { chunk, reply } => {
                self.run_sql(reply, move |conn| audio_sql::mark_pending(conn, chunk)).await;
            }
            Command::ClaimPendingAudio { reply } => {
                self.run_sql(reply, audio_sql::claim_pending).await;
            }
            Command::RenameSpeaker { speaker, name, reply } => {
                self.run_sql(reply, move |conn| {
                    speaker_sql::rename_speaker(conn, speaker, name.as_deref())
                })
                .await;
            }
            Command::MergeSpeakers { keep, merge, reply } => {
                self.run_sql(reply, move |conn| speaker_sql::merge_speakers(conn, keep, merge))
                    .await;
            }
            Command::ReassignTurn { turn, speaker, reply } => {
                self.run_sql(reply, move |conn| speaker_sql::reassign_turn(conn, turn, speaker))
                    .await;
            }
            Command::DeleteSpeaker { speaker, reply } => {
                self.run_sql(reply, move |conn| speaker_sql::delete_speaker(conn, speaker)).await;
            }
            Command::EndSpeakerScope { scope, reply } => {
                self.run_sql(reply, move |conn| speaker_sql::end_speaker_scope(conn, scope)).await;
            }
            Command::RememberedSpeakers { reply } => {
                self.run_sql(reply, |conn| {
                    speaker_sql::remembered_speakers(conn).map_err(StatementError::Db)
                })
                .await;
            }
            Command::ForgetSpeakerEmbeddings { all, reply } => {
                self.run_sql(reply, move |conn| speaker_sql::forget_speaker_embeddings(conn, all))
                    .await;
            }
            Command::RequeueAudio { reply } => {
                self.run_sql(reply, audio_sql::requeue_queued).await;
            }
            Command::StartMeeting { start, reply } => {
                self.run_sql(reply, move |conn| meeting_sql::start_meeting(conn, &start)).await;
            }
            Command::EndMeeting { meeting, ended_at, reply } => {
                self.run_sql(reply, move |conn| meeting_sql::end_meeting(conn, meeting, ended_at))
                    .await;
            }
            Command::SetMeetingConsent { meeting, ack, reply } => {
                self.run_sql(reply, move |conn| {
                    meeting_sql::set_meeting_consent(conn, meeting, ack)
                })
                .await;
            }
            Command::CloseOpenMeetings { reply } => {
                self.run_sql(reply, meeting_sql::close_open_meetings).await;
            }
            Command::RecordConsentAck { kind, jurisdiction, text_version, acked_at, reply } => {
                self.run_sql(reply, move |conn| {
                    meeting_sql::record_consent_ack(
                        conn,
                        kind,
                        &jurisdiction,
                        text_version,
                        acked_at,
                    )
                })
                .await;
            }
            Command::ConsentAck { kind, jurisdiction, min_version, since, reply } => {
                self.run_sql(reply, move |conn| {
                    meeting_sql::consent_ack(conn, kind, &jurisdiction, min_version, since)
                        .map_err(StatementError::Db)
                })
                .await;
            }
            Command::ForgetMeeting { meeting, at, delete_cited_chats, reply } => {
                // The index is merged so no old segment keeps the words, then
                // checkpointed like a range forget, so the WAL keeps no copy
                // of what was deleted (`secure_delete` zeroes the pages).
                // Its files are unlinked now, not at the next lifecycle pass:
                // an hour shared with other meetings keeps its key.
                let cleanup = Arc::clone(&self.cleanup);
                self.run_sql(reply, move |conn| {
                    let mut forgotten = meeting_sql::forget_meeting(conn, meeting, at)?;
                    forgotten.chats = crate::chat_sql::sweep_citations(conn, delete_cited_chats)?;
                    meeting_sql::purge_transcript_index(conn)?;
                    lifecycle::unlink_queued(conn, cleanup.as_ref())?;
                    lifecycle::checkpoint(conn)?;
                    Ok(forgotten)
                })
                .await;
            }
            Command::ChatCreateSession { created_at, model_id, provider, reply } => {
                self.run_sql(reply, move |conn| {
                    crate::chat_sql::create_session(conn, created_at, &model_id, &provider)
                })
                .await;
            }
            Command::ChatAppend { exchange, reply } => {
                self.run_sql(reply, move |conn| crate::chat_sql::append_exchange(conn, &exchange))
                    .await;
            }
            Command::ChatDeleteSession { id, reply } => {
                // `secure_delete` zeroes the pages; the checkpoint empties the WAL.
                self.run_sql(reply, move |conn| {
                    let deleted = crate::chat_sql::delete_session(conn, id)?;
                    lifecycle::checkpoint(conn)?;
                    Ok(deleted)
                })
                .await;
            }
            Command::ChatDeleteAll { reply } => {
                self.run_sql(reply, |conn| {
                    let deleted = crate::chat_sql::delete_all(conn)?;
                    lifecycle::checkpoint(conn)?;
                    Ok(deleted)
                })
                .await;
            }
            Command::UpsertApp { bundle_id, display_name, reply } => {
                self.run_sql(reply, move |conn| {
                    write_sql::upsert_app(conn, &bundle_id, &display_name)
                })
                .await;
            }
            Command::RecordModel { row, reply } => {
                self.run_sql(reply, move |conn| write_sql::upsert_model_installed(conn, &row))
                    .await;
            }
            Command::RecordPlatform { row, reply } => {
                self.run_sql(reply, move |conn| write_sql::record_platform_info(conn, &row)).await;
            }
            Command::DeleteModel { model_id, reply } => {
                self.run_sql(reply, move |conn| write_sql::delete_model_installed(conn, &model_id))
                    .await;
            }
            Command::InsertSegment { started_at, ended_at, key_id, reply } => {
                self.with_media(reply, move |conn, media| {
                    write_sql::insert_sealed_segment(
                        conn,
                        media,
                        started_at,
                        ended_at,
                        key_id.as_deref(),
                    )
                })
                .await;
            }
            Command::StartSession { started_at, reply } => {
                self.run_sql(reply, move |conn| write_sql::start_session(conn, started_at)).await;
            }
            Command::EndSession { id, stopped_at, stop_reason, reply } => {
                self.run_sql(reply, move |conn| {
                    write_sql::end_session(conn, id, stopped_at, stop_reason.as_deref())
                })
                .await;
            }
            Command::InsertAudit { audit, reply } => {
                self.run_sql(reply, move |conn| write_sql::insert_audit(conn, &audit)).await;
            }
            Command::ForgetRange { from_ts, to_ts, requested_at, delete_cited_chats, reply } => {
                if from_ts > to_ts {
                    let _ = reply.send(Err(DbError::Invalid));
                } else {
                    let job = Job::Forget(lifecycle::ForgetJob::start(
                        from_ts,
                        to_ts,
                        requested_at,
                        delete_cited_chats,
                    ));
                    self.enqueue(Active { job, waiter: Waiter::Forget(reply) });
                }
            }
            Command::ShredSegment { id, shredded_at, reply } => {
                let job = Job::Shred(lifecycle::ShredJob::start(id, shredded_at));
                self.enqueue(Active { job, waiter: Waiter::Shred(reply) });
            }
            Command::TokenCreate { name, scope, hmac, created_at, reply } => {
                self.run_sql(reply, move |conn| {
                    write_sql::insert_token(conn, &name, &scope, &hmac, created_at)
                })
                .await;
            }
            Command::TokenRevoke { id, revoked_at, reply } => {
                self.run_sql(reply, move |conn| write_sql::revoke_token(conn, id, revoked_at))
                    .await;
            }
            Command::TokenTouch { id, last_used_at, reply } => {
                self.run_sql(reply, move |conn| write_sql::touch_token(conn, id, last_used_at))
                    .await;
            }
            Command::TokenSetHmac { id, hmac, reply } => {
                let hmac = zeroize::Zeroizing::new(hmac);
                self.run_sql(reply, move |conn| write_sql::update_token_hmac(conn, id, &hmac))
                    .await;
            }
            Command::VerifyAudit { reply } => {
                self.with_audit(reply, |conn, key| {
                    let rows = crate::audit::list_audit(conn)?;
                    Ok(crate::audit::verify_audit_chain(&rows, key).err().map(|gap| gap.row_id))
                })
                .await;
            }
            Command::AppendEgress { row, reply } => {
                self.with_audit(reply, move |conn, key| {
                    crate::egress_sql::append_chained(conn, key, &row)
                })
                .await;
            }
            Command::GrantCreate { grant, reply } => {
                self.run_sql(reply, move |conn| crate::cloud_sql::create_grant(conn, &grant)).await;
            }
            Command::GrantRevoke { id, at, reply } => {
                self.run_sql(reply, move |conn| crate::cloud_sql::revoke_grant(conn, id, at)).await;
            }
            Command::GrantTake { take, reply } => {
                self.run_sql(reply, move |conn| crate::cloud_sql::take_grant(conn, &take)).await;
            }
            Command::LensRunRecord { run, reply } => {
                self.run_sql(reply, move |conn| crate::lens_sql::record_lens_run(conn, &run)).await;
            }
            Command::LensStoragePut { write, reply } => {
                self.run_sql(reply, move |conn| crate::lens_host_sql::storage_put(conn, &write))
                    .await;
            }
            Command::LensStorageDelete { lens_id, key, reply } => {
                self.run_sql(reply, move |conn| {
                    crate::lens_host_sql::storage_delete(conn, lens_id, &key)
                })
                .await;
            }
            Command::LensReceived { lens_id, sources, at, reply } => {
                self.run_sql(reply, move |conn| {
                    crate::lens_host_sql::record_received(conn, lens_id, &sources, at)
                })
                .await;
            }
            Command::LensSuggestion { write, reply } => {
                self.run_sql(reply, move |conn| {
                    crate::lens_host_sql::insert_lens_suggestion(conn, &write)
                })
                .await;
            }
            Command::LensRegister { lens, reply } => {
                self.run_sql(reply, move |conn| crate::lens_sql::register_lens(conn, &lens)).await;
            }
            Command::LensInstallBegin { lens, reply } => {
                self.run_sql(reply, move |conn| {
                    crate::lens_sql::insert_installing_lens(conn, &lens)
                })
                .await;
            }
            Command::LensActivate { activation, reply } => {
                self.with_audit(reply, move |conn, key| {
                    crate::lens_sql::activate_lens(conn, key, &activation)
                })
                .await;
            }
            Command::LensUpdate { update, reply } => {
                self.with_audit(reply, move |conn, key| {
                    crate::lens_sql::update_lens(conn, key, &update)
                })
                .await;
            }
            Command::LensSetState { change, reply } => {
                self.with_audit(reply, move |conn, key| {
                    crate::lens_sql::set_lens_state(conn, key, &change)
                })
                .await;
            }
            Command::LensUninstall { lens_id, keep_suggestions, at, reply } => {
                self.with_audit(reply, move |conn, key| {
                    crate::lens_sql::uninstall_lens(conn, key, lens_id, keep_suggestions, at)
                })
                .await;
            }
            Command::PublisherTrust { publisher, reply } => {
                self.with_audit(reply, move |conn, key| {
                    crate::lens_sql::trust_publisher(conn, key, &publisher)
                })
                .await;
            }
            Command::PublisherUntrust { key_id, at, reply } => {
                self.with_audit(reply, move |conn, key| {
                    crate::lens_sql::untrust_publisher(conn, key, &key_id, at)
                })
                .await;
            }
            Command::RevocationApply { revocation, reply } => {
                self.with_audit(reply, move |conn, key| {
                    crate::lens_sql::apply_revocation(conn, key, &revocation)
                })
                .await;
            }
            Command::SpendReserve { month, micro_usd, limit, reply } => {
                self.run_sql(reply, move |conn| {
                    crate::cloud_sql::reserve_spend(conn, month, micro_usd, limit)
                })
                .await;
            }
            Command::ProviderInsert { provider, reply } => {
                self.run_sql(reply, move |conn| crate::cloud_sql::insert_provider(conn, &provider))
                    .await;
            }
            Command::ProviderModel { id, model, reply } => {
                self.run_sql(reply, move |conn| {
                    crate::cloud_sql::set_provider_model(conn, id, model.as_deref())
                })
                .await;
            }
            Command::ProviderEnabled { id, enabled, reply } => {
                self.run_sql(reply, move |conn| {
                    crate::cloud_sql::set_provider_enabled(conn, id, enabled)
                })
                .await;
            }
            Command::ProviderAudioWarning { id, at, reply } => {
                self.run_sql(reply, move |conn| crate::cloud_sql::ack_audio_warning(conn, id, at))
                    .await;
            }
            Command::MeetingCloudStt { meeting, provider_id, reply } => {
                self.run_sql(reply, move |conn| {
                    meeting_sql::set_meeting_cloud_stt(conn, meeting, provider_id)
                })
                .await;
            }
            Command::ProviderDelete { id, reply } => {
                self.run_sql(reply, move |conn| crate::cloud_sql::delete_provider(conn, id)).await;
            }
            Command::VerifyEgress { reply } => {
                self.with_audit(reply, |conn, key| {
                    let rows = crate::egress_sql::list_all(conn)?;
                    Ok(crate::egress_sql::verify_egress_chain(&rows, key)
                        .err()
                        .map(|gap| gap.row_id))
                })
                .await;
            }
            Command::AppendAudit { ts, actor, action, target, result, reply } => {
                self.with_audit(reply, move |conn, key| {
                    crate::audit::append_chained(
                        conn,
                        key,
                        ts,
                        actor,
                        &action,
                        target.as_deref(),
                        &result,
                    )
                })
                .await;
            }
            Command::RebuildSearch { reply } => {
                self.run_sql(reply, write_sql::rebuild_fts).await;
            }
            Command::IndexChunks { batch, reply } => {
                self.index_wrote();
                self.run_sql(reply, move |conn| crate::index_sql::write_chunks(conn, &batch)).await;
            }
            Command::IndexVectors { model, vectors, at, cap, reply } => {
                self.index_wrote();
                self.run_sql(reply, move |conn| {
                    crate::index_sql::store_vectors(conn, &model, &vectors, at, cap)
                })
                .await;
            }
            Command::IndexRefuse { chunk, reply } => {
                self.run_sql(reply, move |conn| crate::index_sql::refuse_chunk(conn, chunk)).await;
            }
            Command::IndexActivate { model, reply } => {
                // The old vectors are gone from the pages (`secure_delete`);
                // the checkpoint takes them out of the WAL too.
                self.run_sql(reply, move |conn| {
                    let removed = crate::index_sql::activate(conn, &model)?;
                    lifecycle::checkpoint(conn)?;
                    Ok(removed)
                })
                .await;
            }
            Command::IndexReset { reply } => {
                self.run_sql(reply, |conn| {
                    let removed = crate::index_sql::reset_index(conn)?;
                    lifecycle::checkpoint(conn)?;
                    Ok(removed)
                })
                .await;
            }
            Command::OpenSegment { ts, reply } => {
                self.with_media(reply, move |conn, media| {
                    lifecycle::open_segment_media(conn, media, ts)
                })
                .await;
            }
            Command::SegmentFor { ts, reply } => {
                self.with_media(reply, move |conn, media| lifecycle::segment_for(conn, media, ts))
                    .await;
            }
            Command::Retain { now, policy, reply } => {
                let job = Job::Retain(lifecycle::RetainJob::start_with(now, policy));
                self.enqueue(Active { job, waiter: Waiter::Retain(reply) });
            }
            Command::FlushCheckpoint { reply } => {
                self.run_sql(reply, lifecycle::checkpoint).await;
            }
        }
    }

    async fn run_sql<T, F>(&mut self, reply: Reply<T>, work: F)
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> Result<T, StatementError> + Send + 'static,
    {
        if self.faults.borrow().is_some() {
            let _ = reply.send(Err(DbError::Faulted));
            return;
        }
        let Some(db) = self.db.take() else {
            let _ = reply.send(Err(DbError::Faulted));
            return;
        };
        let inject = Arc::clone(&self.inject);
        let joined = tokio::task::spawn_blocking(move || {
            let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(kind) = take_inject(&inject) {
                    return Err(StatementError::Fatal(kind));
                }
                work(db.connection())
            }));
            (db, caught)
        })
        .await;
        match joined {
            Ok((db, Ok(Ok(value)))) => {
                self.db = Some(db);
                let _ = reply.send(Ok(value));
            }
            Ok((db, Ok(Err(StatementError::Fatal(kind))))) => {
                self.db = Some(db);
                self.enter_fault(kind);
                let _ = reply.send(Err(DbError::Faulted));
            }
            Ok((db, Ok(Err(StatementError::Db(err))))) => {
                self.db = Some(db);
                let _ = reply.send(Err(err));
            }
            Ok((db, Err(_panic))) => {
                self.db = Some(db);
                self.enter_fault(FaultKind::Io);
                let _ = reply.send(Err(DbError::Faulted));
            }
            Err(_join) => {
                self.enter_fault(FaultKind::Io);
                let _ = reply.send(Err(DbError::Faulted));
            }
        }
    }

    fn wants_lifecycle(&self) -> bool {
        self.resume || self.active.is_some()
    }

    fn indexing(&self) -> bool {
        self.index_busy_until.is_some_and(|until| tokio::time::Instant::now() < until)
    }

    fn index_wrote(&mut self) {
        self.index_busy_until = Some(tokio::time::Instant::now() + INDEX_ACTIVE_FOR);
    }

    fn enqueue(&mut self, job: Active) {
        if self.active.is_none() {
            self.active = Some(job);
        } else {
            self.queued.push_back(job);
        }
    }

    fn promote(&mut self) {
        if self.active.is_none() {
            self.active = self.queued.pop_front();
        }
    }

    async fn lifecycle(&mut self) {
        if self.resume {
            self.resume = false;
            self.scan_resume().await;
            return;
        }
        self.step_active().await;
    }

    async fn scan_resume(&mut self) {
        let Some(db) = self.db.take() else {
            return;
        };
        let inject = Arc::clone(&self.inject);
        let joined = tokio::task::spawn_blocking(move || {
            let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(kind) = take_inject(&inject) {
                    return Err(StatementError::Fatal(kind));
                }
                lifecycle::resume_job(db.connection())
            }));
            (db, caught)
        })
        .await;
        match joined {
            Ok((db, Ok(Ok(maybe)))) => {
                self.db = Some(db);
                if let Some(job) = maybe {
                    self.enqueue(Active { job, waiter: Waiter::None });
                }
            }
            Ok((db, Ok(Err(StatementError::Fatal(kind))))) => {
                self.db = Some(db);
                self.enter_fault(kind);
            }
            Ok((db, Ok(Err(_err)))) => {
                self.db = Some(db);
            }
            Ok((db, Err(_panic))) => {
                self.db = Some(db);
                self.enter_fault(FaultKind::Io);
            }
            Err(_join) => self.enter_fault(FaultKind::Io),
        }
    }

    async fn step_active(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        if self.faults.borrow().is_some() {
            fail_waiter(active.waiter, DbError::Faulted);
            return;
        }
        let Some(db) = self.db.take() else {
            fail_waiter(active.waiter, DbError::Faulted);
            return;
        };
        let Some(audit) = self.audit.take() else {
            self.db = Some(db);
            fail_waiter(active.waiter, DbError::Faulted);
            return;
        };
        let cleanup = Arc::clone(&self.cleanup);
        let db_path = self.db_path.clone();
        let stop_after_key = self.stop_after_key.load(Ordering::SeqCst);
        let inject = Arc::clone(&self.inject);
        let joined = tokio::task::spawn_blocking(move || {
            let Active { mut job, waiter } = active;
            let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(kind) = take_inject(&inject) {
                    return Err(StatementError::Fatal(kind));
                }
                let ctx = StepCtx {
                    audit: &audit,
                    cleanup: cleanup.as_ref(),
                    db_path: &db_path,
                    stop_after_key,
                };
                lifecycle::step(db.connection(), &mut job, &ctx)
            }));
            (db, audit, job, waiter, caught)
        })
        .await;
        match joined {
            Ok((db, audit, job, waiter, Ok(Ok(progress)))) => {
                self.db = Some(db);
                self.audit = Some(audit);
                self.apply_progress(job, waiter, progress);
            }
            Ok((db, audit, _job, waiter, Ok(Err(StatementError::Fatal(kind))))) => {
                self.db = Some(db);
                self.audit = Some(audit);
                self.enter_fault(kind);
                fail_waiter(waiter, DbError::Faulted);
            }
            Ok((db, audit, _job, waiter, Ok(Err(StatementError::Db(err))))) => {
                self.db = Some(db);
                self.audit = Some(audit);
                fail_waiter(waiter, err);
                self.promote();
            }
            Ok((db, audit, _job, waiter, Err(_panic))) => {
                self.db = Some(db);
                self.audit = Some(audit);
                self.enter_fault(FaultKind::Io);
                fail_waiter(waiter, DbError::Faulted);
            }
            Err(_join) => self.enter_fault(FaultKind::Io),
        }
    }

    fn apply_progress(&mut self, job: Job, waiter: Waiter, progress: Progress) {
        match progress {
            Progress::More => {
                self.active = Some(Active { job, waiter });
            }
            Progress::StoppedAfterKey => {
                self.stop_after_key.store(false, Ordering::SeqCst);
                fail_waiter(waiter, DbError::Interrupted);
                self.promote();
            }
            Progress::Finished(outcome) => {
                reply_outcome(waiter, outcome);
                self.promote();
            }
        }
    }

    async fn with_audit<T, F>(&mut self, reply: Reply<T>, work: F)
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection, &DerivedKey) -> Result<T, StatementError> + Send + 'static,
    {
        if self.faults.borrow().is_some() {
            let _ = reply.send(Err(DbError::Faulted));
            return;
        }
        let Some(db) = self.db.take() else {
            let _ = reply.send(Err(DbError::Faulted));
            return;
        };
        let Some(audit) = self.audit.take() else {
            self.db = Some(db);
            let _ = reply.send(Err(DbError::Faulted));
            return;
        };
        let inject = Arc::clone(&self.inject);
        let joined = tokio::task::spawn_blocking(move || {
            let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(kind) = take_inject(&inject) {
                    return Err(StatementError::Fatal(kind));
                }
                work(db.connection(), &audit)
            }));
            (db, audit, caught)
        })
        .await;
        match joined {
            Ok((db, audit, Ok(Ok(value)))) => {
                self.db = Some(db);
                self.audit = Some(audit);
                let _ = reply.send(Ok(value));
            }
            Ok((db, audit, Ok(Err(StatementError::Fatal(kind))))) => {
                self.db = Some(db);
                self.audit = Some(audit);
                self.enter_fault(kind);
                let _ = reply.send(Err(DbError::Faulted));
            }
            Ok((db, audit, Ok(Err(StatementError::Db(err))))) => {
                self.db = Some(db);
                self.audit = Some(audit);
                let _ = reply.send(Err(err));
            }
            Ok((db, audit, Err(_panic))) => {
                self.db = Some(db);
                self.audit = Some(audit);
                self.enter_fault(FaultKind::Io);
                let _ = reply.send(Err(DbError::Faulted));
            }
            Err(_join) => {
                self.enter_fault(FaultKind::Io);
                let _ = reply.send(Err(DbError::Faulted));
            }
        }
    }

    async fn with_media<T, F>(&mut self, reply: Reply<T>, work: F)
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection, &DerivedKey) -> Result<T, StatementError> + Send + 'static,
    {
        self.with_root(Root::Media, reply, work).await;
    }

    fn root_slot(&mut self, root: Root) -> &mut Option<DerivedKey> {
        match root {
            Root::Media => &mut self.media,
            Root::Audio => &mut self.audio,
        }
    }

    async fn with_root<T, F>(&mut self, root: Root, reply: Reply<T>, work: F)
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection, &DerivedKey) -> Result<T, StatementError> + Send + 'static,
    {
        if self.faults.borrow().is_some() {
            let _ = reply.send(Err(DbError::Faulted));
            return;
        }
        let Some(db) = self.db.take() else {
            let _ = reply.send(Err(DbError::Faulted));
            return;
        };
        let Some(media) = self.root_slot(root).take() else {
            self.db = Some(db);
            let _ = reply.send(Err(DbError::Faulted));
            return;
        };
        let inject = Arc::clone(&self.inject);
        let joined = tokio::task::spawn_blocking(move || {
            let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(kind) = take_inject(&inject) {
                    return Err(StatementError::Fatal(kind));
                }
                work(db.connection(), &media)
            }));
            (db, media, caught)
        })
        .await;
        match joined {
            Ok((db, media, Ok(Ok(value)))) => {
                self.db = Some(db);
                *self.root_slot(root) = Some(media);
                let _ = reply.send(Ok(value));
            }
            Ok((db, media, Ok(Err(StatementError::Fatal(kind))))) => {
                self.db = Some(db);
                *self.root_slot(root) = Some(media);
                self.enter_fault(kind);
                let _ = reply.send(Err(DbError::Faulted));
            }
            Ok((db, media, Ok(Err(StatementError::Db(err))))) => {
                self.db = Some(db);
                *self.root_slot(root) = Some(media);
                let _ = reply.send(Err(err));
            }
            Ok((db, media, Err(_panic))) => {
                self.db = Some(db);
                *self.root_slot(root) = Some(media);
                self.enter_fault(FaultKind::Io);
                let _ = reply.send(Err(DbError::Faulted));
            }
            Err(_join) => {
                self.enter_fault(FaultKind::Io);
                let _ = reply.send(Err(DbError::Faulted));
            }
        }
    }

    fn enter_fault(&self, kind: FaultKind) {
        if self.faults.borrow().is_some() {
            return;
        }
        self.metrics.record_db_write_error();
        let _ = self.faults.send(Some(kind));
    }
}

/// Which root key a writer job needs.
#[derive(Clone, Copy)]
enum Root {
    /// Wraps screen segment keys.
    Media,
    /// Wraps audio segment keys.
    Audio,
}

/// Keys the writer keeps for segment wrapping and the audit chain.
///
/// [`Debug`] prints the type name. It does not print key bytes.
pub struct WriterSecrets {
    /// Wraps each segment's media key.
    pub media_root: DerivedKey,
    /// Wraps each audio segment's key (`KeyClass::AudioRoot`). Kept apart
    /// from `media_root`, so audio keys and screen keys never open each other.
    pub audio_root: DerivedKey,
    /// HMAC key for retention and forget audit rows.
    pub audit_key: DerivedKey,
}

impl std::fmt::Debug for WriterSecrets {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WriterSecrets")
    }
}

struct Active {
    job: Job,
    waiter: Waiter,
}

enum Waiter {
    Forget(Reply<ForgetOutcome>),
    Shred(Reply<ShredOutcome>),
    Retain(Reply<RetentionReport>),
    None,
}

fn reply_outcome(waiter: Waiter, outcome: Outcome) {
    match (waiter, outcome) {
        (Waiter::Forget(reply), Outcome::Forget(value)) => {
            let _ = reply.send(Ok(value));
        }
        (Waiter::Shred(reply), Outcome::Shred(value)) => {
            let _ = reply.send(Ok(value));
        }
        (Waiter::Retain(reply), Outcome::Retain(value)) => {
            let _ = reply.send(Ok(value));
        }
        (Waiter::None, _) => {}
        (waiter, _) => fail_waiter(waiter, DbError::Operation),
    }
}

fn fail_waiter(waiter: Waiter, err: DbError) {
    match waiter {
        Waiter::Forget(reply) => {
            let _ = reply.send(Err(err));
        }
        Waiter::Shred(reply) => {
            let _ = reply.send(Err(err));
        }
        Waiter::Retain(reply) => {
            let _ = reply.send(Err(err));
        }
        Waiter::None => {}
    }
}

fn take_inject(flag: &AtomicU8) -> Option<FaultKind> {
    match flag.swap(0, Ordering::SeqCst) {
        1 => Some(FaultKind::Io),
        2 => Some(FaultKind::Corrupt),
        3 => Some(FaultKind::Full),
        4 => Some(FaultKind::NotADatabase),
        _ => None,
    }
}

fn reply_faulted(frames: Vec<PendingFrame>) {
    for pending in frames {
        let _ = pending.reply.send(Err(DbError::Faulted));
    }
}

#[allow(clippy::match_same_arms)]
fn reject(command: Command) {
    match command {
        Command::InsertFrame { reply, .. } => fail(reply),
        Command::InsertAudioChunk { reply, .. } => fail(reply),
        Command::UpsertAudioDevice { reply, .. } => fail(reply),
        Command::FinishImageRedaction { reply, .. } => fail(reply),
        Command::OpenAudioSegment { reply, .. } => fail(reply),
        Command::OpenAudioChunk { reply, .. } => fail(reply),
        Command::InsertTranscript { reply, .. } => fail(reply),
        Command::MarkAudioPending { reply, .. } => fail(reply),
        Command::ClaimPendingAudio { reply } => fail(reply),
        Command::RenameSpeaker { reply, .. } => fail(reply),
        Command::MergeSpeakers { reply, .. } => fail(reply),
        Command::ReassignTurn { reply, .. } => fail(reply),
        Command::DeleteSpeaker { reply, .. } => fail(reply),
        Command::EndSpeakerScope { reply, .. } => fail(reply),
        Command::ForgetSpeakerEmbeddings { reply, .. } => fail(reply),
        Command::RememberedSpeakers { reply } => fail(reply),
        Command::RequeueAudio { reply } => fail(reply),
        Command::StartMeeting { reply, .. } => fail(reply),
        Command::EndMeeting { reply, .. } => fail(reply),
        Command::SetMeetingConsent { reply, .. } => fail(reply),
        Command::CloseOpenMeetings { reply } => fail(reply),
        Command::RecordConsentAck { reply, .. } => fail(reply),
        Command::ConsentAck { reply, .. } => fail(reply),
        Command::ForgetMeeting { reply, .. } => fail(reply),
        Command::ChatCreateSession { reply, .. } => fail(reply),
        Command::ChatAppend { reply, .. } => fail(reply),
        Command::ChatDeleteSession { reply, .. } => fail(reply),
        Command::ChatDeleteAll { reply } => fail(reply),
        Command::UpsertApp { reply, .. } => fail(reply),
        Command::RecordModel { reply, .. } => fail(reply),
        Command::RecordPlatform { reply, .. } => fail(reply),
        Command::DeleteModel { reply, .. } => fail(reply),
        Command::InsertSegment { reply, .. } => fail(reply),
        Command::StartSession { reply, .. } => fail(reply),
        Command::EndSession { reply, .. } => fail(reply),
        Command::InsertAudit { reply, .. } => fail(reply),
        Command::ForgetRange { reply, .. } => fail(reply),
        Command::ShredSegment { reply, .. } => fail(reply),
        Command::TokenCreate { reply, .. } => fail(reply),
        Command::TokenRevoke { reply, .. } => fail(reply),
        Command::TokenTouch { reply, .. } => fail(reply),
        Command::TokenSetHmac { reply, .. } => fail(reply),
        Command::AppendAudit { reply, .. } => fail(reply),
        Command::AppendEgress { reply, .. } => fail(reply),
        Command::VerifyEgress { reply } => fail(reply),
        Command::GrantCreate { reply, .. } => fail(reply),
        Command::GrantRevoke { reply, .. } => fail(reply),
        Command::GrantTake { reply, .. } => fail(reply),
        Command::LensRunRecord { reply, .. } => fail(reply),
        Command::LensStoragePut { reply, .. } => fail(reply),
        Command::LensStorageDelete { reply, .. } => fail(reply),
        Command::LensReceived { reply, .. } => fail(reply),
        Command::LensSuggestion { reply, .. } => fail(reply),
        Command::LensRegister { reply, .. } => fail(reply),
        Command::LensInstallBegin { reply, .. } => fail(reply),
        Command::LensActivate { reply, .. } => fail(reply),
        Command::LensUpdate { reply, .. } => fail(reply),
        Command::LensSetState { reply, .. } => fail(reply),
        Command::LensUninstall { reply, .. } => fail(reply),
        Command::PublisherTrust { reply, .. } => fail(reply),
        Command::PublisherUntrust { reply, .. } => fail(reply),
        Command::RevocationApply { reply, .. } => fail(reply),
        Command::SpendReserve { reply, .. } => fail(reply),
        Command::ProviderInsert { reply, .. } => fail(reply),
        Command::ProviderModel { reply, .. }
        | Command::ProviderEnabled { reply, .. }
        | Command::ProviderAudioWarning { reply, .. }
        | Command::ProviderDelete { reply, .. } => fail(reply),
        Command::MeetingCloudStt { reply, .. } => fail(reply),
        Command::VerifyAudit { reply } => fail(reply),
        Command::RebuildSearch { reply } => fail(reply),
        Command::IndexChunks { reply, .. } => fail(reply),
        Command::IndexVectors { reply, .. } => fail(reply),
        Command::IndexRefuse { reply, .. } => fail(reply),
        Command::IndexActivate { reply, .. } => fail(reply),
        Command::IndexReset { reply } => fail(reply),
        Command::SegmentFor { reply, .. } => fail(reply),
        Command::OpenSegment { reply, .. } => fail(reply),
        Command::Retain { reply, .. } => fail(reply),
        Command::FlushCheckpoint { reply } => fail(reply),
    }
}

fn fail<T>(reply: Reply<T>) {
    let _ = reply.send(Err(DbError::Faulted));
}
