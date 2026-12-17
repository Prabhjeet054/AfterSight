//! Hybrid search (Prompt 17): keyword (FTS5 `bm25`) and semantic (vector
//! KNN) lists over screen text and transcripts, fused by weighted
//! Reciprocal Rank Fusion.
//!
//! - Keyword: the Phase 0 sanitizer quotes the query; frames and transcripts
//!   each give a list ordered by `bm25`.
//! - Semantic: the caller embeds the query (`aftersight-embed`); the nearest
//!   chunks are resolved to the frame or transcript they came from, with the
//!   same filters as the keyword lists. A selective filter is pushed into
//!   sqlite-vec as `chunk_id IN (...)`; a broad one widens `k` and filters
//!   the result.
//! - Fusion: an item scores `sum(w / (60 + rank))` over the lists it is in;
//!   keyword lists weigh `2 * (1 - alpha)` and the semantic list `2 * alpha`,
//!   so `alpha = 0.5` is plain RRF. Ties go to the newer item.
//!
//! Every list is cut at a depth fixed for the query (40 x the page size, at
//! most 4,096), and the cursor carries the newest row ids seen by the first
//! page, so each page ranks the same lists: pages are keyset slices of one
//! order, with no duplicates or gaps while the data is unchanged.
//!
//! Without a usable query vector (no model, governor paused, the vectors are
//! from another model) a semantic or hybrid search runs keyword-only and says
//! so in [`HybridPage::degraded`]. It is not an error.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use aftersight_core::{AudioChunkId, MeetingId, SpeakerId};
use rusqlite::types::ToSql;
use rusqlite::{params, Connection, OptionalExtension};

use crate::audio_read::SpeakerLabel;
use crate::error::{statement_error, DbError, StatementError};
use crate::hybrid_sql as sql;
use crate::index_sql::{index_state, vector_blob};
use crate::reader::DbReader;
use crate::search::{parse_any, parse_query, Parsed, SEARCH_TIMEOUT, STOPWORDS};
use crate::store::require_text;

/// The `k` of Reciprocal Rank Fusion.
pub const RRF_K: f64 = 60.0;
/// Largest page.
pub const HYBRID_PAGE_MAX: i64 = 200;
/// Pages each list is deep enough for: lists are cut at
/// `PAGES_PER_QUERY * 4 * limit` (the prompt's `k = 4 x limit`, per page).
const PAGES_PER_QUERY: i64 = 10;
/// The most rows any list holds; sqlite-vec's largest `k`.
const MAX_DEPTH: i64 = 4_096;
/// A filter matching at most this many chunk members is pushed into
/// sqlite-vec; a broader one is applied after the KNN.
pub(crate) const PREFILTER_MAX: i64 = 20_000;
/// Words in a semantic hit's snippet.
const SNIPPET_WORDS: usize = 32;

/// Which lists a search ranks with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchMode {
    /// Full-text only.
    Keyword,
    /// Vectors only.
    Semantic,
    /// Both, fused.
    Hybrid,
}

impl SearchMode {
    /// Stable spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Keyword => "keyword",
            Self::Semantic => "semantic",
            Self::Hybrid => "hybrid",
        }
    }

    /// The mode spelled `value`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "keyword" => Some(Self::Keyword),
            "semantic" => Some(Self::Semantic),
            "hybrid" => Some(Self::Hybrid),
            _ => None,
        }
    }
}

/// The stores searched. For a token without `read_audio`,
/// [`HybridQuery::for_caller`] leaves screen text only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchSources {
    /// Captured screen text.
    pub screen: bool,
    /// Meeting transcripts.
    pub audio: bool,
}

impl SearchSources {
    /// Screen text only: the default.
    pub const SCREEN: Self = Self { screen: true, audio: false };
    /// Screen text and transcripts.
    pub const ALL: Self = Self { screen: true, audio: true };
}

/// What a hit is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HitSource {
    /// A captured frame.
    Frame,
    /// A transcript segment.
    Transcript,
}

impl HitSource {
    /// Stable spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Frame => "frame",
            Self::Transcript => "transcript",
        }
    }
}

/// Which lists found a hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MatchedBy {
    /// Full-text.
    Keyword,
    /// Vectors.
    Semantic,
}

