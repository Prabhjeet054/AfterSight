//! What the lens host API reads and writes (P2-17, ADR 0050): a lens's
//! encrypted storage, its seen-set (`lens_received`), its suggestions, the
//! lens-scoped reads, and the sweep that keeps lens storage in step with
//! forget, shred and retention.
//!
//! Values arrive here already sealed with the lens key; this module never
//! sees a plaintext storage value. Text it returns is stored (scrubbed) DB
//! text; the lens host bounds it and marks it untrusted.

use std::sync::Arc;

use rusqlite::functions::FunctionFlags;
use rusqlite::{named_params, params, params_from_iter, Connection, OptionalExtension};

use crate::error::{statement_error, DbError, StatementError};

/// Most `lens_received` rows kept per lens; the oldest go first.
pub const LENS_RECEIVED_MAX: u64 = 200_000;

/// Longest `lens_storage.key`, bytes (the table's CHECK).
pub const LENS_STORAGE_KEY_MAX: usize = 256;

/// Largest sealed `lens_storage.value` accepted, bytes.
pub const LENS_STORAGE_BLOB_MAX: usize = 64 * 1024 + 64;

/// Longest `source_refs` / `citations` JSON accepted, bytes.
const REFS_JSON_MAX: usize = 4 * 1024;

/// Most ids one lookup takes.
pub const LENS_LOOKUP_MAX: usize = 512;

/// A source code `c` (`F12`) whose record no longer exists.
macro_rules! code_gone {
    () => {
        "(
       (substr(c, 1, 1) = 'F' AND NOT EXISTS
            (SELECT 1 FROM frames WHERE frames.id = CAST(substr(c, 2) AS INTEGER)))
    OR (substr(c, 1, 1) = 'T' AND NOT EXISTS
            (SELECT 1 FROM transcripts WHERE transcripts.id = CAST(substr(c, 2) AS INTEGER)))
    OR (substr(c, 1, 1) = 'N' AND NOT EXISTS
            (SELECT 1 FROM entities WHERE entities.id = CAST(substr(c, 2) AS INTEGER)))
    OR (substr(c, 1, 1) = 'E' AND NOT EXISTS
            (SELECT 1 FROM episodes WHERE episodes.id = CAST(substr(c, 2) AS INTEGER))))"
    };
}

/// True when transcript `t` (with its chunk `c` and meeting `mt` joined) is
/// from an excluded app's call. Retention deletes audio before transcripts
/// and the link to the meeting goes with it, so then the meetings at that
/// time decide; with none there, nothing says where it was heard, and it is
/// hidden.
macro_rules! transcript_hidden {
    () => {
        "(CASE WHEN c.id IS NOT NULL THEN lens_app_hidden(mt.app_bundle_id)
               ELSE NOT EXISTS (SELECT 1 FROM meetings AS x
                                 WHERE x.started_at <= t.end_ts
                                   AND (x.ended_at IS NULL OR x.ended_at >= t.start_ts))
                 OR EXISTS (SELECT 1 FROM meetings AS x
                             WHERE x.started_at <= t.end_ts
                               AND (x.ended_at IS NULL OR x.ended_at >= t.start_ts)
                               AND lens_app_hidden(x.app_bundle_id)) END)"
    };
}

/// The mentions `m` of an entity that a lens may know about: from a frame
/// outside every excluded app and page, or, with `:audio`, from a transcript
/// outside every excluded app's meetings. An entity is visible through these
/// only. One with none (its sources are excluded, or gone) is hidden, because
/// nothing says where its name came from.
macro_rules! visible_mentions {
    ($entity:literal) => {
        concat!(
            " FROM entity_mentions AS m
              LEFT JOIN frames AS f ON m.source = 'frame' AND f.id = m.source_id
              LEFT JOIN apps AS fa ON fa.id = f.app_id
              LEFT JOIN transcripts AS t ON m.source = 'transcript' AND t.id = m.source_id
              LEFT JOIN audio_chunks AS c ON c.id = t.chunk_id
              LEFT JOIN meetings AS mt ON mt.id = c.meeting_id
             WHERE m.entity_id = ",
            $entity,
            " AND ((f.id IS NOT NULL AND NOT lens_app_hidden(fa.bundle_id)
                                     AND NOT lens_url_hidden(f.url))
                OR (t.id IS NOT NULL AND :audio AND NOT ",
            transcript_hidden!(),
            "))"
        )
    };
}

