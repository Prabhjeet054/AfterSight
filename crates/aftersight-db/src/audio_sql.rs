//! Audio rows: one-hour `audio_segments` with their own wrapped keys, devices
//! known by the hash of their OS id, and speech chunks.
//!
//! Audio segments are independent of screen `segments`: their keys are wrapped
//! under the audio root (`KeyClass::AudioRoot`), so audio can be shredded on
//! its own, shorter schedule (`keep_audio_days`, Prompt 29).

use aftersight_core::{AudioChunkId, SegmentId};
use aftersight_crypto::{
    unwrap_audio_segment_key, wrap_audio_segment_key, DerivedKey, MediaKeyId, WrappedSegmentKey,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::error::{statement_error, StatementError};
use crate::lifecycle::{hour_end, hour_start};
use crate::rows::{AudioChunkWrite, OpenedAudioChunk, OpenedSegmentKey};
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
    type Row = (i64, Option<String>, Option<Vec<u8>>, i64, i64, i64, String, String);
    let row: Option<Row> = conn
        .query_row(
            "SELECT c.segment_id, c.media_path, s.wrapped_key, c.start_ts, c.end_ts,
                    c.vad_speech_ms, d.uid_hash, d.kind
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
                ))
            },
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    let Some((segment, Some(media_path), Some(blob), start_ts, end_ts, speech_ms, uid_hash, kind)) =
        row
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
                id, device_id, segment_id, start_ts, end_ts, media_path, codec, vad_speech_ms, meeting_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'opus', ?7, ?8)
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
            ],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    savepoint.commit().map_err(|err| statement_error(&err))?;
    Ok(AudioChunkId::from_raw(id))
}
