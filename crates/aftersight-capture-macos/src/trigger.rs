//! Capture triggers, with lock and sleep held out of the queue.
//!
//! The macOS observers turn workspace, focus, and idle ticks into [`Feed`]
//! values. [`TriggerEngine`] decides whether that becomes a capture, a pause,
//! or a resume. A full capture queue drops the oldest trigger. Pause and
//! resume are a separate queue, and the system flags are updated before either
//! queue is touched.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use aftersight_capture::{Trigger, TriggerKind};
use futures_core::Stream;

/// Quiet period after the last focused-window or title notification.
pub const FOCUS_DEBOUNCE: Duration = Duration::from_millis(500);

/// Idle captures stop once the last input is at least this old.
pub const AWAY_AFTER: Duration = Duration::from_secs(60);

/// Capture triggers kept for the tokio bridge. Matches the pipeline bound.
pub const TRIGGER_QUEUE_CAPACITY: usize = 64;

/// Pause and resume signals kept for the supervisor.
pub(crate) const SESSION_QUEUE_CAPACITY: usize = 16;

/// What an observer saw. The engine does not read window titles or keystrokes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Feed {
    /// `NSWorkspaceDidActivateApplicationNotification`.
    AppActivated,
    /// `NSWorkspaceActiveSpaceDidChangeNotification`.
    SpaceChanged,
    /// Focused-window or title notification. Debounced together.
    FocusOrTitle,
    /// `NSWorkspaceWillSleepNotification`.
    WillSleep,
    /// `NSWorkspaceDidWakeNotification`.
    DidWake,
    /// `NSWorkspaceScreensDidSleepNotification`.
    ScreensSleep,
    /// `NSWorkspaceScreensDidWakeNotification`.
    ScreensWake,
    /// `com.apple.screenIsLocked`.
    Locked,
    /// `com.apple.screenIsUnlocked`.
    Unlocked,
}

/// A capture request, or a session hold changing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    /// One capture trigger. The caller supplies the timestamp.
    Capture(TriggerKind),
    /// The first lock, machine-sleep, or display-sleep hold engaged.
    Pause,
    /// The last of those holds released.
    Resume,
}

/// Pause or resume for the capture state machine.
///
/// These are holds owned by the trigger source. A supervisor applies
/// [`SessionSignal::Resume`] only for a pause that this source emitted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionSignal {
    /// Stop capture.
    Pause,
    /// The lock, machine-sleep, and display-sleep holds are all clear.
    Resume,
}

/// Debounce, idle, and the lock / sleep holds.
///
/// Time is a Unix millisecond count so tests move a [`aftersight_core::TestClock`]
/// instead of sleeping. Starting already locked or with the displays asleep
/// does not emit [`Decision::Pause`]; the flags are already set.
#[derive(Debug)]
pub struct TriggerEngine {
    idle_ms: i64,
    locked: bool,
    machine_asleep: bool,
    displays_asleep: bool,
    focus_due_ms: Option<i64>,
    next_idle_ms: i64,
}

impl TriggerEngine {
    /// `idle_interval` is the gap between idle captures while the user is active.
    ///
    /// A zero interval is raised to 1 ms so a poll cannot spin.
    #[must_use]
    pub fn new(now_ms: i64, idle_interval: Duration, locked: bool, displays_asleep: bool) -> Self {
        let idle_ms = duration_ms(idle_interval).max(1);
        Self {
            idle_ms,
            locked,
            machine_asleep: false,
            displays_asleep,
            focus_due_ms: None,
            next_idle_ms: now_ms.saturating_add(idle_ms),
        }
    }

    /// The screen lock hold.
    #[must_use]
    pub const fn is_locked(&self) -> bool {
        self.locked
    }

    /// Machine sleep (`willSleep` / `didWake`), not display sleep.
    #[must_use]
    pub const fn is_machine_asleep(&self) -> bool {
        self.machine_asleep
    }

