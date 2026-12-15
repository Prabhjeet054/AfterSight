//! Turning stored text into chunks to embed (Phase 1 Prompt 16, ADR 0024).
//!
//! A frame gives one chunk of its scrubbed text, with the app and scrubbed
//! window title in front, split into windows of at most [`CHUNK_TOKENS`]
//! model tokens (prefix and header included) that overlap by
//! [`CHUNK_OVERLAP`]. A frame whose text is nearly the same as the previous
//! frame's from the same app on the same monitor (word-pair Jaccard above
//! [`NEAR_DUPLICATE`]) joins that frame's chunks instead, so a screen that
//! barely changes costs one vector, not one per capture.
//!
//! Transcripts are grouped into speaker turns: consecutive segments from the
//! same device, meeting, and speaker, with no gap over
//! [`TURN_GAP_MS`]. A turn is packed into chunks of at most
//! [`CHUNK_TOKENS`]; a single segment longer than that is windowed.
//!
//! Everything here reads text that is already scrubbed. Nothing here logs.

use std::collections::HashSet;
use std::ops::Range;

use aftersight_db::{FrameForIndex, IndexSource, NewChunk, TranscriptForIndex};

use crate::{EmbedError, EmbedKind, GovernedEmbedder};

/// Most model tokens in a chunk, prefix and special tokens included.
pub const CHUNK_TOKENS: usize = 256;
/// Tokens shared by consecutive windows of one text.
pub const CHUNK_OVERLAP: usize = 32;
/// Word-pair Jaccard above which a frame joins the previous frame's chunks.
pub const NEAR_DUPLICATE: f64 = 0.9;
/// Most windows from one frame or transcript segment; text past them stays
/// keyword-searchable only.
pub const MAX_WINDOWS: usize = 32;
/// Longest gap inside one speaker turn.
pub const TURN_GAP_MS: i64 = 30_000;
/// Characters of a source read for windows: [`MAX_WINDOWS`] windows of
/// generous tokens.
const MAX_SOURCE_CHARS: usize = MAX_WINDOWS * CHUNK_TOKENS * 8;
/// The app-and-title header gets at most this many tokens.
const MAX_HEADER_TOKENS: usize = 64;
/// Longest title, in characters, before token trimming.
const MAX_TITLE_CHARS: usize = 200;
/// Tokens kept free for merges at the seam between header and body.
const SEAM: usize = 2;

/// What tokenizes text: the governed embedder, or a test double.
pub trait Tokens {
    /// Model tokens for `text` as a passage, prefix and specials included.
    ///
    /// # Errors
    ///
    /// [`EmbedError::Engine`].
    fn count(&self, text: &str) -> Result<usize, EmbedError>;

    /// Byte ranges of `text`'s tokens, uncut.
    ///
    /// # Errors
    ///
    /// [`EmbedError::Engine`].
    fn spans(&self, text: &str) -> Result<Vec<Range<usize>>, EmbedError>;
}

impl Tokens for GovernedEmbedder {
    fn count(&self, text: &str) -> Result<usize, EmbedError> {
        self.token_count(text, EmbedKind::Passage)
    }

    fn spans(&self, text: &str) -> Result<Vec<Range<usize>>, EmbedError> {
        self.token_spans(text)
    }
}

