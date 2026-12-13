//! The audio control thread. Every stream open, close, and device query runs
//! on one dedicated thread (`aftersight-audio-ctl`); callers wait at most
//! until their deadline, so a wedged Core Audio call cannot hang the daemon.
//!
//! Portable: the platform part is a [`StreamBackend`]. The tests use a fake
//! one that can wedge.
//!
//! Rules that keep a timed-out call from capturing later:
//! - A start that reaches the thread after its deadline is never opened.
//! - A start that finishes after its caller gave up is closed at once. The
//!   caller and the thread settle that race with one compare-and-swap.
//! - A stop always runs, however late: releasing the microphone is always right.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::Arc;
use std::time::Instant;

use aftersight_audio::{AudioDeviceId, AudioError, RingProducer};

/// Opens and closes streams. Lives on the control thread only, so neither it
/// nor its streams need to be `Send`.
pub trait StreamBackend: 'static {
    /// An open stream. Dropping it must not be the way to close it.
    type Stream;
    /// What [`StreamBackend::query`] reports.
    type Snapshot: Send + 'static;

    /// Opens `device` and starts delivering into `sink`.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] or [`AudioError::Format`].
    fn open(
        &mut self,
        device: &AudioDeviceId,
        sink: RingProducer,
    ) -> Result<Self::Stream, AudioError>;

    /// Stops and releases a stream.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`]. The stream is gone either way.
    fn close(&mut self, stream: Self::Stream) -> Result<(), AudioError>;

    /// Devices, default input, and permission, read on the control thread.
    fn query(&mut self) -> Self::Snapshot;
}

/// Ticket states: the caller and the thread race to move it off `WAITING`.
const WAITING: u8 = 0;
const DONE: u8 = 1;
const ABANDONED: u8 = 2;

enum Command<S> {
    Start {
        device: AudioDeviceId,
        sink: RingProducer,
        deadline: Instant,
        ticket: Arc<AtomicU8>,
        reply: SyncSender<Result<(), AudioError>>,
    },
    Stop {
        device: AudioDeviceId,
        reply: SyncSender<Result<(), AudioError>>,
    },
    Query {
        deadline: Instant,
        reply: SyncSender<S>,
    },
}

/// Counters callers can read.
#[derive(Debug, Default)]
pub struct ControlStats {
    /// Calls whose caller gave up before the thread answered.
    pub abandoned: AtomicU64,
    /// Starts never opened because they arrived past their deadline.
    pub expired_starts: AtomicU64,
    /// Streams opened after their caller gave up, closed at once.
    pub late_opens_closed: AtomicU64,
}

/// A handle to the control thread. Cloning shares the thread; it exits when
/// the last handle is dropped, closing every stream still open.
pub struct ControlHandle<S> {
    commands: Sender<Command<S>>,
    stats: Arc<ControlStats>,
}

impl<S> Clone for ControlHandle<S> {
    fn clone(&self) -> Self {
        Self { commands: self.commands.clone(), stats: Arc::clone(&self.stats) }
    }
}

impl<S: Send + 'static> ControlHandle<S> {
    /// Starts a control thread named `name`. `make` builds the backend on it.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the thread cannot be spawned.
    pub fn spawn<B, F>(name: &str, make: F) -> Result<Self, AudioError>
    where
        B: StreamBackend<Snapshot = S>,
        F: FnOnce() -> B + Send + 'static,
    {
        let (commands, receiver) = mpsc::channel();
        let stats = Arc::new(ControlStats::default());
        let thread_stats = Arc::clone(&stats);
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || run(make(), &receiver, &thread_stats))
            .map_err(|_| AudioError::Device("could not start the audio control thread"))?;
        Ok(Self { commands, stats })
    }

    /// Counters.
    #[must_use]
    pub fn stats(&self) -> &ControlStats {
        &self.stats
    }

    /// Opens `device` into `sink`, waiting until `deadline` at most.
    ///
    /// # Errors
    ///
    /// [`AudioError::Timeout`] past the deadline (the stream will not be left
    /// open), the backend's error, or [`AudioError::Stopped`] when the thread is gone.
    pub fn start(
        &self,
        device: &AudioDeviceId,
        sink: RingProducer,
        deadline: Instant,
    ) -> Result<(), AudioError> {
        let ticket = Arc::new(AtomicU8::new(WAITING));
        let (reply, answer) = mpsc::sync_channel(1);
        self.commands
            .send(Command::Start {
                device: *device,
                sink,
                deadline,
                ticket: Arc::clone(&ticket),
                reply,
            })
            .map_err(|_| AudioError::Stopped)?;
        match answer.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(_) => {
                // Settle the race: either the thread already finished (take its
                // answer) or it will see ABANDONED and close what it opened.
                if ticket
                    .compare_exchange(WAITING, ABANDONED, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    self.stats.abandoned.fetch_add(1, Ordering::Relaxed);
                    Err(AudioError::Timeout)
                } else {
                    answer.recv().unwrap_or(Err(AudioError::Stopped))
                }
            }
        }
    }

    /// Closes `device`'s stream, waiting until `deadline` at most. The close
    /// still happens if the caller gives up.
    ///
    /// # Errors
    ///
    /// [`AudioError::Timeout`], the backend's error, or [`AudioError::Stopped`].
    pub fn stop(&self, device: &AudioDeviceId, deadline: Instant) -> Result<(), AudioError> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.commands
            .send(Command::Stop { device: *device, reply })
            .map_err(|_| AudioError::Stopped)?;
        answer.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap_or_else(
            |_| {
                self.stats.abandoned.fetch_add(1, Ordering::Relaxed);
                Err(AudioError::Timeout)
            },
        )
    }

    /// Reads the backend's snapshot, or `None` past `deadline`.
    #[must_use]
    pub fn query(&self, deadline: Instant) -> Option<S> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.commands.send(Command::Query { deadline, reply }).ok()?;
        let result = answer.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok();
        if result.is_none() {
            self.stats.abandoned.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
}