impl MatchedBy {
    /// Stable spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Keyword => "keyword",
            Self::Semantic => "semantic",
        }
    }
}

/// Why a search ran with less than it was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Degraded {
    /// No usable query vector: the results are keyword-only.
    SemanticUnavailable,
}

impl Degraded {
    /// Stable spelling, as the API reports it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SemanticUnavailable => "semantic_unavailable",
        }
    }
}

/// The newest row ids when a query's first page ran. Later pages ignore
/// newer rows, so new captures do not shift the order being paged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HybridSnapshot {
    /// Newest frame id.
    pub frames: i64,
    /// Newest transcript id.
    pub transcripts: i64,
    /// Newest chunk id.
    pub chunks: i64,
}

/// Where the next page starts: the last hit's place in the fused order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HybridCursor {
    /// Its fused score.
    pub score: f64,
    /// Its time, Unix milliseconds.
    pub ts: i64,
    /// Tie break.
    pub source: HitSource,
    /// Tie break.
    pub id: i64,
    /// Rows the first page saw.
    pub snapshot: HybridSnapshot,
}

/// The query's vector from the search model. [`Debug`] prints the model and
/// length only: vectors are sensitive (they can be inverted toward text).
#[derive(Clone)]
pub struct QueryVector {
    /// The embedding model that produced it.
    pub model: String,
    /// Unit vector.
    pub vector: Vec<f32>,
}

impl std::fmt::Debug for QueryVector {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("QueryVector")
            .field("model", &self.model)
            .field("dim", &self.vector.len())
            .finish()
    }
}

/// A hybrid search. [`Debug`] prints the type name only: `q` is user text.
#[derive(Clone)]
pub struct HybridQuery {
    /// User text: the keyword query (sanitized) and the text embedded.
    pub q: String,
    /// Inclusive start, Unix milliseconds.
    pub from: Option<i64>,
    /// Inclusive end, Unix milliseconds.
    pub to: Option<i64>,
    /// Frames from this app (bundle id or display name); transcripts from a
    /// meeting in it.
    pub app: Option<String>,
    /// Stores searched.
    pub sources: SearchSources,
    /// Only transcripts with a turn by this speaker (and no frames).
    pub speaker: Option<SpeakerId>,
    /// Page size, 1 through [`HYBRID_PAGE_MAX`].
    pub limit: i64,
    /// From the previous page of the same query.
    pub cursor: Option<HybridCursor>,
    /// Absent means hybrid.
    pub mode: Option<SearchMode>,
    /// Weight of the semantic list in hybrid mode, 0.0 to 1.0.
    pub alpha: f64,
    /// Deadline. Absent uses [`SEARCH_TIMEOUT`] (2 s).
    pub timeout: Option<Duration>,
}

impl std::fmt::Debug for HybridQuery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HybridQuery")
    }
}

impl HybridQuery {
    /// The query as a caller may run it. Without `read_audio` (ADR 0026)
    /// the search has screen text only: an audio source or a speaker filter
    /// the caller named is dropped rather than refused, so the answer is
    /// the same as a plain search and says nothing about whether audio
    /// exists. The API applies this to every hybrid search.
    #[must_use]
    pub fn for_caller(self, read_audio: bool) -> Self {
        if read_audio {
            return self;
        }
        Self { sources: SearchSources::SCREEN, speaker: None, ..self }
    }

    /// `q` over screen text, 20 a page, hybrid, `alpha` 0.5.
    #[must_use]
    pub fn new(q: impl Into<String>) -> Self {
        Self {
            q: q.into(),
            from: None,
            to: None,
            app: None,
            sources: SearchSources::SCREEN,
            speaker: None,
            limit: 20,
            cursor: None,
            mode: None,
            alpha: 0.5,
            timeout: None,
        }
    }

    /// Checks everything that does not need the database: the caller runs
    /// this before embedding the query, so a hostile query costs nothing.
    ///
    /// # Errors
    ///
    /// [`DbError::Invalid`] for an out-of-range value or a query the
    /// sanitizer refuses (over 512 characters, NUL, too many terms).
    pub fn validate(&self) -> Result<(), DbError> {
        if !(1..=HYBRID_PAGE_MAX).contains(&self.limit)
            || !(0.0..=1.0).contains(&self.alpha)
            || self.from.zip(self.to).is_some_and(|(from, to)| from > to)
            || self.timeout.is_some_and(|timeout| timeout.is_zero())
            || self.cursor.is_some_and(|cursor| !cursor.score.is_finite())
        {
            return Err(DbError::Invalid);
        }
        if let Some(app) = &self.app {
            require_text(app, 1, 1024)?;
        }
        parse_query(&self.q).map(|_| ())
    }

