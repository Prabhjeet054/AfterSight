//! Statements the writer runs inside a transaction. Values are bound parameters.

use aftersight_core::{AppId, FrameId, SegmentId, SessionId, TokenId};
use aftersight_crypto::{wrap_segment_key, DerivedKey};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::error::{statement_error, StatementError};
use crate::rows::{AuditWrite, FrameWrite, ImageRedactionFinish, ModelInstalledRow, OcrBoxWrite};
use crate::store::{optional_text, require_text};
use crate::DbError;

const HMAC_LEN: usize = 32;
/// Frames deleted in one writer transaction.
///
/// External-content FTS maintenance makes a 500-row transaction hold the writer
/// past the 50 ms `InsertFrame` budget. 128 stays inside that budget and still
/// yields between batches.
pub(crate) const DELETE_BATCH: i64 = 128;

pub(crate) fn validate_frame(frame: &FrameWrite) -> Result<(), DbError> {
    if frame.redaction_count < 0 || frame.id.is_some_and(|id| id.as_raw() <= 0) {
        return Err(DbError::Invalid);
    }
    optional_text(frame.window_title.as_deref(), 4096)?;
    optional_text(frame.url.as_deref(), 4096)?;
    optional_text(frame.media_path.as_deref(), 4096)?;
    if frame.phash.as_ref().is_some_and(|bytes| bytes.is_empty() || bytes.len() > 64) {
        return Err(DbError::Invalid);
    }
    require_text(&frame.text, 0, 1_048_576)?;
    Ok(())
}

pub(crate) fn upsert_app(
    conn: &Connection,
    bundle_id: &str,
    display_name: &str,
) -> Result<AppId, StatementError> {
    require_text(bundle_id, 1, 256).map_err(StatementError::Db)?;
    require_text(display_name, 0, 1024).map_err(StatementError::Db)?;
    let id = conn
        .query_row(
            "INSERT INTO apps (bundle_id, display_name) VALUES (?1, ?2)
             ON CONFLICT(bundle_id) DO UPDATE SET display_name = excluded.display_name
             RETURNING id",
            params![bundle_id, display_name],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|err| statement_error(&err))?;
    Ok(AppId::from_raw(id))
}

