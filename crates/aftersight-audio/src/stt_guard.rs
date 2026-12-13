//! Hallucination guards and overlap dedupe for engine output.
//!
//! Whisper invents text on audio without speech: stock video phrases ("Thank
//! you for watching", "Subtitles by ...") and annotations (`[BLANK_AUDIO]`).
//! Every segment an engine returns passes [`guard_segments`] before it is
//! scrubbed and stored:
//!
//! - **Low confidence.** `no_speech_prob > 0.6` and `avg_logprob < -1.0`:
//!   dropped (Whisper's own no-speech rule).
//! - **Stock phrases.** A known silence hallucination is dropped when the VAD
//!   heard under 300 ms of speech inside the segment's window. Said for real
//!   over speech, the phrase is kept.
//! - **Annotations.** Text that is only a bracketed or parenthesised tag, or
//!   music symbols, is not speech and is dropped.
//!
//! Chunks cut at 30 s share 500 ms of audio, so words near the cut can be
//! transcribed twice. [`dedupe_overlap`] removes from the start of the next
//! chunk the words that repeat the end of the previous one, judged by
//! timestamp (inside the overlap) and text (matching words).

use crate::types::{ScrubbedSegment, TranscriptSegment};

/// Segments with a higher no-speech probability, and a lower `avg_logprob`
/// than [`MIN_AVG_LOGPROB`], are dropped.
pub const MAX_NO_SPEECH_PROB: f32 = 0.6;
/// See [`MAX_NO_SPEECH_PROB`].
pub const MIN_AVG_LOGPROB: f32 = -1.0;
/// A stock phrase with less VAD speech than this inside its window is dropped.
pub const MIN_PHRASE_SPEECH_MS: u64 = 300;

/// Known Whisper silence hallucinations, as normalized word sequences. A
/// segment containing one is a candidate.
const STOCK_PHRASES: &[&str] = &[
    "thank you for watching",
    "thanks for watching",
    "thank you so much for watching",
    "subtitles by",
    "subtitled by",
    "subtitles made by",
    "captions by",
    "captioning by",
    "closed captioning",
    "translated by",
    "transcribed by",
    "transcription by",
    "please subscribe",
    "like and subscribe",
    "subscribe to my channel",
    "don't forget to subscribe",
    "see you in the next video",
    "see you next time",
    "amara org",
];

/// Short stock outputs that are hallucinations only as the whole segment.
const STOCK_WHOLE: &[&str] =
    &["you", "thank you", "thanks", "thank you very much", "bye", "bye bye", "the end"];

/// Why a segment was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardDrop {
    /// High no-speech probability and low log-probability.
    LowConfidence,
    /// A stock phrase over less than [`MIN_PHRASE_SPEECH_MS`] of speech.
    StockPhrase,
    /// An annotation or music symbols, not words.
    NonSpeech,
}

/// What [`guard_segments`] dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuardCounts {
    /// Dropped for [`GuardDrop::LowConfidence`].
    pub low_confidence: u64,
    /// Dropped for [`GuardDrop::StockPhrase`].
    pub stock_phrase: u64,
    /// Dropped for [`GuardDrop::NonSpeech`].
    pub non_speech: u64,
}

impl GuardCounts {
    fn count(&mut self, drop: GuardDrop) {
        match drop {
            GuardDrop::LowConfidence => self.low_confidence += 1,
            GuardDrop::StockPhrase => self.stock_phrase += 1,
            GuardDrop::NonSpeech => self.non_speech += 1,
        }
    }
}

