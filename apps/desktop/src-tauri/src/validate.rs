//! Input checks for every command the webview can call.
//!
//! The webview is treated as untrusted: each value is checked here, before any
//! request reaches the daemon, against the same bounds the daemon enforces.
//! The daemon checks again; these checks keep malformed input off the socket
//! and give the UI a precise message.

use aftersight_api::{
    valid_shortcut, SearchQuery, MAX_APP, MAX_CURSOR, MAX_FORGET_MINUTES, MAX_LIMIT, MAX_QUERY,
};
use serde::Deserialize;

use crate::error::CommandError;

/// Longest pause a command may ask for, in minutes (one week, as the API).
pub const MAX_PAUSE_MINUTES: u32 = 10_080;
/// Most bundle ids the exclusion list may hold.
pub const MAX_EXCLUDED_APPS: usize = 512;
/// Longest bundle id accepted.
pub const MAX_BUNDLE_ID: usize = 255;
/// Most digits in a frame id (`i64::MAX` has 19).
const MAX_ID_DIGITS: usize = 19;

/// A search or timeline request as the webview sends it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    /// Full-text query. Empty lists the timeline.
    #[serde(default)]
    pub q: String,
    /// Bundle id filter.
    pub app: Option<String>,
    /// Inclusive lower bound, Unix milliseconds.
    pub from: Option<i64>,
    /// Inclusive upper bound, Unix milliseconds.
    pub to: Option<i64>,
    /// Page size.
    pub limit: Option<u32>,
    /// Opaque cursor from the previous page.
    pub cursor: Option<String>,
    /// `keyword`, `semantic`, or `hybrid`. Absent keeps the server default.
    #[serde(default)]
    pub mode: Option<String>,
    /// `screen`, `audio`, or `screen,audio`. Absent is screen only.
    #[serde(default)]
    pub sources: Option<String>,
}

/// Checks a search request and turns it into the client's query.
///
/// # Errors
///
/// [`CommandError::invalid`] naming the first field that is out of bounds.
pub fn search(request: SearchRequest) -> Result<SearchQuery, CommandError> {
    if request.q.len() > MAX_QUERY {
        return Err(CommandError::invalid("the search text is too long"));
    }
    if has_control(&request.q) {
        return Err(CommandError::invalid("the search text has control characters"));
    }
    if let Some(app) = &request.app {
        if app.is_empty() || app.len() > MAX_APP || !bundle_chars(app) {
            return Err(CommandError::invalid("the app filter is not a bundle id"));
        }
    }
    for bound in [request.from, request.to].into_iter().flatten() {
        if bound < 0 {
            return Err(CommandError::invalid("a time bound is negative"));
        }
    }
    if let (Some(from), Some(to)) = (request.from, request.to) {
        if from > to {
            return Err(CommandError::invalid("the start is after the end"));
        }
    }
    let max_limit = u32::try_from(MAX_LIMIT).unwrap_or(u32::MAX);
    let limit = request.limit.unwrap_or(50);
    if limit == 0 || limit > max_limit {
        return Err(CommandError::invalid("the page size is out of range"));
    }
    if let Some(cursor) = &request.cursor {
        let printable = cursor.bytes().all(|byte| byte.is_ascii_graphic());
        if cursor.is_empty() || cursor.len() > MAX_CURSOR || !printable {
            return Err(CommandError::invalid("the page cursor is malformed"));
        }
    }
    let mode = match request.mode.as_deref() {
        None => None,
        Some("keyword" | "semantic" | "hybrid") => request.mode,
        Some(_) => {
            return Err(CommandError::invalid(
                "the search mode is not keyword, semantic, or hybrid",
            ));
        }
    };
    let sources = match request.sources.as_deref() {
        None => None,
        Some("screen" | "audio" | "screen,audio") => request.sources,
        Some(_) => {
            return Err(CommandError::invalid("the search sources are not screen or audio"));
        }
    };
    Ok(SearchQuery {
        q: request.q,
        from: request.from,
        to: request.to,
        app: request.app,
        limit,
        cursor: request.cursor,
        mode,
        sources,
        speaker: None,
    })
}

/// A frame id from a command argument: positive.
///
/// # Errors
///
/// [`CommandError::invalid`] for zero or a negative id.
pub fn frame_id(id: i64) -> Result<i64, CommandError> {
    if id > 0 {
        Ok(id)
    } else {
        Err(CommandError::invalid("the frame id must be positive"))
    }
}

