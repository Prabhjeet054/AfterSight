//! Applies meeting transitions: the meetings row, the gate, the pipeline's
//! meeting stamp, and (in `meetings_only` mode) opening and releasing the
//! devices. Also the poller thread that feeds it signals.
//!
//! On a start, consent is decided FIRST (Prompt 12). Where the meeting
//! notice is the banner (all-party, mixed, or unclear jurisdictions, or
//! `consent.meeting_notice = always_ask`) every meeting starts with its
//! system audio closed, only the user's microphone is kept, and
//! [`AudioEvent::MeetingStarted`] asks for the banner until the user chooses
//! "Recording OK" ([`MeetingController::recording_ok`]). Where it is the
//! reminder, the `audio_enable` acknowledgement for the jurisdiction covers
//! the meeting. "Don't record this meeting" ([`MeetingController::dont_record`])
//! closes the gate for the rest of the meeting and deletes what was kept.
//!
//! Every call blocks on the store. They come from the `aftersight-meetings`
//! thread, or from the API on a blocking task; one lock orders them.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use aftersight_config::{AudioMode, MeetingNotice, AUDIO_NOTICE_VERSION, MEETING_NOTICE_VERSION};
use aftersight_core::{Clock, MeetingId, TokenId};
use aftersight_db::{ConsentKind, MeetingForgotten, MeetingStart};

use crate::error::AudioError;
use crate::event::AudioEvent;
use crate::gate::AudioGate;
use crate::meeting::{
    MeetingApps, MeetingContext, MeetingPhase, MeetingSignals, MeetingStateMachine, MeetingTimings,
    MeetingTransition,
};
use crate::pipeline::AudioPipeline;
use crate::traits::{MeetingCapture, MeetingSignalSource, MeetingStore};

/// How often the poller reads the signals.
pub const MEETING_POLL: Duration = Duration::from_secs(1);

/// Settings the controller needs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MeetingConfig {
    /// The recording mode. Devices open and close with meetings only in
    /// `meetings_only`.
    pub mode: AudioMode,
    /// `consent.jurisdiction`.
    pub jurisdiction: String,
    /// What a meeting start shows, from the jurisdiction and
    /// `consent.meeting_notice` ([`aftersight_config::meeting_notice`]).
    pub notice: MeetingNotice,
    /// Confirm and grace periods.
    pub timings: MeetingTimings,
}

/// Counters.
#[derive(Debug, Default)]
pub struct MeetingStats {
    /// Meetings started (detected or manual).
    pub started: AtomicU64,
    /// Meetings ended.
    pub ended: AtomicU64,
    /// Meetings started without the consent notice acknowledged.
    pub notice_required: AtomicU64,
    /// Store calls that failed (the gate stayed closed for that meeting).
    pub store_failed: AtomicU64,
    /// Meetings a crash had left open, closed at startup.
    pub recovered: AtomicU64,
    /// Meetings the user chose not to record.
    pub declined: AtomicU64,
}

struct Current {
    machine: MeetingStateMachine,
    meeting: Option<MeetingId>,
    /// When the meeting in progress started (its first signal).
    started_at: i64,
    /// The user chose "Don't record this meeting"; its row is gone.
    declined: bool,
}

/// Owns the [`MeetingStateMachine`] and applies its transitions.
pub struct MeetingController {
    current: Mutex<Current>,
    config: MeetingConfig,
    store: Arc<dyn MeetingStore>,
    capture: Arc<dyn MeetingCapture>,
    gate: AudioGate,
    pipeline: AudioPipeline,
    clock: Arc<dyn Clock>,
    stats: MeetingStats,
}

impl MeetingController {
    /// A controller in `Idle`. Closes meetings a crash left open.
    #[must_use]
    pub fn new(
        config: MeetingConfig,
        apps: MeetingApps,
        store: Arc<dyn MeetingStore>,
        capture: Arc<dyn MeetingCapture>,
        gate: AudioGate,
        pipeline: AudioPipeline,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let stats = MeetingStats::default();
        match store.close_open_meetings() {
            Ok(closed) => {
                stats.recovered.store(closed, Ordering::Relaxed);
            }
            Err(_) => bump(&stats.store_failed),
        }
        gate.set_policy(|policy| {
            policy.in_meeting = false;
            policy.meeting_notice = false;
            policy.noticed = None;
            policy.dont_record = false;
        });
        Self {
            current: Mutex::new(Current {
                machine: MeetingStateMachine::new(apps, config.timings),
                meeting: None,
                started_at: 0,
                declined: false,
            }),
            config,
            store,
            capture,
            gate,
            pipeline,
            clock,
            stats,
        }
    }

