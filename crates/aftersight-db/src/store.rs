//! The capture-database handle. Statements use bound parameters.

use std::path::{Path, PathBuf};

use aftersight_core::{AppId, Clock, FrameId, SegmentId, SessionId, TokenId};
use aftersight_crypto::DerivedKey;
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::DbError;
use crate::migrate::{self, Migration, MIGRATIONS};
use crate::open::{self, connect};
use crate::rows::{
    ApiTokenRow, AppRow, AuditLogRow, CaptureSessionRow, ForgetRequestRow, FrameRow, FrameTextRow,
    NewAudit, NewFrame, SchemaMeta, SegmentRow, TextSource,
};

const HMAC_LEN: usize = 32;
const LIST_LIMIT: i64 = 1_000;

/// Operating pragmas read back from the open connection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperatingPragmas {
    /// `journal_mode`, expected `wal`.
    pub journal_mode: String,
    /// `synchronous`. `1` is NORMAL, `2` is FULL.
    pub synchronous: i64,
    /// `foreign_keys`. `1` is on.
    pub foreign_keys: i64,
    /// `secure_delete`. `1` is on.
    pub secure_delete: i64,
    /// `temp_store`. `2` is MEMORY.
    pub temp_store: i64,
    /// `trusted_schema`. `0` is off.
    pub trusted_schema: i64,
    /// `cipher_memory_security`. `1` is on.
    pub cipher_memory_security: i64,
}

/// One `SQLCipher` connection to the capture database.
///
/// [`crate::CaptureDb`] keeps the read-write connection on its writer task.
/// [`Debug`] prints the type name and not the path.
pub struct Db {
    conn: Connection,
    path: PathBuf,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Db")
    }
}

impl Db {
    /// Opens `path` with the raw database key and applies embedded migrations.
    ///
    /// The parent directory must already exist. A symlink is refused. An
    /// existing file that does not open is left unchanged, including a file
    /// whose length is zero. `app_version` is stored in `schema_meta` the
    /// first time the schema is created.
    pub fn open(
        path: &Path,
        key: &DerivedKey,
        app_version: &str,
        clock: &dyn Clock,
    ) -> Result<Self, DbError> {
        Self::open_with_migrations(path, key, app_version, clock, MIGRATIONS)
    }

    pub(crate) fn open_with_migrations(
        path: &Path,
        key: &DerivedKey,
        app_version: &str,
        clock: &dyn Clock,
        migrations: &[Migration],
    ) -> Result<Self, DbError> {
        open::validate_app_version(app_version)?;
        migrate::validate_migrations(migrations)?;
        let mut conn = connect(path, key)?;
        migrate::migrate(&mut conn, migrations, app_version, clock.now_ms())?;
        open::tighten_database_files(path)?;
        Ok(Self { conn, path: path.to_path_buf() })
    }

    /// The connection the writer task uses for a transaction.
    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Path passed to [`Db::open`].
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// When migration `version` was applied.
    #[cfg(test)]
    pub(crate) fn migration_applied_at(&self, version: i64) -> Result<Option<i64>, DbError> {
        migrate::applied_at(&self.conn, version)
    }

    /// The `schema_meta` row.
    pub fn schema_meta(&self) -> Result<SchemaMeta, DbError> {
        self.conn
            .query_row(
                "SELECT schema_version, created_at, app_version FROM schema_meta WHERE id = 1",
                [],
                |row| {
                    Ok(SchemaMeta {
                        schema_version: row.get(0)?,
                        created_at: row.get(1)?,
                        app_version: row.get(2)?,
                    })
                },
            )
            .map_err(|_| DbError::Operation)
    }

    /// Pragmas the supervisor can observe without building SQL.
    pub fn operating_pragmas(&self) -> Result<OperatingPragmas, DbError> {
        Ok(OperatingPragmas {
            journal_mode: self.pragma_text("PRAGMA journal_mode")?,
            synchronous: self.pragma_i64("PRAGMA synchronous")?,
            foreign_keys: self.pragma_i64("PRAGMA foreign_keys")?,
            secure_delete: self.pragma_i64("PRAGMA secure_delete")?,
            temp_store: self.pragma_i64("PRAGMA temp_store")?,
            trusted_schema: self.pragma_i64("PRAGMA trusted_schema")?,
            cipher_memory_security: self.pragma_i64("PRAGMA cipher_memory_security")?,
        })
    }

