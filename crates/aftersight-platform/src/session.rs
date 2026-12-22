//! Lock, remote session and fast user switch: the `SessionState` trait.
//!
//! Each OS supplies a [`SessionProbe`] that reads the three flags. The event
//! stream is portable: [`PolledSession`] polls the probe and emits the
//! changes, so the conformance suite can drive the same event code with a
//! scripted probe.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use tokio::sync::mpsc;

/// A change of session state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEvent {
    /// The screen locked.
    Locked,
    /// The screen unlocked.
    Unlocked,
    /// The session is now shown remotely (RDP; macOS has no such state).
    RemoteConnected,
    /// The remote connection ended.
    RemoteDisconnected,
    /// Another user's session took the console (fast user switch).
    SwitchedAway,
    /// This session has the console again.
    SwitchedBack,
}

/// A stream of [`SessionEvent`]s. Ends when the source stops.
pub type SessionEvents = Pin<Box<dyn Stream<Item = SessionEvent> + Send>>;

/// Session state. Capture reads it before any pixels or audio are taken.
pub trait SessionState: Send + Sync {
    /// The session is locked. A failed read reports locked, so a broken probe
    /// never lets capture run.
    fn is_locked(&self) -> bool;

    /// The session is displayed remotely.
    fn is_remote_session(&self) -> bool;

    /// Another user's session has the console. A failed read reports true.
    fn is_fast_user_switched_away(&self) -> bool;

    /// Changes from now on. Each call starts an independent stream.
    fn events(&self) -> SessionEvents;
}

/// Reads the three flags once. The OS modules implement it; tests script it.
pub trait SessionProbe: Send + Sync + 'static {
    /// See [`SessionState::is_locked`].
    fn locked(&self) -> bool;
    /// See [`SessionState::is_remote_session`].
    fn remote(&self) -> bool;
    /// See [`SessionState::is_fast_user_switched_away`].
    fn switched_away(&self) -> bool;
}

/// A [`SessionState`] that polls a probe for its events.
pub struct PolledSession<P: SessionProbe> {
    probe: Arc<P>,
    interval: Duration,
}

/// How often the OS session probes are polled.
pub const SESSION_POLL_INTERVAL: Duration = Duration::from_secs(1);

impl<P: SessionProbe> PolledSession<P> {
    /// Polls `probe` every `interval` while an event stream is open.
    pub fn new(probe: P, interval: Duration) -> Self {
        Self { probe: Arc::new(probe), interval }
    }

    /// The probe, for tests that script it.
    pub fn probe(&self) -> &P {
        &self.probe
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Flags {
    locked: bool,
    remote: bool,
    away: bool,
}

impl Flags {
    fn read(probe: &impl SessionProbe) -> Self {
        Self { locked: probe.locked(), remote: probe.remote(), away: probe.switched_away() }
    }

    fn changes(self, now: Self) -> impl Iterator<Item = SessionEvent> {
        let pick = |before: bool, after: bool, on: SessionEvent, off: SessionEvent| {
            (before != after).then_some(if after { on } else { off })
        };
        [
            pick(self.locked, now.locked, SessionEvent::Locked, SessionEvent::Unlocked),
            pick(
                self.remote,
                now.remote,
                SessionEvent::RemoteConnected,
                SessionEvent::RemoteDisconnected,
            ),
            pick(self.away, now.away, SessionEvent::SwitchedAway, SessionEvent::SwitchedBack),
        ]
        .into_iter()
        .flatten()
    }
}

impl<P: SessionProbe> SessionState for PolledSession<P> {
    fn is_locked(&self) -> bool {
        self.probe.locked()
    }

    fn is_remote_session(&self) -> bool {
        self.probe.remote()
    }

    fn is_fast_user_switched_away(&self) -> bool {
        self.probe.switched_away()
    }

    fn events(&self) -> SessionEvents {
        let (tx, rx) = mpsc::unbounded_channel();
        let probe = Arc::clone(&self.probe);
        let interval = self.interval;
        // The first reading is taken here, so a change right after `events()`
        // returns is reported.
        let mut last = Flags::read(&*probe);
        let spawned =
            std::thread::Builder::new().name("aftersight-session".to_owned()).spawn(move || {
                while !tx.is_closed() {
                    std::thread::sleep(interval);
                    let now = Flags::read(&*probe);
                    for event in last.changes(now) {
                        if tx.send(event).is_err() {
                            return;
                        }
                    }
                    last = now;
                }
            });
        if spawned.is_err() {
            tracing::warn!("the session event thread could not be started");
        }
        stream_of(rx)
    }
}

/// Why capture must pause for this session right now, if it must.
///
/// - Locked, or switched away to another user: always (`pause_on_lock`
///   governs only the lock; a session switched away is never ours to see).
/// - A Remote Desktop session: when `pause_on_remote` (the default, setting
///   `platform.windows.pause_on_remote_session`).
#[must_use]
pub fn capture_pause_reason(
    session: &dyn SessionState,
    pause_on_lock: bool,
    pause_on_remote: bool,
) -> Option<&'static str> {
    if session.is_fast_user_switched_away() {
        Some("the session is switched away to another user")
    } else if pause_on_lock && session.is_locked() {
        Some("the screen is locked")
    } else if pause_on_remote && session.is_remote_session() {
        Some("this is a remote desktop session")
    } else {
        None
    }
}

/// A stream over `rx`'s events.
pub(crate) fn stream_of(rx: mpsc::UnboundedReceiver<SessionEvent>) -> SessionEvents {
    channel_stream(rx)
}

/// Any channel as a boxed stream. Ends when every sender is dropped.
pub(crate) fn channel_stream<T: Send + 'static>(
    rx: mpsc::UnboundedReceiver<T>,
) -> Pin<Box<dyn Stream<Item = T> + Send>> {
    Box::pin(Receiver(rx))
}

struct Receiver<T>(mpsc::UnboundedReceiver<T>);

impl<T> Stream for Receiver<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        self.0.poll_recv(cx)
    }
}
