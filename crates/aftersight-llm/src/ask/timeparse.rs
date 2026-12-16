//! Time phrases in a question, parsed without a model (Prompt 20).
//!
//! English only, case-insensitive, whole words. The phrases found are
//! removed from the search text (so "yesterday" is not searched for as a
//! word) but stay in the question the model sees. A meeting phrase ("in the
//! Acme call") is reported, and its words stay in the search text: they are
//! likely to be in the transcript.
//!
//! Days are the user's local days, from the UTC offset the caller supplies
//! at the time of asking. A range that crosses a daylight-saving change is
//! off by that change's hour at one end; no time zone database is used.
//!
//! Ranges are half-open, `[from, to)`, in Unix milliseconds, and never end
//! after now.

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
/// One day in milliseconds.
pub const DAY_MS: i64 = 24 * HOUR;
/// The largest UTC offset accepted, in minutes (UTC+14:00).
pub const MAX_UTC_OFFSET_MINUTES: i32 = 14 * 60;

/// A half-open time range, Unix milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeRange {
    /// Inclusive start.
    pub from: i64,
    /// Exclusive end.
    pub to: i64,
}

impl TimeRange {
    /// Both ranges at once, or `None` when they do not overlap.
    #[must_use]
    pub fn intersect(self, other: Self) -> Option<Self> {
        let range = Self { from: self.from.max(other.from), to: self.to.min(other.to) };
        (range.from < range.to).then_some(range)
    }
}

/// When the question is asked, and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeContext {
    /// Now, Unix milliseconds.
    pub now_ms: i64,
    /// The user's UTC offset in minutes (UTC-8 is -480), clamped to ±14 h.
    pub utc_offset_minutes: i32,
}

impl TimeContext {
    fn offset_ms(self) -> i64 {
        i64::from(self.utc_offset_minutes.clamp(-MAX_UTC_OFFSET_MINUTES, MAX_UTC_OFFSET_MINUTES))
            * MINUTE
    }

    /// The local day number (days since 1970-01-01, local) of `ms`.
    fn day_of(self, ms: i64) -> i64 {
        (ms + self.offset_ms()).div_euclid(DAY_MS)
    }

    /// Unix milliseconds of local midnight starting day `day`.
    fn day_start(self, day: i64) -> i64 {
        day * DAY_MS - self.offset_ms()
    }

    fn today(self) -> i64 {
        self.day_of(self.now_ms)
    }

    /// `[from, to)` cut at now; `None` when it starts in the future.
    fn upto_now(self, from: i64, to: i64) -> Option<TimeRange> {
        let to = to.min(self.now_ms.saturating_add(1));
        (from < to).then_some(TimeRange { from, to })
    }

    fn days(self, first: i64, count: i64) -> Option<TimeRange> {
        self.upto_now(self.day_start(first), self.day_start(first + count))
    }

    fn rolling(self, length: i64) -> Option<TimeRange> {
        self.upto_now(self.now_ms.saturating_sub(length), i64::MAX)
    }
}

/// What the parser found. [`Debug`] leaves out the text.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedQuestion {
    /// The time the question is about.
    pub range: Option<TimeRange>,
    /// A meeting named in the question ("Acme" in "in the Acme call").
    pub meeting: Option<String>,
    /// The question without its time phrases, for the search.
    pub search_text: String,
    /// The kinds of phrase found, for tests and diagnostics.
    pub phrases: Vec<&'static str>,
}

impl std::fmt::Debug for ParsedQuestion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ParsedQuestion")
            .field("range", &self.range)
            .field("meeting", &self.meeting.is_some())
            .field("phrases", &self.phrases)
            .finish_non_exhaustive()
    }
}

struct Word<'a> {
    lower: String,
    start: usize,
    end: usize,
    text: &'a str,
}

