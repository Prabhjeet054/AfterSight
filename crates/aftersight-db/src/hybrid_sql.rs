//! Statements for hybrid search. Every value is a bound parameter; the
//! filters are written once as macros and shared by the keyword lists, the
//! semantic pre-filter, its selectivity estimate, and the resolution of
//! vector hits to frames and transcripts.
//!
//! Filter parameters, by name:
//! - `:screen`, `:audio`: 1 to search that source, 0 not to;
//! - `:from`, `:to`: inclusive time range, Unix milliseconds;
//! - `:app`: bundle id or display name, or NULL;
//! - `:speaker`: a speaker id (transcripts with a turn by them), or NULL;
//! - `:fmax`, `:tmax`, `:cmax`: the newest frame, transcript and chunk id
//!   when the first page ran, so later pages rank the same rows.

use crate::audio_read::{speaker_columns, speaker_join};

/// A frame passes the filters.
macro_rules! frame_filter {
    () => {
        ":screen AND f.ts >= :from AND f.ts <= :to AND f.id <= :fmax
         AND (:app IS NULL OR f.app_id IN
              (SELECT id FROM apps WHERE bundle_id = :app OR display_name = :app))"
    };
}

/// A transcript passes the filters. `app` matches the meeting's app.
macro_rules! transcript_filter {
    () => {
        ":audio AND t.start_ts >= :from AND t.start_ts <= :to AND t.id <= :tmax
         AND (:app IS NULL OR EXISTS (
              SELECT 1 FROM audio_chunks ac JOIN meetings mt ON mt.id = ac.meeting_id
              WHERE ac.id = t.chunk_id
                AND (mt.app_bundle_id = :app OR mt.app_bundle_id IN
                     (SELECT bundle_id FROM apps WHERE display_name = :app))))
         AND (:speaker IS NULL OR EXISTS (
              SELECT 1 FROM diarization_turns d
              WHERE d.transcript_id = t.id AND d.speaker_id = :speaker))"
    };
}

/// Chunk ids with a frame member and a transcript member that pass.
macro_rules! filtered_chunks {
    () => {
        concat!(
            "SELECT m.chunk_id FROM frames f
             JOIN chunk_members m ON m.source = 'frame' AND m.source_id = f.id
             WHERE m.chunk_id <= :cmax AND ",
            frame_filter!(),
            " UNION ALL
             SELECT m.chunk_id FROM transcripts t
             JOIN chunk_members m ON m.source = 'transcript' AND m.source_id = t.id
             WHERE m.chunk_id <= :cmax AND ",
            transcript_filter!()
        )
    };
}

/// Frames matching `:expr`, best `bm25` first, at most `:depth`.
pub(crate) const FRAME_KEYWORD: &str = concat!(
    "SELECT f.id, f.ts FROM frame_text_fts
     JOIN frames f ON f.id = frame_text_fts.rowid
     WHERE frame_text_fts MATCH :expr AND ",
    frame_filter!(),
    " ORDER BY bm25(frame_text_fts), f.id
     LIMIT :depth"
);

/// Transcripts matching `:expr`, best `bm25` first, at most `:depth`.
pub(crate) const TRANSCRIPT_KEYWORD: &str = concat!(
    "SELECT t.id, t.start_ts FROM transcript_fts
     JOIN transcripts t ON t.id = transcript_fts.rowid
     WHERE transcript_fts MATCH :expr AND ",
    transcript_filter!(),
    " ORDER BY bm25(transcript_fts), t.id
     LIMIT :depth"
);

/// How many member rows pass the filters, counted up to `:cap`.
pub(crate) const ESTIMATE: &str =
    concat!("SELECT count(*) FROM (", filtered_chunks!(), " LIMIT :cap)");

/// The `:k` nearest vectors. sqlite-vec allows no `ORDER BY` but
/// `distance`, and SQLite would push an outer one into the KNN: the caller
/// sorts by distance, then chunk id.
pub(crate) const KNN: &str =
    "SELECT chunk_id, distance FROM chunk_vec WHERE embedding MATCH :vector AND k = :k";

/// The `:k` nearest among chunks with a member that passes the filters
/// (`chunk_id IN (...)` is pushed into sqlite-vec). Unordered, as [`KNN`].
pub(crate) const KNN_PREFILTER: &str = concat!(
    "SELECT chunk_id, distance FROM chunk_vec
     WHERE embedding MATCH :vector AND k = :k AND chunk_id IN (",
    filtered_chunks!(),
    ")"
);

/// The members of chunks `:ids` (a JSON array) that pass the filters:
/// chunk, source, item id, item time, and a transcript's text (to pick the
/// segment of a turn that best matches the query).
pub(crate) const RESOLVE: &str = concat!(
    "SELECT m.chunk_id, 'frame', f.id, f.ts, NULL FROM chunk_members m
     JOIN frames f ON m.source = 'frame' AND f.id = m.source_id
     WHERE m.chunk_id IN (SELECT value FROM json_each(:ids)) AND m.chunk_id <= :cmax AND ",
    frame_filter!(),
    " UNION ALL
     SELECT m.chunk_id, 'transcript', t.id, t.start_ts, t.text FROM chunk_members m
     JOIN transcripts t ON m.source = 'transcript' AND t.id = m.source_id
     WHERE m.chunk_id IN (SELECT value FROM json_each(:ids)) AND m.chunk_id <= :cmax AND ",
    transcript_filter!()
);

pub(crate) const MAX_FRAME: &str = "SELECT COALESCE(max(id), 0) FROM frames";
pub(crate) const MAX_TRANSCRIPT: &str = "SELECT COALESCE(max(id), 0) FROM transcripts";
pub(crate) const MAX_CHUNK: &str = "SELECT COALESCE(max(id), 0) FROM chunks";

/// One frame for a hit.
pub(crate) const FRAME_ROW: &str = "
SELECT f.id, f.ts, a.display_name, f.window_title, a.bundle_id
FROM frames f JOIN apps a ON a.id = f.app_id
WHERE f.id = ?1";

/// One transcript for a hit, with the speaker of its longest turn.
pub(crate) const TRANSCRIPT_ROW: &str = concat!(
    "SELECT t.id, t.start_ts, t.end_ts, c.meeting_id, t.chunk_id, ",
    speaker_columns!(),
    " FROM transcripts t
      LEFT JOIN audio_chunks c ON c.id = t.chunk_id ",
    speaker_join!(),
    " WHERE t.id = ?1"
);

/// `snippet()` of a keyword hit.
pub(crate) const FRAME_SNIPPET: &str = "
SELECT snippet(frame_text_fts, -1, '', '', '…', 32) FROM frame_text_fts
WHERE frame_text_fts MATCH ?1 AND rowid = ?2";

pub(crate) const TRANSCRIPT_SNIPPET: &str = "
SELECT snippet(transcript_fts, 0, '', '', '…', 32) FROM transcript_fts
WHERE transcript_fts MATCH ?1 AND rowid = ?2";

/// The start of a hit's text, when no snippet matched.
pub(crate) const FRAME_TEXT: &str =
    "SELECT substr(text, 1, 2000) FROM frame_text WHERE frame_id = ?1";
pub(crate) const TRANSCRIPT_TEXT: &str = "SELECT text FROM transcripts WHERE id = ?1";

/// A semantic hit's chunk, for its snippet.
pub(crate) const CHUNK_TEXT: &str = "SELECT source, text FROM chunks WHERE id = ?1";