/// A frame id from a URL path segment: 1 to 19 ASCII digits, no sign, no
/// leading zero, positive, and within `i64`.
#[must_use]
pub fn frame_id_text(text: &str) -> Option<i64> {
    let digits = text.len();
    if digits == 0 || digits > MAX_ID_DIGITS || text.starts_with('0') {
        return None;
    }
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok().filter(|id| *id > 0)
}

/// Pause length: 1 minute to one week.
///
/// # Errors
///
/// [`CommandError::invalid`] outside that range.
pub fn pause_minutes(minutes: u32) -> Result<u32, CommandError> {
    if (1..=MAX_PAUSE_MINUTES).contains(&minutes) {
        Ok(minutes)
    } else {
        Err(CommandError::invalid("a pause lasts 1 minute to 7 days"))
    }
}

/// Forget window: 1 to 1440 minutes.
///
/// # Errors
///
/// [`CommandError::invalid`] outside that range.
pub fn forget_minutes(minutes: u32) -> Result<u32, CommandError> {
    if (1..=MAX_FORGET_MINUTES).contains(&minutes) {
        Ok(minutes)
    } else {
        Err(CommandError::invalid("forget covers 1 minute to 24 hours"))
    }
}

/// An exclusion list: at most 512 distinct bundle ids, each 1 to 255
/// characters of letters, digits, `.`, `-`, and `_`.
///
/// # Errors
///
/// [`CommandError::invalid`] for the first entry that fails.
pub fn excluded_apps(ids: Vec<String>) -> Result<Vec<String>, CommandError> {
    if ids.len() > MAX_EXCLUDED_APPS {
        return Err(CommandError::invalid("the exclusion list is too long"));
    }
    let mut seen = std::collections::BTreeSet::new();
    for id in &ids {
        if id.is_empty() || id.len() > MAX_BUNDLE_ID || !bundle_chars(id) {
            return Err(CommandError::invalid("an excluded app is not a bundle id"));
        }
        if !seen.insert(id.as_str()) {
            return Err(CommandError::invalid("an excluded app is listed twice"));
        }
    }
    Ok(ids)
}

/// A jurisdiction code from the picker: `US-CA`, `DE`. The daemon checks it
/// against `docs/LEGAL_AUDIO.md`; this refuses anything that is not a code.
///
/// # Errors
///
/// [`CommandError::invalid`] for anything else.
pub fn jurisdiction(code: String) -> Result<String, CommandError> {
    if code != "unset" && aftersight_api::valid_jurisdiction(&code) {
        Ok(code)
    } else {
        Err(CommandError::invalid("pick a jurisdiction from the list"))
    }
}

/// A pause shortcut in the daemon's canonical form, such as `Alt+Super+P`,
/// or empty for none.
///
/// # Errors
///
/// [`CommandError::invalid`] when the daemon would refuse it.
pub fn shortcut(text: String) -> Result<String, CommandError> {
    if valid_shortcut(&text) {
        Ok(text)
    } else {
        Err(CommandError::invalid("the shortcut must be empty or like Alt+Super+P"))
    }
}

/// Longest window a day index may cover: a day plus a daylight-saving hour,
/// with an hour of margin.
pub const MAX_DAY_SPAN_MS: i64 = 26 * 60 * 60 * 1_000;
/// Longest range "Forget" may cover in one call.
pub const MAX_FORGET_SPAN_MS: i64 = 24 * 60 * 60 * 1_000;
/// Most window-title patterns.
pub const MAX_TITLE_PATTERNS: usize = 256;
/// Longest window-title pattern.
pub const MAX_TITLE_PATTERN: usize = 256;

/// A day window for the timeline index: non-negative, ordered, at most 26 h.
///
/// # Errors
///
/// [`CommandError::invalid`] otherwise.
pub fn day_window(from: i64, to: i64) -> Result<(i64, i64), CommandError> {
    if from < 0 || to < 0 {
        return Err(CommandError::invalid("a time bound is negative"));
    }
    if from > to {
        return Err(CommandError::invalid("the start is after the end"));
    }
    if to - from > MAX_DAY_SPAN_MS {
        return Err(CommandError::invalid("a timeline window is at most one day"));
    }
    Ok((from, to))
}

/// A range to forget: non-negative, ordered, at most 24 h.
///
/// # Errors
///
/// [`CommandError::invalid`] otherwise.
pub fn forget_range(from: i64, to: i64) -> Result<(i64, i64), CommandError> {
    if from < 0 || to < 0 {
        return Err(CommandError::invalid("a time bound is negative"));
    }
    if from > to {
        return Err(CommandError::invalid("the start is after the end"));
    }
    if to - from > MAX_FORGET_SPAN_MS {
        return Err(CommandError::invalid("forget covers at most 24 hours at a time"));
    }
    Ok((from, to))
}

