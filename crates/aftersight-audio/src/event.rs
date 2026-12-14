//! Pipeline events for the supervisor and the websocket. Ids, times, and
//! counts only: an event can never carry transcript text.

use aftersight_core::{AudioChunkId, MeetingId};

use crate::types::AudioDeviceId;

/// What changed about a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceChange {
    /// The device started delivering into the pipeline.
    Started,
    /// The device was stopped.
    Stopped,
    /// Buffers resumed after a stall.
    Recovered,
}

/// One pipeline event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioEvent {
    /// A speech chunk was stored (encrypted audio on disk).
    ChunkPersisted {
        /// Source device.
        device: AudioDeviceId,
        /// The stored chunk.
        chunk: AudioChunkId,
        /// Start, Unix milliseconds.
        start_ts: i64,
        /// Length in milliseconds.
        duration_ms: u64,
    },
    /// A chunk was transcribed and its transcript stored.
    ChunkTranscribed {
        /// Source device.
        device: AudioDeviceId,
        /// The chunk.
        chunk: AudioChunkId,
        /// Number of segments stored.
        segments: u32,
        /// True when it came from the backfill of `transcribe_pending` chunks.
        backfill: bool,
    },
    /// A started device delivered no buffers for 10 seconds.
    DeviceStalled {
        /// The device.
        device: AudioDeviceId,
    },
    /// A device started, stopped, or recovered.
    DeviceChanged {
        /// The device.
        device: AudioDeviceId,
        /// What changed.
        change: DeviceChange,
    },
    /// A meeting started. With `notice_required`, the meeting consent
    /// notice must be shown, and its system audio is not kept until it is
    /// acknowledged.
    MeetingStarted {
        /// The meeting.
        meeting: MeetingId,
        /// The consent banner is shown and only the microphone is kept until
        /// "Recording OK". When false, a smaller reminder is shown.
        notice_required: bool,
        /// The user started it.
        manual: bool,
    },
    /// A meeting's signals stopped; it ends after the grace period unless
    /// they come back. No audio is kept meanwhile.
    MeetingPaused {
        /// The meeting.
        meeting: MeetingId,
    },
    /// A paused meeting's signals came back: same meeting.
    MeetingResumed {
        /// The meeting.
        meeting: MeetingId,
    },
    /// A meeting ended.
    MeetingEnded {
        /// The meeting.
        meeting: MeetingId,
        /// The user stopped it.
        manual: bool,
    },
    /// The user chose "Recording OK": the meeting's system audio is kept
    /// from now on.
    MeetingConsented {
        /// The meeting.
        meeting: MeetingId,
    },
    /// The user chose "Don't record this meeting": what was kept is deleted
    /// and nothing more is kept until it ends.
    MeetingDeclined {
        /// The meeting.
        meeting: MeetingId,
    },
    /// The user muted or unmuted audio recording.
    AudioMuted {
        /// Muted now.
        muted: bool,
    },
    /// The ring buffer overwrote unread samples.
    Overrun {
        /// The device.
        device: AudioDeviceId,
        /// Native samples lost since the previous `Overrun` event.
        samples: u64,
    },
}
