//! Retention, forget, and crypto-shred. Each call does one small transaction.
//!
//! The wrapped key is cleared and committed before frame rows are deleted.
//! Media paths are queued in that row-delete transaction and unlinked afterwards.
//! A forget row is committed before its deletes, so a restart can finish it.

use std::path::Path;

use aftersight_core::SegmentId;
use aftersight_crypto::{unwrap_segment_key, DerivedKey, MediaKeyId, WrappedSegmentKey};
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{statement_error, StatementError};
use crate::media::MediaCleanup;
use crate::open::sibling;
use crate::rows::{ForgetOutcome, OpenedSegmentKey, RetainPolicy, RetentionReport, ShredOutcome};
use crate::write_sql::{
    self, clear_segment_key, delete_range_batch, delete_segment_batch, insert_sealed_segment,
    DELETE_BATCH,
};
use crate::DbError;

/// One retention segment, in Unix milliseconds.
pub const SEGMENT_MS: i64 = 3_600_000;

const DAY_MS: i64 = 86_400_000;
const GIGABYTE: u64 = 1_000_000_000;
const MEDIA_BATCH: i64 = 16;

/// First millisecond of the hour that contains `ts`.
#[must_use]
pub fn hour_start(ts: i64) -> i64 {
    ts.div_euclid(SEGMENT_MS) * SEGMENT_MS
}

/// Last millisecond of the hour that contains `ts`.
#[must_use]
pub fn hour_end(ts: i64) -> i64 {
    hour_start(ts).saturating_add(SEGMENT_MS - 1)
}

/// The open hour segment for `ts`, creating it with a wrapped key when needed.
pub(crate) fn segment_for(
    conn: &Connection,
    media: &DerivedKey,
    ts: i64,
) -> Result<SegmentId, StatementError> {
    let start = hour_start(ts);
    let end = hour_end(ts);
    if let Some(id) = find_open_hour(conn, start, end)? {
        return Ok(id);
    }
    insert_sealed_segment(conn, media, start, Some(end), None)
}

/// Opens the media key for the hour that contains `ts`, creating the segment when needed.
pub(crate) fn open_segment_media(
    conn: &Connection,
    media: &DerivedKey,
    ts: i64,
) -> Result<OpenedSegmentKey, StatementError> {
    let segment_id = segment_for(conn, media, ts)?;
    let blob: Vec<u8> = conn
        .query_row(
            "SELECT wrapped_key FROM segments WHERE id = ?1",
            params![segment_id.as_raw()],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    let wrapped =
        WrappedSegmentKey::from_bytes(&blob).map_err(|_| StatementError::Db(DbError::Operation))?;
    let key = unwrap_segment_key(media, segment_id, &wrapped)
        .map_err(|_| StatementError::Db(DbError::Operation))?;
    let mut key_bytes = [0_u8; MediaKeyId::LEN];
    let raw = segment_id.as_raw().to_be_bytes();
    key_bytes[..raw.len()].copy_from_slice(&raw);
    Ok(OpenedSegmentKey { segment_id, key, key_id: MediaKeyId::new(key_bytes) })
}

fn find_open_hour(
    conn: &Connection,
    start: i64,
    end: i64,
) -> Result<Option<SegmentId>, StatementError> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM segments
             WHERE started_at = ?1 AND ended_at = ?2
               AND shredded_at IS NULL AND wrapped_key IS NOT NULL
             LIMIT 1",
            params![start, end],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    Ok(id.map(SegmentId::from_raw))
}

/// One lifecycle job. The actor runs [`step`] between frame batches.
pub(crate) enum Job {
    /// User forget, or an incomplete `forget_requests` row.
    Forget(ForgetJob),
    /// One segment, key first.
    Shred(ShredJob),
    /// Age, then the storage cap.
    Retain(RetainJob),
    /// Finish a shred or a media queue that a restart interrupted.
    Sweep(SweepJob),
}

pub(crate) struct ForgetJob {
    pub from_ts: i64,
    pub to_ts: i64,
    pub requested_at: i64,
    pub request_id: Option<i64>,
    /// Chats citing what is deleted are deleted too, else only unlinked.
    pub delete_cited_chats: bool,
    phase: ForgetPhase,
    frames_removed: u64,
    audio_chunks_removed: u64,
    transcripts_removed: u64,
    chats: crate::ChatForgotten,
    paths: Vec<String>,
}

enum ForgetPhase {
    Persist,
    ShredKeys,
    DeleteRows,
    /// Wrapped audio keys for hours the range covers, before their files.
    AudioKeys,
    /// Chunk rows and files of those hours. Transcripts stay until the next phase.
    AudioRows,
    /// Transcripts, their FTS rows, turns, and the chunks and vectors that cite them.
    Transcripts,
    /// Meetings fully inside the range are deleted. A meeting the range cuts is trimmed.
    Meetings,
    Media,
    /// Lens storage derived from what was deleted, and untagged lens values
    /// written inside the range (P2-17).
    Lenses,
    Chats,
    Finish,
}

pub(crate) struct ShredJob {
    pub id: SegmentId,
    pub at: i64,
    phase: ShredPhase,
    frames_removed: u64,
    paths: Vec<String>,
}

enum ShredPhase {
    Key,
    Rows,
    Media,
    Audit,
}

pub(crate) struct RetainJob {
    pub now: i64,
    cutoff: i64,
    audio_cutoff: i64,
    transcript_cutoff: i64,
    live: i64,
    limit_bytes: u64,
    target_bytes: u64,
    remember_speakers: bool,
    shred_text_over_cap: bool,
    phase: RetainPhase,
    current: Option<SegmentId>,
    /// Audio segment being shredded, once its wrapped key is already gone.
    audio_id: Option<i64>,
    reducing: bool,
    frames_removed: u64,
    segments: u64,
    audio_segments: u64,
    transcripts_removed: u64,
    vectors_removed: u64,
    media_removed: u64,
    chat_removed: u64,
    chat_marked: u64,
    /// 1 audio, 2 screen media, 3 vectors, 4 text. Zeros are unused.
    cap_order: [u8; 4],
}

