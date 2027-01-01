//! `SQLCipher` storage for captured frames.
//!
//! # Purpose
//!
//! Open the capture database, migrate it, and read or write rows through bound
//! parameters. [`CaptureDb`] runs one writer task and a read-only pool. Search
//! goes through that pool. Retention and forget run on the writer, in batches,
//! and a [`MediaCleanup`] unlinks encrypted files after the rows are gone.
//!
//! # Invariants
//!
//! - The database is `SQLCipher`. The key is the raw 32-byte [`KeyClass::Db`](aftersight_crypto::KeyClass::Db)
//!   key, passed as `PRAGMA key = "x'<hex>'"` with no passphrase KDF.
//! - Open order is the busy timeout, then `PRAGMA key`, then `cipher_memory_security`,
//!   then `SELECT count(*) FROM sqlite_master`. A failure is
//!   [`DbError::WrongKeyOrCorrupt`] and the existing file is not replaced.
//! - `synchronous` is NORMAL after open. Migrations and `schema_meta` writes run
//!   at FULL, then the connection returns to NORMAL.
//! - Migrations are embedded, forward-only, and checksummed. An edited past
//!   migration refuses to open.
//! - One task owns the read-write connection. Readers set `query_only`. A lock
//!   file in the data directory keeps a second writer out.
//! - Startup calls [`CaptureDb::reconcile_media`] so a media file with no frame row is removed.
//! - Frame inserts commit in batches. A disk, corruption, or full-disk error
//!   stops the writer. It does not reopen. The same transaction updates
//!   `frame_text_fts`. A segment's wrapped media key is cleared in its own
//!   transaction before its rows are deleted. Search quotes every term before `MATCH`.
//! - Statements take their values as bound parameters.
//!
//! # Must never
//!
//! - Open the database in plaintext, or with a key embedded in the binary.
//! - Create a new database over a file that failed to open.
//! - Build a statement with `format!`.
//! - Put captured text, token hashes, or the key into an error string or [`Debug`].
//! - Block the capture callback on the writer queue. Capture uses [`DbWriter::try_insert_frame`].

// `unsafe` only in `vec_ext`, the one audited FFI call that registers
// sqlite-vec on a connection.
#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(test), deny(clippy::disallowed_macros))]
#![cfg_attr(test, allow(clippy::disallowed_macros))]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

mod api_read;
mod audio_read;
mod audio_sql;
mod audit;
mod chat_sql;
mod cloud_sql;
mod egress_sql;
mod error;
mod guard;
mod hybrid;
mod hybrid_sql;
mod index_sql;
mod lens_host_sql;
mod lens_sql;
mod lifecycle;
mod media;
mod meeting_sql;
mod migrate;
mod open;
mod reader;
mod rows;
mod search;
mod speaker_sql;
mod store;
mod vec_ext;
mod write_sql;
mod writer;

