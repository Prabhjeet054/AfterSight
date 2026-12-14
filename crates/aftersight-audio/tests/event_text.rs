//! Testing prompt 05, item 6: over 1,000 transcribed chunks, the event
//! stream never contains transcript text, while the store does.

mod common;

use aftersight_audio::{AudioEvent, PipelineConfig};
use common::{render, rig};

const RATE: u32 = 16_000;
const CHUNKS: usize = 1_000;
const TEXTS: &[&str] = &[
    "please wire the invoice to account 4417 before friday",
    "my password is hunter2 and my email is ada@example.com",
    "the launch codes are AKIAIOSFODNN7EXAMPLE",
    "remind Bartholomew about the quarterly offsite",
];

/// Words from the canned transcripts that must never appear in an event.
const WORDS: &[&str] = &[
    "invoice",
    "4417",
    "friday",
    "password",
    "hunter2",
    "ada@example.com",
    "launch",
    "AKIA",
    "Bartholomew",
    "quarterly",
    "offsite",
    "REDACTED",
];

/// Compile-time: an event is `Copy`, so it cannot own a `String` or any
/// heap text.
fn assert_copy<T: Copy>() {}

/// Compile-time: every variant's fields, spelled out without `..`. Adding a
/// field to any variant breaks this test, forcing a look at what it carries.
fn fields(event: AudioEvent) {
    match event {
        AudioEvent::ChunkPersisted { device: _, chunk: _, start_ts: _, duration_ms: _ } => {}
        AudioEvent::ChunkTranscribed { device: _, chunk: _, segments: _, backfill: _ } => {}
        AudioEvent::DeviceStalled { device: _ } => {}
        AudioEvent::DeviceChanged { device: _, change: _ } => {}
        AudioEvent::Overrun { device: _, samples: _ } => {}
        // Meeting events: ids and flags, never a window title.
        AudioEvent::MeetingStarted { meeting: _, notice_required: _, manual: _ } => {}
        AudioEvent::MeetingPaused { meeting: _ } | AudioEvent::MeetingResumed { meeting: _ } => {}
        AudioEvent::MeetingEnded { meeting: _, manual: _ } => {}
        // Consent controls (Prompt 12): ids and flags only.
        AudioEvent::MeetingConsented { meeting: _ }
        | AudioEvent::MeetingDeclined { meeting: _ } => {}
        AudioEvent::AudioMuted { muted: _ } => {}
    }
}

#[test]
fn a_thousand_chunks_of_events_carry_no_transcript_text() {
    assert_copy::<AudioEvent>();
    let rig = rig(RATE, 1, PipelineConfig::default(), TEXTS);
    let mut events = rig.pipeline.subscribe();
    let utterance = render(&[(true, 1_200), (false, 800)], RATE);
    let mut seen = 0;
    let (mut persisted, mut transcribed) = (0, 0);
    for _ in 0..CHUNKS {
        rig.play(&utterance);
        while rig.pipeline.transcribe_next() {}
        // Drain as we go: the broadcast channel holds 1,024 events.
        while let Ok(event) = events.try_recv() {
            fields(event);
            seen += 1;
            match event {
                AudioEvent::ChunkPersisted { .. } => persisted += 1,
                AudioEvent::ChunkTranscribed { .. } => transcribed += 1,
                _ => {}
            }
            let printed = format!("{event:?}");
            for word in WORDS {
                assert!(!printed.contains(word), "event {printed} contains {word}");
            }
        }
    }
    assert_eq!((persisted, transcribed), (CHUNKS, CHUNKS));
    assert!(seen >= 2 * CHUNKS);
    // The text was real: it reached the store (scrubbed where it held secrets).
    let transcripts = rig.store.transcripts();
    assert_eq!(transcripts.len(), CHUNKS);
    let stored: Vec<&str> =
        transcripts.iter().flat_map(|t| t.segments.iter().map(|s| s.text.as_str())).collect();
    assert!(stored.iter().any(|text| text.contains("Bartholomew")));
    assert!(stored.iter().all(|text| !text.contains("AKIA") && !text.contains("ada@example.com")));
    println!("{seen} events over {CHUNKS} chunks, none with transcript text");
}
