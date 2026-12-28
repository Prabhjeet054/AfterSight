//! Reading audio data (Prompt 13): transcript search and timeline, meeting
//! listing and detail, and chunk lookup.
//!
//! Every query runs on the read pool under a deadline, pages by keyset (never
//! by offset), and binds user text to `MATCH` only after the Phase 0
//! sanitizer has quoted it. Nothing here reads a voiceprint: speakers appear
//! as an id and a display label only.

use std::time::Duration;

use aftersight_core::{AudioChunkId, MeetingId, SpeakerId, TranscriptId};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::error::{statement_error, DbError};
use crate::reader::DbReader;
use crate::rows::{MeetingReason, MeetingRow, SpeakerSource};
use crate::search::{parse_query, preview, Parsed, SEARCH_TIMEOUT};

/// Largest page any audio listing returns.
pub const AUDIO_PAGE_MAX: i64 = 200;

/// The display label of speaker `s`, or NULL with no speaker: the user's name,
/// "You", or "Speaker N" (as [`crate::SpeakerRow::display_label`]).
macro_rules! speaker_columns {
    () => {
        "s.id, CASE WHEN s.id IS NULL THEN NULL WHEN s.label IS NOT NULL THEN s.label
                    WHEN s.is_self = 1 THEN 'You' ELSE 'Speaker ' || s.ordinal END,
         s.ordinal, CASE WHEN s.label IS NOT NULL THEN 1 ELSE 0 END"
    };
}

/// The speaker of transcript `t`: the one with the longest turn in it.
macro_rules! speaker_join {
    () => {
        "LEFT JOIN speakers s ON s.id = (
            SELECT dt.speaker_id FROM diarization_turns dt
            WHERE dt.transcript_id = t.id AND dt.speaker_id IS NOT NULL
            ORDER BY dt.end_ts - dt.start_ts DESC, dt.id LIMIT 1)"
    };
}

pub(crate) use {speaker_columns, speaker_join};

/// Transcripts with any turn by speaker `?`, or every transcript when NULL.
macro_rules! speaker_filter {
    ($n:literal) => {
        concat!(
            "(?",
            $n,
            " IS NULL OR EXISTS (SELECT 1 FROM diarization_turns f
              WHERE f.transcript_id = t.id AND f.speaker_id = ?",
            $n,
            "))"
        )
    };
}

const TRANSCRIPT_MATCH: &str = concat!(
    "SELECT t.id, t.start_ts, t.end_ts, c.meeting_id, t.chunk_id,
            snippet(transcript_fts, 0, '', '', '…', 32), bm25(transcript_fts), ",
    speaker_columns!(),
    " FROM transcript_fts
      JOIN transcripts t ON t.id = transcript_fts.rowid
      LEFT JOIN audio_chunks c ON c.id = t.chunk_id ",
    speaker_join!(),
    " WHERE transcript_fts MATCH ?1 AND t.start_ts >= ?2 AND t.start_ts <= ?3 AND ",
    speaker_filter!("4"),
    " AND (?5 IS NULL OR bm25(transcript_fts) > ?5
           OR (bm25(transcript_fts) = ?5 AND t.id > ?6))
      ORDER BY bm25(transcript_fts), t.id
      LIMIT ?7"
);

const TRANSCRIPT_TIMELINE: &str = concat!(
    "SELECT t.id, t.start_ts, t.end_ts, c.meeting_id, t.chunk_id, t.text, 0.0, ",
    speaker_columns!(),
    " FROM transcripts t
      LEFT JOIN audio_chunks c ON c.id = t.chunk_id ",
    speaker_join!(),
    " WHERE t.start_ts >= ?1 AND t.start_ts <= ?2 AND ",
    speaker_filter!("3"),
    " ORDER BY t.start_ts DESC, t.id DESC
      LIMIT ?4"
);

const TRANSCRIPT_TIMELINE_CURSOR: &str = concat!(
    "SELECT t.id, t.start_ts, t.end_ts, c.meeting_id, t.chunk_id, t.text, 0.0, ",
    speaker_columns!(),
    " FROM transcripts t
      LEFT JOIN audio_chunks c ON c.id = t.chunk_id ",
    speaker_join!(),
    " WHERE t.start_ts >= ?1 AND t.start_ts <= ?2 AND ",
    speaker_filter!("3"),
    " AND (t.start_ts < ?4 OR (t.start_ts = ?4 AND t.id < ?5))
      ORDER BY t.start_ts DESC, t.id DESC
      LIMIT ?6"
);

