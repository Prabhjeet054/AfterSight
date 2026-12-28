//! [`AudioStore`] on the database writer: Opus in Ogg, sealed with ASM1 under
//! the chunk's one-hour audio segment key, written atomically at mode 0600 to
//! `media/audio/<yyyy>/<mm>/<dd>/<segment_id>/<chunk_id>.asm`, then recorded
//! with `InsertAudioChunk`. When the row cannot be written the file is
//! deleted, and the startup orphan sweep removes any file a crash left
//! behind.
//!
//! Calls block on the writer. They come from the pipeline's persist and STT
//! threads; called from inside an async runtime they fail instead of
//! blocking it.

use std::collections::HashMap;
use std::future::Future;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use aftersight_core::{format_utc_date, AudioChunkId, MeetingId, TokenId};
use aftersight_crypto::{decrypt_media_stream, encrypt_media_to_file, AsmReader, MediaObject};
use aftersight_db::{
    AudioChunkWrite, ChunkSpeakerWrite, ChunkTranscriptWrite, ConsentKind, DbWriter,
    DirectoryMediaCleanup, MediaCleanup, MeetingStart, OpenedAudioChunk, SpeakerRef, SpeakerSource,
    TranscriptWrite, WriteError,
};
use aftersight_fs::{ensure_private_dir, secure_open_read};
use tokio::runtime::Handle;

use crate::codec::{decode_ogg_opus, encode_ogg_opus, BufferPool};
use crate::error::AudioError;
use crate::gate::AudioGate;
use crate::traits::{AudioStore, MeetingStore};
use crate::types::{
    AudioChunk16k, AudioDeviceId, ChunkTranscript, DeviceKind, RememberedVoice, SpeakerKey,
};

/// Directory under the media directory that holds audio.
pub const AUDIO_MEDIA_DIR: &str = "audio";
/// How long a chunk waits for a writer queue slot before it is given up.
const QUEUE_WAIT: Duration = Duration::from_secs(2);
/// Largest encrypted chunk read back (30 s of 24 kbps Opus is about 90 KB).
const MAX_CHUNK_FILE: u64 = 4 * 1024 * 1024;

/// Relative path of one encrypted chunk, using `/` separators.
#[must_use]
pub fn audio_relative(
    start_ts: i64,
    segment: aftersight_core::SegmentId,
    chunk: AudioChunkId,
) -> String {
    let date = format_utc_date(start_ts);
    let mut parts = date.split('-');
    let year = parts.next().unwrap_or("1970");
    let month = parts.next().unwrap_or("01");
    let day = parts.next().unwrap_or("01");
    format!("{AUDIO_MEDIA_DIR}/{year}/{month}/{day}/{}/{}.asm", segment.as_raw(), chunk.as_raw())
}

/// Opens a stored chunk as a stream of its plaintext Ogg/Opus bytes. Each
/// ASM1 chunk is authenticated before any of its bytes are returned.
///
/// For the API: run the returned reader on a blocking thread.
///
/// # Errors
///
/// [`AudioError::Store`] for an unknown or shredded chunk, a missing or
/// unsafe file, or a bad header.
pub async fn decrypt_audio_stream(
    writer: &DbWriter,
    media_dir: &Path,
    chunk: AudioChunkId,
) -> Result<AsmReader<std::fs::File>, AudioError> {
    let opened = writer
        .open_audio_chunk(chunk)
        .await
        .map_err(|_| AudioError::Store("the audio chunk is not stored"))?;
    open_sealed(media_dir, &opened)
}

fn open_sealed(
    media_dir: &Path,
    opened: &OpenedAudioChunk,
) -> Result<AsmReader<std::fs::File>, AudioError> {
    let path = contained(media_dir, &opened.media_path)
        .ok_or(AudioError::Store("the audio path is not valid"))?;
    let file =
        secure_open_read(&path).map_err(|_| AudioError::Store("the audio file is missing"))?;
    let len = file.metadata().map_err(|_| AudioError::Store("the audio file is missing"))?.len();
    if len > MAX_CHUNK_FILE {
        return Err(AudioError::Store("the audio file is too large"));
    }
    decrypt_media_stream(&opened.key.key, MediaObject::AudioChunk(opened.chunk), file)
        .map_err(|_| AudioError::Store("the audio file does not open"))
}