fn words(question: &str) -> Vec<Word<'_>> {
    let chars: Vec<(usize, char)> = question.char_indices().collect();
    let mut out = Vec::new();
    let mut start = None;
    for (position, &(index, ch)) in chars.iter().enumerate() {
        let next_alnum = chars.get(position + 1).is_some_and(|(_, next)| next.is_alphanumeric());
        // "monday.com" and "v1.2" are one word; a sentence's full stop is not.
        let part = ch.is_alphanumeric()
            || ch == '\''
            || (matches!(ch, ':' | '.' | '-') && start.is_some() && next_alnum);
        match (part, start) {
            (true, None) => start = Some(index),
            (false, Some(begin)) => {
                push_word(&mut out, question, begin, index);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(begin) = start {
        push_word(&mut out, question, begin, question.len());
    }
    out
}

fn push_word<'a>(out: &mut Vec<Word<'a>>, question: &'a str, start: usize, end: usize) {
    let text = &question[start..end];
    out.push(Word { lower: text.to_lowercase(), start, end, text });
}

const PREPOSITIONS: &[&str] =
    &["in", "on", "during", "from", "over", "for", "since", "at", "within", "the", "of"];
const MEETING_NOUNS: &[&str] =
    &["call", "meeting", "standup", "stand-up", "sync", "interview", "demo", "1:1", "huddle"];
const WEEKDAYS: [&str; 7] =
    ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];

fn number(word: &str) -> Option<i64> {
    const NAMES: [&str; 12] = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
        "twelve",
    ];
    if word == "a" || word == "an" {
        return Some(1);
    }
    if let Some(index) = NAMES.iter().position(|name| *name == word) {
        return i64::try_from(index).ok().map(|index| index + 1);
    }
    word.parse::<i64>().ok().filter(|value| (1..=999).contains(value))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Year,
}

fn unit(word: &str) -> Option<Unit> {
    Some(match word.strip_suffix('s').unwrap_or(word) {
        "minute" | "min" => Unit::Minute,
        "hour" | "hr" => Unit::Hour,
        "day" => Unit::Day,
        "week" => Unit::Week,
        "month" => Unit::Month,
        "year" => Unit::Year,
        _ => return None,
    })
}

const fn unit_ms(unit: Unit) -> i64 {
    match unit {
        Unit::Minute => MINUTE,
        Unit::Hour => HOUR,
        Unit::Day => DAY_MS,
        Unit::Week => 7 * DAY_MS,
        Unit::Month => 30 * DAY_MS,
        Unit::Year => 365 * DAY_MS,
    }
}

/// A match: words consumed from the start index, the kind, the range.
type Found = (usize, &'static str, Option<TimeRange>);

/// Parses `question` at `context`.
#[must_use]
pub fn parse_question(question: &str, context: TimeContext) -> ParsedQuestion {
    let words = words(question);
    let lower: Vec<&str> = words.iter().map(|word| word.lower.as_str()).collect();
    let mut range: Option<TimeRange> = None;
    let mut phrases = Vec::new();
    let mut removed: Vec<(usize, usize)> = Vec::new();
    let mut index = 0;
    while index < words.len() {
        let Some((consumed, kind, found)) = time_phrase(&lower[index..], context) else {
            index += 1;
            continue;
        };
        phrases.push(kind);
        if let Some(found) = found {
            range = Some(match range {
                None => found,
                Some(earlier) => earlier.intersect(found).unwrap_or(found),
            });
        }
        // Take up to two prepositions before the phrase with it ("in the
        // last 3 days").
        let mut first = index;
        while first > 0
            && index - first < 2
            && PREPOSITIONS.contains(&lower[first - 1])
            && !removed.iter().any(|&(_, end)| end > words[first - 1].start)
        {
            first -= 1;
        }
        removed.push((words[first].start, words[index + consumed - 1].end));
        index += consumed;
    }
    let meeting = meeting_phrase(&words, &lower);
    if meeting.is_some() {
        phrases.push("meeting");
    }
    let mut search_text = String::with_capacity(question.len());
    let mut at = 0;
    for (start, end) in &removed {
        search_text.push_str(&question[at..*start]);
        search_text.push(' ');
        at = *end;
    }
    search_text.push_str(&question[at..]);
    let search_text = search_text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|ch: char| ch.is_whitespace() || ch == ',')
        .to_owned();
    ParsedQuestion { range, meeting, search_text, phrases }
}