/// A token id: positive.
///
/// # Errors
///
/// [`CommandError::invalid`] for zero or a negative id.
pub fn token_id(id: i64) -> Result<i64, CommandError> {
    if id > 0 {
        Ok(id)
    } else {
        Err(CommandError::invalid("the token id must be positive"))
    }
}

/// Window-title patterns: at most 256 distinct patterns of 1 to 256
/// characters, no control characters.
///
/// # Errors
///
/// [`CommandError::invalid`] for the first pattern that fails.
pub fn title_patterns(patterns: Vec<String>) -> Result<Vec<String>, CommandError> {
    if patterns.len() > MAX_TITLE_PATTERNS {
        return Err(CommandError::invalid("there are too many window-title patterns"));
    }
    let mut seen = std::collections::BTreeSet::new();
    for pattern in &patterns {
        let chars = pattern.chars().count();
        if chars == 0 || chars > MAX_TITLE_PATTERN || has_control(pattern) {
            return Err(CommandError::invalid(
                "a window-title pattern is empty, too long, or has control characters",
            ));
        }
        if !seen.insert(pattern.as_str()) {
            return Err(CommandError::invalid("a window-title pattern is listed twice"));
        }
    }
    Ok(patterns)
}

/// Days to keep: 1 to 3650.
///
/// # Errors
///
/// [`CommandError::invalid`] outside that range.
pub fn keep_days(days: u32) -> Result<u32, CommandError> {
    if (1..=3_650).contains(&days) {
        Ok(days)
    } else {
        Err(CommandError::invalid("history is kept 1 to 3650 days"))
    }
}

/// Storage cap: 1 to 100000 GB.
///
/// # Errors
///
/// [`CommandError::invalid`] outside that range.
pub fn storage_cap(gigabytes: u32) -> Result<u32, CommandError> {
    if (1..=100_000).contains(&gigabytes) {
        Ok(gigabytes)
    } else {
        Err(CommandError::invalid("the storage cap is 1 to 100000 GB"))
    }
}

/// The "Delete all data" phrase, exactly.
///
/// # Errors
///
/// [`CommandError::invalid`] for anything else.
pub fn delete_phrase(phrase: &str) -> Result<(), CommandError> {
    if phrase == aftersight_api::DELETE_ALL_PHRASE {
        Ok(())
    } else {
        Err(CommandError::invalid("type `delete all data` to confirm"))
    }
}

/// Longest version string `install_update` accepts.
pub const MAX_VERSION: usize = 64;

/// The version the user chose to install, as semver.
///
/// # Errors
///
/// [`CommandError::invalid`] when it is empty, longer than 64 bytes, or not
/// semver.
pub fn update_version(text: &str) -> Result<semver::Version, CommandError> {
    if text.is_empty() || text.len() > MAX_VERSION || has_control(text) {
        return Err(CommandError::invalid("the version is 1 to 64 characters"));
    }
    semver::Version::parse(text).map_err(|_| CommandError::invalid("the version is not semver"))
}

