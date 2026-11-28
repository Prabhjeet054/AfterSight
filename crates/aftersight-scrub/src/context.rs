//! Context cues. A keyword followed by a value redacts the value, not the keyword.
//!
//! `password`, `passcode`, `secret`, `pin`, `2fa`, and `verification code` are the
//! cues from the scrubber contract. `code is 482913` is an OTP. Assignment form
//! (`:` or `=`) is enough for passwords and API keys. Prose such as "the secret of
//! the plan" has no value separator and is left alone.

use crate::detect::Detector;
use crate::label::{Label, Span};
use crate::patterns::inside_marker;

/// Finds values that follow a secret cue on the same line.
pub struct ContextDetector;

impl Detector for ContextDetector {
    fn detect(&self, text: &str) -> Vec<Span> {
        context_spans(text)
    }
}

#[derive(Clone, Copy)]
enum CueKind {
    Password,
    Secret,
    Otp,
    ApiKey,
}

#[derive(Clone, Copy)]
struct Cue {
    needle: &'static str,
    kind: CueKind,
}

const CUES: &[Cue] = &[
    Cue { needle: "verification code", kind: CueKind::Otp },
    Cue { needle: "one-time code", kind: CueKind::Otp },
    Cue { needle: "one time password", kind: CueKind::Otp },
    Cue { needle: "client_secret", kind: CueKind::ApiKey },
    Cue { needle: "access_token", kind: CueKind::ApiKey },
    Cue { needle: "secret_key", kind: CueKind::ApiKey },
    Cue { needle: "api_key", kind: CueKind::ApiKey },
    Cue { needle: "api-key", kind: CueKind::ApiKey },
    Cue { needle: "apikey", kind: CueKind::ApiKey },
    Cue { needle: "passcode", kind: CueKind::Password },
    Cue { needle: "password", kind: CueKind::Password },
    Cue { needle: "passwd", kind: CueKind::Password },
    Cue { needle: "secret", kind: CueKind::Secret },
    Cue { needle: "2fa", kind: CueKind::Otp },
    Cue { needle: "otp", kind: CueKind::Otp },
    Cue { needle: "pin", kind: CueKind::Otp },
    Cue { needle: "pwd", kind: CueKind::Password },
    Cue { needle: "code", kind: CueKind::Otp },
];

pub(crate) fn context_spans(text: &str) -> Vec<Span> {
    let lower = text.to_ascii_lowercase();
    let mut spans = Vec::new();
    let mut offset = 0;
    for line in lower.split_inclusive('\n') {
        scan_line(text, &lower, offset, line.trim_end_matches(['\n', '\r']).len(), &mut spans);
        offset += line.len();
    }
    spans
}

fn scan_line(text: &str, lower: &str, offset: usize, length: usize, spans: &mut Vec<Span>) {
    let line = &lower[offset..offset + length];
    let mut from = 0;
    while from < line.len() {
        let Some((start, end, cue)) = next_cue(line, from) else {
            break;
        };
        // `[REDACTED:PASSWORD]` contains the cue `password`. A second pass must
        // not treat the label as a new cue and redact the rest of the line.
        if inside_marker(text, offset + start, offset + end) {
            from = end;
            continue;
        }
        let absolute = offset + end;
        if let Some((value_start, value_end, via)) = read_value(text, absolute) {
            let value = text.get(value_start..value_end).unwrap_or("");
            if !value.is_empty()
                && acceptable(cue.kind, via, value)
                && !inside_marker(text, value_start, value_end)
            {
                spans.push(Span {
                    start: value_start,
                    end: value_end,
                    label: label_for(cue.kind, value),
                });
                from = value_end.saturating_sub(offset);
                continue;
            }
        }
        from = end;
    }
}

fn next_cue(line: &str, from: usize) -> Option<(usize, usize, Cue)> {
    let mut best: Option<(usize, usize, Cue)> = None;
    for cue in CUES {
        let mut search = from;
        let found = loop {
            let Some(relative) = line[search..].find(cue.needle) else {
                break None;
            };
            let start = search + relative;
            let end = start + cue.needle.len();
            if bounded(line, start, end) {
                break Some((start, end));
            }
            search = start + 1;
        };
        let Some((start, end)) = found else {
            continue;
        };
        let replace = match best {
            None => true,
            Some((best_start, best_end, _)) => {
                start < best_start || (start == best_start && end > best_end)
            }
        };
        if replace {
            best = Some((start, end, *cue));
        }
    }
    best
}

fn bounded(text: &str, start: usize, end: usize) -> bool {
    (start == 0 || !is_ident(text.as_bytes()[start - 1]))
        && (end == text.len() || !is_ident(text.as_bytes()[end]))
}

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

#[derive(Clone, Copy)]
enum Via {
    Assign,
    Is,
    Next,
}

