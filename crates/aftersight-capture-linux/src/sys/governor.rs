//! The governor's CPU and thread-priority sources on Linux (ADR 0024
//! inputs), the counterparts of the macOS and Windows ones.
//!
//! - CPU time: `clock_gettime(CLOCK_PROCESS_CPUTIME_ID)`, user plus system
//!   time of every thread of this process.
//! - Priority: `setpriority(PRIO_PROCESS, gettid(), nice)`, which on Linux
//!   applies to the calling thread only. `Utility` threads get nice 10,
//!   `Background` threads nice 19. An unprivileged process may always
//!   lower its own priority; raising it back is refused, which is why only
//!   the ML threads (which keep one class) are set. Best effort.
//! - Power: the caller's (`aftersight_platform::power_source()`, UPower
//!   and logind on Linux).

use std::sync::Arc;
use std::time::Duration;

use aftersight_governor::{CpuSource, GovernorSources, PowerSource, QosClass, ThreadQos};
use rustix::time::{clock_gettime, ClockId};

/// Process CPU time.
struct LinuxCpu;

/// Thread nice values.
struct LinuxQos;

/// The Linux sources with `power` for battery, power saver and thermal.
#[must_use]
pub fn governor_sources(power: Arc<dyn PowerSource>) -> GovernorSources {
    GovernorSources { power, cpu: Arc::new(LinuxCpu), qos: Arc::new(LinuxQos) }
}

impl CpuSource for LinuxCpu {
    fn cpu_time(&self) -> Option<Duration> {
        let spec = clock_gettime(ClockId::ProcessCPUTime);
        let secs = u64::try_from(spec.tv_sec).ok()?;
        let nanos = u32::try_from(spec.tv_nsec).ok()?;
        Some(Duration::new(secs, nanos))
    }
}

/// The nice value for each class.
const fn nice(qos: QosClass) -> i32 {
    match qos {
        QosClass::Utility => 10,
        QosClass::Background => 19,
    }
}

impl ThreadQos for LinuxQos {
    fn set_current(&self, qos: QosClass) {
        let thread = rustix::thread::gettid();
        if rustix::process::setpriority_process(Some(thread), nice(qos)).is_err() {
            tracing::debug!("the thread priority could not be lowered");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_time_grows_with_work() {
        let before = LinuxCpu.cpu_time().unwrap();
        let mut sum = 0_u64;
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(30) {
            sum = sum.wrapping_add(std::hint::black_box(1));
        }
        assert!(sum > 0);
        assert!(LinuxCpu.cpu_time().unwrap() > before);
    }

    #[test]
    fn a_background_thread_is_niced_and_others_are_not() {
        let niced = std::thread::spawn(|| {
            LinuxQos.set_current(QosClass::Background);
            rustix::process::getpriority_process(Some(rustix::thread::gettid())).unwrap()
        })
        .join()
        .unwrap();
        assert_eq!(niced, 19);
        let main = rustix::process::getpriority_process(Some(rustix::thread::gettid())).unwrap();
        assert!(main < 19, "only the calling thread changes");
    }
}
