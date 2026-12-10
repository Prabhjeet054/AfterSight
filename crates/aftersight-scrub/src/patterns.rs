//! Vendor keys, JWTs, emails, phones, SSNs, bearers, and connection strings.
//!
//! The expressions are compiled once into a [`regex::RegexSet`].

use std::sync::LazyLock;

use regex::{Regex, RegexSet};

use crate::detect::Detector;
use crate::label::{Label, Span};

/// High-signal shapes. The set is built once and reused for every call.
pub struct PatternDetector;

impl Detector for PatternDetector {
    fn detect(&self, text: &str) -> Vec<Span> {
        pattern_spans(text)
    }
}

struct Compiled {
    set: RegexSet,
    regexes: Vec<Regex>,
    labels: Vec<Label>,
}

pub(crate) fn pattern_spans(text: &str) -> Vec<Span> {
    if text.is_empty() {
        return Vec::new();
    }
    let compiled = compiled();
    let mut spans = Vec::new();
    for index in compiled.set.matches(text) {
        let label = compiled.labels[index];
        for found in compiled.regexes[index].find_iter(text) {
            let (start, end) = trim_punctuation(text, found.start(), found.end());
            if start < end
                && accept(label, text.get(start..end).unwrap_or(""))
                && !inside_marker(text, start, end)
            {
                spans.push(Span { start, end, label });
            }
        }
    }
    spans
}

pub(crate) fn warm_up() {
    let _ = compiled();
}

fn compiled() -> &'static Compiled {
    static COMPILED: LazyLock<Compiled> = LazyLock::new(|| {
        // These literals are fixed. `Regex::new` fails only if one of them is
        // not a valid expression, which the pattern unit test covers.
        let compiled = RAWS
            .iter()
            .map(|(pattern, _)| Regex::new(pattern).expect("static scrub pattern"))
            .collect();
        let set =
            RegexSet::new(RAWS.iter().map(|(pattern, _)| *pattern)).expect("static scrub set");
        let labels = RAWS.iter().map(|(_, label)| *label).collect();
        Compiled { set, regexes: compiled, labels }
    });
    &COMPILED
}

const RAWS: &[(&str, Label)] = &[
    (r"(?-u)\bsk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{16,}", Label::OpenAiKey),
    (r"(?-u)\bsk-(?:live|test)-[A-Za-z0-9]{8,}", Label::OpenAiKey),
    (r"(?-u)\bsk-[A-Za-z0-9]{32,}", Label::OpenAiKey),
    (r"(?-u)\bsk-ant-[A-Za-z0-9_-]{16,}", Label::AnthropicKey),
    (r"(?-u)\b(?:AKIA|ASIA)[A-Z2-7]{16}\b", Label::AwsKey),
    (r"(?-u)\bAIza[0-9A-Za-z_-]{35}\b", Label::GcpKey),
    (r"(?-u)\bgithub_pat_[A-Za-z0-9_]{20,}", Label::GitHubToken),
    (r"(?-u)\bgh[pousr]_[A-Za-z0-9]{20,}", Label::GitHubToken),
    (r"(?-u)\bxox[baprs]-[A-Za-z0-9-]{10,}", Label::SlackToken),
    (r"(?-u)\b(?:sk|rk|pk)_(?:live|test)_[A-Za-z0-9]{10,}", Label::StripeKey),
    (r"(?-u)\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}", Label::Jwt),
    (r"(?i-u)\bbearer\s+[A-Za-z0-9._~+/-]{12,}={0,2}", Label::GenericBearer),
    (r"(?i)\b[a-z][a-z0-9+.-]{1,32}://[^\s/@:]+:[^\s/@]+@[^\s]+", Label::ConnectionString),
    (r"(?i-u)\b[a-z0-9._%+-]{1,64}@[a-z0-9.-]{1,255}\.[a-z]{2,24}", Label::Email),
    (r"(?-u)\b\d{3}-\d{2}-\d{4}\b", Label::Ssn),
    (
        r"(?-u)(?:\+\d{1,3}(?:[\s.\-]\d{2,4}){2,4}|\+\d{10,15}\b|\(\d{3}\)\s*\d{3}[\s.\-]\d{4}|\b\d{3}[\s.\-]\d{3}[\s.\-]\d{4}\b)",
        Label::Phone,
    ),
];

fn accept(label: Label, matched: &str) -> bool {
    if label != Label::Ssn {
        return true;
    }
    let bytes = matched.as_bytes();
    if bytes.len() != 11 {
        return false;
    }
    let area = &matched[..3];
    let group = &matched[4..6];
    let serial = &matched[7..];
    area != "000" && area != "666" && !area.starts_with('9') && group != "00" && serial != "0000"
}

fn trim_punctuation(text: &str, start: usize, mut end: usize) -> (usize, usize) {
    let bytes = text.as_bytes();
    while end > start
        && matches!(bytes[end - 1], b'.' | b',' | b';' | b')' | b']' | b'}' | b'!' | b'"' | b'\'')
    {
        end -= 1;
    }
    (start, end)
}

pub(crate) fn inside_marker(text: &str, start: usize, end: usize) -> bool {
    let Some(open) = text[..start].rfind("[REDACTED:") else {
        return false;
    };
    match text[open..].find(']') {
        Some(relative) => open + relative >= end,
        None => false,
    }
}
