//! URL redaction: drop userinfo and fragments, and blank query values that are
//! not on the harmless-key allowlist.

use aftersight_core::REDACTED;

/// Query keys whose values may stay. Anything else is replaced with `[REDACTED]`.
const ALLOWED_QUERY_KEYS: &[&str] = &[
    "count",
    "dir",
    "format",
    "height",
    "hl",
    "lang",
    "limit",
    "locale",
    "mode",
    "offset",
    "order",
    "p",
    "page",
    "per_page",
    "size",
    "sort",
    "start",
    "tab",
    "theme",
    "utm_campaign",
    "utm_content",
    "utm_medium",
    "utm_source",
    "utm_term",
    "view",
    "width",
];

/// Strips userinfo, the fragment, and query values whose keys are not allowlisted.
///
/// `https://user:secret@host/a?token=abc&page=2#frag` becomes
/// `https://host/a?token=[REDACTED]&page=2`. A malformed string is returned with
/// the same removals applied to whatever `://`, `@`, `?`, and `#` it contains.
pub fn scrub_url(url: &str) -> String {
    let without_fragment = url.split_once('#').map_or(url, |(head, _)| head);
    let (before_query, query) = without_fragment
        .split_once('?')
        .map_or((without_fragment, None), |(head, query)| (head, Some(query)));
    let mut out = String::with_capacity(url.len());
    out.push_str(&strip_userinfo(before_query));
    if let Some(query) = query {
        out.push('?');
        out.push_str(&scrub_query(query));
    }
    out
}

fn strip_userinfo(input: &str) -> String {
    let Some(scheme) = input.find("://") else {
        return input.to_string();
    };
    let auth_start = scheme + 3;
    let rest = &input[auth_start..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let auth = &rest[..auth_end];
    let Some(at) = auth.rfind('@') else {
        return input.to_string();
    };
    let mut out = String::with_capacity(input.len());
    out.push_str(&input[..auth_start]);
    out.push_str(&auth[at + 1..]);
    out.push_str(&rest[auth_end..]);
    out
}

fn scrub_query(query: &str) -> String {
    let mut out = String::new();
    for (index, part) in query.split('&').enumerate() {
        if index > 0 {
            out.push('&');
        }
        if part.is_empty() {
            continue;
        }
        if let Some((key, value)) = part.split_once('=') {
            out.push_str(key);
            out.push('=');
            if allowed(key) {
                out.push_str(value);
            } else {
                out.push_str(REDACTED);
            }
        } else if allowed(part) {
            out.push_str(part);
        } else {
            out.push_str(REDACTED);
        }
    }
    out
}

fn allowed(key: &str) -> bool {
    ALLOWED_QUERY_KEYS.iter().any(|item| key.eq_ignore_ascii_case(item))
}
