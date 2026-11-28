//! Shannon entropy for long mixed-charset tokens.
//!
//! Strict uses a lower threshold than standard, so more ambiguous tokens are removed.
//! UUIDs, hex digests, and snake_case identifiers are not entropy hits.

use aftersight_config::ScrubLevel;

use crate::detect::Detector;
use crate::label::{Label, Span};
use crate::patterns::inside_marker;

/// Minimum length of a token considered for the entropy check.
pub const MIN_ENTROPY_TOKEN_LEN: usize = 20;

/// Bits per character at [`ScrubLevel::Standard`].
pub const STANDARD_ENTROPY_THRESHOLD: f64 = 4.0;

/// Bits per character at [`ScrubLevel::Strict`]. Lower than standard.
pub const STRICT_ENTROPY_THRESHOLD: f64 = 3.5;

/// Flags tokens of at least [`MIN_ENTROPY_TOKEN_LEN`] characters.
pub struct EntropyDetector {
    threshold: f64,
    min_classes: u8,
}

impl EntropyDetector {
    /// Threshold and charset mix for `level`.
    pub const fn for_level(level: ScrubLevel) -> Self {
        match level {
            ScrubLevel::Standard => Self { threshold: STANDARD_ENTROPY_THRESHOLD, min_classes: 3 },
            ScrubLevel::Strict => Self { threshold: STRICT_ENTROPY_THRESHOLD, min_classes: 3 },
        }
    }

    /// Uses `threshold` bits per character and requires three charset classes.
    pub const fn with_threshold(threshold: f64) -> Self {
        Self { threshold, min_classes: 3 }
    }
}

impl Detector for EntropyDetector {
    fn detect(&self, text: &str) -> Vec<Span> {
        entropy_spans(text, self.threshold, self.min_classes)
    }
}

pub(crate) fn entropy_spans(text: &str, threshold: f64, min_classes: u8) -> Vec<Span> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if !is_token_byte(bytes[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_token_byte(bytes[index]) {
            index += 1;
        }
        let token = &text[start..index];
        if token.len() >= MIN_ENTROPY_TOKEN_LEN
            && !skip_token(token)
            && classes(token.as_bytes()) >= min_classes
            && has_letter_and_digit(token.as_bytes())
            && shannon(token.as_bytes()) >= threshold
            && !inside_marker(text, start, index)
        {
            spans.push(Span { start, end: index, label: Label::HighEntropy });
        }
    }
    spans
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'/' | b'+' | b'=')
}

fn skip_token(token: &str) -> bool {
    is_uuid(token) || is_hex(token) || token.bytes().filter(|byte| *byte == b'_').count() >= 2
}

fn is_hex(token: &str) -> bool {
    token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_uuid(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    let groups = [8usize, 4, 4, 4, 12];
    let mut index = 0;
    for (group, length) in groups.iter().enumerate() {
        if group > 0 {
            if bytes[index] != b'-' {
                return false;
            }
            index += 1;
        }
        for _ in 0..*length {
            if !bytes[index].is_ascii_hexdigit() {
                return false;
            }
            index += 1;
        }
    }
    index == bytes.len()
}

fn has_letter_and_digit(bytes: &[u8]) -> bool {
    let letter = bytes.iter().any(|byte| byte.is_ascii_alphabetic());
    let digit = bytes.iter().any(|byte| byte.is_ascii_digit());
    letter && digit
}

fn classes(bytes: &[u8]) -> u8 {
    let mut lower = false;
    let mut upper = false;
    let mut digit = false;
    let mut symbol = false;
    for byte in bytes {
        match byte {
            b'a'..=b'z' => lower = true,
            b'A'..=b'Z' => upper = true,
            b'0'..=b'9' => digit = true,
            _ => symbol = true,
        }
    }
    u8::from(lower) + u8::from(upper) + u8::from(digit) + u8::from(symbol)
}

fn shannon(bytes: &[u8]) -> f64 {
    if bytes.is_empty() {
        return 0.0;
    }
    let mut counts = [0u32; 256];
    for byte in bytes {
        counts[usize::from(*byte)] += 1;
    }
    let total = bytes.len() as f64;
    let mut entropy = 0.0;
    for count in counts {
        if count == 0 {
            continue;
        }
        let probability = f64::from(count) / total;
        entropy -= probability * probability.log2();
    }
    entropy
}