    /// The text to embed for the semantic list: `q` trimmed, or `None` when
    /// it is blank.
    #[must_use]
    pub fn embed_text(&self) -> Option<&str> {
        Some(self.q.trim()).filter(|text| !text.is_empty())
    }
}

/// One result: a frame or a transcript segment. [`Debug`] omits the app,
/// title, speaker label, and snippet.
pub struct HybridHit {
    /// What it is.
    pub source: HitSource,
    /// The frame or transcript id.
    pub id: i64,
    /// Capture time or segment start, Unix milliseconds.
    pub ts: i64,
    /// Segment end, for a transcript.
    pub end_ts: Option<i64>,
    /// App display name, for a frame.
    pub app: Option<String>,
    /// App bundle id, for a frame.
    pub bundle_id: Option<String>,
    /// Scrubbed window title, for a frame.
    pub window_title: Option<String>,
    /// The meeting, for a transcript heard in one.
    pub meeting: Option<MeetingId>,
    /// The audio it came from while it is kept, for a transcript.
    pub audio_chunk: Option<AudioChunkId>,
    /// Who said most of it, for a transcript.
    pub speaker: Option<SpeakerLabel>,
    /// Scrubbed text around the match.
    pub snippet: String,
    /// Fused score: higher is better.
    pub score: f64,
    /// The lists that found it.
    pub matched_by: Vec<MatchedBy>,
}

impl std::fmt::Debug for HybridHit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HybridHit")
            .field("source", &self.source)
            .field("id", &self.id)
            .field("ts", &self.ts)
            .field("score", &self.score)
            .field("matched_by", &self.matched_by)
            .finish_non_exhaustive()
    }
}

/// A page of hits.
#[derive(Debug)]
pub struct HybridPage {
    /// Best first.
    pub hits: Vec<HybridHit>,
    /// Present when another page may exist.
    pub next: Option<HybridCursor>,
    /// The mode that ran: keyword when semantic was unavailable.
    pub mode: SearchMode,
    /// Set when the search ran with less than it was asked for.
    pub degraded: Option<Degraded>,
}

impl DbReader {
    /// Runs a hybrid search. `vector` is the query's embedding from the
    /// search model; without one, semantic and hybrid searches run
    /// keyword-only and set [`HybridPage::degraded`].
    pub async fn hybrid_search(
        &self,
        query: HybridQuery,
        vector: Option<QueryVector>,
    ) -> Result<HybridPage, DbError> {
        query.validate()?;
        let timeout = query.timeout.unwrap_or(SEARCH_TIMEOUT);
        self.read_timeout(timeout, move |conn| run(conn, &query, vector.as_ref())).await
    }
}

/// A frame or transcript, as the lists see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub(crate) source: HitSource,
    pub(crate) id: i64,
}

/// The values every statement may bind, by name.
pub(crate) struct Filters {
    pub(crate) screen: i64,
    pub(crate) audio: i64,
    pub(crate) from: i64,
    pub(crate) to: i64,
    pub(crate) app: Option<String>,
    pub(crate) speaker: Option<i64>,
    pub(crate) snapshot: HybridSnapshot,
}

impl Filters {
    fn bind<'a>(&'a self, extra: &'a [(&'a str, &'a dyn ToSql)]) -> Vec<(&'a str, &'a dyn ToSql)> {
        let mut out: Vec<(&str, &dyn ToSql)> = vec![
            (":screen", &self.screen),
            (":audio", &self.audio),
            (":from", &self.from),
            (":to", &self.to),
            (":app", &self.app),
            (":speaker", &self.speaker),
            (":fmax", &self.snapshot.frames),
            (":tmax", &self.snapshot.transcripts),
            (":cmax", &self.snapshot.chunks),
        ];
        out.extend_from_slice(extra);
        out
    }

    /// Anything narrower than every row of both sources.
    fn narrows(&self) -> bool {
        self.screen == 0
            || self.audio == 0
            || self.from != i64::MIN
            || self.to != i64::MAX
            || self.app.is_some()
            || self.speaker.is_some()
    }
}

