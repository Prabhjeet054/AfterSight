//! Readers for the ML governor: this process's CPU time (`getrusage`) and
//! thread `QoS` (`pthread_set_qos_class_self_np`). Power and thermal moved to
//! `aftersight-platform` in P2-04. Neither can show a permission prompt, and
//! neither reads captured content.

use std::sync::Arc;
use std::time::Duration;

use aftersight_governor::{CpuSource, GovernorSources, QosClass, ThreadQos};

/// This process's CPU time.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacCpu;

/// Thread `QoS` classes.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacQos;

/// The three readers, for `Governor::new`: power and thermal from
/// `aftersight-platform`, CPU time and `QoS` from here.
#[must_use]
pub fn governor_sources() -> GovernorSources {
    GovernorSources {
        power: aftersight_platform::power_source(),
        cpu: Arc::new(MacCpu),
        qos: Arc::new(MacQos),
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
