//! The semantic index (Phase 1 Prompt 16, ADR 0024): chunks of frame and
//! transcript text, their members, and their vectors in `chunk_vec` (the
//! model search uses) and `chunk_vec_next` (a new model being built).
//!
//! Every write here runs on the writer, in one transaction per call. A
//! chunk is only stored while every frame or transcript it was made from
//! still exists, so a forget that runs between the chunker's read and its
//! write cannot leave the forgotten text in a chunk. Deleting a frame or a
//! transcript deletes every chunk it is a member of, with the chunk's
//! vectors, in the deleting transaction ([`drop_chunks_for`]).

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{statement_error, StatementError};
use crate::DbError;

/// Vector length of `chunk_vec` (migration 0007).
pub const VECTOR_DIM: usize = 384;
/// Most chunks stored by one call.
pub const MAX_CHUNKS_PER_WRITE: usize = 4_096;
/// Most vectors stored by one call: the `DbWriter` batch.
pub const MAX_VECTORS_PER_WRITE: usize = 64;
/// Longest chunk text, in bytes.
pub const MAX_CHUNK_TEXT: usize = 64 * 1024;
/// Most members of one chunk.
pub const MAX_CHUNK_MEMBERS: usize = 1_024;
/// Default and allowed range of the vector cap.
pub const DEFAULT_VECTOR_CAP: u64 = 2_000_000;

fn invalid() -> StatementError {
    StatementError::Db(DbError::Invalid)
}

/// What a chunk was made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IndexSource {
    /// A captured frame's scrubbed text.
    Frame,
    /// A transcript's scrubbed text.
    Transcript,
}

impl IndexSource {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Frame => "frame",
            Self::Transcript => "transcript",
        }
    }
}

/// A frame for the chunker. `Debug` leaves out the title and text.
#[derive(Clone, PartialEq, Eq)]
pub struct FrameForIndex {
    pub id: i64,
    pub ts: i64,
    pub app_id: i64,
    pub monitor_id: i64,
    /// The app's display name.
    pub app: String,
    /// Scrubbed window title.
    pub title: Option<String>,
    /// Scrubbed text; empty when the frame has none.
    pub text: String,
}

impl std::fmt::Debug for FrameForIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrameForIndex")
            .field("id", &self.id)
            .field("ts", &self.ts)
            .field("app_id", &self.app_id)
            .field("text_len", &self.text.len())
            .finish_non_exhaustive()
    }
}

/// A transcript for the chunker. `Debug` leaves out the text.
#[derive(Clone, PartialEq, Eq)]
pub struct TranscriptForIndex {
    pub id: i64,
    pub start_ts: i64,
    pub end_ts: i64,
    /// The audio device (0 when the audio row is gone).
    pub device_id: i64,
    pub meeting_id: Option<i64>,
    /// The speaker of the transcript's longest diarization turn.
    pub speaker_id: Option<i64>,
    /// Scrubbed text.
    pub text: String,
}

impl std::fmt::Debug for TranscriptForIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TranscriptForIndex")
            .field("id", &self.id)
            .field("start_ts", &self.start_ts)
            .field("speaker_id", &self.speaker_id)
            .field("text_len", &self.text.len())
            .finish_non_exhaustive()
    }
}

/// A chunk to store. `Debug` leaves out the text.
#[derive(Clone, PartialEq, Eq)]
pub struct NewChunk {
    pub source: IndexSource,
    /// Recency for the indexer: the newest member's time.
    pub ts: i64,
    /// What is embedded: scrubbed text, with the app and title for a frame.
    pub text: String,
    /// Model tokens, prefix and special tokens included.
    pub token_count: u32,
    /// Ids of the frames or transcripts the text came from.
    pub members: Vec<i64>,
    /// A near-duplicate frame: the members join every chunk this earlier
    /// frame is a member of, instead of a new chunk, when it has any.
    pub join: Option<i64>,
}

impl std::fmt::Debug for NewChunk {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NewChunk")
            .field("source", &self.source)
            .field("ts", &self.ts)
            .field("token_count", &self.token_count)
            .field("members", &self.members)
            .field("join", &self.join)
            .finish_non_exhaustive()
    }
}

/// One chunker round: chunks and how far it has read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkBatch {
    pub chunks: Vec<NewChunk>,
    /// Every frame up to this id has been read.
    pub frames_done: Option<i64>,
    /// Every transcript up to this id has been read.
    pub transcripts_done: Option<i64>,
}