fn db_err(err: &rusqlite::Error) -> DbError {
    statement_error(err).into_db()
}

/// Rows of `sql` with only the named parameters it uses bound.
fn rows<T>(
    conn: &Connection,
    sql: &str,
    named: &[(&str, &dyn ToSql)],
    map: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, DbError> {
    let mut statement = conn.prepare_cached(sql).map_err(|err| db_err(&err))?;
    for (name, value) in named {
        if let Some(index) = statement.parameter_index(name).map_err(|err| db_err(&err))? {
            statement.raw_bind_parameter(index, value).map_err(|err| db_err(&err))?;
        }
    }
    let mut query = statement.raw_query();
    let mut out = Vec::new();
    while let Some(row) = query.next().map_err(|err| db_err(&err))? {
        out.push(map(row).map_err(|err| db_err(&err))?);
    }
    Ok(out)
}

fn scalar(conn: &Connection, sql: &str) -> Result<i64, DbError> {
    conn.query_row(sql, [], |row| row.get(0)).map_err(|err| db_err(&err))
}

fn run(
    conn: &Connection,
    query: &HybridQuery,
    vector: Option<&QueryVector>,
) -> Result<HybridPage, DbError> {
    // One read transaction: the lists and the hits see the same rows.
    let tx = conn.unchecked_transaction().map_err(|err| db_err(&err))?;
    let page = run_in(&tx, query, vector);
    // Read-only: ending it cannot lose anything.
    let _ = tx.finish();
    page
}

fn run_in(
    conn: &Connection,
    query: &HybridQuery,
    vector: Option<&QueryVector>,
) -> Result<HybridPage, DbError> {
    let asked = query.mode.unwrap_or(SearchMode::Hybrid);
    let parsed = parse_query(&query.q)?;
    let state = index_state(conn).map_err(StatementError::into_db)?;
    let usable = vector.filter(|vector| state.model_id.as_deref() == Some(vector.model.as_str()));
    // Hybrid at alpha 0 gives the semantic list no weight: it needs no vector.
    let keyword_only = asked == SearchMode::Hybrid && query.alpha == 0.0;
    let (mode, degraded, vector) = match (asked, usable) {
        (SearchMode::Keyword, _) => (SearchMode::Keyword, None, None),
        _ if keyword_only => (SearchMode::Hybrid, None, None),
        (mode, Some(vector)) => (mode, None, Some(vector)),
        (_, None) => (SearchMode::Keyword, Some(Degraded::SemanticUnavailable), None),
    };
    let empty = |degraded| Ok(HybridPage { hits: Vec::new(), next: None, mode, degraded });
    if matches!(parsed, Parsed::Timeline) || query.embed_text().is_none() {
        return empty(degraded);
    }
    let snapshot = match query.cursor {
        Some(cursor) => cursor.snapshot,
        None => HybridSnapshot {
            frames: scalar(conn, sql::MAX_FRAME)?,
            transcripts: scalar(conn, sql::MAX_TRANSCRIPT)?,
            chunks: scalar(conn, sql::MAX_CHUNK)?,
        },
    };
    let filters = Filters {
        screen: i64::from(query.sources.screen && query.speaker.is_none()),
        audio: i64::from(query.sources.audio),
        from: query.from.unwrap_or(i64::MIN),
        to: query.to.unwrap_or(i64::MAX),
        app: query.app.clone(),
        speaker: query.speaker.map(SpeakerId::as_raw),
        snapshot,
    };
    let depth = (query.limit * 4 * PAGES_PER_QUERY).min(MAX_DEPTH);
    let (keyword_weight, semantic_weight) = match mode {
        SearchMode::Keyword => (1.0, 0.0),
        SearchMode::Semantic => (0.0, 1.0),
        SearchMode::Hybrid => (2.0 * (1.0 - query.alpha), 2.0 * query.alpha),
    };
    let terms = terms(&query.q);
    let mut lists: Vec<(f64, MatchedBy, Vec<Ranked>)> = Vec::new();
    let expr = match &parsed {
        Parsed::Match(expr) => Some(expr.as_str()),
        Parsed::Timeline | Parsed::Empty => None,
    };
    // Keyword mode is the Phase 0 search: every term. Inside hybrid the
    // keyword lists continue past the all-terms matches with any-term ones.
    let any = if mode == SearchMode::Keyword { None } else { parse_any(&query.q)? };
    if keyword_weight > 0.0 && (expr.is_some() || any.is_some()) {
        for list in keyword_lists(conn, expr, any.as_deref(), &filters, depth)? {
            lists.push((keyword_weight, MatchedBy::Keyword, list));
        }
    }
    if let (Some(vector), true) = (vector, semantic_weight > 0.0) {
        let list = semantic_list(conn, &vector.vector, &filters, depth, state.vectors, &terms)?;
        lists.push((semantic_weight, MatchedBy::Semantic, list));
    }
    let fused = fuse(&lists);
    let start = match query.cursor {
        None => 0,
        Some(cursor) => fused.partition_point(|item| after_cursor(item, &cursor) == Ordering::Less),
    };
    let width = usize::try_from(query.limit).map_err(|_| DbError::Invalid)?;
    let window = fused.get(start..).unwrap_or_default();
    let has_more = window.len() > width;
    let mut hits = Vec::with_capacity(width.min(window.len()));
    for item in window.iter().take(width) {
        if let Some(hit) = hydrate(conn, item, expr, &terms)? {
            hits.push(hit);
        }
    }
    let next = if has_more {
        window.get(width - 1).map(|item| HybridCursor {
            score: item.score,
            ts: item.ts,
            source: item.key.source,
            id: item.key.id,
            snapshot,
        })
    } else {
        None
    };
    Ok(HybridPage { hits, next, mode, degraded })
}

/// One list entry: an item, its time, and (semantic) the chunk that found it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ranked {
    pub(crate) key: Key,
    pub(crate) ts: i64,
    pub(crate) chunk: Option<i64>,
    /// A keyword hit that matched every term, so its FTS snippet applies.
    pub(crate) all_terms: bool,
}

