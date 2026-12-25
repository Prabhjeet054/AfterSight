//! `TriggerSource` from X11 `PropertyNotify` or AT-SPI focus events, and
//! the display server's idle counter. Never input devices (ADR 0012): no
//! `/dev/input`, no evdev or uinput, no XInput or `XRecord`.
//!
//! One thread waits on the event channel (at most [`POLL`] at a time),
//! feeds the shared `TriggerEngine` (app switches at once, focus and title
//! changes debounced 500 ms, idle while the user is active) and puts
//! captures on a bounded queue the pipeline drains. Lock, sleep and remote
//! session pauses come from `aftersight-platform`'s session and power
//! sources, not from here.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use aftersight_capture::engine::trigger::{
    queue_stream, Decision, Feed, TriggerEngine, TriggerQueue, TRIGGER_QUEUE_CAPACITY,
};
use aftersight_capture::{Trigger, TriggerKind, TriggerSource};
use aftersight_core::{Clock, SystemClock};
use futures_core::Stream;

use crate::model::TriggerOs;
use crate::text_logic::{Classifier, Kind};

/// Longest wait for an event before the idle and debounce clocks are
/// polled.
pub const POLL: Duration = Duration::from_millis(100);

/// `TriggerSource` for Linux.
pub struct LinuxTriggers {
    triggers: Arc<TriggerQueue<Trigger>>,
    stop: Arc<AtomicBool>,
    idle: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl LinuxTriggers {
    /// Starts the trigger thread. `idle_interval` is clamped to 5..=600 s,
    /// as on macOS.
    #[must_use]
    pub fn start<T: TriggerOs>(os: T, idle_interval: Duration) -> Self {
        Self::start_with(os, idle_interval, Arc::new(SystemClock))
    }

    /// [`start`](Self::start) with a clock (tests move a `TestClock`).
    #[must_use]
    pub fn start_with<T: TriggerOs>(os: T, idle_interval: Duration, clock: Arc<dyn Clock>) -> Self {
        let triggers = Arc::new(TriggerQueue::new(TRIGGER_QUEUE_CAPACITY));
        let stop = Arc::new(AtomicBool::new(false));
        let idle = Arc::new(AtomicBool::new(true));
        let interval = idle_interval.clamp(Duration::from_secs(5), Duration::from_secs(600));
        let (queue, stopping, idle_on) =
            (Arc::clone(&triggers), Arc::clone(&stop), Arc::clone(&idle));
        let thread = std::thread::Builder::new()
            .name("aftersight-triggers".to_owned())
            .spawn(move || run(&os, interval, clock.as_ref(), &queue, &stopping, &idle_on))
            .ok();
        Self { triggers, stop, idle, thread: Mutex::new(thread) }
    }

    /// Turns idle captures on or off (disk pressure turns them off).
    pub fn set_idle_captures(&self, enabled: bool) {
        self.idle.store(enabled, Ordering::Release);
    }

    /// Whether idle ticks become captures.
    #[must_use]
    pub fn idle_captures(&self) -> bool {
        self.idle.load(Ordering::Acquire)
    }

    /// Asks the thread to stop; [`Drop`] joins it.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// A trigger stream that does not borrow this source.
    pub fn trigger_stream(self: &Arc<Self>) -> impl Stream<Item = Trigger> + Send + use<> {
        queue_stream(&self.triggers)
    }
}

impl Drop for LinuxTriggers {
    fn drop(&mut self) {
        self.request_stop();
        let handle = self.thread.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        self.triggers.close();
    }
}

impl TriggerSource for LinuxTriggers {
    fn triggers(&self) -> impl Stream<Item = Trigger> + Send {
        queue_stream(&self.triggers)
    }
}

fn run<T: TriggerOs>(
    os: &T,
    interval: Duration,
    clock: &dyn Clock,
    queue: &TriggerQueue<Trigger>,
    stop: &AtomicBool,
    idle: &AtomicBool,
) {
    let mut engine = TriggerEngine::new(clock.now_ms(), interval, false, false);
    let mut classifier = Classifier::default();
    while !stop.load(Ordering::Acquire) {
        let mut decisions = Vec::new();
        if let Some(event) = os.next_event(POLL) {
            let feed = match classifier.classify(&event, clock.now_ms()) {
                Kind::AppSwitch => Some(Feed::AppActivated),
                Kind::FocusOrTitle => Some(Feed::FocusOrTitle),
                Kind::PartOfSwitch => None,
            };
            if let Some(feed) = feed {
                decisions.extend(engine.push(clock.now_ms(), feed));
            }
        }
        let now = clock.now_ms();
        decisions.extend(engine.poll(now, os.input_age_ms()));
        let idle_on = idle.load(Ordering::Acquire);
        for decision in decisions {
            if let Decision::Capture(kind) = decision {
                if kind != TriggerKind::Idle || idle_on {
                    queue.push(Trigger::all(kind, now));
                }
            }
        }
    }
}