/// Every record the codes in `refs` cite still exists. A lens that was
/// running during a forget still holds ids of what was deleted; the sweep has
/// passed, so a row citing them would outlive the forget.
fn sources_exist(conn: &Connection, refs: &str) -> Result<bool, StatementError> {
    conn.query_row(
        concat!(
            "SELECT NOT EXISTS (
                 SELECT 1 FROM (SELECT value AS c FROM json_each(?1)) WHERE ",
            code_gone!(),
            ")"
        ),
        params![refs],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

fn constraint() -> StatementError {
    StatementError::Db(DbError::Constraint)
}

fn to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// `F`, `T`, `N` or `E`.
fn kind_ok(kind: &str) -> bool {
    matches!(kind, "F" | "T" | "N" | "E")
}

/// A JSON array of source codes such as `["F12","T3"]`, exactly as the host
/// writes it: no spaces, each code a kind letter and a decimal id.
fn refs_json_ok(json: &str) -> bool {
    let Some(inner) = json.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) else {
        return false;
    };
    if json.len() > REFS_JSON_MAX {
        return false;
    }
    if inner.is_empty() {
        return true;
    }
    inner.split(',').all(|code| {
        let Some(code) = code.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) else {
            return false;
        };
        let (kind, id) = code.split_at(code.len().min(1));
        kind_ok(kind) && !id.is_empty() && id.len() <= 20 && id.parse::<i64>().is_ok()
    })
}

// ---------------------------------------------------------------- storage

/// One sealed storage value to write.
#[derive(Clone, PartialEq, Eq)]
pub struct LensStorageWrite {
    /// `lenses.id`.
    pub lens_id: i64,
    /// 1 to 256 bytes.
    pub key: String,
    /// The value, sealed with the lens key (`aftersight_crypto::seal_lens_value`).
    pub sealed: Vec<u8>,
    /// JSON array of source codes (`"F12"`, `"T3"`, `"N7"`, `"E9"`).
    pub source_refs_json: String,
    /// Unix milliseconds.
    pub updated_at: i64,
}

impl std::fmt::Debug for LensStorageWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LensStorageWrite")
            .field("lens_id", &self.lens_id)
            .field("bytes", &self.sealed.len())
            .finish_non_exhaustive()
    }
}

pub(crate) fn storage_put(
    conn: &Connection,
    write: &LensStorageWrite,
) -> Result<(), StatementError> {
    if write.key.is_empty()
        || write.key.len() > LENS_STORAGE_KEY_MAX
        || write.sealed.len() > LENS_STORAGE_BLOB_MAX
        || !refs_json_ok(&write.source_refs_json)
        || !sources_exist(conn, &write.source_refs_json)?
    {
        return Err(constraint());
    }
    conn.execute(
        "INSERT INTO lens_storage (lens_id, key, value, source_refs, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (lens_id, key) DO UPDATE SET
             value = excluded.value,
             source_refs = excluded.source_refs,
             updated_at = excluded.updated_at",
        params![write.lens_id, write.key, write.sealed, write.source_refs_json, write.updated_at],
    )
    .map_err(|err| statement_error(&err))?;
    Ok(())
}

pub(crate) fn storage_delete(
    conn: &Connection,
    lens_id: i64,
    key: &str,
) -> Result<bool, StatementError> {
    let changed = conn
        .execute("DELETE FROM lens_storage WHERE lens_id = ?1 AND key = ?2", params![lens_id, key])
        .map_err(|err| statement_error(&err))?;
    Ok(changed > 0)
}

pub(crate) fn storage_get(
    conn: &Connection,
    lens_id: i64,
    key: &str,
) -> Result<Option<Vec<u8>>, StatementError> {
    conn.query_row(
        "SELECT value FROM lens_storage WHERE lens_id = ?1 AND key = ?2",
        params![lens_id, key],
        |row| row.get(0),
    )
    .optional()
    .map_err(|err| statement_error(&err))
}

