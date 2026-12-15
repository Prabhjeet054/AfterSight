//! Full-text search. User text is quoted before it is bound to `MATCH`.
//!
//! Scrubbing runs before a frame is inserted, so the index stores the label
//! `[REDACTED:APIKEY]` and not the secret that label replaced. Searching for the
//! label finds the frame. Searching for the removed secret does not. That is the
//! ADR 0006 choice: the secret is gone from the database, and the label is
//! ordinary searchable text.

use std::time::Duration;

use aftersight_core::FrameId;
use rusqlite::{params, Connection};

use crate::error::{statement_error, DbError};
use crate::reader::DbReader;
use crate::store::require_text;

/// Deadline for one search when the caller does not set one.
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_CHARS: usize = 512;
const MAX_TERMS: usize = 32;
const MAX_LIMIT: i64 = 200;
const PREVIEW_TOKENS: usize = 32;
const APP_LOOKUP: &str =
    "SELECT id FROM apps WHERE bundle_id = ?1 OR display_name = ?1 ORDER BY id";

const TIMELINE: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       substr(COALESCE(frame_text.text, ''), 1, 500)
FROM frames
JOIN apps ON apps.id = frames.app_id
LEFT JOIN frame_text ON frame_text.frame_id = frames.id
WHERE frames.ts >= ?1 AND frames.ts <= ?2
ORDER BY frames.ts DESC, frames.id DESC
LIMIT ?3
";

const TIMELINE_CURSOR: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       substr(COALESCE(frame_text.text, ''), 1, 500)
FROM frames
JOIN apps ON apps.id = frames.app_id
LEFT JOIN frame_text ON frame_text.frame_id = frames.id
WHERE frames.ts >= ?1 AND frames.ts <= ?2
  AND (frames.ts < ?3 OR (frames.ts = ?3 AND frames.id < ?4))
ORDER BY frames.ts DESC, frames.id DESC
LIMIT ?5
";

const TIMELINE_APP: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       substr(COALESCE(frame_text.text, ''), 1, 500)
FROM frames
JOIN apps ON apps.id = frames.app_id
LEFT JOIN frame_text ON frame_text.frame_id = frames.id
WHERE frames.app_id = ?1 AND frames.ts >= ?2 AND frames.ts <= ?3
ORDER BY frames.ts DESC, frames.id DESC
LIMIT ?4
";

const TIMELINE_APP_CURSOR: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       substr(COALESCE(frame_text.text, ''), 1, 500)
FROM frames
JOIN apps ON apps.id = frames.app_id
LEFT JOIN frame_text ON frame_text.frame_id = frames.id
WHERE frames.app_id = ?1 AND frames.ts >= ?2 AND frames.ts <= ?3
  AND (frames.ts < ?4 OR (frames.ts = ?4 AND frames.id < ?5))
ORDER BY frames.ts DESC, frames.id DESC
LIMIT ?6
";

const TIMELINE_APPS: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       substr(COALESCE(frame_text.text, ''), 1, 500)
FROM frames
JOIN apps ON apps.id = frames.app_id
LEFT JOIN frame_text ON frame_text.frame_id = frames.id
WHERE frames.ts >= ?1 AND frames.ts <= ?2
  AND frames.app_id IN (SELECT id FROM apps WHERE bundle_id = ?3 OR display_name = ?3)
ORDER BY frames.ts DESC, frames.id DESC
LIMIT ?4
";

const TIMELINE_APPS_CURSOR: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       substr(COALESCE(frame_text.text, ''), 1, 500)
FROM frames
JOIN apps ON apps.id = frames.app_id
LEFT JOIN frame_text ON frame_text.frame_id = frames.id
WHERE frames.ts >= ?1 AND frames.ts <= ?2
  AND frames.app_id IN (SELECT id FROM apps WHERE bundle_id = ?3 OR display_name = ?3)
  AND (frames.ts < ?4 OR (frames.ts = ?4 AND frames.id < ?5))
ORDER BY frames.ts DESC, frames.id DESC
LIMIT ?6
";

const MATCH: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       snippet(frame_text_fts, -1, '', '', '…', 32),
       bm25(frame_text_fts)