enum RetainPhase {
    /// Screen segments older than `keep_days`, key first, rows included.
    Age,
    /// Audio hours older than `keep_audio_days`. Transcripts stay.
    AgeAudio,
    /// Transcripts older than `keep_transcripts_days`, with their chunks and vectors.
    AgeText,
    /// Voiceprints go when `remember_speakers` is off.
    Speakers,
    /// Over the cap: oldest audio, then screen media, then vectors, then text.
    CapAudio,
    Cap,
    CapVectors,
    CapText,
    Chats,
    Media,
}

pub(crate) struct SweepJob {
    current: Option<SegmentId>,
    phase: SweepPhase,
}

enum SweepPhase {
    Rows,
    Audio,
    Media,
}

impl ForgetJob {
    pub(crate) fn start(
        from_ts: i64,
        to_ts: i64,
        requested_at: i64,
        delete_cited_chats: bool,
    ) -> Self {
        Self {
            from_ts,
            to_ts,
            requested_at,
            request_id: None,
            delete_cited_chats,
            phase: ForgetPhase::Persist,
            frames_removed: 0,
            audio_chunks_removed: 0,
            transcripts_removed: 0,
            chats: crate::ChatForgotten::default(),
            paths: Vec::new(),
        }
    }
}

impl ShredJob {
    pub(crate) fn start(id: SegmentId, at: i64) -> Self {
        Self { id, at, phase: ShredPhase::Key, frames_removed: 0, paths: Vec::new() }
    }
}

impl RetainJob {
    /// Retention for every data class. Audio is shorter than screen when asked.
    pub(crate) fn start_with(now: i64, policy: RetainPolicy) -> Self {
        let days = i64::from(policy.keep_days);
        let audio_days = i64::from(policy.keep_audio_days);
        let text_days = i64::from(policy.keep_transcripts_days);
        Self {
            now,
            cutoff: now.saturating_sub(days.saturating_mul(DAY_MS)),
            audio_cutoff: now.saturating_sub(audio_days.saturating_mul(DAY_MS)),
            transcript_cutoff: now.saturating_sub(text_days.saturating_mul(DAY_MS)),
            live: hour_start(now),
            limit_bytes: u64::from(policy.max_storage_gb).saturating_mul(GIGABYTE),
            target_bytes: u64::from(policy.max_storage_gb)
                .saturating_mul(GIGABYTE)
                .saturating_mul(90)
                / 100,
            remember_speakers: policy.remember_speakers,
            shred_text_over_cap: policy.shred_text_over_cap,
            phase: RetainPhase::Age,
            current: None,
            audio_id: None,
            reducing: false,
            frames_removed: 0,
            segments: 0,
            audio_segments: 0,
            transcripts_removed: 0,
            vectors_removed: 0,
            media_removed: 0,
            chat_removed: 0,
            chat_marked: 0,
            cap_order: [0; 4],
        }
    }
}

/// What one [`step`] did.
pub(crate) enum Progress {
    /// Call [`step`] again after the writer has drained any pending frames.
    More,
    /// The test hook stopped after the key-clear commit. Rows are still present.
    StoppedAfterKey,
    /// The job finished.
    Finished(Outcome),
}

pub(crate) enum Outcome {
    Forget(ForgetOutcome),
    Shred(ShredOutcome),
    Retain(RetentionReport),
    Sweep,
}

/// Borrowed inputs a step needs besides the connection.
pub(crate) struct StepCtx<'a> {
    pub audit: &'a DerivedKey,
    pub cleanup: &'a dyn MediaCleanup,
    pub db_path: &'a Path,
    pub stop_after_key: bool,
}

pub(crate) fn step(
    conn: &Connection,
    job: &mut Job,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    match job {
        Job::Forget(job) => step_forget(conn, job, ctx),
        Job::Shred(job) => step_shred(conn, job, ctx),
        Job::Retain(job) => step_retain(conn, job, ctx),
        Job::Sweep(job) => step_sweep(conn, job, ctx),
    }
}

/// A job to finish after a restart, if a forget or a shred was left incomplete.
pub(crate) fn resume_job(conn: &Connection) -> Result<Option<Job>, StatementError> {
    if let Some((id, from_ts, to_ts, requested_at, delete_cited_chats)) = incomplete_forget(conn)? {
        let mut job = ForgetJob::start(from_ts, to_ts, requested_at, delete_cited_chats);
        job.request_id = Some(id);
        job.phase = ForgetPhase::ShredKeys;
        return Ok(Some(Job::Forget(job)));
    }
    if sweep_needed(conn)? {
        return Ok(Some(Job::Sweep(SweepJob { current: None, phase: SweepPhase::Rows })));
    }
    Ok(None)
}