/// A time phrase starting at `words[0]`.
fn time_phrase(words: &[&str], context: TimeContext) -> Option<Found> {
    let at = |index: usize| words.get(index).copied().unwrap_or("");
    let today = context.today();
    let part_of_day = |day: i64, part: &str| -> Option<Option<TimeRange>> {
        let (from, to) = match part {
            "morning" => (0, 12),
            "afternoon" => (12, 18),
            "evening" | "night" => (18, 24),
            _ => return None,
        };
        let start = context.day_start(day);
        Some(context.upto_now(start + from * HOUR, start + to * HOUR))
    };
    match (at(0), at(1), at(2)) {
        ("day", "before", "yesterday") => return Some((3, "day", context.days(today - 2, 1))),
        ("yesterday", part, _) => {
            if let Some(found) = part_of_day(today - 1, part) {
                return Some((2, "part_of_day", found));
            }
            return Some((1, "day", context.days(today - 1, 1)));
        }
        ("earlier", "today", _) => return Some((2, "day", context.days(today, 1))),
        ("today", _, _) => return Some((1, "day", context.days(today, 1))),
        ("tonight", _, _) => return Some((1, "part_of_day", part_of_day(today, "evening")?)),
        ("this", part @ ("morning" | "afternoon" | "evening"), _) => {
            return Some((2, "part_of_day", part_of_day(today, part)?));
        }
        ("last", "night", _) => {
            let start = context.day_start(today - 1);
            return Some((
                2,
                "part_of_day",
                context.upto_now(start + 18 * HOUR, start + 30 * HOUR),
            ));
        }
        _ => {}
    }
    if let Some(found) = calendar(words, context) {
        return Some(found);
    }
    if let Some(found) = rolling(words, context) {
        return Some(found);
    }
    if let Some(found) = ago(words, context) {
        return Some(found);
    }
    weekday(words, context)
}

/// "this|last week|month|year": calendar periods.
fn calendar(words: &[&str], context: TimeContext) -> Option<Found> {
    let which = match words.first().copied()? {
        "this" | "current" => 0,
        "last" | "previous" => 1,
        _ => return None,
    };
    let today = context.today();
    let (from, to) = match words.get(1).copied()? {
        "week" => {
            let monday = today - (today + 3).rem_euclid(7);
            (monday - 7 * which, monday - 7 * which + 7)
        }
        "month" => {
            let (year, month, _) = civil_from_days(today);
            let (year, month) = if which == 1 {
                if month == 1 {
                    (year - 1, 12)
                } else {
                    (year, month - 1)
                }
            } else {
                (year, month)
            };
            let next = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
            (days_from_civil(year, month, 1), days_from_civil(next.0, next.1, 1))
        }
        "year" => {
            let (year, _, _) = civil_from_days(today);
            let year = year - which;
            (days_from_civil(year, 1, 1), days_from_civil(year + 1, 1, 1))
        }
        _ => return None,
    };
    Some((2, "calendar", context.days(from, to - from)))
}

/// "last|past N units" and "past day|week|month|year": up to now.
fn rolling(words: &[&str], context: TimeContext) -> Option<Found> {
    if !matches!(words.first().copied()?, "last" | "past" | "previous") {
        return None;
    }
    let second = words.get(1).copied()?;
    if let (Some(count), Some(unit)) = (number(second), words.get(2).copied().and_then(unit)) {
        if second == "a" || second == "an" {
            return None;
        }
        let length = count.saturating_mul(unit_ms(unit));
        return Some((3, "rolling", context.rolling(length)));
    }
    // "last week" is the calendar week (above); "past week" is the last 7
    // days. "last hour" and "past day" are rolling either way.
    let unit = unit(second)?;
    if words[0] == "last" && matches!(unit, Unit::Week | Unit::Month | Unit::Year) {
        return None;
    }
    Some((2, "rolling", context.rolling(unit_ms(unit))))
}

