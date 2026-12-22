//! Power on Windows: `GetSystemPowerStatus` for mains, charge and battery
//! saver; `PowerRegisterSuspendResumeNotification` for sleep and wake.
//!
//! Thermal state: Windows has no portable, unprivileged thermal-pressure API
//! (ACPI thermal zones need WMI and administrator rights on most PCs), so it
//! is `Unknown` and the governor treats `Unknown` as nominal
//! (PLATFORM_SUPPORT.md).

use std::sync::{Mutex, OnceLock};

use tokio::sync::mpsc;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{
    GetSystemPowerStatus, PowerRegisterSuspendResumeNotification,
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, SYSTEM_POWER_STATUS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
};

use crate::power::{PowerEvent, PowerEvents, PowerSnapshot, PowerSource, ThermalState};
use crate::session::channel_stream;

/// `BatteryFlag`: no system battery.
const NO_BATTERY: u8 = 128;
/// `BatteryFlag` and `BatteryLifePercent`: unknown.
const UNKNOWN: u8 = 255;

/// The Windows power source.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsPower;

fn status() -> Option<SYSTEM_POWER_STATUS> {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: `status` is a valid out buffer of the documented type.
    unsafe { GetSystemPowerStatus(&raw mut status) }.ok()?;
    Some(status)
}

/// One reading from a `SYSTEM_POWER_STATUS`.
fn snapshot_of(status: &SYSTEM_POWER_STATUS) -> PowerSnapshot {
    let has_battery = status.BatteryFlag != NO_BATTERY && status.BatteryFlag != UNKNOWN;
    let on_battery = match status.ACLineStatus {
        0 => Some(true),
        1 => Some(false),
        _ if status.BatteryFlag == NO_BATTERY => Some(false),
        _ => None,
    };
    let battery_percent =
        (has_battery && status.BatteryLifePercent <= 100).then_some(status.BatteryLifePercent);
    PowerSnapshot { on_battery, battery_percent, low_power_mode: status.SystemStatusFlag == 1 }
}

impl PowerSource for WindowsPower {
    fn on_battery(&self) -> Option<bool> {
        self.snapshot().on_battery
    }

    fn battery_pct(&self) -> Option<u8> {
        self.snapshot().battery_percent
    }

    fn low_power_mode(&self) -> bool {
        self.snapshot().low_power_mode
    }

    fn thermal(&self) -> ThermalState {
        ThermalState::Unknown
    }

    fn snapshot(&self) -> PowerSnapshot {
        status().map_or_else(PowerSnapshot::default, |status| snapshot_of(&status))
    }

    fn events(&self) -> PowerEvents {
        let (tx, rx) = mpsc::unbounded_channel();
        subscribers().lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(tx);
        register_once();
        channel_stream(rx)
    }
}

type Subscribers = Mutex<Vec<mpsc::UnboundedSender<PowerEvent>>>;

fn subscribers() -> &'static Subscribers {
    static SUBSCRIBERS: OnceLock<Subscribers> = OnceLock::new();
    SUBSCRIBERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn event_for(kind: u32) -> Option<PowerEvent> {
    match kind {
        PBT_APMSUSPEND => Some(PowerEvent::Suspending),
        PBT_APMRESUMEAUTOMATIC => Some(PowerEvent::Resumed),
        _ => None,
    }
}

unsafe extern "system" fn on_power(
    _context: *const core::ffi::c_void,
    kind: u32,
    _setting: *const core::ffi::c_void,
) -> u32 {
    if let Some(event) = event_for(kind) {
        let mut subscribers =
            subscribers().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        subscribers.retain(|tx| tx.send(event).is_ok());
    }
    0
}

/// Registers the callback once for the life of the process.
fn register_once() {
    struct Params(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS);
    // SAFETY: the parameters hold a function pointer and a null context; they
    // are never mutated after creation, so sharing them is sound.
    unsafe impl Send for Params {}
    // SAFETY: as above.
    unsafe impl Sync for Params {}
    static PARAMS: OnceLock<Params> = OnceLock::new();
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        let params = PARAMS.get_or_init(|| {
            Params(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(on_power),
                Context: std::ptr::null_mut(),
            })
        });
        let mut registration: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `params` lives in a static for the whole process, as the
        // registration requires; it is never unregistered.
        let status = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                HANDLE((&raw const params.0).cast_mut().cast()),
                &raw mut registration,
            )
        };
        let ok = status.is_ok();
        if !ok {
            tracing::warn!("sleep and wake notifications are unavailable");
        }
        ok
    });
}

#[cfg(test)]
mod tests {
    use super::{event_for, snapshot_of, WindowsPower};
    use crate::power::{PowerEvent, PowerSource, ThermalState};
    use windows::Win32::System::Power::SYSTEM_POWER_STATUS;

    fn status(ac: u8, flag: u8, percent: u8, saver: u8) -> SYSTEM_POWER_STATUS {
        SYSTEM_POWER_STATUS {
            ACLineStatus: ac,
            BatteryFlag: flag,
            BatteryLifePercent: percent,
            SystemStatusFlag: saver,
            ..Default::default()
        }
    }

    #[test]
    fn power_status_maps_to_a_snapshot() {
        let laptop = snapshot_of(&status(0, 1, 63, 1));
        assert_eq!(
            (laptop.on_battery, laptop.battery_percent, laptop.low_power_mode),
            (Some(true), Some(63), true)
        );
        let desktop = snapshot_of(&status(1, 128, 255, 0));
        assert_eq!((desktop.on_battery, desktop.battery_percent), (Some(false), None));
        let unknown = snapshot_of(&status(255, 255, 255, 0));
        assert_eq!((unknown.on_battery, unknown.battery_percent), (None, None));
        assert_eq!(event_for(4), Some(PowerEvent::Suspending));
        assert_eq!(event_for(18), Some(PowerEvent::Resumed));
        assert_eq!(event_for(10), None);
    }

    #[tokio::test]
    async fn the_live_power_status_is_consistent() {
        let power = WindowsPower;
        let snapshot = power.snapshot();
        assert!(snapshot.battery_percent.is_none_or(|percent| percent <= 100));
        assert_eq!(power.thermal(), ThermalState::Unknown);
        drop(power.events());
    }
}
