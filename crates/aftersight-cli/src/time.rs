//! Durations like `15m` and timestamps like `2026-12-10T09:30:00Z`, without a
//! time-zone database. Times are printed in UTC.

use aftersight_core::{Clock, SystemClock};

const SECOND: i64 = 1_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// Longest duration accepted anywhere: ten years.
const MAX_DURATION: i64 = 3_650 * DAY;

/// Current Unix milliseconds.
#[must_use]
pub fn now_ms() -> i64 {
    SystemClock.now_ms()
}

/// `30s`, `15m`, `2h`, `7d`, `1w` to milliseconds. Positive and at most ten years.
pub fn parse_duration(text: &str) -> Result<i64, String> {
    let text = text.trim();
    let split = text.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let unit_ms = match unit {
        "s" => SECOND,
        "m" => MINUTE,
        "h" => HOUR,
        "d" => DAY,
        "w" => 7 * DAY,
        _ => {
            return Err(format!(
                "`{text}` is not a duration; use a number and s, m, h, d, or w, such as 15m"
            ))
        }
    };
    let count: i64 =
        digits.parse().map_err(|_| format!("`{text}` is not a duration such as 15m"))?;
    let total = count.checked_mul(unit_ms).filter(|ms| (1..=MAX_DURATION).contains(ms));
    total.ok_or_else(|| format!("`{text}` must be more than zero and at most 3650d"))
}

/// Whole minutes for `forget --last`: 1 to 1440, a multiple of one minute.
pub fn parse_minutes(text: &str) -> Result<u32, String> {
    let ms = parse_duration(text)?;
    if ms % MINUTE != 0 {
        return Err(format!("`{text}` is not a whole number of minutes"));
    }
    let minutes = ms / MINUTE;
    let max = i64::from(aftersight_api::MAX_FORGET_MINUTES);
    if minutes > max {
        return Err(format!("`{text}` is longer than {max} minutes (24h)"));
    }
    u32::try_from(minutes).map_err(|_| format!("`{text}` is too long"))
}

/// `now`, `<duration> ago`, RFC 3339 (`2026-12-10T09:30:00Z`, `...+05:30`), or Unix milliseconds.
pub fn parse_timestamp(text: &str) -> Result<i64, String> {
    parse_timestamp_at(text, now_ms())
}

pub fn parse_timestamp_at(text: &str, now: i64) -> Result<i64, String> {
    let text = text.trim();
    if text == "now" {
        return Ok(now);
    }
    if let Some(span) = text.strip_suffix(" ago").or_else(|| text.strip_suffix("-ago")) {
        return Ok(now - parse_duration(span)?);
    }
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        return text.parse().map_err(|_| format!("`{text}` is out of range"));
    }
    parse_rfc3339(text).ok_or_else(|| {
        format!(
            "`{text}` is not a time; use RFC 3339 (2026-12-10T09:30:00Z), Unix milliseconds, \
             `now`, or `2h ago`"
        )
    })
}

fn parse_rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    if !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    let year = number(&text[0..4])?;
    let month = number(&text[5..7])?;
    let day = number(&text[8..10])?;
    let hour = number(&text[11..13])?;
    let minute = number(&text[14..16])?;
    let second = number(&text[17..19])?;
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut rest = &text[19..];
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(fraction.len());
        if digits == 0 {
            return None;
        }
        let padded: String = fraction[..digits].chars().chain("000".chars()).take(3).collect();
        millis = number(&padded)?;
        rest = &fraction[digits..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ if rest.len() == 6 && rest.as_bytes()[3] == b':' => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let (hours, minutes) = (number(&rest[1..3])?, number(&rest[4..6])?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            sign * (hours * HOUR + minutes * MINUTE)
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    Some(days * DAY + hour * HOUR + minute * MINUTE + second * SECOND + millis - offset)
}

fn number(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

const fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

const fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

/// `2026-12-10T09:30:01Z`.
#[must_use]
pub fn format_utc(ms: i64) -> String {
    let days = ms.div_euclid(DAY);
    let rem = ms.rem_euclid(DAY);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / HOUR,
        rem % HOUR / MINUTE,
        rem % MINUTE / SECOND
    )
}

/// `4s`, `3m 12s`, `2h 5m`, `3d 4h`.
#[must_use]
pub fn format_age(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < MINUTE {
        format!("{}s", ms / SECOND)
    } else if ms < HOUR {
        format!("{}m {}s", ms / MINUTE, ms % MINUTE / SECOND)
    } else if ms < DAY {
        format!("{}h {}m", ms / HOUR, ms % HOUR / MINUTE)
    } else {
        format!("{}d {}h", ms / DAY, ms % DAY / HOUR)
    }
}

#[cfg(test)]
mod tests {
    use super::{format_age, format_utc, parse_duration, parse_minutes, parse_timestamp_at};

    #[test]
    fn durations_parse_with_units_and_bounds() {
        assert_eq!(parse_duration("15m"), Ok(900_000));
        assert_eq!(parse_duration("2h"), Ok(7_200_000));
        assert_eq!(parse_duration("1w"), Ok(604_800_000));
        for bad in ["", "15", "m", "0m", "-5m", "1.5h", "15 m", "3651d", "99999999999999999999s"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_minutes("15m"), Ok(15));
        assert_eq!(parse_minutes("24h"), Ok(1_440));
        assert!(parse_minutes("25h").is_err());
        assert!(parse_minutes("90s").is_err());
    }

    #[test]
    fn timestamps_round_trip_through_utc() {
        let now = 1_765_359_000_000;
        assert_eq!(parse_timestamp_at("now", now), Ok(now));
        assert_eq!(parse_timestamp_at("2h ago", now), Ok(now - 7_200_000));
        assert_eq!(parse_timestamp_at("1765359000000", now), Ok(1_765_359_000_000));
        assert_eq!(parse_timestamp_at("1970-01-01T00:00:00Z", now), Ok(0));
        assert_eq!(parse_timestamp_at("2000-02-29T12:00:00.5Z", now), Ok(951_825_600_500));
        assert_eq!(
            parse_timestamp_at("2026-12-10T15:00:00+05:30", now),
            parse_timestamp_at("2026-12-10T09:30:00Z", now)
        );
        for bad in [
            "2026-02-30T00:00:00Z",
            "2026-12-10T24:00:00Z",
            "2026-12-10",
            "2026-12-10T09:30:00",
            "yesterday",
        ] {
            assert!(parse_timestamp_at(bad, now).is_err(), "{bad}");
        }
        for ms in [0, 951_825_600_000, 1_765_359_001_000, 4_102_444_800_000, -86_400_000] {
            assert_eq!(parse_timestamp_at(&format_utc(ms), now), Ok(ms), "{ms}");
        }
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_age(192_000), "3m 12s");
        assert_eq!(format_age(-5), "0s");
    }
}
