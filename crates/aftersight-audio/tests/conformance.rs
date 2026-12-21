//! Audio conformance suite (ADR 0041) against the mock source. Each OS
//! backend runs the same `aftersight_audio::conformance` checks in its own
//! crate, on its OS, with a dev-dependency on the `conformance` feature.

use std::sync::Arc;

use aftersight_audio::conformance::{audio_source, locked_session_keeps_no_audio, speech_100ms};
use aftersight_audio::mock::MockAudioSource;
use aftersight_audio::{AudioDeviceInfo, AudioSource, DeviceKind};

fn mock() -> (Arc<MockAudioSource>, AudioDeviceInfo) {
    let device = MockAudioSource::device("BuiltInMicrophoneDevice", DeviceKind::Mic, 48_000, 1);
    (Arc::new(MockAudioSource::new(vec![device.clone()])), device)
}

#[test]
fn the_mock_source_meets_the_contract() {
    let (source, device) = mock();
    let play = |device: &AudioDeviceInfo| {
        source.deliver(&device.uid_hash, &speech_100ms(device), 480);
    };
    audio_source(&*source, &device, &play);
}

#[test]
fn a_locked_session_keeps_no_audio_from_the_mock_source() {
    let (source, device) = mock();
    let play = |device: &AudioDeviceInfo| {
        source.deliver(&device.uid_hash, &speech_100ms(device), 480);
    };
    let under_test: Arc<dyn AudioSource> = source.clone();
    locked_session_keeps_no_audio(&under_test, &device, &play);
}

/// A source whose `stop` keeps the device: the check catches it.
struct Sticky(MockAudioSource);

impl AudioSource for Sticky {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        self.0.list_devices()
    }

    fn start(
        &self,
        device: &aftersight_audio::AudioDeviceId,
        sink: aftersight_audio::RingProducer,
        deadline: std::time::Instant,
    ) -> Result<(), aftersight_audio::AudioError> {
        self.0.start(device, sink, deadline)
    }

    fn stop(
        &self,
        _device: &aftersight_audio::AudioDeviceId,
        _deadline: std::time::Instant,
    ) -> Result<(), aftersight_audio::AudioError> {
        Ok(())
    }
}

#[test]
#[should_panic(expected = "audio reached the ring after stop")]
fn a_source_whose_stop_keeps_the_device_fails() {
    let (_, device) = mock();
    let sticky = Sticky(MockAudioSource::new(vec![device.clone()]));
    let play = |device: &AudioDeviceInfo| {
        sticky.0.deliver(&device.uid_hash, &speech_100ms(device), 480);
    };
    audio_source(&sticky, &device, &play);
}
