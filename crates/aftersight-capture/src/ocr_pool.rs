//! Two worker threads for OCR. Submit never waits.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use aftersight_core::CoreError;
use tokio::sync::oneshot;

use crate::error::CaptureError;
use crate::model::{Image, TextBlock};
use crate::pool::PooledBuffer;
use crate::source::{OcrEngine, OcrLevel};

struct Job {
    buffer: PooledBuffer,
    level: OcrLevel,
    deadline: Instant,
    reply: oneshot::Sender<OcrDone>,
}

pub(crate) struct OcrDone {
    pub(crate) buffer: PooledBuffer,
    pub(crate) blocks: Result<Vec<TextBlock>, CoreError>,
}

struct Queue {
    jobs: Mutex<Slot>,
    cv: Condvar,
}

struct Slot {
    jobs: VecDeque<Job>,
    closed: bool,
}

/// A pool of two OCR threads and a queue of two waiting jobs.
pub(crate) struct OcrPool {
    queue: Arc<Queue>,
    threads: Vec<JoinHandle<()>>,
}

impl OcrPool {
    pub(crate) fn start(engine: &Arc<dyn OcrEngine>) -> Self {
        let queue = Arc::new(Queue {
            jobs: Mutex::new(Slot { jobs: VecDeque::with_capacity(2), closed: false }),
            cv: Condvar::new(),
        });
        let mut threads = Vec::with_capacity(2);
        for _ in 0..2 {
            let queue = Arc::clone(&queue);
            let engine = Arc::clone(engine);
            threads.push(std::thread::spawn(move || worker(engine, queue)));
        }
        Self { queue, threads }
    }

    /// Queues `buffer` when a slot is free.
    ///
    /// The buffer comes back on the receiver, including when recognition fails.
    /// A full queue returns the buffer and `None` for the receiver.
    pub(crate) fn try_submit(
        &self,
        buffer: PooledBuffer,
        level: OcrLevel,
        deadline: Instant,
    ) -> Result<oneshot::Receiver<OcrDone>, PooledBuffer> {
        let (reply, rx) = oneshot::channel();
        let job = Job { buffer, level, deadline, reply };
        let mut slot = self.queue.jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.closed || slot.jobs.len() >= 2 {
            return Err(job.buffer);
        }
        slot.jobs.push_back(job);
        drop(slot);
        self.queue.cv.notify_one();
        Ok(rx)
    }
}

impl Drop for OcrPool {
    fn drop(&mut self) {
        self.queue.jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).closed = true;
        self.queue.cv.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
fn worker(engine: Arc<dyn OcrEngine>, queue: Arc<Queue>) {
    loop {
        let job = {
            let mut slot = queue.jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if let Some(job) = slot.jobs.pop_front() {
                    break job;
                }
                if slot.closed {
                    return;
                }
                slot = queue.cv.wait(slot).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let blocks = recognize(&engine, &job);
        let done = OcrDone { buffer: job.buffer, blocks };
        let _ = job.reply.send(done);
    }
}

fn recognize(engine: &Arc<dyn OcrEngine>, job: &Job) -> Result<Vec<TextBlock>, CoreError> {
    if Instant::now() >= job.deadline {
        return Err(CaptureError::deadline_error());
    }
    let image = Image {
        rgba: job.buffer.get().bytes(),
        width: job.buffer.get().width(),
        height: job.buffer.get().height(),
    };
    engine.recognize(image, job.level, job.deadline)
}