/// A meeting row and its transcript count.
macro_rules! meeting_columns {
    () => {
        "SELECT m.id, m.app_bundle_id, m.title, m.started_at, m.ended_at,
                m.consent_ack_id, m.detection_reason,
                (SELECT count(*) FROM audio_chunks c JOIN transcripts t ON t.chunk_id = c.id
                 WHERE c.meeting_id = m.id),
                m.cloud_stt_provider_id
         FROM meetings m"
    };
}

const MEETING: &str = concat!(meeting_columns!(), " WHERE m.id = ?1");

const MEETINGS: &str = concat!(
    meeting_columns!(),
    "
     WHERE m.started_at <= ?2 AND (m.ended_at IS NULL OR m.ended_at >= ?1)
       AND (?3 IS NULL OR m.started_at < ?3 OR (m.started_at = ?3 AND m.id < ?4))
     ORDER BY m.started_at DESC, m.id DESC
     LIMIT ?5"
);

const MEETING_TURNS: &str = concat!(
    "SELECT t.id, t.start_ts, t.end_ts, t.text, ",
    speaker_columns!(),
    " FROM audio_chunks c
      JOIN transcripts t ON t.chunk_id = c.id ",
    speaker_join!(),
    " WHERE c.meeting_id = ?1
        AND (?2 IS NULL OR t.start_ts > ?2 OR (t.start_ts = ?2 AND t.id > ?3))
      ORDER BY t.start_ts, t.id
      LIMIT ?4"
);

const CHUNK: &str = "
SELECT c.id, c.meeting_id, c.start_ts, c.end_ts, d.kind,
       c.media_path IS NOT NULL AND s.shredded_at IS NULL
FROM audio_chunks c
JOIN audio_devices d ON d.id = c.device_id
JOIN audio_segments s ON s.id = c.segment_id
WHERE c.id = ?1";

/// Where the next transcript page starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TranscriptCursor {
    /// Continue a full-text page: the `bm25` value and id of the last hit.
    Rank {
        /// `bm25` score.
        rank: f64,
        /// Tie break.
        id: TranscriptId,
    },
    /// Continue a timeline page (newest first).
    Time {
        /// Start of the last hit, Unix milliseconds.
        ts: i64,
        /// Tie break.
        id: TranscriptId,
    },
}

/// A transcript search, or the transcript timeline when `q` is empty.
///
/// [`Debug`] prints the type name only: `q` is user text.
pub struct TranscriptQuery {
    /// User query, parsed by the Phase 0 sanitizer. Empty lists the timeline.
    pub q: String,
    /// Inclusive start, Unix milliseconds.
    pub from: Option<i64>,
    /// Inclusive end, Unix milliseconds.
    pub to: Option<i64>,
    /// Only segments with a turn by this speaker.
    pub speaker: Option<SpeakerId>,
    /// Page size, 1 through [`AUDIO_PAGE_MAX`].
    pub limit: i64,
    /// From a previous page of the same kind.
    pub cursor: Option<TranscriptCursor>,
    /// Deadline. Absent uses [`SEARCH_TIMEOUT`].
    pub timeout: Option<Duration>,
}

impl std::fmt::Debug for TranscriptQuery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TranscriptQuery")
    }
}

impl TranscriptQuery {
    /// A query for `q`, 50 a page, no filters.
    #[must_use]
    pub fn new(q: impl Into<String>) -> Self {
        Self {
            q: q.into(),
            from: None,
            to: None,
            speaker: None,
            limit: 50,
            cursor: None,
            timeout: None,
        }
    }
}

/// A speaker as a response may show it: an id and a label, never a voiceprint.
#[derive(Clone, PartialEq, Eq)]
pub struct SpeakerLabel {
    /// The row.
    pub id: SpeakerId,
    /// The user's name for them, "You", or "Speaker N".
    pub label: String,
    /// "Speaker {ordinal}" when the user has not named them.
    pub ordinal: u32,
    /// True when `label` is a name the user gave, not "You" or "Speaker N".
    pub named: bool,
}

