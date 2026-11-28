//! UTC timestamps as Unix milliseconds, read through a [`Clock`].

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// A source of UTC Unix time in milliseconds.
///
/// Time-dependent logic takes a `Clock` so tests can advance a [`TestClock`]
/// instead of sleeping.
pub trait Clock: Send + Sync {
    /// Returns the current UTC time as Unix milliseconds.
    fn now_ms(&self) -> i64;
}

/// The operating-system clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
            Err(earlier) => -i64::try_from(earlier.duration().as_millis()).unwrap_or(i64::MAX),
        }
    }
}

/// A clock tests move by hand.
#[derive(Debug)]
pub struct TestClock {
    now_ms: AtomicI64,
}

impl TestClock {
    /// Starts the clock at `start_ms` Unix milliseconds.
    pub const fn new(start_ms: i64) -> Self {
        Self { now_ms: AtomicI64::new(start_ms) }
    }

    /// Adds `delta_ms` to the clock. A negative delta moves backward.
    /// The value saturates at the `i64` bounds.
    pub fn advance(&self, delta_ms: i64) {
        let _ = self.now_ms.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            Some(current.saturating_add(delta_ms))
        });
    }

    /// Sets the clock to an absolute Unix millisecond value.
    pub fn set(&self, now_ms: i64) {
        self.now_ms.store(now_ms, Ordering::Relaxed);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::Relaxed)
    }
}

impl<T> Clock for std::sync::Arc<T>
where
    T: Clock + ?Sized,
{
    fn now_ms(&self) -> i64 {
        (**self).now_ms()
    }
}

/// Formats `unix_ms` as a UTC `YYYY-MM-DD` date.
///
/// Years outside `0000..=9999` still format, with a sign when negative.
pub fn format_utc_date(unix_ms: i64) -> String {
    let (year, month, day) = civil_date(unix_ms.div_euclid(86_400_000));
    format!("{year:04}-{month:02}-{day:02}")
}

/// Formats `unix_ms` as a UTC timestamp `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn format_utc_timestamp(unix_ms: i64) -> String {
    let date = format_utc_date(unix_ms);
    let millis_of_day = unix_ms.rem_euclid(86_400_000);
    let hours = millis_of_day / 3_600_000;
    let minutes = (millis_of_day % 3_600_000) / 60_000;
    let seconds = (millis_of_day % 60_000) / 1_000;
    let millis = millis_of_day % 1_000;
    format!("{date}T{hours:02}:{minutes:02}:{seconds:02}.{millis:03}Z")
}

/// Howard Hinnant's `civil_from_days`, with `days` counted from 1970-01-01.
fn civil_date(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z / 146_097 } else { (z - 146_096) / 146_097 };
    let doe = z - era * 146_097;
    if doe < 0 {
        return (1970, 1, 1);
    }
    let doe = doe as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clock_starts_and_advances() {
        let clock = TestClock::new(1_700_000_000_000);
        assert_eq!(clock.now_ms(), 1_700_000_000_000);
        clock.advance(1_500);
        assert_eq!(clock.now_ms(), 1_700_000_001_500);
        clock.advance(-500);
        assert_eq!(clock.now_ms(), 1_700_000_001_000);
        clock.set(10);
        assert_eq!(clock.now_ms(), 10);
    }

    #[test]
    fn test_clock_saturates() {
        let clock = TestClock::new(i64::MAX);
        clock.advance(1);
        assert_eq!(clock.now_ms(), i64::MAX);
        clock.set(i64::MIN);
        clock.advance(-1);
        assert_eq!(clock.now_ms(), i64::MIN);
    }

    #[test]
    fn utc_dates_match_known_instants() {
        assert_eq!(format_utc_date(0), "1970-01-01");
        assert_eq!(format_utc_date(86_400_000), "1970-01-02");
        assert_eq!(format_utc_date(-86_400_000), "1969-12-31");
        assert_eq!(format_utc_date(1_700_000_000_000), "2023-11-14");
        assert_eq!(format_utc_date(1_700_086_400_000), "2023-11-15");
        assert_eq!(format_utc_timestamp(1_700_000_000_000), "2023-11-14T22:13:20.000Z");
    }

    #[test]
    fn system_clock_is_in_a_plausible_range() {
        let now = SystemClock.now_ms();
        assert!(now > 1_577_836_800_000, "expected a time after 2020");
        assert!(now < 4_102_444_800_000, "expected a time before 2100");
    }
}