    /// The displays-asleep hold.
    #[must_use]
    pub const fn is_displays_asleep(&self) -> bool {
        self.displays_asleep
    }

    /// Any hold is set. Capture triggers are suppressed.
    #[must_use]
    pub const fn is_holding(&self) -> bool {
        self.locked || self.machine_asleep || self.displays_asleep
    }

    /// Apply one observer event.
    ///
    /// App and space changes emit [`TriggerKind::AppSwitch`] immediately.
    /// Focus and title notifications only arm the [`FOCUS_DEBOUNCE`] deadline.
    /// Entering the first hold emits [`Decision::Pause`] and drops a pending
    /// focus. Leaving the last hold emits [`Decision::Resume`] and schedules
    /// the next idle a full interval later.
    #[must_use]
    pub fn push(&mut self, now_ms: i64, event: Feed) -> Vec<Decision> {
        match event {
            Feed::AppActivated | Feed::SpaceChanged => {
                if self.is_holding() {
                    Vec::new()
                } else {
                    vec![Decision::Capture(TriggerKind::AppSwitch)]
                }
            }
            Feed::FocusOrTitle => {
                if !self.is_holding() {
                    self.focus_due_ms = Some(now_ms.saturating_add(duration_ms(FOCUS_DEBOUNCE)));
                }
                Vec::new()
            }
            Feed::WillSleep => self.raise(true, false, false),
            Feed::DidWake => self.lower(now_ms, true, false, false),
            Feed::ScreensSleep => self.raise(false, false, true),
            Feed::ScreensWake => self.lower(now_ms, false, false, true),
            Feed::Locked => self.raise(false, true, false),
            Feed::Unlocked => self.lower(now_ms, false, true, false),
        }
    }

