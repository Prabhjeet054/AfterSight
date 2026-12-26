//! The audio conformance suite (ADR 0041), behind the `conformance` feature.
//!
//! Every [`AudioSource`] must pass these checks: the mock in
//! `tests/conformance.rs`, each OS backend in its own crate's tests (with a
//! dev-dependency on this crate's `conformance` feature). Each check panics
//! with the rule it broke.
//!
//! - Deadlines are respected: `start` and `stop` return by their deadline
//!   plus [`GRACE`].
//! - Stop releases the device: once `stop` returns no sample reaches the old
//!   ring, a second `stop` is harmless, and the device starts again. (Whether
//!   the OS sees the device as released, the mic indicator, is an OS question:
//!   each backend's own test asks it.)
//! - A locked session keeps no audio: [`locked_session_keeps_no_audio`] runs
//!   the pipeline over the source under test with a VAD that keeps every
//!   frame, so the result never depends on what the microphone hears.

pub mod tone;

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_core::TestClock;

use crate::mock::{CannedStt, EnergyVad, MockAudioStore, MockSystemState};
use crate::{
    ring_for, AudioDeviceId, AudioDeviceInfo, AudioGate, AudioParts, AudioPipeline, AudioSource,
    PipelineConfig, VadFactory,
};

/// How far past its deadline a call may return.
pub const GRACE: Duration = Duration::from_millis(500);

/// Lets about 100 ms of audio arrive on a device: the mock delivers
/// samples; a real backend just waits, because the OS calls back on its own.
pub type Play<'a> = &'a dyn Fn(&AudioDeviceInfo);

/// How long a started device may take to deliver its first buffer (a
/// Bluetooth input can take a second or more to wake).
pub const FIRST_BUFFER: Duration = Duration::from_secs(3);

/// Plays until `ring` has seen a callback, or [`FIRST_BUFFER`] passes.
fn until_delivered(ring: &crate::RingConsumer, device: &AudioDeviceInfo, play: Play<'_>) -> u64 {
    let started = Instant::now();
    loop {
        play(device);
        let seen = ring.callbacks();
        if seen > 0 || started.elapsed() >= FIRST_BUFFER {
            return seen;
        }
    }
}

fn timed<T>(what: &str, deadline: Instant, call: impl FnOnce() -> T) -> T {
    let out = call();
    let late = Instant::now().saturating_duration_since(deadline);
    assert!(late <= GRACE, "{what} returned {late:?} after its deadline");
    out
}

/// 100 ms of speech-like audio (a 250 Hz square wave at 0.3), interleaved.
#[must_use]
pub fn speech_100ms(device: &AudioDeviceInfo) -> Vec<f32> {
    let frames = usize::try_from(device.sample_rate / 10).unwrap_or(0);
    let half_period = usize::try_from(device.sample_rate / 500).unwrap_or(1).max(1);
    let channels = usize::from(device.channels.max(1));
    let mut out = Vec::with_capacity(frames * channels);
    for frame in 0..frames {
        let value = if (frame / half_period).is_multiple_of(2) { 0.3 } else { -0.3 };
        out.extend(std::iter::repeat_n(value, channels));
    }
    out
}

/// The [`AudioSource`] contract for `device`, which `source` lists.
///
/// # Panics
///
/// On the first rule the source breaks.
pub fn audio_source(source: &dyn AudioSource, device: &AudioDeviceInfo, play: Play<'_>) {
    let id = device.uid_hash;
    assert!(
        source.list_devices().iter().any(|listed| listed.uid_hash == id),
        "the device under test is not listed"
    );

    let (producer, consumer) = ring_for(device.sample_rate, device.channels);
    let deadline = Instant::now() + Duration::from_secs(3);
    timed("start", deadline, || source.start(&id, producer, deadline)).expect("start");
    assert!(until_delivered(&consumer, device, play) > 0, "a started device delivered nothing");

    let deadline = Instant::now() + Duration::from_secs(3);
    timed("stop", deadline, || source.stop(&id, deadline)).expect("stop");
    // Counted after `stop` returned: a callback in flight during the call is
    // allowed, one after it is not.
    let delivered = consumer.callbacks();
    for _ in 0..3 {
        play(device);
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(consumer.callbacks(), delivered, "audio reached the ring after stop");
    let deadline = Instant::now() + Duration::from_secs(3);
    timed("second stop", deadline, || source.stop(&id, deadline))
        .expect("a second stop is harmless");

    // Released: the device starts again on a new ring, and the old ring stays
    // detached.
    let (producer, again) = ring_for(device.sample_rate, device.channels);
    let deadline = Instant::now() + Duration::from_secs(3);
    timed("restart", deadline, || source.start(&id, producer, deadline))
        .expect("the device starts again after stop");
    assert!(until_delivered(&again, device, play) > 0, "the restarted device delivered nothing");
    assert_eq!(consumer.callbacks(), delivered, "the old ring was fed after a restart");
    let deadline = Instant::now() + Duration::from_secs(3);
    timed("stop", deadline, || source.stop(&id, deadline)).expect("stop");

    // An unknown device does not start.
    let (producer, _) = ring_for(device.sample_rate, device.channels);
    let unknown = AudioDeviceId::from_uid("aftersight-conformance-no-such-device");
    let deadline = Instant::now() + Duration::from_secs(3);
    assert!(
        timed("start of an unknown device", deadline, || source
            .start(&unknown, producer, deadline))
        .is_err(),
        "an unknown device started"
    );
}

/// Persisted chunks after about 4 s of audio through the pipeline, with the
/// session locked or not.
fn run_pipeline(
    source: &Arc<dyn AudioSource>,
    device: &AudioDeviceInfo,
    play: Play<'_>,
    locked: bool,
) -> usize {
    let system = Arc::new(MockSystemState::default());
    system.set_locked(locked);
    let store = Arc::new(MockAudioStore::default());
    let clock = Arc::new(TestClock::new(1_700_000_000_000));
    // Every frame is speech: the gate alone decides what is kept.
    let vad: VadFactory = Arc::new(|| {
        let mut vad = EnergyVad::default();
        vad.threshold = -1.0;
        Box::new(vad)
    });
    let pipeline = AudioPipeline::new(AudioParts {
        source: Arc::clone(source),
        vad,
        stt: Arc::new(CannedStt::new(&["conformance"])),
        diarizer: None,
        gate: AudioGate::always(system),
        store: Arc::clone(&store) as Arc<dyn crate::AudioStore>,
        clock: Arc::clone(&clock) as Arc<dyn aftersight_core::Clock>,
        config: PipelineConfig::default(),
    });
    pipeline.start_device(device).expect("start");
    for _ in 0..40 {
        play(device);
        clock.advance(100);
        pipeline.pump();
        pipeline.persist_ready();
    }
    pipeline.cut();
    pipeline.persist_ready();
    pipeline.stop_device(&device.uid_hash).expect("stop");
    store.chunks().len()
}

/// A locked session keeps no audio from the source under test. A control run
/// with the session unlocked proves the harness keeps audio at all.
///
/// # Panics
///
/// When a locked session kept a chunk, or the control kept none.
pub fn locked_session_keeps_no_audio(
    source: &Arc<dyn AudioSource>,
    device: &AudioDeviceInfo,
    play: Play<'_>,
) {
    assert!(run_pipeline(source, device, play, false) > 0, "the control kept nothing");
    assert_eq!(run_pipeline(source, device, play, true), 0, "a locked session kept audio");
}