/// Lowercase words, punctuation removed (apostrophes kept).
pub(crate) fn words(text: &str) -> Vec<String> {
    text.split(|character: char| character.is_whitespace() || character == '.')
        .map(|word| {
            word.chars()
                .filter(|character| character.is_alphanumeric() || *character == '\'')
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .collect()
}

/// Milliseconds of VAD speech inside `[start, end)`.
#[must_use]
pub fn speech_in(spans: &[(u32, u32)], start: u64, end: u64) -> u64 {
    spans
        .iter()
        .map(|&(from, to)| {
            let from = u64::from(from).max(start);
            let to = u64::from(to).min(end);
            to.saturating_sub(from)
        })
        .sum()
}

fn non_speech(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let tagged = |open: char, close: char| {
        trimmed.starts_with(open)
            && trimmed.ends_with(close)
            && trimmed[open.len_utf8()..trimmed.len() - close.len_utf8()]
                .chars()
                .all(|character| character != open && character != close)
    };
    tagged('[', ']')
        || tagged('(', ')')
        || tagged('*', '*')
        || !trimmed.chars().any(char::is_alphanumeric)
}

fn stock_phrase(text: &str) -> bool {
    let words = words(text);
    if words.is_empty() {
        return false;
    }
    let joined = words.join(" ");
    if STOCK_WHOLE.contains(&joined.as_str()) {
        return true;
    }
    let padded = format!(" {joined} ");
    STOCK_PHRASES.iter().any(|phrase| padded.contains(&format!(" {phrase} ")))
}

/// Why `segment` would be dropped, if it would.
#[must_use]
pub fn judge(segment: &TranscriptSegment, spans: &[(u32, u32)]) -> Option<GuardDrop> {
    if segment.no_speech_prob > MAX_NO_SPEECH_PROB && segment.avg_logprob < MIN_AVG_LOGPROB {
        return Some(GuardDrop::LowConfidence);
    }
    if non_speech(&segment.text) {
        return Some(GuardDrop::NonSpeech);
    }
    if stock_phrase(&segment.text)
        && speech_in(spans, segment.start_ms, segment.end_ms.max(segment.start_ms))
            < MIN_PHRASE_SPEECH_MS
    {
        return Some(GuardDrop::StockPhrase);
    }
    None
}

/// Drops hallucinated segments. `spans` are the chunk's VAD speech spans.
#[must_use]
pub fn guard_segments(
    segments: Vec<TranscriptSegment>,
    spans: &[(u32, u32)],
) -> (Vec<TranscriptSegment>, GuardCounts) {
    let mut counts = GuardCounts::default();
    let kept = segments
        .into_iter()
        .filter(|segment| match judge(segment, spans) {
            Some(drop) => {
                counts.count(drop);
                false
            }
            None => true,
        })
        .collect();
    (kept, counts)
}

/// The end of the last stored transcript of one device, for [`dedupe_overlap`].
#[derive(Clone, Default)]
pub struct OverlapTail {
    /// Wall-clock end of the previous chunk, Unix milliseconds.
    pub chunk_end_ts: i64,
    /// Normalized words of its last segments, oldest first (at most
    /// [`TAIL_WORDS`]), each with its segment's end.
    words: Vec<(String, i64)>,
}

impl std::fmt::Debug for OverlapTail {
    // Never prints words.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OverlapTail")
            .field("chunk_end_ts", &self.chunk_end_ts)
            .field("words", &self.words.len())
            .finish()
    }
}

/// Words kept from the end of a chunk's transcript for the next chunk's dedupe.
pub const TAIL_WORDS: usize = 24;
/// Slack around the overlap window for segment timestamps, milliseconds.
const OVERLAP_SLACK_MS: i64 = 1_000;

impl OverlapTail {
    /// The tail of a stored chunk transcript (`segments` in time order).
    #[must_use]
    pub fn of(chunk_end_ts: i64, segments: &[ScrubbedSegment]) -> Self {
        let mut words: Vec<(String, i64)> = segments
            .iter()
            .flat_map(|segment| {
                words(&segment.text).into_iter().map(move |word| (word, segment.end_ts))
            })
            .collect();
        let excess = words.len().saturating_sub(TAIL_WORDS);
        words.drain(..excess);
        Self { chunk_end_ts, words }
    }
}

/// How many words, at most, a duplicated prefix can be.
const MAX_DUPLICATE_WORDS: usize = 12;

/// Removes words at the start of `segments` (the next chunk of the same
/// device, which starts at `chunk_start_ts`) that repeat the end of `tail`.
/// Returns the kept segments and the number of words removed.
///
/// Only segments that start inside the overlap (`chunk_start_ts` to the
/// previous chunk's end, plus 1 s slack) are looked at. A segment's leading
/// words are removed when they equal the tail's last words: two or more
/// words, or one when that is the whole segment. A segment inside the overlap
/// whose words mostly (at least 60%) appear in the tail is removed whole.
#[must_use]
pub fn dedupe_overlap(
    tail: &OverlapTail,
    chunk_start_ts: i64,
    segments: Vec<ScrubbedSegment>,
) -> (Vec<ScrubbedSegment>, usize) {
    if tail.chunk_end_ts <= chunk_start_ts || tail.words.is_empty() {
        return (segments, 0);
    }
    let window_end = tail.chunk_end_ts.saturating_add(OVERLAP_SLACK_MS);
    let tail_words: Vec<&str> = tail
        .words
        .iter()
        .filter(|(_, end)| *end >= chunk_start_ts.saturating_sub(OVERLAP_SLACK_MS * 3))
        .map(|(word, _)| word.as_str())
        .collect();
    let mut removed = 0;
    let mut kept = Vec::with_capacity(segments.len());
    let mut looking = true;
    for mut segment in segments {
        if !looking || segment.start_ts > window_end {
            looking = false;
            kept.push(segment);
            continue;
        }
        let own = words(&segment.text);
        let prefix = shared_prefix(&tail_words, &own);
        if prefix >= 2 || (prefix >= 1 && prefix == own.len()) {
            removed += prefix;
            // `None`: every word was a repeat, and the segment goes.
            if let Some(rest) = drop_leading_words(&segment.text, prefix) {
                segment.text = rest;
                kept.push(segment);
                looking = false;
            }
            continue;
        }
        if segment.end_ts <= window_end && !own.is_empty() && similar(&tail_words, &own) {
            removed += own.len();
            continue;
        }
        looking = false;
        kept.push(segment);
    }
    (kept, removed)
}

/// Words at the very end of a chunk cut mid-speech that may be clipped and
/// misheard ("from the beta" heard as "from the base." before the cut).
const MAX_CLIPPED_WORDS: usize = 2;

/// The longest `k` with `next[..k]` equal to the tail's last `k` words, or to
/// the `k` words before up to [`MAX_CLIPPED_WORDS`] clipped words at its end.
/// Past clipped words, `k` must be at least 2, so one common word is never
/// taken for a repeat.
fn shared_prefix(tail: &[&str], next: &[String]) -> usize {
    for clipped in 0..=MAX_CLIPPED_WORDS.min(tail.len()) {
        let body = &tail[..tail.len() - clipped];
        let limit = body.len().min(next.len()).min(MAX_DUPLICATE_WORDS);
        let found = (1..=limit)
            .rev()
            .find(|&count| {
                body[body.len() - count..].iter().zip(&next[..count]).all(|(a, b)| *a == b.as_str())
            })
            .unwrap_or(0);
        if found >= 2 || (clipped == 0 && found == 1) {
            return found;
        }
    }
    0
}

/// At least 60% of `next`'s words appear among the tail's last words.
fn similar(tail: &[&str], next: &[String]) -> bool {
    let recent = &tail[tail.len().saturating_sub(next.len() + 4)..];
    let mut pool: Vec<&str> = recent.to_vec();
    let mut matched = 0;
    for word in next {
        if let Some(position) = pool.iter().position(|candidate| *candidate == word.as_str()) {
            pool.swap_remove(position);
            matched += 1;
        }
    }
    matched * 10 >= next.len() * 6
}

/// `text` without its first `count` words (as [`words`] counts them), or
/// `None` when nothing with a letter or digit is left.
fn drop_leading_words(text: &str, count: usize) -> Option<String> {
    let mut seen = 0;
    let mut cut = 0;
    for (index, piece) in text.split_inclusive(|character: char| character.is_whitespace()).scan(
        0usize,
        |offset, piece| {
            let start = *offset;
            *offset += piece.len();
            Some((start, piece))
        },
    ) {
        if seen >= count {
            cut = index;
            break;
        }
        seen += words(piece).len();
        cut = index + piece.len();
    }
    let rest = text[cut..].trim_start();
    rest.chars().any(char::is_alphanumeric).then(|| rest.to_owned())
}