/// One keyword list per source: items matching every term (`all`) by
/// `bm25`, then, when `any` is given, items matching some term by `bm25`,
/// up to `depth`.
fn keyword_lists(
    conn: &Connection,
    all: Option<&str>,
    any: Option<&str>,
    filters: &Filters,
    depth: i64,
) -> Result<Vec<Vec<Ranked>>, DbError> {
    let mut lists = Vec::new();
    let width = usize::try_from(depth).unwrap_or(usize::MAX);
    for (enabled, statement, source) in [
        (filters.screen == 1, sql::FRAME_KEYWORD, HitSource::Frame),
        (filters.audio == 1, sql::TRANSCRIPT_KEYWORD, HitSource::Transcript),
    ] {
        if !enabled {
            continue;
        }
        let mut list: Vec<Ranked> = Vec::new();
        let mut seen = HashSet::new();
        for expr in [all, any].into_iter().flatten() {
            if list.len() >= width {
                break;
            }
            let extra: [(&str, &dyn ToSql); 2] = [(":expr", &expr), (":depth", &depth)];
            let all_terms = Some(expr) == all;
            let found = rows(conn, statement, &filters.bind(&extra), |row| {
                Ok(Ranked {
                    key: Key { source, id: row.get(0)? },
                    ts: row.get(1)?,
                    chunk: None,
                    all_terms,
                })
            })?;
            for ranked in found {
                if list.len() < width && seen.insert(ranked.key) {
                    list.push(ranked);
                }
            }
        }
        lists.push(list);
    }
    Ok(lists)
}

/// How the semantic list applies the filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SemanticPlan {
    /// No filter: the nearest `k`.
    Plain { k: i64 },
    /// A selective filter, pushed into sqlite-vec.
    Prefilter { k: i64 },
    /// A broad filter, applied to a wider `k`.
    Postfilter { k: i64 },
    /// Nothing passes the filters.
    Nothing,
}

