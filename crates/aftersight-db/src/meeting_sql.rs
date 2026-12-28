//! Meetings and consent acknowledgements (Phase 1 Prompt 11, ADR 0034).
//!
//! A meeting's window title is scrubbed here, like a speaker name, before it
//! is stored. Audio chunks point at their meeting (`audio_chunks.meeting_id`);
//! frames belong to a meeting by time range, with no column of their own.

use aftersight_core::{FrameId, MeetingId};
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{statement_error, StatementError};
use crate::rows::{ConsentKind, MeetingForgotten, MeetingReason, MeetingRow, MeetingStart};
use crate::DbError;

/// Longest meeting title kept, in characters, after scrubbing.
pub const MEETING_TITLE_MAX_CHARS: usize = 200;
/// Longest jurisdiction code (`US-CA`, `DE`, ...).
const MAX_JURISDICTION: usize = 16;
/// Longest bundle id kept.
const MAX_BUNDLE_ID: usize = 255;

fn invalid() -> StatementError {
    StatementError::Db(DbError::Invalid)
}

fn valid_bundle(bundle: &str) -> bool {
    !bundle.is_empty()
        && bundle.len() <= MAX_BUNDLE_ID
        && bundle.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
}

fn valid_jurisdiction(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= MAX_JURISDICTION
        && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// The title to store: scrubbed, trimmed, cut to [`MEETING_TITLE_MAX_CHARS`].
fn clean_title(title: Option<&str>) -> Result<Option<String>, StatementError> {
    let Some(title) = title else {
        return Ok(None);
    };
    if title.len() > 4 * 1024 || title.contains('\0') {
        return Err(invalid());
    }
    let scrubbed = aftersight_scrub::scrub_title(title.trim());
    let cut: String = scrubbed.trim().chars().take(MEETING_TITLE_MAX_CHARS).collect();
    let cut = cut.trim_end();
    Ok((!cut.is_empty()).then(|| cut.to_owned()))
}

pub(crate) fn start_meeting(
    conn: &Connection,
    start: &MeetingStart,
) -> Result<MeetingId, StatementError> {
    if start.app_bundle_id.as_deref().is_some_and(|bundle| !valid_bundle(bundle))
        || start.started_at < 0
        || start.consent_ack_id.is_some_and(|ack| ack <= 0)
    {
        return Err(invalid());
    }
    let title = clean_title(start.title.as_deref())?;
    let id: i64 = conn
        .query_row(
            "INSERT INTO meetings (
                app_bundle_id, title, started_at, ended_at, consent_ack_id, detection_reason
             ) VALUES (?1, ?2, ?3, NULL, ?4, ?5) RETURNING id",
            params![
                start.app_bundle_id,
                title,
                start.started_at,
                start.consent_ack_id,
                start.reason.as_str()
            ],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    Ok(MeetingId::from(id))
}

/// Ends a meeting in progress at `ended_at` (never before it started).
/// Returns whether it was in progress.
pub(crate) fn end_meeting(
    conn: &Connection,
    meeting: MeetingId,
    ended_at: i64,
) -> Result<bool, StatementError> {
    let changed = conn
        .execute(
            "UPDATE meetings SET ended_at = MAX(?2, started_at)
             WHERE id = ?1 AND ended_at IS NULL",
            params![meeting.as_raw(), ended_at],
        )
        .map_err(|err| statement_error(&err))?;
    Ok(changed == 1)
}

/// Records that the meeting's consent notice was acknowledged.
pub(crate) fn set_meeting_consent(
    conn: &Connection,
    meeting: MeetingId,
    ack: i64,
) -> Result<(), StatementError> {
    let changed = conn
        .execute(
            "UPDATE meetings SET consent_ack_id = ?2 WHERE id = ?1",
            params![meeting.as_raw(), ack],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 1 {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// Records (or clears) the cloud speech-to-text provider the user chose for
/// a meeting (P2-14).
pub(crate) fn set_meeting_cloud_stt(
    conn: &Connection,
    meeting: MeetingId,
    provider_id: Option<i64>,
) -> Result<(), StatementError> {
    if provider_id.is_some_and(|id| id <= 0) {
        return Err(invalid());
    }
    let changed = conn
        .execute(
            "UPDATE meetings SET cloud_stt_provider_id = ?2 WHERE id = ?1",
            params![meeting.as_raw(), provider_id],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 1 {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// Meetings a crash left open end at their last audio chunk (or at their
/// start). Returns how many.
pub(crate) fn close_open_meetings(conn: &Connection) -> Result<u64, StatementError> {
    let changed = conn
        .execute(
            "UPDATE meetings SET ended_at = MAX(started_at, COALESCE(
                (SELECT MAX(c.end_ts) FROM audio_chunks c WHERE c.meeting_id = meetings.id),
                started_at))
             WHERE ended_at IS NULL",
            [],
        )
        .map_err(|err| statement_error(&err))?;
    Ok(u64::try_from(changed).unwrap_or(u64::MAX))
}

pub(crate) fn record_consent_ack(
    conn: &Connection,
    kind: ConsentKind,
    jurisdiction: &str,
    text_version: u32,
    acked_at: i64,
) -> Result<i64, StatementError> {
    if !valid_jurisdiction(jurisdiction) || text_version == 0 {
        return Err(invalid());
    }
    conn.query_row(
        "INSERT INTO consent_acks (kind, jurisdiction, text_version, acked_at)
         VALUES (?1, ?2, ?3, ?4) RETURNING id",
        params![kind.as_str(), jurisdiction, text_version, acked_at],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

/// Newest acknowledgements, at most 50. No transcript text.
pub(crate) fn list_consent_acks(conn: &Connection) -> Result<Vec<crate::ConsentAck>, DbError> {
    let mut statement = conn
        .prepare(
            "SELECT id, kind, jurisdiction, text_version, acked_at
             FROM consent_acks ORDER BY acked_at DESC, id DESC LIMIT 50",
        )
        .map_err(|_| DbError::Operation)?;
    let rows = statement
        .query_map([], |row| {
            let version: i64 = row.get(3)?;
            Ok(crate::ConsentAck {
                id: row.get(0)?,
                kind: row.get(1)?,
                jurisdiction: row.get(2)?,
                text_version: u32::try_from(version).unwrap_or(0),
                acked_at: row.get(4)?,
            })
        })
        .map_err(|_| DbError::Operation)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
}

/// The latest acknowledgement of `kind` for `jurisdiction` at
/// `min_version` or later.
pub(crate) fn consent_ack(
    conn: &Connection,
    kind: ConsentKind,
    jurisdiction: &str,
    min_version: u32,
    since: i64,
) -> Result<Option<i64>, DbError> {
    if !valid_jurisdiction(jurisdiction) {
        return Ok(None);
    }
    conn.query_row(
        "SELECT id FROM consent_acks
         WHERE kind = ?1 AND jurisdiction = ?2 AND text_version >= ?3 AND acked_at >= ?4
         ORDER BY acked_at DESC, id DESC LIMIT 1",
        params![kind.as_str(), jurisdiction, min_version, since],
        |row| row.get(0),
    )
    .optional()
    .map_err(|_| DbError::Operation)
}

/// Every meeting that overlaps `[from, to)`, oldest first.
pub(crate) fn meetings(conn: &Connection, from: i64, to: i64) -> Result<Vec<MeetingRow>, DbError> {
    let mut statement = conn
        .prepare(
            "SELECT id, app_bundle_id, title, started_at, ended_at, consent_ack_id,
                    detection_reason, cloud_stt_provider_id
             FROM meetings
             WHERE started_at < ?2 AND (ended_at IS NULL OR ended_at >= ?1)
             ORDER BY started_at, id",
        )
        .map_err(|_| DbError::Operation)?;
    let rows = statement
        .query_map(params![from, to], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<i64>>(7)?,
            ))
        })
        .map_err(|_| DbError::Operation)?;
    let mut out = Vec::new();
    for row in rows {
        let (id, app_bundle_id, title, started_at, ended_at, consent_ack_id, reason, cloud) =
            row.map_err(|_| DbError::Operation)?;
        out.push(MeetingRow {
            id: MeetingId::from(id),
            app_bundle_id,
            title,
            started_at,
            ended_at,
            consent_ack_id,
            reason: MeetingReason::parse(&reason).ok_or(DbError::Operation)?,
            cloud_stt_provider_id: cloud,
        });
    }
    Ok(out)
}

/// Frames captured during a meeting: by time range, from its start to its
/// end (or to now while it is in progress).
pub(crate) fn meeting_frames(
    conn: &Connection,
    meeting: MeetingId,
    now: i64,
) -> Result<Vec<FrameId>, DbError> {
    let mut statement = conn
        .prepare(
            "SELECT f.id FROM frames f, meetings m
             WHERE m.id = ?1 AND f.ts >= m.started_at AND f.ts <= COALESCE(m.ended_at, ?2)
             ORDER BY f.ts, f.id",
        )
        .map_err(|_| DbError::Operation)?;
    let rows = statement
        .query_map(params![meeting.as_raw(), now], |row| row.get::<_, i64>(0))
        .map_err(|_| DbError::Operation)?;
    rows.map(|row| row.map(FrameId::from).map_err(|_| DbError::Operation)).collect()
}

/// See [`crate::DbWriter::forget_meeting`].
/// Merges the transcript index into one segment. An FTS5 `delete` only adds
/// a tombstone: the deleted words stay in older index segments until they
/// are merged. `optimize` rewrites the index without them, and the freed
/// pages are zeroed (`secure_delete`). It costs a pass over the index, so it
/// runs after a user's forget, not after routine retention.
pub(crate) fn purge_transcript_index(conn: &Connection) -> Result<(), StatementError> {
    conn.execute("INSERT INTO transcript_fts (transcript_fts) VALUES ('optimize')", [])
        .map_err(|err| statement_error(&err))?;
    Ok(())
}

pub(crate) fn forget_meeting(
    conn: &Connection,
    meeting: MeetingId,
    at: i64,
) -> Result<MeetingForgotten, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let exists: Option<i64> = tx
        .query_row("SELECT id FROM meetings WHERE id = ?1", params![meeting.as_raw()], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|err| statement_error(&err))?;
    if exists.is_none() {
        return Err(StatementError::Db(DbError::Constraint));
    }
    let mut forgotten = MeetingForgotten::default();
    let mut segments: Vec<i64> = Vec::new();
    {
        let mut chunks = tx
            .prepare("SELECT id, segment_id, media_path FROM audio_chunks WHERE meeting_id = ?1")
            .map_err(|err| statement_error(&err))?;
        let rows: Vec<(i64, i64, Option<String>)> = chunks
            .query_map(params![meeting.as_raw()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|err| statement_error(&err))?
            .collect::<Result<_, _>>()
            .map_err(|err| statement_error(&err))?;
        let mut texts = tx
            .prepare("SELECT id, text FROM transcripts WHERE chunk_id = ?1")
            .map_err(|err| statement_error(&err))?;
        let mut forget_fts = tx
            .prepare("INSERT INTO transcript_fts (transcript_fts, rowid, text) VALUES ('delete', ?1, ?2)")
            .map_err(|err| statement_error(&err))?;
        let mut drop_transcript = tx
            .prepare("DELETE FROM transcripts WHERE id = ?1")
            .map_err(|err| statement_error(&err))?;
        let mut drop_chunk = tx
            .prepare("DELETE FROM audio_chunks WHERE id = ?1")
            .map_err(|err| statement_error(&err))?;
        let mut queue_media = tx
            .prepare(
                "INSERT INTO media_deletions (path, attempts) VALUES (?1, 0)
                 ON CONFLICT(path) DO NOTHING",
            )
            .map_err(|err| statement_error(&err))?;
        for (chunk, segment, path) in rows {
            let transcripts: Vec<(i64, String)> = texts
                .query_map(params![chunk], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(|err| statement_error(&err))?
                .collect::<Result<_, _>>()
                .map_err(|err| statement_error(&err))?;
            for (id, text) in transcripts {
                forget_fts.execute(params![id, text]).map_err(|err| statement_error(&err))?;
                // Its chunks and their vectors go in this transaction (S16).
                crate::index_sql::drop_chunks_for(
                    &tx,
                    crate::index_sql::IndexSource::Transcript,
                    id,
                )?;
                // Speaker turns go with it (ON DELETE CASCADE).
                drop_transcript.execute(params![id]).map_err(|err| statement_error(&err))?;
                forgotten.transcripts += 1;
            }
            // Voiceprints from this chunk go with it (ON DELETE CASCADE).
            drop_chunk.execute(params![chunk]).map_err(|err| statement_error(&err))?;
            if let Some(path) = path {
                queue_media.execute(params![path]).map_err(|err| statement_error(&err))?;
            }
            forgotten.chunks += 1;
            if !segments.contains(&segment) {
                segments.push(segment);
            }
        }
        let mut left = tx
            .prepare("SELECT COUNT(*) FROM audio_chunks WHERE segment_id = ?1")
            .map_err(|err| statement_error(&err))?;
        let mut shred = tx
            .prepare(
                "UPDATE audio_segments SET wrapped_key = NULL, shredded_at = MAX(?2, started_at)
                 WHERE id = ?1 AND shredded_at IS NULL",
            )
            .map_err(|err| statement_error(&err))?;
        for segment in segments {
            let remaining: i64 = left
                .query_row(params![segment], |row| row.get(0))
                .map_err(|err| statement_error(&err))?;
            // The meeting covered everything kept in this hour: shred its key,
            // so even a stale copy of the files cannot be read.
            if remaining == 0 {
                forgotten.segments_shredded += u64::try_from(
                    shred.execute(params![segment, at]).map_err(|err| statement_error(&err))?,
                )
                .unwrap_or(0);
            }
        }
    }
    tx.execute("DELETE FROM meetings WHERE id = ?1", params![meeting.as_raw()])
        .map_err(|err| statement_error(&err))?;
    crate::index_sql::clamp_positions(&tx, crate::index_sql::IndexSource::Transcript)?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(forgotten)
}
