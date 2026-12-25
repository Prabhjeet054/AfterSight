//! The latest [`HealthReport`], for the local API's `/health` route.

use std::sync::OnceLock;

use aftersight_core::HealthReport;
use tokio::sync::watch;

static HEALTH: OnceLock<watch::Sender<HealthReport>> = OnceLock::new();

/// Publishes `report`. The API reads it with [`subscribe_health`]. A
/// report without a governor, index, audio, LLM or platform section keeps the one
/// already published (the screen supervisor knows none of them; each
/// component keeps its own section current).
pub fn publish_health(mut report: HealthReport) {
    if let Some(sender) = HEALTH.get() {
        sender.send_modify(|current| {
            if report.governor.is_none() {
                report.governor = current.governor.take();
            }
            if report.index.is_none() {
                report.index = current.index.take();
            }
            if report.audio.is_none() {
                report.audio = current.audio.take();
            }
            if report.llm.is_none() {
                report.llm = current.llm.take();
            }
            if report.platform.is_none() {
                report.platform = current.platform.take();
            }
            *current = report;
        });
        return;
    }
    let _ = HEALTH.set(watch::channel(report).0);
}

/// The sender, for parts that keep a section of the report current (the
/// governor). `None` until the daemon has published a report.
///
/// Only the macOS boot path asks for the sender.
#[must_use]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn health_sender() -> Option<watch::Sender<HealthReport>> {
    HEALTH.get().cloned()
}

/// Subscribes to health snapshots. `None` until the daemon has published one.
#[must_use]
pub fn subscribe_health() -> Option<watch::Receiver<HealthReport>> {
    HEALTH.get().map(watch::Sender::subscribe)
}
