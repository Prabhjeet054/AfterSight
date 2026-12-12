//! Install progress for the pipeline event bus. Ids and byte counts only.

pub use aftersight_core::{ModelEvent, ModelPhase, ModelTag};

/// Where install progress goes. The daemon forwards these to the pipeline bus.
pub trait ProgressSink: Send + Sync {
    /// Called from the download task. Must not block.
    fn emit(&self, event: ModelEvent);
}

/// Drops every event.
pub struct NoProgress;

impl ProgressSink for NoProgress {
    fn emit(&self, _event: ModelEvent) {}
}

impl<F> ProgressSink for F
where
    F: Fn(ModelEvent) + Send + Sync,
{
    fn emit(&self, event: ModelEvent) {
        self(event);
    }
}
