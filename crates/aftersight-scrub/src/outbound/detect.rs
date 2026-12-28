//! The outbound detector set (ADR 0047): what may be fine to keep on this
//! device but must not reach a cloud provider. Runs only on outbound text,
//! after every Phase 0/1 detector at [`crate::ScrubLevel::Strict`].
//!
//! - postal addresses: US/UK-style street lines, "PO Box", German street
//!   names, UK postcodes, US "ST 12345" state and ZIP;
//! - national ids: UK NINO, Canadian SIN (Luhn), Indian Aadhaar and PAN,
//!   Spanish DNI (check letter), French NIR, US SSN written with spaces;
//! - IPv4 and IPv6 addresses;
//! - host names on non-public suffixes (`*.local`, `*.internal`, `*.corp`,
//!   `*.lan`, `*.home.arpa`, `*.intranet`, `*.localdomain`, `*.private`);
//! - file paths in a user's home directory (`/Users/<name>/...`,
//!   `/home/<name>/...`, `C:\Users\<name>\...`);
//! - the user's block list, matched case-insensitively.

use std::net::Ipv6Addr;
use std::sync::LazyLock;

use regex::Regex;

use crate::label::{Label, Span};
use crate::patterns::inside_marker;

struct Compiled {
    rules: Vec<(Regex, Label)>,
    ipv6: Regex,
}

fn compiled() -> &'static Compiled {
    static COMPILED: LazyLock<Compiled> = LazyLock::new(|| {
        let rules = RAWS
            .iter()
            .map(|(pattern, label)| (Regex::new(pattern).expect("static outbound pattern"), *label))
            .collect();
        let ipv6 =
            Regex::new(r"(?i-u)[0-9a-f:]*:[0-9a-f:]*:[0-9a-f:.]*").expect("static ipv6 pattern");
        Compiled { rules, ipv6 }
    });
    &COMPILED
}

pub(crate) fn warm_up() {
    let _ = compiled();
}