impl SpeakerLabel {
    /// A label built from text alone, for tests and fakes. "You" and
    /// "Speaker N" are not user-given names.
    #[must_use]
    pub fn from_text(id: SpeakerId, label: String) -> Self {
        let ordinal = label
            .strip_prefix("Speaker ")
            .and_then(|rest| rest.parse().ok())
            .filter(|ordinal: &u32| *ordinal >= 1)
            .unwrap_or(1);
        let named = label != "You" && !label.starts_with("Speaker ");
        Self { id, label, ordinal, named }
    }

    /// What MCP may show. A user-given name becomes `Speaker N` unless
    /// `share_names` is on.
    #[must_use]
    pub fn mcp_label(&self, share_names: bool) -> String {
        if share_names || !self.named {
            self.label.clone()
        } else {
            let mut out = String::from("Speaker ");
            out.push_str(&self.ordinal.to_string());
            out
        }
    }
}

impl std::fmt::Debug for SpeakerLabel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SpeakerLabel").field("id", &self.id).finish_non_exhaustive()
    }
}

/// One transcript hit. [`Debug`] omits the text and the label.
pub struct TranscriptHit {
    /// The segment.
    pub id: TranscriptId,
    /// Unix milliseconds.
    pub start_ts: i64,
    /// Unix milliseconds.
    pub end_ts: i64,
    /// The meeting it was heard in.
    pub meeting: Option<MeetingId>,
    /// The audio it came from, while the audio is kept.
    pub chunk: Option<AudioChunkId>,
    /// Scrubbed: `snippet()` for a match, the first 32 words for the timeline.
    pub snippet: String,
    /// `bm25` (lower is closer); `0.0` on the timeline.
    pub rank: f64,
    /// Who said most of it.
    pub speaker: Option<SpeakerLabel>,
}

impl std::fmt::Debug for TranscriptHit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TranscriptHit")
            .field("id", &self.id)
            .field("start_ts", &self.start_ts)
            .field("meeting", &self.meeting)
            .finish_non_exhaustive()
    }
}

/// A page of transcript hits.
#[derive(Debug)]
pub struct TranscriptPage {
    /// Rank order for a match, newest first for the timeline.
    pub hits: Vec<TranscriptHit>,
    /// Present when another page may exist.
    pub next: Option<TranscriptCursor>,
}

/// Where the next meeting page starts (newest first).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeetingCursor {
    /// Start of the last meeting, Unix milliseconds.
    pub started_at: i64,
    /// Tie break.
    pub id: MeetingId,
}

/// A meeting in a listing.
#[derive(Debug)]
pub struct MeetingSummary {
    /// The meeting row.
    pub meeting: MeetingRow,
    /// Transcript segments kept for it.
    pub transcripts: u64,
}

/// A page of meetings, newest first.
#[derive(Debug)]
pub struct MeetingPage {
    /// The meetings.
    pub meetings: Vec<MeetingSummary>,
    /// Present when another page may exist.
    pub next: Option<MeetingCursor>,
}

/// Where the next page of a meeting's turns starts (oldest first).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnCursor {
    /// Start of the last turn, Unix milliseconds.
    pub ts: i64,
    /// Tie break.
    pub id: TranscriptId,
}

/// What was said in a meeting, one transcript segment at a time.
/// [`Debug`] omits the text and the label.
pub struct MeetingTurn {
    /// The segment.
    pub id: TranscriptId,
    /// Unix milliseconds.
    pub start_ts: i64,
    /// Unix milliseconds.
    pub end_ts: i64,
    /// Scrubbed text.
    pub text: String,
    /// Who said most of it.
    pub speaker: Option<SpeakerLabel>,
}

impl std::fmt::Debug for MeetingTurn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MeetingTurn")
            .field("id", &self.id)
            .field("start_ts", &self.start_ts)
            .finish_non_exhaustive()
    }
}

/// A meeting and one page of its turns, in time order.
#[derive(Debug)]
pub struct MeetingDetail {
    /// The meeting row.
    pub meeting: MeetingRow,
    /// Transcript segments stored for it, in all.
    pub transcripts: u64,
    /// This page of turns.
    pub turns: Vec<MeetingTurn>,
    /// Present when more turns may exist.
    pub next: Option<TurnCursor>,
}