/// "N units ago": the day (or week, month) it lands in.
fn ago(words: &[&str], context: TimeContext) -> Option<Found> {
    let count = number(words.first().copied()?)?;
    let unit = unit(words.get(1).copied()?)?;
    if words.get(2).copied()? != "ago" {
        return None;
    }
    let today = context.today();
    let found = match unit {
        Unit::Minute | Unit::Hour => {
            let at = context.now_ms - count.saturating_mul(unit_ms(unit));
            context.upto_now(at - unit_ms(unit), at + unit_ms(unit))
        }
        Unit::Day => context.days(today - count, 1),
        Unit::Week => {
            let day = today - 7 * count;
            context.days(day - (day + 3).rem_euclid(7), 7)
        }
        Unit::Month => {
            let (year, month, _) = civil_from_days(today);
            let total = year * 12 + i64::from(month) - 1 - count;
            let (year, month) =
                (total.div_euclid(12), u32::try_from(total.rem_euclid(12)).ok()? + 1);
            let next = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
            let from = days_from_civil(year, month, 1);
            context.days(from, days_from_civil(next.0, next.1, 1) - from)
        }
        Unit::Year => {
            let (year, _, _) = civil_from_days(today);
            let from = days_from_civil(year - count, 1, 1);
            context.days(from, days_from_civil(year - count + 1, 1, 1) - from)
        }
    };
    Some((3, "ago", found))
}

/// "monday", "last monday", "this monday", "on monday": the most recent
/// such day before today ("this" allows today).
fn weekday(words: &[&str], context: TimeContext) -> Option<Found> {
    let (modifier, name, consumed) = match words.first().copied()? {
        word @ ("last" | "this" | "past") => (word, words.get(1).copied()?, 2),
        word => ("", word, 1),
    };
    let target = i64::try_from(WEEKDAYS.iter().position(|day| *day == name)?).ok()?;
    let today = context.today();
    let current = (today + 3).rem_euclid(7);
    let mut back = (current - target).rem_euclid(7);
    if back == 0 && modifier != "this" {
        back = 7;
    }
    Some((consumed, "weekday", context.days(today - back, 1)))
}