const RAWS: &[(&str, Label)] = &[
    // "221B Baker Street", "1600 Pennsylvania Ave NW", "12 Elm St."
    (
        concat!(
            r"(?-u)\b\d{1,6}[A-Za-z]?\s+(?:[A-Z][A-Za-z'\-]+\s+){1,4}(?:",
            "Street|St|Avenue|Ave|Road|Rd|Boulevard|Blvd|Lane|Ln|Drive|Dr|Court|Ct|Way|Place|Pl|Terrace|Parkway|Pkwy|Square|Sq|Close|Crescent|Highway|Hwy",
            r")\b\.?(?:\s+(?:NW|NE|SW|SE|N|S|E|W)\b)?(?:,?\s+(?:Apt|Suite|Unit|Flat)\.?\s*[A-Za-z0-9\-]+)?"
        ),
        Label::PostalAddress,
    ),
    (r"(?i-u)\bP\.?\s?O\.?\s+Box\s+\d{1,8}\b", Label::PostalAddress),
    (
        r"\b\p{Lu}[\p{Ll}ß]+(?:straße|strasse|weg|platz|gasse|allee|ring)\s+\d{1,4}[a-z]?\b",
        Label::PostalAddress,
    ),
    // UK postcode: "SW1A 1AA", "EC1A 1BB", "M1 1AE".
    (r"(?-u)\b[A-Z]{1,2}\d[A-Z\d]?\s\d[A-Z]{2}\b", Label::PostalAddress),
    // US state and ZIP: "CA 94107", "NY 10001-1234".
    (
        r"(?-u)\b(?:AL|AK|AZ|AR|CA|CO|CT|DE|FL|GA|HI|ID|IL|IN|IA|KS|KY|LA|ME|MD|MA|MI|MN|MS|MO|MT|NE|NV|NH|NJ|NM|NY|NC|ND|OH|OK|OR|PA|RI|SC|SD|TN|TX|UT|VT|VA|WA|WV|WI|WY|DC)\s\d{5}(?:-\d{4})?\b",
        Label::PostalAddress,
    ),
    // UK National Insurance number.
    (r"(?-u)\b[A-Z]{2}\s?\d{2}\s?\d{2}\s?\d{2}\s?[A-D]\b", Label::NationalId),
    // Indian PAN.
    (r"(?-u)\b[A-Z]{5}\d{4}[A-Z]\b", Label::NationalId),
    // Indian Aadhaar, grouped 4-4-4.
    (r"(?-u)\b[2-9]\d{3}[\s-]\d{4}[\s-]\d{4}\b", Label::NationalId),
    // French NIR (social security), 15 digits, optionally grouped.
    (r"(?-u)\b[12]\s?\d{2}\s?(?:0[1-9]|1[0-2])\s?\d{2}\s?\d{3}\s?\d{3}\s?\d{2}\b", Label::NationalId),
    // US SSN with spaces (the dashed form is a Phase 0 detector).
    (r"(?-u)\b\d{3}\s\d{2}\s\d{4}\b", Label::NationalId),
    // IPv4.
    (
        r"(?-u)\b(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?:\.(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}\b",
        Label::IpAddress,
    ),
    // Internal host names. A dot before the suffix keeps "home" or "local" as
    // words out.
    (
        r"(?i-u)\b(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+(?:local|internal|corp|lan|intranet|localdomain|private|home\.arpa)\b",
        Label::InternalHost,
    ),
    // Home-directory paths, up to whitespace or a quote.
    (r#"/(?:Users|home)/[A-Za-z0-9._-]+(?:/[^\s"'<>|]*)?"#, Label::UserPath),
    (r#"(?i)\b[A-Z]:\\Users\\[A-Za-z0-9._-]+(?:\\[^\s"'<>|]*)?"#, Label::UserPath),
];

/// Spans of every outbound detector, unmerged.
pub(crate) fn outbound_spans(text: &str) -> Vec<Span> {
    if text.is_empty() {
        return Vec::new();
    }
    let compiled = compiled();
    let mut spans = Vec::new();
    for (regex, label) in &compiled.rules {
        for found in regex.find_iter(text) {
            let (start, end) = (found.start(), trim_end(text, found.start(), found.end()));
            if start < end && accept(*label, &text[start..end]) && !inside_marker(text, start, end)
            {
                spans.push(Span { start, end, label: *label });
            }
        }
    }
    for found in compiled.ipv6.find_iter(text) {
        let candidate = found.as_str().trim_matches(|c| c == ':' || c == '.');
        let offset = found.as_str().find(candidate).unwrap_or(0);
        let colons = candidate.bytes().filter(|byte| *byte == b':').count();
        if colons >= 2 && candidate.len() >= 3 && candidate.parse::<Ipv6Addr>().is_ok() {
            let start = found.start() + offset;
            spans.push(Span { start, end: start + candidate.len(), label: Label::IpAddress });
        }
    }
    spans
}

fn trim_end(text: &str, start: usize, mut end: usize) -> usize {
    let bytes = text.as_bytes();
    while end > start && matches!(bytes[end - 1], b',' | b';' | b')' | b']' | b'}' | b'"' | b'\'') {
        end -= 1;
    }
    end
}

fn accept(label: Label, matched: &str) -> bool {
    match label {
        Label::UserPath => {
            let user = matched
                .split(['/', '\\'])
                .filter(|part| !part.is_empty() && !part.ends_with(':'))
                .nth(1)
                .unwrap_or("");
            !matches!(user, "Shared" | "Public" | "Default" | "All Users")
        }
        Label::NationalId
            if matched.len() == 10 && matched.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            // PAN: the fourth letter is the holder type.
            matches!(
                matched.as_bytes()[3],
                b'P' | b'C' | b'H' | b'F' | b'A' | b'T' | b'B' | b'L' | b'J' | b'G'
            )
        }
        _ => true,
    }
}

/// IBANs in any grouping (`NL32 ABNA 3481 1429 68`, `FR58 ...`): a country
/// code, two check digits and up to 30 letters and digits, the longest
/// prefix that passes the mod-97 check.
pub(crate) fn iban_spans(text: &str) -> Vec<Span> {
    static IBAN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?-u)\b[A-Z]{2}\d{2}(?: ?[A-Z0-9]{1,4}){3,9}\b").expect("static iban pattern")
    });
    let mut spans = Vec::new();
    for found in IBAN.find_iter(text) {
        let candidate = found.as_str();
        // Every place the candidate could end: after each group.
        let mut ends: Vec<usize> =
            candidate.match_indices(' ').map(|(at, _)| at).chain([candidate.len()]).collect();
        ends.sort_unstable_by(|a, b| b.cmp(a));
        if let Some(end) = ends.into_iter().find(|end| iban_valid(&candidate[..*end])) {
            let (start, end) = (found.start(), found.start() + end);
            if !inside_marker(text, start, end) {
                spans.push(Span { start, end, label: Label::Iban });
            }
        }
    }
    spans
}

