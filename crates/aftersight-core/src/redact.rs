//! Log redaction. `aftersight-scrub` implements [`Redactor`] and is installed
//! with [`crate::TracingConfig::with_redactor`]. [`StubRedactor`] stays the
//! default so this crate does not depend on the scrubber.

use std::sync::LazyLock;

use regex::Regex;

use crate::sensitive::REDACTED;

/// Field names whose values are replaced entirely, before the scrubber runs.
pub const REDACTED_FIELDS: &[&str] =
    &["window_title", "url", "text", "token", "key", "password", "secret", "path_under_home"];

/// Returns whether `name` is on the log-field denylist.
pub fn is_redacted_field(name: &str) -> bool {
    REDACTED_FIELDS.iter().any(|denied| name.eq_ignore_ascii_case(denied))
}

/// Turns a log-field value into text that is safe to write.
///
/// Implementations must not return the secret material they removed.
pub trait Redactor: Send + Sync {
    /// Returns `value` with secret-shaped substrings replaced.
    fn scrub_log_field(&self, value: &str) -> String;
}

/// A small pattern set used until `aftersight-scrub` supplies the real scrubber.
///
/// This is not a complete detector. It covers a few high-signal shapes so the
/// tracing layer has somewhere to call.
#[derive(Clone, Copy, Debug, Default)]
pub struct StubRedactor;

impl Redactor for StubRedactor {
    fn scrub_log_field(&self, value: &str) -> String {
        static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
            // These literals are fixed and covered by unit tests. `Regex::new`
            // fails only if one of them is not a valid expression.
            [
                // Provider API keys: OpenAI (`sk-proj-`, `sk-svcacct-`),
                // Anthropic (`sk-ant-`), Stripe-style live and test keys.
                r"sk-(?:live|test|proj|ant|svcacct|admin)[-_][A-Za-z0-9_-]{8,}",
                r"sk_(?:live|test)_[A-Za-z0-9]{8,}",
                r"(?:AKIA|ASIA)[A-Z2-7]{16}",
                r"-----BEGIN (?:RSA |OPENSSH |EC )?PRIVATE KEY-----",
            ]
            .into_iter()
            .map(|pattern| Regex::new(pattern).expect("static scrub pattern"))
            .collect()
        });

        if !PATTERNS.iter().any(|pattern| pattern.is_match(value)) {
            return value.to_string();
        }
        let mut scrubbed = value.to_string();
        for pattern in PATTERNS.iter() {
            if pattern.is_match(&scrubbed) {
                scrubbed = pattern.replace_all(&scrubbed, REDACTED).into_owned();
            }
        }
        scrubbed
    }
}

/// Redacts a field. Denylisted names are replaced wholesale.
pub fn redact_field(name: &str, value: &str, redactor: &dyn Redactor) -> String {
    if is_redacted_field(name) {
        REDACTED.to_string()
    } else {
        redactor.scrub_log_field(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_replaces_high_signal_secrets() {
        let redactor = StubRedactor;
        let key = "sk-live-1234567890abcdef";
        let scrubbed = redactor.scrub_log_field(&format!("user saw {key}"));
        assert_eq!(scrubbed, format!("user saw {REDACTED}"));
        assert!(!scrubbed.contains(key));

        let aws = concat!("AKIA", "W3K7M2N4P5R6S7TV");
        let scrubbed = redactor.scrub_log_field(aws);
        assert_eq!(scrubbed, REDACTED);

        let pem = concat!("-----BEGIN ", "PRIVATE KEY-----");
        assert_eq!(redactor.scrub_log_field(pem), REDACTED);
    }

    #[test]
    fn denylist_replaces_the_whole_value() {
        let title = "Chase Bank";
        let scrubbed = redact_field("window_title", title, &StubRedactor);
        assert_eq!(scrubbed, REDACTED);
        assert!(!scrubbed.contains(title));
        assert!(is_redacted_field("Token"));
        assert!(!is_redacted_field("keyboard"));
    }

    #[test]
    fn ordinary_words_pass_through() {
        let redactor = StubRedactor;
        assert_eq!(redactor.scrub_log_field("capture started"), "capture started");
    }

    /// TP2-13 item 5: cloud provider key shapes never survive a panic
    /// message (split literals: no whole key-shaped string in the source).
    #[test]
    fn stub_replaces_cloud_provider_keys() {
        for key in [
            concat!("sk-", "ant-", "api03-Qx8vN3kR7tW2yX5bC9dF1gH4jK6mL0pQ2sT4-uV6_wX8"),
            concat!("sk-", "proj-", "Qx8vN3kR7tW2yX5bC9dF1gH4jK6m_L0pQ2-sT4"),
            concat!("sk-", "svcacct-", "Qx8vN3kR7tW2yX5bC9dF1gH4"),
            concat!("sk_", "live_", "51CnryQx8vN3kR7tW2yX5bC9"),
        ] {
            let scrubbed = StubRedactor.scrub_log_field(&format!("request with {key} failed"));
            assert_eq!(scrubbed, format!("request with {REDACTED} failed"), "{key}");
        }
    }
}