pub(crate) fn plan_semantic(
    conn: &Connection,
    filters: &Filters,
    depth: i64,
    vectors: u64,
) -> Result<SemanticPlan, DbError> {
    if !filters.narrows() {
        // Headroom for vectors newer than the snapshot.
        return Ok(SemanticPlan::Plain { k: (depth + 64).min(MAX_DEPTH) });
    }
    let cap = PREFILTER_MAX + 1;
    let extra: [(&str, &dyn ToSql); 1] = [(":cap", &cap)];
    let estimate = rows(conn, sql::ESTIMATE, &filters.bind(&extra), |row| row.get::<_, i64>(0))?
        .first()
        .copied()
        .unwrap_or(0);
    if estimate == 0 {
        return Ok(SemanticPlan::Nothing);
    }
    if estimate <= PREFILTER_MAX {
        return Ok(SemanticPlan::Prefilter { k: depth });
    }
    // At least `estimate` of `vectors` pass: widen `k` by the inverse share,
    // with half again for members that share a chunk.
    let total = i64::try_from(vectors).unwrap_or(i64::MAX).max(estimate);
    let widened = depth.saturating_mul(total).saturating_mul(3) / estimate.saturating_mul(2);
    Ok(SemanticPlan::Postfilter { k: widened.clamp(depth, MAX_DEPTH) })
}

fn semantic_list(
    conn: &Connection,
    vector: &[f32],
    filters: &Filters,
    depth: i64,
    vectors: u64,
    terms: &HashSet<String>,
) -> Result<Vec<Ranked>, DbError> {
    let plan = plan_semantic(conn, filters, depth, vectors)?;
    semantic_with(conn, plan, vector, filters, depth, terms)
}

