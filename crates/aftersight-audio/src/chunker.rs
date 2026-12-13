//! Speech chunking on a 16 kHz sample timeline.
//!
//! Rules, in samples of the 16 kHz stream:
//! - A chunk opens at the first speech frame and includes up to 500 ms of the
//!   audio before it, so a word's onset is not cut.
//! - It closes once 600 ms of silence follow the last speech frame and it is
//!   at least 1 s long. It ends 500 ms after the last speech frame (and never
//!   before its 1 s minimum).
//! - It never exceeds 30 s. At 30 s it is cut and the next chunk starts with
//!   the last 500 ms of this one, so a word across the cut is in both.
//! - Silence is never stored: no chunk opens without speech, and a chunk with
//!   no speech of its own (an overlap tail followed by silence) is dropped.
//! - A gap (overrun, pause, restart) closes the open chunk.

use std::collections::VecDeque;

use crate::traits::Vad;
use crate::types::{VadDecision, SAMPLES_PER_MS, VAD_FRAME_SAMPLES};

/// Longest chunk.
pub const MAX_CHUNK_MS: u64 = 30_000;
/// Shortest chunk.
pub const MIN_CHUNK_MS: u64 = 1_000;
/// Silence after speech that closes a chunk.
pub const SILENCE_CUT_MS: u64 = 600;
/// Audio kept before speech onset, after speech end, and across a 30 s cut.
pub const OVERLAP_MS: u64 = 500;

const MAX: u64 = MAX_CHUNK_MS * SAMPLES_PER_MS;
const MIN: u64 = MIN_CHUNK_MS * SAMPLES_PER_MS;
const SILENCE: u64 = SILENCE_CUT_MS * SAMPLES_PER_MS;
const OVERLAP: u64 = OVERLAP_MS * SAMPLES_PER_MS;
const FRAME: u64 = VAD_FRAME_SAMPLES as u64;

/// A finished speech chunk on the 16 kHz timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechChunk {
    /// Index of the first sample in the stream.
    pub start_sample: u64,
    /// The samples.
    pub samples: Vec<f32>,
    /// Samples the VAD marked as speech.
    pub speech_samples: u64,
    /// Where the VAD heard speech: `(start, end)` milliseconds from the chunk
    /// start, in order. Includes speech in an overlap carried from the
    /// previous chunk, which `speech_samples` does not count.
    pub speech_spans: Vec<(u32, u32)>,
}

impl SpeechChunk {
    /// Index one past the last sample.
    #[must_use]
    pub fn end_sample(&self) -> u64 {
        self.start_sample + self.samples.len() as u64
    }
}

struct Open {
    start: u64,
    samples: Vec<f32>,
    last_speech_end: u64,
    speech_samples: u64,
    /// Speech ranges, absolute samples.
    spans: Vec<(u64, u64)>,
}

impl Open {
    fn heard(&mut self, start: u64, end: u64) {
        match self.spans.last_mut() {
            Some(last) if last.1 == start => last.1 = end,
            _ => self.spans.push((start, end)),
        }
    }

    /// Keeps only speech inside `[from, to)`.
    fn clip(&mut self, from: u64, to: u64) {
        self.spans.retain_mut(|span| {
            span.0 = span.0.max(from);
            span.1 = span.1.min(to);
            span.0 < span.1
        });
    }
}

/// Frames 16 kHz mono audio for the VAD and cuts speech chunks.
pub struct Chunker {
    frame: Vec<f32>,
    pos: u64,
    history: VecDeque<f32>,
    open: Option<Open>,
    dropped_short: u64,
}

impl Default for Chunker {
    fn default() -> Self {
        Self::new()
    }
}

impl Chunker {
    /// An empty chunker at sample 0.
    #[must_use]
    pub fn new() -> Self {
        Self {
            frame: Vec::with_capacity(VAD_FRAME_SAMPLES),
            pos: 0,
            history: VecDeque::with_capacity(as_len(OVERLAP)),
            open: None,
            dropped_short: 0,
        }
    }

    /// Feeds samples; finished chunks are appended to `out`.
    pub fn push(&mut self, samples: &[f32], vad: &mut dyn Vad, out: &mut Vec<SpeechChunk>) {
        let mut rest = samples;
        while !rest.is_empty() {
            let take = (VAD_FRAME_SAMPLES - self.frame.len()).min(rest.len());
            self.frame.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.frame.len() == VAD_FRAME_SAMPLES {
                let frame = std::mem::take(&mut self.frame);
                let decision = vad.process(&frame);
                self.on_frame(&frame, decision, out);
                self.frame = frame;
                self.frame.clear();
            }
        }
    }

    /// Records `skipped` samples that never arrived (an overrun, a pause, a
    /// restart). The open chunk is closed; the timeline jumps ahead.
    pub fn gap(&mut self, skipped: u64, out: &mut Vec<SpeechChunk>) {
        self.close(out);
        self.pos += self.frame.len() as u64 + skipped;
        self.frame.clear();
        self.history.clear();
    }

