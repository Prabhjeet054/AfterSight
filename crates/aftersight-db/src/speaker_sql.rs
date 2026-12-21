//! Speakers, their voiceprints, and who said each transcript segment
//! (Phase 1 Prompt 10, ADR 0033).
//!
//! Voiceprints (`speaker_embeddings.vector`) are biometric data. They are
//! written and read only here, inside `SQLCipher`, and leave this crate only as
//! [`RememberedSpeaker::centroid`] for the diarizer in the same process. No
//! row type that carries one prints it.

use aftersight_core::{SpeakerId, TurnId};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::error::{statement_error, StatementError};
use crate::rows::{
    ChunkSpeakerWrite, RememberedSpeaker, SpeakerRef, SpeakerRow, SpeakerSource,
    SPEAKER_EMBEDDING_DIM,
};
use crate::DbError;

/// Longest speaker name kept, in characters, after scrubbing.
pub const SPEAKER_LABEL_MAX_CHARS: usize = 64;

fn invalid() -> StatementError {
    StatementError::Db(DbError::Invalid)
}

/// Detach voiceprints from an audio chunk that is about to be deleted
/// (`?1` = the chunk id), so a kept voiceprint survives the chunk delete.
/// Prepared once per batch by `delete_chunk_ids` in `lifecycle.rs`; kept here
/// so every statement on `speaker_embeddings` lives in this file.
pub(crate) const DETACH_EMBEDDINGS_FROM_CHUNK: &str =
    "UPDATE speaker_embeddings SET source_chunk_id = NULL WHERE source_chunk_id = ?1";

pub(crate) fn validate_speaker(speaker: &ChunkSpeakerWrite) -> Result<(), DbError> {
    let ref_ok = match speaker.speaker {
        SpeakerRef::Existing(id) => id.as_raw() > 0,
        SpeakerRef::Scoped { ordinal, .. } => ordinal >= 1,
    };
    let embedding_ok = speaker.embedding.as_ref().is_none_or(|vector| {
        vector.len() == SPEAKER_EMBEDDING_DIM && vector.iter().all(|value| value.is_finite())
    });
    let meeting_ok = speaker.meeting.is_none_or(|meeting| meeting.as_raw() > 0);
    if ref_ok && embedding_ok && meeting_ok {
        Ok(())
    } else {
        Err(DbError::Invalid)
    }
}

fn encode(vector: &[f32]) -> Vec<u8> {
    vector.iter().flat_map(|value| value.to_le_bytes()).collect()
}

fn decode(bytes: &[u8]) -> Option<Vec<f32>> {
    (bytes.len() == SPEAKER_EMBEDDING_DIM * 4)
        .then(|| bytes.as_chunks::<4>().0.iter().map(|four| f32::from_le_bytes(*four)).collect())
}

/// The `speakers` row of each chunk speaker, creating scoped ones on first
/// use, and their voiceprints for `chunk`. `None` for a remembered speaker the
/// user deleted since: its segments are stored with the speaker unknown.
pub(crate) fn resolve_speakers(
    tx: &Transaction<'_>,
    speakers: &[ChunkSpeakerWrite],
    chunk: i64,
    created_at: i64,
) -> Result<Vec<Option<i64>>, StatementError> {
    let mut ids = Vec::with_capacity(speakers.len());
    for speaker in speakers {
        let id: Option<i64> = match speaker.speaker {
            SpeakerRef::Existing(id) => tx
                .query_row(
                    "UPDATE speakers SET is_self = MAX(is_self, ?2) WHERE id = ?1 RETURNING id",
                    params![id.as_raw(), speaker.is_self],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| statement_error(&err))?,
            SpeakerRef::Scoped { scope, ordinal } => Some(
                tx.query_row(
                    "INSERT INTO speakers (
                        label, is_self, created_at, meeting_id, source, scope, ordinal, remembered
                     ) VALUES (NULL, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (scope, ordinal) WHERE scope IS NOT NULL
                     DO UPDATE SET is_self = MAX(speakers.is_self, excluded.is_self)
                     RETURNING id",
                    params![
                        speaker.is_self,
                        created_at,
                        speaker.meeting.map(i64::from),
                        speaker.source.as_str(),
                        scope,
                        ordinal,
                        speaker.remembered,
                    ],
                    |row| row.get(0),
                )
                .map_err(|err| statement_error(&err))?,
            ),
        };
        if let (Some(id), Some(vector)) = (id, &speaker.embedding) {
            tx.execute(
                "INSERT INTO speaker_embeddings (speaker_id, vector, source_chunk_id)
                 VALUES (?1, ?2, ?3)",
                params![id, encode(vector), chunk],
            )
            .map_err(|err| statement_error(&err))?;
        }
        ids.push(id);
    }
    Ok(ids)
}