    /// Emit a debounced focus, and an idle capture when the user is active.
    ///
    /// `input_age_ms` is the age of the last input. An age of [`AWAY_AFTER`] or
    /// more skips the idle capture and does not leave a backlog. A negative
    /// age is treated as away.
    #[must_use]
    pub fn poll(&mut self, now_ms: i64, input_age_ms: i64) -> Vec<Decision> {
        if self.is_holding() {
            self.focus_due_ms = None;
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.focus_due_ms.is_some_and(|due| now_ms >= due) {
            self.focus_due_ms = None;
            out.push(Decision::Capture(TriggerKind::WindowFocus));
        }
        let away = input_age_ms < 0 || input_age_ms >= duration_ms(AWAY_AFTER);
        if away {
            if now_ms >= self.next_idle_ms {
                self.next_idle_ms = now_ms.saturating_add(self.idle_ms);
            }
        } else if now_ms >= self.next_idle_ms {
            self.next_idle_ms = now_ms.saturating_add(self.idle_ms);
            out.push(Decision::Capture(TriggerKind::Idle));
        }
        out
    }

    fn raise(&mut self, machine: bool, lock: bool, displays: bool) -> Vec<Decision> {
        let was = self.is_holding();
        if machine {
            self.machine_asleep = true;
        }
        if lock {
            self.locked = true;
        }
        if displays {
            self.displays_asleep = true;
        }
        if was {
            Vec::new()
        } else {
            self.focus_due_ms = None;
            vec![Decision::Pause]
        }
    }

    fn lower(&mut self, now_ms: i64, machine: bool, lock: bool, displays: bool) -> Vec<Decision> {
        let was = self.is_holding();
        let changed = (machine && self.machine_asleep)
            || (lock && self.locked)
            || (displays && self.displays_asleep);
        if machine {
            self.machine_asleep = false;
        }
        if lock {
            self.locked = false;
        }
        if displays {
            self.displays_asleep = false;
        }
        if changed && was && !self.is_holding() {
            self.focus_due_ms = None;
            self.next_idle_ms = now_ms.saturating_add(self.idle_ms);
            vec![Decision::Resume]
        } else {
            Vec::new()
        }
    }
}

/// Map `CGEventSourceSecondsSinceLastEventType` to an age in milliseconds.
///
/// A negative, non-finite, or overflowing reading is [`i64::MAX`] so the idle
/// tick stays quiet.
#[must_use]
pub(crate) fn age_from_seconds(seconds: f64) -> i64 {
    if !seconds.is_finite() || seconds < 0.0 {
        return i64::MAX;
    }
    let millis = (seconds * 1000.0).round();
    // 1e15 fits in `i64` and is exactly representable, so the cast below does
    // not lose the age of any real input.
    if millis >= 1.0e15 {
        i64::MAX
    } else {
        #[allow(clippy::cast_possible_truncation)]
        {
            millis as i64
        }
    }
}

/// Put decisions on the capture and session queues.
///
/// Capture decisions are dropped while `suppressed` is set. Pause and resume
/// are still queued. Capture triggers name no monitor; idle means every
/// display, and the supervisor resolves a focused display for the other kinds
/// before they enter the pipeline.
pub(crate) fn deliver(
    decisions: &[Decision],
    suppressed: bool,
    now_ms: i64,
    triggers: &TriggerQueue<Trigger>,
    sessions: &TriggerQueue<SessionSignal>,
) {
    for decision in decisions {
        match decision {
            Decision::Pause => sessions.push(SessionSignal::Pause),
            Decision::Resume => sessions.push(SessionSignal::Resume),
            Decision::Capture(kind) => {
                if !suppressed {
                    triggers.push(Trigger::all(*kind, now_ms));
                }
            }
        }
    }
}

/// A bounded queue that drops the oldest item when it is full.
pub(crate) struct TriggerQueue<T> {
    inner: Mutex<QueueState<T>>,
}

struct QueueState<T> {
    items: VecDeque<T>,
    waker: Option<Waker>,
    closed: bool,
    capacity: usize,
}

impl<T> TriggerQueue<T> {
    /// `capacity` of zero is raised to one.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(QueueState {
                items: VecDeque::new(),
                waker: None,
                closed: false,
                capacity: capacity.max(1),
            }),
        }
    }

    /// Push `item`, dropping the oldest item first when the queue is full.
    ///
    /// A closed queue discards `item`.
    pub(crate) fn push(&self, item: T) {
        let mut guard = lock(&self.inner);
        if guard.closed {
            return;
        }
        if guard.items.len() >= guard.capacity {
            guard.items.pop_front();
        }
        guard.items.push_back(item);
        if let Some(waker) = guard.waker.take() {
            drop(guard);
            waker.wake();
        }
    }

    /// Wake waiters and make the stream end after the items already queued.
    pub(crate) fn close(&self) {
        let mut guard = lock(&self.inner);
        guard.closed = true;
        if let Some(waker) = guard.waker.take() {
            drop(guard);
            waker.wake();
        }
    }

    fn stream(self: &Arc<Self>) -> QueueStream<T> {
        QueueStream { queue: Arc::clone(self) }
    }
}

/// One consumer of a [`TriggerQueue`].
struct QueueStream<T> {
    queue: Arc<TriggerQueue<T>>,
}

impl<T> Stream for QueueStream<T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<T>> {
        let mut guard = lock(&self.queue.inner);
        if let Some(item) = guard.items.pop_front() {
            return Poll::Ready(Some(item));
        }
        if guard.closed {
            return Poll::Ready(None);
        }
        guard.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

/// The stream a [`TriggerQueue`] produces.
pub(crate) fn queue_stream<T>(queue: &Arc<TriggerQueue<T>>) -> impl Stream<Item = T> + Send
where
    T: Send,
{
    queue.stream()
}

fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use aftersight_capture::{TriggerKind, COALESCE_WINDOW};
    use aftersight_core::{Clock, TestClock};
    use futures_core::Stream;

    use super::{
        age_from_seconds, deliver, Decision, Feed, SessionSignal, TriggerEngine, TriggerQueue,
        AWAY_AFTER, FOCUS_DEBOUNCE,
    };