    /// Counters.
    #[must_use]
    pub const fn stats(&self) -> &MeetingStats {
        &self.stats
    }

    /// The phase and the meeting in progress.
    #[must_use]
    pub fn state(&self) -> (MeetingPhase, Option<MeetingId>) {
        let current = lock(&self.current);
        (current.machine.phase(), current.meeting)
    }

    /// The meeting in progress: its id, whether only the microphone is
    /// kept until "Recording OK", and whether that was chosen. `None` when
    /// there is none or it was declined.
    #[must_use]
    pub fn current(&self) -> Option<(MeetingId, bool, bool)> {
        let current = lock(&self.current);
        let meeting = current.meeting.filter(|_| !current.declined)?;
        let policy = self.gate.policy();
        let open = policy.noticed == Some(meeting);
        let asked = self.config.notice == MeetingNotice::Banner;
        Some((meeting, !open, asked && open))
    }

    /// Feeds one signal snapshot taken now.
    pub fn observe(&self, signals: &MeetingSignals) {
        let now = self.clock.now_ms();
        let mut current = lock(&self.current);
        let transitions = current.machine.observe(now, signals);
        self.apply(&mut current, transitions);
    }

    /// The user starts a meeting (UI or CLI). Audited. Returns the meeting
    /// in progress afterwards.
    pub fn manual_start(&self, actor: Option<TokenId>) -> Option<MeetingId> {
        let now = self.clock.now_ms();
        let mut current = lock(&self.current);
        let transitions = current.machine.manual_start(now, None);
        self.apply(&mut current, transitions);
        let meeting = current.meeting;
        self.audit(now, actor, "meeting.manual_start", meeting);
        meeting
    }

    /// The user stops the meeting in progress (UI or CLI). Audited. Returns
    /// the meeting it ended.
    pub fn manual_stop(&self, actor: Option<TokenId>) -> Option<MeetingId> {
        let now = self.clock.now_ms();
        let mut current = lock(&self.current);
        let ended = current.meeting;
        let transitions = current.machine.manual_stop(now);
        self.apply(&mut current, transitions);
        self.audit(now, actor, "meeting.manual_stop", ended);
        ended
    }

    /// "Recording OK" for the meeting in progress: records a
    /// `meeting_notice` acknowledgement, links the meeting to it, and opens
    /// the meeting's system audio. Audited. Returns the meeting, or `None`
    /// when there is none (or it was declined, or the store failed: then
    /// nothing opens).
    pub fn recording_ok(&self, actor: Option<TokenId>) -> Option<MeetingId> {
        let now = self.clock.now_ms();
        let current = lock(&self.current);
        let meeting = current.meeting.filter(|_| !current.declined);
        let opened = meeting.and_then(|meeting| {
            let recorded = self.store.record_consent(
                ConsentKind::MeetingNotice,
                &self.config.jurisdiction,
                MEETING_NOTICE_VERSION,
                now,
            );
            // Read back, never taken on our own word: an acknowledgement
            // given during this meeting.
            let since = current.started_at;
            let ack = recorded.ok().and_then(|_| {
                self.consent(ConsentKind::MeetingNotice, MEETING_NOTICE_VERSION, since)
            })?;
            if self.store.set_meeting_consent(meeting, ack).is_err() {
                bump(&self.stats.store_failed);
            }
            self.gate.set_policy(|policy| {
                policy.meeting_notice = true;
                policy.noticed = Some(meeting);
            });
            self.pipeline.emit(AudioEvent::MeetingConsented { meeting });
            Some(meeting)
        });
        if meeting.is_some() && opened.is_none() {
            bump(&self.stats.store_failed);
        }
        self.audit(now, actor, "meeting.recording_ok", opened);
        opened
    }