    /// Closes the open chunk, at a device stop.
    pub fn flush(&mut self, out: &mut Vec<SpeechChunk>) {
        self.gap(0, out);
    }

    /// Stream position: samples consumed so far, gaps included.
    #[must_use]
    pub fn position(&self) -> u64 {
        self.pos + self.frame.len() as u64
    }

    /// Chunks dropped at a gap or flush for being under 1 s.
    #[must_use]
    pub fn dropped_short(&self) -> u64 {
        self.dropped_short
    }

    fn on_frame(&mut self, frame: &[f32], decision: VadDecision, out: &mut Vec<SpeechChunk>) {
        let frame_start = self.pos;
        let frame_end = frame_start + FRAME;
        let speech = decision == VadDecision::Speech;

        // Cut at 30 s before this frame would make the chunk longer.
        if self.open.as_ref().is_some_and(|open| frame_end - open.start > MAX) {
            if let Some(done) = self.open.take() {
                let tail_from = done.samples.len() - as_len(OVERLAP).min(done.samples.len());
                let mut samples = Vec::with_capacity(as_len(MAX));
                samples.extend_from_slice(&done.samples[tail_from..]);
                let start = frame_start - samples.len() as u64;
                let mut continued = Open {
                    start,
                    samples,
                    last_speech_end: done.last_speech_end,
                    speech_samples: 0,
                    spans: done.spans.clone(),
                };
                continued.clip(start, frame_start);
                Self::emit(done, out);
                self.open = Some(continued);
            }
        }

        if let Some(open) = self.open.as_mut() {
            open.samples.extend_from_slice(frame);
            if speech {
                open.last_speech_end = frame_end;
                open.speech_samples += FRAME;
                open.heard(frame_start, frame_end);
            }
            let silence = frame_end - open.last_speech_end.max(open.start);
            if silence >= SILENCE && frame_end - open.start >= MIN {
                let end = (open.last_speech_end + OVERLAP).max(open.start + MIN).min(frame_end);
                open.samples.truncate(as_len(end - open.start));
                open.clip(open.start, end);
                if let Some(done) = self.open.take() {
                    Self::finish(done, out);
                }
            }
        } else if speech {
            let mut samples = Vec::with_capacity(as_len(MAX));
            samples.extend(self.history.iter().copied());
            samples.extend_from_slice(frame);
            self.open = Some(Open {
                start: frame_start - self.history.len() as u64,
                samples,
                last_speech_end: frame_end,
                speech_samples: FRAME,
                spans: vec![(frame_start, frame_end)],
            });
        }

        for &sample in frame {
            if self.history.len() == as_len(OVERLAP) {
                self.history.pop_front();
            }
            self.history.push_back(sample);
        }
        self.pos = frame_end;
    }

    fn close(&mut self, out: &mut Vec<SpeechChunk>) {
        let Some(mut open) = self.open.take() else { return };
        let end = (open.last_speech_end + OVERLAP).max(open.start + MIN).min(self.pos);
        if end - open.start < MIN {
            self.dropped_short += 1;
            return;
        }
        open.samples.truncate(as_len(end - open.start));
        open.clip(open.start, end);
        Self::finish(open, out);
    }

    fn finish(open: Open, out: &mut Vec<SpeechChunk>) {
        // An overlap tail with no speech of its own is not stored.
        if open.speech_samples == 0 {
            return;
        }
        Self::emit(open, out);
    }

    fn emit(open: Open, out: &mut Vec<SpeechChunk>) {
        let to_ms = |sample: u64| {
            u32::try_from(sample.saturating_sub(open.start) / SAMPLES_PER_MS).unwrap_or(u32::MAX)
        };
        let speech_spans =
            open.spans.iter().map(|&(start, end)| (to_ms(start), to_ms(end))).collect();
        out.push(SpeechChunk {
            start_sample: open.start,
            samples: open.samples,
            speech_samples: open.speech_samples,
            speech_spans,
        });
    }
}

