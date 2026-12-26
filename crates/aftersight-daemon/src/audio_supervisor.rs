// Callers live in the macOS boot path, so Linux clippy sees this module unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
//! Audio's state, liveness and disk decisions (Phase 1 Prompt 23). Separate
//! from screen capture: nothing here changes the screen pipeline, and an
//! audio failure never stops it.
//!
//! Like the screen [`crate::Supervisor`], this is pure logic: a [`AudioSample`]
//! in, [`AudioEffect`]s out, and a health section. Threads are not an input;
//! liveness is progress (`last_buffer_at`, `last_chunk_persisted_at`, the
//! oldest chunk waiting for transcription).
//!
//! - `Disabled -> Starting -> Running -> (Paused | Muted | Degraded | Faulted)`.
//! - `Faulted` (disk full, permission revoked, crash loop) holds until
//!   [`AudioSupervisor::resume`], the user's explicit resume, as on screen.
//! - A started device with no buffer for [`aftersight_audio::STALL_AFTER_MS`]
//!   is `Degraded(Stalled)` and is restarted once; while it stays stalled
//!   the next restart waits 30 s, doubling to 5 minutes.
//! - Transcription lag above [`TRANSCRIBE_LAG_MS`] is `Degraded`, never
//!   healthy.
//! - Below 5 GB free, audio records only in meetings and the indexer pauses
//!   (until 6 GB); below 2 GB audio is `Faulted(DiskFull)`, with screen.

use std::collections::BTreeMap;

use aftersight_audio::{AudioDeviceId, STALL_AFTER_MS};
use aftersight_config::AudioMode;
use aftersight_core::{AudioDeviceHealth, AudioDeviceKind, AudioHealth, AudioReason, AudioState};

use crate::supervisor::{
    DISK_FULL_BYTES, DISK_LOW_BYTES, DISK_LOW_CLEAR_BYTES, RESTART_BACKOFF_MAX_MS,
    RESTART_BACKOFF_START_MS,
};

/// Oldest chunk waiting for transcription above this age is degraded.
pub const TRANSCRIBE_LAG_MS: i64 = 15 * 60 * 1000;
/// A start that has no running device after this long is degraded.
pub const START_GRACE_MS: i64 = 15_000;

const DISK_FULL_NOTICE: &str = "Free disk is below 2 GB. Audio recording stopped.";
const DISK_LOW_NOTICE: &str =
    "Free disk is below 5 GB. Audio records only during meetings, and indexing is paused.";

/// What the audio runtime should do after one poll.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioEffect {
    /// Stop and start this device once (a stall).
    RestartDevice(AudioDeviceId),
    /// Capture may (true) or may not (false) hold devices. False on a fault:
    /// devices are released.
    SetCapture(bool),
    /// Record only during meetings (disk pressure), or back to the setting.
    SetMeetingsOnly(bool),
    /// Pause or resume the semantic indexer (disk pressure).
    PauseIndexer(bool),
    /// A fixed sentence for the user. No captured content.
    NotifyUser(&'static str),
}

/// Why audio may not start, decided once at start (and again after resume).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartBlock {
    /// `audio.enabled` is off.
    Off,
    /// No audio consent acknowledgement for the current notice.
    NoConsent,
    /// Microphone permission is not granted. Never prompted from here.
    NoPermission,
    /// VAD or speech-to-text models missing or not verifying.
    ModelsUnavailable,
    /// The last three crashes were in the audio or ML stack.
    CrashLoop,
    /// The stack could not be built.
    StartFailed,
    /// No audio server (Linux without `PipeWire`). Re-checked on every
    /// start attempt, so installing `PipeWire` is picked up.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    NoAudioServer,
}

impl StartBlock {
    const fn reason(self) -> AudioReason {
        match self {
            Self::Off => AudioReason::Off,
            Self::NoConsent => AudioReason::NoConsent,
            Self::NoPermission => AudioReason::NoPermission,
            Self::ModelsUnavailable => AudioReason::ModelsUnavailable,
            Self::CrashLoop => AudioReason::CrashLoopAudio,
            Self::NoAudioServer => AudioReason::NoAudioServer,
            Self::StartFailed => AudioReason::StartFailed,
        }
    }
}

