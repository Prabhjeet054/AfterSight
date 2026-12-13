//! Detectors for secrets said out loud, for speech transcripts.
//!
//! A transcript spells numbers and addresses the way people say them:
//! "four one one one, one one one one ...", "the code is 4 8 2 9 1 3",
//! "john dot smith at gmail dot com". The written-text detectors look for
//! `4111111111111111` and `john.smith@gmail.com`, so these run as well, through
//! [`crate::scrub_spoken`]. They over-redact rather than miss: a transcript is
//! never shown with the original, so a lost digit costs little.
//!
//! - **Spoken digits.** A run of two or more number tokens (digit words such
//!   as "four" or "oh", "double"/"triple", teens and tens with their units, and
//!   bare numerals), joined by spaces, commas, hyphens or periods, becomes a
//!   digit string. It is a card at 13 to 19 digits that pass Luhn (any 13 to 19
//!   at strict), a one-time code at 4 to 8 digits after a code cue, a password
//!   after a password cue, a Social Security number at 9 digits after an SSN
//!   cue, a phone number at 10 to 12 digits, and a long number at 6 or more.
//! - **Said passwords.** "my password is X", "the passphrase was X": the words
//!   after the cue, up to the end of the sentence or 8 words.
//! - **Said codes.** "the code is X", "my pin is X": code-like tokens after the
//!   cue (letters, digits, digit words) when at least one is a digit.
//! - **Spelled emails.** A local part, "at", and a domain whose parts are
//!   joined by "dot" or `.` and end in a known top-level domain.

use aftersight_config::ScrubLevel;

use crate::card::keep_card;
use crate::detect::Detector;
use crate::label::{Label, Span};
use crate::patterns::inside_marker;

/// Finds secrets spoken out loud. Used by [`crate::scrub_spoken`] only.
#[derive(Clone, Copy, Debug)]
pub struct SpokenDetector {
    strict: bool,
}

impl SpokenDetector {
    /// The detector for `level`. Strict treats any 13 to 19 spoken digits as a card.
    #[must_use]
    pub const fn for_level(level: ScrubLevel) -> Self {
        Self { strict: matches!(level, ScrubLevel::Strict) }
    }
}

impl Detector for SpokenDetector {
    fn detect(&self, text: &str) -> Vec<Span> {
        let tokens = tokenize(text);
        let mut spans = Vec::new();
        digit_runs(text, &tokens, self.strict, &mut spans);
        said_values(text, &tokens, &mut spans);
        spelled_emails(text, &tokens, &mut spans);
        spans.retain(|span| !inside_marker(text, span.start, span.end));
        spans
    }
}

/// Longest digit run read as one number. Longer runs are cut into pieces.
const MAX_RUN_DIGITS: usize = 40;
/// Words after a password cue that are redacted, at most.
const MAX_SAID_WORDS: usize = 8;
/// Bytes before a number searched for a cue such as "code".
const CUE_WINDOW: usize = 48;

#[derive(Clone, Copy, Debug)]
struct Token {
    start: usize,
    end: usize,
}

impl Token {
    fn text<'a>(&self, text: &'a str) -> &'a str {
        text.get(self.start..self.end).unwrap_or("")
    }
}

/// Byte ranges of `[REDACTED:...]` markers a previous pass left.
fn markers(text: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(relative) = text.get(from..).and_then(|rest| rest.find("[REDACTED:")) {
        let start = from + relative;
        let Some(close) = text[start..].find(']') else { break };
        let end = start + close + 1;
        found.push((start, end));
        from = end;
    }
    found
}

/// Words: runs of letters, digits and apostrophes. Everything else separates,
/// and a redaction marker is never a word.
fn tokenize(text: &str) -> Vec<Token> {
    let markers = markers(text);
    let in_marker =
        |index: usize| markers.iter().any(|(start, end)| (*start..*end).contains(&index));
    let mut tokens = Vec::new();
    let mut start = None;
    for (index, character) in text.char_indices() {
        let word = (character.is_alphanumeric() || character == '\'' || character == '\u{2019}')
            && !in_marker(index);
        match (word, start) {
            (true, None) => start = Some(index),
            (false, Some(from)) => {
                tokens.push(Token { start: from, end: index });
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        tokens.push(Token { start: from, end: text.len() });
    }
    tokens
}

fn gap<'a>(text: &'a str, left: &Token, right: &Token) -> &'a str {
    text.get(left.end..right.start).unwrap_or("")
}