fn run<B: StreamBackend>(
    mut backend: B,
    commands: &Receiver<Command<B::Snapshot>>,
    stats: &ControlStats,
) {
    let mut streams: HashMap<AudioDeviceId, B::Stream> = HashMap::new();
    while let Ok(command) = commands.recv() {
        match command {
            Command::Start { device, sink, deadline, ticket, reply } => {
                if Instant::now() >= deadline {
                    // The caller has given up or is about to: never open late.
                    stats.expired_starts.fetch_add(1, Ordering::Relaxed);
                    let _ = reply.send(Err(AudioError::Timeout));
                    continue;
                }
                if let Some(old) = streams.remove(&device) {
                    let _ = backend.close(old);
                }
                let result = backend.open(&device, sink);
                let claimed = ticket
                    .compare_exchange(WAITING, DONE, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok();
                match result {
                    Ok(stream) if claimed => {
                        streams.insert(device, stream);
                        let _ = reply.send(Ok(()));
                    }
                    Ok(stream) => {
                        // The caller timed out while this opened: release it now.
                        stats.late_opens_closed.fetch_add(1, Ordering::Relaxed);
                        let _ = backend.close(stream);
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Command::Stop { device, reply } => {
                let result = streams.remove(&device).map_or(Ok(()), |stream| backend.close(stream));
                let _ = reply.send(result);
            }
            Command::Query { deadline, reply } => {
                if Instant::now() < deadline {
                    let _ = reply.send(backend.query());
                }
            }
        }
    }
    // Every handle is gone: release every device.
    for (_, stream) in streams.drain() {
        let _ = backend.close(stream);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::time::Duration;

    use aftersight_audio::ring_for;

    use super::*;

    /// Shared view of the fake backend.
    #[derive(Default)]
    struct Probe {
        open_now: AtomicUsize,
        entered: AtomicUsize,
        opens: AtomicUsize,
        closes: AtomicUsize,
        wedge_open: Mutex<Option<Duration>>,
        wedge_close: Mutex<Option<Duration>>,
        queried: AtomicBool,
    }

    use std::sync::Mutex;

    struct Fake(Arc<Probe>);

    impl StreamBackend for Fake {
        type Stream = RingProducer;
        type Snapshot = u32;

        fn open(
            &mut self,
            _: &AudioDeviceId,
            sink: RingProducer,
        ) -> Result<RingProducer, AudioError> {
            self.0.entered.fetch_add(1, Ordering::SeqCst);
            let wedge = *self.0.wedge_open.lock().unwrap();
            if let Some(delay) = wedge {
                std::thread::sleep(delay);
            }
            self.0.opens.fetch_add(1, Ordering::SeqCst);
            self.0.open_now.fetch_add(1, Ordering::SeqCst);
            Ok(sink)
        }

        fn close(&mut self, _: RingProducer) -> Result<(), AudioError> {
            let wedge = *self.0.wedge_close.lock().unwrap();
            if let Some(delay) = wedge {
                std::thread::sleep(delay);
            }
            self.0.closes.fetch_add(1, Ordering::SeqCst);
            self.0.open_now.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }

        fn query(&mut self) -> u32 {
            self.0.queried.store(true, Ordering::SeqCst);
            7
        }
    }

    fn handle() -> (ControlHandle<u32>, Arc<Probe>) {
        let probe = Arc::new(Probe::default());
        let backend_probe = Arc::clone(&probe);
        (ControlHandle::spawn("test-ctl", move || Fake(backend_probe)).unwrap(), probe)
    }

    fn soon(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    fn device(n: u8) -> AudioDeviceId {
        AudioDeviceId::from_uid(&format!("device-{n}"))
    }

    fn wait_until(what: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !what() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(what());
    }

    #[test]
    fn start_stop_and_query_run_on_the_control_thread() {
        let (control, probe) = handle();
        let (producer, _consumer) = ring_for(48_000, 1);
        control.start(&device(1), producer, soon(2_000)).unwrap();
        assert_eq!(probe.open_now.load(Ordering::SeqCst), 1);
        assert_eq!(control.query(soon(2_000)), Some(7));
        control.stop(&device(1), soon(2_000)).unwrap();
        assert_eq!(probe.open_now.load(Ordering::SeqCst), 0);
        // Stopping a device that is not open is fine.
        control.stop(&device(2), soon(2_000)).unwrap();
    }

    #[test]
    fn a_wedged_open_times_out_and_the_late_stream_is_closed() {
        let (control, probe) = handle();
        *probe.wedge_open.lock().unwrap() = Some(Duration::from_millis(400));
        let (producer, _consumer) = ring_for(48_000, 1);
        let started = Instant::now();
        assert_eq!(control.start(&device(1), producer, soon(100)), Err(AudioError::Timeout));
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "the caller waited {:?}",
            started.elapsed()
        );
        // The open finishes later and is closed at once: nothing stays open.
        wait_until(|| probe.closes.load(Ordering::SeqCst) == 1);
        assert_eq!(probe.opens.load(Ordering::SeqCst), 1);
        assert_eq!(probe.open_now.load(Ordering::SeqCst), 0);
        assert_eq!(control.stats().late_opens_closed.load(Ordering::SeqCst), 1);
        assert_eq!(control.stats().abandoned.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_start_queued_behind_a_wedge_is_never_opened() {
        let (control, probe) = handle();
        *probe.wedge_open.lock().unwrap() = Some(Duration::from_millis(400));
        let (first, _c1) = ring_for(48_000, 1);
        let (second, _c2) = ring_for(48_000, 1);
        assert_eq!(control.start(&device(1), first, soon(50)), Err(AudioError::Timeout));
        wait_until(|| probe.entered.load(Ordering::SeqCst) == 1);
        *probe.wedge_open.lock().unwrap() = None;
        // Queued behind the wedge; its deadline passes before the thread is free.
        assert_eq!(control.start(&device(2), second, soon(50)), Err(AudioError::Timeout));
        wait_until(|| control.stats().expired_starts.load(Ordering::SeqCst) == 1);
        assert_eq!(probe.opens.load(Ordering::SeqCst), 1, "the second start was never opened");
        wait_until(|| probe.open_now.load(Ordering::SeqCst) == 0);
    }

    #[test]
    fn a_stop_runs_even_after_its_caller_gave_up() {
        let (control, probe) = handle();
        let (producer, _consumer) = ring_for(48_000, 1);
        control.start(&device(1), producer, soon(2_000)).unwrap();
        *probe.wedge_close.lock().unwrap() = Some(Duration::from_millis(300));
        assert_eq!(control.stop(&device(1), soon(50)), Err(AudioError::Timeout));
        wait_until(|| probe.open_now.load(Ordering::SeqCst) == 0);
    }

    #[test]
    fn a_wedged_thread_makes_queries_return_none_on_time() {
        let (control, probe) = handle();
        *probe.wedge_open.lock().unwrap() = Some(Duration::from_millis(300));
        let (producer, _consumer) = ring_for(48_000, 1);
        let _ = control.start(&device(1), producer, soon(20));
        let started = Instant::now();
        assert_eq!(control.query(soon(50)), None);
        assert!(started.elapsed() < Duration::from_millis(200));
        // The expired query is skipped, not run late.
        std::thread::sleep(Duration::from_millis(400));
        assert!(!probe.queried.load(Ordering::SeqCst));
    }

    #[test]
    fn dropping_the_last_handle_releases_every_stream() {
        let (control, probe) = handle();
        for n in 0..3 {
            let (producer, _consumer) = ring_for(48_000, 1);
            control.start(&device(n), producer, soon(2_000)).unwrap();
        }
        assert_eq!(probe.open_now.load(Ordering::SeqCst), 3);
        drop(control);
        wait_until(|| probe.open_now.load(Ordering::SeqCst) == 0);
    }
}