/// One device in a sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceSample {
    /// The pipeline's device id (a hash; never reported).
    pub id: AudioDeviceId,
    /// Microphone or system audio.
    pub kind: AudioDeviceKind,
    /// When the pipeline started it; `None` when it is not started.
    pub started_at: Option<i64>,
    /// Last buffer seen.
    pub last_buffer_at: Option<i64>,
    /// Last chunk stored.
    pub last_chunk_persisted_at: Option<i64>,
    /// What the platform supervisor says, when it is not plainly running
    /// (no device, wedged, failed to start, permission revoked).
    pub platform: Option<AudioReason>,
}

/// One poll's inputs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioSample {
    /// Supervisor clock.
    pub now_ms: i64,
    /// The user paused capture, or the screen is locked.
    pub paused: bool,
    /// The user muted audio.
    pub muted: bool,
    /// Free bytes on the data volume. `None` keeps the disk band.
    pub disk_free_bytes: Option<u64>,
    /// Devices the platform knows about or the pipeline runs.
    pub devices: Vec<DeviceSample>,
    /// Chunks waiting for transcription.
    pub backlog: u64,
    /// Start of the oldest of them.
    pub oldest_pending_ts: Option<i64>,
    /// Parakeet was chosen and Whisper runs.
    pub stt_fallback: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DiskBand {
    Ok,
    Low,
    Full,
}

#[derive(Clone, Copy, Debug)]
struct DeviceTrack {
    sample: DeviceSample,
    stalled: bool,
    /// Restarted for a stall, and no buffer since.
    restarted: bool,
    backoff_ms: i64,
    next_restart_at: i64,
}

/// Audio's supervisor. One per daemon.
///
/// Capture, pause, mute and the fallback flag are independent facts, each
/// from its own source.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct AudioSupervisor {
    mode: AudioMode,
    blocked: Option<StartBlock>,
    fault: Option<AudioReason>,
    started_at: i64,
    disk: DiskBand,
    capture: bool,
    paused: bool,
    muted: bool,
    stt_fallback: bool,
    backlog: u64,
    oldest_pending_ts: Option<i64>,
    devices: BTreeMap<AudioDeviceId, DeviceTrack>,
}

impl AudioSupervisor {
    /// A supervisor for the configured `mode`. `blocked` is why audio may
    /// not start (`None` when it may); `now_ms` is when it started.
    #[must_use]
    pub fn new(mode: AudioMode, blocked: Option<StartBlock>, now_ms: i64) -> Self {
        Self {
            mode,
            blocked,
            fault: None,
            started_at: now_ms,
            disk: DiskBand::Ok,
            capture: blocked.is_none(),
            paused: false,
            muted: false,
            stt_fallback: false,
            backlog: 0,
            oldest_pending_ts: None,
            devices: BTreeMap::new(),
        }
    }

    /// Audio may hold devices now: allowed to start and not faulted.
    #[cfg(test)]
    #[must_use]
    pub const fn capture_allowed(&self) -> bool {
        self.capture
    }

    /// The mode in effect: disk pressure narrows `always` and `mic_only` to
    /// meetings only.
    #[must_use]
    pub const fn effective_mode(&self) -> AudioMode {
        if matches!(self.disk, DiskBand::Low | DiskBand::Full) {
            AudioMode::MeetingsOnly
        } else {
            self.mode
        }
    }

    /// The start block, if any.
    #[must_use]
    pub const fn blocked(&self) -> Option<StartBlock> {
        self.blocked
    }

    /// The stack could not start (or could, after a resume).
    pub fn set_blocked(&mut self, blocked: Option<StartBlock>) {
        self.blocked = blocked;
        self.capture = blocked.is_none() && self.fault.is_none();
    }

    /// The user's explicit resume: clears a fault, or audio disabled by a
    /// crash loop. Returns true when there was one (the caller then forgets
    /// audio crashes and resumes or starts audio). A cause that is still
    /// there faults again at the next poll.
    pub fn resume(&mut self, now_ms: i64) -> bool {
        let mut had = self.fault.take().is_some();
        if self.blocked == Some(StartBlock::CrashLoop) {
            self.blocked = None;
            had = true;
        }
        if had {
            self.started_at = now_ms;
            for track in self.devices.values_mut() {
                track.stalled = false;
                track.restarted = false;
                track.backoff_ms = RESTART_BACKOFF_START_MS;
                track.next_restart_at = i64::MIN;
            }
        }
        self.capture = self.blocked.is_none();
        had
    }