fn iban_valid(candidate: &str) -> bool {
    let compact: Vec<u8> = candidate.bytes().filter(|byte| *byte != b' ').collect();
    if !(15..=34).contains(&compact.len()) {
        return false;
    }
    let mut remainder = 0_u32;
    for byte in compact[4..].iter().chain(&compact[..4]) {
        let value = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'A'..=b'Z' => u32::from(byte - b'A') + 10,
            _ => return false,
        };
        remainder = if value >= 10 {
            (remainder * 100 + value) % 97
        } else {
            (remainder * 10 + value) % 97
        };
    }
    remainder == 1
}

/// International phone numbers written with a leading `+` and 8 to 15
/// digits in any grouping (`+91 98765 15823`, `+49 30 1234567`).
pub(crate) fn phone_spans(text: &str) -> Vec<Span> {
    static PHONE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?-u)\+\d{1,3}(?:[ .-]?\(?\d{1,5}\)?){1,6}").expect("static phone pattern")
    });
    PHONE
        .find_iter(text)
        .filter(|found| {
            let digits = found.as_str().bytes().filter(u8::is_ascii_digit).count();
            (8..=15).contains(&digits) && !inside_marker(text, found.start(), found.end())
        })
        .map(|found| {
            let end = trim_end(text, found.start(), found.end());
            Span { start: found.start(), end, label: Label::Phone }
        })
        .collect()
}

/// Canadian SIN: nine digits grouped 3-3-3 that pass Luhn.
pub(crate) fn sin_spans(text: &str) -> Vec<Span> {
    static SIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?-u)\b\d{3}[ -]\d{3}[ -]\d{3}\b").expect("static sin pattern")
    });
    SIN.find_iter(text)
        .filter(|found| luhn(found.as_str()) && !inside_marker(text, found.start(), found.end()))
        .map(|found| Span { start: found.start(), end: found.end(), label: Label::NationalId })
        .collect()
}

/// Spanish DNI: eight digits and the matching check letter.
pub(crate) fn dni_spans(text: &str) -> Vec<Span> {
    static DNI: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?-u)\b(\d{8})-?([A-Z])\b").expect("static dni pattern"));
    const LETTERS: &[u8] = b"TRWAGMYFPDXBNJZSQVHLCKE";
    DNI.captures_iter(text)
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            let number: usize = caps.get(1)?.as_str().parse().ok()?;
            let letter = caps.get(2)?.as_str().as_bytes()[0];
            (LETTERS[number % 23] == letter && !inside_marker(text, whole.start(), whole.end()))
                .then_some(Span {
                    start: whole.start(),
                    end: whole.end(),
                    label: Label::NationalId,
                })
        })
        .collect()
}

fn luhn(digits: &str) -> bool {
    let digits: Vec<u32> = digits.chars().filter_map(|c| c.to_digit(10)).collect();
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(index, digit)| {
            if index % 2 == 1 {
                let doubled = digit * 2;
                if doubled > 9 {
                    doubled - 9
                } else {
                    doubled
                }
            } else {
                *digit
            }
        })
        .sum();
    !digits.is_empty() && sum.is_multiple_of(10)
}

/// The user's block list: each term, case-insensitive, on word edges when
/// the term starts or ends with a letter or digit.
pub(crate) struct BlockList {
    regex: Option<Regex>,
}

impl BlockList {
    pub(crate) fn new(terms: &[String]) -> Self {
        let mut parts: Vec<String> = terms
            .iter()
            .map(|term| term.trim())
            .filter(|term| !term.is_empty())
            .map(|term| {
                let escaped = regex::escape(term);
                let start =
                    if term.chars().next().is_some_and(char::is_alphanumeric) { r"\b" } else { "" };
                let end =
                    if term.chars().last().is_some_and(char::is_alphanumeric) { r"\b" } else { "" };
                format!("{start}{escaped}{end}")
            })
            .collect();
        // Longest first, so a longer term wins over a prefix of it.
        parts.sort_by_key(|part| std::cmp::Reverse(part.len()));
        let regex = if parts.is_empty() {
            None
        } else {
            Regex::new(&format!("(?i)(?:{})", parts.join("|"))).ok()
        };
        Self { regex }
    }