    fn engine(now_ms: i64) -> TriggerEngine {
        TriggerEngine::new(now_ms, Duration::from_secs(10), false, false)
    }

    #[allow(clippy::needless_pass_by_value)]
    fn none(decisions: Vec<Decision>) {
        assert_eq!(decisions, Vec::new());
    }

    #[test]
    fn focus_debounce_resets_until_quiet() {
        let clock = TestClock::new(1_000);
        let mut engine = engine(clock.now_ms());
        none(engine.push(clock.now_ms(), Feed::FocusOrTitle));
        clock.advance(400);
        none(engine.push(clock.now_ms(), Feed::FocusOrTitle));
        clock.advance(i64::try_from(FOCUS_DEBOUNCE.as_millis()).expect("debounce") - 1);
        none(engine.poll(clock.now_ms(), 0));
        clock.advance(1);
        assert_eq!(
            engine.poll(clock.now_ms(), 0),
            vec![Decision::Capture(TriggerKind::WindowFocus)]
        );
        none(engine.poll(clock.now_ms(), 0));
    }

    #[test]
    fn app_and_space_changes_are_immediate() {
        let mut engine = engine(0);
        assert_eq!(
            engine.push(0, Feed::AppActivated),
            vec![Decision::Capture(TriggerKind::AppSwitch)]
        );
        assert_eq!(
            engine.push(1, Feed::SpaceChanged),
            vec![Decision::Capture(TriggerKind::AppSwitch)]
        );
    }

    #[test]
    fn idle_runs_only_while_active_and_does_not_catch_up() {
        let clock = TestClock::new(0);
        let mut engine = engine(0);
        clock.advance(9_999);
        none(engine.poll(clock.now_ms(), 0));
        clock.advance(1);
        assert_eq!(engine.poll(clock.now_ms(), 0), vec![Decision::Capture(TriggerKind::Idle)]);
        let away = i64::try_from(AWAY_AFTER.as_millis()).expect("away");
        clock.advance(10_000);
        none(engine.poll(clock.now_ms(), away));
        clock.advance(60_000);
        none(engine.poll(clock.now_ms(), away));
        none(engine.poll(clock.now_ms(), away - 1));
        clock.advance(10_000);
        assert_eq!(engine.poll(clock.now_ms(), 0), vec![Decision::Capture(TriggerKind::Idle)]);
    }

    #[test]
    fn lock_drops_pending_focus_and_resume_waits_a_full_interval() {
        let clock = TestClock::new(0);
        let mut engine = engine(0);
        none(engine.push(0, Feed::FocusOrTitle));
        assert_eq!(engine.push(100, Feed::Locked), vec![Decision::Pause]);
        assert!(engine.is_locked());
        assert!(engine.is_holding());
        clock.advance(1_000);
        none(engine.poll(clock.now_ms(), 0));
        none(engine.push(clock.now_ms(), Feed::AppActivated));
        assert_eq!(engine.push(clock.now_ms(), Feed::Unlocked), vec![Decision::Resume]);
        assert!(!engine.is_holding());
        none(engine.poll(clock.now_ms(), 0));
        clock.advance(10_000);
        assert_eq!(engine.poll(clock.now_ms(), 0), vec![Decision::Capture(TriggerKind::Idle)]);
    }

    #[test]
    fn wake_while_locked_stays_paused() {
        let mut engine = engine(0);
        assert_eq!(engine.push(0, Feed::WillSleep), vec![Decision::Pause]);
        none(engine.push(1, Feed::Locked));
        assert!(engine.is_machine_asleep());
        assert!(engine.is_locked());
        none(engine.push(2, Feed::DidWake));
        assert!(!engine.is_machine_asleep());
        assert!(engine.is_holding());
        assert_eq!(engine.push(3, Feed::Unlocked), vec![Decision::Resume]);
        none(engine.push(4, Feed::Unlocked));
    }