FROM frame_text_fts
JOIN frames ON frames.id = frame_text_fts.rowid
JOIN apps ON apps.id = frames.app_id
WHERE frame_text_fts MATCH ?1
  AND frames.ts >= ?2 AND frames.ts <= ?3
ORDER BY bm25(frame_text_fts), frames.id
LIMIT ?4
";

const MATCH_CURSOR: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       snippet(frame_text_fts, -1, '', '', '…', 32),
       bm25(frame_text_fts)
FROM frame_text_fts
JOIN frames ON frames.id = frame_text_fts.rowid
JOIN apps ON apps.id = frames.app_id
WHERE frame_text_fts MATCH ?1
  AND frames.ts >= ?2 AND frames.ts <= ?3
  AND (bm25(frame_text_fts) > ?4 OR (bm25(frame_text_fts) = ?4 AND frames.id > ?5))
ORDER BY bm25(frame_text_fts), frames.id
LIMIT ?6
";

const MATCH_APP: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       snippet(frame_text_fts, -1, '', '', '…', 32),
       bm25(frame_text_fts)
FROM frame_text_fts
JOIN frames ON frames.id = frame_text_fts.rowid
JOIN apps ON apps.id = frames.app_id
WHERE frame_text_fts MATCH ?1
  AND frames.app_id = ?2
  AND frames.ts >= ?3 AND frames.ts <= ?4
ORDER BY bm25(frame_text_fts), frames.id
LIMIT ?5
";

const MATCH_APP_CURSOR: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       snippet(frame_text_fts, -1, '', '', '…', 32),
       bm25(frame_text_fts)
FROM frame_text_fts
JOIN frames ON frames.id = frame_text_fts.rowid
JOIN apps ON apps.id = frames.app_id
WHERE frame_text_fts MATCH ?1
  AND frames.app_id = ?2
  AND frames.ts >= ?3 AND frames.ts <= ?4
  AND (bm25(frame_text_fts) > ?5 OR (bm25(frame_text_fts) = ?5 AND frames.id > ?6))
ORDER BY bm25(frame_text_fts), frames.id
LIMIT ?7
";

const MATCH_APPS: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       snippet(frame_text_fts, -1, '', '', '…', 32),
       bm25(frame_text_fts)
FROM frame_text_fts
JOIN frames ON frames.id = frame_text_fts.rowid
JOIN apps ON apps.id = frames.app_id
WHERE frame_text_fts MATCH ?1
  AND frames.ts >= ?2 AND frames.ts <= ?3
  AND frames.app_id IN (SELECT id FROM apps WHERE bundle_id = ?4 OR display_name = ?4)
ORDER BY bm25(frame_text_fts), frames.id
LIMIT ?5
";

const MATCH_APPS_CURSOR: &str = "
SELECT frames.id, frames.ts, apps.display_name, frames.window_title, apps.bundle_id,
       snippet(frame_text_fts, -1, '', '', '…', 32),
       bm25(frame_text_fts)
FROM frame_text_fts
JOIN frames ON frames.id = frame_text_fts.rowid
JOIN apps ON apps.id = frames.app_id
WHERE frame_text_fts MATCH ?1
  AND frames.ts >= ?2 AND frames.ts <= ?3
  AND frames.app_id IN (SELECT id FROM apps WHERE bundle_id = ?4 OR display_name = ?4)
  AND (bm25(frame_text_fts) > ?5 OR (bm25(frame_text_fts) = ?5 AND frames.id > ?6))
ORDER BY bm25(frame_text_fts), frames.id
LIMIT ?7
";

/// Where the next page starts.
///
/// Rank order is the full-text score, lower first. Time order is newest first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SearchCursor {
    /// Continue a full-text page. `rank` is the `bm25` value of the last hit.
    Rank {
        /// `bm25` score.
        rank: f64,
        /// Tie break.
        frame_id: FrameId,
    },
    /// Continue a timeline page.
    Time {
        /// Capture time of the last hit, Unix milliseconds.
        ts: i64,
        /// Tie break.
        frame_id: FrameId,
    },
}