pub(crate) fn storage_usage(conn: &Connection, lens_id: i64) -> Result<u64, StatementError> {
    conn.query_row(
        "SELECT COALESCE(sum(length(CAST(key AS BLOB)) + length(value)), 0)
           FROM lens_storage WHERE lens_id = ?1",
        params![lens_id],
        |row| row.get::<_, i64>(0),
    )
    .map(to_u64)
    .map_err(|err| statement_error(&err))
}

pub(crate) fn storage_entry_len(
    conn: &Connection,
    lens_id: i64,
    key: &str,
) -> Result<Option<u64>, StatementError> {
    conn.query_row(
        "SELECT length(CAST(key AS BLOB)) + length(value)
           FROM lens_storage WHERE lens_id = ?1 AND key = ?2",
        params![lens_id, key],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|len| len.map(to_u64))
    .map_err(|err| statement_error(&err))
}

pub(crate) fn storage_list(
    conn: &Connection,
    lens_id: i64,
    prefix: &str,
    limit: usize,
) -> Result<Vec<String>, StatementError> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn
        .prepare(
            "SELECT key FROM lens_storage
              WHERE lens_id = ?1 AND substr(key, 1, length(?2)) = ?2
              ORDER BY key LIMIT ?3",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![lens_id, prefix, limit], |row| row.get(0))
        .map_err(|err| statement_error(&err))?
        .collect::<rusqlite::Result<Vec<String>>>()
        .map_err(|err| statement_error(&err));
    rows
}

/// A storage row's metadata, for tests and the forget report. Never the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensStorageMeta {
    /// The key.
    pub key: String,
    /// JSON array of source codes.
    pub source_refs_json: String,
    /// Unix milliseconds.
    pub updated_at: i64,
}

pub(crate) fn storage_meta(
    conn: &Connection,
    lens_id: i64,
) -> Result<Vec<LensStorageMeta>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT key, source_refs, updated_at FROM lens_storage
              WHERE lens_id = ?1 ORDER BY key",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![lens_id], |row| {
            Ok(LensStorageMeta {
                key: row.get(0)?,
                source_refs_json: row.get(1)?,
                updated_at: row.get(2)?,
            })
        })
        .map_err(|err| statement_error(&err))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| statement_error(&err));
    rows
}

// ------------------------------------------------------------- seen-set

pub(crate) fn record_received(
    conn: &Connection,
    lens_id: i64,
    sources: &[(String, i64)],
    at: i64,
) -> Result<(), StatementError> {
    if sources.iter().any(|(kind, _)| !kind_ok(kind)) {
        return Err(constraint());
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO lens_received (lens_id, kind, source_id, received_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (lens_id, kind, source_id) DO UPDATE SET received_at = excluded.received_at",
            )
            .map_err(|err| statement_error(&err))?;
        for (kind, id) in sources {
            stmt.execute(params![lens_id, kind, id, at]).map_err(|err| statement_error(&err))?;
        }
    }
    let count: i64 = tx
        .query_row(
            "SELECT count(*) FROM lens_received WHERE lens_id = ?1",
            params![lens_id],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    let over = to_u64(count).saturating_sub(LENS_RECEIVED_MAX);
    if over > 0 {
        tx.execute(
            "DELETE FROM lens_received
              WHERE (lens_id, kind, source_id) IN (
                  SELECT lens_id, kind, source_id FROM lens_received WHERE lens_id = ?1
                   ORDER BY received_at, kind, source_id LIMIT ?2)",
            params![lens_id, i64::try_from(over).unwrap_or(i64::MAX)],
        )
        .map_err(|err| statement_error(&err))?;
    }
    tx.commit().map_err(|err| statement_error(&err))
}

pub(crate) fn was_received(
    conn: &Connection,
    lens_id: i64,
    kind: &str,
    id: i64,
) -> Result<bool, StatementError> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM lens_received
                         WHERE lens_id = ?1 AND kind = ?2 AND source_id = ?3)",
        params![lens_id, kind, id],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

// ------------------------------------------------------------ suggestions

