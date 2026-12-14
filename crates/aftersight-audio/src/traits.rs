//! What a platform backend, a model engine, and the storage layer implement.

use std::time::Instant;

use aftersight_core::{AudioChunkId, MeetingId, TokenId};

use crate::error::AudioError;
use crate::ring::RingProducer;
use crate::types::{
    AudioChunk16k, AudioDeviceId, AudioDeviceInfo, ChunkTranscript, RememberedVoice, SttOptions,
    TranscriptSegment, Turn, VadDecision,
};

/// A source of device audio (`aftersight-audio-macos` implements it).
///
/// The source only ever writes into the [`RingProducer`] it is given. The
/// producer is used inside the OS callback: it never allocates, locks, logs,
/// or makes a system call.
pub trait AudioSource: Send + Sync {
    /// Devices available now.
    fn list_devices(&self) -> Vec<AudioDeviceInfo>;

    /// Starts delivering `device`'s interleaved f32 samples into `sink`.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when it cannot start, [`AudioError::Timeout`]
    /// when it did not start by `deadline`.
    fn start(
        &self,
        device: &AudioDeviceId,
        sink: RingProducer,
        deadline: Instant,
    ) -> Result<(), AudioError>;

    /// Stops `device` and drops its producer.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] or [`AudioError::Timeout`].
    fn stop(&self, device: &AudioDeviceId, deadline: Instant) -> Result<(), AudioError>;
}

/// Voice activity detection on 16 kHz mono, one 30 ms frame
/// ([`crate::VAD_FRAME_SAMPLES`] samples) per call. Stateful (hangover).
pub trait Vad: Send {
    /// The verdict for one frame.
    fn process(&mut self, frame: &[f32]) -> VadDecision;
}

/// Speech to text for one chunk. Runs on the STT worker thread, never on the
/// capture path.
pub trait SttEngine: Send + Sync {
    /// Transcribes `chunk`.
    ///
    /// # Errors
    ///
    /// [`AudioError::Timeout`] past `deadline` (the chunk then stays
    /// `transcribe_pending`), [`AudioError::Engine`] otherwise.
    fn transcribe(
        &self,
        chunk: &AudioChunk16k,
        options: &SttOptions,
        deadline: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError>;

    /// Loads the model now (audio was turned on), so the first chunk does not
    /// wait for it.
    ///
    /// # Errors
    ///
    /// [`AudioError::Engine`] when the model cannot be loaded.
    fn warm(&self) -> Result<(), AudioError> {
        Ok(())
    }

    /// Called when there is nothing to transcribe. An engine unloads its model
    /// once it has gone unused for its idle limit (memory budget).
    fn idle(&self, _now: Instant) {}

    /// Unloads the model now (audio was turned off).
    fn release(&self) {}

    /// CPU cores a transcription uses (its thread count), for the
    /// governor's `max_ml_cores` budget.
    fn cores(&self) -> u32 {
        1
    }

    /// `"whisper"` or `"parakeet"`, as stored with each transcript.
    fn name(&self) -> &'static str {
        "whisper"
    }

    /// The manifest id of the model, as stored with each transcript.
    fn model_id(&self) -> String {
        String::new()
    }
}

/// Speaker turns and embeddings for one chunk.
pub trait Diarizer: Send + Sync {
    /// Turns in time order.
    ///
    /// # Errors
    ///
    /// [`AudioError::Timeout`] or [`AudioError::Engine`]. The transcript is
    /// still stored, without speakers.
    fn diarize(&self, chunk: &AudioChunk16k, deadline: Instant) -> Result<Vec<Turn>, AudioError>;

    /// Loads the models now (audio was turned on).
    ///
    /// # Errors
    ///
    /// [`AudioError::Engine`] when a model cannot be loaded.
    fn warm(&self) -> Result<(), AudioError> {
        Ok(())
    }

    /// Called when there is nothing to do. Unloads the models after their
    /// idle limit (memory budget).
    fn idle(&self, _now: Instant) {}

    /// Unloads the models now (audio was turned off).
    fn release(&self) {}
}

/// System state the pipeline checks before it keeps audio.
pub trait AudioSystemState: Send + Sync {
    /// Another app is using the microphone (a meeting signal).
    fn mic_in_use_by_others(&self) -> bool;
    /// The screen is locked. No audio is kept.
    fn is_screen_locked(&self) -> bool;
    /// Capture is paused. No audio is kept.
    fn is_paused(&self) -> bool;
}

/// Where chunks and transcripts are stored.
///
/// Prompt 08 implements chunk storage (Opus, ASM1 with the audio segment key,
/// `InsertAudioChunk` on the `DbWriter`); Prompt 13 implements transcript
/// storage. Calls come from pipeline threads, never from the capture callback.
pub trait AudioStore: Send + Sync {
    /// Encodes, encrypts, and stores a speech chunk.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`]. Nothing is left on disk.
    fn persist(&self, chunk: &AudioChunk16k) -> Result<AudioChunkId, AudioError>;

