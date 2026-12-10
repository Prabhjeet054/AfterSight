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
    Ok(SearchQuery {
        q: request.q,
        from: request.from,
        to: request.to,
        app: request.app,
        limit,
        cursor: request.cursor,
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
    fn shortcuts_use_the_daemon_rule() {
        assert!(shortcut("Alt+Super+P".into()).is_ok());
        assert!(shortcut(String::new()).is_ok());
        assert!(shortcut("Shift+P".into()).is_err());
        assert!(shortcut("Super+Alt+P".into()).is_err());
    }
}