/// What a chunk write did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkWriteOutcome {
    pub stored: u64,
    /// Near-duplicate frames that joined an earlier frame's chunks.
    pub merged: u64,
    /// Chunks dropped because a member was deleted meanwhile.
    pub dropped: u64,
}

/// A chunk waiting for a vector. `Debug` leaves out the text.
#[derive(Clone, PartialEq, Eq)]
pub struct PendingChunk {
    pub id: i64,
    pub ts: i64,
    pub text: String,
}

impl std::fmt::Debug for PendingChunk {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingChunk")
            .field("id", &self.id)
            .field("ts", &self.ts)
            .field("text_len", &self.text.len())
            .finish()
    }
}

/// What a vector write did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VectorWriteOutcome {
    /// Vectors stored.
    pub stored: u64,
    /// Chunks whose vectors the cap dropped (oldest first).
    pub capped: u64,
}

/// `index_state`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexState {
    /// The model of the vectors search uses.
    pub model_id: Option<String>,
    /// A model being built in `chunk_vec_next`.
    pub next_model_id: Option<String>,
    pub frames_done: i64,
    pub transcripts_done: i64,
    /// Vectors dropped by the cap since the last reindex.
    pub capped: u64,
    /// Rows in `chunk_vec`.
    pub vectors: u64,
    /// Rows in `chunk_vec_next`.
    pub next_vectors: u64,
}

/// Counts for health: `indexed / total`. No content.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexProgress {
    /// Chunks.
    pub total: u64,
    /// Chunks with a vector search can use.
    pub indexed: u64,
    /// Chunks waiting for one.
    pub pending: u64,
    /// Chunks refused by the embedder's scrubber check.
    pub refused: u64,
    /// Chunks whose vector the cap dropped.
    pub capped: u64,
    /// Chunks with a vector from the model being built.
    pub next_indexed: u64,
    pub model_id: Option<String>,
    pub next_model_id: Option<String>,
    /// Frames and transcripts not yet read by the chunker.
    pub sources_waiting: u64,
    /// Capture time of the oldest work waiting: a chunk with no vector (not
    /// refused or capped), or a frame or transcript not chunked yet.
    pub oldest_waiting_ts: Option<i64>,
}

/// Audio chunks not transcribed yet, for health. No content.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranscribeBacklog {
    /// Chunks `queued` or `pending`.
    pub chunks: u64,
    /// Start of the oldest of them.
    pub oldest_start_ts: Option<i64>,
}

pub(crate) fn transcribe_backlog(conn: &Connection) -> Result<TranscribeBacklog, StatementError> {
    let (chunks, oldest): (i64, Option<i64>) = conn
        .query_row(
            "SELECT count(*), min(start_ts) FROM audio_chunks WHERE transcribe_state <> 'done'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|err| statement_error(&err))?;
    Ok(TranscribeBacklog { chunks: u64::try_from(chunks).unwrap_or(0), oldest_start_ts: oldest })
}

/// A nearest-neighbour hit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VectorHit {
    pub chunk_id: i64,
    pub source: IndexSource,
    /// The chunk's first member.
    pub source_id: i64,
    pub ts: i64,
    /// L2 distance; for unit vectors `2 - 2·cosine`.
    pub distance: f64,
}

// ---- Reads ----

pub(crate) fn index_state(conn: &Connection) -> Result<IndexState, StatementError> {
    conn.query_row(
        "SELECT model_id, next_model_id, frames_done, transcripts_done, capped, vectors,
                next_vectors
         FROM index_state WHERE id = 1",
        [],
        |row| {
            Ok(IndexState {
                model_id: row.get(0)?,
                next_model_id: row.get(1)?,
                frames_done: row.get(2)?,
                transcripts_done: row.get(3)?,
                capped: row.get::<_, i64>(4)?.try_into().unwrap_or(0),
                vectors: row.get::<_, i64>(5)?.try_into().unwrap_or(0),
                next_vectors: row.get::<_, i64>(6)?.try_into().unwrap_or(0),
            })
        },
    )
    .map_err(|err| statement_error(&err))
}