/// A stored chunk, without its key or path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioChunkInfo {
    /// The chunk.
    pub id: AudioChunkId,
    /// The meeting it was heard in.
    pub meeting: Option<MeetingId>,
    /// Unix milliseconds.
    pub start_ts: i64,
    /// Unix milliseconds.
    pub end_ts: i64,
    /// Microphone or system audio.
    pub source: SpeakerSource,
    /// The file exists and its hour's key was not shredded.
    pub playable: bool,
}

fn limit_ok(limit: i64) -> Result<i64, DbError> {
    if (1..=AUDIO_PAGE_MAX).contains(&limit) {
        Ok(limit.saturating_add(1))
    } else {
        Err(DbError::Invalid)
    }
}

fn range(from: Option<i64>, to: Option<i64>) -> Result<(i64, i64), DbError> {
    let (from, to) = (from.unwrap_or(i64::MIN), to.unwrap_or(i64::MAX));
    if from > to {
        return Err(DbError::Invalid);
    }
    Ok((from, to))
}

fn deadline(timeout: Option<Duration>) -> Result<Duration, DbError> {
    let timeout = timeout.unwrap_or(SEARCH_TIMEOUT);
    if timeout.is_zero() {
        Err(DbError::Invalid)
    } else {
        Ok(timeout)
    }
}

fn speaker_at(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<SpeakerLabel>> {
    let id: Option<i64> = row.get(index)?;
    let label: Option<String> = row.get(index + 1)?;
    let ordinal: Option<i64> = row.get(index + 2)?;
    let named: Option<i64> = row.get(index + 3)?;
    Ok(match (id, label) {
        (Some(id), Some(label)) => Some(SpeakerLabel {
            id: SpeakerId::from(id),
            label,
            ordinal: u32::try_from(ordinal.unwrap_or(1)).unwrap_or(1),
            named: named.unwrap_or(0) != 0,
        }),
        _ => None,
    })
}

fn split_more<T>(mut rows: Vec<T>, fetch: i64) -> (Vec<T>, bool) {
    let more = usize::try_from(fetch).is_ok_and(|width| rows.len() == width);
    if more {
        rows.pop();
    }
    (rows, more)
}

enum TranscriptRequest {
    Empty,
    Timeline { cursor: Option<(i64, i64)> },
    Match { expr: String, cursor: Option<(f64, i64)> },
}

fn transcript_request(query: &TranscriptQuery) -> Result<TranscriptRequest, DbError> {
    Ok(match parse_query(&query.q)? {
        Parsed::Empty => TranscriptRequest::Empty,
        Parsed::Timeline => TranscriptRequest::Timeline {
            cursor: match query.cursor {
                None => None,
                Some(TranscriptCursor::Time { ts, id }) => Some((ts, id.as_raw())),
                Some(TranscriptCursor::Rank { .. }) => return Err(DbError::Invalid),
            },
        },
        Parsed::Match(expr) => TranscriptRequest::Match {
            expr,
            cursor: match query.cursor {
                None => None,
                Some(TranscriptCursor::Rank { rank, id }) if rank.is_finite() => {
                    Some((rank, id.as_raw()))
                }
                Some(_) => return Err(DbError::Invalid),
            },
        },
    })
}

fn transcript_rows(
    conn: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
    timeline: bool,
) -> Result<Vec<TranscriptHit>, DbError> {
    let mut stmt = conn.prepare(sql).map_err(|err| statement_error(&err).into_db())?;
    let rows = stmt
        .query_map(args, |row| {
            let text: String = row.get(5)?;
            Ok(TranscriptHit {
                id: TranscriptId::from(row.get::<_, i64>(0)?),
                start_ts: row.get(1)?,
                end_ts: row.get(2)?,
                meeting: row.get::<_, Option<i64>>(3)?.map(MeetingId::from),
                chunk: row.get::<_, Option<i64>>(4)?.map(AudioChunkId::from),
                snippet: if timeline { preview(&text) } else { text },
                rank: row.get(6)?,
                speaker: speaker_at(row, 7)?,
            })
        })
        .map_err(|err| statement_error(&err).into_db())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err).into_db())
}

