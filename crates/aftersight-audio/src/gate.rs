//! The single place that decides whether audio may be kept.
//!
//! Every reason to drop audio is checked here, in a fixed order, and every
//! drop is counted in [`Metrics`] by reason (`audio_dropped_*`, in
//! milliseconds of audio). The pipeline asks before resampling (audio heard
//! while the gate is closed is discarded, never buffered) and the store asks
//! again before it writes (a chunk cut before a pause is not written during
//! it).
//!
//! The default policy is closed: no consent, `meetings_only`, no meeting.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use aftersight_config::AudioMode;
use aftersight_core::{AudioDropReason, MeetingId, Metrics};

use crate::traits::AudioSystemState;
use crate::types::DeviceKind;

/// What the daemon tells the gate. Pause and lock come from
/// [`AudioSystemState`] instead, read at every check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // Independent facts, each set by its own source.
pub struct GatePolicy {
    /// Audio is enabled and its consent was acknowledged (Prompt 12).
    pub consent: bool,
    /// The recording mode from settings.
    pub mode: AudioMode,
    /// A meeting is in progress (Prompt 11).
    pub in_meeting: bool,
    /// The meeting consent notice is acknowledged for the user's
    /// jurisdiction. Until then a meeting's system audio (other people's
    /// voices) is not kept; the microphone is.
    pub meeting_notice: bool,
    /// The meeting whose notice was acknowledged (one-party reminder, or
    /// "Recording OK"). A finished system-audio chunk heard in a meeting is
    /// written only under this meeting's notice, even after it ended.
    pub noticed: Option<MeetingId>,
    /// The user chose "Don't record this meeting": nothing is kept until it
    /// ends, and no chunk of [`GatePolicy::declined`] is ever written.
    pub dont_record: bool,
    /// The meeting the user chose not to record.
    pub declined: Option<MeetingId>,
    /// The user muted audio recording.
    pub muted: bool,
    /// An excluded state, such as an excluded app in front.
    pub excluded: bool,
    /// An excluded app is playing sound that the system-audio capture
    /// cannot leave out (Windows). Closes system audio only.
    pub excluded_app_audio: bool,
}

impl Default for GatePolicy {
    /// Closed: nothing is kept until the daemon opens it.
    fn default() -> Self {
        Self {
            consent: false,
            mode: AudioMode::MeetingsOnly,
            in_meeting: false,
            meeting_notice: false,
            noticed: None,
            dont_record: false,
            declined: None,
            muted: false,
            excluded: false,
            excluded_app_audio: false,
        }
    }
}

impl GatePolicy {
    /// Consent given, recording in `mode`, nothing else closing the gate.
    #[must_use]
    pub fn recording(mode: AudioMode) -> Self {
        Self { consent: true, mode, ..Self::default() }
    }
}

/// The audio gate. Clones share it.
#[derive(Clone)]
pub struct AudioGate {
    system: Arc<dyn AudioSystemState>,
    policy: Arc<Mutex<GatePolicy>>,
    metrics: Arc<Metrics>,
}

impl AudioGate {
    /// A gate reading pause and lock from `system` and counting into `metrics`.
    #[must_use]
    pub fn new(
        system: Arc<dyn AudioSystemState>,
        metrics: Arc<Metrics>,
        policy: GatePolicy,
    ) -> Self {
        Self { system, policy: Arc::new(Mutex::new(policy)), metrics }
    }

    /// An open gate: consent given, `always` mode, counting into its own
    /// [`Metrics`]. For harnesses and tests; pause and lock still close it.
    #[must_use]
    pub fn always(system: Arc<dyn AudioSystemState>) -> Self {
        Self::new(system, Arc::new(Metrics::new()), GatePolicy::recording(AudioMode::Always))
    }

    /// The current policy.
    #[must_use]
    pub fn policy(&self) -> GatePolicy {
        *lock(&self.policy)
    }