pub(crate) fn insert_sealed_segment(
    conn: &Connection,
    media: &DerivedKey,
    started_at: i64,
    ended_at: Option<i64>,
    key_id: Option<&str>,
) -> Result<SegmentId, StatementError> {
    if let Some(end) = ended_at {
        if end < started_at {
            return Err(StatementError::Db(DbError::Invalid));
        }
    }
    if let Some(key) = key_id {
        require_text(key, 1, 128).map_err(StatementError::Db)?;
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let id = tx
        .query_row(
            "INSERT INTO segments (started_at, ended_at, key_id) VALUES (?1, ?2, ?3) RETURNING id",
            params![started_at, ended_at, key_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|err| statement_error(&err))?;
    let segment = SegmentId::from_raw(id);
    let (segment_key, wrapped) =
        wrap_segment_key(media, segment).map_err(|_| StatementError::Db(DbError::Operation))?;
    drop(segment_key);
    tx.execute(
        "UPDATE segments SET wrapped_key = ?1 WHERE id = ?2",
        params![wrapped.as_bytes().as_slice(), id],
    )
    .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(segment)
}

/// Clears `wrapped_key` and sets `shredded_at` in its own transaction.
///
/// Returns true when this call removed a key that was still present. A segment
/// that was already shredded returns false.
pub(crate) fn clear_segment_key(
    conn: &Connection,
    id: SegmentId,
    shredded_at: i64,
) -> Result<bool, StatementError> {
    let existing = segment_times(conn, id)?;
    let Some((started_at, already)) = existing else {
        return Err(StatementError::Db(DbError::Constraint));
    };
    if already.is_some() {
        return Ok(false);
    }
    if shredded_at < started_at {
        return Err(StatementError::Db(DbError::Invalid));
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let changed = tx
        .execute(
            "UPDATE segments SET wrapped_key = NULL, shredded_at = ?1
             WHERE id = ?2 AND shredded_at IS NULL",
            params![shredded_at, id.as_raw()],
        )
        .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(changed == 1)
}

pub(crate) fn start_session(
    conn: &Connection,
    started_at: i64,
) -> Result<SessionId, StatementError> {
    let id = conn
        .query_row(
            "INSERT INTO capture_sessions (started_at) VALUES (?1) RETURNING id",
            params![started_at],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|err| statement_error(&err))?;
    Ok(SessionId::from_raw(id))
}

pub(crate) fn end_session(
    conn: &Connection,
    id: SessionId,
    stopped_at: i64,
    stop_reason: Option<&str>,
) -> Result<(), StatementError> {
    optional_text(stop_reason, 256).map_err(StatementError::Db)?;
    let changed = conn
        .execute(
            "UPDATE capture_sessions
             SET stopped_at = ?1, stop_reason = ?2
             WHERE id = ?3 AND stopped_at IS NULL AND ?1 >= started_at",
            params![stopped_at, stop_reason, id.as_raw()],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 0 {
        return Err(StatementError::Db(DbError::Constraint));
    }
    Ok(())
}

pub(crate) fn insert_audit(conn: &Connection, audit: &AuditWrite) -> Result<i64, StatementError> {
    require_text(&audit.action, 1, 64).map_err(StatementError::Db)?;
    require_text(&audit.result, 1, 64).map_err(StatementError::Db)?;
    optional_text(audit.target.as_deref(), 256).map_err(StatementError::Db)?;
    if audit.hmac.len() != HMAC_LEN
        || audit.prev_hmac.as_ref().is_some_and(|bytes| bytes.len() != HMAC_LEN)
    {
        return Err(StatementError::Db(DbError::Invalid));
    }
    conn.query_row(
        "INSERT INTO audit_log (ts, actor_token_id, action, target, result, prev_hmac, hmac)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
        params![
            audit.ts,
            audit.actor_token_id.map(TokenId::as_raw),
            audit.action,
            audit.target,
            audit.result,
            audit.prev_hmac,
            audit.hmac,
        ],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

pub(crate) fn insert_token(
    conn: &Connection,
    name: &str,
    scope: &str,
    hmac_hash: &[u8],
    created_at: i64,
) -> Result<TokenId, StatementError> {
    require_text(name, 1, 64).map_err(StatementError::Db)?;
    require_text(scope, 1, 32).map_err(StatementError::Db)?;
    if hmac_hash.len() != HMAC_LEN {
        return Err(StatementError::Db(DbError::Invalid));
    }
    let id = conn
        .query_row(
            "INSERT INTO api_tokens (name, scope, hmac_hash, created_at)
             VALUES (?1, ?2, ?3, ?4) RETURNING id",
            params![name, scope, hmac_hash, created_at],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|err| statement_error(&err))?;
    Ok(TokenId::from_raw(id))
}

pub(crate) fn update_token_hmac(
    conn: &Connection,
    id: TokenId,
    hmac_hash: &[u8],
) -> Result<(), StatementError> {
    if hmac_hash.len() != HMAC_LEN {
        return Err(StatementError::Db(DbError::Invalid));
    }
    let changed = conn
        .execute(
            "UPDATE api_tokens SET hmac_hash = ?1 WHERE id = ?2 AND revoked_at IS NULL",
            params![hmac_hash, id.as_raw()],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 0 {
        return Err(StatementError::Db(DbError::Constraint));
    }
    Ok(())
}

pub(crate) fn revoke_token(
    conn: &Connection,
    id: TokenId,
    revoked_at: i64,
) -> Result<(), StatementError> {
    let existing: Option<Option<i64>> = conn
        .query_row("SELECT revoked_at FROM api_tokens WHERE id = ?1", params![id.as_raw()], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|err| statement_error(&err))?;
    let Some(revoked_at_now) = existing else {
        return Err(StatementError::Db(DbError::Constraint));
    };
    if revoked_at_now.is_some() {
        return Ok(());
    }
    let changed = conn
        .execute(
            "UPDATE api_tokens SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
            params![revoked_at, id.as_raw()],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 0 {
        return Err(StatementError::Db(DbError::Constraint));
    }
    Ok(())
}

pub(crate) fn touch_token(
    conn: &Connection,
    id: TokenId,
    last_used_at: i64,
) -> Result<(), StatementError> {
    let changed = conn
        .execute(
            "UPDATE api_tokens SET last_used_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
            params![last_used_at, id.as_raw()],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 0 {
        return Err(StatementError::Db(DbError::Constraint));
    }
    Ok(())
}

/// Inserts each frame in its own savepoint, then commits the batch once.
///
/// A constraint rolls back that frame only. A fatal SQLite code rolls the
/// whole batch back and returns [`StatementError::Fatal`].
/// Most `ocr_boxes` rows one frame may carry.
pub(crate) const MAX_FRAME_BOXES: usize = 1_000;

pub(crate) fn validate_boxes(boxes: &[OcrBoxWrite]) -> Result<(), DbError> {
    if boxes.len() > MAX_FRAME_BOXES {
        return Err(DbError::Invalid);
    }
    for entry in boxes {
        if ![entry.x, entry.y, entry.w, entry.h].iter().all(|v| v.is_finite()) {
            return Err(DbError::Invalid);
        }
        require_text(&entry.text, 0, 65_536)?;
    }
    Ok(())
}

pub(crate) fn commit_frame_batch(
    conn: &Connection,
    frames: &[(FrameWrite, Vec<OcrBoxWrite>)],
) -> Result<Vec<Result<FrameId, DbError>>, StatementError> {
    let mut tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let mut out = Vec::with_capacity(frames.len());
    for (frame, boxes) in frames {
        match insert_one_frame(&mut tx, frame, boxes) {
            Ok(id) => out.push(Ok(id)),
            Err(StatementError::Fatal(kind)) => return Err(StatementError::Fatal(kind)),
            Err(StatementError::Db(err)) => out.push(Err(err)),
        }
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(out)
}

fn insert_one_frame(
    tx: &mut Transaction<'_>,
    frame: &FrameWrite,
    boxes: &[OcrBoxWrite],
) -> Result<FrameId, StatementError> {
    validate_frame(frame).map_err(StatementError::Db)?;
    validate_boxes(boxes).map_err(StatementError::Db)?;
    let savepoint = tx.savepoint().map_err(|err| statement_error(&err))?;
    let id = write_frame_row(&savepoint, frame)?;
    write_text_and_index(&savepoint, id, frame)?;
    write_boxes(&savepoint, id, boxes)?;
    savepoint.commit().map_err(|err| statement_error(&err))?;
    Ok(id)
}

fn write_frame_row(conn: &Connection, frame: &FrameWrite) -> Result<FrameId, StatementError> {
    let assigned = frame.id;
    let sql = if assigned.is_some() {
        "INSERT INTO frames (
            id, ts, segment_id, monitor_id, app_id, window_title, url, media_path, phash,
            text_source, redaction_count, image_redaction
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1)
         RETURNING id"
    } else {
        "INSERT INTO frames (
            ts, segment_id, monitor_id, app_id, window_title, url, media_path, phash,
            text_source, redaction_count, image_redaction
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1)
         RETURNING id"
    };
    let id = if let Some(id) = assigned {
        conn.query_row(
            sql,
            params![
                id.as_raw(),
                frame.ts,
                frame.segment_id.as_raw(),
                frame.monitor_id,
                frame.app_id.as_raw(),
                frame.window_title,
                frame.url,
                frame.media_path,
                frame.phash,
                frame.text_source.as_str(),
                frame.redaction_count,
            ],
            |row| row.get::<_, i64>(0),
        )
    } else {
        conn.query_row(
            sql,
            params![
                frame.ts,
                frame.segment_id.as_raw(),
                frame.monitor_id,
                frame.app_id.as_raw(),
                frame.window_title,
                frame.url,
                frame.media_path,
                frame.phash,
                frame.text_source.as_str(),
                frame.redaction_count,
            ],
            |row| row.get::<_, i64>(0),
        )
    }
    .map_err(|err| statement_error(&err))?;
    Ok(FrameId::from_raw(id))
}

pub(crate) fn write_boxes(
    conn: &Connection,
    frame_id: FrameId,
    boxes: &[OcrBoxWrite],
) -> Result<(), StatementError> {
    if boxes.is_empty() {
        return Ok(());
    }
    let mut insert = conn
        .prepare_cached(
            "INSERT INTO ocr_boxes (frame_id, block_idx, x, y, w, h, text, redacted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(|err| statement_error(&err))?;
    for (index, entry) in boxes.iter().enumerate() {
        let index = i64::try_from(index).map_err(|_| StatementError::Db(DbError::Invalid))?;
        let (x, w) = clamp_span(entry.x, entry.w);
        let (y, h) = clamp_span(entry.y, entry.h);
        insert
            .execute(params![
                frame_id.as_raw(),
                index,
                x,
                y,
                w,
                h,
                entry.text,
                i64::from(entry.redacted)
            ])
            .map_err(|err| statement_error(&err))?;
    }
    Ok(())
}

/// One backfill step on a frame's image (ADR 0028), replacing its boxes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageStep {
    /// 0 → 2: the boxes to paint are stored before the file is replaced.
    Stage,
    /// 0 or 2 → 1, clearing `media_path` when the image is dropped.
    Finish { drop_image: bool },
}

/// Applies `step` to a frame that still has an unprotected image.
pub(crate) fn image_redaction_step(
    conn: &Connection,
    frame_id: FrameId,
    boxes: &[OcrBoxWrite],
    step: ImageStep,
) -> Result<ImageRedactionFinish, StatementError> {
    validate_boxes(boxes).map_err(StatementError::Db)?;
    let (from_staged, to, drop_image) = match step {
        ImageStep::Stage => (false, 2_i64, false),
        ImageStep::Finish { drop_image } => (true, 1_i64, drop_image),
    };
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let current: Option<Option<String>> = tx
        .query_row(
            "SELECT media_path FROM frames
             WHERE id = ?1 AND (image_redaction = 0 OR (?2 = 1 AND image_redaction = 2))",
            params![frame_id.as_raw(), i64::from(from_staged)],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    let Some(media_path) = current else {
        return Ok(ImageRedactionFinish::Gone);
    };
    tx.execute("DELETE FROM ocr_boxes WHERE frame_id = ?1", params![frame_id.as_raw()])
        .map_err(|err| statement_error(&err))?;
    write_boxes(&tx, frame_id, boxes)?;
    tx.execute(
        "UPDATE frames SET image_redaction = ?3,
                media_path = CASE WHEN ?2 = 1 THEN NULL ELSE media_path END
         WHERE id = ?1",
        params![frame_id.as_raw(), i64::from(drop_image), to],
    )
    .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(match (drop_image, media_path) {
        (true, Some(media_path)) => ImageRedactionFinish::Dropped { media_path },
        _ => ImageRedactionFinish::Kept,
    })
}

/// Clips `start..start + extent` to 0..1 and returns the clipped start and extent.
fn clamp_span(start: f32, extent: f32) -> (f64, f64) {
    let low = f64::from(start).clamp(0.0, 1.0);
    let high = (f64::from(start) + f64::from(extent)).clamp(0.0, 1.0);
    (low, (high - low).max(0.0))
}

fn write_text_and_index(
    conn: &Connection,
    frame_id: FrameId,
    frame: &FrameWrite,
) -> Result<(), StatementError> {
    let char_len = i64::try_from(frame.text.chars().count())
        .map_err(|_| StatementError::Db(DbError::Invalid))?;
    conn.execute(
        "INSERT INTO frame_text (frame_id, text, char_len) VALUES (?1, ?2, ?3)",
        params![frame_id.as_raw(), frame.text, char_len],
    )
    .map_err(|err| statement_error(&err))?;
    let app = app_name(conn, frame.app_id)?;
    let title = frame.window_title.as_deref().unwrap_or("");
    index_text(conn, frame_id, &frame.text, title, &app)
}

pub(crate) fn insert_frame_text_tx(
    conn: &Connection,
    frame_id: FrameId,
    text: &str,
) -> Result<(), StatementError> {
    let char_len =
        i64::try_from(text.chars().count()).map_err(|_| StatementError::Db(DbError::Invalid))?;
    conn.execute(
        "INSERT INTO frame_text (frame_id, text, char_len) VALUES (?1, ?2, ?3)",
        params![frame_id.as_raw(), text, char_len],
    )
    .map_err(|err| statement_error(&err))?;
    let located = locate_frame(conn, frame_id)?;
    let Some((title, app)) = located else {
        return Err(StatementError::Db(DbError::Integrity));
    };
    index_text(conn, frame_id, text, &title, &app)
}

fn index_text(
    conn: &Connection,
    frame_id: FrameId,
    text: &str,
    title: &str,
    app: &str,
) -> Result<(), StatementError> {
    conn.execute(
        "INSERT INTO frame_text_fts(rowid, text, window_title, app) VALUES (?1, ?2, ?3, ?4)",
        params![frame_id.as_raw(), text, title, app],
    )
    .map(|_| ())
    .map_err(|err| statement_error(&err))
}

fn app_name(conn: &Connection, app_id: AppId) -> Result<String, StatementError> {
    conn.query_row("SELECT display_name FROM apps WHERE id = ?1", params![app_id.as_raw()], |row| {
        row.get(0)
    })
    .map_err(|err| statement_error(&err))
}

fn locate_frame(
    conn: &Connection,
    frame_id: FrameId,
) -> Result<Option<(String, String)>, StatementError> {
    conn.query_row(
        "SELECT COALESCE(frames.window_title, ''), apps.display_name
         FROM frames
         JOIN apps ON apps.id = frames.app_id
         WHERE frames.id = ?1",
        params![frame_id.as_raw()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(|err| statement_error(&err))
}

pub(crate) fn insert_forget(
    conn: &Connection,
    from_ts: i64,
    to_ts: i64,
    requested_at: i64,
    delete_cited_chats: bool,
) -> Result<i64, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let id = tx
        .query_row(
            "INSERT INTO forget_requests (from_ts, to_ts, requested_at, delete_cited_chats)
             VALUES (?1, ?2, ?3, ?4) RETURNING id",
            params![from_ts, to_ts, requested_at, i64::from(delete_cited_chats)],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(id)
}

fn segment_times(
    conn: &Connection,
    id: SegmentId,
) -> Result<Option<(i64, Option<i64>)>, StatementError> {
    conn.query_row(
        "SELECT started_at, shredded_at FROM segments WHERE id = ?1",
        params![id.as_raw()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(|err| statement_error(&err))
}

enum FrameFilter {
    Range { from_ts: i64, to_ts: i64 },
    Segment(SegmentId),
}

pub(crate) fn delete_range_batch(
    conn: &Connection,
    from_ts: i64,
    to_ts: i64,
) -> Result<(i64, Vec<String>), StatementError> {
    one_batch(conn, &FrameFilter::Range { from_ts, to_ts })
}

pub(crate) fn delete_segment_batch(
    conn: &Connection,
    id: SegmentId,
) -> Result<(i64, Vec<String>), StatementError> {
    one_batch(conn, &FrameFilter::Segment(id))
}

fn one_batch(
    conn: &Connection,
    filter: &FrameFilter,
) -> Result<(i64, Vec<String>), StatementError> {
    let batch = delete_batch(conn, filter)?;
    let count = i64::try_from(batch.paths_and_count.0)
        .map_err(|_| StatementError::Db(DbError::Operation))?;
    Ok((count, batch.paths_and_count.1))
}

struct Batch {
    paths_and_count: (usize, Vec<String>),
}

fn delete_batch(conn: &Connection, filter: &FrameFilter) -> Result<Batch, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let rows = match filter {
        FrameFilter::Range { from_ts, to_ts } => select_range(&tx, *from_ts, *to_ts)?,
        FrameFilter::Segment(id) => select_segment(&tx, *id)?,
    };
    let mut paths = Vec::new();
    let count = rows.len();
    {
        let mut forget_fts = tx
            .prepare(
                "INSERT INTO frame_text_fts(frame_text_fts, rowid, text, window_title, app)
                 VALUES ('delete', ?1, ?2, ?3, ?4)",
            )
            .map_err(|err| statement_error(&err))?;
        let mut drop_text = tx
            .prepare("DELETE FROM frame_text WHERE frame_id = ?1")
            .map_err(|err| statement_error(&err))?;
        let mut drop_frame =
            tx.prepare("DELETE FROM frames WHERE id = ?1").map_err(|err| statement_error(&err))?;
        let mut queue_media = tx
            .prepare(
                "INSERT INTO media_deletions (path, attempts) VALUES (?1, 0)
                 ON CONFLICT(path) DO NOTHING",
            )
            .map_err(|err| statement_error(&err))?;
        for row in &rows {
            if let Some(text) = &row.text {
                forget_fts
                    .execute(params![row.id, text, row.title, row.app])
                    .map_err(|err| statement_error(&err))?;
                drop_text.execute(params![row.id]).map_err(|err| statement_error(&err))?;
            }
            // Its chunks and their vectors go in this transaction (S16).
            crate::index_sql::drop_chunks_for(&tx, crate::index_sql::IndexSource::Frame, row.id)?;
            drop_frame.execute(params![row.id]).map_err(|err| statement_error(&err))?;
            if let Some(path) = &row.media_path {
                queue_media.execute(params![path]).map_err(|err| statement_error(&err))?;
                paths.push(path.clone());
            }
        }
    }
    crate::index_sql::clamp_positions(&tx, crate::index_sql::IndexSource::Frame)?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(Batch { paths_and_count: (count, paths) })
}

struct Doomed {
    id: i64,
    text: Option<String>,
    title: String,
    app: String,
    media_path: Option<String>,
}

fn select_range(
    conn: &Connection,
    from_ts: i64,
    to_ts: i64,
) -> Result<Vec<Doomed>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT frames.id, frame_text.text, COALESCE(frames.window_title, ''),
                    apps.display_name, frames.media_path
             FROM frames
             JOIN apps ON apps.id = frames.app_id
             LEFT JOIN frame_text ON frame_text.frame_id = frames.id
             WHERE frames.ts >= ?1 AND frames.ts <= ?2
             LIMIT ?3",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![from_ts, to_ts, DELETE_BATCH], read_doomed)
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}

fn select_segment(conn: &Connection, id: SegmentId) -> Result<Vec<Doomed>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT frames.id, frame_text.text, COALESCE(frames.window_title, ''),
                    apps.display_name, frames.media_path
             FROM frames
             JOIN apps ON apps.id = frames.app_id
             LEFT JOIN frame_text ON frame_text.frame_id = frames.id
             WHERE frames.segment_id = ?1
             LIMIT ?2",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![id.as_raw(), DELETE_BATCH], read_doomed)
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}

fn read_doomed(row: &rusqlite::Row<'_>) -> rusqlite::Result<Doomed> {
    Ok(Doomed {
        id: row.get(0)?,
        text: row.get(1)?,
        title: row.get(2)?,
        app: row.get(3)?,
        media_path: row.get(4)?,
    })
}

/// Merges the frame index into one segment, dropping the words of deleted
/// frames that FTS5 `delete` tombstones leave in older segments. Freed pages
/// are zeroed (`secure_delete`).
pub(crate) fn purge_frame_index(conn: &Connection) -> Result<(), StatementError> {
    conn.execute("INSERT INTO frame_text_fts(frame_text_fts) VALUES ('optimize')", [])
        .map_err(|err| statement_error(&err))?;
    Ok(())
}

/// Rebuilds the external-content index from `frame_fts_source`.
pub(crate) fn rebuild_fts(conn: &Connection) -> Result<(), StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    tx.execute("INSERT INTO frame_text_fts(frame_text_fts) VALUES ('rebuild')", [])
        .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(())
}

/// Records an installed model, replacing an older record for the same id.
pub(crate) fn upsert_model_installed(
    conn: &Connection,
    row: &ModelInstalledRow,
) -> Result<(), StatementError> {
    require_text(&row.model_id, 1, 64).map_err(StatementError::Db)?;
    require_text(&row.version, 1, 64).map_err(StatementError::Db)?;
    require_text(&row.path, 1, 4096).map_err(StatementError::Db)?;
    require_text(&row.licence, 1, 64).map_err(StatementError::Db)?;
    if row.sha256.len() != 64
        || !row.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(StatementError::Db(DbError::Invalid));
    }
    conn.execute(
        "INSERT INTO models_installed (model_id, kind, version, sha256, path, licence, verified_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(model_id) DO UPDATE SET kind = excluded.kind, version = excluded.version,
             sha256 = excluded.sha256, path = excluded.path, licence = excluded.licence,
             verified_at = excluded.verified_at",
        params![
            row.model_id,
            row.kind,
            row.version,
            row.sha256,
            row.path,
            row.licence,
            row.verified_at
        ],
    )
    .map_err(|err| statement_error(&err))?;
    Ok(())
}

/// Appends a `platform_info` row unless it repeats the latest one (same OS,
/// version, backend and key store). Returns true when a row was written.
pub(crate) fn record_platform_info(
    conn: &Connection,
    row: &crate::PlatformInfoRow,
) -> Result<bool, StatementError> {
    require_text(&row.os_version, 1, 128).map_err(StatementError::Db)?;
    let latest = select_platform_info(conn)?;
    if latest.as_ref().is_some_and(|last| {
        last.os == row.os
            && last.os_version == row.os_version
            && last.capture_backend == row.capture_backend
            && last.keystore_kind == row.keystore_kind
    }) {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO platform_info (os, os_version, capture_backend, keystore_kind, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![row.os, row.os_version, row.capture_backend, row.keystore_kind, row.recorded_at],
    )
    .map_err(|err| statement_error(&err))?;
    Ok(true)
}

/// The latest `platform_info` row.
pub(crate) fn select_platform_info(
    conn: &Connection,
) -> Result<Option<crate::PlatformInfoRow>, StatementError> {
    conn.query_row(
        "SELECT os, os_version, capture_backend, keystore_kind, recorded_at
         FROM platform_info ORDER BY id DESC LIMIT 1",
        [],
        |row| {
            Ok(crate::PlatformInfoRow {
                os: row.get(0)?,
                os_version: row.get(1)?,
                capture_backend: row.get(2)?,
                keystore_kind: row.get(3)?,
                recorded_at: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(|err| statement_error(&err))
}

/// Deletes the install record for `model_id`. The files are the caller's job.
pub(crate) fn delete_model_installed(
    conn: &Connection,
    model_id: &str,
) -> Result<bool, StatementError> {
    require_text(model_id, 1, 64).map_err(StatementError::Db)?;
    let deleted = conn
        .execute("DELETE FROM models_installed WHERE model_id = ?1", params![model_id])
        .map_err(|err| statement_error(&err))?;
    Ok(deleted > 0)
}

/// Every installed model record, by id.
pub(crate) fn select_models_installed(
    conn: &Connection,
) -> Result<Vec<ModelInstalledRow>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT model_id, kind, version, sha256, path, licence, verified_at
             FROM models_installed ORDER BY model_id",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(ModelInstalledRow {
                model_id: row.get(0)?,
                kind: row.get(1)?,
                version: row.get(2)?,
                sha256: row.get(3)?,
                path: row.get(4)?,
                licence: row.get(5)?,
                verified_at: row.get(6)?,
            })
        })
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}