fn bundle_chars(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::{
        excluded_apps, forget_minutes, frame_id, frame_id_text, pause_minutes, search, shortcut,
        SearchRequest,
    };

    fn request() -> SearchRequest {
        SearchRequest {
            q: String::new(),
            app: None,
            from: None,
            to: None,
            limit: None,
            cursor: None,
            mode: None,
            sources: None,
        }
    }

    #[test]
    fn frame_ids_in_urls_are_plain_positive_digits() {
        assert_eq!(frame_id_text("1"), Some(1));
        assert_eq!(frame_id_text("9223372036854775807"), Some(i64::MAX));
        for bad in [
            "",
            "0",
            "007",
            "-1",
            "+1",
            "1.0",
            "1e3",
            " 1",
            "1/",
            "9223372036854775808",
            "12345678901234567890",
            "١",
            "%31",
        ] {
            assert_eq!(frame_id_text(bad), None, "{bad:?}");
        }
        assert!(frame_id(0).is_err());
        assert!(frame_id(-5).is_err());
        assert_eq!(frame_id(7).ok(), Some(7));
    }

    #[test]
    fn search_bounds_match_the_api() {
        let query = search(request()).expect("defaults");
        assert_eq!(query.limit, 50);
        let long = SearchRequest { q: "a".repeat(513), ..request() };
        assert!(search(long).is_err());
        let control = SearchRequest { q: "a\u{0}b".into(), ..request() };
        assert!(search(control).is_err());
        let reversed = SearchRequest { from: Some(2), to: Some(1), ..request() };
        assert!(search(reversed).is_err());
        let negative = SearchRequest { from: Some(-1), ..request() };
        assert!(search(negative).is_err());
        for limit in [0, 201] {
            assert!(search(SearchRequest { limit: Some(limit), ..request() }).is_err());
        }
        assert!(search(SearchRequest { limit: Some(200), ..request() }).is_ok());
        let app = SearchRequest { app: Some("com.apple.Safari; rm".into()), ..request() };
        assert!(search(app).is_err());
        let cursor = SearchRequest { cursor: Some("a b".into()), ..request() };
        assert!(search(cursor).is_err());
    }

    #[test]
    fn minutes_are_bounded() {
        assert!(pause_minutes(0).is_err());
        assert!(pause_minutes(10_081).is_err());
        assert_eq!(pause_minutes(15).ok(), Some(15));
        assert!(forget_minutes(0).is_err());
        assert!(forget_minutes(1_441).is_err());
        assert_eq!(forget_minutes(15).ok(), Some(15));
    }

    #[test]
    fn exclusions_are_distinct_bundle_ids() {
        assert!(excluded_apps(vec!["com.1password.1password".into()]).is_ok());
        assert!(excluded_apps(vec![String::new()]).is_err());
        assert!(excluded_apps(vec!["a b".into()]).is_err());
        assert!(excluded_apps(vec!["x".repeat(256)]).is_err());
        assert!(excluded_apps(vec!["a".into(), "a".into()]).is_err());
        assert!(excluded_apps((0..513).map(|i| format!("a{i}")).collect()).is_err());
        assert!(excluded_apps(Vec::new()).is_ok());
    }

    #[test]
    fn day_and_forget_windows_are_bounded() {
        use super::{day_window, forget_range, MAX_DAY_SPAN_MS, MAX_FORGET_SPAN_MS};
        assert!(day_window(0, MAX_DAY_SPAN_MS).is_ok());
        assert!(day_window(0, MAX_DAY_SPAN_MS + 1).is_err());
        assert!(day_window(-1, 5).is_err());
        assert!(day_window(5, 4).is_err());
        assert!(forget_range(60_000, 119_999).is_ok());
        assert!(forget_range(0, MAX_FORGET_SPAN_MS + 1).is_err());
        assert!(forget_range(2, 1).is_err());
    }

    #[test]
    fn privacy_values_are_bounded() {
        use super::{delete_phrase, keep_days, storage_cap, title_patterns, token_id};
        assert!(title_patterns(vec!["*Private*".into(), "Bank — *".into()]).is_ok());
        assert!(title_patterns(vec![String::new()]).is_err());
        assert!(title_patterns(vec!["a\nb".into()]).is_err());
        assert!(title_patterns(vec!["x".repeat(257)]).is_err());
        assert!(title_patterns(vec!["a".into(), "a".into()]).is_err());
        assert!(title_patterns((0..257).map(|i| format!("p{i}")).collect()).is_err());
        assert!(keep_days(0).is_err() && keep_days(3_651).is_err() && keep_days(30).is_ok());
        assert!(
            storage_cap(0).is_err() && storage_cap(100_001).is_err() && storage_cap(20).is_ok()
        );
        assert!(token_id(0).is_err() && token_id(3).is_ok());
        assert!(delete_phrase("delete all data").is_ok());
        assert!(delete_phrase("Delete all data").is_err());
        assert!(delete_phrase("delete all data ").is_err());
    }

    #[test]
    fn jurisdictions_are_codes() {
        assert!(super::jurisdiction("US-CA".into()).is_ok());
        assert!(super::jurisdiction("DE".into()).is_ok());
        for bad in ["unset", "us-ca", "US-CA'--", "", "USA-CALIFORNIA"] {
            assert!(super::jurisdiction(bad.into()).is_err(), "{bad}");
        }
    }

    #[test]
    fn shortcuts_use_the_daemon_rule() {
        assert!(shortcut("Alt+Super+P".into()).is_ok());
        assert!(shortcut(String::new()).is_ok());
        assert!(shortcut("Shift+P".into()).is_err());
        assert!(shortcut("Super+Alt+P".into()).is_err());
    }
}