fn step_forget(
    conn: &Connection,
    job: &mut ForgetJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    match job.phase {
        ForgetPhase::Persist => {
            job.request_id = Some(write_sql::insert_forget(
                conn,
                job.from_ts,
                job.to_ts,
                job.requested_at,
                job.delete_cited_chats,
            )?);
            job.phase = ForgetPhase::ShredKeys;
            Ok(Progress::More)
        }
        ForgetPhase::ShredKeys => shred_next_covered(conn, job, ctx),
        ForgetPhase::DeleteRows => {
            let (count, paths) = delete_range_batch(conn, job.from_ts, job.to_ts)?;
            job.frames_removed = job.frames_removed.saturating_add(u64_of(count)?);
            job.paths.extend(paths);
            if count < DELETE_BATCH {
                job.phase = ForgetPhase::AudioKeys;
            }
            Ok(Progress::More)
        }
        ForgetPhase::AudioKeys => shred_next_audio(conn, job, ctx),
        ForgetPhase::AudioRows => {
            let count = delete_audio_batch(conn, job.from_ts, job.to_ts, false)?;
            job.audio_chunks_removed = job.audio_chunks_removed.saturating_add(count);
            if count < u64::try_from(DELETE_BATCH).unwrap_or(u64::MAX) {
                job.phase = ForgetPhase::Transcripts;
            }
            Ok(Progress::More)
        }
        ForgetPhase::Transcripts => {
            let count = delete_transcript_batch(conn, job.from_ts, job.to_ts)?;
            job.transcripts_removed = job.transcripts_removed.saturating_add(count);
            if count < u64::try_from(DELETE_BATCH).unwrap_or(u64::MAX) {
                job.phase = ForgetPhase::Meetings;
            }
            Ok(Progress::More)
        }
        ForgetPhase::Meetings => {
            trim_meetings(conn, job.from_ts, job.to_ts)?;
            job.phase = ForgetPhase::Media;
            Ok(Progress::More)
        }
        ForgetPhase::Media => {
            if unlink_some(conn, ctx.cleanup)? == 0 {
                job.phase = ForgetPhase::Lenses;
            }
            Ok(Progress::More)
        }
        ForgetPhase::Lenses => {
            // Before the checkpoint in `finish_forget`, like the chats.
            crate::lens_host_sql::sweep(conn, Some((job.from_ts, job.to_ts)))?;
            job.phase = ForgetPhase::Chats;
            Ok(Progress::More)
        }
        ForgetPhase::Chats => {
            // Before the checkpoint in `finish_forget`, so a deleted answer
            // leaves no copy in the WAL either.
            job.chats = crate::chat_sql::sweep_citations(conn, job.delete_cited_chats)?;
            job.phase = ForgetPhase::Finish;
            Ok(Progress::More)
        }
        ForgetPhase::Finish => finish_forget(conn, job, ctx),
    }
}

fn shred_next_covered(
    conn: &Connection,
    job: &mut ForgetJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    let Some(id) = next_covered(conn, job.from_ts, job.to_ts)? else {
        job.phase = ForgetPhase::DeleteRows;
        return Ok(Progress::More);
    };
    match clear_and_maybe_stop(conn, id, job.requested_at, ctx)? {
        Clear::Stop => Ok(Progress::StoppedAfterKey),
        Clear::Continue => Ok(Progress::More),
    }
}

fn step_shred(
    conn: &Connection,
    job: &mut ShredJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    match job.phase {
        ShredPhase::Key => match clear_and_maybe_stop(conn, job.id, job.at, ctx)? {
            Clear::Stop => Ok(Progress::StoppedAfterKey),
            Clear::Continue => {
                job.phase = ShredPhase::Rows;
                Ok(Progress::More)
            }
        },
        ShredPhase::Rows => {
            let (count, paths) = delete_segment_batch(conn, job.id)?;
            job.frames_removed = job.frames_removed.saturating_add(u64_of(count)?);
            job.paths.extend(paths);
            if count < DELETE_BATCH {
                job.phase = ShredPhase::Media;
            }
            Ok(Progress::More)
        }
        ShredPhase::Media => {
            if unlink_some(conn, ctx.cleanup)? == 0 {
                job.phase = ShredPhase::Audit;
            }
            Ok(Progress::More)
        }
        ShredPhase::Audit => {
            // A shred is not a user's forget: chats that cited the hour keep
            // their text and lose those citations.
            crate::chat_sql::sweep_citations(conn, false)?;
            crate::lens_host_sql::sweep(conn, None)?;
            audit_segment(conn, ctx.audit, job.id, job.at)?;
            let count = job.frames_removed;
            let paths = std::mem::take(&mut job.paths);
            Ok(Progress::Finished(Outcome::Shred(ShredOutcome::new(count, paths))))
        }
    }
}

fn step_retain(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    match job.phase {
        RetainPhase::Age => age_step(conn, job, ctx),
        RetainPhase::AgeAudio => age_audio_step(conn, job, ctx),
        RetainPhase::AgeText => age_text_step(conn, job),
        RetainPhase::Speakers => {
            if !job.remember_speakers {
                let _ = crate::speaker_sql::forget_speaker_embeddings(conn, true)?;
            }
            job.phase = RetainPhase::CapAudio;
            job.reducing = false;
            Ok(Progress::More)
        }
        RetainPhase::CapAudio => cap_audio_step(conn, job, ctx),
        RetainPhase::Cap => cap_step(conn, job, ctx),
        RetainPhase::CapVectors => cap_vectors_step(conn, job, ctx),
        RetainPhase::CapText => cap_text_step(conn, job, ctx),
        RetainPhase::Chats => {
            // Chat history follows `keep_days` (not the storage cap); an
            // answer that cited what age or the cap deleted loses the ids.
            job.chat_removed = crate::chat_sql::retain(conn, job.cutoff)?;
            job.chat_marked = crate::chat_sql::sweep_citations(conn, false)?.messages_marked;
            crate::lens_host_sql::sweep(conn, None)?;
            job.phase = RetainPhase::Media;
            Ok(Progress::More)
        }
        RetainPhase::Media => {
            let removed = unlink_some(conn, ctx.cleanup)?;
            job.media_removed = job.media_removed.saturating_add(removed);
            if removed == 0 {
                Ok(Progress::Finished(Outcome::Retain(RetentionReport {
                    segments_shredded: job.segments,
                    frames_removed: job.frames_removed,
                    media_removed: job.media_removed,
                    media_remaining: media_left(conn)?,
                    chat_messages_removed: job.chat_removed,
                    chat_messages_marked: job.chat_marked,
                    audio_segments_shredded: job.audio_segments,
                    transcripts_removed: job.transcripts_removed,
                    vectors_removed: job.vectors_removed,
                    cap_order: job.cap_order,
                })))
            } else {
                Ok(Progress::More)
            }
        }
    }
}