/// Sets or clears a speaker's name. The name is scrubbed at strict level
/// (`scrub_title`), trimmed, and cut to [`SPEAKER_LABEL_MAX_CHARS`]; an empty
/// result clears it. Never taken from screen content or calendars.
pub(crate) fn rename_speaker(
    conn: &Connection,
    speaker: SpeakerId,
    name: Option<&str>,
) -> Result<Option<String>, StatementError> {
    if name.is_some_and(|name| name.len() > 4 * 1024 || name.contains('\0')) {
        return Err(invalid());
    }
    let label = name
        .map(|name| {
            let scrubbed = aftersight_scrub::scrub_title(name.trim());
            let cut: String = scrubbed.trim().chars().take(SPEAKER_LABEL_MAX_CHARS).collect();
            cut.trim_end().to_owned()
        })
        .filter(|label| !label.is_empty());
    let changed = conn
        .execute("UPDATE speakers SET label = ?2 WHERE id = ?1", params![speaker.as_raw(), label])
        .map_err(|err| statement_error(&err))?;
    if changed == 1 {
        Ok(label)
    } else {
        Err(invalid())
    }
}

/// Merges `merge` into `keep`: its turns and voiceprints move to `keep`, which
/// keeps its own name (or takes `merge`'s if it has none), then `merge` goes.
pub(crate) fn merge_speakers(
    conn: &Connection,
    keep: SpeakerId,
    merge: SpeakerId,
) -> Result<(), StatementError> {
    if keep == merge {
        return Err(invalid());
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let merged: Option<(Option<String>, bool, bool)> = tx
        .query_row(
            "SELECT label, is_self, remembered FROM speakers WHERE id = ?1",
            params![merge.as_raw()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    let Some((label, is_self, remembered)) = merged else {
        return Err(invalid());
    };
    let changed = tx
        .execute(
            "UPDATE speakers SET label = COALESCE(label, ?2), is_self = MAX(is_self, ?3),
                 remembered = MAX(remembered, ?4)
             WHERE id = ?1",
            params![keep.as_raw(), label, is_self, remembered],
        )
        .map_err(|err| statement_error(&err))?;
    if changed != 1 {
        return Err(invalid());
    }
    for sql in [
        "UPDATE diarization_turns SET speaker_id = ?1 WHERE speaker_id = ?2",
        "UPDATE speaker_embeddings SET speaker_id = ?1 WHERE speaker_id = ?2",
    ] {
        tx.execute(sql, params![keep.as_raw(), merge.as_raw()])
            .map_err(|err| statement_error(&err))?;
    }
    tx.execute("DELETE FROM speakers WHERE id = ?1", params![merge.as_raw()])
        .map_err(|err| statement_error(&err))?;
    tx.commit().map_err(|err| statement_error(&err))
}

/// Says who said one turn; `None` makes it unknown.
pub(crate) fn reassign_turn(
    conn: &Connection,
    turn: TurnId,
    speaker: Option<SpeakerId>,
) -> Result<(), StatementError> {
    let changed = conn
        .execute(
            "UPDATE diarization_turns SET speaker_id = ?2
             WHERE id = ?1 AND (?2 IS NULL OR EXISTS (SELECT 1 FROM speakers WHERE id = ?2))",
            params![turn.as_raw(), speaker.map(i64::from)],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 1 {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// Deletes a speaker: its voiceprints go with it (`ON DELETE CASCADE`) and its
/// turns become unknown (`ON DELETE SET NULL`), so its name is on no turn.
pub(crate) fn delete_speaker(conn: &Connection, speaker: SpeakerId) -> Result<(), StatementError> {
    let changed = conn
        .execute("DELETE FROM speakers WHERE id = ?1", params![speaker.as_raw()])
        .map_err(|err| statement_error(&err))?;
    if changed == 1 {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// A clustering scope ended (the meeting ended, or audio went quiet): the
/// voiceprints of its speakers that are not remembered are deleted. Their
/// rows, names, and turns stay; only the biometric data goes. Returns the
/// voiceprints deleted.
pub(crate) fn end_speaker_scope(conn: &Connection, scope: i64) -> Result<u64, StatementError> {
    let deleted = conn
        .execute(
            "DELETE FROM speaker_embeddings WHERE speaker_id IN (
                 SELECT id FROM speakers WHERE scope = ?1 AND remembered = 0
             )",
            params![scope],
        )
        .map_err(|err| statement_error(&err))?;
    Ok(deleted as u64)
}

/// Deletes voiceprints: of every speaker not remembered (at startup, when
/// every earlier scope has ended), or of every speaker (`all`, when
/// `audio.remember_speakers` is turned off), who then stop being remembered.
pub(crate) fn forget_speaker_embeddings(
    conn: &Connection,
    all: bool,
) -> Result<u64, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let deleted = if all {
        let deleted = tx
            .execute("DELETE FROM speaker_embeddings", [])
            .map_err(|err| statement_error(&err))?;
        tx.execute("UPDATE speakers SET remembered = 0 WHERE remembered = 1", [])
            .map_err(|err| statement_error(&err))?;
        deleted
    } else {
        tx.execute(
            "DELETE FROM speaker_embeddings WHERE speaker_id IN (
                 SELECT id FROM speakers WHERE remembered = 0
             )",
            [],
        )
        .map_err(|err| statement_error(&err))?
    };
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(deleted as u64)
}

/// Remembered speakers with at least one voiceprint, and the mean of their
/// voiceprints, for the diarizer to match in a new meeting.
pub(crate) fn remembered_speakers(conn: &Connection) -> Result<Vec<RememberedSpeaker>, DbError> {
    let mut statement = conn
        .prepare(
            "SELECT s.id, s.source, s.is_self, s.ordinal, e.vector
             FROM speakers s JOIN speaker_embeddings e ON e.speaker_id = s.id
             WHERE s.remembered = 1
             ORDER BY s.id, e.id",
        )
        .map_err(|_| DbError::Operation)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Vec<u8>>(4)?,
            ))
        })
        .map_err(|_| DbError::Operation)?;
    let mut out: Vec<(RememberedSpeaker, u32)> = Vec::new();
    for row in rows {
        let (id, source, is_self, ordinal, vector) = row.map_err(|_| DbError::Operation)?;
        let (Some(source), Some(vector), Ok(ordinal)) =
            (SpeakerSource::parse(&source), decode(&vector), u32::try_from(ordinal))
        else {
            return Err(DbError::Integrity);
        };
        match out.last_mut() {
            Some((last, count)) if last.id.as_raw() == id => {
                for (sum, value) in last.centroid.iter_mut().zip(&vector) {
                    *sum += value;
                }
                *count += 1;
            }
            _ => out.push((
                RememberedSpeaker {
                    id: SpeakerId::from(id),
                    source,
                    is_self,
                    ordinal,
                    centroid: vector,
                },
                1,
            )),
        }
    }
    Ok(out
        .into_iter()
        .map(|(mut speaker, count)| {
            #[allow(clippy::cast_precision_loss)] // A count of stored voiceprints.
            let count = count as f32;
            for value in &mut speaker.centroid {
                *value /= count;
            }
            speaker
        })
        .collect())
}

/// Every speaker, oldest first, without voiceprints (a count only).
pub(crate) fn speakers(conn: &Connection) -> Result<Vec<SpeakerRow>, DbError> {
    let mut statement = conn
        .prepare(
            "SELECT s.id, s.label, s.is_self, s.source, s.meeting_id, s.ordinal, s.remembered,
                    (SELECT count(*) FROM speaker_embeddings e WHERE e.speaker_id = s.id)
             FROM speakers s ORDER BY s.id",
        )
        .map_err(|_| DbError::Operation)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, bool>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })
        .map_err(|_| DbError::Operation)?;
    let mut out = Vec::new();
    for row in rows {
        let (id, label, is_self, source, meeting, ordinal, remembered, embeddings) =
            row.map_err(|_| DbError::Operation)?;
        let (Some(source), Ok(ordinal), Ok(embeddings)) =
            (SpeakerSource::parse(&source), u32::try_from(ordinal), u32::try_from(embeddings))
        else {
            return Err(DbError::Integrity);
        };
        out.push(SpeakerRow {
            id: SpeakerId::from(id),
            label,
            is_self,
            source,
            meeting: meeting.map(Into::into),
            ordinal,
            remembered,
            embeddings,
        });
    }
    Ok(out)
}