    /// "Don't record this meeting": nothing more is kept until it ends (in
    /// `meetings_only` the devices are released), and everything kept for
    /// it is deleted: chunks, transcripts, search rows, voiceprints, and the
    /// meeting row; an audio hour it filled has its key shredded. Audited.
    /// Returns the meeting and what was deleted.
    pub fn dont_record(&self, actor: Option<TokenId>) -> Option<(MeetingId, MeetingForgotten)> {
        let now = self.clock.now_ms();
        let mut current = lock(&self.current);
        let meeting = current.meeting.filter(|_| !current.declined);
        let outcome = meeting.map(|meeting| {
            // Close first: what is heard from now on, and every chunk of
            // this meeting still on its way, is dropped by the gate.
            self.gate.set_policy(|policy| {
                policy.dont_record = true;
                policy.declined = Some(meeting);
                policy.meeting_notice = false;
                policy.noticed = policy.noticed.filter(|noticed| *noticed != meeting);
            });
            self.pipeline.cut();
            if self.config.mode == AudioMode::MeetingsOnly {
                self.capture.stop();
            }
            current.declined = true;
            bump(&self.stats.declined);
            let forgotten = self.store.forget_meeting(meeting, now).unwrap_or_else(|_| {
                bump(&self.stats.store_failed);
                MeetingForgotten::default()
            });
            self.pipeline.emit(AudioEvent::MeetingDeclined { meeting });
            (meeting, forgotten)
        });
        let action = "meeting.dont_record";
        self.audit(now, actor, action, outcome.map(|(meeting, _)| meeting));
        outcome
    }

    /// Mutes or unmutes audio recording (the ⌥⌘M shortcut). Muting closes
    /// the gate at once and ends the chunk in progress, so nothing heard
    /// from this call on is kept. Audited.
    pub fn set_muted(&self, muted: bool, actor: Option<TokenId>) {
        let now = self.clock.now_ms();
        self.gate.set_policy(|policy| policy.muted = muted);
        if muted {
            self.pipeline.cut();
        }
        self.pipeline.emit(AudioEvent::AudioMuted { muted });
        let action = if muted { "audio.mute" } else { "audio.unmute" };
        let meeting = lock(&self.current).meeting;
        self.audit(now, actor, action, meeting);
    }

    fn audit(
        &self,
        at: i64,
        actor: Option<TokenId>,
        action: &'static str,
        meeting: Option<MeetingId>,
    ) {
        let result = if meeting.is_some() { "ok" } else { "no_meeting" };
        if self.store.audit_meeting(at, actor, action, meeting, result).is_err() {
            bump(&self.stats.store_failed);
        }
    }

    fn consent(&self, kind: ConsentKind, version: u32, since: i64) -> Option<i64> {
        let read = self.store.meeting_consent(kind, &self.config.jurisdiction, version, since);
        read.unwrap_or_else(|_| {
            // Unreadable consent is no consent.
            bump(&self.stats.store_failed);
            None
        })
    }

    fn apply(&self, current: &mut Current, transitions: Vec<MeetingTransition>) {
        for transition in transitions {
            match transition {
                MeetingTransition::Started { started_at, context, manual } => {
                    self.start(current, started_at, &context, manual);
                }
                MeetingTransition::Paused { .. } => {
                    // Close first, then cut: the chunk in progress ends with
                    // what was heard before, stamped with the meeting.
                    self.gate.set_policy(|policy| policy.in_meeting = false);
                    self.pipeline.cut();
                    if let Some(meeting) = current.meeting {
                        self.pipeline.emit(AudioEvent::MeetingPaused { meeting });
                    }
                }
                MeetingTransition::Resumed { .. } => {
                    if let Some(meeting) = current.meeting {
                        self.gate.set_policy(|policy| policy.in_meeting = true);
                        self.pipeline.emit(AudioEvent::MeetingResumed { meeting });
                    }
                }
                MeetingTransition::Ended { ended_at, manual } => {
                    self.end(current, ended_at, manual);
                }
            }
        }
    }