/// A lens suggestion, already scrubbed, made inert and labelled by the host.
#[derive(Clone, PartialEq, Eq)]
pub struct LensSuggestionWrite {
    /// `lenses.id`.
    pub lens_id: i64,
    /// Plain text.
    pub title: String,
    /// Plain text, ending with the host's "from <lens name>" label.
    pub body: String,
    /// JSON array of source codes.
    pub citations_json: String,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Unix milliseconds.
    pub expires_at: i64,
    /// Most suggestions this lens may add in the 24 hours before `created_at`.
    pub per_day: u32,
}

impl std::fmt::Debug for LensSuggestionWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LensSuggestionWrite")
            .field("lens_id", &self.lens_id)
            .finish_non_exhaustive()
    }
}

const DAY_MS: i64 = 86_400_000;

/// `suggestions.source` for a lens: `lens:<id>`.
fn lens_source(lens_id: i64) -> String {
    ["lens:", &lens_id.to_string()].concat()
}

/// Longest suggestion title or body stored, bytes.
pub const LENS_SUGGESTION_TEXT_MAX: usize = 8 * 1024;

pub(crate) fn insert_lens_suggestion(
    conn: &Connection,
    write: &LensSuggestionWrite,
) -> Result<Option<i64>, StatementError> {
    if write.title.is_empty()
        || write.title.len() > LENS_SUGGESTION_TEXT_MAX
        || write.body.len() > LENS_SUGGESTION_TEXT_MAX
        || !refs_json_ok(&write.citations_json)
        || write.expires_at < write.created_at
        || !sources_exist(conn, &write.citations_json)?
    {
        return Err(constraint());
    }
    let source = lens_source(write.lens_id);
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let recent: i64 = tx
        .query_row(
            "SELECT count(*) FROM suggestions WHERE source = ?1 AND created_at > ?2",
            params![source, write.created_at.saturating_sub(DAY_MS)],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    if to_u64(recent) >= u64::from(write.per_day) {
        return Ok(None);
    }
    let id: i64 = tx
        .query_row(
            "INSERT INTO suggestions (kind, created_at, expires_at, title, body, citations, source)
             VALUES ('lens', ?1, ?2, ?3, ?4, ?5, ?6)
             RETURNING id",
            params![
                write.created_at,
                write.expires_at,
                write.title,
                write.body,
                write.citations_json,
                source
            ],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(Some(id))
}

/// One stored lens suggestion, for the host tests and the API.
#[derive(Clone, PartialEq, Eq)]
pub struct LensSuggestionRow {
    /// `suggestions.id`.
    pub id: i64,
    /// Title.
    pub title: String,
    /// Body.
    pub body: String,
    /// JSON array of source codes.
    pub citations_json: String,
    /// `lens:<id>`.
    pub source: String,
}

impl std::fmt::Debug for LensSuggestionRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("LensSuggestionRow").field("id", &self.id).finish_non_exhaustive()
    }
}

pub(crate) fn lens_suggestions(
    conn: &Connection,
    lens_id: i64,
) -> Result<Vec<LensSuggestionRow>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, title, body, citations, source FROM suggestions
              WHERE source = ?1 ORDER BY id",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![lens_source(lens_id)], |row| {
            Ok(LensSuggestionRow {
                id: row.get(0)?,
                title: row.get(1)?,
                body: row.get(2)?,
                citations_json: row.get(3)?,
                source: row.get(4)?,
            })
        })
        .map_err(|err| statement_error(&err))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| statement_error(&err));
    rows
}

// ---------------------------------------------------------- scoped reads

/// Where a frame came from, for the host's exclusion checks.
#[derive(Clone, PartialEq, Eq)]
pub struct LensFrameMeta {
    /// `frames.id`.
    pub id: i64,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// App bundle id.
    pub bundle_id: String,
    /// App display name.
    pub app: String,
    /// Scrubbed URL, when the frame was a browser.
    pub url: Option<String>,
}

impl std::fmt::Debug for LensFrameMeta {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("LensFrameMeta").field("id", &self.id).finish_non_exhaustive()
    }
}