/// One search result. [`Debug`] omits the app name, title, and snippet.
pub struct SearchHit {
    /// Frame row.
    pub frame_id: FrameId,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// App display name.
    pub app: String,
    /// App bundle id.
    pub bundle_id: String,
    /// Scrubbed window title.
    pub window_title: Option<String>,
    /// `snippet()` for a full-text hit, or the first 32 tokens of the text for a timeline hit.
    pub snippet: String,
    /// `bm25` score. Timeline hits use `0.0`. Lower is a closer match.
    pub rank: f64,
}

impl std::fmt::Debug for SearchHit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SearchHit")
            .field("frame_id", &self.frame_id)
            .field("ts", &self.ts)
            .field("rank", &self.rank)
            .finish_non_exhaustive()
    }
}

/// A page of hits and the cursor for the following page.
#[derive(Debug)]
pub struct SearchPage {
    /// This page, in rank order or newest-first time order.
    pub hits: Vec<SearchHit>,
    /// Present when another page may exist.
    pub next: Option<SearchCursor>,
}

/// A search or a timeline listing.
///
/// `q` empty lists frames in the time range. A non-empty `q` is parsed by the
/// sanitizer. The raw string is never bound to `MATCH`.
///
/// [`Debug`] prints the type name.
pub struct SearchQuery {
    /// User query. Empty means a timeline listing.
    pub q: String,
    /// Inclusive start, Unix milliseconds. Absent means no lower bound.
    pub from: Option<i64>,
    /// Inclusive end, Unix milliseconds. Absent means no upper bound.
    pub to: Option<i64>,
    /// Bundle id or display name. Absent means every app.
    pub app: Option<String>,
    /// Page size, from 1 through 200.
    pub limit: i64,
    /// Keyset cursor from a previous page.
    pub cursor: Option<SearchCursor>,
    /// Deadline. Absent uses [`SEARCH_TIMEOUT`].
    pub timeout: Option<Duration>,
}

impl std::fmt::Debug for SearchQuery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SearchQuery")
    }
}

impl SearchQuery {
    /// A query for `q` with a page size of 50 and no filters.
    #[must_use]
    pub fn new(q: impl Into<String>) -> Self {
        Self {
            q: q.into(),
            from: None,
            to: None,
            app: None,
            limit: 50,
            cursor: None,
            timeout: None,
        }
    }
}

impl DbReader {
    /// Runs `work` and interrupts it when `timeout` elapses.
    ///
    /// Dropping the returned future also interrupts the statement. The connection
    /// goes back to the pool either way.
    pub async fn read_timeout<T, F>(&self, timeout: Duration, work: F) -> Result<T, DbError>
    where
        F: FnOnce(&Connection) -> Result<T, DbError> + Send + 'static,
        T: Send + 'static,
    {
        if timeout.is_zero() {
            return Err(DbError::Invalid);
        }
        match tokio::time::timeout(timeout, self.read(work)).await {
            Ok(result) => result,
            Err(_elapsed) => Err(DbError::Timeout),
        }
    }

    /// Searches captured text, or lists the timeline when `q` is empty.
    pub async fn search(&self, query: SearchQuery) -> Result<SearchPage, DbError> {
        let prepared = prepare(query)?;
        let Prepared { timeout, request } = prepared;
        if matches!(request, Request::Empty) {
            return Ok(SearchPage { hits: Vec::new(), next: None });
        }
        self.read_timeout(timeout, move |conn| run_search(conn, &request)).await
    }
}

/// `EXPLAIN QUERY PLAN` detail lines for a time-range scan.
///
/// The no-app form is the `ts` index. The one-app form is the `(app_id, ts)` index.
#[cfg(test)]
pub(crate) fn time_range_plan(conn: &Connection, app: bool) -> Result<String, DbError> {
    if app {
        explain(conn, TIMELINE_APP, params![0_i64, 0_i64, 0_i64, 1_i64])
    } else {
        explain(conn, TIMELINE, params![0_i64, 0_i64, 1_i64])
    }
}

struct Prepared {
    timeout: Duration,
    request: Request,
}

enum Request {
    Empty,
    Timeline {
        from: i64,
        to: i64,
        app: AppFilter,
        cursor: Option<(i64, i64)>,
        fetch: i64,
    },
    Match {
        expr: String,
        from: i64,
        to: i64,
        app: AppFilter,
        cursor: Option<(f64, i64)>,
        fetch: i64,
    },
}