pub(crate) fn frames_for_index(
    conn: &Connection,
    after: i64,
    limit: usize,
) -> Result<Vec<FrameForIndex>, StatementError> {
    let mut statement = conn
        .prepare_cached(
            "SELECT f.id, f.ts, f.app_id, f.monitor_id, a.display_name, f.window_title,
                    COALESCE(t.text, '')
             FROM frames f
             JOIN apps a ON a.id = f.app_id
             LEFT JOIN frame_text t ON t.frame_id = f.id
             WHERE f.id > ?1 ORDER BY f.id LIMIT ?2",
        )
        .map_err(|err| statement_error(&err))?;
    let limit = i64::try_from(limit).map_err(|_| invalid())?;
    let rows = statement
        .query_map(params![after, limit], |row| {
            Ok(FrameForIndex {
                id: row.get(0)?,
                ts: row.get(1)?,
                app_id: row.get(2)?,
                monitor_id: row.get(3)?,
                app: row.get(4)?,
                title: row.get(5)?,
                text: row.get(6)?,
            })
        })
        .map_err(|err| statement_error(&err))?
        .collect::<Result<_, _>>()
        .map_err(|err| statement_error(&err));
    rows
}

/// The frame before `before` from the same app on the same monitor, with
/// its text: what a new frame is compared with for near-duplicates.
pub(crate) fn previous_frame(
    conn: &Connection,
    app_id: i64,
    monitor_id: i64,
    before: i64,
) -> Result<Option<(i64, String)>, StatementError> {
    conn.query_row(
        "SELECT f.id, COALESCE(t.text, '') FROM frames f
         LEFT JOIN frame_text t ON t.frame_id = f.id
         WHERE f.app_id = ?1 AND f.monitor_id = ?2 AND f.id < ?3
         ORDER BY f.id DESC LIMIT 1",
        params![app_id, monitor_id, before],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(|err| statement_error(&err))
}

pub(crate) fn transcripts_for_index(
    conn: &Connection,
    after: i64,
    limit: usize,
) -> Result<Vec<TranscriptForIndex>, StatementError> {
    let mut statement = conn
        .prepare_cached(
            "SELECT t.id, t.start_ts, t.end_ts, COALESCE(c.device_id, 0), c.meeting_id,
                    (SELECT d.speaker_id FROM diarization_turns d
                     WHERE d.transcript_id = t.id
                     ORDER BY d.end_ts - d.start_ts DESC, d.id LIMIT 1),
                    t.text
             FROM transcripts t
             LEFT JOIN audio_chunks c ON c.id = t.chunk_id
             WHERE t.id > ?1 ORDER BY t.id LIMIT ?2",
        )
        .map_err(|err| statement_error(&err))?;
    let limit = i64::try_from(limit).map_err(|_| invalid())?;
    let rows = statement
        .query_map(params![after, limit], |row| {
            Ok(TranscriptForIndex {
                id: row.get(0)?,
                start_ts: row.get(1)?,
                end_ts: row.get(2)?,
                device_id: row.get(3)?,
                meeting_id: row.get(4)?,
                speaker_id: row.get(5)?,
                text: row.get(6)?,
            })
        })
        .map_err(|err| statement_error(&err))?
        .collect::<Result<_, _>>()
        .map_err(|err| statement_error(&err));
    rows
}

/// Whether `model` writes to `chunk_vec` (it is the search model, or there
/// is none yet) rather than `chunk_vec_next`.
fn is_current(state: &IndexState, model: &str) -> bool {
    state.model_id.as_deref().is_none_or(|current| current == model)
}

/// Up to `limit` chunks with no vector from `model`, most recent first.
pub(crate) fn pending_chunks(
    conn: &Connection,
    model: &str,
    limit: usize,
) -> Result<Vec<PendingChunk>, StatementError> {
    let state = index_state(conn)?;
    let sql = if is_current(&state, model) {
        "SELECT id, ts, text FROM chunks WHERE embedded_at IS NULL AND skip IS NULL
         ORDER BY ts DESC, id DESC LIMIT ?1"
    } else {
        "SELECT id, ts, text FROM chunks WHERE next_embedded_at IS NULL AND skip IS NULL
         ORDER BY ts DESC, id DESC LIMIT ?1"
    };
    let mut statement = conn.prepare_cached(sql).map_err(|err| statement_error(&err))?;
    let limit = i64::try_from(limit).map_err(|_| invalid())?;
    let rows = statement
        .query_map(params![limit], |row| {
            Ok(PendingChunk { id: row.get(0)?, ts: row.get(1)?, text: row.get(2)? })
        })
        .map_err(|err| statement_error(&err))?
        .collect::<Result<_, _>>()
        .map_err(|err| statement_error(&err));
    rows
}

pub(crate) fn count(conn: &Connection, sql: &str) -> Result<u64, StatementError> {
    let value: i64 =
        conn.query_row(sql, [], |row| row.get(0)).map_err(|err| statement_error(&err))?;
    Ok(u64::try_from(value).unwrap_or(0))
}

pub(crate) fn index_progress(conn: &Connection) -> Result<IndexProgress, StatementError> {
    let state = index_state(conn)?;
    let waiting = |sql: &str, after: i64| -> Result<u64, StatementError> {
        let value: i64 = conn
            .query_row(sql, params![after], |row| row.get(0))
            .map_err(|err| statement_error(&err))?;
        Ok(u64::try_from(value).unwrap_or(0))
    };
    let frames_waiting = waiting("SELECT count(*) FROM frames WHERE id > ?1", state.frames_done)?;
    let oldest = |sql: &str, after: Option<i64>| -> Result<Option<i64>, StatementError> {
        let row = match after {
            Some(after) => conn.query_row(sql, params![after], |row| row.get(0)),
            None => conn.query_row(sql, [], |row| row.get(0)),
        };
        row.map_err(|err| statement_error(&err))
    };
    let oldest_waiting_ts = [
        oldest("SELECT min(ts) FROM chunks WHERE embedded_at IS NULL AND skip IS NULL", None)?,
        oldest("SELECT min(ts) FROM frames WHERE id > ?1", Some(state.frames_done))?,
        oldest(
            "SELECT min(start_ts) FROM transcripts WHERE id > ?1",
            Some(state.transcripts_done),
        )?,
    ]
    .into_iter()
    .flatten()
    .min();
    let transcripts_waiting =
        waiting("SELECT count(*) FROM transcripts WHERE id > ?1", state.transcripts_done)?;
    Ok(IndexProgress {
        total: count(conn, "SELECT count(*) FROM chunks")?,
        indexed: state.vectors,
        pending: count(
            conn,
            "SELECT count(*) FROM chunks WHERE embedded_at IS NULL AND skip IS NULL",
        )?,
        refused: count(conn, "SELECT count(*) FROM chunks WHERE skip = 'refused'")?,
        capped: count(conn, "SELECT count(*) FROM chunks WHERE skip = 'capped'")?,
        next_indexed: state.next_vectors,
        model_id: state.model_id,
        next_model_id: state.next_model_id,
        sources_waiting: frames_waiting + transcripts_waiting,
        oldest_waiting_ts,
    })
}

pub(crate) fn vector_blob(vector: &[f32]) -> Result<Vec<u8>, StatementError> {
    if vector.len() != VECTOR_DIM || vector.iter().any(|value| !value.is_finite()) {
        return Err(invalid());
    }
    Ok(vector.iter().flat_map(|value| value.to_le_bytes()).collect())
}

/// The `k` chunks nearest `query` among `model`'s vectors. Empty when
/// `model` is not the search model: vectors from different models are not
/// comparable.
pub(crate) fn nearest(
    conn: &Connection,
    model: &str,
    query: &[f32],
    k: usize,
) -> Result<Vec<VectorHit>, StatementError> {
    let state = index_state(conn)?;
    if state.model_id.as_deref() != Some(model) || k == 0 {
        return Ok(Vec::new());
    }
    let blob = vector_blob(query)?;
    let k = i64::try_from(k.min(4_096)).map_err(|_| invalid())?;
    let mut statement = conn
        .prepare_cached(
            "SELECT v.chunk_id, v.distance, c.source, c.source_id, c.ts
             FROM (SELECT chunk_id, distance FROM chunk_vec
                   WHERE embedding MATCH ?1 AND k = ?2) v
             JOIN chunks c ON c.id = v.chunk_id
             ORDER BY v.distance",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = statement
        .query_map(params![blob, k], |row| {
            let source: String = row.get(2)?;
            Ok(VectorHit {
                chunk_id: row.get(0)?,
                distance: row.get(1)?,
                source: if source == "frame" {
                    IndexSource::Frame
                } else {
                    IndexSource::Transcript
                },
                source_id: row.get(3)?,
                ts: row.get(4)?,
            })
        })
        .map_err(|err| statement_error(&err))?
        .collect::<Result<_, _>>()
        .map_err(|err| statement_error(&err));
    rows
}

// ---- Writes ----

pub(crate) fn validate_chunks(batch: &ChunkBatch) -> Result<(), DbError> {
    if batch.chunks.len() > MAX_CHUNKS_PER_WRITE {
        return Err(DbError::Invalid);
    }
    let bad = |chunk: &NewChunk| {
        chunk.text.trim().is_empty()
            || chunk.text.len() > MAX_CHUNK_TEXT
            || chunk.token_count == 0
            || chunk.token_count > 512
            || chunk.members.is_empty()
            || chunk.members.len() > MAX_CHUNK_MEMBERS
            || (chunk.join.is_some() && chunk.source != IndexSource::Frame)
    };
    if batch.chunks.iter().any(bad)
        || batch.frames_done.is_some_and(|id| id < 0)
        || batch.transcripts_done.is_some_and(|id| id < 0)
    {
        return Err(DbError::Invalid);
    }
    Ok(())
}

fn exists(conn: &Connection, source: IndexSource, id: i64) -> Result<bool, StatementError> {
    let sql = match source {
        IndexSource::Frame => "SELECT 1 FROM frames WHERE id = ?1",
        IndexSource::Transcript => "SELECT 1 FROM transcripts WHERE id = ?1",
    };
    let found: Option<i64> = conn
        .prepare_cached(sql)
        .and_then(|mut statement| statement.query_row(params![id], |row| row.get(0)).optional())
        .map_err(|err| statement_error(&err))?;
    Ok(found.is_some())
}

/// Stores a chunker round in one transaction. A chunk any of whose members
/// no longer exists is dropped: it may hold the deleted text.
pub(crate) fn write_chunks(
    conn: &Connection,
    batch: &ChunkBatch,
) -> Result<ChunkWriteOutcome, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let mut outcome = ChunkWriteOutcome::default();
    for chunk in &batch.chunks {
        let mut all = true;
        for member in &chunk.members {
            if !exists(&tx, chunk.source, *member)? {
                all = false;
                break;
            }
        }
        if !all {
            outcome.dropped += 1;
            continue;
        }
        if let Some(previous) = chunk.join {
            if join_previous(&tx, previous, chunk)? {
                outcome.merged += 1;
                continue;
            }
        }
        let source = chunk.source.as_str();
        tx.prepare_cached(
            "INSERT INTO chunks (source, source_id, ts, text, token_count)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .and_then(|mut statement| {
            statement.execute(params![
                source,
                chunk.members[0],
                chunk.ts,
                chunk.text,
                chunk.token_count
            ])
        })
        .map_err(|err| statement_error(&err))?;
        let id = tx.last_insert_rowid();
        for member in &chunk.members {
            add_member(&tx, id, chunk.source, *member)?;
        }
        outcome.stored += 1;
    }
    if let Some(done) = batch.frames_done {
        tx.execute(
            "UPDATE index_state SET frames_done = max(frames_done, ?1) WHERE id = 1",
            params![done],
        )
        .map_err(|err| statement_error(&err))?;
    }
    if let Some(done) = batch.transcripts_done {
        tx.execute(
            "UPDATE index_state SET transcripts_done = max(transcripts_done, ?1) WHERE id = 1",
            params![done],
        )
        .map_err(|err| statement_error(&err))?;
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(outcome)
}

fn add_member(
    conn: &Connection,
    chunk: i64,
    source: IndexSource,
    member: i64,
) -> Result<(), StatementError> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO chunk_members (chunk_id, source, source_id) VALUES (?1, ?2, ?3)",
    )
    .and_then(|mut statement| statement.execute(params![chunk, source.as_str(), member]))
    .map_err(|err| statement_error(&err))?;
    Ok(())
}

