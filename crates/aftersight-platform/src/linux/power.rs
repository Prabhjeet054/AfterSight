//! Power from UPower over D-Bus; thermal state from `/sys/class/thermal`.
//!
//! On battery and charge come from UPower (`OnBattery`, and the display
//! device's `Percentage` when `IsPresent`); low-power mode is
//! power-profiles-daemon's `power-saver` profile. Without UPower each reads
//! as unknown (`None` / not low-power). Suspend and resume come from logind's
//! `PrepareForSleep`.
//!
//! # Thermal (best effort)
//!
//! Every `/sys/class/thermal/thermal_zone*` with a readable `temp` and trip
//! points (`trip_point_N_temp` / `trip_point_N_type`, millidegrees Celsius)
//! is graded, and the worst zone wins:
//!
//! | State      | Zone temperature                                              |
//! |------------|---------------------------------------------------------------|
//! | `Critical` | at or above `hot`, or within 5 °C of `critical`               |
//! | `Serious`  | at or above a `passive` trip (the kernel throttles from here)  |
//! | `Fair`     | within 10 °C below the lowest `passive` (or `hot`) trip       |
//! | `Nominal`  | otherwise                                                     |
//!
//! `active` (fan) trips are ignored. No zone with a usable trip point, as in
//! most VMs and many desktops, reads `Unknown`, which the governor treats as
//! "no thermal signal". Trip values at or below 0 or above 200 °C are
//! ignored as placeholders.

use std::path::Path;
use std::sync::Arc;

use super::bus::{watcher, Watcher, FIRST_READ};
use crate::power::{PowerEvents, PowerSource, ThermalState};

/// UPower, power profiles, logind sleep signals and sysfs thermal zones.
#[derive(Clone)]
pub struct LinuxPower {
    watcher: Arc<Watcher>,
}

impl std::fmt::Debug for LinuxPower {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxPower").finish_non_exhaustive()
    }
}

impl Default for LinuxPower {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxPower {
    /// Starts (once per process) the D-Bus watcher and waits up to
    /// [`FIRST_READ`] for its first snapshot.
    #[must_use]
    pub fn new() -> Self {
        let watcher = watcher();
        watcher.wait_first(FIRST_READ);
        Self { watcher }
    }
}

impl PowerSource for LinuxPower {
    fn on_battery(&self) -> Option<bool> {
        self.watcher.facts().fresh()?.on_battery
    }

    fn battery_pct(&self) -> Option<u8> {
        self.watcher.facts().fresh()?.battery_pct
    }

    fn low_power_mode(&self) -> bool {
        self.watcher.facts().fresh().and_then(|facts| facts.power_saver).unwrap_or(false)
    }

    fn thermal(&self) -> ThermalState {
        thermal_from(Path::new("/sys/class/thermal"))
    }

    fn events(&self) -> PowerEvents {
        crate::session::channel_stream(self.watcher.subscribe())
    }
}

/// One trip point: its kind and temperature in millidegrees.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Trip {
    Passive(i64),
    Hot(i64),
    Critical(i64),
}

const DEGREE: i64 = 1000;

/// Grades one zone: `None` when it has no usable trip.
pub(crate) fn grade(temp: i64, trips: &[Trip]) -> Option<ThermalState> {
    let usable = |value: i64| value > 0 && value <= 200 * DEGREE;
    let passive = trips.iter().filter_map(|trip| match trip {
        Trip::Passive(value) if usable(*value) => Some(*value),
        _ => None,
    });
    let lowest_passive = passive.min();
    let hot = trips.iter().find_map(|trip| match trip {
        Trip::Hot(value) if usable(*value) => Some(*value),
        _ => None,
    });
    let critical = trips.iter().find_map(|trip| match trip {
        Trip::Critical(value) if usable(*value) => Some(*value),
        _ => None,
    });
    if lowest_passive.is_none() && hot.is_none() && critical.is_none() {
        return None;
    }
    if hot.is_some_and(|hot| temp >= hot) || critical.is_some_and(|crit| temp >= crit - 5 * DEGREE)
    {
        return Some(ThermalState::Critical);
    }
    if lowest_passive.is_some_and(|passive| temp >= passive) {
        return Some(ThermalState::Serious);
    }
    let first = lowest_passive.or(hot);
    if first.is_some_and(|first| temp >= first - 10 * DEGREE) {
        return Some(ThermalState::Fair);
    }
    Some(ThermalState::Nominal)
}