enum AppFilter {
    All,
    None,
    One(i64),
    Named(String),
}

fn prepare(query: SearchQuery) -> Result<Prepared, DbError> {
    if !(1..=MAX_LIMIT).contains(&query.limit) {
        return Err(DbError::Invalid);
    }
    if let (Some(from), Some(to)) = (query.from, query.to) {
        if from > to {
            return Err(DbError::Invalid);
        }
    }
    let timeout = query.timeout.unwrap_or(SEARCH_TIMEOUT);
    if timeout.is_zero() {
        return Err(DbError::Invalid);
    }
    if let Some(app) = &query.app {
        require_text(app, 1, 1024)?;
    }
    let fetch = query.limit.saturating_add(1);
    let from = query.from.unwrap_or(i64::MIN);
    let to = query.to.unwrap_or(i64::MAX);
    let app = match query.app {
        Some(name) => AppFilter::Named(name),
        None => AppFilter::All,
    };
    let request = match parse_query(&query.q)? {
        Parsed::Timeline => {
            let cursor = match query.cursor {
                None => None,
                Some(SearchCursor::Time { ts, frame_id }) => Some((ts, frame_id.as_raw())),
                Some(SearchCursor::Rank { .. }) => return Err(DbError::Invalid),
            };
            Request::Timeline { from, to, app, cursor, fetch }
        }
        Parsed::Empty => Request::Empty,
        Parsed::Match(expr) => {
            let cursor = match query.cursor {
                None => None,
                Some(SearchCursor::Rank { rank, frame_id }) => {
                    if !rank.is_finite() {
                        return Err(DbError::Invalid);
                    }
                    Some((rank, frame_id.as_raw()))
                }
                Some(SearchCursor::Time { .. }) => return Err(DbError::Invalid),
            };
            Request::Match { expr, from, to, app, cursor, fetch }
        }
    };
    Ok(Prepared { timeout, request })
}

fn run_search(conn: &Connection, request: &Request) -> Result<SearchPage, DbError> {
    match request {
        Request::Empty => Ok(SearchPage { hits: Vec::new(), next: None }),
        Request::Timeline { from, to, app, cursor, fetch } => {
            timeline(conn, *from, *to, app, *cursor, *fetch)
        }
        Request::Match { expr, from, to, app, cursor, fetch } => {
            matched(conn, expr, *from, *to, app, *cursor, *fetch)
        }
    }
}

fn timeline(
    conn: &Connection,
    from: i64,
    to: i64,
    app: &AppFilter,
    cursor: Option<(i64, i64)>,
    fetch: i64,
) -> Result<SearchPage, DbError> {
    let app = resolve_app(conn, app)?;
    if matches!(app, AppFilter::None) {
        return Ok(SearchPage { hits: Vec::new(), next: None });
    }
    let rows = match (&app, cursor) {
        (AppFilter::All, None) => query_timeline(conn, TIMELINE, params![from, to, fetch])?,
        (AppFilter::All, Some((ts, id))) => {
            query_timeline(conn, TIMELINE_CURSOR, params![from, to, ts, id, fetch])?
        }
        (AppFilter::One(app_id), None) => {
            query_timeline(conn, TIMELINE_APP, params![app_id, from, to, fetch])?
        }
        (AppFilter::One(app_id), Some((ts, id))) => {
            query_timeline(conn, TIMELINE_APP_CURSOR, params![app_id, from, to, ts, id, fetch])?
        }
        (AppFilter::Named(name), None) => {
            query_timeline(conn, TIMELINE_APPS, params![from, to, name, fetch])?
        }
        (AppFilter::Named(name), Some((ts, id))) => {
            query_timeline(conn, TIMELINE_APPS_CURSOR, params![from, to, name, ts, id, fetch])?
        }
        (AppFilter::None, _) => Vec::new(),
    };
    Ok(page_time(rows, fetch))
}