fn age_step(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    if job.current.is_none() {
        job.current = next_segment(conn, Some(job.cutoff), job.live)?;
        if job.current.is_none() {
            job.phase = RetainPhase::AgeAudio;
            return Ok(Progress::More);
        }
    }
    let Some(id) = job.current else {
        return Err(StatementError::Db(DbError::Operation));
    };
    drive_segment(conn, job, ctx, id, RetainPhase::Age)
}

fn cap_step(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    if job.current.is_none() {
        if !still_over(job, ctx) {
            return Ok(Progress::More);
        }
        // Screen media: the key and the image go. Frame text stays unless the
        // store is still over the cap after vectors, and text shredding is on.
        job.current = next_keyed_segment(conn, job.live)?;
        if job.current.is_none() {
            job.phase = RetainPhase::CapVectors;
            return Ok(Progress::More);
        }
        note_cap(job, 2);
    }
    let Some(id) = job.current else {
        return Err(StatementError::Db(DbError::Operation));
    };
    release_screen_media(conn, job, ctx, id)
}

fn drive_segment(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
    id: SegmentId,
    phase: RetainPhase,
) -> Result<Progress, StatementError> {
    if marker_missing(conn, id)? {
        return match clear_and_maybe_stop(conn, id, job.now, ctx)? {
            Clear::Stop => Ok(Progress::StoppedAfterKey),
            Clear::Continue => Ok(Progress::More),
        };
    }
    let (count, _paths) = delete_segment_batch(conn, id)?;
    job.frames_removed = job.frames_removed.saturating_add(u64_of(count)?);
    if count < DELETE_BATCH {
        audit_segment(conn, ctx.audit, id, job.now)?;
        job.segments = job.segments.saturating_add(1);
        job.current = None;
        job.phase = phase;
    }
    Ok(Progress::More)
}

fn step_sweep(
    conn: &Connection,
    job: &mut SweepJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    match job.phase {
        SweepPhase::Rows => {
            if job.current.is_none() {
                job.current = next_partial(conn)?;
                if job.current.is_none() {
                    job.phase = SweepPhase::Audio;
                    return Ok(Progress::More);
                }
            }
            let Some(id) = job.current else {
                return Err(StatementError::Db(DbError::Operation));
            };
            let (count, _paths) = delete_segment_batch(conn, id)?;
            if count < DELETE_BATCH {
                let at = shredded_stamp(conn, id)?;
                audit_segment(conn, ctx.audit, id, at)?;
                job.current = None;
            }
            Ok(Progress::More)
        }
        SweepPhase::Audio => {
            let count = delete_shredded_audio_batch(conn)?;
            if count < u64::try_from(DELETE_BATCH).unwrap_or(u64::MAX) {
                job.phase = SweepPhase::Media;
            }
            Ok(Progress::More)
        }
        SweepPhase::Media => {
            if unlink_some(conn, ctx.cleanup)? == 0 {
                Ok(Progress::Finished(Outcome::Sweep))
            } else {
                Ok(Progress::More)
            }
        }
    }
}

fn finish_forget(
    conn: &Connection,
    job: &mut ForgetJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    // An FTS5 delete leaves the words in older index segments until they
    // merge; a user's forget merges them now, before the checkpoint.
    crate::write_sql::purge_frame_index(conn)?;
    purge_transcript_index(conn)?;
    checkpoint(conn)?;
    let id = job.request_id.ok_or(StatementError::Db(DbError::Operation))?;
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let changed = tx
        .execute(
            "UPDATE forget_requests SET completed_at = ?1 WHERE id = ?2 AND completed_at IS NULL",
            params![job.requested_at, id],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 0 {
        return Err(StatementError::Db(DbError::Constraint));
    }
    let mut target = String::new();
    target.push_str(&job.from_ts.to_string());
    target.push_str("..");
    target.push_str(&job.to_ts.to_string());
    write_audit(&tx, ctx.audit, job.requested_at, "forget", &target, None)?;
    tx.commit().map_err(|err| statement_error(&err))?;
    let frames = job.frames_removed;
    let paths = std::mem::take(&mut job.paths);
    Ok(Progress::Finished(Outcome::Forget(ForgetOutcome::new(
        id,
        frames,
        job.audio_chunks_removed,
        job.transcripts_removed,
        job.chats,
        paths,
    ))))
}

enum Clear {
    Continue,
    Stop,
}

fn clear_and_maybe_stop(
    conn: &Connection,
    id: SegmentId,
    at: i64,
    ctx: &StepCtx<'_>,
) -> Result<Clear, StatementError> {
    let cleared = clear_segment_key(conn, id, at)?;
    if cleared {
        checkpoint(conn)?;
        if ctx.stop_after_key {
            return Ok(Clear::Stop);
        }
    }
    Ok(Clear::Continue)
}

fn shredded_stamp(conn: &Connection, id: SegmentId) -> Result<i64, StatementError> {
    conn.query_row(
        "SELECT COALESCE(shredded_at, 0) FROM segments WHERE id = ?1",
        params![id.as_raw()],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

fn marker_missing(conn: &Connection, id: SegmentId) -> Result<bool, StatementError> {
    let missing: bool = conn
        .query_row(
            "SELECT shredded_at IS NULL FROM segments WHERE id = ?1",
            params![id.as_raw()],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    Ok(missing)
}

fn next_covered(
    conn: &Connection,
    from_ts: i64,
    to_ts: i64,
) -> Result<Option<SegmentId>, StatementError> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT segments.id FROM segments
             WHERE segments.shredded_at IS NULL
               AND segments.started_at >= ?1 AND segments.started_at <= ?2
               AND NOT EXISTS (
                   SELECT 1 FROM frames
                   WHERE frames.segment_id = segments.id
                     AND (frames.ts < ?1 OR frames.ts > ?2)
               )
             ORDER BY segments.id
             LIMIT 1",
            params![from_ts, to_ts],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    Ok(id.map(SegmentId::from_raw))
}

fn next_segment(
    conn: &Connection,
    cutoff: Option<i64>,
    live: i64,
) -> Result<Option<SegmentId>, StatementError> {
    let sql = match cutoff {
        Some(_) => {
            "SELECT id FROM segments
             WHERE started_at < ?1 AND started_at != ?2
               AND (wrapped_key IS NOT NULL
                    OR EXISTS (SELECT 1 FROM frames WHERE frames.segment_id = segments.id))
             ORDER BY started_at, id
             LIMIT 1"
        }
        None => {
            "SELECT id FROM segments
             WHERE started_at != ?1
               AND (wrapped_key IS NOT NULL
                    OR EXISTS (SELECT 1 FROM frames WHERE frames.segment_id = segments.id))
             ORDER BY started_at, id
             LIMIT 1"
        }
    };
    let id = match cutoff {
        Some(cutoff) => optional_id(conn, sql, params![cutoff, live])?,
        None => optional_id(conn, sql, params![live])?,
    };
    Ok(id.map(SegmentId::from_raw))
}

fn optional_id(
    conn: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
) -> Result<Option<i64>, StatementError> {
    conn.query_row(sql, args, |row| row.get(0)).optional().map_err(|err| statement_error(&err))
}

fn next_partial(conn: &Connection) -> Result<Option<SegmentId>, StatementError> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM segments
             WHERE shredded_at IS NOT NULL
               AND EXISTS (SELECT 1 FROM frames WHERE frames.segment_id = segments.id)
             ORDER BY started_at, id
             LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    Ok(id.map(SegmentId::from_raw))
}

type IncompleteForget = (i64, i64, i64, i64, bool);

fn incomplete_forget(conn: &Connection) -> Result<Option<IncompleteForget>, StatementError> {
    conn.query_row(
        "SELECT id, from_ts, to_ts, requested_at, delete_cited_chats FROM forget_requests
         WHERE completed_at IS NULL
         ORDER BY id
         LIMIT 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get::<_, i64>(4)? != 0)),
    )
    .optional()
    .map_err(|err| statement_error(&err))
}

