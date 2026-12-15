//! The latest [`HealthReport`], for the local API's `/health` route.

use std::sync::OnceLock;

use aftersight_core::HealthReport;
use tokio::sync::watch;

static HEALTH: OnceLock<watch::Sender<HealthReport>> = OnceLock::new();

/// Publishes `report`. The API reads it with [`subscribe_health`]. A
/// report without a governor or index section keeps the one already
/// published (the supervisor knows neither; the governor and the indexer
/// keep their own sections current).
pub fn publish_health(mut report: HealthReport) {
    if let Some(sender) = HEALTH.get() {
        sender.send_modify(|current| {
            if report.governor.is_none() {
                report.governor = current.governor.take();
            }
            if report.index.is_none() {
                report.index = current.index.take();
            }
            *current = report;
        });
        return;
    }
    let _ = HEALTH.set(watch::channel(report).0);
}

/// The sender, for parts that keep a section of the report current (the
/// governor). `None` until the daemon has published a report.
#[must_use]
pub(crate) fn health_sender() -> Option<watch::Sender<HealthReport>> {
    HEALTH.get().cloned()
}

/// Subscribes to health snapshots. `None` until the daemon has published one.
#[must_use]
pub fn subscribe_health() -> Option<watch::Receiver<HealthReport>> {
    HEALTH.get().map(watch::Sender::subscribe)
}