fn run_transcripts(
    conn: &Connection,
    request: &TranscriptRequest,
    window: (i64, i64),
    speaker: Option<i64>,
    fetch: i64,
) -> Result<TranscriptPage, DbError> {
    let (from, to) = window;
    match request {
        TranscriptRequest::Empty => Ok(TranscriptPage { hits: Vec::new(), next: None }),
        TranscriptRequest::Timeline { cursor } => {
            let rows = match cursor {
                None => transcript_rows(
                    conn,
                    TRANSCRIPT_TIMELINE,
                    params![from, to, speaker, fetch],
                    true,
                )?,
                Some((ts, id)) => transcript_rows(
                    conn,
                    TRANSCRIPT_TIMELINE_CURSOR,
                    params![from, to, speaker, ts, id, fetch],
                    true,
                )?,
            };
            let (hits, more) = split_more(rows, fetch);
            let next = more
                .then(|| {
                    hits.last().map(|hit| TranscriptCursor::Time { ts: hit.start_ts, id: hit.id })
                })
                .flatten();
            Ok(TranscriptPage { hits, next })
        }
        TranscriptRequest::Match { expr, cursor } => {
            let (rank, id) = cursor.map_or((None, None), |(rank, id)| (Some(rank), Some(id)));
            let rows = transcript_rows(
                conn,
                TRANSCRIPT_MATCH,
                params![expr, from, to, speaker, rank, id, fetch],
                false,
            )?;
            let (hits, more) = split_more(rows, fetch);
            let next = more
                .then(|| {
                    hits.last().map(|hit| TranscriptCursor::Rank { rank: hit.rank, id: hit.id })
                })
                .flatten();
            Ok(TranscriptPage { hits, next })
        }
    }
}

fn meeting_row(row: &Row<'_>) -> rusqlite::Result<(MeetingRow, u64)> {
    let reason: String = row.get(6)?;
    let count: i64 = row.get(7)?;
    let reason = MeetingReason::parse(&reason).ok_or(rusqlite::Error::InvalidQuery)?;
    Ok((
        MeetingRow {
            id: MeetingId::from(row.get::<_, i64>(0)?),
            app_bundle_id: row.get(1)?,
            title: row.get(2)?,
            started_at: row.get(3)?,
            ended_at: row.get(4)?,
            consent_ack_id: row.get(5)?,
            reason,
            cloud_stt_provider_id: row.get(8)?,
        },
        u64::try_from(count).unwrap_or(0),
    ))
}

fn meetings_page(
    conn: &Connection,
    window: (i64, i64),
    cursor: Option<MeetingCursor>,
    fetch: i64,
) -> Result<MeetingPage, DbError> {
    let (at, id) = cursor.map_or((None, None), |c| (Some(c.started_at), Some(c.id.as_raw())));
    let mut stmt = conn.prepare(MEETINGS).map_err(|err| statement_error(&err).into_db())?;
    let rows = stmt
        .query_map(params![window.0, window.1, at, id, fetch], meeting_row)
        .map_err(|err| statement_error(&err).into_db())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| DbError::Integrity)?;
    let (rows, more) = split_more(rows, fetch);
    let meetings: Vec<MeetingSummary> = rows
        .into_iter()
        .map(|(meeting, transcripts)| MeetingSummary { meeting, transcripts })
        .collect();
    let next = more
        .then(|| {
            meetings
                .last()
                .map(|m| MeetingCursor { started_at: m.meeting.started_at, id: m.meeting.id })
        })
        .flatten();
    Ok(MeetingPage { meetings, next })
}