fn sweep_needed(conn: &Connection) -> Result<bool, StatementError> {
    let partial: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM segments
             WHERE shredded_at IS NOT NULL
               AND EXISTS (SELECT 1 FROM frames WHERE frames.segment_id = segments.id)",
            [],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    if partial > 0 {
        return Ok(true);
    }
    let audio: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM audio_segments
             WHERE shredded_at IS NOT NULL
               AND EXISTS (
                   SELECT 1 FROM audio_chunks WHERE audio_chunks.segment_id = audio_segments.id
               )",
            [],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    if audio > 0 {
        return Ok(true);
    }
    Ok(media_left(conn)? > 0)
}

fn media_left(conn: &Connection) -> Result<u64, StatementError> {
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM media_deletions", [], |row| row.get(0))
        .map_err(|err| statement_error(&err))?;
    u64_of(count)
}

/// Unlinks queued media now, a batch at a time, for a user's forget. Files
/// that fail stay queued for the lifecycle loop's retries.
pub(crate) fn unlink_queued(
    conn: &Connection,
    cleanup: &dyn MediaCleanup,
) -> Result<u64, StatementError> {
    let mut removed = 0_u64;
    // Bounded: each round removes a batch or stops.
    for _ in 0..64 {
        let round = unlink_some(conn, cleanup)?;
        if round == 0 {
            break;
        }
        removed = removed.saturating_add(round);
    }
    Ok(removed)
}

fn unlink_some(conn: &Connection, cleanup: &dyn MediaCleanup) -> Result<u64, StatementError> {
    let paths = pending_media(conn)?;
    if paths.is_empty() {
        return Ok(0);
    }
    let floor = paths[0].1;
    let mut removed = 0_u64;
    for (path, attempts) in paths {
        if attempts != floor {
            continue;
        }
        if cleanup.remove(&path) {
            conn.execute("DELETE FROM media_deletions WHERE path = ?1", params![path])
                .map_err(|err| statement_error(&err))?;
            removed = removed.saturating_add(1);
        } else {
            conn.execute(
                "UPDATE media_deletions SET attempts = attempts + 1 WHERE path = ?1",
                params![path],
            )
            .map_err(|err| statement_error(&err))?;
        }
    }
    Ok(removed)
}

fn pending_media(conn: &Connection) -> Result<Vec<(String, i64)>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT path, attempts FROM media_deletions
             ORDER BY attempts, path
             LIMIT ?1",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![MEDIA_BATCH], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}

fn audit_segment(
    conn: &Connection,
    audit: &DerivedKey,
    id: SegmentId,
    ts: i64,
) -> Result<(), StatementError> {
    let target = id.as_raw().to_string();
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM audit_log WHERE action = 'segment.shred' AND target = ?1 LIMIT 1",
            params![target],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    if existing.is_some() {
        return Ok(());
    }
    write_audit(conn, audit, ts, "segment.shred", &target, None)
}

fn write_audit(
    conn: &Connection,
    key: &DerivedKey,
    ts: i64,
    action: &str,
    target: &str,
    actor: Option<aftersight_core::TokenId>,
) -> Result<(), StatementError> {
    crate::audit::append_chained(conn, key, ts, actor, action, Some(target), "ok").map(|_| ())
}

pub(crate) fn checkpoint(conn: &Connection) -> Result<(), StatementError> {
    for _ in 0..2 {
        let busy: i64 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            .map_err(|err| statement_error(&err))?;
        if busy == 0 {
            return Ok(());
        }
    }
    Ok(())
}