fn read_value(text: &str, mut index: usize) -> Option<(usize, usize, Via)> {
    index = skip_spaces(text, index);
    let bytes = text.as_bytes();
    if index >= bytes.len() || bytes[index] == b'\n' || bytes[index] == b'\r' {
        return None;
    }
    if bytes[index] == b':' || bytes[index] == b'=' {
        index = skip_spaces(text, index + 1);
        let (start, end) = read_token(text, index)?;
        return Some((start, end, Via::Assign));
    }
    if starts_with_word(text, index, "is") {
        let after = skip_spaces(text, index + 2);
        let (start, end) = read_token(text, after)?;
        return Some((start, end, Via::Is));
    }
    let (start, end) = read_token(text, index)?;
    Some((start, end, Via::Next))
}

fn starts_with_word(text: &str, index: usize, word: &str) -> bool {
    let Some(slice) = text.get(index..index + word.len()) else {
        return false;
    };
    slice.eq_ignore_ascii_case(word) && bounded(text, index, index + word.len())
}

fn skip_spaces(text: &str, mut index: usize) -> usize {
    let bytes = text.as_bytes();
    while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
        index += 1;
    }
    index
}

fn read_token(text: &str, start: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    if bytes[start] == b'"' || bytes[start] == b'\'' {
        let quote = bytes[start];
        let mut index = start + 1;
        while index < bytes.len() && bytes[index] != quote {
            index += 1;
        }
        if index >= bytes.len() || index == start + 1 {
            return None;
        }
        return Some((start + 1, index));
    }
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte < 128 {
            if byte.is_ascii_whitespace() {
                break;
            }
            index += 1;
        } else {
            let character = text.get(index..)?.chars().next()?;
            if character.is_whitespace() {
                break;
            }
            index += character.len_utf8();
        }
    }
    while index > start
        && matches!(bytes[index - 1], b'.' | b',' | b';' | b')' | b']' | b'}' | b'!')
    {
        index -= 1;
    }
    if index == start {
        None
    } else {
        Some((start, index))
    }
}

fn acceptable(kind: CueKind, via: Via, value: &str) -> bool {
    if is_marker(value) || is_stopword(value) {
        return false;
    }
    let digits = value.bytes().all(|byte| byte.is_ascii_digit());
    match kind {
        CueKind::ApiKey => matches!(via, Via::Assign) && value.len() >= 4,
        CueKind::Secret => match via {
            Via::Assign => value.len() >= 4 || digits,
            Via::Is => digits && (4..=8).contains(&value.len()),
            Via::Next => false,
        },
        CueKind::Otp => digits && (4..=8).contains(&value.len()),
        CueKind::Password => match via {
            Via::Assign => true,
            Via::Is => value.chars().count() >= 4,
            Via::Next => strong(value),
        },
    }
}

fn label_for(kind: CueKind, value: &str) -> Label {
    let digits = value.bytes().all(|byte| byte.is_ascii_digit()) && (4..=8).contains(&value.len());
    match kind {
        CueKind::ApiKey => Label::ApiKey,
        CueKind::Otp => Label::OtpCode,
        CueKind::Password | CueKind::Secret if digits => Label::OtpCode,
        CueKind::Password | CueKind::Secret => Label::Password,
    }
}

fn strong(value: &str) -> bool {
    let length = value.chars().count();
    let digit = value.bytes().any(|byte| byte.is_ascii_digit());
    let symbol = value.bytes().any(|byte| !byte.is_ascii_alphanumeric());
    let upper = value.bytes().any(|byte| byte.is_ascii_uppercase());
    let lower = value.bytes().any(|byte| byte.is_ascii_lowercase());
    (digit && length >= 4) || (symbol && length >= 6) || (upper && lower && length >= 8)
}

fn is_marker(value: &str) -> bool {
    // Trailing punctuation, including `]`, is stripped before this check.
    value.starts_with("[REDACTED:")
}

#[cfg(test)]
pub(crate) fn stopwords_are_sorted() -> bool {
    STOPWORDS.windows(2).all(|pair| pair[0] < pair[1])
}

fn is_stopword(value: &str) -> bool {
    if !value.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    STOPWORDS.binary_search(&lower.as_str()).is_ok()
}

const STOPWORDS: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "all",
    "also",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "before",
    "below",
    "both",
    "but",
    "by",
    "can",
    "complete",
    "could",
    "did",
    "disabled",
    "do",
    "does",
    "each",
    "empty",
    "enabled",
    "few",
    "for",
    "found",
    "from",
    "good",
    "here",
    "hidden",
    "how",
    "if",
    "in",
    "incorrect",
    "into",
    "is",
    "it",
    "just",
    "later",
    "lost",
    "missing",
    "more",
    "most",
    "my",
    "new",
    "next",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "old",
    "on",
    "only",
    "or",
    "our",
    "over",
    "please",
    "previous",
    "problem",
    "ready",
    "required",
    "settings",
    "should",
    "shown",
    "so",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "then",
    "there",
    "they",
    "this",
    "to",
    "too",
    "try",
    "unknown",
    "valid",
    "very",
    "was",
    "we",
    "what",
    "when",
    "where",
    "which",
    "who",
    "why",
    "will",
    "with",
    "would",
    "you",
    "your",
];