/// Adds `chunk`'s frames to every chunk frame `previous` is a member of.
/// False when `previous` is gone or has no chunk.
fn join_previous(
    conn: &Connection,
    previous: i64,
    chunk: &NewChunk,
) -> Result<bool, StatementError> {
    if !exists(conn, IndexSource::Frame, previous)? {
        return Ok(false);
    }
    let targets: Vec<i64> = conn
        .prepare_cached(
            "SELECT chunk_id FROM chunk_members WHERE source = 'frame' AND source_id = ?1",
        )
        .and_then(|mut statement| {
            statement.query_map(params![previous], |row| row.get(0))?.collect::<Result<_, _>>()
        })
        .map_err(|err| statement_error(&err))?;
    for target in &targets {
        for member in &chunk.members {
            add_member(conn, *target, IndexSource::Frame, *member)?;
        }
        // The newest member's time, so the cap drops what is really oldest.
        conn.prepare_cached("UPDATE chunks SET ts = max(ts, ?2) WHERE id = ?1")
            .and_then(|mut statement| statement.execute(params![target, chunk.ts]))
            .map_err(|err| statement_error(&err))?;
    }
    Ok(!targets.is_empty())
}

pub(crate) fn validate_vectors(model: &str, vectors: &[(i64, Vec<f32>)]) -> Result<(), DbError> {
    let model_ok = !model.is_empty()
        && model.len() <= 128
        && model.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte));
    if !model_ok
        || vectors.len() > MAX_VECTORS_PER_WRITE
        || vectors
            .iter()
            .any(|(_, vector)| vector.len() != VECTOR_DIM || vector.iter().any(|v| !v.is_finite()))
    {
        return Err(DbError::Invalid);
    }
    Ok(())
}

