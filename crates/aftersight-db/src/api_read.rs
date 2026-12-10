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