    /// Applies one sample.
    #[must_use]
    pub fn poll(&mut self, sample: &AudioSample) -> Vec<AudioEffect> {
        let mut effects = Vec::new();
        self.paused = sample.paused;
        self.muted = sample.muted;
        self.stt_fallback = sample.stt_fallback;
        self.backlog = sample.backlog;
        self.oldest_pending_ts = sample.oldest_pending_ts;
        if let Some(free) = sample.disk_free_bytes {
            self.note_disk(free, &mut effects);
        }
        let seen: Vec<AudioDeviceId> = sample.devices.iter().map(|device| device.id).collect();
        self.devices.retain(|id, _| seen.contains(id));
        for device in &sample.devices {
            let track = self.devices.entry(device.id).or_insert(DeviceTrack {
                sample: *device,
                stalled: false,
                restarted: false,
                backoff_ms: RESTART_BACKOFF_START_MS,
                next_restart_at: i64::MIN,
            });
            track.sample = *device;
            if device.platform == Some(AudioReason::PermissionRevoked) {
                self.fault(AudioReason::PermissionRevoked, &mut effects);
            }
        }
        if self.live() {
            self.note_stalls(sample.now_ms, &mut effects);
        }
        effects
    }

    fn fault(&mut self, reason: AudioReason, effects: &mut Vec<AudioEffect>) {
        if self.fault.is_some() {
            return;
        }
        self.fault = Some(reason);
        if self.capture {
            self.capture = false;
            effects.push(AudioEffect::SetCapture(false));
        }
    }

    fn note_disk(&mut self, free: u64, effects: &mut Vec<AudioEffect>) {
        let next = next_band(self.disk, free);
        if next == self.disk {
            // Still full after a resume: fault again (no second notice).
            if next == DiskBand::Full && self.blocked.is_none() {
                self.fault(AudioReason::DiskFull, effects);
            }
            return;
        }
        let was_low = self.disk != DiskBand::Ok;
        let is_low = next != DiskBand::Ok;
        if is_low != was_low {
            effects.push(AudioEffect::PauseIndexer(is_low));
            if self.mode != AudioMode::MeetingsOnly {
                effects.push(AudioEffect::SetMeetingsOnly(is_low));
            }
            if is_low && next == DiskBand::Low {
                effects.push(AudioEffect::NotifyUser(DISK_LOW_NOTICE));
            }
        }
        if next == DiskBand::Full && self.blocked.is_none() {
            effects.push(AudioEffect::NotifyUser(DISK_FULL_NOTICE));
            self.fault(AudioReason::DiskFull, effects);
        }
        self.disk = next;
    }

    /// Running or degraded with devices to watch.
    fn live(&self) -> bool {
        self.capture && !self.paused && !self.muted
    }

    fn note_stalls(&mut self, now_ms: i64, effects: &mut Vec<AudioEffect>) {
        for (id, track) in &mut self.devices {
            let Some(started) = track.sample.started_at else {
                track.stalled = false;
                continue;
            };
            let last_buffer = track.sample.last_buffer_at;
            let since = last_buffer.unwrap_or(started).max(started);
            let quiet = now_ms.saturating_sub(since) >= STALL_AFTER_MS;
            let buffered_since_start = last_buffer.is_some_and(|at| at >= started);
            if !quiet && buffered_since_start {
                // Buffers again: the next stall starts the backoff over.
                track.stalled = false;
                track.restarted = false;
                track.backoff_ms = RESTART_BACKOFF_START_MS;
                track.next_restart_at = i64::MIN;
                continue;
            }
            if !quiet {
                // A start still in its grace period. After a stall restart
                // the device stays stalled until a buffer arrives, and the
                // backoff is kept: a restart alone is not progress.
                track.stalled = track.restarted;
                continue;
            }
            track.stalled = true;
            if now_ms < track.next_restart_at {
                continue;
            }
            track.restarted = true;
            effects.push(AudioEffect::RestartDevice(*id));
            track.next_restart_at = now_ms.saturating_add(track.backoff_ms);
            track.backoff_ms = track.backoff_ms.saturating_mul(2).min(RESTART_BACKOFF_MAX_MS);
        }
    }