fn matched(
    conn: &Connection,
    expr: &str,
    from: i64,
    to: i64,
    app: &AppFilter,
    cursor: Option<(f64, i64)>,
    fetch: i64,
) -> Result<SearchPage, DbError> {
    let app = resolve_app(conn, app)?;
    if matches!(app, AppFilter::None) {
        return Ok(SearchPage { hits: Vec::new(), next: None });
    }
    let rows = match (&app, cursor) {
        (AppFilter::All, None) => query_match(conn, MATCH, params![expr, from, to, fetch])?,
        (AppFilter::All, Some((rank, id))) => {
            query_match(conn, MATCH_CURSOR, params![expr, from, to, rank, id, fetch])?
        }
        (AppFilter::One(app_id), None) => {
            query_match(conn, MATCH_APP, params![expr, app_id, from, to, fetch])?
        }
        (AppFilter::One(app_id), Some((rank, id))) => {
            query_match(conn, MATCH_APP_CURSOR, params![expr, app_id, from, to, rank, id, fetch])?
        }
        (AppFilter::Named(name), None) => {
            query_match(conn, MATCH_APPS, params![expr, from, to, name, fetch])?
        }
        (AppFilter::Named(name), Some((rank, id))) => {
            query_match(conn, MATCH_APPS_CURSOR, params![expr, from, to, name, rank, id, fetch])?
        }
        (AppFilter::None, _) => Vec::new(),
    };
    Ok(page_rank(rows, fetch))
}

fn resolve_app(conn: &Connection, app: &AppFilter) -> Result<AppFilter, DbError> {
    let AppFilter::Named(name) = app else {
        return Ok(match app {
            AppFilter::All => AppFilter::All,
            AppFilter::None => AppFilter::None,
            AppFilter::One(id) => AppFilter::One(*id),
            AppFilter::Named(name) => AppFilter::Named(name.clone()),
        });
    };
    let mut stmt = conn.prepare(APP_LOOKUP).map_err(|err| statement_error(&err).into_db())?;
    let ids = stmt
        .query_map(params![name], |row| row.get::<_, i64>(0))
        .map_err(|err| statement_error(&err).into_db())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| statement_error(&err).into_db())?;
    match ids.as_slice() {
        [] => Ok(AppFilter::None),
        [id] => Ok(AppFilter::One(*id)),
        _ => Ok(AppFilter::Named(name.clone())),
    }
}

fn query_timeline(
    conn: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<SearchHit>, DbError> {
    let mut stmt = conn.prepare(sql).map_err(|err| statement_error(&err).into_db())?;
    let rows = stmt
        .query_map(args, |row| {
            let title: Option<String> = row.get(3)?;
            let text: String = row.get(5)?;
            Ok(SearchHit {
                frame_id: FrameId::from_raw(row.get(0)?),
                ts: row.get(1)?,
                app: row.get(2)?,
                bundle_id: row.get(4)?,
                window_title: title.filter(|value| !value.is_empty()),
                snippet: preview(&text),
                rank: 0.0,
            })
        })
        .map_err(|err| statement_error(&err).into_db())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err).into_db())
}

fn query_match(
    conn: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<SearchHit>, DbError> {
    let mut stmt = conn.prepare(sql).map_err(|err| statement_error(&err).into_db())?;
    let rows = stmt
        .query_map(args, |row| {
            let title: Option<String> = row.get(3)?;
            Ok(SearchHit {
                frame_id: FrameId::from_raw(row.get(0)?),
                ts: row.get(1)?,
                app: row.get(2)?,
                bundle_id: row.get(4)?,
                window_title: title.filter(|value| !value.is_empty()),
                snippet: row.get(5)?,
                rank: row.get(6)?,
            })
        })
        .map_err(|err| statement_error(&err).into_db())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err).into_db())
}

fn page_time(mut hits: Vec<SearchHit>, fetch: i64) -> SearchPage {
    let more = usize::try_from(fetch).is_ok_and(|width| hits.len() == width);
    if more {
        hits.pop();
    }
    let next = if more {
        hits.last().map(|hit| SearchCursor::Time { ts: hit.ts, frame_id: hit.frame_id })
    } else {
        None
    };
    SearchPage { hits, next }
}

fn page_rank(mut hits: Vec<SearchHit>, fetch: i64) -> SearchPage {
    let more = usize::try_from(fetch).is_ok_and(|width| hits.len() == width);
    if more {
        hits.pop();
    }
    let next = if more {
        hits.last().map(|hit| SearchCursor::Rank { rank: hit.rank, frame_id: hit.frame_id })
    } else {
        None
    };
    SearchPage { hits, next }
}