fn shred_next_audio(
    conn: &Connection,
    job: &mut ForgetJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    let Some(id) = next_audio_covered(conn, job.from_ts, job.to_ts)? else {
        job.phase = ForgetPhase::AudioRows;
        return Ok(Progress::More);
    };
    match clear_audio_key(conn, id, job.requested_at, ctx)? {
        Clear::Stop => Ok(Progress::StoppedAfterKey),
        Clear::Continue => Ok(Progress::More),
    }
}

fn age_audio_step(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    if job.audio_id.is_none() {
        job.audio_id = next_audio_segment(conn, Some(job.audio_cutoff), job.live)?;
        if job.audio_id.is_none() {
            job.phase = RetainPhase::AgeText;
            return Ok(Progress::More);
        }
    }
    let Some(id) = job.audio_id else {
        return Err(StatementError::Db(DbError::Operation));
    };
    drive_audio(conn, job, ctx, id, RetainPhase::AgeAudio, false)
}

fn age_text_step(conn: &Connection, job: &mut RetainJob) -> Result<Progress, StatementError> {
    let count = delete_transcript_batch(conn, i64::MIN, job.transcript_cutoff.saturating_sub(1))?;
    job.transcripts_removed = job.transcripts_removed.saturating_add(count);
    if count < u64::try_from(DELETE_BATCH).unwrap_or(u64::MAX) {
        job.phase = RetainPhase::Speakers;
    }
    Ok(Progress::More)
}

fn cap_audio_step(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    if job.audio_id.is_none() {
        if !still_over(job, ctx) {
            return Ok(Progress::More);
        }
        job.audio_id = next_audio_segment(conn, None, job.live)?;
        if job.audio_id.is_none() {
            job.phase = RetainPhase::Cap;
            return Ok(Progress::More);
        }
        note_cap(job, 1);
    }
    let Some(id) = job.audio_id else {
        return Err(StatementError::Db(DbError::Operation));
    };
    drive_audio(conn, job, ctx, id, RetainPhase::CapAudio, false)
}

fn cap_vectors_step(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    if !still_over(job, ctx) {
        return Ok(Progress::More);
    }
    let removed = crate::index_sql::drop_oldest_vectors(conn, DELETE_BATCH)?;
    if removed == 0 {
        job.phase = if job.shred_text_over_cap { RetainPhase::CapText } else { RetainPhase::Chats };
        return Ok(Progress::More);
    }
    note_cap(job, 3);
    job.vectors_removed = job.vectors_removed.saturating_add(removed);
    Ok(Progress::More)
}

fn cap_text_step(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
) -> Result<Progress, StatementError> {
    if !job.shred_text_over_cap || !still_over(job, ctx) {
        job.phase = RetainPhase::Chats;
        return Ok(Progress::More);
    }
    let transcripts = delete_transcript_batch(conn, i64::MIN, i64::MAX)?;
    let frames = if transcripts < u64::try_from(DELETE_BATCH).unwrap_or(u64::MAX) {
        let (count, _paths) = delete_oldest_frames(conn)?;
        u64_of(count)?
    } else {
        0
    };
    if transcripts == 0 && frames == 0 {
        job.phase = RetainPhase::Chats;
        return Ok(Progress::More);
    }
    note_cap(job, 4);
    job.transcripts_removed = job.transcripts_removed.saturating_add(transcripts);
    job.frames_removed = job.frames_removed.saturating_add(frames);
    Ok(Progress::More)
}

fn still_over(job: &mut RetainJob, ctx: &StepCtx<'_>) -> bool {
    let usage = usage_bytes(ctx);
    if !job.reducing {
        if usage <= job.limit_bytes {
            job.phase = RetainPhase::Chats;
            return false;
        }
        job.reducing = true;
    }
    if usage <= job.target_bytes {
        job.reducing = false;
        job.phase = RetainPhase::Chats;
        return false;
    }
    true
}

fn note_cap(job: &mut RetainJob, step: u8) {
    if job.cap_order.contains(&step) {
        return;
    }
    if let Some(slot) = job.cap_order.iter_mut().find(|slot| **slot == 0) {
        *slot = step;
    }
}

fn drive_audio(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
    id: i64,
    phase: RetainPhase,
    detach_speakers: bool,
) -> Result<Progress, StatementError> {
    if audio_key_present(conn, id)? {
        return match clear_audio_key(conn, id, job.now, ctx)? {
            Clear::Stop => Ok(Progress::StoppedAfterKey),
            Clear::Continue => Ok(Progress::More),
        };
    }
    let count = delete_audio_of_segment(conn, id, detach_speakers || job.remember_speakers)?;
    if count < u64::try_from(DELETE_BATCH).unwrap_or(u64::MAX) {
        audit_audio(conn, ctx.audit, id, job.now)?;
        job.audio_segments = job.audio_segments.saturating_add(1);
        job.audio_id = None;
        job.phase = phase;
    }
    Ok(Progress::More)
}

fn release_screen_media(
    conn: &Connection,
    job: &mut RetainJob,
    ctx: &StepCtx<'_>,
    id: SegmentId,
) -> Result<Progress, StatementError> {
    if marker_missing(conn, id)? {
        return match clear_and_maybe_stop(conn, id, job.now, ctx)? {
            Clear::Stop => Ok(Progress::StoppedAfterKey),
            Clear::Continue => Ok(Progress::More),
        };
    }
    queue_segment_media(conn, id)?;
    audit_segment(conn, ctx.audit, id, job.now)?;
    job.segments = job.segments.saturating_add(1);
    job.current = None;
    job.phase = RetainPhase::Cap;
    Ok(Progress::More)
}

fn clear_audio_key(
    conn: &Connection,
    id: i64,
    at: i64,
    ctx: &StepCtx<'_>,
) -> Result<Clear, StatementError> {
    let cleared = conn
        .execute(
            "UPDATE audio_segments SET wrapped_key = NULL, shredded_at = MAX(?2, started_at)
             WHERE id = ?1 AND wrapped_key IS NOT NULL",
            params![id, at],
        )
        .map_err(|err| statement_error(&err))?;
    if cleared > 0 {
        checkpoint(conn)?;
        if ctx.stop_after_key {
            return Ok(Clear::Stop);
        }
    }
    Ok(Clear::Continue)
}