/// `head` followed by `n` bound placeholders and `)`. Only `?` and commas
/// are added: values are always bound.
fn in_list(head: &str, n: usize) -> String {
    let mut out = String::with_capacity(head.len() + n * 2 + 1);
    out.push_str(head);
    for i in 0..n {
        if i > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out.push(')');
    out
}

pub(crate) fn frame_meta(
    conn: &Connection,
    ids: &[i64],
) -> Result<Vec<LensFrameMeta>, StatementError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    if ids.len() > LENS_LOOKUP_MAX {
        return Err(StatementError::Db(DbError::Invalid));
    }
    let sql = in_list(
        "SELECT frames.id, frames.ts, apps.bundle_id, apps.display_name, frames.url
           FROM frames JOIN apps ON apps.id = frames.app_id
          WHERE frames.id IN (",
        ids.len(),
    );
    let mut stmt = conn.prepare(&sql).map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params_from_iter(ids.iter()), |row| {
            Ok(LensFrameMeta {
                id: row.get(0)?,
                ts: row.get(1)?,
                bundle_id: row.get(2)?,
                app: row.get(3)?,
                url: row.get(4)?,
            })
        })
        .map_err(|err| statement_error(&err))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| statement_error(&err));
    rows
}

pub(crate) fn frame_text(conn: &Connection, id: i64) -> Result<Option<String>, StatementError> {
    conn.query_row("SELECT text FROM frame_text WHERE frame_id = ?1", params![id], |row| row.get(0))
        .optional()
        .map_err(|err| statement_error(&err))
}

/// The meeting each transcript segment was heard in, with its app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensSegmentMeeting {
    /// `transcripts.id`.
    pub segment_id: i64,
    /// Start, Unix milliseconds.
    pub start_ts: i64,
    /// `meetings.id`, when it was heard in one.
    pub meeting_id: Option<i64>,
    /// The meeting's app bundle id.
    pub app_bundle_id: Option<String>,
    /// From an excluded app's call, or from no known source.
    pub hidden: bool,
}

pub(crate) fn segment_meetings(
    conn: &Connection,
    ids: &[i64],
    exclusions: &LensExclusions,
) -> Result<Vec<LensSegmentMeeting>, StatementError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    if ids.len() > LENS_LOOKUP_MAX {
        return Err(StatementError::Db(DbError::Invalid));
    }
    exclusions.register(conn)?;
    let sql = in_list(
        concat!(
            "SELECT t.id, t.start_ts, c.meeting_id, mt.app_bundle_id, ",
            transcript_hidden!(),
            " FROM transcripts AS t
           LEFT JOIN audio_chunks AS c ON c.id = t.chunk_id
           LEFT JOIN meetings AS mt ON mt.id = c.meeting_id
          WHERE t.id IN ("
        ),
        ids.len(),
    );
    let mut stmt = conn.prepare(&sql).map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params_from_iter(ids.iter()), |row| {
            Ok(LensSegmentMeeting {
                segment_id: row.get(0)?,
                start_ts: row.get(1)?,
                meeting_id: row.get(2)?,
                app_bundle_id: row.get(3)?,
                hidden: row.get(4)?,
            })
        })
        .map_err(|err| statement_error(&err))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| statement_error(&err));
    rows
}

/// What a lens may see of the entity store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensEntityQuery {
    /// Non-person kinds (`read:memory`).
    pub non_person: bool,
    /// Person entities (`read:people`).
    pub people: bool,
    /// Entities known only from audio (`read:audio`).
    pub audio: bool,
    /// One kind only.
    pub kind: Option<String>,
    /// Canonical name starts with this (case-insensitive, ASCII).
    pub name_prefix: Option<String>,
    /// 1 through 50.
    pub limit: u32,
}

/// One entity as a lens may see it.
#[derive(Clone, PartialEq, Eq)]
pub struct LensEntityRow {
    /// `entities.id`.
    pub id: i64,
    /// Kind.
    pub kind: String,
    /// Canonical name.
    pub name: String,
    /// Unix milliseconds.
    pub first_seen: i64,
    /// Unix milliseconds.
    pub last_seen: i64,
    /// Mentions.
    pub mentions: u64,
}

impl std::fmt::Debug for LensEntityRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("LensEntityRow").field("id", &self.id).finish_non_exhaustive()
    }
}

fn like_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 1);
    for ch in text.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

