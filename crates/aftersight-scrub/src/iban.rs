//! IBAN detection. A candidate is kept only when the mod-97 check digit matches.

use crate::detect::Detector;
use crate::label::{Label, Span};
use crate::patterns::inside_marker;

/// Recognizes IBANs, including the spaced groups banks print.
pub struct IbanDetector;

impl Detector for IbanDetector {
    fn detect(&self, text: &str) -> Vec<Span> {
        iban_spans(text)
    }
}

pub(crate) fn iban_spans(text: &str) -> Vec<Span> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_alphabetic() || (index > 0 && is_iban_char(bytes[index - 1])) {
            index += 1;
            continue;
        }
        let start = index;
        let mut compact = String::new();
        let mut end = index;
        let mut too_long = false;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte.is_ascii_alphanumeric() {
                compact.push(byte.to_ascii_uppercase() as char);
                end = index + 1;
                index += 1;
                if compact.len() > 34 {
                    too_long = true;
                    break;
                }
            } else if byte == b' '
                && !compact.is_empty()
                && index + 1 < bytes.len()
                && bytes[index + 1].is_ascii_alphanumeric()
            {
                index += 1;
            } else {
                break;
            }
        }
        if too_long {
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b' ')
            {
                index += 1;
            }
            continue;
        }
        if (15..=34).contains(&compact.len())
            && iban_shape(&compact)
            && iban_check(&compact)
            && !inside_marker(text, start, end)
        {
            spans.push(Span { start, end, label: Label::Iban });
        }
        if end == start {
            index = start + 1;
        }
    }
    spans
}

fn is_iban_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
}

fn iban_shape(compact: &str) -> bool {
    let bytes = compact.as_bytes();
    bytes.len() >= 4
        && bytes[0].is_ascii_alphabetic()
        && bytes[1].is_ascii_alphabetic()
        && bytes[2].is_ascii_digit()
        && bytes[3].is_ascii_digit()
}

fn iban_check(compact: &str) -> bool {
    let rearranged = format!("{}{}", &compact[4..], &compact[..4]);
    let mut remainder = 0u32;
    for byte in rearranged.bytes() {
        let expanded = if byte.is_ascii_digit() {
            [byte - b'0', 255]
        } else {
            let value = byte - b'A' + 10;
            [value / 10, value % 10]
        };
        for digit in expanded {
            if digit == 255 {
                continue;
            }
            remainder = (remainder * 10 + u32::from(digit)) % 97;
        }
    }
    remainder == 1
}