    /// `PRAGMA integrity_check`. Any result other than `ok` is [`DbError::Integrity`].
    pub fn integrity_check(&self) -> Result<(), DbError> {
        self.pragma_is_ok("PRAGMA integrity_check")
    }

    /// `PRAGMA quick_check`. Any result other than `ok` is [`DbError::Integrity`].
    pub fn quick_check(&self) -> Result<(), DbError> {
        self.pragma_is_ok("PRAGMA quick_check")
    }

    /// Column names of `table`, in definition order.
    ///
    /// `table` is a bound parameter. It is not interpolated into the statement.
    #[cfg(test)]
    pub(crate) fn column_names(&self, table: &str) -> Result<Vec<String>, DbError> {
        require_text(table, 1, 64)?;
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
            .map_err(|_| DbError::Operation)?;
        let rows =
            stmt.query_map(params![table], |row| row.get(0)).map_err(|_| DbError::Operation)?;
        collect_rows(rows)
    }

    /// Table names in `sqlite_master`, in name order.
    pub fn table_names(&self) -> Result<Vec<String>, DbError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                 ORDER BY name",
            )
            .map_err(|_| DbError::Operation)?;
        let rows = stmt
            .query_map([], |row| row.get(0))
            .map_err(|_| DbError::Operation)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(|_| DbError::Operation)?;
        Ok(rows)
    }

    /// Inserts an app, or updates the display name when the bundle id exists.
    pub fn upsert_app(&self, bundle_id: &str, display_name: &str) -> Result<AppId, DbError> {
        require_text(bundle_id, 1, 256)?;
        require_text(display_name, 0, 1024)?;
        let id = self
            .conn
            .query_row(
                "INSERT INTO apps (bundle_id, display_name) VALUES (?1, ?2)
                 ON CONFLICT(bundle_id) DO UPDATE SET display_name = excluded.display_name
                 RETURNING id",
                params![bundle_id, display_name],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| map_sql(&err))?;
        Ok(AppId::from_raw(id))
    }

    /// Apps whose display name equals `display_name`.
    pub fn apps_by_display_name(&self, display_name: &str) -> Result<Vec<AppRow>, DbError> {
        require_text(display_name, 0, 1024)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, bundle_id, display_name FROM apps
                 WHERE display_name = ?1 ORDER BY id",
            )
            .map_err(|_| DbError::Operation)?;
        let rows =
            stmt.query_map(params![display_name], read_app).map_err(|_| DbError::Operation)?;
        collect_rows(rows)
    }

    /// Inserts a segment. `key_id` is an identifier, not key material.
    pub fn insert_segment(
        &self,
        started_at: i64,
        ended_at: Option<i64>,
        key_id: Option<&str>,
    ) -> Result<SegmentId, DbError> {
        if let Some(end) = ended_at {
            if end < started_at {
                return Err(DbError::Invalid);
            }
        }
        if let Some(key) = key_id {
            require_text(key, 1, 128)?;
        }
        let id = self
            .conn
            .query_row(
                "INSERT INTO segments (started_at, ended_at, key_id) VALUES (?1, ?2, ?3)
                 RETURNING id",
                params![started_at, ended_at, key_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| map_sql(&err))?;
        Ok(SegmentId::from_raw(id))
    }

    /// Reads one segment.
    pub fn segment(&self, id: SegmentId) -> Result<Option<SegmentRow>, DbError> {
        self.conn
            .query_row(
                "SELECT id, started_at, ended_at, key_id, shredded_at FROM segments WHERE id = ?1",
                params![id.as_raw()],
                read_segment,
            )
            .optional()
            .map_err(|_| DbError::Operation)
    }

    /// Inserts a frame. The segment and the app must already exist.
    pub fn insert_frame(&self, frame: NewFrame<'_>) -> Result<FrameId, DbError> {
        if frame.redaction_count < 0 {
            return Err(DbError::Invalid);
        }
        optional_text(frame.window_title, 4096)?;
        optional_text(frame.url, 4096)?;
        optional_text(frame.media_path, 4096)?;
        if frame.phash.is_some_and(|bytes| bytes.is_empty() || bytes.len() > 64) {
            return Err(DbError::Invalid);
        }
        let id = self
            .conn
            .query_row(
                "INSERT INTO frames (
                    ts, segment_id, monitor_id, app_id, window_title, url, media_path, phash,
                    text_source, redaction_count
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 RETURNING id",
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
            .map_err(|err| map_sql(&err))?;
        Ok(FrameId::from_raw(id))
    }

    /// Reads one frame.
    pub fn frame(&self, id: FrameId) -> Result<Option<FrameRow>, DbError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, ts, segment_id, monitor_id, app_id, window_title, url, media_path,
                        phash, text_source, redaction_count
                 FROM frames WHERE id = ?1",
                params![id.as_raw()],
                read_frame,
            )
            .optional()
            .map_err(|_| DbError::Operation)?;
        row.map(finish_frame).transpose()
    }

    /// Most recent frames, newest first. `limit` is from 1 through 1000.
    pub fn recent_frames(&self, limit: i64) -> Result<Vec<FrameRow>, DbError> {
        if !(1..=LIST_LIMIT).contains(&limit) {
            return Err(DbError::Invalid);
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, ts, segment_id, monitor_id, app_id, window_title, url, media_path,
                        phash, text_source, redaction_count
                 FROM frames ORDER BY ts DESC, id DESC LIMIT ?1",
            )
            .map_err(|_| DbError::Operation)?;
        let rows = stmt.query_map(params![limit], read_frame).map_err(|_| DbError::Operation)?;
        let raw = collect_rows(rows)?;
        raw.into_iter().map(finish_frame).collect()
    }

    /// Inserts scrubbed text for a frame and updates the search index.
    ///
    /// `char_len` is the Unicode scalar count. The text row and the index row
    /// commit together.
    pub fn insert_frame_text(&self, frame_id: FrameId, text: &str) -> Result<(), DbError> {
        require_text(text, 0, 1_048_576)?;
        let tx = self.conn.unchecked_transaction().map_err(|_| DbError::Operation)?;
        crate::write_sql::insert_frame_text_tx(&tx, frame_id, text)
            .map_err(crate::error::StatementError::into_db)?;
        tx.commit().map_err(|err| crate::error::statement_error(&err).into_db())
    }

    /// Reads the text stored for a frame.
    pub fn frame_text(&self, frame_id: FrameId) -> Result<Option<FrameTextRow>, DbError> {
        self.conn
            .query_row(
                "SELECT frame_id, text, char_len FROM frame_text WHERE frame_id = ?1",
                params![frame_id.as_raw()],
                |row| {
                    Ok(FrameTextRow {
                        frame_id: FrameId::from_raw(row.get(0)?),
                        text: row.get(1)?,
                        char_len: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|_| DbError::Operation)
    }

    /// Starts a capture session.
    pub fn start_session(&self, started_at: i64) -> Result<SessionId, DbError> {
        let id = self
            .conn
            .query_row(
                "INSERT INTO capture_sessions (started_at) VALUES (?1) RETURNING id",
                params![started_at],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| map_sql(&err))?;
        Ok(SessionId::from_raw(id))
    }

    /// Records why a session stopped.
    pub fn end_session(
        &self,
        id: SessionId,
        stopped_at: i64,
        stop_reason: Option<&str>,
    ) -> Result<(), DbError> {
        optional_text(stop_reason, 256)?;
        let changed = self
            .conn
            .execute(
                "UPDATE capture_sessions
                 SET stopped_at = ?1, stop_reason = ?2
                 WHERE id = ?3 AND stopped_at IS NULL AND ?1 >= started_at",
                params![stopped_at, stop_reason, id.as_raw()],
            )
            .map_err(|err| map_sql(&err))?;
        if changed == 0 {
            return Err(DbError::Constraint);
        }
        Ok(())
    }

    /// Reads one capture session.
    pub fn capture_session(&self, id: SessionId) -> Result<Option<CaptureSessionRow>, DbError> {
        self.conn
            .query_row(
                "SELECT id, started_at, stopped_at, stop_reason FROM capture_sessions
                 WHERE id = ?1",
                params![id.as_raw()],
                |row| {
                    Ok(CaptureSessionRow {
                        id: SessionId::from_raw(row.get(0)?),
                        started_at: row.get(1)?,
                        stopped_at: row.get(2)?,
                        stop_reason: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|_| DbError::Operation)
    }
}

/// Reads one token row. The hash is returned to the caller and is not logged.
pub(crate) fn select_api_token(
    conn: &Connection,
    id: TokenId,
) -> Result<Option<ApiTokenRow>, DbError> {
    conn.query_row(
        "SELECT id, name, scope, hmac_hash, created_at, last_used_at, revoked_at
         FROM api_tokens WHERE id = ?1",
        params![id.as_raw()],
        |row| {
            Ok(ApiTokenRow {
                id: TokenId::from_raw(row.get(0)?),
                name: row.get(1)?,
                scope: row.get(2)?,
                hmac_hash: row.get(3)?,
                created_at: row.get(4)?,
                last_used_at: row.get(5)?,
                revoked_at: row.get(6)?,
            })
        },
    )
    .optional()
    .map_err(|_| DbError::Operation)
}

impl Db {
    /// Inserts a token row. `hmac_hash` is 32 bytes and is not the bearer secret.
    pub fn insert_api_token(
        &self,
        name: &str,
        scope: &str,
        hmac_hash: &[u8],
        created_at: i64,
    ) -> Result<TokenId, DbError> {
        require_text(name, 1, 64)?;
        require_text(scope, 1, 32)?;
        if hmac_hash.len() != HMAC_LEN {
            return Err(DbError::Invalid);
        }
        let id = self
            .conn
            .query_row(
                "INSERT INTO api_tokens (name, scope, hmac_hash, created_at)
                 VALUES (?1, ?2, ?3, ?4) RETURNING id",
                params![name, scope, hmac_hash, created_at],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| map_sql(&err))?;
        Ok(TokenId::from_raw(id))
    }

    /// Reads one token row.
    pub fn api_token(&self, id: TokenId) -> Result<Option<ApiTokenRow>, DbError> {
        select_api_token(&self.conn, id)
    }

    /// Appends an audit row.
    pub fn insert_audit(&self, audit: NewAudit<'_>) -> Result<i64, DbError> {
        require_text(audit.action, 1, 64)?;
        require_text(audit.result, 1, 64)?;
        optional_text(audit.target, 256)?;
        if audit.hmac.len() != HMAC_LEN
            || audit.prev_hmac.is_some_and(|bytes| bytes.len() != HMAC_LEN)
        {
            return Err(DbError::Invalid);
        }
        self.conn
            .query_row(
                "INSERT INTO audit_log (
                    ts, actor_token_id, action, target, result, prev_hmac, hmac
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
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
            .map_err(|err| map_sql(&err))
    }

    /// Reads one audit row.
    pub fn audit(&self, id: i64) -> Result<Option<AuditLogRow>, DbError> {
        self.conn
            .query_row(
                "SELECT id, ts, actor_token_id, action, target, result, prev_hmac, hmac
                 FROM audit_log WHERE id = ?1",
                params![id],
                |row| {
                    let actor: Option<i64> = row.get(2)?;
                    Ok(AuditLogRow {
                        id: row.get(0)?,
                        ts: row.get(1)?,
                        actor_token_id: actor.map(TokenId::from_raw),
                        action: row.get(3)?,
                        target: row.get(4)?,
                        result: row.get(5)?,
                        prev_hmac: row.get(6)?,
                        hmac: row.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(|_| DbError::Operation)
    }

    /// Records a forget request. Completion is a later write.
    pub fn insert_forget_request(
        &self,
        from_ts: i64,
        to_ts: i64,
        requested_at: i64,
    ) -> Result<i64, DbError> {
        if from_ts > to_ts {
            return Err(DbError::Invalid);
        }
        self.conn
            .query_row(
                "INSERT INTO forget_requests (from_ts, to_ts, requested_at)
                 VALUES (?1, ?2, ?3) RETURNING id",
                params![from_ts, to_ts, requested_at],
                |row| row.get(0),
            )
            .map_err(|err| map_sql(&err))
    }

    /// Reads one forget request.
    pub fn forget_request(&self, id: i64) -> Result<Option<ForgetRequestRow>, DbError> {
        self.conn
            .query_row(
                "SELECT id, from_ts, to_ts, requested_at, completed_at
                 FROM forget_requests WHERE id = ?1",
                params![id],
                |row| {
                    Ok(ForgetRequestRow {
                        id: row.get(0)?,
                        from_ts: row.get(1)?,
                        to_ts: row.get(2)?,
                        requested_at: row.get(3)?,
                        completed_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(|_| DbError::Operation)
    }

    fn pragma_is_ok(&self, sql: &str) -> Result<(), DbError> {
        let mut stmt = self.conn.prepare(sql).map_err(|_| DbError::Operation)?;
        let mut rows = stmt.query([]).map_err(|_| DbError::Operation)?;
        let mut saw_ok = false;
        while let Some(row) = rows.next().map_err(|_| DbError::Operation)? {
            let value: String = row.get(0).map_err(|_| DbError::Operation)?;
            if value == "ok" {
                saw_ok = true;
            } else {
                return Err(DbError::Integrity);
            }
        }
        if saw_ok {
            Ok(())
        } else {
            Err(DbError::Integrity)
        }
    }

    fn pragma_text(&self, sql: &str) -> Result<String, DbError> {
        self.conn.query_row(sql, [], |row| row.get(0)).map_err(|_| DbError::Operation)
    }

    fn pragma_i64(&self, sql: &str) -> Result<i64, DbError> {
        self.conn.query_row(sql, [], integer_cell).map_err(|_| DbError::Operation)
    }
}

fn read_app(row: &rusqlite::Row<'_>) -> rusqlite::Result<AppRow> {
    Ok(AppRow {
        id: AppId::from_raw(row.get(0)?),
        bundle_id: row.get(1)?,
        display_name: row.get(2)?,
    })
}

fn read_segment(row: &rusqlite::Row<'_>) -> rusqlite::Result<SegmentRow> {
    Ok(SegmentRow {
        id: SegmentId::from_raw(row.get(0)?),
        started_at: row.get(1)?,
        ended_at: row.get(2)?,
        key_id: row.get(3)?,
        shredded_at: row.get(4)?,
    })
}

struct FrameParts {
    id: i64,
    ts: i64,
    segment_id: i64,
    monitor_id: i64,
    app_id: i64,
    window_title: Option<String>,
    url: Option<String>,
    media_path: Option<String>,
    phash: Option<Vec<u8>>,
    text_source: String,
    redaction_count: i64,
}

fn read_frame(row: &rusqlite::Row<'_>) -> rusqlite::Result<FrameParts> {
    Ok(FrameParts {
        id: row.get(0)?,
        ts: row.get(1)?,
        segment_id: row.get(2)?,
        monitor_id: row.get(3)?,
        app_id: row.get(4)?,
        window_title: row.get(5)?,
        url: row.get(6)?,
        media_path: row.get(7)?,
        phash: row.get(8)?,
        text_source: row.get(9)?,
        redaction_count: row.get(10)?,
    })
}

fn finish_frame(parts: FrameParts) -> Result<FrameRow, DbError> {
    Ok(FrameRow {
        id: FrameId::from_raw(parts.id),
        ts: parts.ts,
        segment_id: SegmentId::from_raw(parts.segment_id),
        monitor_id: parts.monitor_id,
        app_id: AppId::from_raw(parts.app_id),
        window_title: parts.window_title,
        url: parts.url,
        media_path: parts.media_path,
        phash: parts.phash,
        text_source: TextSource::parse(&parts.text_source)?,
        redaction_count: parts.redaction_count,
    })
}

fn collect_rows<T, I>(rows: I) -> Result<Vec<T>, DbError>
where
    I: Iterator<Item = rusqlite::Result<T>>,
{
    rows.collect::<Result<Vec<_>, _>>().map_err(|_| DbError::Operation)
}

pub(crate) fn require_text(value: &str, min: usize, max: usize) -> Result<(), DbError> {
    if value.contains('\0') || value.len() < min || value.len() > max {
        return Err(DbError::Invalid);
    }
    Ok(())
}

pub(crate) fn optional_text(value: Option<&str>, max: usize) -> Result<(), DbError> {
    if let Some(value) = value {
        require_text(value, 0, max)?;
    }
    Ok(())
}

fn integer_cell(row: &rusqlite::Row<'_>) -> rusqlite::Result<i64> {
    if let Ok(value) = row.get::<_, i64>(0) {
        return Ok(value);
    }
    let text: String = row.get(0)?;
    let trimmed = text.trim();
    if let Ok(value) = trimmed.parse::<i64>() {
        return Ok(value);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "on" => Ok(1),
        "off" => Ok(0),
        _ => {
            Err(rusqlite::Error::InvalidColumnType(0, "pragma".into(), rusqlite::types::Type::Text))
        }
    }
}

fn map_sql(err: &rusqlite::Error) -> DbError {
    match err {
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            DbError::Constraint
        }
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) =>
        {
            DbError::WrongKeyOrCorrupt
        }
        _ => DbError::Operation,
    }
}
