//! Power source and charge (`IOKit`), Low Power Mode and thermal state
//! (`NSProcessInfo`). Moved from `aftersight-capture-macos` in P2-04. None of
//! these can show a permission prompt.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_foundation::{
    CFArray, CFDictionary, CFGetTypeID, CFRetained, CFString, CFType, ConcreteType,
};
use objc2_foundation::NSProcessInfo;

use super::cf;
use crate::power::{PowerSnapshot, PowerSource, ThermalState};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    /// Returns a `CFTypeRef` blob the caller owns (create rule).
    fn IOPSCopyPowerSourcesInfo() -> *const c_void;
    /// Returns a `CFArrayRef` the caller owns (create rule).
    fn IOPSCopyPowerSourcesList(blob: *const c_void) -> *const c_void;
    /// Returns a `CFDictionaryRef` borrowed from `blob` (get rule).
    fn IOPSGetPowerSourceDescription(blob: *const c_void, source: *const c_void) -> *const c_void;
    /// Returns a `CFStringRef` borrowed from `blob` (get rule).
    fn IOPSGetProvidingPowerSourceType(blob: *const c_void) -> *const c_void;
}

/// Power source, Low Power Mode and thermal state.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacPower;

impl PowerSource for MacPower {
    fn on_battery(&self) -> Option<bool> {
        power_sources().0
    }

    fn battery_pct(&self) -> Option<u8> {
        power_sources().1
    }

    fn low_power_mode(&self) -> bool {
        NSProcessInfo::processInfo().isLowPowerModeEnabled()
    }

    fn thermal(&self) -> ThermalState {
        thermal_state(NSProcessInfo::processInfo().thermalState().0)
    }

    /// One `IOKit` read for both power fields.
    fn snapshot(&self) -> PowerSnapshot {
        let low_power_mode = self.low_power_mode();
        let (on_battery, battery_percent) = power_sources();
        PowerSnapshot { on_battery, battery_percent, low_power_mode }
    }
}

/// `NSProcessInfoThermalState` raw values.
const fn thermal_state(raw: isize) -> ThermalState {
    match raw {
        0 => ThermalState::Nominal,
        1 => ThermalState::Fair,
        2 => ThermalState::Serious,
        3 => ThermalState::Critical,
        _ => ThermalState::Unknown,
    }
}

/// `(on battery, internal battery percent)`.
fn power_sources() -> (Option<bool>, Option<u8>) {
    // SAFETY: no arguments; the result is owned by us (create rule) and
    // released when `blob` drops.
    let Some(blob) = NonNull::new(unsafe { IOPSCopyPowerSourcesInfo() }.cast_mut()) else {
        return (None, None);
    };
    // SAFETY: `blob` is a +1 CF object from a copy function.
    let blob: CFRetained<CFType> = unsafe { CFRetained::from_raw(blob.cast()) };
    let raw_blob: *const c_void = std::ptr::from_ref::<CFType>(&blob).cast();

    // SAFETY: `raw_blob` is the live blob; the string is borrowed from it
    // and read before `blob` drops.
    let providing = NonNull::new(unsafe { IOPSGetProvidingPowerSourceType(raw_blob) }.cast_mut())
        .and_then(|ptr| {
            // SAFETY: a non-null CF object borrowed from `blob`.
            let cf = unsafe { ptr.cast::<CFType>().as_ref() };
            (CFGetTypeID(Some(cf)) == CFString::type_id()).then(|| {
                // SAFETY: the type id check proved it is a `CFString`.
                unsafe { ptr.cast::<CFString>().as_ref() }.to_string()
            })
        });
    let on_battery = providing.map(|kind| kind == "Battery Power");

    // SAFETY: `raw_blob` is the live blob; the list is ours (create rule).
    let Some(list) = NonNull::new(unsafe { IOPSCopyPowerSourcesList(raw_blob) }.cast_mut()) else {
        return (on_battery, None);
    };
    // SAFETY: a +1 `CFArray` from a copy function.
    let list: CFRetained<CFArray> = unsafe { CFRetained::from_raw(list.cast()) };
    let current_key = CFString::from_static_str("Current Capacity");
    let max_key = CFString::from_static_str("Max Capacity");
    let type_key = CFString::from_static_str("Type");
    // A Mac has at most a few sources (battery, UPS); cap the walk anyway.
    for index in 0..list.count().min(16) {
        // SAFETY: `index` is inside the list; the element is borrowed.
        let source = unsafe { list.value_at_index(index) };
        // SAFETY: `raw_blob` and `source` are live; the description is
        // borrowed from `blob`.
        let raw = unsafe { IOPSGetPowerSourceDescription(raw_blob, source) };
        let Some(ptr) = NonNull::new(raw.cast_mut()) else {
            continue;
        };
        // SAFETY: a non-null CF object borrowed from `blob`.
        let cf = unsafe { ptr.cast::<CFType>().as_ref() };
        if CFGetTypeID(Some(cf)) != CFDictionary::type_id() {
            continue;
        }
        // SAFETY: the type id check proved it is a `CFDictionary`.
        let description = unsafe { ptr.cast::<CFDictionary>().as_ref() };
        if cf::dict_string(description, &type_key).as_deref() != Some("InternalBattery") {
            continue;
        }
        let (Some(current), Some(max)) =
            (cf::dict_i32(description, &current_key), cf::dict_i32(description, &max_key))
        else {
            continue;
        };
        if max <= 0 || current < 0 {
            continue;
        }
        let percent = (i64::from(current) * 100 / i64::from(max)).clamp(0, 100);
        return (on_battery, u8::try_from(percent).ok());
    }
    (on_battery, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the real machine: no prompt, nothing printed but values.
    #[test]
    fn readers_return_plausible_values_without_a_prompt() {
        let power = MacPower.snapshot();
        assert!(power.battery_percent.is_none_or(|percent| percent <= 100));
        if power.on_battery == Some(true) {
            assert!(power.battery_percent.is_some(), "on battery with no charge reading");
        }
        assert_eq!(MacPower.on_battery(), power.on_battery);
        assert_ne!(MacPower.thermal(), ThermalState::Unknown);
    }

    #[test]
    fn thermal_states_map_and_unknown_is_unknown() {
        assert_eq!(thermal_state(0), ThermalState::Nominal);
        assert_eq!(thermal_state(1), ThermalState::Fair);
        assert_eq!(thermal_state(2), ThermalState::Serious);
        assert_eq!(thermal_state(3), ThermalState::Critical);
        assert_eq!(thermal_state(7), ThermalState::Unknown);
    }
}
