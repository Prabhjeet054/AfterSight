//! Prompt 07, item 5: with the microphone and system audio captured at the
//! same time, chunks are tagged by device kind and never mixed: each stream
//! keeps its own chunks and timeline, and transcripts mark the microphone as
//! the user (`is_self`) and system audio as remote participants.

mod common;

use std::sync::Arc;

use aftersight_audio::mock::{
    CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState,
};
use aftersight_audio::{AudioParts, AudioPipeline, DeviceKind, PipelineConfig, VadFactory};
use aftersight_core::TestClock;
use common::{render, START_TS};

#[test]
fn mic_and_system_audio_stay_separate_streams_tagged_by_kind() {
    let mic = MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, 48_000, 1);
    let system = MockAudioSource::device("aftersight:system-audio", DeviceKind::System, 48_000, 1);
    let source = Arc::new(MockAudioSource::new(vec![mic.clone(), system.clone()]));
    let store = Arc::new(MockAudioStore::default());
    let clock = Arc::new(TestClock::new(START_TS));
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source: source.clone(),
        vad,
        stt: Arc::new(CannedStt::new(&["words"])),
        diarizer: None,
        gate: aftersight_audio::AudioGate::always(Arc::new(MockSystemState::default())),
        store: store.clone(),
        clock: clock.clone(),
        config: PipelineConfig::default(),
    });
    pipeline.start_device(&mic).unwrap();
    pipeline.start_device(&system).unwrap();

    // The user speaks 2-5 s and 12-14 s; the call's other side 6-10 s.
    // They overlap nowhere, so any mixing would show up as a chunk with the
    // wrong times on the wrong stream.
    let mic_audio = render(
        &[(false, 2_000), (true, 3_000), (false, 7_000), (true, 2_000), (false, 2_000)],
        48_000,
    );
    let system_audio = render(&[(false, 6_000), (true, 4_000), (false, 6_000)], 48_000);
    for (mic_piece, system_piece) in mic_audio.chunks(4_800).zip(system_audio.chunks(4_800)) {
        source.deliver(&mic.uid_hash, mic_piece, 480);
        source.deliver(&system.uid_hash, system_piece, 480);
        clock.advance(100);
        pipeline.pump();
        pipeline.persist_ready();
    }
    while pipeline.transcribe_next() {}

    let spans = |kind: DeviceKind| -> Vec<(i64, i64)> {
        store
            .chunks()
            .iter()
            .filter(|(_, chunk)| chunk.kind == kind)
            .map(|(_, chunk)| (chunk.start_ts - START_TS, chunk.end_ts() - START_TS))
            .collect()
    };
    let near = |got: (i64, i64), want: (i64, i64)| {
        (got.0 - want.0).abs() <= 100 && (got.1 - want.1).abs() <= 100
    };
    let mic_spans = spans(DeviceKind::Mic);
    let system_spans = spans(DeviceKind::System);
    assert_eq!(mic_spans.len(), 2, "{mic_spans:?}");
    assert!(
        near(mic_spans[0], (1_500, 5_500)) && near(mic_spans[1], (11_500, 14_500)),
        "{mic_spans:?}"
    );
    assert_eq!(system_spans.len(), 1, "{system_spans:?}");
    assert!(near(system_spans[0], (5_500, 10_500)), "{system_spans:?}");
    // Every chunk is from exactly one device, and its id matches its kind.
    for (_, chunk) in store.chunks() {
        let expected = if chunk.kind == DeviceKind::Mic { mic.uid_hash } else { system.uid_hash };
        assert_eq!(chunk.device, expected);
    }
    // Transcripts: microphone = the user, system = remote participants.
    let transcripts = store.transcripts();
    assert_eq!(transcripts.len(), 3);
    for transcript in transcripts {
        let (_, chunk) =
            store.chunks().into_iter().find(|(id, _)| *id == transcript.chunk).unwrap();
        for segment in &transcript.segments {
            assert_eq!(segment.kind, chunk.kind);
            assert_eq!(segment.is_self, chunk.kind == DeviceKind::Mic);
        }
    }
}