    #[test]
    fn display_sleep_pauses_until_the_screens_wake() {
        let mut engine = engine(0);
        assert_eq!(engine.push(0, Feed::ScreensSleep), vec![Decision::Pause]);
        assert!(engine.is_displays_asleep());
        assert!(!engine.is_machine_asleep());
        none(engine.push(1, Feed::AppActivated));
        none(engine.push(2, Feed::ScreensSleep));
        assert_eq!(engine.push(3, Feed::ScreensWake), vec![Decision::Resume]);
        assert_eq!(
            engine.push(4, Feed::AppActivated),
            vec![Decision::Capture(TriggerKind::AppSwitch)]
        );
    }

    #[test]
    fn starting_locked_does_not_emit_pause() {
        let engine = TriggerEngine::new(0, Duration::from_secs(10), true, false);
        assert!(engine.is_locked());
        assert!(engine.is_holding());
    }

    #[test]
    fn non_finite_input_age_is_away() {
        assert_eq!(age_from_seconds(f64::NAN), i64::MAX);
        assert_eq!(age_from_seconds(f64::INFINITY), i64::MAX);
        assert_eq!(age_from_seconds(-1.0), i64::MAX);
        assert_eq!(age_from_seconds(0.0), 0);
        assert_eq!(age_from_seconds(59.5), 59_500);
    }

    #[test]
    fn full_queue_drops_the_oldest_trigger() {
        let queue = TriggerQueue::new(2);
        queue.push(1);
        queue.push(2);
        queue.push(3);
        let mut stream = super::queue_stream(&std::sync::Arc::new(queue));
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        assert_eq!(Pin::new(&mut stream).poll_next(&mut context), Poll::Ready(Some(2)));
        assert_eq!(Pin::new(&mut stream).poll_next(&mut context), Poll::Ready(Some(3)));
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
    }

    #[test]
    fn close_ends_the_stream_after_the_queued_items() {
        let queue = std::sync::Arc::new(TriggerQueue::new(4));
        queue.push(7);
        queue.close();
        queue.push(8);
        let mut stream = super::queue_stream(&queue);
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        assert_eq!(Pin::new(&mut stream).poll_next(&mut context), Poll::Ready(Some(7)));
        assert_eq!(Pin::new(&mut stream).poll_next(&mut context), Poll::Ready(None));
    }

    #[test]
    fn deliver_keeps_pause_and_drops_captures_while_held() {
        let triggers = std::sync::Arc::new(TriggerQueue::new(4));
        let sessions = std::sync::Arc::new(TriggerQueue::new(4));
        deliver(
            &[Decision::Pause, Decision::Capture(TriggerKind::Idle)],
            true,
            5,
            &triggers,
            &sessions,
        );
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut trigger_stream = super::queue_stream(&triggers);
        let mut session_stream = super::queue_stream(&sessions);
        assert!(Pin::new(&mut trigger_stream).poll_next(&mut context).is_pending());
        assert_eq!(
            Pin::new(&mut session_stream).poll_next(&mut context),
            Poll::Ready(Some(SessionSignal::Pause))
        );
    }

