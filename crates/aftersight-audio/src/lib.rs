//! Platform-neutral audio pipeline and the traits an audio backend implements.
//!
//! # Purpose
//!
//! Turn device audio into stored speech chunks and scrubbed transcripts:
//! a real-time ring buffer per device, resampling to 16 kHz mono, voice
//! activity detection, chunking, a bounded speech-to-text queue with backfill,
//! diarization, scrubbing, per-device health, and events. Platform capture
//! stays in the OS backends (`aftersight-audio-macos`, `aftersight-audio-windows`);
//! their OS-neutral rules are in [`engine`]. Storage is behind [`AudioStore`].
//!
//! # Invariants
//!
//! - Audio capture is off by default and starts only after explicit consent.
//! - The ring producer runs in the OS callback and never allocates, locks,
//!   logs, or makes a system call. Overruns are counted, never silent.
//! - Only speech is kept: chunks of 1 to 30 s, cut at 600 ms of silence, with
//!   500 ms of overlap. Audio is stored only encrypted, through [`AudioStore`].
//! - Capture never waits for speech to text. A full STT queue leaves the
//!   oldest chunk `transcribe_pending` for the backfill.
//! - Transcripts pass through `aftersight-scrub` before they reach the store.
//! - Unsafe code is confined to the `ffi` module. Every other module carries
//!   `#[forbid(unsafe_code)]`, and the crate root denies unsafe code.
//!
//! # Must never
//!
//! - Call platform APIs.
//! - Keep audio while capture is paused or the screen is locked.
//! - Write plaintext audio to disk, or send audio or transcripts off the
//!   device. The one exception (P2-14, ADR 0049, `cloud-providers` builds
//!   only): the speech of a meeting the user opted in from its banner goes
//!   to the provider they chose, through the outbound pipeline and the
//!   egress broker; see [`cloud`].
//! - Put transcript text in an [`AudioEvent`], a log line, or an error.

// Unsafe code is allowed only in `ffi`; every other module forbids it.
#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![warn(clippy::pedantic)]

#[forbid(unsafe_code)]
mod chunker;
#[forbid(unsafe_code)]
pub mod cloud;
#[forbid(unsafe_code)]
pub mod codec;
#[forbid(unsafe_code)]
#[cfg(feature = "conformance")]
pub mod conformance;
#[forbid(unsafe_code)]
mod diarize;
#[forbid(unsafe_code)]
pub mod engine;
#[forbid(unsafe_code)]
mod error;
#[forbid(unsafe_code)]
mod event;
#[forbid(unsafe_code)]
mod fbank;
#[allow(unsafe_code)]
mod ffi;
#[forbid(unsafe_code)]
mod gate;
#[forbid(unsafe_code)]
mod health;
#[forbid(unsafe_code)]
mod meeting;
#[forbid(unsafe_code)]
mod meeting_ctl;
#[forbid(unsafe_code)]
mod mel;
#[forbid(unsafe_code)]
pub mod mock;
#[forbid(unsafe_code)]
mod parakeet;
#[forbid(unsafe_code)]
mod pipeline;
#[forbid(unsafe_code)]
mod resample;
#[forbid(unsafe_code)]
mod ring;
#[forbid(unsafe_code)]
mod silero;
#[forbid(unsafe_code)]
mod speakers;
#[forbid(unsafe_code)]
mod store;
#[forbid(unsafe_code)]
mod stt_guard;
#[forbid(unsafe_code)]
mod stt_queue;
#[forbid(unsafe_code)]
mod stt_select;
#[forbid(unsafe_code)]
mod traits;
#[forbid(unsafe_code)]
mod types;
#[forbid(unsafe_code)]
mod warm;
#[forbid(unsafe_code)]
pub mod wav;
#[forbid(unsafe_code)]
mod whisper;