fn contained(media_dir: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty() || relative.contains('\\') || relative.contains('\0') {
        return None;
    }
    let path = Path::new(relative);
    if path.components().any(|component| !matches!(component, Component::Normal(_))) {
        return None;
    }
    Some(media_dir.join(path))
}

/// The database-backed [`AudioStore`].
pub struct DbAudioStore {
    runtime: Handle,
    writer: DbWriter,
    media_dir: PathBuf,
    cleanup: DirectoryMediaCleanup,
    gate: AudioGate,
    pool: BufferPool,
    devices: Mutex<HashMap<AudioDeviceId, i64>>,
    last_id: Mutex<i64>,
}

impl DbAudioStore {
    /// A store writing under `media_dir` (the data directory's `media`).
    ///
    /// `runtime` runs the writer's futures; `gate` is asked once more right
    /// before a chunk is written.
    #[must_use]
    pub fn new(
        runtime: Handle,
        writer: DbWriter,
        media_dir: impl Into<PathBuf>,
        gate: AudioGate,
    ) -> Self {
        let media_dir = media_dir.into();
        Self {
            runtime,
            writer,
            cleanup: DirectoryMediaCleanup::new(media_dir.clone()),
            media_dir,
            gate,
            pool: BufferPool::new(4),
            devices: Mutex::new(HashMap::new()),
            last_id: Mutex::new(0),
        }
    }

    /// The plaintext buffer pool (for tests and metrics).
    #[must_use]
    pub fn pool(&self) -> &BufferPool {
        &self.pool
    }

    /// [`decrypt_audio_stream`], blocking. Not for async threads.
    ///
    /// # Errors
    ///
    /// As [`decrypt_audio_stream`]; [`AudioError::Store`] when called on an
    /// async thread.
    pub fn decrypt_audio_stream(&self, chunk: AudioChunkId) -> Result<impl Read, AudioError> {
        let opened = self
            .block(self.writer.open_audio_chunk(chunk))?
            .map_err(|_| AudioError::Store("the audio chunk is not stored"))?;
        open_sealed(&self.media_dir, &opened)
    }

    /// Call once at startup, before the workers run: chunks a previous run
    /// left queued for STT (its in-memory queue is gone) go back to
    /// `transcribe_pending`, so the backfill transcribes them. Returns how many.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`] when the database cannot be updated, or when
    /// called on an async thread.
    pub fn requeue_after_restart(&self) -> Result<u64, AudioError> {
        self.block(self.writer.requeue_audio())?
            .map_err(|_| AudioError::Store("queued chunks could not be requeued"))
    }

    /// Test seam: makes later chunks of `device` use `row` as their
    /// `audio_devices` id (an unknown row makes the insert fail).
    #[cfg(test)]
    pub(crate) fn pin_device_row(&self, device: AudioDeviceId, row: i64) {
        self.devices.lock().unwrap_or_else(PoisonError::into_inner).insert(device, row);
    }

    fn block<F: Future>(&self, future: F) -> Result<F::Output, AudioError> {
        if Handle::try_current().is_ok() {
            return Err(AudioError::Store("the audio store blocks; call it off the async runtime"));
        }
        Ok(self.runtime.block_on(future))
    }

    /// A chunk id from its start time and a process-local sequence:
    /// `ts << 10 | seq`, strictly increasing within the process.
    fn next_id(&self, ts: i64) -> AudioChunkId {
        let mut last = self.last_id.lock().unwrap_or_else(PoisonError::into_inner);
        let from_time = ts.max(1).checked_shl(10).filter(|value| *value > 0).unwrap_or(1);
        let id = from_time.max(last.saturating_add(1));
        *last = id;
        AudioChunkId::from_raw(id)
    }

