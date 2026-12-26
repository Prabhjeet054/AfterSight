//! The PipeWire OS layer (Linux only): [`PipeWireOs`], the real
//! [`AudioOs`].
//!
//! One thread (`aftersight-pipewire`) owns every PipeWire object: the main
//! loop, the context, the core, the registry and our streams. It mirrors the
//! audio part of the graph (nodes, ports, links, the `default` and
//! `settings` metadata) into plain data other threads read, links app
//! streams to the system-audio capture by the current [`LinkPolicy`] on
//! every registry event, and runs requests sent over a PipeWire channel.
//! Every request carries a deadline; a stream whose requester gave up is
//! destroyed by the thread. When the server goes away the thread retries
//! with a backoff (1 s doubling to 30 s), so installing and starting
//! PipeWire later is picked up without a restart.
//!
//! The stream callbacks run on PipeWire's data thread
//! (`PW_STREAM_FLAG_RT_PROCESS`) and only decode, mix and push into the
//! ring (see [`crate::mix`]).

mod graph;
mod procs;

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aftersight_audio::engine::mic::Wake;
use aftersight_audio::{AudioError, RingProducer};

use crate::model::{AudioOs, Graph, LinkPolicy, OpenRequest, ProcessEntry, Server, StreamCounters};

pub use procs::scan as processes;

/// How long a close waits for the server to confirm the node is gone.
const CLOSE_DEADLINE: Duration = Duration::from_secs(2);
/// How long [`PipeWireOs::start`] waits for the first connection attempt.
const FIRST_CONNECT: Duration = Duration::from_secs(3);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// State the PipeWire thread publishes for other threads.
pub(crate) struct Shared {
    graph: Mutex<Graph>,
    server: AtomicU8,
    refused: AtomicBool,
    sandboxed: bool,
    mic_wake: Mutex<Option<Arc<Wake>>>,
    system_wake: Mutex<Option<Arc<Wake>>>,
}

impl Shared {
    fn set_server(&self, server: Server) {
        let raw = match server {
            Server::None => 0,
            Server::PulseAudioOnly => 1,
            Server::PipeWire => 2,
        };
        self.server.store(raw, Ordering::Release);
    }

    fn server(&self) -> Server {
        match self.server.load(Ordering::Acquire) {
            2 => Server::PipeWire,
            1 => Server::PulseAudioOnly,
            _ => Server::None,
        }
    }

    /// Wakes a supervisor without blocking (never from the data thread).
    fn wake(slot: &Mutex<Option<Arc<Wake>>>) {
        if let Some(wake) = lock(slot).as_ref() {
            let _ = wake.try_notify();
        }
    }
}

/// A request to the PipeWire thread.
pub(crate) enum Cmd {
    Open {
        request: OpenRequest,
        sink: RingProducer,
        counters: Arc<StreamCounters>,
        reply: std::sync::mpsc::SyncSender<Result<u64, AudioError>>,
    },
    Close {
        id: u64,
        reply: std::sync::mpsc::SyncSender<()>,
    },
    Policy(LinkPolicy),
    Quit,
}

/// An open stream: a handle into the PipeWire thread's table.
#[derive(Debug)]
pub struct PwStream {
    id: u64,
}