/// The semantic list under `plan`.
pub(crate) fn semantic_with(
    conn: &Connection,
    plan: SemanticPlan,
    vector: &[f32],
    filters: &Filters,
    depth: i64,
    terms: &HashSet<String>,
) -> Result<Vec<Ranked>, DbError> {
    let blob = vector_blob(vector).map_err(StatementError::into_db)?;
    let (statement, k) = match plan {
        SemanticPlan::Nothing => return Ok(Vec::new()),
        SemanticPlan::Plain { k } | SemanticPlan::Postfilter { k } => (sql::KNN, k),
        SemanticPlan::Prefilter { k } => (sql::KNN_PREFILTER, k),
    };
    let extra: [(&str, &dyn ToSql); 2] = [(":vector", &blob), (":k", &k)];
    let mut nearest = rows(conn, statement, &filters.bind(&extra), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
    })?;
    nearest.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    let nearest: Vec<i64> = nearest.into_iter().map(|(chunk, _)| chunk).collect();
    if nearest.is_empty() {
        return Ok(Vec::new());
    }
    let ids =
        ["[", &nearest.iter().map(i64::to_string).collect::<Vec<_>>().join(","), "]"].concat();
    let extra: [(&str, &dyn ToSql); 1] = [(":ids", &ids)];
    let members = rows(conn, sql::RESOLVE, &filters.bind(&extra), |row| {
        let source = match row.get_ref(1)?.as_str()? {
            "frame" => HitSource::Frame,
            _ => HitSource::Transcript,
        };
        Ok((
            row.get::<_, i64>(0)?,
            Ranked {
                key: Key { source, id: row.get(2)? },
                ts: row.get(3)?,
                chunk: None,
                all_terms: false,
            },
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut by_chunk: HashMap<i64, Vec<(Ranked, Option<String>)>> = HashMap::new();
    for (chunk, ranked, text) in members {
        by_chunk.entry(chunk).or_default().push((ranked, text));
    }
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    let width = usize::try_from(depth).unwrap_or(usize::MAX);
    for chunk in nearest {
        let Some(candidates) = by_chunk.get(&chunk) else {
            continue;
        };
        if let Some(mut best) = representative(candidates, terms) {
            if seen.insert(best.key) {
                best.chunk = Some(chunk);
                list.push(best);
                if list.len() == width {
                    break;
                }
            }
        }
    }
    Ok(list)
}

/// The member a chunk is shown as: the newest frame of a merged
/// near-duplicate run, or the segment of a turn sharing the most words with
/// the query. On a tie, as when a paraphrase shares no word, the segment
/// with the most words: in a turn, the short lines ("can you hear me") are
/// rarely what matched. Then the earliest.
fn representative(
    candidates: &[(Ranked, Option<String>)],
    terms: &HashSet<String>,
) -> Option<Ranked> {
    candidates
        .iter()
        .max_by(|(a, a_text), (b, b_text)| match a.key.source {
            HitSource::Frame => (a.ts, a.key.id).cmp(&(b.ts, b.key.id)),
            HitSource::Transcript => {
                let overlap =
                    |text: &Option<String>| text.as_deref().map_or(0, |t| overlap(t, terms));
                let length =
                    |text: &Option<String>| text.as_deref().map_or(0, |t| words(t).count());
                overlap(a_text)
                    .cmp(&overlap(b_text))
                    .then_with(|| length(a_text).cmp(&length(b_text)))
                    .then_with(|| (b.ts, b.key.id).cmp(&(a.ts, a.key.id)))
            }
        })
        .map(|(ranked, _)| *ranked)
}

/// A fused item.
#[derive(Clone, Debug)]
struct Fused {
    key: Key,
    ts: i64,
    score: f64,
    matched_by: Vec<MatchedBy>,
    chunk: Option<i64>,
    all_terms: bool,
}

fn fuse(lists: &[(f64, MatchedBy, Vec<Ranked>)]) -> Vec<Fused> {
    let mut items: HashMap<Key, Fused> = HashMap::new();
    for (weight, matched, list) in lists {
        for (rank, ranked) in list.iter().enumerate() {
            #[allow(clippy::cast_precision_loss)] // rank < 4,096
            let gain = weight / (RRF_K + (rank + 1) as f64);
            let item = items.entry(ranked.key).or_insert_with(|| Fused {
                key: ranked.key,
                ts: ranked.ts,
                score: 0.0,
                matched_by: Vec::new(),
                chunk: None,
                all_terms: false,
            });
            item.score += gain;
            item.all_terms |= ranked.all_terms;
            if !item.matched_by.contains(matched) {
                item.matched_by.push(*matched);
            }
            if ranked.chunk.is_some() {
                item.chunk = ranked.chunk;
            }
        }
    }
    let mut fused: Vec<Fused> = items.into_values().collect();
    for item in &mut fused {
        item.matched_by.sort_by_key(|matched| match matched {
            MatchedBy::Keyword => 0,
            MatchedBy::Semantic => 1,
        });
    }
    fused.sort_by(order);
    fused
}

/// Best first: score, then newer, then source and id.
fn order(a: &Fused, b: &Fused) -> Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| b.ts.cmp(&a.ts))
        .then_with(|| a.key.source.cmp(&b.key.source))
        .then_with(|| b.key.id.cmp(&a.key.id))
}

/// `Less` while `item` is at or before the cursor in [`order`].
fn after_cursor(item: &Fused, cursor: &HybridCursor) -> Ordering {
    let ordering = cursor
        .score
        .total_cmp(&item.score)
        .then_with(|| cursor.ts.cmp(&item.ts))
        .then_with(|| item.key.source.cmp(&cursor.source))
        .then_with(|| cursor.id.cmp(&item.key.id));
    match ordering {
        Ordering::Greater => Ordering::Greater,
        Ordering::Less | Ordering::Equal => Ordering::Less,
    }
}

fn hydrate(
    conn: &Connection,
    item: &Fused,
    all: Option<&str>,
    terms: &HashSet<String>,
) -> Result<Option<HybridHit>, DbError> {
    let (snippet_sql, text_sql) = match item.key.source {
        HitSource::Frame => (sql::FRAME_SNIPPET, sql::FRAME_TEXT),
        HitSource::Transcript => (sql::TRANSCRIPT_SNIPPET, sql::TRANSCRIPT_TEXT),
    };
    // An all-terms keyword hit gets the FTS snippet, as in Phase 0 search. Any
    // other hit gets the best window of the chunk that matched, else of its
    // text: one cheap read, where an FTS snippet would run the whole any-term
    // expression again for each hit.
    let mut snippet = None;
    if let (true, Some(expr)) = (item.all_terms, all) {
        snippet = conn
            .query_row(snippet_sql, params![expr, item.key.id], |row| row.get::<_, String>(0))
            .optional()
            .map_err(|err| db_err(&err))?;
    }
    if snippet.is_none() {
        if let Some(chunk) = item.chunk {
            snippet = conn
                .query_row(sql::CHUNK_TEXT, params![chunk], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .optional()
                .map_err(|err| db_err(&err))?
                .map(|(source, text)| semantic_snippet(chunk_body(&source, &text), terms));
        }
    }
    if snippet.is_none() {
        snippet = conn
            .query_row(text_sql, params![item.key.id], |row| row.get::<_, String>(0))
            .optional()
            .map_err(|err| db_err(&err))?
            .map(|text| semantic_snippet(&text, terms));
    }
    let snippet = snippet.unwrap_or_default();
    let base = |source| HybridHit {
        source,
        id: item.key.id,
        ts: item.ts,
        end_ts: None,
        app: None,
        bundle_id: None,
        window_title: None,
        meeting: None,
        audio_chunk: None,
        speaker: None,
        snippet: snippet.clone(),
        score: item.score,
        matched_by: item.matched_by.clone(),
    };
    match item.key.source {
        HitSource::Frame => conn
            .query_row(sql::FRAME_ROW, params![item.key.id], |row| {
                let title: Option<String> = row.get(3)?;
                Ok(HybridHit {
                    app: Some(row.get(2)?),
                    window_title: title.filter(|title| !title.is_empty()),
                    bundle_id: Some(row.get(4)?),
                    ..base(HitSource::Frame)
                })
            })
            .optional()
            .map_err(|err| db_err(&err)),
        HitSource::Transcript => conn
            .query_row(sql::TRANSCRIPT_ROW, params![item.key.id], |row| {
                let ordinal =
                    u32::try_from(row.get::<_, Option<i64>>(7)?.unwrap_or(1)).unwrap_or(1);
                let named = row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0;
                let speaker = row
                    .get::<_, Option<i64>>(5)?
                    .zip(row.get::<_, Option<String>>(6)?)
                    .map(|(id, label)| SpeakerLabel {
                        id: SpeakerId::from(id),
                        label,
                        ordinal,
                        named,
                    });
                Ok(HybridHit {
                    end_ts: Some(row.get(2)?),
                    meeting: row.get::<_, Option<i64>>(3)?.map(MeetingId::from),
                    audio_chunk: row.get::<_, Option<i64>>(4)?.map(AudioChunkId::from),
                    speaker,
                    ..base(HitSource::Transcript)
                })
            })
            .optional()
            .map_err(|err| db_err(&err)),
    }
}

/// A frame chunk's text after its `App — Title` header line.
fn chunk_body<'a>(source: &str, text: &'a str) -> &'a str {
    if source == "frame" {
        text.split_once('\n').map_or(text, |(_, body)| body)
    } else {
        text
    }
}