    fn device_row(&self, chunk: &AudioChunk16k) -> Result<i64, AudioError> {
        if let Some(row) =
            self.devices.lock().unwrap_or_else(PoisonError::into_inner).get(&chunk.device)
        {
            return Ok(*row);
        }
        let row = self
            .block(self.writer.upsert_audio_device(
                &chunk.device.to_hex(),
                chunk.kind.as_str(),
                chunk.start_ts,
            ))?
            .map_err(|_| AudioError::Store("the audio device could not be recorded"))?;
        self.devices.lock().unwrap_or_else(PoisonError::into_inner).insert(chunk.device, row);
        Ok(row)
    }

    fn insert_row(&self, row: &AudioChunkWrite) -> Result<AudioChunkId, AudioError> {
        let started = Instant::now();
        let reply = loop {
            match self.writer.try_insert_audio_chunk(row.clone()) {
                Ok(reply) => break reply,
                Err(WriteError::Backpressure) if started.elapsed() < QUEUE_WAIT => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return Err(AudioError::Store("the audio chunk could not be queued")),
            }
        };
        match self.block(reply)? {
            Ok(Ok(id)) => Ok(id),
            Ok(Err(_)) | Err(_) => {
                Err(AudioError::Store("the audio chunk row could not be written"))
            }
        }
    }
}

