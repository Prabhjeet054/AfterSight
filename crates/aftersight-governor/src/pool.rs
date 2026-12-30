//! The ML thread pools: one thread each for STT, diarization, embeddings and
//! lenses, with the `QoS` class set when the thread starts.

use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::inputs::{lock, QosClass, ThreadQos};
use crate::GovernorError;

/// A pool.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum MlPool {
    /// Speech-to-text, one thread, utility `QoS`.
    Stt,
    /// Diarization, one thread, utility `QoS`.
    Diarize,
    /// Embeddings, one thread, background `QoS`.
    Embed,
    /// Lens invocations (ADR 0050), one thread, background `QoS`.
    Lens,
}

impl MlPool {
    /// Every pool.
    pub const ALL: [Self; 4] = [Self::Stt, Self::Diarize, Self::Embed, Self::Lens];

    /// The thread's name.
    #[must_use]
    pub const fn thread_name(self) -> &'static str {
        match self {
            Self::Stt => "aftersight-ml-stt",
            Self::Diarize => "aftersight-ml-diarize",
            Self::Embed => "aftersight-ml-embed",
            Self::Lens => "aftersight-lens",
        }
    }

    /// Its `QoS` class.
    #[must_use]
    pub const fn qos(self) -> QosClass {
        match self {
            Self::Stt | Self::Diarize => QosClass::Utility,
            Self::Embed | Self::Lens => QosClass::Background,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Stt => 0,
            Self::Diarize => 1,
            Self::Embed => 2,
            Self::Lens => 3,
        }
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

/// Waits for a job submitted with [`crate::Governor::spawn_on`].
#[derive(Debug)]
pub struct JobHandle {
    done: Receiver<()>,
}

impl JobHandle {
    /// Blocks until the job has finished (or panicked).
    pub fn join(self) {
        let _ = self.done.recv();
    }

    /// Waits up to `timeout`; true when the job finished (or panicked).
    #[must_use]
    pub fn wait(&self, timeout: Duration) -> bool {
        !matches!(self.done.recv_timeout(timeout), Err(RecvTimeoutError::Timeout))
    }
}

/// Lazily started single-thread pools. Dropping the pools closes their
/// queues; each thread ends after its current job.
pub(crate) struct Pools {
    qos: Arc<dyn ThreadQos>,
    senders: [OnceLock<Mutex<Sender<Job>>>; 4],
}

impl Pools {
    pub(crate) fn new(qos: Arc<dyn ThreadQos>) -> Self {
        Self { qos, senders: [const { OnceLock::new() }; 4] }
    }

    pub(crate) fn spawn(
        &self,
        pool: MlPool,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<JobHandle, GovernorError> {
        let sender = self.sender(pool)?;
        let (done_tx, done) = channel();
        let job: Job = Box::new(move || {
            // A panicking job is contained so the pool thread survives; the
            // waiter sees the job end either way.
            let _ = std::panic::catch_unwind(AssertUnwindSafe(job));
            let _ = done_tx.send(());
        });
        lock(sender).send(job).map_err(|_| GovernorError::PoolStopped)?;
        Ok(JobHandle { done })
    }

    fn sender(&self, pool: MlPool) -> Result<&Mutex<Sender<Job>>, GovernorError> {
        let slot = &self.senders[pool.index()];
        if let Some(sender) = slot.get() {
            return Ok(sender);
        }
        let (tx, rx) = channel::<Job>();
        let qos = Arc::clone(&self.qos);
        // Only one thread is kept if two callers race: the loser's receiver
        // is dropped with its unused sender, and its thread ends at once.
        std::thread::Builder::new()
            .name(pool.thread_name().to_owned())
            .spawn(move || {
                qos.set_current(pool.qos());
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .map_err(|_| GovernorError::PoolStopped)?;
        let _ = slot.set(Mutex::new(tx));
        slot.get().ok_or(GovernorError::PoolStopped)
    }
}