/// Apps and pages whose content no lens may see, decided by the lens host.
#[derive(Clone)]
pub struct LensExclusions {
    /// True for an excluded app's bundle id.
    pub app: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// True for an excluded page's URL.
    pub url: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

impl std::fmt::Debug for LensExclusions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LensExclusions")
    }
}

impl LensExclusions {
    /// Makes the rules callable from SQL on this connection as
    /// `lens_app_hidden` and `lens_url_hidden`, replacing earlier ones.
    fn register(&self, conn: &Connection) -> Result<(), StatementError> {
        for (name, rule) in [("lens_app_hidden", &self.app), ("lens_url_hidden", &self.url)] {
            let rule = Arc::clone(rule);
            conn.create_scalar_function(
                name,
                1,
                FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY,
                move |ctx| Ok(ctx.get::<Option<String>>(0)?.is_some_and(|text| rule(&text))),
            )
            .map_err(|err| statement_error(&err))?;
        }
        Ok(())
    }
}

pub(crate) fn entities(
    conn: &Connection,
    query: &LensEntityQuery,
    exclusions: &LensExclusions,
) -> Result<Vec<LensEntityRow>, StatementError> {
    if !query.non_person && !query.people {
        return Ok(Vec::new());
    }
    exclusions.register(conn)?;
    let limit = i64::from(query.limit.clamp(1, 50));
    let prefix = query.name_prefix.as_deref().map(like_escape);
    // Counts and dates come from the visible mentions too: the stored totals
    // would show activity in excluded apps. They are computed for the page
    // only, so a long entity list costs one probe per entity.
    let mut stmt = conn
        .prepare(concat!(
            "SELECT e.id, e.kind, e.canonical_name,
                    (SELECT min(m.ts)",
            visible_mentions!("e.id"),
            "), (SELECT max(m.ts)",
            visible_mentions!("e.id"),
            "), (SELECT count(*)",
            visible_mentions!("e.id"),
            ")
               FROM (SELECT id, kind, canonical_name FROM entities
                      WHERE hidden = 0
                        AND ((kind = 'person' AND :people) OR (kind <> 'person' AND :non_person))
                        AND (:kind IS NULL OR kind = :kind)
                        AND (:prefix IS NULL OR canonical_name LIKE :prefix ESCAPE '\\')
                        AND EXISTS (SELECT 1",
            visible_mentions!("entities.id"),
            ")
                      ORDER BY last_seen DESC, id DESC
                      LIMIT :limit) AS e"
        ))
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(
            named_params! {
                ":people": query.people,
                ":non_person": query.non_person,
                ":audio": query.audio,
                ":kind": query.kind,
                ":prefix": prefix,
                ":limit": limit,
            },
            |row| {
                Ok(LensEntityRow {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    name: row.get(2)?,
                    first_seen: row.get(3)?,
                    last_seen: row.get(4)?,
                    mentions: to_u64(row.get(5)?),
                })
            },
        )
        .map_err(|err| statement_error(&err))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| statement_error(&err));
    let mut rows = rows?;
    rows.sort_by_key(|row| std::cmp::Reverse((row.last_seen, row.id)));
    Ok(rows)
}

/// One episode as a lens may see it.
#[derive(Clone, PartialEq, Eq)]
pub struct LensEpisodeRow {
    /// `episodes.id`.
    pub id: i64,
    /// Unix milliseconds.
    pub started_at: i64,
    /// Unix milliseconds.
    pub ended_at: i64,
    /// Template title over scrubbed text.
    pub title: String,
    /// The primary app's bundle id and display name.
    pub app: Option<(String, String)>,
    /// The meeting it overlaps, if any.
    pub meeting_id: Option<i64>,
}

impl std::fmt::Debug for LensEpisodeRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("LensEpisodeRow").field("id", &self.id).finish_non_exhaustive()
    }
}