/// The real [`AudioOs`]: a client of the user's PipeWire server.
pub struct PipeWireOs {
    shared: Arc<Shared>,
    commands: Mutex<pipewire::channel::Sender<Cmd>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PipeWireOs {
    /// Starts the PipeWire thread and waits (3 s at most) for its first
    /// connection attempt, so [`AudioOs::server`] is meaningful at once.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the thread cannot be spawned.
    pub fn start() -> Result<Arc<Self>, AudioError> {
        let shared = Arc::new(Shared {
            graph: Mutex::new(Graph::default()),
            server: AtomicU8::new(0),
            refused: AtomicBool::new(false),
            sandboxed: std::path::Path::new("/.flatpak-info").exists(),
            mic_wake: Mutex::new(None),
            system_wake: Mutex::new(None),
        });
        let (sender, receiver) = pipewire::channel::channel::<Cmd>();
        let (ready_tx, ready_rx) = sync_channel::<()>(1);
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("aftersight-pipewire".to_owned())
            .spawn(move || graph::run(&thread_shared, receiver, &ready_tx))
            .map_err(|_| AudioError::Device("could not start the PipeWire thread"))?;
        let _ = ready_rx.recv_timeout(FIRST_CONNECT);
        Ok(Arc::new(Self {
            shared,
            commands: Mutex::new(sender),
            thread: Mutex::new(Some(thread)),
        }))
    }

    /// The supervisors to wake on graph changes: the microphone's on a
    /// default-source change or a source added or removed; system audio's
    /// on a default-sink or clock-rate change or an app stream added or
    /// removed. Wakes never block.
    pub fn set_wakes(&self, mic: Option<Arc<Wake>>, system: Option<Arc<Wake>>) {
        *lock(&self.shared.mic_wake) = mic;
        *lock(&self.shared.system_wake) = system;
    }

    fn send(&self, cmd: Cmd) -> Result<(), AudioError> {
        lock(&self.commands)
            .send(cmd)
            .map_err(|_| AudioError::Device("the PipeWire thread is gone"))
    }
}

impl Drop for PipeWireOs {
    fn drop(&mut self) {
        let _ = self.send(Cmd::Quit);
        if let Some(thread) = lock(&self.thread).take() {
            let _ = thread.join();
        }
    }
}

impl AudioOs for PipeWireOs {
    type Stream = PwStream;

    fn server(&self) -> Server {
        self.shared.server()
    }

    fn sandboxed(&self) -> bool {
        self.shared.sandboxed
    }

    fn graph(&self) -> Graph {
        lock(&self.shared.graph).clone()
    }

    fn processes(&self) -> Vec<ProcessEntry> {
        procs::scan()
    }

    fn own_pid(&self) -> u32 {
        std::process::id()
    }

    fn links_refused(&self) -> bool {
        self.shared.refused.load(Ordering::Acquire)
    }

    fn set_policy(&self, policy: LinkPolicy) {
        if self.send(Cmd::Policy(policy)).is_err() {
            tracing::warn!("could not hand the link policy to the PipeWire thread");
        }
    }

    fn open(
        &self,
        request: &OpenRequest,
        sink: RingProducer,
        counters: Arc<StreamCounters>,
        deadline: Instant,
    ) -> Result<PwStream, AudioError> {
        if self.server() != Server::PipeWire {
            return Err(AudioError::Device("no PipeWire server"));
        }
        let (reply, answer) = sync_channel(1);
        self.send(Cmd::Open { request: request.clone(), sink, counters, reply })?;
        let wait = deadline.saturating_duration_since(Instant::now());
        // Dropping `answer` on a timeout tells the thread to destroy the
        // stream when it opens.
        match answer.recv_timeout(wait) {
            Ok(result) => result.map(|id| PwStream { id }),
            Err(RecvTimeoutError::Timeout) => Err(AudioError::Timeout),
            Err(RecvTimeoutError::Disconnected) => {
                Err(AudioError::Device("the PipeWire thread is gone"))
            }
        }
    }

    fn close(&self, stream: PwStream) -> Result<(), AudioError> {
        let (reply, answer) = sync_channel(1);
        self.send(Cmd::Close { id: stream.id, reply })?;
        // Disconnected: the connection was lost, and the stream with it.
        match answer.recv_timeout(CLOSE_DEADLINE) {
            Err(RecvTimeoutError::Timeout) => Err(AudioError::Timeout),
            Ok(()) | Err(RecvTimeoutError::Disconnected) => Ok(()),
        }
    }
}

/// What answers when PipeWire does not: the PulseAudio socket, or nothing.
fn probe_without_pipewire() -> Server {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    let pulse = runtime.is_some_and(|dir| dir.join("pulse").join("native").exists());
    if pulse {
        Server::PulseAudioOnly
    } else {
        Server::None
    }
}