    fn start(
        &self,
        current: &mut Current,
        started_at: i64,
        context: &MeetingContext,
        manual: bool,
    ) {
        // Consent first: it decides what the gate lets through. The banner
        // asks at every meeting; the reminder rests on the `audio_enable`
        // acknowledgement for this jurisdiction.
        let ack = match self.config.notice {
            MeetingNotice::Banner => None,
            MeetingNotice::Reminder => {
                self.consent(ConsentKind::AudioEnable, AUDIO_NOTICE_VERSION, 0)
            }
        };
        let start = MeetingStart {
            app_bundle_id: context.app.clone(),
            title: context.title.clone(),
            started_at,
            reason: context.reason,
            consent_ack_id: ack,
        };
        let Ok(meeting) = self.store.start_meeting(start) else {
            // No row, no recording: the gate stays closed for this meeting.
            bump(&self.stats.store_failed);
            return;
        };
        current.meeting = Some(meeting);
        current.started_at = started_at;
        current.declined = false;
        bump(&self.stats.started);
        if ack.is_none() {
            bump(&self.stats.notice_required);
        }
        // Stamp before opening, so every chunk kept carries the meeting.
        self.pipeline.set_meeting(Some(meeting));
        self.gate.set_policy(|policy| {
            policy.meeting_notice = ack.is_some();
            policy.noticed = ack.map(|_| meeting);
            policy.dont_record = false;
            policy.in_meeting = true;
        });
        if self.config.mode == AudioMode::MeetingsOnly {
            self.capture.start(context.app.as_deref());
        }
        self.pipeline.emit(AudioEvent::MeetingStarted {
            meeting,
            notice_required: ack.is_none(),
            manual,
        });
    }

    fn end(&self, current: &mut Current, ended_at: i64, manual: bool) {
        // Close, keep what was heard, then unstamp: nothing after the end
        // is kept, and the speech before it is.
        // `noticed` and `declined` stay: a chunk of this meeting still on
        // its way is judged by them.
        self.gate.set_policy(|policy| {
            policy.in_meeting = false;
            policy.meeting_notice = false;
        });
        self.pipeline.cut();
        self.pipeline.set_meeting(None);
        self.gate.set_policy(|policy| policy.dont_record = false);
        let declined = std::mem::take(&mut current.declined);
        if self.config.mode == AudioMode::MeetingsOnly && !declined {
            self.capture.stop();
        }
        let Some(meeting) = current.meeting.take() else {
            return;
        };
        // A declined meeting's row is already gone.
        if !declined && self.store.end_meeting(meeting, ended_at).is_err() {
            bump(&self.stats.store_failed);
        }
        bump(&self.stats.ended);
        // Its speaker scope ends once its chunks are transcribed (pipeline
        // idle tick), which deletes its voiceprints unless remembered.
        self.pipeline.emit(AudioEvent::MeetingEnded { meeting, manual });
    }
}

/// The `aftersight-meetings` thread: polls the signals every
/// [`MEETING_POLL`] and feeds the controller. Dropping it stops and joins
/// the thread.
pub struct MeetingPoller {
    stop: Arc<(Mutex<bool>, Condvar)>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MeetingPoller {
    /// Starts polling `source` into `controller` every `interval`.
    ///
    /// # Errors
    ///
    /// [`AudioError::Stopped`] when the thread cannot start.
    pub fn spawn(
        controller: Arc<MeetingController>,
        mut source: Box<dyn MeetingSignalSource>,
        interval: Duration,
    ) -> Result<Self, AudioError> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let running = Arc::new(AtomicBool::new(true));
        let (stop_rx, running_rx) = (Arc::clone(&stop), Arc::clone(&running));
        let thread = std::thread::Builder::new()
            .name("aftersight-meetings".to_owned())
            .spawn(move || {
                let (flag, wake) = &*stop_rx;
                loop {
                    let signals = source.poll();
                    controller.observe(&signals);
                    let stopped = lock(flag);
                    let (stopped, _) = wake
                        .wait_timeout_while(stopped, interval, |stopped| !*stopped)
                        .unwrap_or_else(PoisonError::into_inner);
                    if *stopped {
                        break;
                    }
                }
                running_rx.store(false, Ordering::SeqCst);
            })
            .map_err(|_| AudioError::Stopped)?;
        Ok(Self { stop, running, thread: Some(thread) })
    }

    /// The thread is still polling.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

impl Drop for MeetingPoller {
    fn drop(&mut self) {
        let (flag, wake) = &*self.stop;
        *lock(flag) = true;
        wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