/// Stores `model`'s vectors: into `chunk_vec` when `model` is the search
/// model (or the first model), otherwise into `chunk_vec_next`. Then holds
/// the index to `cap` vectors, dropping the oldest chunks' vectors.
pub(crate) fn store_vectors(
    conn: &Connection,
    model: &str,
    vectors: &[(i64, Vec<f32>)],
    at: i64,
    cap: u64,
) -> Result<VectorWriteOutcome, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let state = index_state(&tx)?;
    let current = is_current(&state, model);
    if state.model_id.is_none() {
        tx.execute("UPDATE index_state SET model_id = ?1 WHERE id = 1", params![model])
            .map_err(|err| statement_error(&err))?;
    }
    if !current && state.next_model_id.as_deref() != Some(model) {
        // A different model was being built: abandon it.
        clear_next(&tx)?;
        tx.execute("UPDATE index_state SET next_model_id = ?1 WHERE id = 1", params![model])
            .map_err(|err| statement_error(&err))?;
    }
    let (wanted, insert, mark) = if current {
        (
            "SELECT 1 FROM chunks WHERE id = ?1 AND embedded_at IS NULL AND skip IS NULL",
            "INSERT INTO chunk_vec (chunk_id, embedding) VALUES (?1, ?2)",
            "UPDATE chunks SET embedded_at = ?2, model_id = ?3 WHERE id = ?1",
        )
    } else {
        (
            "SELECT 1 FROM chunks WHERE id = ?1 AND next_embedded_at IS NULL AND skip IS NULL",
            "INSERT INTO chunk_vec_next (chunk_id, embedding) VALUES (?1, ?2)",
            "UPDATE chunks SET next_embedded_at = ?2 WHERE id = ?1 AND ?3 IS NOT NULL",
        )
    };
    let mut outcome = VectorWriteOutcome::default();
    {
        let mut wanted = tx.prepare_cached(wanted).map_err(|err| statement_error(&err))?;
        let mut insert = tx.prepare_cached(insert).map_err(|err| statement_error(&err))?;
        let mut mark = tx.prepare_cached(mark).map_err(|err| statement_error(&err))?;
        for (chunk, vector) in vectors {
            // A chunk deleted, refused, or capped meanwhile gets no vector.
            let still: Option<i64> = wanted
                .query_row(params![chunk], |row| row.get(0))
                .optional()
                .map_err(|err| statement_error(&err))?;
            if still.is_none() {
                continue;
            }
            insert
                .execute(params![chunk, vector_blob(vector)?])
                .map_err(|err| statement_error(&err))?;
            mark.execute(params![chunk, at, model]).map_err(|err| statement_error(&err))?;
            outcome.stored += 1;
        }
    }
    let counter = if current {
        "UPDATE index_state SET vectors = vectors + ?1 WHERE id = 1"
    } else {
        "UPDATE index_state SET next_vectors = next_vectors + ?1 WHERE id = 1"
    };
    tx.execute(counter, params![i64::try_from(outcome.stored).map_err(|_| invalid())?])
        .map_err(|err| statement_error(&err))?;
    outcome.capped = enforce_cap(&tx, cap)?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(outcome)
}