    /// One scripted feed: focus notifications collapse to one window trigger,
    /// app switches inside the pipeline window collapse to one burst, idle
    /// stays quiet for two minutes away, and wake does not dump a backlog.
    #[test]
    fn fake_feed_debounces_coalesces_and_stays_quiet_while_away() {
        let mut script = Script::new();
        script.push(Feed::AppActivated);
        script.advance(100);
        script.push(Feed::AppActivated);
        script.advance(100);
        script.push(Feed::AppActivated);
        for _ in 0..5 {
            script.advance(100);
            script.push(Feed::FocusOrTitle);
        }
        script.advance(i64::try_from(FOCUS_DEBOUNCE.as_millis()).expect("debounce") - 1);
        script.poll(0);
        script.advance(1);
        script.poll(0);
        script.advance(10_000 - script.now());
        script.poll(0);
        script.advance(10_000);
        script.poll(0);
        let away = i64::try_from(AWAY_AFTER.as_millis()).expect("away");
        script.advance(10_000);
        script.poll(away);
        script.advance(90_000);
        script.poll(away);

        let before_hold = script.captures.len();
        script.push(Feed::Locked);
        for _ in 0..30 {
            script.advance(1_000);
            script.push(Feed::AppActivated);
            script.push(Feed::FocusOrTitle);
            script.poll(0);
        }
        script.push(Feed::Unlocked);
        script.poll(0);
        assert_eq!(script.captures.len(), before_hold);

        let wake_at = script.now();
        script.push(Feed::WillSleep);
        for _ in 0..20 {
            script.push(Feed::AppActivated);
            script.push(Feed::FocusOrTitle);
        }
        script.push(Feed::DidWake);
        for _ in 0..10 {
            script.advance(100);
            script.poll(0);
        }
        let after_wake = script.captures.iter().filter(|(ts, _)| *ts >= wake_at).count();
        assert!(after_wake <= 3, "wake emitted {after_wake} captures");
        assert_eq!(after_wake, 0);

        assert_eq!(
            script.captures.iter().map(|(_, kind)| *kind).collect::<Vec<_>>(),
            vec![
                TriggerKind::AppSwitch,
                TriggerKind::AppSwitch,
                TriggerKind::AppSwitch,
                TriggerKind::WindowFocus,
                TriggerKind::Idle,
                TriggerKind::Idle,
            ]
        );
        let bursts = coalesce_bursts(&script.captures);
        assert_eq!(bursts.iter().map(Vec::len).collect::<Vec<_>>(), vec![3, 1, 1, 1]);
        assert_eq!(bursts.iter().map(|burst| burst.len().saturating_sub(1)).sum::<usize>(), 2);
        assert_eq!(
            script.sessions,
            vec![
                SessionSignal::Pause,
                SessionSignal::Resume,
                SessionSignal::Pause,
                SessionSignal::Resume,
            ]
        );
    }

    struct Script {
        clock: TestClock,
        engine: TriggerEngine,
        captures: Vec<(i64, TriggerKind)>,
        sessions: Vec<SessionSignal>,
    }

    impl Script {
        fn new() -> Self {
            Self {
                clock: TestClock::new(0),
                engine: engine(0),
                captures: Vec::new(),
                sessions: Vec::new(),
            }
        }

        fn now(&self) -> i64 {
            self.clock.now_ms()
        }

        fn advance(&self, delta_ms: i64) {
            self.clock.advance(delta_ms);
        }

        fn push(&mut self, feed: Feed) {
            let now = self.now();
            take(now, self.engine.push(now, feed), &mut self.captures, &mut self.sessions);
        }

        fn poll(&mut self, age_ms: i64) {
            let now = self.now();
            take(now, self.engine.poll(now, age_ms), &mut self.captures, &mut self.sessions);
        }
    }

    fn take(
        now_ms: i64,
        decisions: Vec<Decision>,
        captures: &mut Vec<(i64, TriggerKind)>,
        sessions: &mut Vec<SessionSignal>,
    ) {
        for decision in decisions {
            match decision {
                Decision::Capture(kind) => captures.push((now_ms, kind)),
                Decision::Pause => sessions.push(SessionSignal::Pause),
                Decision::Resume => sessions.push(SessionSignal::Resume),
            }
        }
    }

    fn coalesce_bursts(captures: &[(i64, TriggerKind)]) -> Vec<Vec<TriggerKind>> {
        let window = i64::try_from(COALESCE_WINDOW.as_millis()).expect("window");
        let mut bursts: Vec<(i64, Vec<TriggerKind>)> = Vec::new();
        for &(ts, kind) in captures {
            let join = bursts.last().is_some_and(|(start, _)| ts.saturating_sub(*start) < window);
            if join {
                bursts.last_mut().expect("burst").1.push(kind);
            } else {
                bursts.push((ts, vec![kind]));
            }
        }
        bursts.into_iter().map(|(_, kinds)| kinds).collect()
    }
}