pub use chunker::{Chunker, SpeechChunk, MAX_CHUNK_MS, MIN_CHUNK_MS, OVERLAP_MS, SILENCE_CUT_MS};
pub use diarize::{DiarizerConfig, LocalDiarizer};
pub use error::AudioError;
pub use event::{AudioEvent, DeviceChange};
pub use gate::{AudioGate, GatePolicy};
pub use health::{DeviceHealth, DeviceState, STALL_AFTER_MS};
pub use meeting::{
    bundle_family, classify, BadMeetingApps, BrowserUrl, MeetingApps, MeetingContext, MeetingPhase,
    MeetingSignals, MeetingStateMachine, MeetingTimings, MeetingTransition, WindowSignal,
};
pub use meeting_ctl::{
    MeetingConfig, MeetingController, MeetingPoller, MeetingStats, MEETING_POLL,
};
pub use parakeet::{ParakeetConfig, ParakeetEngine, PARAKEET_FILES};
pub use pipeline::{AudioParts, AudioPipeline, AudioStats, PipelineConfig, VadFactory, Workers};
pub use resample::Resampler16k;
pub use ring::{ring_for, ring_with_frames, Drained, RingConsumer, RingProducer, RING_SECONDS};
pub use silero::{SileroModel, SileroVad, VadConfig, SILERO_WINDOW};
pub use speakers::{Assignment, SpeakerTracker, TrackerConfig};
pub use store::{audio_relative, decrypt_audio_stream, DbAudioStore, AUDIO_MEDIA_DIR};
pub use stt_guard::{
    dedupe_overlap, guard_segments, judge, speech_in, GuardCounts, GuardDrop, OverlapTail,
    MAX_NO_SPEECH_PROB, MIN_AVG_LOGPROB, MIN_PHRASE_SPEECH_MS,
};
pub use stt_queue::{SttQueue, DEFAULT_STT_QUEUE};
pub use stt_select::{
    select_smallest_stt, select_stt, EngineConfigs, SttFallback, SttSelection, PARAKEET_MODEL,
    WHISPER_BY_SIZE,
};
pub use traits::{
    AudioSource, AudioStore, AudioSystemState, Diarizer, MeetingCapture, MeetingSignalSource,
    MeetingStore, SttEngine, Vad,
};
pub use types::{
    AudioChunk16k, AudioDeviceId, AudioDeviceInfo, ChunkSpeaker, ChunkTranscript, DeviceKind,
    RememberedVoice, ScrubbedSegment, SpeakerKey, SttOptions, TranscriptSegment, Turn, VadDecision,
    SAMPLES_PER_MS, SAMPLE_RATE, SPEAKER_EMBEDDING_DIM, VAD_FRAME_SAMPLES,
};
pub use whisper::{WhisperConfig, WhisperEngine, WHISPER_LANGUAGES};

#[cfg(test)]
#[forbid(unsafe_code)]
mod diarize_real_tests;
// Lets the shared eval code name the crate as its examples do.
#[cfg(test)]
extern crate self as aftersight_audio;
#[cfg(test)]
#[path = "../examples/support/meeting_eval.rs"]
#[forbid(unsafe_code)]
mod meeting_eval;
#[cfg(test)]
#[forbid(unsafe_code)]
mod meeting_tests;
#[cfg(test)]
#[forbid(unsafe_code)]
mod persist_tests;
#[cfg(test)]
#[forbid(unsafe_code)]
mod storage_tests;
#[cfg(test)]
#[forbid(unsafe_code)]
mod stt_real_tests;
#[cfg(test)]
#[forbid(unsafe_code)]
mod stt_tests;
#[cfg(test)]
#[forbid(unsafe_code)]
mod tests;
#[cfg(test)]
#[path = "../examples/support/verified_stt.rs"]
#[forbid(unsafe_code)]
mod verified_stt;
#[cfg(test)]
#[path = "../examples/support/verified_vad.rs"]
#[forbid(unsafe_code)]
mod verified_vad;