/// Deletes `chunk`'s vectors from both tables and keeps the counts in
/// `index_state` in step.
fn delete_vectors(conn: &Connection, chunk: i64) -> Result<(), StatementError> {
    for (delete, counter) in [
        (
            "DELETE FROM chunk_vec WHERE chunk_id = ?1",
            "UPDATE index_state SET vectors = max(vectors - ?1, 0) WHERE id = 1",
        ),
        (
            "DELETE FROM chunk_vec_next WHERE chunk_id = ?1",
            "UPDATE index_state SET next_vectors = max(next_vectors - ?1, 0) WHERE id = 1",
        ),
    ] {
        let removed = conn
            .prepare_cached(delete)
            .and_then(|mut statement| statement.execute(params![chunk]))
            .map_err(|err| statement_error(&err))?;
        if removed > 0 {
            conn.prepare_cached(counter)
                .and_then(|mut statement| {
                    statement.execute(params![i64::try_from(removed).unwrap_or(i64::MAX)])
                })
                .map_err(|err| statement_error(&err))?;
        }
    }
    Ok(())
}

/// Deletes the oldest `limit` vectors. The chunk text stays: vectors follow
/// the storage cap, and text is a later class.
pub(crate) fn drop_oldest_vectors(conn: &Connection, limit: i64) -> Result<u64, StatementError> {
    let ids: Vec<i64> = {
        let mut stmt = conn
            .prepare(
                "SELECT v.chunk_id FROM chunk_vec v
                 JOIN chunks c ON c.id = v.chunk_id
                 ORDER BY c.ts, v.chunk_id
                 LIMIT ?1",
            )
            .map_err(|err| statement_error(&err))?;
        let rows = stmt
            .query_map(params![limit], |row| row.get(0))
            .map_err(|err| statement_error(&err))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))?
    };
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    for id in &ids {
        delete_vectors(&tx, *id)?;
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    u64::try_from(ids.len()).map_err(|_| StatementError::Db(crate::DbError::Operation))
}

