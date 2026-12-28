//! Cloud speech-to-text for a meeting the user opted in (P2-14, ADR 0049).
//!
//! Local STT stays the default. The pipeline asks a [`CloudSttRouter`] for
//! each chunk; it answers with a [`CloudTranscriber`] only for a chunk of a
//! meeting the user opted in from its banner. Every rule about who may send
//! what is enforced again below this crate:
//! - the outbound pipeline (`aftersight_scrub::outbound::build_audio`)
//!   refuses a chunk without a meeting and sends only the VAD's speech;
//! - the egress broker sends audio only for a meeting registered with it,
//!   to the provider that meeting chose, ledgered one row per chunk.
//!
//! A cloud failure leaves the chunk `transcribe_pending`; the local engine
//! transcribes it from the backfill. It is never sent to another provider,
//! nor to the same one again.
//!
//! The provider clients (OpenAI and Deepgram) exist only with the
//! `cloud-providers` feature; the local-only build has the traits and no
//! client.

use std::sync::Arc;
use std::time::Instant;

use aftersight_core::{AudioChunkId, MeetingId};

use crate::error::AudioError;
use crate::types::{AudioChunk16k, SttOptions, TranscriptSegment};

#[cfg(feature = "cloud-providers")]
mod deepgram;
#[cfg(feature = "cloud-providers")]
mod engine;
#[cfg(feature = "cloud-providers")]
mod openai;
#[cfg(all(test, feature = "cloud-providers"))]
mod tests;

#[cfg(feature = "cloud-providers")]
pub use engine::{
    list_stt_models, CloudSttEngine, CloudSttError, CloudSttSpec, SttKey, SttProviderKind,
    DEEPGRAM_API_BASE, OPENAI_STT_API_BASE,
};

/// A cloud speech-to-text client for one provider.
pub trait CloudTranscriber: Send + Sync {
    /// `"cloud:openai"` or `"cloud:deepgram"`, as stored with each
    /// transcript.
    fn name(&self) -> &'static str;

    /// The provider's model id, as stored with each transcript.
    fn model_id(&self) -> String;

    /// Transcribes one chunk of an opted-in meeting. Blocks the calling
    /// thread (the STT worker) until the provider answers or `deadline`.
    ///
    /// # Errors
    ///
    /// [`AudioError::Timeout`] past `deadline`, [`AudioError::Engine`] for
    /// anything else: refused by the outbound pipeline or the broker, or a
    /// provider failure. Either way the chunk goes back to the local engine.
    fn transcribe(
        &self,
        id: AudioChunkId,
        chunk: &AudioChunk16k,
        options: &SttOptions,
        deadline: Instant,
    ) -> Result<Vec<TranscriptSegment>, AudioError>;
}

/// Which cloud client, if any, transcribes a meeting's chunks.
pub trait CloudSttRouter: Send + Sync {
    /// The client for a chunk of `meeting` that started at `start_ts` (Unix
    /// milliseconds, the pipeline's clock), or `None` (the default): the
    /// meeting is not opted in, or the chunk was recorded before the
    /// opt-in. Audio recorded before the user chose the cloud stays local,
    /// even when it is still waiting to be transcribed.
    fn for_chunk(&self, meeting: MeetingId, start_ts: i64) -> Option<Arc<dyn CloudTranscriber>>;
}