/// Lowercased words of `text` (letters and digits), for overlap: the
/// query's words, minus a few that carry no topic.
pub(crate) fn terms(text: &str) -> HashSet<String> {
    words(text)
        .filter(|word| word.chars().count() >= 2 && !STOPWORDS.contains(&word.as_str()))
        .collect()
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

fn overlap(text: &str, terms: &HashSet<String>) -> usize {
    words(text).filter(|word| terms.contains(word)).count()
}

/// The 32-word window of `text` with the most query words, or its start
/// when none match. `…` marks cut ends.
pub(crate) fn semantic_snippet(text: &str, terms: &HashSet<String>) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() <= SNIPPET_WORDS {
        return tokens.join(" ");
    }
    let hits: Vec<usize> = tokens.iter().map(|token| overlap(token, terms)).collect();
    // Window scores; of the best windows, the middle one, so the matches sit
    // in the middle of the snippet rather than at an edge.
    let mut scores = Vec::with_capacity(tokens.len() - SNIPPET_WORDS + 1);
    let mut current: usize = hits[..SNIPPET_WORDS].iter().sum();
    scores.push(current);
    for start in 1..=tokens.len() - SNIPPET_WORDS {
        current = current + hits[start + SNIPPET_WORDS - 1] - hits[start - 1];
        scores.push(current);
    }
    let best = scores.iter().copied().max().unwrap_or(0);
    let start = if best == 0 {
        0
    } else {
        let tied: Vec<usize> = (0..scores.len()).filter(|start| scores[*start] == best).collect();
        tied[tied.len() / 2]
    };
    let end = start + SNIPPET_WORDS;
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&tokens[start..end].join(" "));
    if end < tokens.len() {
        out.push('…');
    }
    out
}