fn clear_next(conn: &Connection) -> Result<(), StatementError> {
    conn.execute_batch(
        "DELETE FROM chunk_vec_next;
         UPDATE chunks SET next_embedded_at = NULL WHERE next_embedded_at IS NOT NULL;
         UPDATE index_state SET next_model_id = NULL, next_vectors = 0 WHERE id = 1;",
    )
    .map_err(|err| statement_error(&err))
}

/// Drops the oldest chunks' vectors until neither table holds more than
/// `cap`. Their text stays keyword-searchable; they are marked `capped` so
/// they are not embedded again.
fn enforce_cap(conn: &Connection, cap: u64) -> Result<u64, StatementError> {
    let state = index_state(conn)?;
    let excess = state.vectors.max(state.next_vectors).saturating_sub(cap);
    if excess == 0 {
        return Ok(0);
    }
    let oldest: Vec<i64> = {
        let mut statement = conn
            .prepare_cached(
                "SELECT id FROM chunks
                 WHERE embedded_at IS NOT NULL OR next_embedded_at IS NOT NULL
                 ORDER BY ts, id LIMIT ?1",
            )
            .map_err(|err| statement_error(&err))?;
        let limit = i64::try_from(excess).map_err(|_| invalid())?;
        let rows = statement
            .query_map(params![limit], |row| row.get(0))
            .map_err(|err| statement_error(&err))?
            .collect::<Result<_, _>>()
            .map_err(|err| statement_error(&err))?;
        rows
    };
    for chunk in &oldest {
        delete_vectors(conn, *chunk)?;
        conn.execute(
            "UPDATE chunks SET embedded_at = NULL, next_embedded_at = NULL, model_id = NULL,
                               skip = 'capped'
             WHERE id = ?1",
            params![chunk],
        )
        .map_err(|err| statement_error(&err))?;
    }
    let dropped = u64::try_from(oldest.len()).unwrap_or(u64::MAX);
    conn.execute(
        "UPDATE index_state SET capped = capped + ?1 WHERE id = 1",
        params![i64::try_from(dropped).unwrap_or(i64::MAX)],
    )
    .map_err(|err| statement_error(&err))?;
    Ok(dropped)
}

/// Marks `chunk` refused by the embedder's scrubber check: no vector now or
/// later; its text stays keyword-searchable.
pub(crate) fn refuse_chunk(conn: &Connection, chunk: i64) -> Result<(), StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    delete_vectors(&tx, chunk)?;
    tx.execute(
        "UPDATE chunks SET skip = 'refused', embedded_at = NULL, next_embedded_at = NULL,
                           model_id = NULL
         WHERE id = ?1",
        params![chunk],
    )
    .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))
}