#[allow(clippy::cast_possible_truncation)] // Chunk sizes are at most 30 s of samples.
fn as_len(samples: u64) -> usize {
    samples as usize
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_lossless,
        clippy::cast_sign_loss
    )] // Test arithmetic on small, known values.

    use super::*;
    use crate::mock::EnergyVad;

    const MS: usize = 16;

    /// `(speech, ms)` runs: speech is a 0.3 amplitude square wave, silence is 0.
    fn script(runs: &[(bool, usize)]) -> Vec<f32> {
        let mut out = Vec::new();
        for &(speech, ms) in runs {
            for i in 0..ms * MS {
                out.push(if speech {
                    if i % 20 < 10 {
                        0.3
                    } else {
                        -0.3
                    }
                } else {
                    0.0
                });
            }
        }
        out
    }

    fn chunks(audio: &[f32]) -> Vec<(u64, u64)> {
        let mut chunker = Chunker::new();
        let mut vad = EnergyVad::default();
        let mut out = Vec::new();
        for block in audio.chunks(160) {
            chunker.push(block, &mut vad, &mut out);
        }
        chunker.flush(&mut out);
        out.iter()
            .map(|c| (c.start_sample / SAMPLES_PER_MS, c.end_sample() / SAMPLES_PER_MS))
            .collect()
    }

    #[test]
    fn one_utterance_gets_half_a_second_either_side() {
        // Frame-aligned: 3000 ms silence, 2010 ms speech, 3000 ms silence.
        let audio = script(&[(false, 3_000), (true, 2_010), (false, 3_000)]);
        assert_eq!(chunks(&audio), [(2_500, 5_510)]);
    }

    fn spans(audio: &[f32]) -> Vec<Vec<(u32, u32)>> {
        let mut chunker = Chunker::new();
        let mut vad = EnergyVad::default();
        let mut out = Vec::new();
        for block in audio.chunks(160) {
            chunker.push(block, &mut vad, &mut out);
        }
        chunker.flush(&mut out);
        out.into_iter().map(|chunk| chunk.speech_spans).collect()
    }

    #[test]
    fn speech_spans_mark_where_the_vad_heard_speech() {
        // 500 ms lead-in, 990 ms speech, 300 ms pause (under the cut), 990 ms speech.
        let audio =
            script(&[(false, 3_000), (true, 990), (false, 300), (true, 990), (false, 3_000)]);
        let got = spans(&audio);
        assert_eq!(got.len(), 1, "{got:?}");
        let chunk = &got[0];
        assert_eq!(chunk.len(), 2, "two runs of speech: {chunk:?}");
        assert_eq!(chunk[0].0, 500, "speech starts after the 500 ms lead-in");
        let heard: u32 = chunk.iter().map(|(start, end)| end - start).sum();
        assert!((1_900..=2_100).contains(&heard), "about 1.98 s heard: {chunk:?}");
        assert!(chunk[1].0 > chunk[0].1, "the pause is not speech: {chunk:?}");
    }

    #[test]
    fn spans_continue_into_the_overlap_after_a_30_second_cut() {
        let audio = script(&[(false, 990), (true, 40_020), (false, 2_000)]);
        let got = spans(&audio);
        assert_eq!(got.len(), 2, "{got:?}");
        // The second chunk starts with the first's last 500 ms, which is speech.
        assert_eq!(got[1][0].0, 0, "{got:?}");
        for chunk in &got {
            for pair in chunk.windows(2) {
                assert!(pair[0].1 < pair[1].0, "ordered, merged: {chunk:?}");
            }
            assert!(chunk.iter().all(|(start, end)| start < end && *end <= 30_000), "{chunk:?}");
        }
    }

    #[test]
    fn silence_only_makes_no_chunk() {
        assert_eq!(chunks(&script(&[(false, 60_000)])), []);
    }

    #[test]
    fn long_speech_is_cut_at_30_seconds_with_overlap() {
        let audio = script(&[(false, 990), (true, 70_020), (false, 2_000)]);
        let got = chunks(&audio);
        assert_eq!(got.len(), 3, "{got:?}");
        for window in got.windows(2) {
            assert_eq!(window[1].0, window[0].1 - OVERLAP_MS, "{got:?}");
        }
        for &(start, end) in &got {
            assert!(end - start <= MAX_CHUNK_MS, "{got:?}");
        }
        assert_eq!(got[0].0, 490);
        assert_eq!(got[2].1, 990 + 70_020 + OVERLAP_MS);
    }

    #[test]
    fn a_short_pause_does_not_cut() {
        let audio =
            script(&[(false, 990), (true, 3_000), (false, 510), (true, 3_000), (false, 2_000)]);
        assert_eq!(chunks(&audio).len(), 1);
    }

    #[test]
    fn a_short_blip_is_padded_to_one_second() {
        let audio = script(&[(false, 990), (true, 300), (false, 2_000)]);
        let got = chunks(&audio);
        assert_eq!(got.len(), 1);
        assert!(got[0].1 - got[0].0 >= MIN_CHUNK_MS, "{got:?}");
    }

    #[test]
    fn a_gap_closes_the_open_chunk_and_moves_time_on() {
        let mut chunker = Chunker::new();
        let mut vad = EnergyVad::default();
        let mut out = Vec::new();
        chunker.push(&script(&[(false, 990), (true, 3_000)]), &mut vad, &mut out);
        chunker.gap(16_000, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(chunker.position(), (990 + 3_000 + 1_000) * SAMPLES_PER_MS);
    }
}