fn cut_chars(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// `app — title` and a newline: what is put in front of a frame's text.
/// Control characters become spaces. Trimmed to [`MAX_HEADER_TOKENS`].
///
/// # Errors
///
/// Tokenizer errors.
pub fn frame_header(
    tokens: &dyn Tokens,
    app: &str,
    title: Option<&str>,
) -> Result<String, EmbedError> {
    let clean = |text: &str| -> String {
        text.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect::<String>()
    };
    let app = clean(cut_chars(app.trim(), MAX_TITLE_CHARS));
    let mut title = title.map(|title| clean(cut_chars(title.trim(), MAX_TITLE_CHARS)));
    loop {
        let header = match title.as_deref() {
            Some(title) if !title.trim().is_empty() => format!("{app} — {title}\n"),
            _ => format!("{app}\n"),
        };
        let prefix = tokens.count("")?;
        if tokens.count(&header)?.saturating_sub(prefix) <= MAX_HEADER_TOKENS {
            return Ok(header);
        }
        match title.as_mut() {
            Some(text) if text.chars().count() > 8 => {
                let half = text.chars().count() / 2;
                *text = cut_chars(text, half).to_owned();
            }
            Some(_) => title = None,
            None => return Ok(cut_chars(&header, MAX_HEADER_TOKENS).to_owned() + "\n"),
        }
    }
}

/// Word-pair Jaccard similarity of two texts; single words for texts of one
/// word. Two empty texts are the same.
#[must_use]
pub fn similarity(a: &str, b: &str) -> f64 {
    fn pairs(text: &str) -> HashSet<(&str, &str)> {
        let words: Vec<&str> = text.split_whitespace().collect();
        if words.len() == 1 {
            return std::iter::once((words[0], "")).collect();
        }
        words.windows(2).map(|pair| (pair[0], pair[1])).collect()
    }
    let (a, b) = (pairs(a), pairs(b));
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let shared = a.intersection(&b).count();
    let all = a.len() + b.len() - shared;
    #[allow(clippy::cast_precision_loss)] // Counts far below 2^52.
    let ratio = shared as f64 / all as f64;
    ratio
}

/// `header` followed by windows of `body` of at most [`CHUNK_TOKENS`]
/// tokens in all, overlapping by [`CHUNK_OVERLAP`], at most
/// [`MAX_WINDOWS`]. Each is `(text, tokens)`. A body with no tokens gives
/// the header alone when it has text.
///
/// # Errors
///
/// Tokenizer errors.
pub fn windows(
    tokens: &dyn Tokens,
    header: &str,
    body: &str,
) -> Result<Vec<(String, u32)>, EmbedError> {
    let body = cut_chars(body, MAX_SOURCE_CHARS);
    let spans = tokens.spans(body)?;
    let mut out = Vec::new();
    if spans.is_empty() {
        if !header.trim().is_empty() {
            let text = header.trim_end().to_owned();
            out.push((text.clone(), count_u32(tokens.count(&text)?)));
        }
        return Ok(out);
    }
    let budget = CHUNK_TOKENS.saturating_sub(tokens.count(header)? + SEAM).max(CHUNK_OVERLAP + 1);
    let mut start = 0;
    while start < spans.len() && out.len() < MAX_WINDOWS {
        let mut end = (start + budget).min(spans.len());
        let (text, count) = loop {
            let text = format!("{header}{}", &body[spans[start].start..spans[end - 1].end]);
            let count = tokens.count(&text)?;
            if count <= CHUNK_TOKENS || end - start == 1 {
                break (text, count);
            }
            end -= (count - CHUNK_TOKENS).clamp(1, end - start - 1);
        };
        out.push((text, count_u32(count.min(CHUNK_TOKENS))));
        if end == spans.len() {
            break;
        }
        start = (end.saturating_sub(CHUNK_OVERLAP)).max(start + 1);
    }
    Ok(out)
}

fn count_u32(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// The chunks of one frame. With `previous` (the id and text of the frame
/// before it from the same app on the same monitor) nearly the same, every
/// chunk carries `join`, so the store adds this frame to the previous
/// frame's chunks and stores these only when it has none.
///
/// # Errors
///
/// Tokenizer errors.
pub fn chunk_frame(
    tokens: &dyn Tokens,
    frame: &FrameForIndex,
    previous: Option<(i64, &str)>,
) -> Result<Vec<NewChunk>, EmbedError> {
    if frame.text.trim().is_empty() && frame.title.as_deref().is_none_or(|t| t.trim().is_empty()) {
        return Ok(Vec::new());
    }
    let join = previous
        .filter(|(_, text)| {
            !frame.text.trim().is_empty() && similarity(text, &frame.text) > NEAR_DUPLICATE
        })
        .map(|(id, _)| id);
    let header = frame_header(tokens, &frame.app, frame.title.as_deref())?;
    Ok(windows(tokens, &header, &frame.text)?
        .into_iter()
        .map(|(text, token_count)| NewChunk {
            source: IndexSource::Frame,
            ts: frame.ts,
            text,
            token_count,
            members: vec![frame.id],
            join,
        })
        .collect())
}

/// Transcript chunks, and the id up to which `transcripts` were used.
///
/// The last turn is held back (and the returned id stops before it) when
/// its last segment ended after `hold_after`: the speaker may still be
/// talking, and the next round sees the whole turn.
///
/// # Errors
///
/// Tokenizer errors.
pub fn chunk_transcripts(
    tokens: &dyn Tokens,
    transcripts: &[TranscriptForIndex],
    hold_after: Option<i64>,
) -> Result<(Vec<NewChunk>, Option<i64>), EmbedError> {
    let mut turns: Vec<&[TranscriptForIndex]> = Vec::new();
    let mut begin = 0;
    for index in 1..=transcripts.len() {
        let split = transcripts.get(index).is_none_or(|next| {
            let last = &transcripts[index - 1];
            (next.device_id, next.meeting_id, next.speaker_id)
                != (last.device_id, last.meeting_id, last.speaker_id)
                || next.start_ts - last.end_ts > TURN_GAP_MS
        });
        if split && index > begin {
            turns.push(&transcripts[begin..index]);
            begin = index;
        }
    }
    let mut done = transcripts.last().map(|last| last.id);
    if let (Some(hold), Some(last)) = (hold_after, turns.last()) {
        if last.iter().any(|segment| segment.end_ts > hold) {
            done = last.first().map(|first| first.id - 1);
            turns.pop();
        }
    }
    let mut chunks = Vec::new();
    for turn in turns {
        pack_turn(tokens, turn, &mut chunks)?;
    }
    Ok((chunks, done))
}

fn pack_turn(
    tokens: &dyn Tokens,
    turn: &[TranscriptForIndex],
    chunks: &mut Vec<NewChunk>,
) -> Result<(), EmbedError> {
    let chunk = |text: String, token_count: u32, members: &[&TranscriptForIndex]| NewChunk {
        source: IndexSource::Transcript,
        ts: members.iter().map(|m| m.start_ts).max().unwrap_or_default(),
        text,
        token_count,
        members: members.iter().map(|m| m.id).collect(),
        join: None,
    };
    let mut open: Vec<&TranscriptForIndex> = Vec::new();
    let mut open_text = String::new();
    let mut open_count = 0;
    for segment in turn.iter().filter(|segment| !segment.text.trim().is_empty()) {
        let joined = if open.is_empty() {
            segment.text.trim().to_owned()
        } else {
            format!("{open_text} {}", segment.text.trim())
        };
        let count = tokens.count(&joined)?;
        if count <= CHUNK_TOKENS {
            open.push(segment);
            open_text = joined;
            open_count = count;
            continue;
        }
        if !open.is_empty() {
            chunks.push(chunk(std::mem::take(&mut open_text), count_u32(open_count), &open));
            open.clear();
        }
        let alone = tokens.count(segment.text.trim())?;
        if alone <= CHUNK_TOKENS {
            open.push(segment);
            segment.text.trim().clone_into(&mut open_text);
            open_count = alone;
        } else {
            for (text, count) in windows(tokens, "", segment.text.trim())? {
                chunks.push(chunk(text, count, &[segment]));
            }
        }
    }
    if !open.is_empty() {
        chunks.push(chunk(open_text, count_u32(open_count), &open));
    }
    Ok(())
}
