//! The governor's CPU and thread-QoS sources on Windows (ADR 0024 inputs).
//!
//! - CPU time: `GetProcessTimes` (kernel plus user time, 100 ns units).
//! - QoS: `Background` threads get EcoQoS
//!   (`SetThreadInformation(ThreadPowerThrottling)`, execution speed
//!   throttled) and `THREAD_PRIORITY_LOWEST`; `Utility` threads get
//!   `THREAD_PRIORITY_BELOW_NORMAL`. Both are best effort.
//! - Power: the caller's (`aftersight_platform::power_source()`, which is
//!   `WindowsPower`).

use std::sync::Arc;
use std::time::Duration;

use aftersight_governor::{CpuSource, GovernorSources, PowerSource, QosClass, ThreadQos};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, SetThreadInformation, SetThreadPriority,
    ThreadPowerThrottling, THREAD_POWER_THROTTLING_CURRENT_VERSION,
    THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
    THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_LOWEST,
};

struct WinCpu;
struct WinQos;

/// Power (from `power`), CPU and thread QoS for the governor.
#[must_use]
pub fn governor_sources(power: Arc<dyn PowerSource>) -> GovernorSources {
    GovernorSources { power, cpu: Arc::new(WinCpu), qos: Arc::new(WinQos) }
}

fn hundred_ns(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

impl CpuSource for WinCpu {
    fn cpu_time(&self) -> Option<Duration> {
        let (mut created, mut exited, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        // SAFETY: the pseudo-handle of this process is always valid, and the
        // four out-pointers are live `FILETIME`s on this stack frame.
        unsafe {
            GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user)
        }
        .ok()?;
        let total = hundred_ns(kernel).checked_add(hundred_ns(user))?;
        Some(Duration::from_nanos(total.checked_mul(100)?))
    }
}

impl ThreadQos for WinQos {
    fn set_current(&self, qos: QosClass) {
        // SAFETY: the pseudo-handle of the calling thread is always valid.
        let thread = unsafe { GetCurrentThread() };
        let priority = match qos {
            QosClass::Utility => THREAD_PRIORITY_BELOW_NORMAL,
            QosClass::Background => THREAD_PRIORITY_LOWEST,
        };
        // SAFETY: `thread` is the current thread's pseudo-handle.
        let _ = unsafe { SetThreadPriority(thread, priority) };
        if qos == QosClass::Background {
            let state = THREAD_POWER_THROTTLING_STATE {
                Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
                StateMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            };
            // SAFETY: `state` is a live, correctly sized
            // `THREAD_POWER_THROTTLING_STATE` for `ThreadPowerThrottling`.
            let _ = unsafe {
                SetThreadInformation(
                    thread,
                    ThreadPowerThrottling,
                    std::ptr::from_ref(&state).cast(),
                    u32::try_from(size_of::<THREAD_POWER_THROTTLING_STATE>()).unwrap_or(0),
                )
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use aftersight_governor::{FixedInputs, QosClass};

    use super::governor_sources;

    #[test]
    fn cpu_time_moves_forward_and_qos_does_not_fail() {
        let sources = governor_sources(Arc::new(FixedInputs::default()));
        let before = sources.cpu.cpu_time().expect("cpu time");
        let mut spin = 0_u64;
        for i in 0..5_000_000_u64 {
            spin = spin.wrapping_add(i * i);
        }
        std::hint::black_box(spin);
        assert!(sources.cpu.cpu_time().expect("cpu time") >= before);
        std::thread::spawn(move || sources.qos.set_current(QosClass::Background)).join().unwrap();
    }
}
