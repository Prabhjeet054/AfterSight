//! The latest [`HealthReport`], for the local API's `/health` route.

use std::sync::OnceLock;

use aftersight_core::HealthReport;
use tokio::sync::watch;

static HEALTH: OnceLock<watch::Sender<HealthReport>> = OnceLock::new();

/// Publishes `report`. The API reads it with [`subscribe_health`].
pub fn publish_health(report: HealthReport) {
    if let Some(sender) = HEALTH.get() {
        let _ = sender.send_replace(report);
        return;
    }
    let _ = HEALTH.set(watch::channel(report).0);
}

/// Subscribes to health snapshots. `None` until the daemon has published one.
#[must_use]
pub fn subscribe_health() -> Option<watch::Receiver<HealthReport>> {
    HEALTH.get().map(watch::Sender::subscribe)
}
