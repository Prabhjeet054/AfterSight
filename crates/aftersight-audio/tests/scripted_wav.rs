//! Testing prompt 05, item 1: a 10-minute scripted WAV with a known
//! speech/silence pattern. Chunk boundaries must match a reference computed
//! from the script alone (not from the chunker) within 100 ms; no chunk is
//! over 30 s; 30 s cuts overlap by 500 ms; silence-only stretches make nothing.

mod common;

use aftersight_audio::wav::Wav;
use aftersight_audio::PipelineConfig;
use common::{render, rig};

const RATE: u32 = 48_000;
const TOTAL_MS: u64 = 600_000;
const TOLERANCE_MS: i64 = 100;

// The rules from the prompt, written out here on purpose: the test must not
// follow the crate's constants if they drift.
const MAX_CHUNK_MS: u64 = 30_000;
const MIN_CHUNK_MS: u64 = 1_000;
const SILENCE_CUT_MS: u64 = 600;
const OVERLAP_MS: u64 = 500;

/// A deterministic script: utterances of 0.3-8 s and a few of 35-55 s,
/// pauses that merge (150-450 ms) or split (900-4,000 ms), and long
/// silence-only stretches (20-90 s). Starts and ends with silence.
fn script() -> Vec<(bool, u64)> {
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    let mut runs = vec![(false, 2_000)];
    let mut at = 2_000;
    let mut group_ms = 0;
    while at < TOTAL_MS - 100_000 {
        let speech = match next(20) {
            0 => 35_000 + next(20_000),
            _ => 300 + next(7_700),
        } / 10
            * 10;
        runs.push((true, speech));
        group_ms += speech;
        let silence = match next(12) {
            // Merging pause, unless the group is already long.
            0..=3 if group_ms < 40_000 => 150 + next(300),
            4 => 20_000 + next(70_000),
            _ => 900 + next(3_100),
        } / 10
            * 10;
        if silence >= 900 {
            group_ms = 0;
        } else {
            group_ms += silence;
        }
        runs.push((false, silence));
        at += speech + silence;
    }
    runs.push((false, TOTAL_MS - at));
    runs
}

/// Reference chunks in ms, from the rules alone: speech separated by less
/// than 600 ms is one group; a group's chunk runs from 500 ms before its
/// onset to 500 ms after its end; longer than 30 s, it is cut every 30 s and
/// the next piece starts 500 ms before the cut.
fn reference(runs: &[(bool, u64)]) -> Vec<(i64, i64)> {
    let mut groups: Vec<(u64, u64)> = Vec::new();
    let mut at = 0;
    for &(speech, ms) in runs {
        if speech {
            match groups.last_mut() {
                Some(last) if at - last.1 < SILENCE_CUT_MS => last.1 = at + ms,
                _ => groups.push((at, at + ms)),
            }
        }
        at += ms;
    }
    let mut chunks = Vec::new();
    for (onset, end) in groups {
        let start = onset.saturating_sub(OVERLAP_MS) as i64;
        let end = (end + OVERLAP_MS) as i64;
        let mut piece = start;
        while end - piece > MAX_CHUNK_MS as i64 {
            chunks.push((piece, piece + MAX_CHUNK_MS as i64));
            piece += (MAX_CHUNK_MS - OVERLAP_MS) as i64;
        }
        chunks.push((piece, end.max(piece + MIN_CHUNK_MS as i64)));
    }
    chunks
}

#[test]
fn a_ten_minute_scripted_wav_is_chunked_as_the_rules_say() {
    let runs = script();
    assert_eq!(runs.iter().map(|&(_, ms)| ms).sum::<u64>(), TOTAL_MS);
    let expected = reference(&runs);
    assert!(
        expected.iter().any(|&(s, e)| e - s == MAX_CHUNK_MS as i64),
        "the script needs a 30 s cut"
    );

    // Render, encode as a 48 kHz WAV file, and play the decoded file.
    let wav_bytes = Wav { sample_rate: RATE, channels: 1, samples: render(&runs, RATE) }.to_pcm16();
    assert!(wav_bytes.len() > 50_000_000, "10 minutes of 48 kHz audio");
    let wav = Wav::parse(&wav_bytes).expect("wav");
    drop(wav_bytes);
    let rig =
        rig(RATE, 1, PipelineConfig { chunk_channel: 64, ..PipelineConfig::default() }, &["x"]);
    rig.play(&wav.samples);
    rig.pipeline.persist_ready();
    let actual = rig.spans();

    // Same count, each boundary within 100 ms.
    assert_eq!(actual.len(), expected.len(), "\nactual   {actual:?}\nexpected {expected:?}");
    for (index, (got, want)) in actual.iter().zip(&expected).enumerate() {
        assert!(
            (got.0 - want.0).abs() <= TOLERANCE_MS && (got.1 - want.1).abs() <= TOLERANCE_MS,
            "chunk {index}: got {got:?}, expected {want:?}"
        );
    }
    // No chunk over 30 s or under 1 s.
    for &(start, end) in &actual {
        assert!(end - start <= MAX_CHUNK_MS as i64, "{start}..{end}");
        assert!(end - start >= MIN_CHUNK_MS as i64, "{start}..{end}");
    }
    // Every 30 s cut overlaps the next chunk by exactly 500 ms.
    let mut cuts = 0;
    for pair in actual.windows(2) {
        if pair[0].1 - pair[0].0 > MAX_CHUNK_MS as i64 - 100 {
            assert_eq!(pair[1].0, pair[0].1 - OVERLAP_MS as i64, "{pair:?}");
            cuts += 1;
        }
    }
    assert!(cuts >= 1);
    // Silence-only stretches of 2 s or more hold no chunk past the 500 ms
    // margins (plus one 30 ms VAD frame).
    let mut at = 0_i64;
    let mut long_silences = 0;
    for &(speech, ms) in &runs {
        let ms = ms as i64;
        if !speech && ms >= 2_000 {
            long_silences += 1;
            let (quiet_from, quiet_to) = (at + 530, at + ms - 530);
            for &(start, end) in &actual {
                assert!(
                    end <= quiet_from || start >= quiet_to,
                    "chunk {start}..{end} inside silence {at}..{}",
                    at + ms
                );
            }
        }
        at += ms;
    }
    assert!(long_silences >= 5);
    let stats = rig.pipeline.stats();
    assert_eq!(stats.dropped_backpressure.load(std::sync::atomic::Ordering::SeqCst), 0);
    println!(
        "{} chunks, {} cuts at 30 s, {} silence stretches >= 2 s, worst boundary error {} ms",
        actual.len(),
        cuts,
        long_silences,
        actual
            .iter()
            .zip(&expected)
            .map(|(g, w)| (g.0 - w.0).abs().max((g.1 - w.1).abs()))
            .max()
            .unwrap_or(0)
    );
}