pub use api_read::{AppActivity, AppCount, FrameDetail, ListedToken, RecentTitle};
pub use audio_read::{
    AudioChunkInfo, MeetingCursor, MeetingDetail, MeetingPage, MeetingSummary, MeetingTurn,
    SpeakerLabel, TranscriptCursor, TranscriptHit, TranscriptPage, TranscriptQuery, TurnCursor,
    AUDIO_PAGE_MAX,
};
pub use audio_sql::audio_key_id;
pub use audit::{verify_audit_chain, AuditChainBreak};
pub use chat_sql::{
    valid_provider, ChatCitation, ChatExchangeIds, ChatExchangeWrite, ChatForgotten,
    ChatMessageRow, ChatRole, ChatSessionRow, CHAT_ANSWER_MAX_BYTES, CHAT_MAX_CITATIONS,
    CHAT_QUESTION_MAX_BYTES, CHAT_SESSIONS_PAGE_MAX, CHAT_SESSION_MESSAGES_MAX,
    CHAT_TITLE_MAX_CHARS,
};
pub use cloud_sql::{
    valid_model, CloudProviderRow, CloudProviderWrite, GrantRow, GrantTake, GrantWrite,
    GRANT_MAX_MS,
};
pub use egress_sql::{
    verify_egress_chain, EgressChainBreak, EgressLedgerRow, EgressLedgerWrite, EGRESS_GENESIS,
};
pub use error::{DbError, FaultKind, WriteError};
pub use hybrid::{
    Degraded, HitSource, HybridCursor, HybridHit, HybridPage, HybridQuery, HybridSnapshot,
    MatchedBy, QueryVector, SearchMode, SearchSources, HYBRID_PAGE_MAX, RRF_K,
};
pub use index_sql::{
    ChunkBatch, ChunkWriteOutcome, FrameForIndex, IndexProgress, IndexSource, IndexState, NewChunk,
    PendingChunk, TranscribeBacklog, TranscriptForIndex, VectorHit, VectorWriteOutcome,
    DEFAULT_VECTOR_CAP, MAX_CHUNK_MEMBERS, MAX_CHUNK_TEXT, MAX_VECTORS_PER_WRITE, VECTOR_DIM,
};
pub use lens_host_sql::{
    LensEntityQuery, LensEntityRow, LensEpisodeRow, LensExclusions, LensFrameMeta,
    LensSegmentMeeting, LensStorageMeta, LensStorageWrite, LensSuggestionRow, LensSuggestionWrite,
    LensSweep, LENS_LOOKUP_MAX, LENS_RECEIVED_MAX, LENS_STORAGE_BLOB_MAX, LENS_STORAGE_KEY_MAX,
    LENS_SUGGESTION_TEXT_MAX,
};
pub use lens_sql::{
    LensActivation, LensInstallWrite, LensRegistration, LensRow, LensRunOutcome, LensRunRow,
    LensRunTally, LensRunWrite, LensStateWrite, LensUninstallTally, LensUpdateWrite,
    PublisherRemoval, RevocationOutcome, RevocationWrite, TrustedPublisherRow,
    TrustedPublisherWrite, LENS_CAP_CALLS_MAX, LENS_QUARANTINE_AFTER, LENS_RUN_LABEL_MAX,
    PUBLISHER_NAME_MAX,
};
pub use lifecycle::SEGMENT_MS;
pub use media::{sweep_orphan_files, DirectoryMediaCleanup, MediaCleanup, NopMediaCleanup};
pub use meeting_sql::MEETING_TITLE_MAX_CHARS;
pub use reader::{DbReader, DEFAULT_READER_COUNT};
pub use rows::{
    ApiTokenRow, AppRow, AudioChunkWrite, AuditLogRow, AuditWrite, CaptureSessionRow,
    ChunkTranscriptWrite, ForgetOutcome, ForgetRequestRow, FrameRow, FrameTextRow, FrameWrite,
    ImageBacklogFrame, ImageRedactionFinish, ModelInstalledRow, NewAudit, NewFrame, OcrBoxRow,
    OcrBoxWrite, OpenedAudioChunk, OpenedSegmentKey, PlatformInfoRow, RetainPolicy,
    RetentionReport, SchemaMeta, SegmentRow, ShredOutcome, TextSource, TranscriptWrite,
};
pub use rows::{
    ChunkSpeakerWrite, RememberedSpeaker, SpeakerRef, SpeakerRow, SpeakerSource,
    SPEAKER_EMBEDDING_DIM,
};
pub use rows::{
    ConsentAck, ConsentKind, MeetingForgotten, MeetingReason, MeetingRow, MeetingStart,
};
pub use search::{SearchCursor, SearchHit, SearchPage, SearchQuery, SEARCH_TIMEOUT};
pub use speaker_sql::SPEAKER_LABEL_MAX_CHARS;
pub use store::{Db, OperatingPragmas};
pub use writer::{CaptureDb, DbWriter, WriterSecrets, WRITE_CHANNEL_CAPACITY};

#[cfg(test)]
mod audio_read_tests;
#[cfg(test)]
mod audio_tests;
#[cfg(test)]
mod chat_tests;
#[cfg(test)]
mod cloud_stt_schema_tests;
#[cfg(test)]
mod cloud_tests;
#[cfg(test)]
mod egress_tests;
#[cfg(test)]
mod hybrid_tests;
#[cfg(test)]
mod index_tests;
#[cfg(test)]
mod lens_host_tests;
#[cfg(test)]
mod lens_tests;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod linux_capture_schema_tests;
#[cfg(test)]
mod phase1_lifecycle;
#[cfg(test)]
mod phase2_schema_tests;
#[cfg(test)]
mod search_load;
#[cfg(test)]
mod search_tests;
#[cfg(test)]
mod sql_lint;
#[cfg(test)]
mod testing16;
#[cfg(test)]
mod testing17;
#[cfg(test)]
mod testing29;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod writer_tests;
