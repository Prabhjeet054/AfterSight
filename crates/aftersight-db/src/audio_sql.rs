//! Audio rows: one-hour `audio_segments` with their own wrapped keys, devices
//! known by the hash of their OS id, and speech chunks.
//!
//! Audio segments are independent of screen `segments`: their keys are wrapped
//! under the audio root (`KeyClass::AudioRoot`), so audio can be shredded on
//! its own, shorter schedule (`keep_audio_days`, Prompt 29).

use aftersight_core::{AudioChunkId, MeetingId, SegmentId};
use aftersight_crypto::{
    unwrap_audio_segment_key, wrap_audio_segment_key, DerivedKey, MediaKeyId, WrappedSegmentKey,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::error::{statement_error, StatementError};
use crate::lifecycle::{hour_end, hour_start};
use crate::rows::{AudioChunkWrite, ChunkTranscriptWrite, OpenedAudioChunk, OpenedSegmentKey};
use crate::store::require_text;
use crate::DbError;

/// Marks an audio key id (byte 8), so it never equals a screen key id for the
/// same segment number.
const AUDIO_KEY_MARK: u8 = b'a';

/// The ASM1 key id of audio segment `segment`: its id, big-endian, then the
/// audio mark. Not secret.
#[must_use]
pub fn audio_key_id(segment: SegmentId) -> MediaKeyId {
    let mut bytes = [0_u8; MediaKeyId::LEN];
    let raw = segment.as_raw().to_be_bytes();
    bytes[..raw.len()].copy_from_slice(&raw);
    bytes[raw.len()] = AUDIO_KEY_MARK;
    MediaKeyId::new(bytes)
}

/// The open audio hour for `ts`, creating it with a wrapped key when needed.
pub(crate) fn audio_segment_for(
    conn: &Connection,
    audio_root: &DerivedKey,
    ts: i64,
) -> Result<SegmentId, StatementError> {
    let (start, end) = (hour_start(ts), hour_end(ts));
    let found: Option<i64> = conn
        .query_row(
            "SELECT id FROM audio_segments
             WHERE started_at = ?1 AND ended_at = ?2
               AND shredded_at IS NULL AND wrapped_key IS NOT NULL
             LIMIT 1",
            params![start, end],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    if let Some(id) = found {
        return Ok(SegmentId::from_raw(id));
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let id: i64 = tx
        .query_row(
            "INSERT INTO audio_segments (started_at, ended_at) VALUES (?1, ?2) RETURNING id",
            params![start, end],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    let segment = SegmentId::from_raw(id);
    let (key, wrapped) = wrap_audio_segment_key(audio_root, segment)
        .map_err(|_| StatementError::Db(DbError::Operation))?;
    drop(key);
    tx.execute(
        "UPDATE audio_segments SET wrapped_key = ?1 WHERE id = ?2",
        params![wrapped.as_bytes().as_slice(), id],
    )
    .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(segment)
}

fn unwrap_stored(
    audio_root: &DerivedKey,
    segment: SegmentId,
    blob: &[u8],
) -> Result<OpenedSegmentKey, StatementError> {
    let wrapped =
        WrappedSegmentKey::from_bytes(blob).map_err(|_| StatementError::Db(DbError::Operation))?;
    let key = unwrap_audio_segment_key(audio_root, segment, &wrapped)
        .map_err(|_| StatementError::Db(DbError::Operation))?;
    Ok(OpenedSegmentKey { segment_id: segment, key, key_id: audio_key_id(segment) })
}

/// Opens the audio key for the hour that contains `ts`, creating the segment
/// when needed. For writing new chunks.
pub(crate) fn open_audio_segment(
    conn: &Connection,
    audio_root: &DerivedKey,
    ts: i64,
) -> Result<OpenedSegmentKey, StatementError> {
    let segment = audio_segment_for(conn, audio_root, ts)?;
    let blob: Vec<u8> = conn
        .query_row(
            "SELECT wrapped_key FROM audio_segments WHERE id = ?1",
            params![segment.as_raw()],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    unwrap_stored(audio_root, segment, &blob)
}

/// Opens the key and path of a stored chunk, for playback and the backfill.
/// Never creates anything. An unknown chunk, a chunk without a file, or a
/// shredded segment is [`DbError::Invalid`].
pub(crate) fn open_audio_chunk(
    conn: &Connection,
    audio_root: &DerivedKey,
    chunk: AudioChunkId,
) -> Result<OpenedAudioChunk, StatementError> {
    type Row = (
        i64,
        Option<String>,
        Option<Vec<u8>>,
        i64,
        i64,
        i64,
        String,
        String,
        Option<Vec<u8>>,
        Option<i64>,
    );
    let row: Option<Row> = conn
        .query_row(
            "SELECT c.segment_id, c.media_path, s.wrapped_key, c.start_ts, c.end_ts,
                    c.vad_speech_ms, d.uid_hash, d.kind, c.vad_spans, c.meeting_id
             FROM audio_chunks c
             JOIN audio_segments s ON s.id = c.segment_id
             JOIN audio_devices d ON d.id = c.device_id
             WHERE c.id = ?1 AND s.shredded_at IS NULL",
            params![chunk.as_raw()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ))
            },
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    let Some((
        segment,
        Some(media_path),
        Some(blob),
        start_ts,
        end_ts,
        speech_ms,
        uid_hash,
        kind,
        spans,
        meeting,
    )) = row
    else {
        return Err(StatementError::Db(DbError::Invalid));
    };
    let key = unwrap_stored(audio_root, SegmentId::from_raw(segment), &blob)?;
    Ok(OpenedAudioChunk {
        chunk,
        key,
        media_path,
        start_ts,
        end_ts,
        vad_speech_ms: speech_ms,
        device_uid_hash: uid_hash,
        device_kind: kind,
        vad_spans: spans.as_deref().map_or_else(Vec::new, decode_spans),
        meeting: meeting.map(MeetingId::from_raw),
    })
}

/// The `audio_devices` row for a device hash, created on first sight. The
/// stored name is a generic label for the kind, never the device's own name
/// (device names often hold a person's name).
pub(crate) fn upsert_audio_device(
    conn: &Connection,
    uid_hash: &str,
    kind: &str,
    seen_at: i64,
) -> Result<i64, StatementError> {
    let valid_hash = uid_hash.len() == 64
        && uid_hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let label = match kind {
        "mic" => "Microphone",
        "system" => "System audio",
        _ => return Err(StatementError::Db(DbError::Invalid)),
    };
    if !valid_hash {
        return Err(StatementError::Db(DbError::Invalid));
    }
    conn.query_row(
        "INSERT INTO audio_devices (kind, uid_hash, display_name, last_seen) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(uid_hash) DO UPDATE SET last_seen = max(last_seen, excluded.last_seen)
         RETURNING id",
        params![kind, uid_hash, label, seen_at],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

pub(crate) fn validate_audio_chunk(chunk: &AudioChunkWrite) -> Result<(), DbError> {
    if chunk.id.as_raw() <= 0
        || chunk.end_ts < chunk.start_ts
        || chunk.vad_speech_ms < 0
        || chunk.device_id <= 0
    {
        return Err(DbError::Invalid);
    }
    require_text(&chunk.media_path, 1, 512)?;
    if chunk.vad_spans.len() > MAX_SPANS || chunk.vad_spans.iter().any(|(start, end)| end < start) {
        return Err(DbError::Invalid);
    }
    let normal = chunk
        .media_path
        .split('/')
        .all(|part| !part.is_empty() && part != "." && part != ".." && !part.contains('\\'));
    if !normal
        || !chunk.media_path.starts_with("audio/")
        || std::path::Path::new(&chunk.media_path).extension().is_none_or(|ext| ext != "asm")
    {
        return Err(DbError::Invalid);
    }
    Ok(())
}

/// Inserts a batch of chunks in one transaction; each row in its own
/// savepoint, so one bad row fails alone.
pub(crate) fn commit_audio_batch(
    conn: &Connection,
    chunks: &[AudioChunkWrite],
) -> Result<Vec<Result<AudioChunkId, DbError>>, StatementError> {
    let mut tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        match insert_one_chunk(&mut tx, chunk) {
            Ok(id) => out.push(Ok(id)),
            Err(StatementError::Fatal(kind)) => return Err(StatementError::Fatal(kind)),
            Err(StatementError::Db(err)) => out.push(Err(err)),
        }
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(out)
}

fn insert_one_chunk(
    tx: &mut Transaction<'_>,
    chunk: &AudioChunkWrite,
) -> Result<AudioChunkId, StatementError> {
    validate_audio_chunk(chunk).map_err(StatementError::Db)?;
    let savepoint = tx.savepoint().map_err(|err| statement_error(&err))?;
    let id: i64 = savepoint
        .query_row(
            "INSERT INTO audio_chunks (
                id, device_id, segment_id, start_ts, end_ts, media_path, codec, vad_speech_ms,
                meeting_id, transcribe_state, vad_spans
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'opus', ?7, ?8, 'queued', ?9)
             RETURNING id",
            params![
                chunk.id.as_raw(),
                chunk.device_id,
                chunk.segment_id.as_raw(),
                chunk.start_ts,
                chunk.end_ts,
                chunk.media_path,
                chunk.vad_speech_ms,
                chunk.meeting_id,
                encode_spans(&chunk.vad_spans),
            ],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    savepoint.commit().map_err(|err| statement_error(&err))?;
    Ok(AudioChunkId::from_raw(id))
}

/// Most VAD spans stored per chunk (a 30 s chunk has at most 1,000 frames).
const MAX_SPANS: usize = 1_000;
/// Longest transcript segment text, bytes.
const MAX_TRANSCRIPT_TEXT: usize = 16 * 1024;

/// Most speakers one chunk may name.
const MAX_CHUNK_SPEAKERS: usize = 32;

fn encode_spans(spans: &[(u32, u32)]) -> Vec<u8> {
    spans
        .iter()
        .flat_map(|(start, end)| start.to_le_bytes().into_iter().chain(end.to_le_bytes()))
        .collect()
}

fn decode_spans(bytes: &[u8]) -> Vec<(u32, u32)> {
    bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|pair| {
            let start = u32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]);
            let end = u32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]);
            (start, end)
        })
        .collect()
}

pub(crate) fn validate_transcript(transcript: &ChunkTranscriptWrite) -> Result<(), DbError> {
    if transcript.chunk.as_raw() <= 0
        || !matches!(transcript.engine, "whisper" | "parakeet" | "cloud:openai" | "cloud:deepgram")
    {
        return Err(DbError::Invalid);
    }
    require_text(&transcript.model_id, 1, 128)?;
    if transcript.speakers.len() > MAX_CHUNK_SPEAKERS {
        return Err(DbError::Invalid);
    }
    for speaker in &transcript.speakers {
        crate::speaker_sql::validate_speaker(speaker)?;
    }
    for segment in &transcript.segments {
        require_text(&segment.text, 1, MAX_TRANSCRIPT_TEXT)?;
        if segment.end_ts < segment.start_ts
            || segment.avg_logprob.is_some_and(|value| !value.is_finite())
            || segment.speaker.is_some_and(|index| index >= transcript.speakers.len())
            || segment
                .speaker_confidence
                .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err(DbError::Invalid);
        }
    }
    Ok(())
}