/// "in the Acme call", "during our weekly sync", "the design review
/// meeting": the words between the article and the meeting noun.
fn meeting_phrase(words: &[Word<'_>], lower: &[&str]) -> Option<String> {
    let noun = lower.iter().position(|word| MEETING_NOUNS.contains(word))?;
    let article = lower[..noun].iter().rposition(|word| matches!(*word, "the" | "my" | "our"))?;
    let between = &words[article + 1..noun];
    if between.is_empty() || between.len() > 4 {
        return None;
    }
    let skip = ["last", "this", "yesterday's", "today's", "weekly", "daily"];
    let name: Vec<&str> = between
        .iter()
        .filter(|word| !skip.contains(&word.lower.as_str()))
        .map(|word| word.text)
        .collect();
    (!name.is_empty()).then(|| name.join(" "))
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to a date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    // Both are in range by construction: 1..=12 and 1..=31.
    (year, u32::try_from(month).unwrap_or(1), u32::try_from(day).unwrap_or(1))
}

/// Howard Hinnant's `days_from_civil`.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let month = i64::from(month);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `ms` as local ISO 8601 with its offset, `2026-12-15T14:03:05-08:00`.
#[must_use]
pub fn format_local(ms: i64, utc_offset_minutes: i32) -> String {
    let context = TimeContext { now_ms: ms, utc_offset_minutes };
    let offset = context.offset_ms();
    let local = ms + offset;
    let (year, month, day) = civil_from_days(local.div_euclid(DAY_MS));
    let of_day = local.rem_euclid(DAY_MS);
    let sign = if offset < 0 { '-' } else { '+' };
    let offset_minutes = offset.abs() / MINUTE;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}",
        of_day / HOUR,
        (of_day % HOUR) / MINUTE,
        (of_day % MINUTE) / 1_000,
        offset_minutes / 60,
        offset_minutes % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wednesday 2026-12-16 15:30 at UTC-8 (23:30 UTC).
    const NOW: i64 = 1_797_463_800_000;
    const PST: i32 = -480;

    fn at(question: &str) -> ParsedQuestion {
        parse_question(question, TimeContext { now_ms: NOW, utc_offset_minutes: PST })
    }

    fn local(text: &str) -> i64 {
        // "YYYY-MM-DDTHH:MM" at UTC-8.
        let year: i64 = text[0..4].parse().expect("year");
        let month: u32 = text[5..7].parse().expect("month");
        let day: u32 = text[8..10].parse().expect("day");
        let hour: i64 = text[11..13].parse().expect("hour");
        let minute: i64 = text[14..16].parse().expect("minute");
        days_from_civil(year, month, day) * DAY_MS + hour * HOUR + minute * MINUTE + 8 * HOUR
    }

    #[allow(clippy::unnecessary_wraps)] // Compared with parsed `Option`s.
    fn range(from: &str, to: &str) -> Option<TimeRange> {
        Some(TimeRange { from: local(from), to: local(to) })
    }

    const END: i64 = NOW + 1;

    #[test]
    fn the_test_clock_is_wednesday_afternoon_in_california() {
        assert_eq!(format_local(NOW, PST), "2026-12-16T15:30:00-08:00");
        assert_eq!(format_local(NOW, 0), "2026-12-16T23:30:00+00:00");
        assert_eq!(format_local(NOW, 330), "2026-12-17T05:00:00+05:30");
        assert_eq!(
            (TimeContext { now_ms: NOW, utc_offset_minutes: PST }.today() + 3).rem_euclid(7),
            2
        );
    }

    #[test]
    fn days_and_parts_of_days() {
        let cases: &[(&str, Option<TimeRange>)] = &[
            ("what did I read yesterday?", range("2026-12-15T00:00", "2026-12-16T00:00")),
            ("what was open today", Some(TimeRange { from: local("2026-12-16T00:00"), to: END })),
            ("earlier today", Some(TimeRange { from: local("2026-12-16T00:00"), to: END })),
            ("this morning", range("2026-12-16T00:00", "2026-12-16T12:00")),
            ("this afternoon", Some(TimeRange { from: local("2026-12-16T12:00"), to: END })),
            ("this evening", None),
            ("yesterday afternoon", range("2026-12-15T12:00", "2026-12-15T18:00")),
            ("last night", range("2026-12-15T18:00", "2026-12-16T06:00")),
            ("the day before yesterday", range("2026-12-14T00:00", "2026-12-15T00:00")),
        ];
        for (question, expected) in cases {
            assert_eq!(at(question).range, *expected, "{question}");
        }
    }

    #[test]
    fn calendar_and_rolling_periods() {
        let cases: &[(&str, Option<TimeRange>)] = &[
            ("last week", range("2026-12-07T00:00", "2026-12-14T00:00")),
            ("this week", Some(TimeRange { from: local("2026-12-14T00:00"), to: END })),
            ("last month", range("2026-11-01T00:00", "2026-12-01T00:00")),
            ("this month", Some(TimeRange { from: local("2026-12-01T00:00"), to: END })),
            ("last year", range("2025-01-01T00:00", "2026-01-01T00:00")),
            ("in the past week", Some(TimeRange { from: NOW - 7 * DAY_MS, to: END })),
            ("in the last 3 days", Some(TimeRange { from: NOW - 3 * DAY_MS, to: END })),
            ("over the past two hours", Some(TimeRange { from: NOW - 2 * HOUR, to: END })),
            ("last hour", Some(TimeRange { from: NOW - HOUR, to: END })),
            ("3 days ago", range("2026-12-13T00:00", "2026-12-14T00:00")),
            ("a week ago", range("2026-12-07T00:00", "2026-12-14T00:00")),
            ("two months ago", range("2026-10-01T00:00", "2026-11-01T00:00")),
        ];
        for (question, expected) in cases {
            assert_eq!(at(question).range, *expected, "{question}");
        }
    }

    #[test]
    fn weekdays_are_the_most_recent_one_before_today() {
        assert_eq!(at("on monday").range, range("2026-12-14T00:00", "2026-12-15T00:00"));
        assert_eq!(at("last Tuesday").range, range("2026-12-15T00:00", "2026-12-16T00:00"));
        // Today is Wednesday: "Wednesday" is last week's, "this Wednesday" today.
        assert_eq!(at("Wednesday").range, range("2026-12-09T00:00", "2026-12-10T00:00"));
        assert_eq!(
            at("this wednesday").range,
            Some(TimeRange { from: local("2026-12-16T00:00"), to: END })
        );
        assert_eq!(at("friday").range, range("2026-12-11T00:00", "2026-12-12T00:00"));
    }

    #[test]
    fn time_phrases_leave_the_search_text_and_meetings_do_not() {
        let parsed = at("What did we decide in the Acme call yesterday?");
        assert_eq!(parsed.range, range("2026-12-15T00:00", "2026-12-16T00:00"));
        assert_eq!(parsed.meeting.as_deref(), Some("Acme"));
        assert_eq!(parsed.search_text, "What did we decide in the Acme call ?");
        assert_eq!(parsed.phrases, ["day", "meeting"]);

        let parsed = at("pricing numbers in the last 3 days from the budget sheet");
        assert_eq!(parsed.search_text, "pricing numbers from the budget sheet");
        assert_eq!(at("during our weekly design sync").meeting.as_deref(), Some("design"));
        assert_eq!(at("in my 1:1 with Sam").meeting, None, "no name before the noun");
        assert_eq!(
            at("the Acme Corp roadmap meeting").meeting.as_deref(),
            Some("Acme Corp roadmap")
        );
    }

    #[test]
    fn plain_questions_have_no_range() {
        for question in [
            "where is the deploy script",
            "last",
            "the week of",
            "a day in the life",
            "monday.com invoice",
            "past",
            "999999 days ago",
        ] {
            let parsed = at(question);
            assert_eq!(parsed.range, None, "{question}");
        }
        assert_eq!(at("where is the deploy script").search_text, "where is the deploy script");
    }

    #[test]
    fn two_phrases_intersect() {
        let parsed = at("this week on monday");
        assert_eq!(parsed.range, range("2026-12-14T00:00", "2026-12-15T00:00"));
    }

    #[test]
    fn offsets_are_clamped_and_east_of_utc_works() {
        let ist = parse_question("yesterday", TimeContext { now_ms: NOW, utc_offset_minutes: 330 });
        // 05:00 on the 17th in India: yesterday is the 16th there.
        let from = days_from_civil(2026, 12, 16) * DAY_MS - 330 * MINUTE;
        assert_eq!(ist.range, Some(TimeRange { from, to: from + DAY_MS }));
        let wild = parse_question("today", TimeContext { now_ms: NOW, utc_offset_minutes: 99_999 });
        assert!(wild.range.is_some());
    }

    #[test]
    fn civil_dates_round_trip() {
        for days in [-1_000_000, -1, 0, 1, 59, 60, 20_438, 1_000_000] {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(days_from_civil(year, month, day), days);
        }
        assert_eq!(civil_from_days(20_803), (2026, 12, 16));
    }
}
