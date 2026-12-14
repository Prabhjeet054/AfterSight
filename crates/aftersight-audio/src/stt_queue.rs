//! The bounded speech-to-text queue. Pushing never blocks: when the queue is
//! full the oldest chunk is evicted, and the caller marks it
//! `transcribe_pending` (its encrypted audio stays on disk for the backfill).

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aftersight_core::AudioChunkId;

use crate::types::AudioChunk16k;

/// Default capacity, in chunks.
pub const DEFAULT_STT_QUEUE: usize = 64;

/// Chunks waiting for transcription, oldest first.
pub struct SttQueue {
    items: Mutex<VecDeque<(AudioChunkId, AudioChunk16k)>>,
    ready: Condvar,
    capacity: usize,
}

impl SttQueue {
    /// A queue of `capacity` chunks (at least 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            items: Mutex::new(VecDeque::with_capacity(capacity)),
            ready: Condvar::new(),
            capacity,
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<(AudioChunkId, AudioChunk16k)>> {
        self.items.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a chunk. Returns the evicted oldest chunk id when the queue was full.
    pub fn push(&self, id: AudioChunkId, chunk: AudioChunk16k) -> Option<AudioChunkId> {
        let mut items = self.lock();
        let evicted =
            if items.len() >= self.capacity { items.pop_front().map(|(id, _)| id) } else { None };
        items.push_back((id, chunk));
        drop(items);
        self.ready.notify_one();
        evicted
    }

    /// The oldest queued chunk, without waiting.
    pub fn pop(&self) -> Option<(AudioChunkId, AudioChunk16k)> {
        self.lock().pop_front()
    }

    /// Waits up to `timeout` for a chunk to be queued.
    pub fn wait(&self, timeout: Duration) {
        let items = self.lock();
        if items.is_empty() {
            let _ = self.ready.wait_timeout(items, timeout);
        }
    }

    /// Wakes every waiter (the pipeline is stopping).
    pub fn wake(&self) {
        self.ready.notify_all();
    }

    /// Chunks queued now.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// True when nothing is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// The capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}