    /// The `audio` section of the health report.
    #[must_use]
    pub fn health(&self, now_ms: i64) -> AudioHealth {
        let (state, mut reasons) = self.state(now_ms);
        let devices = self
            .devices
            .values()
            .filter(|track| self.capture || track.sample.started_at.is_some())
            .map(|track| self.device_health(track, state, now_ms))
            .collect();
        reasons.sort_unstable();
        reasons.dedup();
        AudioHealth {
            state,
            reasons,
            mode: mode_name(self.effective_mode()),
            devices,
            transcribe_backlog: self.backlog,
            transcribe_lag_ms: self.lag(now_ms),
        }
    }

    fn lag(&self, now_ms: i64) -> Option<i64> {
        self.oldest_pending_ts.map(|ts| now_ms.saturating_sub(ts).max(0))
    }

    fn state(&self, now_ms: i64) -> (AudioState, Vec<AudioReason>) {
        if let Some(reason) = self.fault {
            return (AudioState::Faulted, vec![reason]);
        }
        if let Some(block) = self.blocked {
            // Off, or turned off by the crash rule, is disabled. Switched on
            // but unable to start is degraded: something for the user to fix.
            let state = if matches!(block, StartBlock::Off | StartBlock::CrashLoop) {
                AudioState::Disabled
            } else {
                AudioState::Degraded
            };
            return (state, vec![block.reason()]);
        }
        if self.paused {
            return (AudioState::Paused, Vec::new());
        }
        if self.muted {
            return (AudioState::Muted, Vec::new());
        }
        let mut reasons = Vec::new();
        if self.disk == DiskBand::Low {
            reasons.push(AudioReason::DiskLow);
        }
        if self.lag(now_ms).is_some_and(|lag| lag > TRANSCRIBE_LAG_MS) {
            reasons.push(AudioReason::TranscriptionLag);
        }
        if self.stt_fallback {
            reasons.push(AudioReason::SttFallback);
        }
        for track in self.devices.values() {
            if track.stalled {
                reasons.push(AudioReason::Stalled);
            }
            if let Some(reason) = track.sample.platform {
                reasons.push(reason);
            }
        }
        let any_started = self.devices.values().any(|track| track.sample.started_at.is_some());
        let between_meetings = self.effective_mode() == AudioMode::MeetingsOnly;
        if !any_started && !between_meetings && reasons.is_empty() {
            if now_ms.saturating_sub(self.started_at) < START_GRACE_MS {
                return (AudioState::Starting, Vec::new());
            }
            reasons.push(AudioReason::NoDevice);
        }
        if reasons.is_empty() {
            (AudioState::Running, reasons)
        } else {
            (AudioState::Degraded, reasons)
        }
    }

    fn device_health(
        &self,
        track: &DeviceTrack,
        subsystem: AudioState,
        now_ms: i64,
    ) -> AudioDeviceHealth {
        let age = |ts: Option<i64>| ts.map(|ts| now_ms.saturating_sub(ts).max(0));
        let (state, reason) = match subsystem {
            AudioState::Running | AudioState::Degraded | AudioState::Starting => {
                if track.stalled {
                    (AudioState::Degraded, Some(AudioReason::Stalled))
                } else if let Some(reason) = track.sample.platform {
                    (AudioState::Degraded, Some(reason))
                } else if track.sample.started_at.is_some() {
                    (AudioState::Running, None)
                } else {
                    // Released between meetings.
                    (AudioState::Paused, None)
                }
            }
            AudioState::Faulted => (AudioState::Faulted, self.fault),
            other => (other, None),
        };
        AudioDeviceHealth {
            kind: track.sample.kind,
            state,
            reason,
            last_chunk_age_ms: age(track.sample.last_chunk_persisted_at),
            last_buffer_age_ms: age(track.sample.last_buffer_at),
        }
    }
}

/// The wire name of a mode.
#[must_use]
pub const fn mode_name(mode: AudioMode) -> &'static str {
    match mode {
        AudioMode::MicOnly => "mic_only",
        AudioMode::MeetingsOnly => "meetings_only",
        AudioMode::Always => "always",
    }
}

