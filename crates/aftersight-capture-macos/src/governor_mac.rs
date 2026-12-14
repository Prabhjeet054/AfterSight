//! Readers for the ML governor: power sources (`IOKit`), Low Power Mode and
//! thermal state (`NSProcessInfo`), this process's CPU time (`getrusage`),
//! and thread `QoS` (`pthread_set_qos_class_self_np`). None of these can
//! show a permission prompt, and none reads captured content.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;

use aftersight_core::ThermalLevel;
use aftersight_governor::{
    CpuSource, GovernorSources, PowerSnapshot, PowerSource, QosClass, ThermalSource, ThreadQos,
};
use objc2_core_foundation::{
    CFArray, CFDictionary, CFGetTypeID, CFNumber, CFNumberType, CFRetained, CFString, CFType,
    ConcreteType,
};
use objc2_foundation::NSProcessInfo;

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

/// Power source and Low Power Mode.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacPower;

/// `ProcessInfo.thermalState`.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacThermal;

/// This process's CPU time.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacCpu;

/// Thread `QoS` classes.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacQos;

/// The four readers, for `Governor::new`.
#[must_use]
pub fn governor_sources() -> GovernorSources {
    GovernorSources {
        power: Arc::new(MacPower),
        thermal: Arc::new(MacThermal),
        cpu: Arc::new(MacCpu),
        qos: Arc::new(MacQos),
    }
}

impl PowerSource for MacPower {
    fn snapshot(&self) -> PowerSnapshot {
        let low_power_mode = NSProcessInfo::processInfo().isLowPowerModeEnabled();
        let (on_battery, battery_percent) = power_sources();
        PowerSnapshot { on_battery, battery_percent, low_power_mode }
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
        if dict_string(description, &type_key).as_deref() != Some("InternalBattery") {
            continue;
        }
        let (Some(current), Some(max)) =
            (dict_i32(description, &current_key), dict_i32(description, &max_key))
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

fn dict_value<'a>(dict: &'a CFDictionary, key: &CFString) -> Option<&'a CFType> {
    // SAFETY: `key` is a live `CFString`. The returned pointer is borrowed
    // from `dict`, which outlives the returned reference.
    let raw = unsafe { dict.value(std::ptr::from_ref(key).cast()) };
    let ptr = NonNull::new(raw.cast_mut())?;
    // SAFETY: `ptr` is a non-null CF object borrowed from `dict`.
    Some(unsafe { ptr.cast::<CFType>().as_ref() })
}

fn dict_i32(dict: &CFDictionary, key: &CFString) -> Option<i32> {
    let value = dict_value(dict, key)?;
    if CFGetTypeID(Some(value)) != CFNumber::type_id() {
        return None;
    }
    // SAFETY: the type id check above proved this object is a `CFNumber`.
    let number = unsafe { &*std::ptr::from_ref(value).cast::<CFNumber>() };
    let mut out = 0_i32;
    // SAFETY: `out` is a writable `i32`. `SInt32Type` matches that layout.
    // The call only writes `out` when it returns true.
    let ok = unsafe { number.value(CFNumberType::SInt32Type, std::ptr::from_mut(&mut out).cast()) };
    ok.then_some(out)
}

fn dict_string(dict: &CFDictionary, key: &CFString) -> Option<String> {
    let value = dict_value(dict, key)?;
    if CFGetTypeID(Some(value)) != CFString::type_id() {
        return None;
    }
    // SAFETY: the type id check above proved this object is a `CFString`.
    let text = unsafe { &*std::ptr::from_ref(value).cast::<CFString>() };
    Some(text.to_string())
}

impl ThermalSource for MacThermal {
    fn state(&self) -> ThermalLevel {
        thermal_level(NSProcessInfo::processInfo().thermalState().0)
    }
}

/// `NSProcessInfoThermalState` raw values.
const fn thermal_level(raw: isize) -> ThermalLevel {
    match raw {
        0 => ThermalLevel::Nominal,
        1 => ThermalLevel::Fair,
        2 => ThermalLevel::Serious,
        3 => ThermalLevel::Critical,
        _ => ThermalLevel::Unknown,
    }
}

impl CpuSource for MacCpu {
    fn cpu_time(&self) -> Option<Duration> {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: `usage` is a writable `rusage`; `getrusage` fills it and
        // returns 0 on success.
        let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
        if status != 0 {
            return None;
        }
        // SAFETY: zero-initialised, and fully written on success.
        let usage = unsafe { usage.assume_init() };
        Some(timeval(usage.ru_utime)? + timeval(usage.ru_stime)?)
    }
}

fn timeval(value: libc::timeval) -> Option<Duration> {
    let seconds = u64::try_from(value.tv_sec).ok()?;
    let micros = u64::try_from(value.tv_usec).ok()?;
    Some(Duration::from_secs(seconds) + Duration::from_micros(micros))
}

impl ThreadQos for MacQos {
    fn set_current(&self, qos: QosClass) {
        let class = match qos {
            QosClass::Utility => libc::qos_class_t::QOS_CLASS_UTILITY,
            QosClass::Background => libc::qos_class_t::QOS_CLASS_BACKGROUND,
        };
        // SAFETY: sets the calling thread's own QoS; no pointers. A failure
        // (non-zero) leaves the thread at its default class: best effort,
        // and the permits still bound the work.
        let _ = unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
    }
}

/// The calling thread's `QoS` class, for tests.
#[cfg(test)]
fn current_qos() -> Option<libc::qos_class_t> {
    let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
    let mut priority = 0;
    // SAFETY: both out-pointers are live locals; the thread is our own.
    let status = unsafe {
        libc::pthread_get_qos_class_np(libc::pthread_self(), &raw mut class, &raw mut priority)
    };
    (status == 0).then_some(class)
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
        assert_ne!(MacThermal.state(), ThermalLevel::Unknown);
        let before = MacCpu.cpu_time().expect("cpu time");
        let mut spin = 0_u64;
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_millis(50) {
            spin = spin.wrapping_add(1);
        }
        assert!(spin > 0);
        assert!(MacCpu.cpu_time().expect("cpu time") > before);
    }

    #[test]
    fn thermal_states_map_and_unknown_is_unknown() {
        assert_eq!(thermal_level(0), ThermalLevel::Nominal);
        assert_eq!(thermal_level(1), ThermalLevel::Fair);
        assert_eq!(thermal_level(2), ThermalLevel::Serious);
        assert_eq!(thermal_level(3), ThermalLevel::Critical);
        assert_eq!(thermal_level(7), ThermalLevel::Unknown);
    }

    #[test]
    fn pool_threads_get_their_qos_class() {
        for (qos, want) in [
            (QosClass::Utility, libc::qos_class_t::QOS_CLASS_UTILITY),
            (QosClass::Background, libc::qos_class_t::QOS_CLASS_BACKGROUND),
        ] {
            let got = std::thread::spawn(move || {
                MacQos.set_current(qos);
                current_qos()
            })
            .join()
            .expect("join");
            assert_eq!(got.map(|class| class as u32), Some(want as u32));
        }
    }
}