pub(crate) fn preview(text: &str) -> String {
    let mut out = String::new();
    for (count, token) in text.split_whitespace().enumerate() {
        if count == PREVIEW_TOKENS {
            out.push('…');
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(token);
    }
    out
}

#[cfg(test)]
fn explain(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<String, DbError> {
    let mut text = String::from("EXPLAIN QUERY PLAN ");
    text.push_str(sql);
    let mut stmt = conn.prepare(&text).map_err(|err| statement_error(&err).into_db())?;
    let mut rows = stmt.query(args).map_err(|err| statement_error(&err).into_db())?;
    let mut plan = String::new();
    while let Some(row) = rows.next().map_err(|err| statement_error(&err).into_db())? {
        let detail: String = row.get(3).map_err(|_| DbError::Operation)?;
        if !plan.is_empty() {
            plan.push('\n');
        }
        plan.push_str(&detail);
    }
    Ok(plan)
}

pub(crate) enum Parsed {
    Timeline,
    Empty,
    Match(String),
}

enum Clause {
    Term(String),
    Phrase(String),
    Exclude(String),
    Prefix(String),
}

pub(crate) fn parse_query(input: &str) -> Result<Parsed, DbError> {
    if input.contains('\0') || input.chars().count() > MAX_CHARS {
        return Err(DbError::Invalid);
    }
    if input.trim().is_empty() {
        return Ok(Parsed::Timeline);
    }
    let clauses = clauses(input)?;
    if clauses.is_empty() {
        return Ok(Parsed::Empty);
    }
    Ok(Parsed::Match(render(&clauses)))
}

/// Words too common to rank by on their own, left out of [`parse_any`].
pub(crate) const STOPWORDS: [&str; 44] = [
    "a", "an", "the", "and", "or", "for", "are", "was", "were", "is", "be", "to", "of", "in", "on",
    "at", "it", "we", "do", "did", "does", "i", "my", "me", "what", "when", "where", "which",
    "who", "how", "why", "with", "that", "this", "from", "about", "our", "you", "your", "they",
    "have", "has", "any", "there",
];

/// The same clauses as [`parse_query`], any of them matching: the positive
/// clauses joined by `OR`, leaving out stop words, with the exclusions
/// still applied. `None` when no positive clause is left. Hybrid search
/// ranks these below the all-terms matches, so a natural-language question
/// still gets a keyword list.
pub(crate) fn parse_any(input: &str) -> Result<Option<String>, DbError> {
    if input.contains('\0') || input.chars().count() > MAX_CHARS {
        return Err(DbError::Invalid);
    }
    if input.trim().is_empty() {
        return Ok(None);
    }
    let clauses = clauses(input)?;
    let stop = |text: &str| STOPWORDS.iter().any(|word| word.eq_ignore_ascii_case(text));
    let (positive, exclude): (Vec<&Clause>, Vec<&Clause>) =
        clauses.iter().partition(|clause| !matches!(clause, Clause::Exclude(_)));
    let positive: Vec<&Clause> = positive
        .into_iter()
        .filter(|clause| !matches!(clause, Clause::Term(text) if stop(text)))
        .collect();
    if positive.is_empty() {
        return Ok(None);
    }
    let mut out = String::from("(");
    for (index, clause) in positive.iter().enumerate() {
        if index > 0 {
            out.push_str(" OR ");
        }
        out.push_str(&render(std::slice::from_ref(*clause)));
    }
    out.push(')');
    for clause in exclude {
        out.push(' ');
        out.push_str(&render(std::slice::from_ref(clause)));
    }
    Ok(Some(out))
}

fn clauses(input: &str) -> Result<Vec<Clause>, DbError> {
    let mut clauses = Vec::new();
    let mut rest = input;
    while let Some(ch) = rest.chars().next() {
        if ch.is_whitespace() {
            rest = skip_char(rest);
            continue;
        }
        if ch == '"' {
            rest = skip_char(rest);
            let (phrase, next) = take_phrase(rest);
            rest = next;
            push_phrase(&mut clauses, &phrase, false)?;
            continue;
        }
        if ch == '-' {
            let after = skip_char(rest);
            match after.chars().next() {
                Some('"') => {
                    let (phrase, next) = take_phrase(skip_char(after));
                    rest = next;
                    push_phrase(&mut clauses, &phrase, true)?;
                }
                Some(next) if !next.is_whitespace() => {
                    let (token, next_rest) = take_token(after);
                    rest = next_rest;
                    push_token(&mut clauses, &token, true)?;
                }
                _ => {
                    rest = after;
                }
            }
            continue;
        }
        let (token, next) = take_token(rest);
        rest = next;
        push_token(&mut clauses, &token, false)?;
    }
    Ok(clauses)
}

fn take_phrase(input: &str) -> (String, &str) {
    let mut phrase = String::new();
    let mut rest = input;
    while let Some(ch) = rest.chars().next() {
        rest = skip_char(rest);
        if ch == '"' {
            break;
        }
        phrase.push(ch);
    }
    (phrase, rest)
}

fn take_token(input: &str) -> (String, &str) {
    let mut token = String::new();
    let mut rest = input;
    while let Some(ch) = rest.chars().next() {
        if ch.is_whitespace() || ch == '"' {
            break;
        }
        token.push(ch);
        rest = skip_char(rest);
    }
    (token, rest)
}

fn skip_char(input: &str) -> &str {
    let Some(ch) = input.chars().next() else {
        return input;
    };
    &input[ch.len_utf8()..]
}

fn push_phrase(clauses: &mut Vec<Clause>, text: &str, exclude: bool) -> Result<(), DbError> {
    let mut phrase = String::new();
    for part in runs(text) {
        if is_operator(&part) {
            continue;
        }
        if !phrase.is_empty() {
            phrase.push(' ');
        }
        phrase.push_str(&part);
    }
    if phrase.is_empty() {
        return Ok(());
    }
    let clause = if exclude { Clause::Exclude(phrase) } else { Clause::Phrase(phrase) };
    push_clause(clauses, clause)
}

fn push_token(clauses: &mut Vec<Clause>, raw: &str, exclude: bool) -> Result<(), DbError> {
    let (body, prefix) = split_prefix(raw);
    let body = strip_near(&body);
    let body = strip_column(&body);
    let parts: Vec<String> = runs(&body).into_iter().filter(|part| !is_operator(part)).collect();
    if exclude {
        for part in parts {
            push_clause(clauses, Clause::Exclude(part))?;
        }
        return Ok(());
    }
    if prefix && parts.len() == 1 {
        let stem = parts.into_iter().next().unwrap_or_default();
        if stem.chars().count() >= 2 {
            return push_clause(clauses, Clause::Prefix(stem));
        }
        if !stem.is_empty() {
            return push_clause(clauses, Clause::Term(stem));
        }
        return Ok(());
    }
    for part in parts {
        push_clause(clauses, Clause::Term(part))?;
    }
    Ok(())
}

fn push_clause(clauses: &mut Vec<Clause>, clause: Clause) -> Result<(), DbError> {
    if clauses.len() == MAX_TERMS {
        return Err(DbError::Invalid);
    }
    clauses.push(clause);
    Ok(())
}

fn split_prefix(raw: &str) -> (String, bool) {
    let stars = raw.chars().filter(|ch| *ch == '*').count();
    if stars == 1 && raw.ends_with('*') {
        (raw.trim_end_matches('*').to_owned(), true)
    } else {
        (raw.to_owned(), false)
    }
}

fn strip_near(raw: &str) -> String {
    let prefix: String = raw.chars().take(5).flat_map(char::to_lowercase).collect();
    if prefix == "near(" {
        let mut rest = raw;
        for _ in 0..5 {
            rest = skip_char(rest);
        }
        return rest.to_owned();
    }
    raw.to_owned()
}

fn strip_column(raw: &str) -> String {
    let Some((column, value)) = raw.split_once(':') else {
        return raw.to_owned();
    };
    let mut chars = column.chars();
    let Some(first) = chars.next() else {
        return raw.to_owned();
    };
    if first.is_ascii_digit() {
        return raw.to_owned();
    }
    let ident = first == '_' || first.is_ascii_alphabetic();
    let rest_ok = chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric());
    if ident && rest_ok {
        value.to_owned()
    } else {
        raw.to_owned()
    }
}

fn runs(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in input.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn is_operator(word: &str) -> bool {
    word.eq_ignore_ascii_case("and")
        || word.eq_ignore_ascii_case("or")
        || word.eq_ignore_ascii_case("not")
        || word.eq_ignore_ascii_case("near")
}

fn render(clauses: &[Clause]) -> String {
    let mut out = String::new();
    for clause in clauses {
        if !out.is_empty() {
            out.push(' ');
        }
        match clause {
            Clause::Term(text) | Clause::Phrase(text) => push_quoted(&mut out, text),
            Clause::Exclude(text) => {
                out.push_str("NOT ");
                push_quoted(&mut out, text);
            }
            Clause::Prefix(text) => {
                push_quoted(&mut out, text);
                out.push('*');
            }
        }
    }
    out
}

fn push_quoted(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
}

#[cfg(test)]
mod sanitize_tests {
    use super::parse_query;
    use super::Parsed;
    use crate::DbError;

    fn matched(input: &str) -> String {
        match parse_query(input).expect("parse") {
            Parsed::Match(expr) => expr,
            Parsed::Timeline => panic!("timeline"),
            Parsed::Empty => panic!("empty"),
        }
    }

    #[test]
    fn operators_become_quoted_terms() {
        assert_eq!(matched("alpha beta"), "\"alpha\" \"beta\"");
        assert_eq!(matched("\"alpha beta\""), "\"alpha beta\"");
        assert_eq!(matched("alpha -beta"), "\"alpha\" NOT \"beta\"");
        assert_eq!(matched("alph*"), "\"alph\"*");
        assert_eq!(matched("a OR b"), "\"a\" \"b\"");
        assert_eq!(matched("NEAR(a b)"), "\"a\" \"b\"");
        assert_eq!(matched("text:foo"), "\"foo\"");
        assert_eq!(matched("\"unterminated"), "\"unterminated\"");
        assert!(matches!(parse_query("*"), Ok(Parsed::Empty)));
        assert!(matches!(parse_query("a*"), Ok(Parsed::Match(expr)) if expr == "\"a\""));
    }

    #[test]
    fn any_term_form_drops_stop_words_and_keeps_exclusions() {
        use super::parse_any;
        assert_eq!(
            parse_any("how do I connect to the vpn").expect("parse").as_deref(),
            Some("(\"connect\" OR \"vpn\")")
        );
        assert_eq!(
            parse_any("\"design review\" thursday -logo").expect("parse").as_deref(),
            Some("(\"design review\" OR \"thursday\") NOT \"logo\"")
        );
        assert_eq!(parse_any("deploy*").expect("parse").as_deref(), Some("(\"deploy\"*)"));
        assert_eq!(parse_any("what is the").expect("parse"), None);
        assert_eq!(parse_any("   ").expect("parse"), None);
        assert!(matches!(parse_any("a\0b"), Err(DbError::Invalid)));
        assert!(matches!(parse_any(&"x".repeat(513)), Err(DbError::Invalid)));
        // OR and NOT typed by the user are still quoted words, never operators.
        assert_eq!(
            parse_any("alpha OR NOT beta").expect("parse").as_deref(),
            Some("(\"alpha\" OR \"beta\")")
        );
    }

    #[test]
    fn hostile_input_is_rejected_or_literal() {
        assert!(matches!(parse_query("a\0b"), Err(DbError::Invalid)));
        assert!(matches!(parse_query(&"*".repeat(513)), Err(DbError::Invalid)));
        let terms = "t ".repeat(33);
        assert!(matches!(parse_query(&terms), Err(DbError::Invalid)));
        let emoji = matched("hello 😀");
        assert_eq!(emoji, "\"hello\"");
        let rtl = matched("مرحبا");
        assert_eq!(rtl, "\"مرحبا\"");
        assert!(matches!(parse_query("!!! ???"), Ok(Parsed::Empty)));
        assert!(matches!(parse_query("!!!"), Ok(Parsed::Empty)));
    }
}