fn rank(state: ThermalState) -> u8 {
    match state {
        ThermalState::Unknown => 0,
        ThermalState::Nominal => 1,
        ThermalState::Fair => 2,
        ThermalState::Serious => 3,
        ThermalState::Critical => 4,
    }
}

fn read_i64(path: &Path) -> Option<i64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The worst zone under `root` (normally `/sys/class/thermal`).
pub(crate) fn thermal_from(root: &Path) -> ThermalState {
    let Ok(entries) = std::fs::read_dir(root) else {
        return ThermalState::Unknown;
    };
    let mut worst = ThermalState::Unknown;
    for entry in entries.flatten() {
        let zone = entry.path();
        if !entry.file_name().to_string_lossy().starts_with("thermal_zone") {
            continue;
        }
        let Some(temp) = read_i64(&zone.join("temp")) else { continue };
        let mut trips = Vec::new();
        for index in 0..32 {
            let Ok(kind) = std::fs::read_to_string(zone.join(format!("trip_point_{index}_type")))
            else {
                break;
            };
            let Some(value) = read_i64(&zone.join(format!("trip_point_{index}_temp"))) else {
                continue;
            };
            match kind.trim() {
                "passive" => trips.push(Trip::Passive(value)),
                "hot" => trips.push(Trip::Hot(value)),
                "critical" => trips.push(Trip::Critical(value)),
                _ => {}
            }
        }
        if let Some(state) = grade(temp, &trips) {
            if rank(state) > rank(worst) {
                worst = state;
            }
        }
    }
    worst
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trip_points_grade_a_zone() {
        let trips = [Trip::Passive(85_000), Trip::Hot(95_000), Trip::Critical(105_000)];
        assert_eq!(grade(40_000, &trips), Some(ThermalState::Nominal));
        assert_eq!(grade(76_000, &trips), Some(ThermalState::Fair));
        assert_eq!(grade(86_000, &trips), Some(ThermalState::Serious));
        assert_eq!(grade(95_000, &trips), Some(ThermalState::Critical));
        assert_eq!(grade(101_000, &[Trip::Critical(105_000)]), Some(ThermalState::Critical));
        assert_eq!(grade(50_000, &[Trip::Critical(105_000)]), Some(ThermalState::Nominal));
        assert_eq!(grade(50_000, &[]), None, "no trips, no grade");
        assert_eq!(
            grade(50_000, &[Trip::Critical(0), Trip::Passive(999_999)]),
            None,
            "placeholders"
        );
    }

    #[test]
    fn the_worst_sysfs_zone_wins_and_no_zone_is_unknown() {
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(thermal_from(dir.path()), ThermalState::Unknown);
        let zone = |name: &str, temp: &str, trips: &[(&str, &str)]| {
            let zone = dir.path().join(name);
            std::fs::create_dir(&zone).expect("zone");
            std::fs::write(zone.join("temp"), temp).expect("temp");
            for (index, (kind, value)) in trips.iter().enumerate() {
                std::fs::write(zone.join(format!("trip_point_{index}_type")), kind).expect("type");
                std::fs::write(zone.join(format!("trip_point_{index}_temp")), value)
                    .expect("value");
            }
        };
        zone("thermal_zone0", "45000\n", &[("active", "50000\n"), ("critical", "105000\n")]);
        assert_eq!(thermal_from(dir.path()), ThermalState::Nominal);
        zone("thermal_zone1", "88000\n", &[("passive", "85000\n"), ("critical", "105000\n")]);
        assert_eq!(thermal_from(dir.path()), ThermalState::Serious);
        zone("cooling_device0", "1", &[]);
        zone("thermal_zone2", "garbage", &[("critical", "1")]);
        assert_eq!(thermal_from(dir.path()), ThermalState::Serious);
    }

    #[test]
    fn upower_percentages_round_and_refuse_garbage() {
        use super::super::bus::percent_u8;
        assert_eq!(percent_u8(41.6), Some(42));
        assert_eq!(percent_u8(100.0), Some(100));
        assert_eq!(percent_u8(f64::NAN), None);
        assert_eq!(percent_u8(-1.0), None);
        assert_eq!(percent_u8(140.0), None);
    }
}