    pub(crate) fn spans(&self, text: &str) -> Vec<Span> {
        let Some(regex) = &self.regex else { return Vec::new() };
        regex
            .find_iter(text)
            .filter(|found| !inside_marker(text, found.start(), found.end()))
            .map(|found| Span { start: found.start(), end: found.end(), label: Label::Blocked })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{dni_spans, outbound_spans, sin_spans, BlockList};
    use crate::label::Label;

    fn labels(text: &str) -> Vec<(Label, String)> {
        let mut found: Vec<_> = outbound_spans(text)
            .into_iter()
            .chain(sin_spans(text))
            .chain(dni_spans(text))
            .chain(super::iban_spans(text))
            .chain(super::phone_spans(text))
            .map(|span| (span.label, text[span.start..span.end].to_owned()))
            .collect();
        found.sort();
        found
    }

    #[test]
    fn each_outbound_category_is_found() {
        let cases = [
            ("Ship to 221B Baker Street today", Label::PostalAddress, "221B Baker Street"),
            ("office: 1600 Pennsylvania Ave NW", Label::PostalAddress, "1600 Pennsylvania Ave NW"),
            ("mail to PO Box 4410 please", Label::PostalAddress, "PO Box 4410"),
            ("wohnt in der Lindenstraße 12a", Label::PostalAddress, "Lindenstraße 12a"),
            ("London SW1A 1AA", Label::PostalAddress, "SW1A 1AA"),
            ("San Francisco, CA 94107", Label::PostalAddress, "CA 94107"),
            ("NINO QQ 12 34 56 C", Label::NationalId, "QQ 12 34 56 C"),
            ("PAN ABCPE1234F", Label::NationalId, "ABCPE1234F"),
            ("Aadhaar 2345 6789 0123", Label::NationalId, "2345 6789 0123"),
            ("ssn 123 45 6789", Label::NationalId, "123 45 6789"),
            ("server 10.20.30.40 is down", Label::IpAddress, "10.20.30.40"),
            ("v6 2001:db8::8a2e:370:7334 up", Label::IpAddress, "2001:db8::8a2e:370:7334"),
            ("see jira.acme.corp now", Label::InternalHost, "jira.acme.corp"),
            ("printer.local", Label::InternalHost, "printer.local"),
            ("nas.home.arpa", Label::InternalHost, "nas.home.arpa"),
            (
                "open /Users/dana/Documents/q3.xlsx",
                Label::UserPath,
                "/Users/dana/Documents/q3.xlsx",
            ),
            (
                r"open C:\Users\priya\Desktop\notes.txt now",
                Label::UserPath,
                r"C:\Users\priya\Desktop\notes.txt",
            ),
            ("SIN 046 454 286", Label::NationalId, "046 454 286"),
            ("DNI 12345678Z", Label::NationalId, "12345678Z"),
            ("to NL91 ABNA 0417 1643 00 today", Label::Iban, "NL91 ABNA 0417 1643 00"),
            (
                "FR14 2004 1010 0505 0001 3M02 606 VPN",
                Label::Iban,
                "FR14 2004 1010 0505 0001 3M02 606",
            ),
            ("call +91 98765 15823 now", Label::Phone, "+91 98765 15823"),
            ("or +49 30 1234567.", Label::Phone, "+49 30 1234567"),
        ];
        for (text, label, value) in cases {
            let found = labels(text);
            assert!(found.contains(&(label, value.to_owned())), "{text}: {found:?}");
        }
    }

    #[test]
    fn ordinary_words_and_shared_paths_pass() {
        for text in [
            "go home and work local",
            "/Users/Shared/report.pdf",
            "the meeting is at 10:30:00",
            "version 2 of the plan",
            "SIN 046 454 287",
            "DNI 12345678A",
            "a file in /tmp/build",
            "NL91 ABNA 0417 1643 01",
            "+1 23",
        ] {
            assert!(labels(text).is_empty(), "{text}: {:?}", labels(text));
        }
    }

    #[test]
    fn the_block_list_is_case_insensitive_on_word_edges() {
        let list = BlockList::new(&[
            "Project Falcon".to_owned(),
            "ACME-internal".to_owned(),
            " ".to_owned(),
        ]);
        let text = "project falcon ships; projects falconry no; acme-internal docs";
        let found: Vec<_> =
            list.spans(text).iter().map(|span| &text[span.start..span.end]).collect();
        assert_eq!(found, ["project falcon", "acme-internal"]);
        assert!(BlockList::new(&[]).spans(text).is_empty());
    }
}