/// Makes `model` the search model. When it was being built in
/// `chunk_vec_next`, every chunk must have a vector there; then the old
/// vectors are deleted and the new ones take their place, in one
/// transaction. Returns how many old vectors were deleted.
pub(crate) fn activate(conn: &Connection, model: &str) -> Result<u64, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let state = index_state(&tx)?;
    if state.model_id.as_deref() == Some(model) {
        return Ok(0);
    }
    if state.model_id.is_none() {
        tx.execute("UPDATE index_state SET model_id = ?1 WHERE id = 1", params![model])
            .map_err(|err| statement_error(&err))?;
        tx.commit().map_err(|err| statement_error(&err))?;
        return Ok(0);
    }
    let missing =
        count(&tx, "SELECT count(*) FROM chunks WHERE next_embedded_at IS NULL AND skip IS NULL")?;
    if state.next_model_id.as_deref() != Some(model) || missing > 0 {
        return Err(StatementError::Db(DbError::Constraint));
    }
    let removed = state.vectors;
    tx.execute_batch(
        "DELETE FROM chunk_vec;
         INSERT INTO chunk_vec (chunk_id, embedding)
             SELECT chunk_id, embedding FROM chunk_vec_next;
         DELETE FROM chunk_vec_next;",
    )
    .map_err(|err| statement_error(&err))?;
    tx.execute(
        "UPDATE chunks SET embedded_at = next_embedded_at, model_id = ?1, next_embedded_at = NULL
         WHERE skip IS NULL",
        params![model],
    )
    .map_err(|err| statement_error(&err))?;
    tx.execute(
        "UPDATE index_state SET model_id = ?1, next_model_id = NULL, vectors = next_vectors,
                                next_vectors = 0
         WHERE id = 1",
        params![model],
    )
    .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(removed)
}

/// `reindex`: deletes every chunk and vector and starts the chunker again
/// from the first frame and transcript. Search falls back to keywords until
/// vectors exist again.
pub(crate) fn reset_index(conn: &Connection) -> Result<u64, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let chunks = count(&tx, "SELECT count(*) FROM chunks")?;
    tx.execute_batch(
        "DELETE FROM chunk_vec;
         DELETE FROM chunk_vec_next;
         DELETE FROM chunk_members;
         DELETE FROM chunks;
         UPDATE index_state SET model_id = NULL, next_model_id = NULL, frames_done = 0,
                                transcripts_done = 0, capped = 0, vectors = 0, next_vectors = 0
         WHERE id = 1;",
    )
    .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(chunks)
}

/// Deletes every chunk `id` (a frame or transcript being deleted) is a
/// member of, with its vectors, inside the caller's transaction. Then pulls
/// the chunker's position back to the newest remaining row, because SQLite
/// reuses the highest rowids after the newest rows are deleted.
pub(crate) fn drop_chunks_for(
    conn: &Connection,
    source: IndexSource,
    id: i64,
) -> Result<(), StatementError> {
    // Members, and (for chunks written before 0007, which have none) the
    // chunk's own source columns.
    let chunks: Vec<i64> = conn
        .prepare_cached(
            "SELECT chunk_id FROM chunk_members WHERE source = ?1 AND source_id = ?2
             UNION SELECT id FROM chunks WHERE source = ?1 AND source_id = ?2",
        )
        .and_then(|mut statement| {
            let rows = statement
                .query_map(params![source.as_str(), id], |row| row.get(0))?
                .collect::<Result<_, _>>();
            rows
        })
        .map_err(|err| statement_error(&err))?;
    for chunk in chunks {
        delete_vectors(conn, chunk)?;
        conn.prepare_cached("DELETE FROM chunks WHERE id = ?1")
            .and_then(|mut statement| statement.execute(params![chunk]))
            .map_err(|err| statement_error(&err))?;
    }
    Ok(())
}

/// After a batch of deletes: no chunker position past the newest row.
pub(crate) fn clamp_positions(
    conn: &Connection,
    source: IndexSource,
) -> Result<(), StatementError> {
    let sql = match source {
        IndexSource::Frame => {
            "UPDATE index_state SET frames_done =
                 min(frames_done, COALESCE((SELECT max(id) FROM frames), 0))
             WHERE id = 1"
        }
        IndexSource::Transcript => {
            "UPDATE index_state SET transcripts_done =
                 min(transcripts_done, COALESCE((SELECT max(id) FROM transcripts), 0))
             WHERE id = 1"
        }
    };
    conn.execute(sql, []).map_err(|err| statement_error(&err))?;
    Ok(())
}
