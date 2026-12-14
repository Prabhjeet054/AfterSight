//! Applies meeting transitions: the meetings row, the gate, the pipeline's
//! meeting stamp, and (in `meetings_only` mode) opening and releasing the
//! devices. Also the poller thread that feeds it signals.
//!
//! On a start, consent is checked FIRST: without a `meeting_notice`
//! acknowledgement for the jurisdiction the gate keeps the meeting's system
//! audio closed and [`AudioEvent::MeetingStarted`] asks for the notice.
//!
//! Every call blocks on the store. They come from the `aftersight-meetings`
//! thread, or from the API on a blocking task; one lock orders them.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use aftersight_config::{AudioMode, MEETING_NOTICE_VERSION};
use aftersight_core::{Clock, MeetingId, TokenId};
use aftersight_db::MeetingStart;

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
}

struct Current {
    machine: MeetingStateMachine,
    meeting: Option<MeetingId>,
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
        });
        Self {
            current: Mutex::new(Current {
                machine: MeetingStateMachine::new(apps, config.timings),
                meeting: None,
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

    /// The meeting consent notice may have been acknowledged (Prompt 12):
    /// reads the store again, and opens the meeting's system audio if it
    /// was. The caller's word is not taken for it.
    pub fn consent_changed(&self) {
        let current = lock(&self.current);
        let Some(meeting) = current.meeting else {
            return;
        };
        if let Some(ack) = self.consent() {
            if self.store.set_meeting_consent(meeting, ack).is_err() {
                bump(&self.stats.store_failed);
            }
            self.gate.set_policy(|policy| policy.meeting_notice = true);
        }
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

    fn consent(&self) -> Option<i64> {
        let read = self.store.meeting_consent(&self.config.jurisdiction, MEETING_NOTICE_VERSION);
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
        // Consent first: it decides what the gate lets through.
        let ack = self.consent();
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
        bump(&self.stats.started);
        if ack.is_none() {
            bump(&self.stats.notice_required);
        }
        // Stamp before opening, so every chunk kept carries the meeting.
        self.pipeline.set_meeting(Some(meeting));
        self.gate.set_policy(|policy| {
            policy.meeting_notice = ack.is_some();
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
        self.gate.set_policy(|policy| {
            policy.in_meeting = false;
            policy.meeting_notice = false;
        });
        self.pipeline.cut();
        self.pipeline.set_meeting(None);
        if self.config.mode == AudioMode::MeetingsOnly {
            self.capture.stop();
        }
        let Some(meeting) = current.meeting.take() else {
            return;
        };
        if self.store.end_meeting(meeting, ended_at).is_err() {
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
