//! Payment-card numbers. A hit at standard level must pass the Luhn check.

use aftersight_config::ScrubLevel;

use crate::detect::Detector;
use crate::label::{Label, Span};
use crate::patterns::inside_marker;

/// Recognizes 13 to 19 digit card numbers, with optional spaces or dashes.
pub struct CardDetector {
    require_luhn: bool,
}

impl CardDetector {
    /// Standard keeps Luhn failures. Strict also removes card-shaped failures.
    pub const fn for_level(level: ScrubLevel) -> Self {
        Self { require_luhn: matches!(level, ScrubLevel::Standard) }
    }
}

impl Detector for CardDetector {
    fn detect(&self, text: &str) -> Vec<Span> {
        card_spans(text, self.require_luhn)
    }
}

pub(crate) fn card_spans(text: &str, require_luhn: bool) -> Vec<Span> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() || (index > 0 && bytes[index - 1].is_ascii_digit()) {
            index += 1;
            continue;
        }
        let start = index;
        let mut digits = Vec::new();
        let mut grouped = false;
        let mut last_digit = index;
        let mut broken = false;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte.is_ascii_digit() {
                digits.push(byte);
                last_digit = index;
                index += 1;
                if digits.len() > 19 {
                    broken = true;
                    break;
                }
            } else if (byte == b' ' || byte == b'-')
                && index + 1 < bytes.len()
                && bytes[index + 1].is_ascii_digit()
            {
                grouped = true;
                index += 1;
            } else {
                break;
            }
        }
        if broken {
            while index < bytes.len()
                && (bytes[index].is_ascii_digit() || bytes[index] == b' ' || bytes[index] == b'-')
            {
                index += 1;
            }
            continue;
        }
        let end = last_digit + 1;
        let followed = end < bytes.len() && bytes[end].is_ascii_digit();
        if !followed
            && keep_card(&digits, grouped, require_luhn)
            && !inside_marker(text, start, end)
        {
            spans.push(Span { start, end, label: Label::CreditCard });
        }
        index = end;
    }
    spans
}

pub(crate) fn keep_card(digits: &[u8], grouped: bool, require_luhn: bool) -> bool {
    let count = digits.len();
    if !(13..=19).contains(&count) || distinct_digits(digits) < 2 {
        return false;
    }
    let valid = luhn(digits);
    if require_luhn {
        return valid;
    }
    if valid {
        return true;
    }
    let prefix = matches!(digits[0], b'3' | b'4' | b'5' | b'6');
    prefix && (grouped || count == 15 || count == 16)
}

fn distinct_digits(digits: &[u8]) -> usize {
    let mut seen = [false; 10];
    for digit in digits {
        seen[usize::from(digit - b'0')] = true;
    }
    seen.into_iter().filter(|present| *present).count()
}

fn luhn(digits: &[u8]) -> bool {
    let mut sum = 0u32;
    let mut alternate = false;
    for digit in digits.iter().rev() {
        let mut value = u32::from(digit - b'0');
        if alternate {
            value *= 2;
            if value > 9 {
                value -= 9;
            }
        }
        sum += value;
        alternate = !alternate;
    }
    sum.is_multiple_of(10)
}
