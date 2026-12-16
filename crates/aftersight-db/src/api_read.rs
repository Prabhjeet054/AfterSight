//! Frame, app, and token reads for the local API.
//!
//! The token query does not select `hmac_hash`. Frame text is scrubbed data
//! already stored in `frame_text`. [`Debug`] on these rows omits that text.

use aftersight_core::FrameId;
use rusqlite::{params, Connection};

use crate::error::{statement_error, StatementError};

/// One frame plus its scrubbed text. [`Debug`] omits titles, URLs, and text.
pub struct FrameDetail {
    /// Frame row.
    pub id: FrameId,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// Monitor the frame was taken from.
    pub monitor_id: i64,
    /// Scrubbed window title.
    pub window_title: Option<String>,
    /// Scrubbed URL.
    pub url: Option<String>,
    /// Relative media path. The API uses this to open the file. It is not a response field.
    pub media_path: Option<String>,
    /// `ax`, `ocr`, or `none`.
    pub text_source: String,
    /// Spans the scrubber replaced.
    pub redaction_count: i64,
    /// App bundle id.
    pub bundle_id: String,
    /// App display name.
    pub app: String,
    /// Scrubbed text. Empty when the frame has no `frame_text` row.
    pub text: String,
}

impl std::fmt::Debug for FrameDetail {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrameDetail")
            .field("id", &self.id)
            .field("ts", &self.ts)
            .field("text_source", &self.text_source)
            .field("redaction_count", &self.redaction_count)
            .finish_non_exhaustive()
    }
}

/// Distinct app and how many frames it has.
pub struct AppCount {
    /// Bundle id.
    pub bundle_id: String,
    /// Display name.
    pub name: String,
    /// Frame rows for this app.
    pub frames: i64,
}

/// Active token metadata. The HMAC and the bearer are not selected.
pub struct ListedToken {
    /// Row id.
    pub id: i64,
    /// Label.
    pub name: String,
    /// `read`, `control`, or `admin`.
    pub scope: String,
    /// Creation time, Unix milliseconds.
    pub created_at: i64,
    /// Last successful authentication, Unix milliseconds.
    pub last_used_at: Option<i64>,
}

pub(crate) fn select_frame(
    conn: &Connection,
    id: FrameId,
) -> Result<Option<FrameDetail>, StatementError> {
    let row = conn
        .query_row(
            "SELECT frames.id, frames.ts, frames.monitor_id, frames.window_title, frames.url,
                    frames.media_path, frames.text_source, frames.redaction_count,
                    apps.bundle_id, apps.display_name, COALESCE(frame_text.text, '')
             FROM frames
             JOIN apps ON apps.id = frames.app_id
             LEFT JOIN frame_text ON frame_text.frame_id = frames.id
             WHERE frames.id = ?1",
            params![id.as_raw()],
            |row| {
                Ok(FrameDetail {
                    id: FrameId::from_raw(row.get(0)?),
                    ts: row.get(1)?,
                    monitor_id: row.get(2)?,
                    window_title: row.get(3)?,
                    url: row.get(4)?,
                    media_path: row.get(5)?,
                    text_source: row.get(6)?,
                    redaction_count: row.get(7)?,
                    bundle_id: row.get(8)?,
                    app: row.get(9)?,
                    text: row.get(10)?,
                })
            },
        )
        .optional_row()?;
    Ok(row)
}

pub(crate) fn select_frame_boxes(
    conn: &Connection,
    id: FrameId,
) -> Result<Vec<crate::OcrBoxRow>, StatementError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT block_idx, x, y, w, h, text, redacted FROM ocr_boxes
             WHERE frame_id = ?1 ORDER BY block_idx",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![id.as_raw()], |row| {
            Ok(crate::OcrBoxRow {
                block_idx: row.get(0)?,
                x: row.get(1)?,
                y: row.get(2)?,
                w: row.get(3)?,
                h: row.get(4)?,
                text: row.get(5)?,
                redacted: row.get::<_, i64>(6)? != 0,
            })
        })
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}

pub(crate) fn select_image_backlog(
    conn: &Connection,
    after: i64,
    limit: u32,
) -> Result<Vec<crate::ImageBacklogFrame>, StatementError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, ts, media_path, redaction_count, image_redaction = 2 FROM frames
             WHERE media_path IS NOT NULL AND image_redaction <> 1 AND id > ?1
             ORDER BY id LIMIT ?2",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![after, limit], |row| {
            Ok(crate::ImageBacklogFrame {
                id: FrameId::from_raw(row.get(0)?),
                ts: row.get(1)?,
                media_path: row.get(2)?,
                redaction_count: row.get(3)?,
                staged: row.get(4)?,
            })
        })
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}