impl AudioStore for DbAudioStore {
    fn persist(&self, chunk: &AudioChunk16k) -> Result<AudioChunkId, AudioError> {
        if chunk.samples.is_empty() {
            return Err(AudioError::Format("no audio to store"));
        }
        let device = self.device_row(chunk)?;
        let opened = self
            .block(self.writer.open_audio_segment_key(chunk.start_ts))?
            .map_err(|_| AudioError::Store("the audio segment key could not be opened"))?;
        // Never write over another chunk's file: after a clock step back, or
        // with a second store on the same writer, an id could repeat, and the
        // failed insert would then delete the other chunk's file.
        let mut id = self.next_id(chunk.start_ts);
        let mut relative = audio_relative(chunk.start_ts, opened.segment_id, id);
        let mut path = self.media_dir.join(&relative);
        for _ in 0..64 {
            if std::fs::symlink_metadata(&path).is_err() {
                break;
            }
            id = self.next_id(chunk.start_ts);
            relative = audio_relative(chunk.start_ts, opened.segment_id, id);
            path = self.media_dir.join(&relative);
        }
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(AudioError::Store("no free audio chunk id"));
        }
        // The Ogg serial is not secret: the stream is encrypted.
        let serial = u32::try_from(id.as_raw() & 0xFFFF_FFFF).unwrap_or(1);
        let ogg = encode_ogg_opus(&chunk.samples, serial, &self.pool)?;
        let parent = path.parent().ok_or(AudioError::Store("the audio path has no directory"))?;
        ensure_private_dir(parent)
            .map_err(|_| AudioError::Store("the audio directory could not be made"))?;
        // Last check before anything is written: a pause between the cut and
        // here still keeps the chunk off the disk.
        if !self.gate.admit_chunk(chunk.kind, chunk.meeting, chunk.duration_ms()) {
            return Err(AudioError::Gated);
        }
        encrypt_media_to_file(
            &opened.key,
            &opened.key_id,
            MediaObject::AudioChunk(id),
            &ogg[..],
            &path,
        )
        .map_err(|_| AudioError::Store("the audio chunk could not be written"))?;
        drop(ogg);
        let row = AudioChunkWrite {
            id,
            device_id: device,
            segment_id: opened.segment_id,
            start_ts: chunk.start_ts,
            end_ts: chunk
                .start_ts
                .saturating_add(i64::try_from(chunk.duration_ms()).unwrap_or(i64::MAX)),
            media_path: relative.clone(),
            vad_speech_ms: i64::try_from(chunk.speech_ms).unwrap_or(i64::MAX),
            meeting_id: chunk.meeting.map(MeetingId::as_raw),
            vad_spans: chunk.speech_spans.to_vec(),
        };
        self.insert_row(&row).inspect_err(|_| {
            // No row, no file: the file is useless without its row.
            let _ = self.cleanup.remove(&relative);
        })
    }

    fn mark_transcribe_pending(&self, chunk: AudioChunkId) -> Result<(), AudioError> {
        self.block(self.writer.mark_audio_pending(chunk))?
            .map_err(|_| AudioError::Store("the chunk could not be left for the backfill"))
    }

    fn next_pending(&self) -> Result<Option<AudioChunkId>, AudioError> {
        // Claims it (`queued`), so another worker does not take it too.
        self.block(self.writer.claim_pending_audio())?
            .map_err(|_| AudioError::Store("the backfill could not read pending chunks"))
    }

    fn load(&self, chunk: AudioChunkId) -> Result<AudioChunk16k, AudioError> {
        let opened = self
            .block(self.writer.open_audio_chunk(chunk))?
            .map_err(|_| AudioError::Store("the audio chunk is not stored"))?;
        let device = AudioDeviceId::from_hex(&opened.device_uid_hash)
            .ok_or(AudioError::Store("the audio device hash is not valid"))?;
        let kind = match opened.device_kind.as_str() {
            "mic" => DeviceKind::Mic,
            "system" => DeviceKind::System,
            _ => return Err(AudioError::Store("the audio device kind is not valid")),
        };
        let mut reader = open_sealed(&self.media_dir, &opened)?;
        let mut ogg = self.pool.take();
        reader
            .read_to_end(ogg.as_mut_vec())
            .map_err(|_| AudioError::Store("the audio file does not open"))?;
        let samples = decode_ogg_opus(&ogg)?;
        Ok(AudioChunk16k {
            device,
            kind,
            start_ts: opened.start_ts,
            samples: Arc::from(samples),
            speech_ms: u64::try_from(opened.vad_speech_ms).unwrap_or(0),
            speech_spans: opened.vad_spans.into(),
            meeting: opened.meeting,
        })
    }

    fn store_transcript(&self, transcript: &ChunkTranscript) -> Result<(), AudioError> {
        if !matches!(transcript.engine, "whisper" | "parakeet" | "cloud:openai" | "cloud:deepgram")
        {
            return Err(AudioError::Store("only known engines are stored"));
        }
        let segments = transcript
            .segments
            .iter()
            .map(|segment| TranscriptWrite {
                start_ts: segment.start_ts,
                end_ts: segment.end_ts.max(segment.start_ts),
                text: segment.text.clone(),
                avg_logprob: segment.avg_logprob.is_finite().then_some(segment.avg_logprob),
                redaction_count: u32::try_from(segment.redaction_count).unwrap_or(u32::MAX),
                speaker: segment.speaker,
                speaker_confidence: segment.speaker.and(segment.speaker_confidence),
            })
            .collect();
        let write = ChunkTranscriptWrite {
            chunk: transcript.chunk,
            engine: transcript.engine,
            model_id: transcript.model_id.clone(),
            segments,
            speakers: transcript
                .speakers
                .iter()
                .map(|speaker| ChunkSpeakerWrite {
                    speaker: match speaker.key {
                        SpeakerKey::Known(id) => SpeakerRef::Existing(id),
                        SpeakerKey::Scoped { scope, ordinal } => {
                            SpeakerRef::Scoped { scope, ordinal }
                        }
                    },
                    meeting: speaker.meeting,
                    source: source_of(speaker.kind),
                    is_self: speaker.is_self,
                    remembered: speaker.remembered,
                    embedding: Some(speaker.embedding.to_vec()),
                })
                .collect(),
        };
        self.block(self.writer.insert_transcript(write))?
            .map(drop)
            .map_err(|_| AudioError::Store("the transcript could not be stored"))
    }

    fn remembered_speakers(&self) -> Result<Vec<RememberedVoice>, AudioError> {
        let rows = self
            .block(self.writer.remembered_speakers())?
            .map_err(|_| AudioError::Store("remembered speakers could not be read"))?;
        Ok(rows
            .into_iter()
            .map(|row| RememberedVoice {
                id: row.id,
                kind: match row.source {
                    SpeakerSource::Mic => DeviceKind::Mic,
                    SpeakerSource::System => DeviceKind::System,
                },
                is_self: row.is_self,
                ordinal: row.ordinal,
                centroid: row.centroid,
            })
            .collect())
    }

    fn end_speaker_scope(&self, scope: i64) -> Result<u64, AudioError> {
        self.block(self.writer.end_speaker_scope(scope))?
            .map_err(|_| AudioError::Store("voiceprints could not be deleted"))
    }

    fn forget_speaker_embeddings(&self, all: bool) -> Result<u64, AudioError> {
        self.block(self.writer.forget_speaker_embeddings(all))?
            .map_err(|_| AudioError::Store("voiceprints could not be deleted"))
    }
}