const fn next_band(current: DiskBand, free: u64) -> DiskBand {
    if free < DISK_FULL_BYTES {
        DiskBand::Full
    } else if free < DISK_LOW_BYTES {
        DiskBand::Low
    } else if free >= DISK_LOW_CLEAR_BYTES {
        DiskBand::Ok
    } else {
        // Between 5 and 6 GB: stay where we are (no flapping), but a full
        // disk that recovered past 5 GB is low, not full.
        match current {
            DiskBand::Full => DiskBand::Low,
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use aftersight_audio::AudioDeviceId;
    use aftersight_config::AudioMode;
    use aftersight_core::{AudioDeviceKind, AudioReason, AudioState};

    use super::{
        AudioEffect, AudioSample, AudioSupervisor, DeviceSample, StartBlock, START_GRACE_MS,
        TRANSCRIBE_LAG_MS,
    };
    use crate::supervisor::{
        DISK_FULL_BYTES, DISK_LOW_BYTES, DISK_LOW_CLEAR_BYTES, RESTART_BACKOFF_MAX_MS,
        RESTART_BACKOFF_START_MS,
    };

    const GB: u64 = 1024 * 1024 * 1024;
    const T0: i64 = 1_000_000;

    fn mic() -> AudioDeviceId {
        AudioDeviceId::from_uid("BuiltInMicrophoneDevice")
    }

    fn device(started: Option<i64>, buffer: Option<i64>) -> DeviceSample {
        DeviceSample {
            id: mic(),
            kind: AudioDeviceKind::Mic,
            started_at: started,
            last_buffer_at: buffer,
            last_chunk_persisted_at: None,
            platform: None,
        }
    }

    fn sample(now: i64, devices: Vec<DeviceSample>) -> AudioSample {
        AudioSample {
            now_ms: now,
            paused: false,
            muted: false,
            disk_free_bytes: Some(100 * GB),
            devices,
            backlog: 0,
            oldest_pending_ts: None,
            stt_fallback: false,
        }
    }

    #[test]
    fn disabled_starting_running_and_the_reason_audio_is_off() {
        for (block, state, reason) in [
            (StartBlock::Off, AudioState::Disabled, AudioReason::Off),
            (StartBlock::CrashLoop, AudioState::Disabled, AudioReason::CrashLoopAudio),
            (StartBlock::NoConsent, AudioState::Degraded, AudioReason::NoConsent),
            (StartBlock::NoPermission, AudioState::Degraded, AudioReason::NoPermission),
            (StartBlock::ModelsUnavailable, AudioState::Degraded, AudioReason::ModelsUnavailable),
            (StartBlock::StartFailed, AudioState::Degraded, AudioReason::StartFailed),
            (StartBlock::NoAudioServer, AudioState::Degraded, AudioReason::NoAudioServer),
        ] {
            let mut audio = AudioSupervisor::new(AudioMode::Always, Some(block), T0);
            assert!(!audio.capture_allowed());
            let _ = audio.poll(&sample(T0 + 1, Vec::new()));
            let health = audio.health(T0 + 1);
            assert_eq!((health.state, health.reasons), (state, vec![reason]));
        }
        let mut audio = AudioSupervisor::new(AudioMode::Always, None, T0);
        let _ = audio.poll(&sample(T0 + 1, Vec::new()));
        assert_eq!(audio.health(T0 + 1).state, AudioState::Starting);
        let _ = audio.poll(&sample(T0 + 2_000, vec![device(Some(T0 + 1_000), Some(T0 + 1_900))]));
        let health = audio.health(T0 + 2_000);
        assert_eq!(health.state, AudioState::Running);
        assert!(health.healthy());
        assert_eq!(health.devices[0].kind, AudioDeviceKind::Mic);
        assert_eq!(health.devices[0].last_buffer_age_ms, Some(100));
        // No device at all after the grace period is degraded, not running.
        let mut empty = AudioSupervisor::new(AudioMode::Always, None, T0);
        let _ = empty.poll(&sample(T0 + START_GRACE_MS, Vec::new()));
        let health = empty.health(T0 + START_GRACE_MS);
        assert_eq!(
            (health.state, health.reasons),
            (AudioState::Degraded, vec![AudioReason::NoDevice])
        );
    }

    #[test]
    fn a_stalled_device_restarts_once_then_backs_off_to_five_minutes() {
        let mut audio = AudioSupervisor::new(AudioMode::Always, None, T0);
        let start = T0;
        let mut restarts = Vec::new();
        let mut now = start;
        while now < start + 20 * 60_000 {
            let effects = audio.poll(&sample(now, vec![device(Some(start), Some(start))]));
            if effects.contains(&AudioEffect::RestartDevice(mic())) {
                restarts.push(now - start);
            }
            now += 1_000;
        }
        // 10 s to stall, then +30 s, +60 s, +120 s, +240 s, then every 300 s.
        let gaps: Vec<i64> = restarts.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(restarts[0], 10_000, "one restart at the stall");
        assert_eq!(gaps[..4], [RESTART_BACKOFF_START_MS, 60_000, 120_000, 240_000]);
        assert!(gaps[4..].iter().all(|gap| *gap == RESTART_BACKOFF_MAX_MS), "{gaps:?}");
        let health = audio.health(now);
        assert_eq!(health.state, AudioState::Degraded);
        assert_eq!(health.reasons, vec![AudioReason::Stalled]);
        assert_eq!(health.devices[0].state, AudioState::Degraded);
        assert!(!health.healthy());

        // Buffers again: running, and the next stall starts from 30 s.
        let effects = audio.poll(&sample(now, vec![device(Some(start), Some(now))]));
        assert_eq!(effects, Vec::new());
        assert_eq!(audio.health(now).state, AudioState::Running);
        let mut later = Vec::new();
        for step in 0..60 {
            let at = now + step * 1_000;
            if audio
                .poll(&sample(at, vec![device(Some(start), Some(now))]))
                .contains(&AudioEffect::RestartDevice(mic()))
            {
                later.push(at - now);
            }
        }
        assert_eq!(later, vec![10_000, 40_000]);
    }

    #[test]
    fn transcription_lag_is_degraded_never_healthy() {
        let mut audio = AudioSupervisor::new(AudioMode::Always, None, T0);
        let now = T0 + TRANSCRIBE_LAG_MS + 5_000;
        let mut lagging = sample(now, vec![device(Some(now - 1_000), Some(now))]);
        lagging.backlog = 40;
        lagging.oldest_pending_ts = Some(T0);
        let _ = audio.poll(&lagging);
        let health = audio.health(now);
        assert_eq!(health.state, AudioState::Degraded);
        assert_eq!(health.reasons, vec![AudioReason::TranscriptionLag]);
        assert_eq!(health.transcribe_backlog, 40);
        assert_eq!(health.transcribe_lag_ms, Some(TRANSCRIBE_LAG_MS + 5_000));
        assert!(!health.healthy());
        lagging.oldest_pending_ts = Some(now - 60_000);
        let _ = audio.poll(&lagging);
        assert!(audio.health(now).healthy(), "a minute behind is fine");
    }

    #[test]
    fn low_disk_narrows_to_meetings_and_pauses_the_indexer_and_full_disk_faults() {
        let mut audio = AudioSupervisor::new(AudioMode::Always, None, T0);
        let clock = std::cell::Cell::new(T0);
        let at = |audio: &mut AudioSupervisor, free: u64| {
            let now = clock.get() + 1_000;
            clock.set(now);
            let mut next = sample(now, vec![device(Some(T0), Some(now))]);
            next.disk_free_bytes = Some(free);
            (audio.poll(&next), audio.health(now))
        };
        let (effects, health) = at(&mut audio, DISK_LOW_BYTES - 1);
        assert!(effects.contains(&AudioEffect::PauseIndexer(true)));
        assert!(effects.contains(&AudioEffect::SetMeetingsOnly(true)));
        assert_eq!(health.mode, "meetings_only");
        assert_eq!(
            (health.state, health.reasons),
            (AudioState::Degraded, vec![AudioReason::DiskLow])
        );
        assert!(audio.capture_allowed(), "still recording meetings");

        let (effects, _) = at(&mut audio, DISK_LOW_BYTES + GB / 2);
        assert!(effects.is_empty(), "between 5 and 6 GB nothing flaps");
        let (effects, health) = at(&mut audio, DISK_FULL_BYTES - 1);
        assert!(effects.contains(&AudioEffect::SetCapture(false)));
        assert_eq!(
            (health.state, health.reasons),
            (AudioState::Faulted, vec![AudioReason::DiskFull])
        );
        assert!(!audio.capture_allowed());

        // Space comes back: still faulted until the user resumes.
        let (effects, health) = at(&mut audio, DISK_LOW_CLEAR_BYTES);
        assert_eq!(
            effects,
            vec![AudioEffect::PauseIndexer(false), AudioEffect::SetMeetingsOnly(false)]
        );
        assert_eq!(health.state, AudioState::Faulted, "never resumes on its own");
        assert!(audio.resume(clock.get()));
        assert!(audio.capture_allowed());
        let (_, health) = at(&mut audio, DISK_LOW_CLEAR_BYTES);
        assert_eq!((health.state, health.mode), (AudioState::Running, "always"));

        // A resume while the disk is still full faults again at once.
        let _ = at(&mut audio, DISK_FULL_BYTES - 1);
        assert!(audio.resume(clock.get()));
        let (effects, health) = at(&mut audio, DISK_FULL_BYTES - 1);
        assert_eq!(health.state, AudioState::Faulted);
        assert!(effects.contains(&AudioEffect::SetCapture(false)));
    }

    #[test]
    fn the_indexer_pauses_on_low_disk_even_with_audio_off() {
        let mut audio = AudioSupervisor::new(AudioMode::MeetingsOnly, Some(StartBlock::Off), T0);
        let mut low = sample(T0, Vec::new());
        low.disk_free_bytes = Some(DISK_LOW_BYTES - 1);
        assert_eq!(
            audio.poll(&low),
            vec![AudioEffect::PauseIndexer(true), AudioEffect::NotifyUser(super::DISK_LOW_NOTICE)]
        );
        low.disk_free_bytes = Some(DISK_FULL_BYTES - 1);
        let effects = audio.poll(&low);
        assert!(!effects.contains(&AudioEffect::SetCapture(false)), "nothing to stop");
        assert_eq!(audio.health(T0).state, AudioState::Disabled);
    }

    #[test]
    fn revoked_permission_faults_until_resume_and_pause_and_mute_are_not_faults() {
        let mut audio = AudioSupervisor::new(AudioMode::Always, None, T0);
        let mut revoked = device(Some(T0), Some(T0));
        revoked.platform = Some(AudioReason::PermissionRevoked);
        let effects = audio.poll(&sample(T0 + 1_000, vec![revoked]));
        assert_eq!(effects, vec![AudioEffect::SetCapture(false)]);
        let health = audio.health(T0 + 1_000);
        assert_eq!(
            (health.state, health.reasons.clone()),
            (AudioState::Faulted, vec![AudioReason::PermissionRevoked])
        );
        assert_eq!(health.devices[0].state, AudioState::Faulted);
        // No further restarts or effects while faulted.
        assert_eq!(audio.poll(&sample(T0 + 60_000, vec![device(Some(T0), Some(T0))])), Vec::new());
        assert!(audio.resume(T0 + 60_000));
        assert!(!audio.resume(T0 + 60_000), "nothing left to resume");

        let mut paused = sample(T0 + 61_000, vec![device(None, None)]);
        paused.paused = true;
        let _ = audio.poll(&paused);
        assert_eq!(audio.health(T0 + 61_000).state, AudioState::Paused);
        paused.paused = false;
        paused.muted = true;
        let _ = audio.poll(&paused);
        assert_eq!(audio.health(T0 + 61_000).state, AudioState::Muted);
    }

    #[test]
    fn a_crash_loop_disables_audio_until_the_user_resumes() {
        let mut audio = AudioSupervisor::new(AudioMode::Always, Some(StartBlock::CrashLoop), T0);
        assert!(!audio.capture_allowed());
        let health = audio.health(T0);
        assert_eq!(
            (health.state, health.reasons),
            (AudioState::Disabled, vec![AudioReason::CrashLoopAudio])
        );
        // Time alone does not clear it.
        let _ = audio.poll(&sample(T0 + 3_600_000, Vec::new()));
        assert_eq!(audio.health(T0 + 3_600_000).state, AudioState::Disabled);
        assert!(audio.resume(T0 + 1));
        assert!(audio.capture_allowed());
        assert_eq!(audio.blocked(), None);
    }

    #[test]
    fn meetings_only_between_meetings_is_running_with_devices_released() {
        let mut audio = AudioSupervisor::new(AudioMode::MeetingsOnly, None, T0);
        let _ = audio.poll(&sample(T0 + START_GRACE_MS * 2, vec![device(None, None)]));
        let health = audio.health(T0 + START_GRACE_MS * 2);
        assert_eq!(health.state, AudioState::Running);
        assert_eq!(health.devices[0].state, AudioState::Paused);
        assert!(health.healthy());
    }
}