pub(crate) fn episodes(
    conn: &Connection,
    from: i64,
    to: i64,
    audio: bool,
    exclusions: &LensExclusions,
    limit: u32,
) -> Result<Vec<LensEpisodeRow>, StatementError> {
    exclusions.register(conn)?;
    let limit = i64::from(limit.clamp(1, 200));
    // The title may name the project, so an episode needs its project visible.
    let mut stmt = conn
        .prepare(concat!(
            "SELECT e.id, e.started_at, e.ended_at, e.title, a.bundle_id, a.display_name,
                    e.meeting_id
               FROM episodes AS e LEFT JOIN apps AS a ON a.id = e.primary_app_id
              WHERE e.ended_at >= :from AND e.started_at < :to
                AND (e.meeting_id IS NULL OR (:audio AND NOT lens_app_hidden(
                    (SELECT app_bundle_id FROM meetings WHERE id = e.meeting_id))))
                AND NOT lens_app_hidden(a.bundle_id)
                AND (e.project_entity_id IS NULL OR EXISTS (SELECT 1",
            visible_mentions!("e.project_entity_id"),
            "))
              ORDER BY e.started_at DESC, e.id DESC
              LIMIT :limit"
        ))
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(
            named_params! {":from": from, ":to": to, ":audio": audio, ":limit": limit},
            |row| {
                let bundle: Option<String> = row.get(4)?;
                let name: Option<String> = row.get(5)?;
                Ok(LensEpisodeRow {
                    id: row.get(0)?,
                    started_at: row.get(1)?,
                    ended_at: row.get(2)?,
                    title: row.get(3)?,
                    app: bundle.zip(name),
                    meeting_id: row.get(6)?,
                })
            },
        )
        .map_err(|err| statement_error(&err))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| statement_error(&err));
    rows
}

// ------------------------------------------------------------------ sweep

/// What one sweep removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LensSweep {
    /// `lens_storage` rows deleted because a record they cite is gone.
    pub tagged: u64,
    /// Untagged `lens_storage` rows deleted because the forgotten range
    /// covers their `updated_at`.
    pub untagged: u64,
    /// `lens_received` rows whose record is gone.
    pub received: u64,
    /// `suggestions` rows, from lenses or the engine, that cite a record that
    /// is gone.
    pub suggestions: u64,
}

/// Deletes lens storage and suggestions (ADR 0054: derived data) that cite
/// records that no longer exist, and, for
/// a user's forget of `[from, to]` (inclusive, like the frame delete), every
/// untagged value whose `updated_at` it covers. Shred and retention pass
/// `None`: they delete by age, not by what the user asked to forget, and an
/// untagged value cannot be tied to an hour.
pub(crate) fn sweep(
    conn: &Connection,
    forgotten: Option<(i64, i64)>,
) -> Result<LensSweep, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let tagged = tx
        .execute(
            concat!(
                "DELETE FROM lens_storage WHERE EXISTS (
                     SELECT 1 FROM (SELECT value AS c FROM json_each(lens_storage.source_refs))
                      WHERE ",
                code_gone!(),
                ")"
            ),
            [],
        )
        .map_err(|err| statement_error(&err))?;
    let untagged = match forgotten {
        Some((from, to)) => tx
            .execute(
                "DELETE FROM lens_storage
                  WHERE json_array_length(source_refs) = 0
                    AND updated_at >= ?1 AND updated_at <= ?2",
                params![from, to],
            )
            .map_err(|err| statement_error(&err))?,
        None => 0,
    };
    let received = tx
        .execute(
            concat!(
                "DELETE FROM lens_received WHERE EXISTS (
                     SELECT 1 FROM (SELECT lens_received.kind || lens_received.source_id AS c)
                      WHERE ",
                code_gone!(),
                ")"
            ),
            [],
        )
        .map_err(|err| statement_error(&err))?;
    let suggestions = tx
        .execute(
            concat!(
                "DELETE FROM suggestions WHERE EXISTS (
                     SELECT 1 FROM (SELECT value AS c FROM json_each(suggestions.citations))
                      WHERE ",
                code_gone!(),
                ")"
            ),
            [],
        )
        .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(LensSweep {
        tagged: u64::try_from(tagged).unwrap_or(u64::MAX),
        untagged: u64::try_from(untagged).unwrap_or(u64::MAX),
        received: u64::try_from(received).unwrap_or(u64::MAX),
        suggestions: u64::try_from(suggestions).unwrap_or(u64::MAX),
    })
}