    /// Changes the policy (the daemon calls this on settings, consent,
    /// meeting, mute, and exclusion changes).
    pub fn set_policy(&self, update: impl FnOnce(&mut GatePolicy)) {
        update(&mut lock(&self.policy));
    }

    /// The counters it writes to.
    #[must_use]
    pub fn metrics(&self) -> &Arc<Metrics> {
        &self.metrics
    }

    /// Why audio from a `kind` device may not be kept now, or `Ok`.
    ///
    /// # Errors
    ///
    /// The first reason that applies, in this order: no consent, a declined
    /// meeting, paused, locked, muted, excluded, an excluded app playing (system
    /// audio only), `mic_only` for system audio, no meeting in
    /// `meetings_only`, system audio in a meeting whose notice is not
    /// acknowledged.
    pub fn check(&self, kind: DeviceKind) -> Result<(), AudioDropReason> {
        self.check_heard(kind, None)
    }

    /// [`AudioGate::check`] for a finished chunk about to be written.
    /// A chunk heard during a meeting (`meeting` is set) may be written
    /// after the meeting ended in `meetings_only` mode: the gate was open
    /// when it was heard. Every other reason still applies, and a system
    /// chunk heard in a meeting also needs that meeting's notice
    /// ([`GatePolicy::noticed`]); a chunk of a declined meeting never passes.
    ///
    /// # Errors
    ///
    /// As [`AudioGate::check`].
    pub fn check_chunk(
        &self,
        kind: DeviceKind,
        meeting: Option<MeetingId>,
    ) -> Result<(), AudioDropReason> {
        self.check_heard(kind, meeting)
    }

    fn check_heard(
        &self,
        kind: DeviceKind,
        heard_in: Option<MeetingId>,
    ) -> Result<(), AudioDropReason> {
        let policy = self.policy();
        if !policy.consent {
            return Err(AudioDropReason::NoConsent);
        }
        if policy.dont_record || (heard_in.is_some() && heard_in == policy.declined) {
            return Err(AudioDropReason::MeetingDeclined);
        }
        if self.system.is_paused() {
            return Err(AudioDropReason::Paused);
        }
        if self.system.is_screen_locked() {
            return Err(AudioDropReason::Locked);
        }
        if policy.muted {
            return Err(AudioDropReason::Muted);
        }
        if policy.excluded {
            return Err(AudioDropReason::Excluded);
        }
        if policy.excluded_app_audio && kind == DeviceKind::System {
            return Err(AudioDropReason::ExcludedAppActive);
        }
        match policy.mode {
            AudioMode::MicOnly if kind == DeviceKind::System => {
                return Err(AudioDropReason::MicOnly);
            }
            AudioMode::MeetingsOnly if !policy.in_meeting && heard_in.is_none() => {
                return Err(AudioDropReason::NoMeeting);
            }
            _ => {}
        }
        if kind == DeviceKind::System {
            let live_without = policy.in_meeting && !policy.meeting_notice;
            let heard_without = heard_in.is_some() && heard_in != policy.noticed;
            if live_without || heard_without {
                return Err(AudioDropReason::NoMeetingConsent);
            }
        }
        Ok(())
    }

    /// [`AudioGate::check`], counting `ms` milliseconds of dropped audio under
    /// the reason when closed. Returns whether the audio may be kept.
    #[must_use]
    pub fn admit(&self, kind: DeviceKind, ms: u64) -> bool {
        self.count(self.check(kind), ms)
    }

    /// [`AudioGate::check_chunk`], counting like [`AudioGate::admit`].
    #[must_use]
    pub fn admit_chunk(&self, kind: DeviceKind, meeting: Option<MeetingId>, ms: u64) -> bool {
        self.count(self.check_chunk(kind, meeting), ms)
    }

    fn count(&self, verdict: Result<(), AudioDropReason>, ms: u64) -> bool {
        match verdict {
            Ok(()) => true,
            Err(reason) => {
                self.metrics.record_audio_dropped(reason, ms);
                false
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
