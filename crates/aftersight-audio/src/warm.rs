//! A model kept in memory while it is in use, and dropped after an idle limit.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::error::AudioError;

struct State<T> {
    loaded: Option<Arc<T>>,
    last_used: Instant,
    loads: u64,
}

/// Holds a loaded model. [`WarmSlot::get`] loads it on first use; [`WarmSlot::idle`]
/// drops it after `unload_after` without use; [`WarmSlot::release`] drops it now.
/// An inference in flight keeps its own `Arc`, so memory goes when it ends.
pub(crate) struct WarmSlot<T> {
    state: Mutex<State<T>>,
    unload_after: Duration,
}

impl<T> WarmSlot<T> {
    pub(crate) fn new(unload_after: Duration) -> Self {
        Self {
            state: Mutex::new(State { loaded: None, last_used: Instant::now(), loads: 0 }),
            unload_after,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The loaded model, loading it with `load` if needed. Marks it used.
    pub(crate) fn get(
        &self,
        load: impl FnOnce() -> Result<T, AudioError>,
    ) -> Result<Arc<T>, AudioError> {
        let mut state = self.lock();
        state.last_used = Instant::now();
        if let Some(loaded) = &state.loaded {
            return Ok(Arc::clone(loaded));
        }
        let loaded = Arc::new(load()?);
        state.loaded = Some(Arc::clone(&loaded));
        state.loads += 1;
        Ok(loaded)
    }

    /// Drops the model if it has not been used for the idle limit.
    pub(crate) fn idle(&self, now: Instant) {
        let mut state = self.lock();
        if state.loaded.is_some()
            && now.saturating_duration_since(state.last_used) >= self.unload_after
        {
            state.loaded = None;
        }
    }

    /// Drops the model now.
    pub(crate) fn release(&self) {
        self.lock().loaded = None;
    }

    pub(crate) fn is_loaded(&self) -> bool {
        self.lock().loaded.is_some()
    }

    pub(crate) fn loads(&self) -> u64 {
        self.lock().loads
    }
}