/// Stores a chunk's transcript in one transaction: every segment, its
/// `transcript_fts` row, and its `diarization_turns` row (speaker `NULL` when
/// unknown); the chunk's speakers (created on first use) and their
/// voiceprints; and the chunk's `done` state. A chunk that is unknown or
/// already done is refused, so a transcript is never stored twice.
pub(crate) fn insert_transcript(
    conn: &Connection,
    transcript: &ChunkTranscriptWrite,
) -> Result<Vec<i64>, StatementError> {
    validate_transcript(transcript).map_err(StatementError::Db)?;
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let changed = tx
        .execute(
            "UPDATE audio_chunks SET transcribe_state = 'done'
             WHERE id = ?1 AND transcribe_state <> 'done'",
            params![transcript.chunk.as_raw()],
        )
        .map_err(|err| statement_error(&err))?;
    if changed != 1 {
        return Err(StatementError::Db(DbError::Invalid));
    }
    let chunk_start: i64 = tx
        .query_row(
            "SELECT start_ts FROM audio_chunks WHERE id = ?1",
            params![transcript.chunk.as_raw()],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    let speakers = crate::speaker_sql::resolve_speakers(
        &tx,
        &transcript.speakers,
        transcript.chunk.as_raw(),
        chunk_start,
    )?;
    let mut ids = Vec::with_capacity(transcript.segments.len());
    for segment in &transcript.segments {
        let id: i64 = tx
            .query_row(
                "INSERT INTO transcripts (
                    chunk_id, start_ts, end_ts, text, engine, model_id, avg_logprob, redaction_count
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 RETURNING id",
                params![
                    transcript.chunk.as_raw(),
                    segment.start_ts,
                    segment.end_ts,
                    segment.text,
                    transcript.engine,
                    transcript.model_id,
                    segment.avg_logprob.map(f64::from),
                    segment.redaction_count,
                ],
                |row| row.get(0),
            )
            .map_err(|err| statement_error(&err))?;
        tx.execute(
            "INSERT INTO transcript_fts (rowid, text) VALUES (?1, ?2)",
            params![id, segment.text],
        )
        .map_err(|err| statement_error(&err))?;
        let speaker = segment.speaker.and_then(|index| speakers[index]);
        tx.execute(
            "INSERT INTO diarization_turns (transcript_id, speaker_id, start_ts, end_ts, confidence)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id,
                speaker,
                segment.start_ts,
                segment.end_ts,
                speaker.and(segment.speaker_confidence).map(f64::from),
            ],
        )
        .map_err(|err| statement_error(&err))?;
        ids.push(id);
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(ids)
}

/// Marks a chunk as waiting for the backfill, unless its transcript is stored.
pub(crate) fn mark_pending(conn: &Connection, chunk: AudioChunkId) -> Result<(), StatementError> {
    let changed = conn
        .execute(
            "UPDATE audio_chunks SET transcribe_state = 'pending'
             WHERE id = ?1 AND transcribe_state <> 'done'",
            params![chunk.as_raw()],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 1 {
        Ok(())
    } else {
        Err(StatementError::Db(DbError::Invalid))
    }
}

/// Claims the oldest pending chunk for the backfill (it becomes `queued`, so
/// a second worker cannot take it too).
pub(crate) fn claim_pending(conn: &Connection) -> Result<Option<AudioChunkId>, StatementError> {
    conn.query_row(
        "UPDATE audio_chunks SET transcribe_state = 'queued'
         WHERE id = (
             SELECT id FROM audio_chunks WHERE transcribe_state = 'pending'
             ORDER BY start_ts, id LIMIT 1
         )
         RETURNING id",
        [],
        |row| row.get(0),
    )
    .optional()
    .map(|id| id.map(AudioChunkId::from_raw))
    .map_err(|err| statement_error(&err))
}

/// At startup: chunks left `queued` by a previous run go back to `pending`.
pub(crate) fn requeue_queued(conn: &Connection) -> Result<u64, StatementError> {
    conn.execute(
        "UPDATE audio_chunks SET transcribe_state = 'pending' WHERE transcribe_state = 'queued'",
        [],
    )
    .map(|count| count as u64)
    .map_err(|err| statement_error(&err))
}