fn audio_key_present(conn: &Connection, id: i64) -> Result<bool, StatementError> {
    conn.query_row(
        "SELECT wrapped_key IS NOT NULL FROM audio_segments WHERE id = ?1",
        params![id],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

fn next_audio_covered(
    conn: &Connection,
    from_ts: i64,
    to_ts: i64,
) -> Result<Option<i64>, StatementError> {
    optional_id(
        conn,
        "SELECT id FROM audio_segments
         WHERE shredded_at IS NULL AND wrapped_key IS NOT NULL
           AND started_at <= ?2
           AND COALESCE(ended_at, started_at) >= ?1
         ORDER BY started_at, id
         LIMIT 1",
        params![from_ts, to_ts],
    )
}

fn next_audio_segment(
    conn: &Connection,
    cutoff: Option<i64>,
    live: i64,
) -> Result<Option<i64>, StatementError> {
    match cutoff {
        Some(cutoff) => optional_id(
            conn,
            "SELECT id FROM audio_segments
             WHERE started_at < ?1 AND started_at != ?2
               AND (wrapped_key IS NOT NULL
                    OR EXISTS (
                        SELECT 1 FROM audio_chunks
                        WHERE audio_chunks.segment_id = audio_segments.id
                    ))
             ORDER BY started_at, id
             LIMIT 1",
            params![cutoff, live],
        ),
        None => optional_id(
            conn,
            "SELECT id FROM audio_segments
             WHERE started_at != ?1 AND wrapped_key IS NOT NULL
             ORDER BY started_at, id
             LIMIT 1",
            params![live],
        ),
    }
}

fn next_keyed_segment(conn: &Connection, live: i64) -> Result<Option<SegmentId>, StatementError> {
    let id = optional_id(
        conn,
        "SELECT id FROM segments
         WHERE started_at != ?1 AND wrapped_key IS NOT NULL
         ORDER BY started_at, id
         LIMIT 1",
        params![live],
    )?;
    Ok(id.map(SegmentId::from_raw))
}

/// Deletes a batch of chunks whose hour was shredded and overlaps `[from, to]`.
///
/// `detach_speakers` keeps a voiceprint by clearing its chunk link first.
/// Otherwise the chunk delete cascades the embedding.
fn delete_audio_batch(
    conn: &Connection,
    from_ts: i64,
    to_ts: i64,
    detach_speakers: bool,
) -> Result<u64, StatementError> {
    let ids: Vec<i64> = {
        let mut stmt = conn
            .prepare(
                "SELECT c.id FROM audio_chunks c
                 JOIN audio_segments s ON s.id = c.segment_id
                 WHERE s.shredded_at IS NOT NULL
                   AND s.started_at <= ?2
                   AND COALESCE(s.ended_at, s.started_at) >= ?1
                 ORDER BY c.id
                 LIMIT ?3",
            )
            .map_err(|err| statement_error(&err))?;
        let rows = stmt
            .query_map(params![from_ts, to_ts, DELETE_BATCH], |row| row.get(0))
            .map_err(|err| statement_error(&err))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))?
    };
    delete_chunk_ids(conn, &ids, detach_speakers)
}

fn delete_audio_of_segment(
    conn: &Connection,
    segment: i64,
    detach_speakers: bool,
) -> Result<u64, StatementError> {
    let ids: Vec<i64> = {
        let mut stmt = conn
            .prepare("SELECT id FROM audio_chunks WHERE segment_id = ?1 ORDER BY id LIMIT ?2")
            .map_err(|err| statement_error(&err))?;
        let rows = stmt
            .query_map(params![segment, DELETE_BATCH], |row| row.get(0))
            .map_err(|err| statement_error(&err))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))?
    };
    delete_chunk_ids(conn, &ids, detach_speakers)
}

fn delete_shredded_audio_batch(conn: &Connection) -> Result<u64, StatementError> {
    let ids: Vec<i64> = {
        let mut stmt = conn
            .prepare(
                "SELECT c.id FROM audio_chunks c
                 JOIN audio_segments s ON s.id = c.segment_id
                 WHERE s.shredded_at IS NOT NULL
                 ORDER BY c.id
                 LIMIT ?1",
            )
            .map_err(|err| statement_error(&err))?;
        let rows = stmt
            .query_map(params![DELETE_BATCH], |row| row.get(0))
            .map_err(|err| statement_error(&err))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))?
    };
    delete_chunk_ids(conn, &ids, false)
}