/// Separators allowed inside a spoken number: spaces, commas, hyphens, periods.
fn number_gap(gap: &str) -> bool {
    gap.chars().all(|character| {
        character.is_whitespace() || matches!(character, ',' | '-' | '.' | '\u{2013}' | '/')
    })
}

fn unit(word: &str) -> Option<u8> {
    Some(match word {
        "zero" | "oh" | "nought" => 0,
        "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        _ => return None,
    })
}

fn teen(word: &str) -> Option<u8> {
    Some(match word {
        "ten" => 10,
        "eleven" => 11,
        "twelve" => 12,
        "thirteen" => 13,
        "fourteen" => 14,
        "fifteen" => 15,
        "sixteen" => 16,
        "seventeen" => 17,
        "eighteen" => 18,
        "nineteen" => 19,
        _ => return None,
    })
}

fn tens(word: &str) -> Option<u8> {
    Some(match word {
        "twenty" => 2,
        "thirty" => 3,
        "forty" | "fourty" => 4,
        "fifty" => 5,
        "sixty" => 6,
        "seventy" => 7,
        "eighty" => 8,
        "ninety" => 9,
        _ => return None,
    })
}

/// Reads one number item at `tokens[index]`: digits and tokens used.
fn read_number(text: &str, tokens: &[Token], index: usize) -> Option<(String, usize)> {
    let token = tokens.get(index)?;
    let raw = token.text(text);
    if !raw.is_empty() && raw.len() <= 19 && raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some((raw.to_owned(), 1));
    }
    let word = raw.to_lowercase();
    if let Some(digit) = unit(&word) {
        return Some((char::from(b'0' + digit).to_string(), 1));
    }
    if let Some(value) = teen(&word) {
        return Some((value.to_string(), 1));
    }
    let next = |offset: usize| -> Option<u8> {
        let following = tokens.get(index + offset)?;
        let joined = gap(text, &tokens[index + offset - 1], following);
        if !joined.chars().all(|character| character == ' ' || character == '-') {
            return None;
        }
        unit(&following.text(text).to_lowercase())
    };
    if let Some(ten) = tens(&word) {
        return Some(match next(1) {
            Some(digit) if digit > 0 => (format!("{ten}{digit}"), 2),
            _ => (format!("{ten}0"), 1),
        });
    }
    let repeat = match word.as_str() {
        "double" => 2,
        "triple" => 3,
        _ => return None,
    };
    let digit = next(1)?;
    Some((char::from(b'0' + digit).to_string().repeat(repeat), 2))
}

fn lower_window(text: &str, end: usize) -> String {
    let mut start = end.saturating_sub(CUE_WINDOW);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let window = text.get(start..end).unwrap_or("").to_lowercase();
    // A cue in an earlier sentence does not count.
    match window.rfind(['.', '!', '?', '\n']) {
        Some(stop) if stop + 1 < window.len() => window[stop + 1..].to_owned(),
        Some(_) => String::new(),
        None => window,
    }
}

fn has_word(window: &str, words: &[&str]) -> bool {
    window.split(|character: char| !character.is_alphanumeric()).any(|word| words.contains(&word))
}

const CODE_CUES: &[&str] =
    &["code", "codes", "verification", "otp", "pin", "passcode", "2fa", "one-time", "token"];
const PASSWORD_CUES: &[&str] = &["password", "passphrase", "passwd"];
const SSN_CUES: &[&str] = &["ssn", "social"];

fn classify(digits: &str, window: &str, strict: bool) -> Option<Label> {
    let count = digits.len();
    let bytes = digits.as_bytes();
    if (13..=19).contains(&count) && keep_card(bytes, true, !strict) {
        return Some(Label::CreditCard);
    }
    if has_word(window, PASSWORD_CUES) && count >= 3 {
        return Some(Label::Password);
    }
    if has_word(window, CODE_CUES) && (4..=8).contains(&count) {
        return Some(Label::OtpCode);
    }
    if count == 9 && has_word(window, SSN_CUES) {
        return Some(Label::Ssn);
    }
    if (10..=12).contains(&count) {
        return Some(Label::Phone);
    }
    if count >= 6 {
        return Some(Label::SpokenNumber);
    }
    None
}