fn meeting_detail(
    conn: &Connection,
    meeting: MeetingId,
    cursor: Option<TurnCursor>,
    fetch: i64,
) -> Result<Option<MeetingDetail>, DbError> {
    let row = conn
        .query_row(MEETING, params![meeting.as_raw()], meeting_row)
        .optional()
        .map_err(|_| DbError::Integrity)?;
    let Some((row, transcripts)) = row else {
        return Ok(None);
    };
    let (ts, id) = cursor.map_or((None, None), |c| (Some(c.ts), Some(c.id.as_raw())));
    let mut stmt = conn.prepare(MEETING_TURNS).map_err(|err| statement_error(&err).into_db())?;
    let turns = stmt
        .query_map(params![meeting.as_raw(), ts, id, fetch], |row| {
            Ok(MeetingTurn {
                id: TranscriptId::from(row.get::<_, i64>(0)?),
                start_ts: row.get(1)?,
                end_ts: row.get(2)?,
                text: row.get(3)?,
                speaker: speaker_at(row, 4)?,
            })
        })
        .map_err(|err| statement_error(&err).into_db())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| statement_error(&err).into_db())?;
    let (turns, more) = split_more(turns, fetch);
    let next =
        more.then(|| turns.last().map(|t| TurnCursor { ts: t.start_ts, id: t.id })).flatten();
    Ok(Some(MeetingDetail { meeting: row, transcripts, turns, next }))
}

fn chunk_info(conn: &Connection, chunk: AudioChunkId) -> Result<Option<AudioChunkInfo>, DbError> {
    let row = conn
        .query_row(CHUNK, params![chunk.as_raw()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, bool>(5)?,
            ))
        })
        .optional()
        .map_err(|err| statement_error(&err).into_db())?;
    let Some((id, meeting, start_ts, end_ts, kind, playable)) = row else {
        return Ok(None);
    };
    Ok(Some(AudioChunkInfo {
        id: AudioChunkId::from(id),
        meeting: meeting.map(MeetingId::from),
        start_ts,
        end_ts,
        source: SpeakerSource::parse(&kind).ok_or(DbError::Integrity)?,
        playable,
    }))
}

impl DbReader {
    /// Searches transcripts, or lists them newest first when `q` is empty.
    ///
    /// # Errors
    ///
    /// [`DbError::Invalid`] for a bad limit, range, cursor, or query;
    /// [`DbError::Timeout`] past the deadline.
    pub async fn transcripts(&self, query: TranscriptQuery) -> Result<TranscriptPage, DbError> {
        let fetch = limit_ok(query.limit)?;
        let window = range(query.from, query.to)?;
        let timeout = deadline(query.timeout)?;
        let request = transcript_request(&query)?;
        if matches!(request, TranscriptRequest::Empty) {
            return Ok(TranscriptPage { hits: Vec::new(), next: None });
        }
        let speaker = query.speaker.map(SpeakerId::as_raw);
        self.read_timeout(timeout, move |conn| {
            run_transcripts(conn, &request, window, speaker, fetch)
        })
        .await
    }

    /// Meetings that overlap `[from, to]`, newest first.
    ///
    /// # Errors
    ///
    /// [`DbError::Invalid`] for a bad limit or range; [`DbError::Timeout`].
    pub async fn meetings_page(
        &self,
        from: Option<i64>,
        to: Option<i64>,
        limit: i64,
        cursor: Option<MeetingCursor>,
    ) -> Result<MeetingPage, DbError> {
        let fetch = limit_ok(limit)?;
        let window = range(from, to)?;
        self.read_timeout(SEARCH_TIMEOUT, move |conn| meetings_page(conn, window, cursor, fetch))
            .await
    }

    /// A meeting and one page of its turns, oldest first. `None` when there
    /// is no such meeting.
    ///
    /// # Errors
    ///
    /// [`DbError::Invalid`] for a bad limit; [`DbError::Timeout`].
    pub async fn meeting_detail(
        &self,
        meeting: MeetingId,
        limit: i64,
        cursor: Option<TurnCursor>,
    ) -> Result<Option<MeetingDetail>, DbError> {
        let fetch = limit_ok(limit)?;
        self.read_timeout(SEARCH_TIMEOUT, move |conn| meeting_detail(conn, meeting, cursor, fetch))
            .await
    }

    /// A stored chunk's metadata. `None` when there is no such chunk.
    ///
    /// # Errors
    ///
    /// [`DbError::Timeout`] past the deadline.
    pub async fn audio_chunk(
        &self,
        chunk: AudioChunkId,
    ) -> Result<Option<AudioChunkInfo>, DbError> {
        self.read_timeout(SEARCH_TIMEOUT, move |conn| chunk_info(conn, chunk)).await
    }
}
