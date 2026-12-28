//! Merge overlapping spans and replace them. Slicing stays on char boundaries.

use std::collections::BTreeMap;

use aftersight_config::ScrubLevel;

use crate::card::CardDetector;
use crate::context::ContextDetector;
use crate::detect::Detector;
use crate::entropy::EntropyDetector;
use crate::iban::IbanDetector;
use crate::label::{Scrubbed, Span, TITLE_MAX_CHARS};
use crate::patterns::PatternDetector;
use crate::pem::PemDetector;
use crate::seed::SeedDetector;
use crate::spoken::SpokenDetector;

/// Runs every detector, merges overlaps, and replaces each span.
///
/// The same input always produces the same output. A span that is not on a char
/// boundary is dropped instead of panicking. Replacement can expose a word
/// boundary the first pass could not see (a card glued to an email), so the
/// text is scrubbed again until it stops changing. Spans and counts stay those
/// of the original text, which is what a caller uses to drop a private-key frame.
pub fn scrub(text: &str, level: ScrubLevel) -> Scrubbed {
    scrub_with(text, level, false)
}

/// [`scrub`] for a speech transcript: every written-text detector, plus the
/// spoken ones (digits said as words, "my password is ...", "the code is ...",
/// spelled-out emails). See [`crate::SpokenDetector`].
pub fn scrub_spoken(text: &str, level: ScrubLevel) -> Scrubbed {
    scrub_with(text, level, true)
}

fn scrub_with(text: &str, level: ScrubLevel, spoken: bool) -> Scrubbed {
    let mut scrubbed = scrub_once(text, level, spoken);
    if scrubbed.spans.is_empty() {
        return scrubbed;
    }
    let spans = scrubbed.spans.clone();
    let counts = scrubbed.counts.clone();
    for _ in 0..8 {
        let next = scrub_once(&scrubbed.text, level, spoken);
        if next.text == scrubbed.text {
            break;
        }
        scrubbed.text = next.text;
    }
    scrubbed.spans = spans;
    scrubbed.counts = counts;
    scrubbed
}

fn scrub_once(text: &str, level: ScrubLevel, spoken: bool) -> Scrubbed {
    let spans = merge(detector_spans(text, level, spoken));
    let counts = counts_of(&spans);
    let replaced = replace(text, &spans);
    Scrubbed { text: replaced, spans, counts }
}

/// Every Phase 0/1 detector's spans on `text`, validated, not yet merged.
pub(crate) fn detector_spans(text: &str, level: ScrubLevel, spoken: bool) -> Vec<Span> {
    let card = CardDetector::for_level(level);
    let entropy = EntropyDetector::for_level(level);
    let mut spans = Vec::new();
    spans.extend(PatternDetector.detect(text));
    spans.extend(ContextDetector.detect(text));
    spans.extend(card.detect(text));
    spans.extend(IbanDetector.detect(text));
    spans.extend(SeedDetector.detect(text));
    spans.extend(PemDetector.detect(text));
    spans.extend(entropy.detect(text));
    if spoken {
        spans.extend(SpokenDetector::for_level(level).detect(text));
    }
    spans.retain(|span| valid_span(text, span));
    spans
}

/// Scrubs `title` at strict level, then keeps at most [`TITLE_MAX_CHARS`] characters.
pub fn scrub_title(title: &str) -> String {
    scrub_title_at(title, ScrubLevel::Strict)
}

/// Scrubs `title` at `level`, then keeps at most [`TITLE_MAX_CHARS`] characters.
pub fn scrub_title_at(title: &str, level: ScrubLevel) -> String {
    let scrubbed = scrub(title, level).text;
    if scrubbed.chars().count() <= TITLE_MAX_CHARS {
        scrubbed
    } else {
        scrubbed.chars().take(TITLE_MAX_CHARS).collect()
    }
}

pub(crate) fn valid_span(text: &str, span: &Span) -> bool {
    span.start < span.end
        && span.end <= text.len()
        && text.is_char_boundary(span.start)
        && text.is_char_boundary(span.end)
}

pub(crate) fn merge(mut spans: Vec<Span>) -> Vec<Span> {
    if spans.is_empty() {
        return spans;
    }
    spans.sort_by(|left, right| {
        left.start
            .cmp(&right.start)
            .then(right.end.cmp(&left.end))
            .then(left.label.rank().cmp(&right.label.rank()))
    });
    let mut merged = Vec::with_capacity(spans.len());
    let mut current = spans[0];
    for span in spans.into_iter().skip(1) {
        if span.start < current.end {
            if span.end > current.end {
                current.end = span.end;
            }
            if span.label.rank() < current.label.rank() {
                current.label = span.label;
            }
        } else {
            merged.push(current);
            current = span;
        }
    }
    merged.push(current);
    merged
}

fn counts_of(spans: &[Span]) -> BTreeMap<crate::label::Label, usize> {
    let mut counts = BTreeMap::new();
    for span in spans {
        *counts.entry(span.label).or_insert(0) += 1;
    }
    counts
}

/// `text` with each of `spans` replaced by `[REDACTED:<LABEL>]`, exactly as
/// one pass of [`scrub`] does. Spans must be ordered and must not overlap.
///
/// [`scrub`] repeats its pass when a replacement exposes a new match, so its
/// text can redact more than its spans. A caller that maps spans back to
/// screen regions compares this with [`Scrubbed::text`]: a difference means a
/// redaction has no span.
#[must_use]
pub fn replace_spans(text: &str, spans: &[Span]) -> String {
    replace(text, spans)
}

fn replace(text: &str, spans: &[Span]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for span in spans {
        let start = align_start(text, span.start);
        let end = align_end(text, span.end);
        if start < cursor || end < start {
            continue;
        }
        if let Some(gap) = text.get(cursor..start) {
            out.push_str(gap);
        }
        out.push_str("[REDACTED:");
        out.push_str(span.label.token());
        out.push(']');
        cursor = end;
    }
    if let Some(rest) = text.get(cursor..) {
        out.push_str(rest);
    }
    out
}

fn align_start(text: &str, mut index: usize) -> usize {
    if index > text.len() {
        return text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn align_end(text: &str, mut index: usize) -> usize {
    if index > text.len() {
        return text.len();
    }
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}
