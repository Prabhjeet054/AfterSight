//! Shared helpers for the audio integration tests: scripted audio and a
//! pipeline built from mocks.

#![allow(
    dead_code,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap
)]

use std::sync::atomic::Ordering;
use std::sync::Arc;

use aftersight_audio::mock::{
    CannedDiarizer, CannedStt, EnergyVad, MockAudioSource, MockAudioStore, MockSystemState,
};
use aftersight_audio::{
    AudioDeviceInfo, AudioParts, AudioPipeline, DeviceKind, PipelineConfig, VadFactory,
};
use aftersight_core::TestClock;

/// Unix ms the test clock starts at.
pub const START_TS: i64 = 1_700_000_000_000;

/// Mono samples for `(speech, ms)` runs at `rate`: speech is a 250 Hz square
/// wave at 0.3, silence is exact zeros.
pub fn render(runs: &[(bool, u64)], rate: u32) -> Vec<f32> {
    let total: u64 = runs.iter().map(|&(_, ms)| u64::from(rate) * ms / 1_000).sum();
    let mut out = Vec::with_capacity(total as usize);
    let half_period = (rate / 500) as u64;
    for &(speech, ms) in runs {
        let frames = u64::from(rate) * ms / 1_000;
        for i in 0..frames {
            out.push(if speech {
                if (i / half_period).is_multiple_of(2) {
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

pub struct Rig {
    pub source: Arc<MockAudioSource>,
    pub stt: Arc<CannedStt>,
    pub system: Arc<MockSystemState>,
    pub store: Arc<MockAudioStore>,
    pub clock: Arc<TestClock>,
    pub pipeline: AudioPipeline,
    pub device: AudioDeviceInfo,
}

pub fn rig(rate: u32, channels: u16, config: PipelineConfig, texts: &[&str]) -> Rig {
    let device =
        MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, rate, channels);
    let source = Arc::new(MockAudioSource::new(vec![device.clone()]));
    let stt = Arc::new(CannedStt::new(texts));
    let system = Arc::new(MockSystemState::default());
    let store = Arc::new(MockAudioStore::default());
    let clock = Arc::new(TestClock::new(START_TS));
    let vad: VadFactory = Arc::new(|| Box::new(EnergyVad::default()));
    let pipeline = AudioPipeline::new(AudioParts {
        source: source.clone(),
        vad,
        stt: stt.clone(),
        diarizer: Some(Arc::new(CannedDiarizer::new(2))),
        gate: aftersight_audio::AudioGate::always(system.clone()),
        store: store.clone(),
        clock: clock.clone(),
        config,
    });
    pipeline.start_device(&device).expect("start");
    Rig { source, stt, system, store, clock, pipeline, device }
}

impl Rig {
    /// Plays interleaved samples as 10 ms callbacks; every 100 ms of audio the
    /// clock advances, the pipeline pumps, and finished chunks are stored.
    pub fn play(&self, interleaved: &[f32]) {
        let rate = self.device.sample_rate as usize;
        let channels = usize::from(self.device.channels);
        for piece in interleaved.chunks(rate / 10 * channels) {
            self.source.deliver(&self.device.uid_hash, piece, rate / 100);
            self.clock.advance(100);
            self.pipeline.pump();
            self.pipeline.persist_ready();
        }
    }

    /// `(start, end)` of every stored chunk, ms from the device start.
    pub fn spans(&self) -> Vec<(i64, i64)> {
        self.store
            .chunks()
            .iter()
            .map(|(_, chunk)| (chunk.start_ts - START_TS, chunk.end_ts() - START_TS))
            .collect()
    }

    pub fn persisted(&self) -> u64 {
        self.pipeline.stats().persisted.load(Ordering::SeqCst)
    }

    pub fn transcribed(&self) -> u64 {
        self.pipeline.stats().transcribed.load(Ordering::SeqCst)
    }
}
