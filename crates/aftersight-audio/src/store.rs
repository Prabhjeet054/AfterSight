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

use aftersight_core::{format_utc_date, AudioChunkId};
use aftersight_crypto::{decrypt_media_stream, encrypt_media_to_file, AsmReader, MediaObject};
use aftersight_db::{
    AudioChunkWrite, DbWriter, DirectoryMediaCleanup, MediaCleanup, OpenedAudioChunk, WriteError,
};
use aftersight_fs::{ensure_private_dir, secure_open_read};
use tokio::runtime::Handle;

use crate::codec::{decode_ogg_opus, encode_ogg_opus, BufferPool};
use crate::error::AudioError;
use crate::gate::AudioGate;
use crate::traits::AudioStore;
use crate::types::{AudioChunk16k, AudioDeviceId, ChunkTranscript, DeviceKind};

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
        if !self.gate.admit(chunk.kind, chunk.duration_ms()) {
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
            meeting_id: None,
        };
        self.insert_row(&row).inspect_err(|_| {
            // No row, no file: the file is useless without its row.
            let _ = self.cleanup.remove(&relative);
        })
    }

    fn mark_transcribe_pending(&self, _chunk: AudioChunkId) -> Result<(), AudioError> {
        // Prompt 13 adds the pending mark with transcript storage.
        Err(AudioError::Store("transcript storage is not available yet"))
    }

    fn next_pending(&self) -> Result<Option<AudioChunkId>, AudioError> {
        // Nothing can be marked pending yet (see above), so nothing is.
        Ok(None)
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
        })
    }

    fn store_transcript(&self, _transcript: &ChunkTranscript) -> Result<(), AudioError> {
        Err(AudioError::Store("transcript storage is not available yet"))
    }
}
