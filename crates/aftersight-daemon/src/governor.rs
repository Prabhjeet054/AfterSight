// The runtime is started from macOS boot. The tests below still run everywhere.
#![cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
//! Starts the ML governor (startup order: keys, database, model
//! verification, governor, screen, audio) and keeps its state in the health
//! report, so `/v1/health` and the websocket carry it.

use std::sync::Arc;

use aftersight_config::GovernorSettings;
use aftersight_core::{HealthReport, Metrics};
use aftersight_governor::{Governor, GovernorConfig, GovernorSources, Poller};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The running governor. Dropping it stops the poller and the forwarding.
pub(crate) struct GovernorRuntime {
    governor: Arc<Governor>,
    _poller: Poller,
    forward: Option<JoinHandle<()>>,
}

impl Drop for GovernorRuntime {
    fn drop(&mut self) {
        if let Some(task) = self.forward.take() {
            task.abort();
        }
    }
}

impl GovernorRuntime {
    /// Starts a governor reading `sources`, polling on its own thread.
    pub(crate) fn start(
        settings: &GovernorSettings,
        sources: GovernorSources,
        metrics: Arc<Metrics>,
    ) -> Result<Self, aftersight_governor::GovernorError> {
        let governor = Governor::new(GovernorConfig::from_settings(settings), sources, metrics);
        // The first reading before anything asks for a permit.
        governor.poll_now();
        let poller = governor.start()?;
        tracing::info!(
            max_ml_cores = settings.max_ml_cores,
            pause_ml_on_battery_below = settings.pause_ml_on_battery_below,
            thermal_backoff = settings.thermal_backoff,
            "governor started"
        );
        Ok(Self { governor, _poller: poller, forward: None })
    }

    /// The governor, for the ML workers: the audio pipeline's speech to text
    /// and diarization, and the semantic indexer.
    pub(crate) fn governor(&self) -> &Arc<Governor> {
        &self.governor
    }

    /// Keeps `health`'s governor section current: set now, and again on
    /// each change the governor announces.
    pub(crate) fn forward_to(&mut self, health: watch::Sender<HealthReport>) {
        let governor = Arc::clone(&self.governor);
        let mut changes = governor.subscribe();
        health.send_modify(|report| report.governor = Some(governor.state()));
        self.forward = Some(tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                health.send_modify(|report| report.governor = Some(governor.state()));
            }
        }));
    }
}

/// The platform readers: `IOKit`, `NSProcessInfo`, `getrusage`, and thread
/// `QoS` on macOS.
#[cfg(target_os = "macos")]
pub(crate) fn platform_sources() -> GovernorSources {
    aftersight_capture_macos::governor_sources()
}

/// The platform readers on Windows: `GetSystemPowerStatus` and battery
/// saver, `GetProcessTimes`, and thread priority plus `EcoQoS`.
#[cfg(windows)]
pub(crate) fn platform_sources() -> GovernorSources {
    aftersight_capture_windows::win::governor_sources(aftersight_platform::power_source())
}

/// The platform readers on Linux: `UPower` and power-profiles-daemon,
/// `CLOCK_PROCESS_CPUTIME_ID`, and per-thread nice values.
#[cfg(target_os = "linux")]
pub(crate) fn platform_sources() -> GovernorSources {
    aftersight_capture_linux::sys::governor::governor_sources(aftersight_platform::power_source())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use aftersight_core::{GovernorReason, HealthObservation, HealthState, Permissions, PowerKind};
    use aftersight_governor::{FixedInputs, PowerSnapshot};

    use super::*;

    fn report() -> HealthReport {
        HealthReport::from_observation(HealthObservation {
            state: HealthState::Running,
            reasons: Vec::new(),
            last_frame_persisted_at: None,
            last_trigger_at: None,
            progress_stale: false,
            metrics: Metrics::new().snapshot(),
            disk_free_bytes: None,
            db_ok: true,
            permissions: Permissions { screen_recording: true, accessibility: true },
            recovery: None,
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_health_report_follows_the_governor() {
        let inputs = Arc::new(FixedInputs::new());
        let mut runtime = GovernorRuntime::start(
            &GovernorSettings::default(),
            GovernorSources::fixed(&inputs),
            Arc::new(Metrics::new()),
        )
        .expect("start");
        let (health, mut reports) = watch::channel(report());
        runtime.forward_to(health);
        let first = reports.borrow_and_update().governor.clone().expect("governor section");
        assert_eq!(first.power, PowerKind::Ac);
        assert_eq!(first.reasons, Vec::new());

        inputs.set_power(PowerSnapshot::battery(12));
        runtime.governor().poll_now();
        tokio::time::timeout(Duration::from_secs(5), reports.changed())
            .await
            .expect("announced")
            .expect("open");
        let state = reports.borrow().governor.clone().expect("governor section");
        assert_eq!(state.power, PowerKind::Battery);
        assert_eq!(state.battery_percent, Some(12));
        assert_eq!(state.reasons, vec![GovernorReason::BatteryLow]);
        assert!(!state.embed && !state.backfill);
    }
}