    /// Marks a stored chunk as waiting for transcription (the STT queue was
    /// full or transcription timed out). Its encrypted audio is kept.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`].
    fn mark_transcribe_pending(&self, chunk: AudioChunkId) -> Result<(), AudioError>;

    /// The oldest `transcribe_pending` chunk, if any.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`].
    fn next_pending(&self) -> Result<Option<AudioChunkId>, AudioError>;

    /// Decrypts and decodes a stored chunk for the backfill.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`] or [`AudioError::Format`].
    fn load(&self, chunk: AudioChunkId) -> Result<AudioChunk16k, AudioError>;

    /// Stores a scrubbed transcript and clears the chunk's pending mark.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`]. The chunk stays pending.
    fn store_transcript(&self, transcript: &ChunkTranscript) -> Result<(), AudioError>;

    /// Remembered speakers and their mean voiceprints (only read with
    /// `audio.remember_speakers` on). A store without speakers has none.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`]. New speakers are then numbered from scratch.
    fn remembered_speakers(&self) -> Result<Vec<RememberedVoice>, AudioError> {
        Ok(Vec::new())
    }

    /// A speaker scope (a meeting) ended: deletes the voiceprints of its
    /// speakers that are not remembered. Returns how many.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`]. The next start deletes them instead.
    fn end_speaker_scope(&self, _scope: i64) -> Result<u64, AudioError> {
        Ok(0)
    }

    /// At start: deletes voiceprints a previous run left behind; with `all`
    /// (`audio.remember_speakers` off), remembered ones too.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`].
    fn forget_speaker_embeddings(&self, _all: bool) -> Result<u64, AudioError> {
        Ok(0)
    }
}

/// Where meetings are recorded. Calls block; they come from the meeting
/// poller thread or a blocking task, never the audio callback.
pub trait MeetingStore: Send + Sync {
    /// At startup: meetings a crash left open end at their last chunk.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`].
    fn close_open_meetings(&self) -> Result<u64, AudioError>;

    /// The latest acknowledgement of `kind` for `jurisdiction` at
    /// `min_version` or later, given at `since` or later, if there is one.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`]. Treated as not acknowledged.
    fn meeting_consent(
        &self,
        kind: aftersight_db::ConsentKind,
        jurisdiction: &str,
        min_version: u32,
        since: i64,
    ) -> Result<Option<i64>, AudioError>;

    /// Records an acknowledgement ("Recording OK"). Returns its id.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`]. Nothing is opened.
    fn record_consent(
        &self,
        kind: aftersight_db::ConsentKind,
        jurisdiction: &str,
        version: u32,
        at: i64,
    ) -> Result<i64, AudioError>;

    /// "Don't record this meeting": deletes everything kept for it.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`]. The gate still keeps nothing more of it.
    fn forget_meeting(
        &self,
        meeting: MeetingId,
        at: i64,
    ) -> Result<aftersight_db::MeetingForgotten, AudioError>;

    /// Records a meeting in progress (its title is scrubbed by the store).
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`]. No audio is kept for the meeting.
    fn start_meeting(&self, start: aftersight_db::MeetingStart) -> Result<MeetingId, AudioError>;

    /// Ends a meeting at `ended_at`.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`]. The next start closes it.
    fn end_meeting(&self, meeting: MeetingId, ended_at: i64) -> Result<(), AudioError>;

    /// Records the acknowledgement a meeting is recorded under.
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`].
    fn set_meeting_consent(&self, meeting: MeetingId, ack: i64) -> Result<(), AudioError>;

    /// Appends a chained audit row (`meeting.manual_start`, `audio.mute`, ...).
    ///
    /// # Errors
    ///
    /// [`AudioError::Store`].
    fn audit_meeting(
        &self,
        at: i64,
        actor: Option<TokenId>,
        action: &'static str,
        meeting: Option<MeetingId>,
        result: &'static str,
    ) -> Result<(), AudioError>;
}

/// Opens and releases audio devices for meetings in `meetings_only` mode.
/// The daemon implements it with the microphone and system supervisors.
pub trait MeetingCapture: Send + Sync {
    /// A meeting started: open the microphone and the system-audio tap
    /// (scoped to `app`'s processes when it is known).
    fn start(&self, app: Option<&str>);
    /// The meeting ended: release the microphone and the tap.
    fn stop(&self);
}

/// Meeting signals, polled off the audio hot path.
pub trait MeetingSignalSource: Send {
    /// A fresh snapshot. Must return within about a second.
    fn poll(&mut self) -> crate::meeting::MeetingSignals;
}
