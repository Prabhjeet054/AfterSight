//! Bounded queues. A full queue drops the oldest item and keeps the newest.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

use tokio::sync::Notify;

/// What [`StageQueue::push`] did with the items.
pub(crate) enum Push<T> {
    /// The item is in the queue.
    Queued,
    /// The item is in the queue, and this older item was removed.
    DroppedOldest(T),
    /// The queue is closed. The item was not stored.
    Closed(T),
}

/// A bounded queue that never waits on push.
pub(crate) struct StageQueue<T> {
    inner: Mutex<Inner<T>>,
    notify: Notify,
}

struct Inner<T> {
    items: VecDeque<T>,
    capacity: usize,
    closed: bool,
}

impl<T> StageQueue<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            inner: Mutex::new(Inner {
                items: VecDeque::with_capacity(capacity),
                capacity,
                closed: false,
            }),
            notify: Notify::new(),
        }
    }

    pub(crate) fn push(&self, item: T) -> Push<T> {
        let mut inner = lock(&self.inner);
        if inner.closed {
            return Push::Closed(item);
        }
        let dropped =
            if inner.items.len() == inner.capacity { inner.items.pop_front() } else { None };
        inner.items.push_back(item);
        drop(inner);
        self.notify.notify_one();
        match dropped {
            Some(old) => Push::DroppedOldest(old),
            None => Push::Queued,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        lock(&self.inner).items.is_empty()
    }

    pub(crate) fn close(&self) {
        lock(&self.inner).closed = true;
        self.notify.notify_waiters();
    }

    pub(crate) async fn pop(&self) -> Option<T> {
        loop {
            let waiting = self.notify.notified();
            tokio::pin!(waiting);
            {
                let mut inner = lock(&self.inner);
                if let Some(item) = inner.items.pop_front() {
                    return Some(item);
                }
                if inner.closed {
                    return None;
                }
            }
            waiting.await;
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