fn digit_runs(text: &str, tokens: &[Token], strict: bool, spans: &mut Vec<Span>) {
    let mut index = 0;
    while index < tokens.len() {
        let Some((first, used)) = read_number(text, tokens, index) else {
            index += 1;
            continue;
        };
        let start = tokens[index].start;
        let mut digits = first;
        let mut items = 1;
        let mut last = index + used - 1;
        let mut next = index + used;
        while next < tokens.len() && digits.len() < MAX_RUN_DIGITS {
            if !number_gap(gap(text, &tokens[last], &tokens[next])) {
                break;
            }
            let Some((more, used)) = read_number(text, tokens, next) else {
                break;
            };
            digits.push_str(&more);
            items += 1;
            last = next + used - 1;
            next += used;
        }
        // One token is a plain number ("2024", "seven"); the written-text
        // detectors judge those.
        if items >= 2 {
            let window = lower_window(text, start);
            if let Some(label) = classify(&digits, &window, strict) {
                spans.push(Span { start, end: tokens[last].end, label });
            }
        }
        index = next;
    }
}

/// "password is", "code was", "pin's": the cue word and the verb after it.
fn said_cue(text: &str, tokens: &[Token], index: usize) -> Option<(SaidKind, usize)> {
    let word = tokens.get(index)?.text(text).to_lowercase();
    let kind = match word.trim_end_matches(['\'', '\u{2019}', 's']) {
        "password" | "passphrase" | "passcode" | "passwd" => SaidKind::Password,
        "code" | "pin" => SaidKind::Code,
        _ => return None,
    };
    // "password's X" or "password is/was X".
    if word.ends_with("'s") || word.ends_with("\u{2019}s") {
        return Some((kind, index + 1));
    }
    let verb = tokens.get(index + 1)?.text(text).to_lowercase();
    matches!(verb.as_str(), "is" | "was").then_some((kind, index + 2))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SaidKind {
    Password,
    Code,
}

/// A token that can be part of a said code: a single letter or digit, an
/// alphanumeric token with a digit in it, or a number word.
fn code_like(word: &str) -> bool {
    let lower = word.to_lowercase();
    let alphanumeric = word.len() <= 12 && word.bytes().all(|byte| byte.is_ascii_alphanumeric());
    let with_digit = word.len() == 1 || word.bytes().any(|byte| byte.is_ascii_digit());
    (alphanumeric && with_digit)
        || unit(&lower).is_some()
        || teen(&lower).is_some()
        || tens(&lower).is_some()
        || matches!(lower.as_str(), "double" | "triple" | "dash")
}

fn said_values(text: &str, tokens: &[Token], spans: &mut Vec<Span>) {
    for index in 0..tokens.len() {
        let Some((kind, first)) = said_cue(text, tokens, index) else {
            continue;
        };
        let Some(first_token) = tokens.get(first) else {
            continue;
        };
        // The value starts right after the verb: a sentence end before it means none.
        if gap(text, &tokens[first - 1], first_token).contains(['.', '!', '?', '\n', ';', '[']) {
            continue;
        }
        let mut last = first;
        let mut taken = 0;
        let mut any_digit = false;
        let mut position = first;
        while let Some(token) = tokens.get(position) {
            if position > first {
                let between = gap(text, &tokens[position - 1], token);
                if between.contains(['.', '!', '?', '\n', ';', ',', '[']) {
                    break;
                }
            }
            let word = token.text(text);
            if kind == SaidKind::Code && !code_like(word) {
                break;
            }
            any_digit |= word.bytes().any(|byte| byte.is_ascii_digit())
                || unit(&word.to_lowercase()).is_some();
            last = position;
            taken += 1;
            position += 1;
            if taken == MAX_SAID_WORDS * if kind == SaidKind::Code { 2 } else { 1 } {
                break;
            }
        }
        if taken == 0 || (kind == SaidKind::Code && !any_digit) {
            continue;
        }
        let label = match kind {
            SaidKind::Password => Label::Password,
            SaidKind::Code => Label::OtpCode,
        };
        spans.push(Span { start: first_token.start, end: tokens[last].end, label });
    }
}

const TLDS: &[&str] = &[
    "com", "org", "net", "io", "co", "edu", "gov", "dev", "app", "ai", "me", "uk", "us", "ca",
    "de", "fr", "nl", "au", "in", "eu", "info", "biz", "ch", "se", "no", "es", "it", "jp",
];

/// A domain-part or local-part separator: the word, or a `.`/`_`/`-` gap.
fn dot_word(word: &str) -> bool {
    matches!(word, "dot" | "period" | "point")
}

fn local_word(word: &str) -> bool {
    matches!(word, "dot" | "period" | "underscore" | "dash" | "hyphen" | "plus")
}

fn tight(gap: &str, separators: &[char]) -> bool {
    !gap.is_empty() && gap.chars().all(|character| separators.contains(&character))
}

fn spaced(gap: &str) -> bool {
    !gap.is_empty() && gap.chars().all(char::is_whitespace)
}

fn label_like(word: &str) -> bool {
    !word.is_empty()
        && word.chars().all(|character| character.is_alphanumeric() || character == '-')
}

/// The domain after `at`: label (dot label)+ ending in a known TLD. Returns
/// the index of its last token.
fn domain_end(text: &str, tokens: &[Token], first: usize) -> Option<usize> {
    let lowered = |index: usize| tokens.get(index).map(|token| token.text(text).to_lowercase());
    if !label_like(&lowered(first)?) || dot_word(&lowered(first)?) {
        return None;
    }
    let mut last = first;
    let mut end = None;
    loop {
        let next = last + 1;
        let Some(next_token) = tokens.get(next) else { break };
        let between = gap(text, &tokens[last], next_token);
        let label_index = if tight(between, &['.']) {
            next
        } else if spaced(between) && dot_word(&lowered(next)?) {
            let after = tokens.get(next + 1)?;
            if !spaced(gap(text, next_token, after)) {
                break;
            }
            next + 1
        } else {
            break;
        };
        let label = lowered(label_index)?;
        if !label_like(&label) || dot_word(&label) {
            break;
        }
        last = label_index;
        if TLDS.contains(&label.as_str()) {
            end = Some(last);
        }
    }
    end
}

/// The local part before `at`, read backwards. Returns its first token's index.
fn local_start(text: &str, tokens: &[Token], at: usize) -> Option<usize> {
    let last = at.checked_sub(1)?;
    let word = |index: usize| tokens[index].text(text).to_lowercase();
    if !spaced(gap(text, &tokens[last], &tokens[at])) || local_word(&word(last)) {
        return None;
    }
    let mut first = last;
    while first > 0 {
        let previous = first - 1;
        let between = gap(text, &tokens[previous], &tokens[first]);
        let single = |index: usize| tokens[index].text(text).chars().count() == 1;
        if tight(between, &['.', '_', '-', '+'])
            || (spaced(between) && single(previous) && single(first))
        {
            first = previous;
        } else if spaced(between) && local_word(&word(previous)) && previous > 0 {
            let before = previous - 1;
            if !spaced(gap(text, &tokens[before], &tokens[previous])) || local_word(&word(before)) {
                break;
            }
            first = before;
        } else {
            break;
        }
    }
    Some(first)
}

fn spelled_emails(text: &str, tokens: &[Token], spans: &mut Vec<Span>) {
    for at in 1..tokens.len() {
        if !tokens[at].text(text).eq_ignore_ascii_case("at") {
            continue;
        }
        let Some(after) = tokens.get(at + 1) else { continue };
        if !spaced(gap(text, &tokens[at], after)) {
            continue;
        }
        let Some(end) = domain_end(text, tokens, at + 1) else { continue };
        let Some(start) = local_start(text, tokens, at) else { continue };
        spans.push(Span { start: tokens[start].start, end: tokens[end].end, label: Label::Email });
    }
}