fn delete_chunk_ids(
    conn: &Connection,
    ids: &[i64],
    detach_speakers: bool,
) -> Result<u64, StatementError> {
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    {
        let mut path_of = tx
            .prepare("SELECT media_path FROM audio_chunks WHERE id = ?1")
            .map_err(|err| statement_error(&err))?;
        let mut queue = tx
            .prepare(
                "INSERT INTO media_deletions (path, attempts) VALUES (?1, 0)
                 ON CONFLICT(path) DO NOTHING",
            )
            .map_err(|err| statement_error(&err))?;
        let mut detach = tx
            .prepare(crate::speaker_sql::DETACH_EMBEDDINGS_FROM_CHUNK)
            .map_err(|err| statement_error(&err))?;
        let mut drop_chunk = tx
            .prepare("DELETE FROM audio_chunks WHERE id = ?1")
            .map_err(|err| statement_error(&err))?;
        for id in ids {
            let path: Option<String> = path_of
                .query_row(params![id], |row| row.get(0))
                .map_err(|err| statement_error(&err))?;
            if detach_speakers {
                detach.execute(params![id]).map_err(|err| statement_error(&err))?;
            }
            drop_chunk.execute(params![id]).map_err(|err| statement_error(&err))?;
            if let Some(path) = path {
                queue.execute(params![path]).map_err(|err| statement_error(&err))?;
            }
        }
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    u64_of(i64::try_from(ids.len()).unwrap_or(i64::MAX))
}

/// Deletes transcripts with `start_ts` in `[from, to]`, their search rows,
/// and the chunks and vectors built from them. Turns cascade.
fn delete_transcript_batch(
    conn: &Connection,
    from_ts: i64,
    to_ts: i64,
) -> Result<u64, StatementError> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, text FROM transcripts
                 WHERE start_ts >= ?1 AND start_ts <= ?2
                 ORDER BY id
                 LIMIT ?3",
            )
            .map_err(|err| statement_error(&err))?;
        let queried = stmt
            .query_map(params![from_ts, to_ts, DELETE_BATCH], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|err| statement_error(&err))?;
        queried.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))?
    };
    if rows.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    {
        let mut forget_fts = tx
            .prepare(
                "INSERT INTO transcript_fts (transcript_fts, rowid, text) VALUES ('delete', ?1, ?2)",
            )
            .map_err(|err| statement_error(&err))?;
        let mut drop_row = tx
            .prepare("DELETE FROM transcripts WHERE id = ?1")
            .map_err(|err| statement_error(&err))?;
        for (id, text) in &rows {
            forget_fts.execute(params![id, text]).map_err(|err| statement_error(&err))?;
            crate::index_sql::drop_chunks_for(&tx, crate::index_sql::IndexSource::Transcript, *id)?;
            drop_row.execute(params![id]).map_err(|err| statement_error(&err))?;
        }
    }
    crate::index_sql::clamp_positions(&tx, crate::index_sql::IndexSource::Transcript)?;
    tx.commit().map_err(|err| statement_error(&err))?;
    u64_of(i64::try_from(rows.len()).unwrap_or(i64::MAX))
}

fn trim_meetings(conn: &Connection, from_ts: i64, to_ts: i64) -> Result<(), StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    tx.execute(
        "DELETE FROM meetings
         WHERE started_at >= ?1 AND COALESCE(ended_at, started_at) <= ?2",
        params![from_ts, to_ts],
    )
    .map_err(|err| statement_error(&err))?;
    // The forgotten window cuts the end: keep what happened before it.
    tx.execute(
        "UPDATE meetings SET ended_at = ?1
         WHERE started_at < ?2 AND COALESCE(ended_at, ?3) >= ?2
           AND started_at < ?1",
        params![from_ts.saturating_sub(1), from_ts, to_ts],
    )
    .map_err(|err| statement_error(&err))?;
    // The forgotten window cuts the start: keep what happened after it.
    tx.execute(
        "UPDATE meetings SET started_at = ?1
         WHERE started_at >= ?2 AND started_at <= ?3
           AND COALESCE(ended_at, started_at) > ?3",
        params![to_ts.saturating_add(1), from_ts, to_ts],
    )
    .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(())
}

fn queue_segment_media(conn: &Connection, id: SegmentId) -> Result<(), StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let paths: Vec<String> = {
        let mut stmt = tx
            .prepare(
                "SELECT media_path FROM frames
                 WHERE segment_id = ?1 AND media_path IS NOT NULL",
            )
            .map_err(|err| statement_error(&err))?;
        let rows = stmt
            .query_map(params![id.as_raw()], |row| row.get(0))
            .map_err(|err| statement_error(&err))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))?
    };
    {
        let mut queue = tx
            .prepare(
                "INSERT INTO media_deletions (path, attempts) VALUES (?1, 0)
                 ON CONFLICT(path) DO NOTHING",
            )
            .map_err(|err| statement_error(&err))?;
        let mut clear = tx
            .prepare("UPDATE frames SET media_path = NULL WHERE segment_id = ?1")
            .map_err(|err| statement_error(&err))?;
        for path in &paths {
            queue.execute(params![path]).map_err(|err| statement_error(&err))?;
        }
        clear.execute(params![id.as_raw()]).map_err(|err| statement_error(&err))?;
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(())
}

fn delete_oldest_frames(conn: &Connection) -> Result<(i64, Vec<String>), StatementError> {
    let id: Option<i64> =
        optional_id(conn, "SELECT segment_id FROM frames ORDER BY ts, id LIMIT 1", [])?;
    let Some(id) = id else {
        return Ok((0, Vec::new()));
    };
    delete_segment_batch(conn, SegmentId::from_raw(id))
}

fn purge_transcript_index(conn: &Connection) -> Result<(), StatementError> {
    conn.execute("INSERT INTO transcript_fts(transcript_fts) VALUES ('optimize')", [])
        .map_err(|err| statement_error(&err))?;
    Ok(())
}

fn audit_audio(
    conn: &Connection,
    audit: &DerivedKey,
    id: i64,
    ts: i64,
) -> Result<(), StatementError> {
    let target = id.to_string();
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM audit_log WHERE action = 'audio.shred' AND target = ?1 LIMIT 1",
            params![target],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    if existing.is_some() {
        return Ok(());
    }
    write_audit(conn, audit, ts, "audio.shred", &target, None)
}

/// Database pages (the vector index lives in the database file), the WAL, and
/// media bytes. Screen images and audio files are both under the media root.
fn usage_bytes(ctx: &StepCtx<'_>) -> u64 {
    file_len(ctx.db_path)
        .saturating_add(file_len(&sibling(ctx.db_path, "-wal")))
        .saturating_add(file_len(&sibling(ctx.db_path, "-shm")))
        .saturating_add(ctx.cleanup.stored_bytes())
}

fn file_len(path: &Path) -> u64 {
    std::fs::symlink_metadata(path).map_or(0, |meta| meta.len())
}

fn u64_of(value: i64) -> Result<u64, StatementError> {
    u64::try_from(value).map_err(|_| StatementError::Db(DbError::Operation))
}