pub(crate) fn count_image_backlog(conn: &Connection) -> Result<i64, StatementError> {
    conn.query_row(
        "SELECT count(*) FROM frames WHERE media_path IS NOT NULL AND image_redaction <> 1",
        [],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

pub(crate) fn select_apps(conn: &Connection) -> Result<Vec<AppCount>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT apps.bundle_id, apps.display_name, COUNT(frames.id)
             FROM apps
             LEFT JOIN frames ON frames.app_id = apps.id
             GROUP BY apps.id
             ORDER BY apps.display_name, apps.id",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(AppCount { bundle_id: row.get(0)?, name: row.get(1)?, frames: row.get(2)? })
        })
        .map_err(|err| statement_error(&err))?;
    let mut apps = Vec::new();
    for row in rows {
        apps.push(row.map_err(|err| statement_error(&err))?);
    }
    Ok(apps)
}

/// One app's frames inside a time window.
#[derive(Debug)]
pub struct AppActivity {
    /// Bundle id.
    pub bundle_id: String,
    /// Display name.
    pub name: String,
    /// Frames in the window.
    pub frames: i64,
    /// Distinct wall-clock minutes with at least one frame.
    pub active_minutes: i64,
    /// Earliest frame in the window, Unix milliseconds.
    pub first_ts: i64,
    /// Latest frame in the window, Unix milliseconds.
    pub last_ts: i64,
}

/// A distinct window title and the latest frame that carried it.
pub struct RecentTitle {
    /// The latest frame with this title.
    pub frame_id: FrameId,
    /// That frame's capture time.
    pub ts: i64,
    /// Scrubbed window title.
    pub title: String,
}

impl std::fmt::Debug for RecentTitle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RecentTitle")
            .field("frame_id", &self.frame_id)
            .field("ts", &self.ts)
            .finish_non_exhaustive()
    }
}

pub(crate) fn select_activity(
    conn: &Connection,
    from: i64,
    to: i64,
    limit: i64,
) -> Result<Vec<AppActivity>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT apps.bundle_id, apps.display_name, COUNT(frames.id),
                    COUNT(DISTINCT frames.ts / 60000), MIN(frames.ts), MAX(frames.ts)
             FROM frames
             JOIN apps ON apps.id = frames.app_id
             WHERE frames.ts >= ?1 AND frames.ts <= ?2
             GROUP BY apps.id
             ORDER BY MAX(frames.ts) DESC, apps.id
             LIMIT ?3",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![from, to, limit], |row| {
            Ok(AppActivity {
                bundle_id: row.get(0)?,
                name: row.get(1)?,
                frames: row.get(2)?,
                active_minutes: row.get(3)?,
                first_ts: row.get(4)?,
                last_ts: row.get(5)?,
            })
        })
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}

pub(crate) fn select_recent_titles(
    conn: &Connection,
    bundle_id: &str,
    from: i64,
    to: i64,
    limit: i64,
) -> Result<Vec<RecentTitle>, StatementError> {
    // A bare column beside MAX() comes from the row that holds the maximum.
    let mut stmt = conn
        .prepare(
            "SELECT frames.id, MAX(frames.ts), frames.window_title
             FROM frames
             JOIN apps ON apps.id = frames.app_id
             WHERE apps.bundle_id = ?1 AND frames.ts >= ?2 AND frames.ts <= ?3
               AND frames.window_title IS NOT NULL AND frames.window_title <> ''
             GROUP BY frames.window_title
             ORDER BY MAX(frames.ts) DESC
             LIMIT ?4",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![bundle_id, from, to, limit], |row| {
            Ok(RecentTitle {
                frame_id: FrameId::from_raw(row.get(0)?),
                ts: row.get(1)?,
                title: row.get(2)?,
            })
        })
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}

pub(crate) fn select_tokens(conn: &Connection) -> Result<Vec<ListedToken>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, scope, created_at, last_used_at
             FROM api_tokens
             WHERE revoked_at IS NULL
             ORDER BY id",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(ListedToken {
                id: row.get(0)?,
                name: row.get(1)?,
                scope: row.get(2)?,
                created_at: row.get(3)?,
                last_used_at: row.get(4)?,
            })
        })
        .map_err(|err| statement_error(&err))?;
    let mut tokens = Vec::new();
    for row in rows {
        tokens.push(row.map_err(|err| statement_error(&err))?);
    }
    Ok(tokens)
}

trait OptionalRow<T> {
    fn optional_row(self) -> Result<Option<T>, StatementError>;
}

impl<T> OptionalRow<T> for Result<T, rusqlite::Error> {
    fn optional_row(self) -> Result<Option<T>, StatementError> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(statement_error(&err)),
        }
    }
}

/// `PRAGMA quick_check`. Every row must be `ok`.
pub(crate) fn quick_check(conn: &Connection) -> Result<bool, StatementError> {
    let mut stmt = conn.prepare("PRAGMA quick_check").map_err(|err| statement_error(&err))?;
    let mut rows = stmt.query([]).map_err(|err| statement_error(&err))?;
    let mut saw_ok = false;
    while let Some(row) = rows.next().map_err(|err| statement_error(&err))? {
        let value: String = row.get(0).map_err(|err| statement_error(&err))?;
        if value != "ok" {
            return Ok(false);
        }
        saw_ok = true;
    }
    Ok(saw_ok)
}