impl MeetingStore for DbAudioStore {
    fn close_open_meetings(&self) -> Result<u64, AudioError> {
        self.block(self.writer.close_open_meetings())?
            .map_err(|_| AudioError::Store("open meetings could not be closed"))
    }

    fn meeting_consent(
        &self,
        kind: ConsentKind,
        jurisdiction: &str,
        min_version: u32,
        since: i64,
    ) -> Result<Option<i64>, AudioError> {
        self.block(self.writer.consent_ack(kind, jurisdiction, min_version, since))?
            .map_err(|_| AudioError::Store("consent could not be read"))
    }

    fn record_consent(
        &self,
        kind: ConsentKind,
        jurisdiction: &str,
        version: u32,
        at: i64,
    ) -> Result<i64, AudioError> {
        self.block(self.writer.record_consent_ack(kind, jurisdiction, version, at))?
            .map_err(|_| AudioError::Store("consent could not be stored"))
    }

    fn forget_meeting(
        &self,
        meeting: MeetingId,
        at: i64,
    ) -> Result<aftersight_db::MeetingForgotten, AudioError> {
        self.block(self.writer.forget_meeting(meeting, at))?
            .map_err(|_| AudioError::Store("the meeting could not be deleted"))
    }

    fn start_meeting(&self, start: MeetingStart) -> Result<MeetingId, AudioError> {
        self.block(self.writer.start_meeting(start))?
            .map_err(|_| AudioError::Store("the meeting could not be stored"))
    }

    fn end_meeting(&self, meeting: MeetingId, ended_at: i64) -> Result<(), AudioError> {
        self.block(self.writer.end_meeting(meeting, ended_at))?
            .map(drop)
            .map_err(|_| AudioError::Store("the meeting could not be ended"))
    }

    fn set_meeting_consent(&self, meeting: MeetingId, ack: i64) -> Result<(), AudioError> {
        self.block(self.writer.set_meeting_consent(meeting, ack))?
            .map_err(|_| AudioError::Store("the meeting consent could not be stored"))
    }

    fn audit_meeting(
        &self,
        at: i64,
        actor: Option<TokenId>,
        action: &'static str,
        meeting: Option<MeetingId>,
        result: &'static str,
    ) -> Result<(), AudioError> {
        let target = meeting.map(|meeting| meeting.as_raw().to_string());
        self.block(self.writer.append_chained_audit(at, actor, action, target.as_deref(), result))?
            .map(drop)
            .map_err(|_| AudioError::Store("the audit row could not be written"))
    }
}

const fn source_of(kind: DeviceKind) -> SpeakerSource {
    match kind {
        DeviceKind::Mic => SpeakerSource::Mic,
        DeviceKind::System => SpeakerSource::System,
    }
}
